//! Repeatable engine benchmarks. They are ignored by default because the
//! 500k-line fixture is intentionally large.
//!
//! Run with:
//!   cargo test -p zpad-app --test perf_bench --release -- --ignored --nocapture

use std::time::{Duration, Instant};

use gpui::{AppContext as _, Focusable, TestAppContext, VisualTestContext, point, px};
use gpui_monaco::options::{
    EditorOptions, InlayHintsMode, MinimapOptions, OccurrencesHighlight, SemanticHighlighting,
    UnicodeHighlightOptions,
};
use gpui_monaco::{CodeEditor, TextModel};
use zpad_core::search::{SearchOptions, Searcher};

/// The options ZPad applies to a document of this size. Small files keep the
/// editor defaults; large ones get Monaco's large-file mode plus disabling
/// the whole-document scans (links, unicode, occurrences, minimap section
/// headers) that would otherwise dominate the first frame.
fn bench_options(text: &str) -> EditorOptions {
    let degrade = text.len() > 20 << 20;
    let mut options = EditorOptions {
        minimap: MinimapOptions {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    if degrade {
        options.folding = false;
        options.links = false;
        options.unicode_highlight = UnicodeHighlightOptions {
            non_basic_ascii: false,
            invisible_characters: false,
            ambiguous_characters: false,
            ..Default::default()
        };
        options.occurrences_highlight = OccurrencesHighlight::Off;
        options.selection_highlight = false;
        options.code_lens = false;
        options.inlay_hints.enabled = InlayHintsMode::Off;
        options.semantic_highlighting = SemanticHighlighting::Off;
        options.color_decorators = false;
        options.sticky_scroll.enabled = false;
        options.minimap.enabled = false;
    }
    options
}

fn setup<'a>(
    text: &str,
    cx: &'a mut TestAppContext,
) -> (gpui::Entity<CodeEditor>, &'a mut VisualTestContext) {
    let text = text.to_string();
    let options = bench_options(&text);
    let (editor, cx) = cx.add_window_view(|window, cx| {
        let model = cx.new(|_| TextModel::new(&text).with_uri("file:///bench.go"));
        let mut editor = CodeEditor::new(model, window, cx);
        editor.update_options(options, cx);
        editor
    });
    cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
    cx.run_until_parked();
    (editor, cx)
}

fn lines(count: usize) -> String {
    let mut text = String::with_capacity(count * 60);
    for index in 0..count {
        text.push_str(&format!(
            "line {index:06}  the quick brown fox jumps over the lazy dog  {}\n",
            index % 1000
        ));
    }
    text
}

#[gpui::test]
#[ignore]
fn performance_baseline(cx: &mut TestAppContext) {
    cx.update(gpui_monaco::init);
    cx.update(|cx| gpui_monaco::set_language_registry(cx, gpui_monaco_languages::registry()));
    let text = lines(500_000);
    println!("fixture: {} bytes, 500000 lines", text.len());

    let started = Instant::now();
    let (editor, cx) = setup(&text, cx);
    let open = started.elapsed();
    println!("open + first frame: {:.1} ms", open.as_secs_f64() * 1000.0);

    for _ in 0..5 {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }
    let started = Instant::now();
    for step in 0..200u32 {
        editor.update(cx, |editor, cx| {
            editor.set_scroll_position(point(px(0.), px(step as f32 * 24.)), cx)
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }
    let scroll = started.elapsed();
    println!(
        "200 scroll steps: {:.1} ms ({:.2} ms/step)",
        scroll.as_secs_f64() * 1000.0,
        scroll.as_secs_f64() * 1000.0 / 200.0
    );

    let started = Instant::now();
    for _ in 0..100 {
        cx.simulate_input("a");
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }
    let typing = started.elapsed();
    println!(
        "100 keystrokes + frame: {:.1} ms ({:.2} ms/key)",
        typing.as_secs_f64() * 1000.0,
        typing.as_secs_f64() * 1000.0 / 100.0
    );

    let started = Instant::now();
    let text = editor.read_with(cx, |editor, cx| editor.model().read(cx).text());
    println!(
        "text readback: {:.1} ms ({} bytes)",
        started.elapsed().as_secs_f64() * 1000.0,
        text.len()
    );
    let _ = Duration::from_secs(0);
}

/// The 50 MB search target: a full scan for a query that does not occur,
/// plus a capped scan with many hits. Both compile the query once, as the
/// search panel does across all open documents.
#[test]
#[ignore]
fn search_50mb() {
    let text = lines(850_000);
    println!(
        "search fixture: {:.1} MB, 850000 lines",
        text.len() as f64 / 1e6
    );
    let options = SearchOptions::default();
    for run in 1..=3 {
        let started = Instant::now();
        let searcher = Searcher::new("no-such-token-zz", options).unwrap();
        let hits = searcher.search(&text, 2000);
        let elapsed = started.elapsed();
        println!(
            "run {run}: no-hit full scan {:.1} ms ({} hits)",
            elapsed.as_secs_f64() * 1000.0,
            hits.len()
        );
    }
    let started = Instant::now();
    let searcher = Searcher::new("line", options).unwrap();
    let hits = searcher.search(&text, 2000);
    println!(
        "capped 'line' scan: {:.1} ms ({} hits)",
        started.elapsed().as_secs_f64() * 1000.0,
        hits.len()
    );
}
