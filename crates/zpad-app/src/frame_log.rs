//! Opt-in (`ZPAD_FRAME_LOG=1`) frame pacing log modelled on winc's
//! `WINC_FRAME_LOG`:
//!
//! - `shell_ms`: time spent inside `ZPad::render` building/prepainting the
//!   element tree on the UI thread.
//! - `cycle_ms`: render start to the next GPUI frame boundary (layout, paint,
//!   present wait and frame scheduling). GPUI does not expose the split
//!   between those phases publicly; `ZPAD_PERF=1` supplies editor paint times.
//! - `interval_ms`: time between consecutive frame boundaries, so a stalled
//!   vsync or an idle coalesced frame is visible separately from a slow shell.
//!
//! Boundary callbacks are only registered by a rendered frame and never
//! re-register themselves, so the log does not keep an idle window awake.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

const WINDOW_SAMPLES: usize = 512;
const ACTIVITY_IDLE: Duration = Duration::from_millis(120);

pub(crate) struct FrameLog {
    enabled: bool,
    budget_ms: f32,
    frames: u64,
    pending_render_start: Option<Instant>,
    pending_shell_ms: Option<f32>,
    boundary_scheduled: bool,
    samples: VecDeque<Sample>,
    last_boundary: Option<Instant>,
    last_boundary_frames: u64,
    boundary_inputs: u32,
    pending_inputs: u32,
    input_events: u64,
    coalesced_inputs: u64,
    unrendered_input_frames: u64,
    unrendered_no_draw: u64,
    unrendered_inactive: u64,
    inactive_boundaries: u64,
    skipped_estimate: u64,
    inactive_skipped_estimate: u64,
    slow_frames: u64,
    samples_since_log: usize,
    deferred_jobs: u64,
    last_activity: Option<Instant>,
}

struct Sample {
    shell_ms: f32,
    cycle_ms: f32,
    interval_ms: f32,
    slow: bool,
}

impl FrameLog {
    pub(crate) fn new() -> Self {
        let enabled = std::env::var_os("ZPAD_FRAME_LOG").is_some_and(|value| {
            let value = value.to_string_lossy();
            !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false")
        });
        let budget_ms = std::env::var("ZPAD_FRAME_BUDGET_MS")
            .ok()
            .and_then(|value| value.parse::<f32>().ok())
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(16.7);
        Self {
            enabled,
            budget_ms,
            frames: 0,
            pending_render_start: None,
            pending_shell_ms: None,
            boundary_scheduled: false,
            samples: VecDeque::with_capacity(WINDOW_SAMPLES),
            last_boundary: None,
            last_boundary_frames: 0,
            boundary_inputs: 0,
            pending_inputs: 0,
            input_events: 0,
            coalesced_inputs: 0,
            unrendered_input_frames: 0,
            unrendered_no_draw: 0,
            unrendered_inactive: 0,
            inactive_boundaries: 0,
            skipped_estimate: 0,
            inactive_skipped_estimate: 0,
            slow_frames: 0,
            samples_since_log: 0,
            deferred_jobs: 0,
            last_activity: None,
        }
    }

    /// Records an input event (key or wheel). Used both for coalescing stats
    /// and to keep background UI installs deferred while the user interacts.
    pub(crate) fn note_input(&mut self) {
        self.last_activity = Some(Instant::now());
        if !self.enabled {
            return;
        }
        self.input_events = self.input_events.wrapping_add(1);
        self.pending_inputs = self.pending_inputs.saturating_add(1);
    }

    pub(crate) fn note_deferred_job(&mut self) {
        if self.enabled {
            self.deferred_jobs = self.deferred_jobs.wrapping_add(1);
        }
    }

    pub(crate) fn interaction_busy(&self) -> bool {
        self.last_activity
            .is_some_and(|at| at.elapsed() < ACTIVITY_IDLE)
    }

    /// Starts measuring a render. Returns true when the caller should register
    /// a one-shot next-frame callback for [`Self::finish_boundary`].
    pub(crate) fn begin_render(&mut self, started: Instant) -> bool {
        if !self.enabled {
            return false;
        }
        self.frames = self.frames.wrapping_add(1);
        self.pending_render_start = Some(started);
        if self.boundary_scheduled {
            return false;
        }
        self.boundary_scheduled = true;
        true
    }

    pub(crate) fn finish_render(&mut self, shell: Duration) {
        if !self.enabled {
            return;
        }
        self.pending_shell_ms = Some(shell.as_secs_f32() * 1000.0);
    }

    /// Runs at the next GPUI frame boundary. Evaluates whether the inputs
    /// queued for the frame that just started were serviced (a render ran),
    /// then stores the cycle sample for the frame that scheduled this
    /// callback and logs a window summary every 300 samples.
    pub(crate) fn finish_boundary(&mut self, now: Instant, active: bool) {
        if !self.enabled {
            self.boundary_scheduled = false;
            return;
        }
        self.boundary_scheduled = false;
        if !active {
            self.inactive_boundaries = self.inactive_boundaries.wrapping_add(1);
        }
        if self.last_boundary.is_some() {
            if self.boundary_inputs > 0 && self.frames == self.last_boundary_frames {
                self.unrendered_input_frames = self.unrendered_input_frames.wrapping_add(1);
                if active {
                    self.unrendered_no_draw = self.unrendered_no_draw.wrapping_add(1);
                } else {
                    self.unrendered_inactive = self.unrendered_inactive.wrapping_add(1);
                }
            } else if self.boundary_inputs > 1 {
                self.coalesced_inputs = self
                    .coalesced_inputs
                    .wrapping_add(u64::from(self.boundary_inputs - 1));
            }
        }

        let shell_ms = self.pending_shell_ms.take().unwrap_or(0.0);
        let render_start = self.pending_render_start.take();
        let interval_ms = self
            .last_boundary
            .map(|last| now.duration_since(last).as_secs_f32() * 1000.0);
        if let Some(render_start) = render_start {
            let cycle_ms = now.duration_since(render_start).as_secs_f32() * 1000.0;
            // `cycle_ms` includes the present/vsync wait on top of shell work,
            // so a normal 60 Hz frame already sits near the budget. Allow
            // 3 ms of jitter before flagging a missed frame.
            let slow = cycle_ms > self.budget_ms + 3.0;
            if slow {
                self.slow_frames = self.slow_frames.wrapping_add(1);
            }
            // Intervals after an idle gap (or a stalled minimized window)
            // are not active-frame skips; only attribute regular active
            // bursts within a plausible multi-frame stall window.
            if let Some(interval_ms) = interval_ms
                && interval_ms > self.budget_ms
                && interval_ms <= self.budget_ms * 8.0
            {
                let skipped = ((interval_ms / self.budget_ms).floor() as u64).saturating_sub(1);
                if active {
                    self.skipped_estimate = self.skipped_estimate.wrapping_add(skipped);
                } else {
                    self.inactive_skipped_estimate =
                        self.inactive_skipped_estimate.wrapping_add(skipped);
                }
            }
            self.samples.push_back(Sample {
                shell_ms,
                cycle_ms,
                interval_ms: interval_ms.unwrap_or(0.0),
                slow,
            });
            if self.samples.len() > WINDOW_SAMPLES {
                self.samples.pop_front();
            }
            self.samples_since_log += 1;
            if self.samples_since_log >= 300 {
                self.samples_since_log = 0;
                self.log_summary();
            }
        }

        self.last_boundary = Some(now);
        self.last_boundary_frames = self.frames;
        self.boundary_inputs = self.pending_inputs;
        self.pending_inputs = 0;
    }

    fn log_summary(&self) {
        if self.samples.is_empty() {
            return;
        }
        let mut shells: Vec<f32> = self.samples.iter().map(|sample| sample.shell_ms).collect();
        let mut cycles: Vec<f32> = self.samples.iter().map(|sample| sample.cycle_ms).collect();
        let mut intervals: Vec<f32> = self
            .samples
            .iter()
            .map(|sample| sample.interval_ms)
            .collect();
        for values in [&mut shells, &mut cycles, &mut intervals] {
            values.sort_by(f32::total_cmp);
        }
        let pct = |values: &[f32], fraction: f32| -> f32 {
            if values.is_empty() {
                return 0.0;
            }
            let index = ((values.len() - 1) as f32 * fraction).round() as usize;
            values[index.min(values.len() - 1)]
        };
        let slow_frames = self.samples.iter().filter(|sample| sample.slow).count();
        tracing::info!(
            samples = self.samples.len(),
            frames = self.frames,
            budget_ms = self.budget_ms,
            shell_p50_ms = pct(&shells, 0.50),
            shell_p95_ms = pct(&shells, 0.95),
            shell_max_ms = *shells.last().unwrap_or(&0.0),
            cycle_p50_ms = pct(&cycles, 0.50),
            cycle_p95_ms = pct(&cycles, 0.95),
            cycle_max_ms = *cycles.last().unwrap_or(&0.0),
            interval_p50_ms = pct(&intervals, 0.50),
            interval_p95_ms = pct(&intervals, 0.95),
            interval_max_ms = *intervals.last().unwrap_or(&0.0),
            slow_frames,
            slow_frames_total = self.slow_frames,
            skipped_estimate = self.skipped_estimate,
            inactive_skipped_estimate = self.inactive_skipped_estimate,
            inactive_boundaries = self.inactive_boundaries,
            input_events = self.input_events,
            coalesced_inputs = self.coalesced_inputs,
            unrendered_input_frames = self.unrendered_input_frames,
            unrendered_no_draw = self.unrendered_no_draw,
            unrendered_inactive = self.unrendered_inactive,
            deferred_jobs = self.deferred_jobs,
            "frame log"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled_log() -> FrameLog {
        let mut log = FrameLog::new();
        log.enabled = true;
        log.budget_ms = 16.7;
        log
    }

    #[test]
    fn measures_shell_cycle_interval_and_slow_frames() {
        let mut log = enabled_log();
        let t0 = Instant::now();
        assert!(log.begin_render(t0));
        assert!(!log.begin_render(t0));
        log.finish_render(Duration::from_millis(2));
        let boundary = t0 + Duration::from_millis(20);
        log.finish_boundary(boundary, true);
        assert_eq!(log.samples.len(), 1);
        let sample = log.samples.front().unwrap();
        assert!((sample.shell_ms - 2.0).abs() < 0.01);
        assert!((sample.cycle_ms - 20.0).abs() < 0.01);
        assert!(sample.slow);
        assert_eq!(log.slow_frames, 1);
    }

    #[test]
    fn counts_input_coalescing_and_unrendered_frames() {
        let mut log = enabled_log();
        let t0 = Instant::now();
        log.note_input();
        log.note_input();
        assert!(log.begin_render(t0));
        log.finish_render(Duration::from_millis(1));
        // Frame boundary captures the two pending inputs for the frame it
        // starts; no render ran during the previous empty frame, so this is
        // not yet counted as unrendered.
        log.finish_boundary(t0 + Duration::from_millis(10), true);
        assert_eq!(log.boundary_inputs, 2);
        assert_eq!(log.unrendered_input_frames, 0);
        // Next boundary with no additional render: the frame that was given
        // the inputs never drew.
        log.finish_boundary(t0 + Duration::from_millis(20), true);
        assert_eq!(log.unrendered_input_frames, 1);
        assert_eq!(log.unrendered_no_draw, 1);
    }

    #[test]
    fn idle_gap_does_not_count_as_skipped_frames() {
        let mut log = enabled_log();
        let t0 = Instant::now();
        assert!(log.begin_render(t0));
        log.finish_render(Duration::from_millis(1));
        log.finish_boundary(t0 + Duration::from_millis(10), true);
        assert!(log.begin_render(t0 + Duration::from_millis(1000)));
        log.finish_render(Duration::from_millis(1));
        log.finish_boundary(t0 + Duration::from_millis(1016), true);
        assert_eq!(log.skipped_estimate, 0);
        assert_eq!(log.inactive_skipped_estimate, 0);
    }

    #[test]
    fn records_inactive_skip_reason_and_activity_window() {
        let mut log = enabled_log();
        let t0 = Instant::now();
        log.last_activity = Some(Instant::now());
        assert!(log.interaction_busy());
        log.last_activity = Some(Instant::now() - Duration::from_millis(200));
        assert!(!log.interaction_busy());

        assert!(log.begin_render(t0));
        log.finish_render(Duration::from_millis(1));
        log.finish_boundary(t0 + Duration::from_millis(10), false);
        assert_eq!(log.inactive_boundaries, 1);
        assert!(log.begin_render(t0 + Duration::from_millis(11)));
        log.finish_render(Duration::from_millis(1));
        log.finish_boundary(t0 + Duration::from_millis(61), false);
        assert_eq!(log.inactive_skipped_estimate, 2);
    }
}
