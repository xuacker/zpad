//! Background task lanes for ZPad.
//!
//! Interactive compute (diff/history decoding, Markdown parsing, filtering,
//! outline parsing) shares a small bounded worker pool so bursts cannot
//! oversubscribe the machine or delay the UI thread. Uncancellable blocking
//! work (Git subprocesses, formatter processes, network downloads) gets a
//! dedicated thread per task, mirroring `winc-editor`'s split between its
//! file pool and `spawn_blocking`: a slow subprocess must never occupy the
//! pool used by visible UI work.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, OnceLock, PoisonError};
use std::thread;

/// Maximum number of workers in the interactive compute pool.
const INTERACTIVE_THREADS: usize = 4;
/// Idle workers exit after this long; work bursts normally arrive within a
/// few seconds, and idle threads should not retain stacks indefinitely.
const KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskLane {
    /// CPU/file work whose result feeds the visible UI. May be cancelled by
    /// the caller through its own generation/atomic checks.
    Interactive,
    /// Subprocesses, network calls and other potentially unbounded waits.
    Blocking,
}

type Task = Box<dyn FnOnce() + Send + 'static>;

/// Submit `job` to `lane` and receive its result asynchronously.
pub fn submit<R: Send + 'static>(
    lane: TaskLane,
    job: impl FnOnce() -> R + Send + 'static,
) -> async_channel::Receiver<R> {
    let (tx, rx) = async_channel::bounded(1);
    let task = Box::new(move || {
        let value = job();
        let _ = tx.send_blocking(value);
    });
    match lane {
        TaskLane::Interactive => pool().spawn(task),
        TaskLane::Blocking => spawn_blocking(task),
    }
    rx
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

/// Runs a detached job on `lane`, for workers that report progress through
/// their own channel rather than a single return value.
pub fn spawn(lane: TaskLane, job: impl FnOnce() + Send + 'static) {
    let task: Task = Box::new(job);
    match lane {
        TaskLane::Interactive => pool().spawn(task),
        TaskLane::Blocking => spawn_blocking(task),
    }
}

fn pool() -> &'static Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    POOL.get_or_init(|| Pool::new(INTERACTIVE_THREADS, KEEP_ALIVE))
}

/// Runs a job on a dedicated thread so blocking I/O or a subprocess cannot
/// starve the interactive pool. Falls back to the pool if the OS refuses a
/// new thread.
fn spawn_blocking(task: Task) {
    let slot = std::sync::Arc::new(Mutex::new(Some(task)));
    let theirs = slot.clone();
    let spawned = thread::Builder::new()
        .name("zpad-blocking".into())
        .spawn(move || {
            let task = theirs.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(task) = task {
                task();
            }
        });
    if spawned.is_err()
        && let Some(task) = slot.lock().unwrap_or_else(PoisonError::into_inner).take()
    {
        pool().spawn(task);
    }
}

struct Pool {
    state: Mutex<State>,
    ready: Condvar,
    max: usize,
    keep_alive: std::time::Duration,
}

struct State {
    queue: VecDeque<Task>,
    threads: usize,
    idle: usize,
}

impl Pool {
    const fn new(max: usize, keep_alive: std::time::Duration) -> Self {
        Self {
            state: Mutex::new(State {
                queue: VecDeque::new(),
                threads: 0,
                idle: 0,
            }),
            ready: Condvar::new(),
            max,
            keep_alive,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn spawn(&'static self, task: Task) {
        let mut state = self.lock();
        state.queue.push_back(task);
        if state.queue.len() <= state.idle {
            self.ready.notify_one();
            return;
        }
        if state.threads >= self.max {
            return;
        }
        state.threads += 1;
        drop(state);
        let spawned = thread::Builder::new()
            .name("zpad-interactive".into())
            .spawn(move || self.work());
        if spawned.is_err() {
            let mut state = self.lock();
            state.threads -= 1;
            if state.threads == 0 {
                let queued: Vec<Task> = state.queue.drain(..).collect();
                drop(state);
                for task in queued {
                    task();
                }
            }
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
                if let Some(task) = state.queue.pop_front() {
                    break task;
                }
                state.idle += 1;
                let (next, waited) = self
                    .ready
                    .wait_timeout(state, self.keep_alive)
                    .unwrap_or_else(PoisonError::into_inner);
                state = next;
                state.idle -= 1;
                if waited.timed_out() && state.queue.is_empty() {
                    state.threads -= 1;
                    drop(state);
                    std::mem::forget(leave);
                    return;
                }
            };
            drop(state);
            task();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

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
}
