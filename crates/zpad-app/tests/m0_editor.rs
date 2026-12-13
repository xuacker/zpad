//! M0 engine checks: the editor must accept text and IME, add cursors,
//! fold, and diff on Linux, all through gpui's test window.

use gpui::{
    AppContext as _, Entity, EntityInputHandler, Focusable, TestAppContext, VisualTestContext,
};
use gpui_monaco::cursor::Selection;
use gpui_monaco::text::PointUtf16;
use gpui_monaco::{CodeEditor, DiffEditor, TextModel};

fn setup<'a>(
    text: &str,
    cx: &'a mut TestAppContext,
) -> (Entity<CodeEditor>, &'a mut VisualTestContext) {
    cx.update(gpui_monaco::init);
    cx.update(|cx| gpui_monaco::set_language_registry(cx, gpui_monaco_languages::registry()));
    let text = text.to_string();
    let (editor, cx) = cx.add_window_view(|window, cx| {
        let model = cx.new(|_| TextModel::new(&text).with_uri("file:///a.rs"));
        CodeEditor::new(model, window, cx)
    });
    cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
    cx.run_until_parked();
    (editor, cx)
}

fn text(editor: &Entity<CodeEditor>, cx: &mut VisualTestContext) -> String {
    editor.read_with(cx, |editor, cx| editor.model().read(cx).text())
}

fn heads(editor: &Entity<CodeEditor>, cx: &mut VisualTestContext) -> Vec<(u32, u32)> {
    editor.read_with(cx, |editor, _| {
        editor
            .selections()
            .iter()
            .map(|s| s.head.to_monaco())
            .collect()
    })
}

#[gpui::test]
fn typing_and_undo(cx: &mut TestAppContext) {
    let (editor, cx) = setup("", cx);
    cx.simulate_input("hello");
    cx.simulate_keystrokes("enter");
    cx.simulate_input("世界");
    assert_eq!(text(&editor, cx), "hello\n世界");
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(text(&editor, cx), "hello");
    cx.simulate_keystrokes("secondary-shift-z");
    assert_eq!(text(&editor, cx), "hello\n世界");
}

#[gpui::test]
fn multi_cursor_select_next_occurrence(cx: &mut TestAppContext) {
    let (editor, cx) = setup("foo bar foo\nfoo", cx);
    cx.simulate_keystrokes("secondary-d secondary-d secondary-d");
    assert_eq!(heads(&editor, cx).len(), 3);
}

#[gpui::test]
fn folding_hides_rows(cx: &mut TestAppContext) {
    let (editor, cx) = setup("fn a() {\n    one\n    two\n}\nafter", cx);
    cx.run_until_parked();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    cx.simulate_keystrokes("down");
    editor.update(cx, |editor, cx| editor.fold(cx));
    cx.run_until_parked();
    let folds = editor.read_with(cx, |editor, cx| editor.collapsed_folds(cx));
    assert_eq!(folds.len(), 1, "{folds:?}");
    editor.update(cx, |editor, cx| editor.unfold(cx));
    cx.run_until_parked();
    assert!(
        editor
            .read_with(cx, |editor, cx| editor.collapsed_folds(cx))
            .is_empty()
    );
}

#[gpui::test]
fn ime_composition_commits(cx: &mut TestAppContext) {
    let (editor, cx) = setup("ab\nab", cx);
    editor.update(cx, |editor, cx| {
        editor.set_selections(
            &[
                Selection::collapsed(PointUtf16::new(0, 2)),
                Selection::collapsed(PointUtf16::new(1, 2)),
            ],
            cx,
        );
    });
    editor.update_in(cx, |editor, window, cx| {
        editor.replace_and_mark_text_in_range(None, "にほ", None, window, cx)
    });
    assert_eq!(text(&editor, cx), "abにほ\nabにほ");
    editor.update_in(cx, |editor, window, cx| {
        editor.replace_text_in_range(None, "日本", window, cx)
    });
    assert_eq!(text(&editor, cx), "ab日本\nab日本");
    assert_eq!(
        heads(&editor, cx),
        vec![(1, 5), (2, 5)],
        "1-based Monaco positions"
    );
}

#[gpui::test]
fn diff_editor_computes_changes(cx: &mut TestAppContext) {
    cx.update(gpui_monaco::init);
    let (diff, cx) = cx.add_window_view(|window, cx| {
        let original = cx.new(|_| TextModel::new("a\nb\nc\nd"));
        let modified = cx.new(|_| TextModel::new("a\nx\ny\nb\nc"));
        DiffEditor::new(original, modified, window, cx)
    });
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let changes = diff.read_with(cx, |diff, _| {
        diff.diff()
            .map(|diff| diff.changes.len())
            .unwrap_or_default()
    });
    assert_eq!(changes, 2);
}

#[gpui::test]
fn find_finds_matches_and_scrolls(cx: &mut TestAppContext) {
    let text: String = (0..100).map(|i| format!("foo line {i}\n")).collect();
    let (editor, cx) = setup(&text, cx);
    cx.simulate_keystrokes("secondary-f");
    cx.simulate_keystrokes("secondary-a");
    cx.simulate_input("foo");
    cx.run_until_parked();
    assert_eq!(
        editor.read_with(cx, |editor, _| editor.find_matches_count()),
        100
    );
    editor.update(cx, |editor, cx| {
        editor.set_scroll_position(gpui::point(gpui::px(0.), gpui::px(120.)), cx)
    });
    cx.run_until_parked();
    assert_eq!(
        editor.read_with(cx, |editor, _| editor.scroll_position().y),
        gpui::px(120.)
    );
}
