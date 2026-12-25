//! Background task lanes for ZPad.
//!
//! Interactive compute (diff/history decoding, Markdown parsing, filtering,
//! outline parsing) shares a small bounded worker pool so bursts cannot
//! oversubscribe the machine or delay the UI thread. Uncancellable blocking
//! work (Git subprocesses, formatter processes, network downloads) gets a
//! separate bounded pool: a slow subprocess must never occupy the pool used
//! by visible UI work.
//!
//! Queued work carries a [`Priority`]:
//!
//! * [`Priority::High`] - the active document / current view's own work
//!   (open, current-file search, outline/stats for the focused tab).
//! * [`Priority::Normal`] - visible panels and features (search results,
//!   diff, Markdown preview, history, file dialogs, formatting).
//! * [`Priority::Background`] - workspace scans, filters and maintenance.
//!   Background entries are capped per pool; the oldest queued background
//!   item is dropped when the limit is exceeded.
//!
//! Tasks may also carry a string `key`. Submitting a task with the same key
//! supersedes older queued entries for that key: they are skipped before
//! running, their cancel flag is raised and their [`TaskHandle`] resolves to
//! `None`. Callers can additionally pass their own `AtomicBool` cancel flag.
//!
//! Opt-in timing (`ZPAD_TASK_LOG=1` or `ZPAD_PERF=1`) records queue wait and
//! execution time and logs slow tasks plus a p50/p95/max summary every 200
//! completed tasks.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// Maximum number of workers in the interactive compute pool.
const INTERACTIVE_THREADS: usize = 4;
/// Maximum number of concurrent blocking workers (subprocesses, network
/// calls, file dialogs, large-file opens).
const BLOCKING_THREADS: usize = 8;
/// Idle workers exit after this long; work bursts normally arrive within a
/// few seconds, and idle threads should not retain stacks indefinitely.
const KEEP_ALIVE: Duration = Duration::from_secs(10);
/// Queued background-priority tasks allowed per pool before the oldest one
/// is discarded.
const MAX_BACKGROUND_QUEUE: usize = 64;
/// Completed tasks between timing summaries when logging is enabled.
const METRICS_SUMMARY_EVERY: usize = 200;
const METRICS_WINDOW: usize = 512;
const SLOW_QUEUE_MS: f32 = 50.0;
const SLOW_RUN_MS: f32 = 500.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskLane {
    /// CPU/file work whose result feeds the visible UI. May be cancelled by
    /// the caller through its own generation/atomic checks.
    Interactive,
    /// Subprocesses, network calls and other potentially unbounded waits.
    Blocking,
}

/// Scheduling priority for queued work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    Background = 0,
    #[default]
    Normal = 1,
    High = 2,
}

impl Priority {
    fn index(self) -> usize {
        self as usize
    }

    fn label(self) -> &'static str {
        match self {
            Self::Background => "background",
            Self::Normal => "normal",
            Self::High => "high",
        }
    }
}

/// Options for a queued task: priority, optional coalescing key, optional
/// cancellation flag and a short label used by the timing log.
#[derive(Clone, Debug, Default)]
pub struct TaskOptions {
    pub priority: Priority,
    pub key: Option<String>,
    pub cancel: Option<Arc<AtomicBool>>,
    pub label: Option<&'static str>,
}

impl TaskOptions {
    pub fn new(priority: Priority) -> Self {
        Self {
            priority,
            ..Self::default()
        }
    }

    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    pub fn cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn label(mut self, label: &'static str) -> Self {
        self.label = Some(label);
        self
    }
}

type Task = Box<dyn FnOnce() + Send + 'static>;

struct QueuedTask {
    seq: u64,
    priority: Priority,
    key: Option<String>,
    cancel: Option<Arc<AtomicBool>>,
    label: Option<&'static str>,
    submitted: Instant,
    run: Task,
    skip: Option<Task>,
}

/// Handle to a task submitted with [`submit_with`]. `recv` resolves to
/// `None` when the task was superseded or cancelled before it started.
pub struct TaskHandle<R> {
    rx: async_channel::Receiver<Option<R>>,
}

impl<R> TaskHandle<R> {
    pub async fn recv(self) -> Option<R> {
        self.rx.recv().await.ok().flatten()
    }
}

/// Submit a priority/keyed task and receive its result asynchronously.
pub fn submit_with<R: Send + 'static>(
    lane: TaskLane,
    options: TaskOptions,
    job: impl FnOnce() -> R + Send + 'static,
) -> TaskHandle<R> {
    let (tx, rx) = async_channel::bounded::<Option<R>>(1);
    let run_tx = tx.clone();
    let run: Task = Box::new(move || {
        let value = job();
        let _ = run_tx.send_blocking(Some(value));
    });
    let skip: Task = Box::new(move || {
        let _ = tx.send_blocking(None);
    });
    enqueue(lane, options, run, Some(skip));
    TaskHandle { rx }
}

/// Runs a priority/keyed task on `lane` and awaits its result. Returns
/// `None` when the task was superseded/cancelled while queued.
pub async fn run_with<R: Send + 'static>(
    lane: TaskLane,
    options: TaskOptions,
    job: impl FnOnce() -> R + Send + 'static,
) -> Option<R> {
    submit_with(lane, options, job).recv().await
}

/// Runs a detached priority/keyed task. Keyed tasks may be superseded before
/// they start; there is no result channel to complete.
pub fn spawn_with(lane: TaskLane, options: TaskOptions, job: impl FnOnce() + Send + 'static) {
    enqueue(lane, options, Box::new(job), None);
}

/// Priority-only submission preserving the plain result receiver.
pub fn submit_priority<R: Send + 'static>(
    lane: TaskLane,
    priority: Priority,
    job: impl FnOnce() -> R + Send + 'static,
) -> async_channel::Receiver<R> {
    let (tx, rx) = async_channel::bounded(1);
    let task: Task = Box::new(move || {
        let value = job();
        let _ = tx.send_blocking(value);
    });
    enqueue(lane, TaskOptions::new(priority), task, None);
    rx
}

/// Submit `job` to `lane` and receive its result asynchronously.
pub fn submit<R: Send + 'static>(
    lane: TaskLane,
    job: impl FnOnce() -> R + Send + 'static,
) -> async_channel::Receiver<R> {
    submit_priority(lane, Priority::Normal, job)
}

/// Runs `job` on `lane` and awaits its result from a GPUI foreground task.
/// Panics if the worker panicked (the sender is dropped), matching the
/// behavior of awaiting a GPUI background task.
pub async fn run<R: Send + 'static>(lane: TaskLane, job: impl FnOnce() -> R + Send + 'static) -> R {
    submit(lane, job)
        .recv()
        .await
        .expect("background worker panicked")
}

fn enqueue(lane: TaskLane, options: TaskOptions, run: Task, skip: Option<Task>) {
    let pool = match lane {
        TaskLane::Interactive => interactive_pool(),
        TaskLane::Blocking => blocking_pool(),
    };
    pool.enqueue(QueuedTask {
        seq: 0,
        priority: options.priority,
        key: options.key,
        cancel: options.cancel,
        label: options.label,
        submitted: Instant::now(),
        run,
        skip,
    });
}

fn interactive_pool() -> &'static Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    POOL.get_or_init(|| {
        Pool::new(
            "zpad-interactive",
            INTERACTIVE_THREADS,
            MAX_BACKGROUND_QUEUE,
        )
    })
}

fn blocking_pool() -> &'static Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    POOL.get_or_init(|| Pool::new("zpad-blocking", BLOCKING_THREADS, MAX_BACKGROUND_QUEUE))
}

fn task_log_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let flag = |name: &str| {
            std::env::var_os(name).is_some_and(|value| {
                let value = value.to_string_lossy();
                !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false")
            })
        };
        flag("ZPAD_TASK_LOG") || flag("ZPAD_PERF")
    })
}

struct Pool {
    name: &'static str,
    state: Mutex<State>,
    ready: Condvar,
    max: usize,
    keep_alive: Duration,
    background_limit: usize,
    metrics: Mutex<Metrics>,
}

struct State {
    queues: [VecDeque<QueuedTask>; 3],
    keys: HashMap<String, (u64, Option<Arc<AtomicBool>>)>,
    queued_total: usize,
    background_queued: usize,
    threads: usize,
    idle: usize,
    next_seq: u64,
}

struct TaskSample {
    queue_ms: f32,
    run_ms: f32,
}

struct Metrics {
    enabled: bool,
    samples: VecDeque<TaskSample>,
    since_log: usize,
    total: u64,
    cancelled: u64,
    dropped: u64,
}

impl Metrics {
    fn new() -> Self {
        Self {
            enabled: task_log_enabled(),
            samples: VecDeque::with_capacity(METRICS_WINDOW),
            since_log: 0,
            total: 0,
            cancelled: 0,
            dropped: 0,
        }
    }

    fn record(
        &mut self,
        pool: &'static str,
        queue_wait: Duration,
        run: Duration,
        label: Option<&str>,
        priority: Priority,
    ) {
        if !self.enabled {
            return;
        }
        let queue_ms = queue_wait.as_secs_f32() * 1000.0;
        let run_ms = run.as_secs_f32() * 1000.0;
        self.total = self.total.wrapping_add(1);
        self.since_log += 1;
        self.samples.push_back(TaskSample { queue_ms, run_ms });
        if self.samples.len() > METRICS_WINDOW {
            self.samples.pop_front();
        }
        // Log the first few tasks individually (startup baseline) plus any
        // task that waited or ran long, while the periodic summary carries
        // the steady-state percentiles.
        if self.total <= 20 || queue_ms >= SLOW_QUEUE_MS || run_ms >= SLOW_RUN_MS {
            tracing::info!(
                target: "zpad::perf",
                pool,
                label = label.unwrap_or("task"),
                priority = priority.label(),
                queue_wait_ms = queue_ms,
                run_ms,
                completed = self.total,
                "task timing"
            );
        }
        if self.since_log >= METRICS_SUMMARY_EVERY {
            self.log_summary(pool);
        }
    }

    fn note_cancelled(&mut self) {
        if self.enabled {
            self.cancelled = self.cancelled.wrapping_add(1);
        }
    }

    fn note_dropped(&mut self) {
        if self.enabled {
            self.dropped = self.dropped.wrapping_add(1);
        }
    }

    fn log_summary(&mut self, pool: &'static str) {
        if self.samples.is_empty() {
            self.since_log = 0;
            return;
        }
        let mut queues: Vec<f32> = self.samples.iter().map(|sample| sample.queue_ms).collect();
        let mut runs: Vec<f32> = self.samples.iter().map(|sample| sample.run_ms).collect();
        queues.sort_by(f32::total_cmp);
        runs.sort_by(f32::total_cmp);
        tracing::info!(
            target: "zpad::perf",
            pool,
            samples = self.samples.len(),
            total_tasks = self.total,
            queue_p50_ms = percentile(&queues, 0.50),
            queue_p95_ms = percentile(&queues, 0.95),
            queue_max_ms = *queues.last().unwrap_or(&0.0),
            run_p50_ms = percentile(&runs, 0.50),
            run_p95_ms = percentile(&runs, 0.95),
            run_max_ms = *runs.last().unwrap_or(&0.0),
            cancelled = self.cancelled,
            dropped = self.dropped,
            "task queue summary"
        );
        self.since_log = 0;
    }
}

fn percentile(values: &[f32], fraction: f32) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let index = ((values.len() - 1) as f32 * fraction).round() as usize;
    values[index.min(values.len() - 1)]
}

impl Pool {
    fn new(name: &'static str, max: usize, background_limit: usize) -> Self {
        Self {
            name,
            state: Mutex::new(State {
                queues: std::array::from_fn(|_| VecDeque::new()),
                keys: HashMap::new(),
                queued_total: 0,
                background_queued: 0,
                threads: 0,
                idle: 0,
                next_seq: 0,
            }),
            ready: Condvar::new(),
            max,
            keep_alive: KEEP_ALIVE,
            background_limit,
            metrics: Mutex::new(Metrics::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn metrics(&self) -> std::sync::MutexGuard<'_, Metrics> {
        self.metrics.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn enqueue(&'static self, mut task: QueuedTask) {
        let mut dropped: Option<QueuedTask> = None;
        let spawn = {
            let mut state = self.lock();
            state.next_seq = state.next_seq.wrapping_add(1);
            task.seq = state.next_seq;
            if let Some(key) = task.key.clone()
                && let Some((_old_seq, old_cancel)) =
                    state.keys.insert(key, (task.seq, task.cancel.clone()))
                && let Some(cancel) = old_cancel
            {
                // An already running task with this key may still be
                // working; asking it to stop cooperatively is best effort.
                cancel.store(true, Ordering::Relaxed);
            }
            let is_background = task.priority == Priority::Background;
            if is_background && state.background_queued >= self.background_limit {
                let index = Priority::Background.index();
                if let Some(old) = state.queues[index].pop_front() {
                    state.background_queued -= 1;
                    state.queued_total -= 1;
                    if let Some(key) = &old.key
                        && state.keys.get(key).is_some_and(|(seq, _)| *seq == old.seq)
                    {
                        state.keys.remove(key);
                    }
                    dropped = Some(old);
                }
            }
            if is_background {
                state.background_queued += 1;
            }
            state.queued_total += 1;
            state.queues[task.priority.index()].push_back(task);
            if state.queued_total <= state.idle {
                self.ready.notify_one();
                false
            } else if state.threads < self.max {
                state.threads += 1;
                true
            } else {
                false
            }
        };
        if let Some(old) = dropped {
            self.discard(old, true);
        }
        if spawn {
            self.spawn_worker();
        }
    }

    fn spawn_worker(&'static self) {
        let spawned = thread::Builder::new()
            .name(self.name.to_string())
            .spawn(move || self.work());
        if spawned.is_err() {
            let fallback: Vec<QueuedTask> = {
                let mut state = self.lock();
                state.threads -= 1;
                if state.threads == 0 {
                    let mut tasks = Vec::new();
                    for priority in (0..3).rev() {
                        while let Some(task) = state.queues[priority].pop_front() {
                            if task.priority == Priority::Background {
                                state.background_queued -= 1;
                            }
                            state.queued_total -= 1;
                            tasks.push(task);
                        }
                    }
                    state.keys.clear();
                    tasks
                } else {
                    Vec::new()
                }
            };
            for task in fallback {
                let QueuedTask { run, cancel, .. } = task;
                if cancel
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Relaxed))
                {
                    continue;
                }
                (run)();
            }
        }
    }

    fn discard(&self, task: QueuedTask, dropped: bool) {
        let QueuedTask {
            run: _,
            skip,
            cancel,
            label,
            key,
            priority,
            ..
        } = task;
        if let Some(cancel) = &cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(skip) = skip {
            (skip)();
        }
        let mut metrics = self.metrics();
        if dropped {
            metrics.note_dropped();
        } else {
            metrics.note_cancelled();
        }
        if metrics.enabled {
            let name = label.unwrap_or_else(|| key.as_deref().unwrap_or("task"));
            tracing::debug!(
                target: "zpad::perf",
                pool = self.name,
                label = name,
                priority = priority.label(),
                dropped,
                "task skipped"
            );
        }
    }

    fn work(&'static self) {
        struct Leave<'a>(&'a Pool);
        impl Drop for Leave<'_> {
            fn drop(&mut self) {
                self.0.lock().threads -= 1;
            }
        }
        let leave = Leave(self);
        loop {
            let mut state = self.lock();
            let task = loop {
                let mut chosen = None;
                for priority in (0..3).rev() {
                    if let Some(task) = state.queues[priority].pop_front() {
                        if task.priority == Priority::Background {
                            state.background_queued -= 1;
                        }
                        state.queued_total -= 1;
                        chosen = Some(task);
                        break;
                    }
                }
                if let Some(task) = chosen {
                    let superseded = task.key.as_ref().is_some_and(
                        |key| !matches!(state.keys.get(key), Some((seq, _)) if *seq == task.seq),
                    );
                    let cancelled = task
                        .cancel
                        .as_ref()
                        .is_some_and(|flag| flag.load(Ordering::Relaxed));
                    if superseded || cancelled {
                        drop(state);
                        self.discard(task, false);
                        state = self.lock();
                        continue;
                    }
                    break task;
                }
                state.idle += 1;
                let (next, waited) = self
                    .ready
                    .wait_timeout(state, self.keep_alive)
                    .unwrap_or_else(PoisonError::into_inner);
                state = next;
                state.idle -= 1;
                if waited.timed_out() && state.queued_total == 0 {
                    state.threads -= 1;
                    drop(state);
                    std::mem::forget(leave);
                    return;
                }
            };
            drop(state);
            let QueuedTask {
                submitted,
                priority,
                label,
                key,
                run,
                cancel: _,
                skip: _,
                seq,
            } = task;
            let started = Instant::now();
            let queue_wait = started.duration_since(submitted);
            (run)();
            let run_time = started.elapsed();
            if let Some(key) = &key {
                let mut state = self.lock();
                if state
                    .keys
                    .get(key)
                    .is_some_and(|(latest, _)| *latest == seq)
                {
                    state.keys.remove(key);
                }
            }
            let mut metrics = self.metrics();
            let label = label.or(key.as_deref());
            metrics.record(self.name, queue_wait, run_time, label, priority);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn test_task(
        priority: Priority,
        key: Option<&str>,
        cancel: Option<Arc<AtomicBool>>,
        run: impl FnOnce() + Send + 'static,
        skip: impl FnOnce() + Send + 'static,
    ) -> QueuedTask {
        let run: Task = Box::new(run);
        let skip: Task = Box::new(skip);
        QueuedTask {
            seq: 0,
            priority,
            key: key.map(str::to_string),
            cancel,
            label: None,
            submitted: Instant::now(),
            run,
            skip: Some(skip),
        }
    }

    fn wait_for_order(order: &Arc<Mutex<Vec<&'static str>>>, len: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if order.lock().unwrap().len() >= len {
                return;
            }
            assert!(Instant::now() < deadline, "tasks did not finish in time");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn interactive_tasks_complete_and_preserve_results() {
        let rx = submit(TaskLane::Interactive, || 6 * 7);
        let value = rx
            .recv_blocking()
            .expect("interactive worker should return a result");
        assert_eq!(value, 42);
    }

    #[test]
    fn blocking_task_does_not_starve_interactive_lane() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let blocking = submit(TaskLane::Blocking, move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("blocking worker should start");
        let interactive = submit(TaskLane::Interactive, || 7);
        assert_eq!(interactive.recv_blocking().expect("interactive result"), 7);
        release_tx.send(()).unwrap();
        blocking.recv_blocking().expect("blocking result");
    }

    #[test]
    fn priority_queue_runs_high_before_background() {
        let pool: &'static Pool = Box::leak(Box::new(Pool::new("test-priority", 1, 8)));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        pool.enqueue(test_task(
            Priority::Normal,
            None,
            None,
            move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            },
            || {},
        ));
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("blocker should start");
        let order = Arc::new(Mutex::new(Vec::new()));
        for (priority, label) in [
            (Priority::Background, "background"),
            (Priority::Normal, "normal"),
            (Priority::High, "high"),
        ] {
            let order = order.clone();
            pool.enqueue(test_task(
                priority,
                None,
                None,
                move || order.lock().unwrap().push(label),
                || {},
            ));
        }
        release_tx.send(()).unwrap();
        wait_for_order(&order, 3);
        assert_eq!(*order.lock().unwrap(), vec!["high", "normal", "background"]);
    }

    #[test]
    fn same_key_supersedes_queued_task_and_resolves_to_none() {
        let pool: &'static Pool = Box::leak(Box::new(Pool::new("test-keys", 1, 8)));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        pool.enqueue(test_task(
            Priority::Normal,
            None,
            None,
            move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            },
            || {},
        ));
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("blocker should start");

        let order = Arc::new(Mutex::new(Vec::new()));
        let (old_tx, old_rx) = async_channel::bounded::<Option<&'static str>>(1);
        let (new_tx, new_rx) = async_channel::bounded::<Option<&'static str>>(1);
        let (old_skip_tx, old_skip_rx) = mpsc::channel::<()>();

        let old_tx_run = old_tx.clone();
        let order_old = order.clone();
        pool.enqueue(QueuedTask {
            seq: 0,
            priority: Priority::Normal,
            key: Some("same".into()),
            cancel: None,
            label: None,
            submitted: Instant::now(),
            run: Box::new(move || {
                order_old.lock().unwrap().push("old");
                let _ = old_tx_run.send_blocking(Some("old"));
            }),
            skip: Some(Box::new(move || {
                let _ = old_skip_tx.send(());
                let _ = old_tx.send_blocking(None);
            })),
        });

        let new_tx_run = new_tx.clone();
        let order_new = order.clone();
        pool.enqueue(QueuedTask {
            seq: 0,
            priority: Priority::Normal,
            key: Some("same".into()),
            cancel: None,
            label: None,
            submitted: Instant::now(),
            run: Box::new(move || {
                order_new.lock().unwrap().push("new");
                let _ = new_tx_run.send_blocking(Some("new"));
            }),
            skip: Some(Box::new(move || {
                let _ = new_tx.send_blocking(None);
            })),
        });
        release_tx.send(()).unwrap();
        assert_eq!(new_rx.recv_blocking().unwrap(), Some("new"));
        assert!(old_skip_rx.recv_timeout(Duration::from_secs(5)).is_ok());
        assert_eq!(old_rx.recv_blocking().unwrap(), None);
        assert_eq!(*order.lock().unwrap(), vec!["new"]);
    }

    #[test]
    fn background_queue_limit_drops_oldest() {
        let pool: &'static Pool = Box::leak(Box::new(Pool::new("test-bg", 1, 2)));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        pool.enqueue(test_task(
            Priority::Normal,
            None,
            None,
            move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            },
            || {},
        ));
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("blocker should start");
        let order = Arc::new(Mutex::new(Vec::new()));
        let skipped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for label in ["one", "two", "three"] {
            let order = order.clone();
            let skipped = skipped.clone();
            pool.enqueue(test_task(
                Priority::Background,
                None,
                None,
                move || order.lock().unwrap().push(label),
                move || {
                    skipped.fetch_add(1, Ordering::Relaxed);
                },
            ));
        }
        release_tx.send(()).unwrap();
        wait_for_order(&order, 2);
        assert_eq!(*order.lock().unwrap(), vec!["two", "three"]);
        assert_eq!(skipped.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn pre_cancelled_task_skips_run_and_resolves_none() {
        let pool: &'static Pool = Box::leak(Box::new(Pool::new("test-cancel", 1, 8)));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        pool.enqueue(test_task(
            Priority::Normal,
            None,
            None,
            move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            },
            || {},
        ));
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("blocker should start");
        let cancel = Arc::new(AtomicBool::new(true));
        let (skip_tx, skip_rx) = mpsc::channel::<()>();
        let (result_tx, result_rx) = async_channel::bounded::<Option<u8>>(1);
        pool.enqueue(QueuedTask {
            seq: 0,
            priority: Priority::Normal,
            key: None,
            cancel: Some(cancel),
            label: None,
            submitted: Instant::now(),
            run: Box::new(|| panic!("cancelled task must not run")),
            skip: Some(Box::new(move || {
                let _ = skip_tx.send(());
                let _ = result_tx.send_blocking(None);
            })),
        });
        release_tx.send(()).unwrap();
        skip_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("cancelled task should be skipped");
        assert_eq!(result_rx.recv_blocking().unwrap(), None);
    }

    #[test]
    fn percentile_handles_boundaries() {
        let values = [1.0f32, 2.0, 3.0, 4.0, 5.0];
        assert_eq!(percentile(&values, 0.0), 1.0);
        assert_eq!(percentile(&values, 1.0), 5.0);
        assert_eq!(percentile(&values, 0.5), 3.0);
    }
}
