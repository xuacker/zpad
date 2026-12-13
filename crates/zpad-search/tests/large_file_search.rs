//! P2 search benchmark over the 1 GiB snapshot, without copying the text.
//!
//! Run with:
//!   ZPAD_1GB_FILE=/tmp/zpad-1gb.txt \
//!     cargo test -p zpad-search --release --test large_file_search -- \
//!       --ignored --nocapture

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use zpad_search::{SearchOptions, SearchQuery, search};
use zpad_text::MmapDocument;

fn mb(key: &str) -> String {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return "?".into();
    };
    status
        .lines()
        .find(|line| line.starts_with(key))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse::<u64>().ok())
        .map(|kb| format!("{:.1} MiB", kb as f64 / 1024.0))
        .unwrap_or_else(|| "?".into())
}

fn time(label: &str, f: impl FnOnce() -> usize) {
    let started = Instant::now();
    let hits = f();
    println!(
        "{label}: {:.1} ms ({hits} hits); rss={}",
        started.elapsed().as_secs_f64() * 1000.0,
        mb("VmRSS:"),
    );
}

#[test]
#[ignore]
fn large_file_search_p2() {
    let path = std::env::var_os("ZPAD_1GB_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/zpad-1gb.txt"));
    if !path.is_file() {
        eprintln!("skip: 1 GiB fixture missing at {}", path.display());
        return;
    }
    let doc = Arc::new(MmapDocument::open(&path).expect("open 1 GiB file"));
    let cancel = AtomicBool::new(false);
    println!(
        "snapshot version={} len={} rss={}",
        doc.version(),
        doc.len(),
        mb("VmRSS:")
    );

    let literal = SearchQuery::Literal("no-such-token-zz".into());
    time("literal no-hit, 3 runs", || {
        let mut hits = 0;
        for _ in 0..3 {
            let outcome = search(&doc, &literal, SearchOptions::default(), 2000, &cancel).unwrap();
            assert!(outcome.is_current(&doc));
            assert!(outcome.hits.is_empty());
            assert!(!outcome.cancelled);
            hits += outcome.hits.len();
        }
        hits
    });

    let mut patterns = Vec::with_capacity(100);
    for index in 0..100 {
        patterns.push(format!("no-such-pattern-{index:03}"));
    }
    let any_of = SearchQuery::AnyOf(patterns);
    time("Aho-Corasick 100 patterns no-hit", || {
        search(&doc, &any_of, SearchOptions::default(), 2000, &cancel)
            .unwrap()
            .hits
            .len()
    });

    let regex = SearchQuery::Regex("no-such-[0-9]{9}".into());
    time("regex no-hit", || {
        search(&doc, &regex, SearchOptions::default(), 2000, &cancel)
            .unwrap()
            .hits
            .len()
    });

    let frequent = SearchQuery::Literal("lazy dog".into());
    time("literal capped at 2000", || {
        let outcome = search(&doc, &frequent, SearchOptions::default(), 2000, &cancel).unwrap();
        assert_eq!(outcome.hits.len(), 2000);
        assert!(outcome.truncated);
        outcome.hits.len()
    });

    // Cancellation latency: stop a full 1 GiB literal scan from another
    // thread and measure when it actually returns.
    let snapshot = Arc::clone(&doc);
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel_from_main = Arc::clone(&cancelled);
    let started = Instant::now();
    let worker = std::thread::spawn(move || {
        search(
            &snapshot,
            &SearchQuery::Literal("no-such-token-zz".into()),
            SearchOptions::default(),
            2000,
            &cancelled,
        )
        .unwrap()
    });
    std::thread::sleep(Duration::from_millis(10));
    cancel_from_main.store(true, Ordering::Relaxed);
    let outcome = worker.join().unwrap();
    println!(
        "cancel full scan: {:.1} ms; cancelled={} hits={}",
        started.elapsed().as_secs_f64() * 1000.0,
        outcome.cancelled,
        outcome.hits.len()
    );
    assert!(outcome.cancelled);

    println!("final memory: rss={} peak={}", mb("VmRSS:"), mb("VmHWM:"));
}
