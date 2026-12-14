//! P1 large-file acceptance benchmark.
//!
//! Generate the 1 GiB fixture with:
//!   python3 - <<'PY'
//!   path = "/tmp/zpad-1gb.txt"
//!   with open(path, "wb") as f:
//!       i = 0
//!       while f.tell() < (1 << 30):
//!           f.write(f"line {i:09d}  the quick brown fox jumps over the lazy dog\n".encode())
//!           i += 1
//!   PY
//!
//! Run with:
//!   ZPAD_1GB_FILE=/tmp/zpad-1gb.txt \
//!     cargo test -p zpad-text --release --test large_file -- --ignored --nocapture

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use zpad_text::{DEFAULT_BLOCK_SIZE, LineIndex, MmapDocument};

fn proc_status_kb(key: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        line.strip_prefix(key)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|value| value.parse().ok())
    })
}

fn pss_kb() -> Option<u64> {
    let smaps = std::fs::read_to_string("/proc/self/smaps_rollup").ok()?;
    smaps.lines().find_map(|line| {
        line.strip_prefix("Pss:")
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|value| value.parse().ok())
    })
}

fn p95(samples: &mut [Duration]) -> Duration {
    samples.sort_unstable();
    samples[(samples.len() * 95).div_ceil(100).saturating_sub(1)]
}

fn mb(kb: Option<u64>) -> String {
    kb.map(|kb| format!("{:.1} MiB", kb as f64 / 1024.0))
        .unwrap_or_else(|| "?".into())
}

#[test]
#[ignore]
fn large_file_p1() {
    let path = std::env::var_os("ZPAD_1GB_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/zpad-1gb.txt"));
    if !path.is_file() {
        eprintln!("skip: 1 GiB fixture missing at {}", path.display());
        return;
    }

    let started = Instant::now();
    let doc = Arc::new(MmapDocument::open(&path).expect("open 1 GiB file"));
    let open = started.elapsed();
    println!(
        "1 GiB open (mmap): {:.2} ms; file_len={} text_len={} rss={}",
        open.as_secs_f64() * 1000.0,
        doc.file_len(),
        doc.len(),
        mb(proc_status_kb("VmRSS:")),
    );

    let started = Instant::now();
    let first = doc.first_lines(100, 4096).expect("first 100 lines");
    let first_screen = started.elapsed();
    assert_eq!(first.len(), 100);
    println!(
        "first 100 lines: {:.2} ms; first={:?} last={:?} rss={}",
        first_screen.as_secs_f64() * 1000.0,
        first.first().map(String::as_str).unwrap_or(""),
        first.last().map(String::as_str).unwrap_or(""),
        mb(proc_status_kb("VmRSS:")),
    );

    let started = Instant::now();
    let index: LineIndex = MmapDocument::spawn_line_index(doc.snapshot(), DEFAULT_BLOCK_SIZE)
        .join()
        .expect("index thread");
    let index_time = started.elapsed();
    println!(
        "line index: {:.1} ms; lines={} blocks={} index_heap={:.1} KiB rss={} pss={}",
        index_time.as_secs_f64() * 1000.0,
        index.line_count(),
        index.block_count(),
        index.memory_bytes() as f64 / 1024.0,
        mb(proc_status_kb("VmRSS:")),
        mb(pss_kb()),
    );

    // Random line jumps: find the line and materialize its text.
    let mut state = 0x1234_5678_9abc_def0u64;
    let mut samples = Vec::with_capacity(1000);
    let mut bytes = 0usize;
    for _ in 0..1000 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        let line = state % index.line_count();
        let started = Instant::now();
        let range = doc.line_range(&index, line).expect("line range");
        let text = doc.text(range).expect("line text");
        samples.push(started.elapsed());
        bytes += text.len();
    }
    println!(
        "random line jump: p95={:.3} ms avg_bytes={}",
        p95(&mut samples).as_secs_f64() * 1000.0,
        bytes / 1000
    );

    // Forty visible rows, the amount the virtual view asks for in one frame.
    let mut samples = Vec::with_capacity(200);
    let visible = 40usize;
    for _ in 0..200 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        let line = state % (index.line_count().saturating_sub(visible as u64) + 1);
        let started = Instant::now();
        let ranges = doc.line_ranges(&index, line, visible);
        for range in ranges {
            let _ = doc.text(range).expect("visible line");
        }
        samples.push(started.elapsed());
    }
    println!(
        "40 visible rows: p95={:.3} ms",
        p95(&mut samples).as_secs_f64() * 1000.0
    );

    // Offset -> line conversions, the other half of the coordinate service.
    let mut samples = Vec::with_capacity(1000);
    for _ in 0..1000 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        let offset = state % (doc.len() + 1);
        let started = Instant::now();
        let line = doc.line_of_offset(&index, offset).expect("offset line");
        assert!(line < index.line_count());
        samples.push(started.elapsed());
    }
    println!(
        "offset -> line: p95={:.3} ms",
        p95(&mut samples).as_secs_f64() * 1000.0
    );

    println!(
        "final memory: rss={} peak={} pss={}",
        mb(proc_status_kb("VmRSS:")),
        mb(proc_status_kb("VmHWM:")),
        mb(pss_kb()),
    );
}
