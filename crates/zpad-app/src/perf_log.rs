//! Opt-in timing logs for the performance work (`ZPAD_PERF=1` or
//! `ZPAD_SYNC_IO_LOG=1`).
//!
//! The existing `ZPAD_PERF` probe measures input-to-frame latency and
//! `ZPAD_FRAME_LOG` records frame pacing. This module adds the missing
//! pieces: per-call timings for work that may run synchronously on the UI
//! thread (startup recovery, snippet saves, Qem identity sampling and
//! transaction journaling, EditorConfig resolution, synchronous opens).
//!
//! Every helper is a cheap environment check when disabled; the check is
//! cached in a `OnceLock` because the variables are process-wide flags.

use std::sync::OnceLock;
use std::time::Duration;

fn env_flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| {
        let value = value.to_string_lossy();
        !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false")
    })
}

/// True when either the latency probe or the dedicated sync-I/O log is on.
pub fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| env_flag("ZPAD_PERF") || env_flag("ZPAD_SYNC_IO_LOG"))
}

/// Logs one synchronous/blocking operation with its wall time.
pub fn log_sync_io(label: &str, elapsed: Duration, detail: impl std::fmt::Display) {
    if enabled() {
        let elapsed_ms = elapsed.as_secs_f64() * 1000.0;
        tracing::info!(
            target: "zpad::perf",
            label,
            elapsed_ms,
            detail = %detail,
            "perf sync_io"
        );
    }
}
