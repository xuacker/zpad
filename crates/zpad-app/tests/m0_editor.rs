//! M0 engine checks: the editor must accept text and IME, add cursors,
//! fold, and diff on Linux, all through gpui's test window.

use gpui::{
    AppContext as _, Entity, EntityInputHandler, Focusable, Modifiers, MouseButton, TestAppContext,
    VisualTestContext, point, px,
};
use gpui_monaco::cursor::Selection;
use gpui_monaco::options::MultiCursorModifier;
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
    editor.update(cx, |editor, cx| {
        let mut options = editor.options().clone();
        options.drag_and_drop = false;
        options.occurrences_highlight = gpui_monaco::options::OccurrencesHighlight::Off;
        options.selection_highlight = false;
        editor.update_options(options, cx);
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
fn folding_commands_and_view_state_round_trip(cx: &mut TestAppContext) {
    let (editor, cx) = setup(
        "fn a() {\n    if true {\n        one\n    }\n    two\n}\nafter",
        cx,
    );
    cx.run_until_parked();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    editor.update_in(cx, |editor, window, cx| {
        editor.trigger("editor.foldAll", window, cx).unwrap();
    });
    cx.run_until_parked();
    let folded = editor.read_with(cx, |editor, cx| editor.collapsed_folds(cx));
    assert!(!folded.is_empty(), "foldAll collapsed no rows");

    let state = editor.read_with(cx, |editor, cx| editor.save_folding_view_state(cx));
    assert!(!state.regions.is_empty());

    editor.update_in(cx, |editor, window, cx| {
        editor.trigger("editor.unfoldAll", window, cx).unwrap();
    });
    cx.run_until_parked();
    assert!(
        editor
            .read_with(cx, |editor, cx| editor.collapsed_folds(cx))
            .is_empty()
    );

    editor.update(cx, |editor, cx| {
        editor.restore_folding_view_state(&state, cx);
    });
    cx.run_until_parked();
    assert_eq!(
        editor.read_with(cx, |editor, cx| editor.collapsed_folds(cx)),
        folded
    );

    // Fold levels exclude the region around the cursor, so place it on the
    // last line (outside the top-level function) before folding level 1.
    editor.update(cx, |editor, cx| {
        editor.set_selections(&[Selection::collapsed(PointUtf16::new(6, 0))], cx);
    });
    editor.update_in(cx, |editor, window, cx| {
        editor.trigger("editor.unfoldAll", window, cx).unwrap();
        editor.trigger("editor.foldLevel1", window, cx).unwrap();
    });
    cx.run_until_parked();
    assert!(
        !editor
            .read_with(cx, |editor, cx| editor.collapsed_folds(cx))
            .is_empty()
    );

    editor.update(cx, |editor, cx| {
        editor.set_selections(
            &[Selection::new(PointUtf16::new(2, 0), PointUtf16::new(4, 1))],
            cx,
        );
    });
    editor.update_in(cx, |editor, window, cx| {
        editor.trigger("editor.unfoldAll", window, cx).unwrap();
        editor
            .trigger("editor.createFoldingRangeFromSelection", window, cx)
            .unwrap();
    });
    cx.run_until_parked();
    let manual = editor.read_with(cx, |editor, cx| editor.save_folding_view_state(cx));
    assert!(manual.regions.iter().any(|region| region.manual));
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

#[gpui::test]
fn block_mode_ctrl_drag_selects_a_rectangle_and_ctrl_click_adds_a_cursor(cx: &mut TestAppContext) {
    let (editor, cx) = setup("abcdef\nabcdef\nabcdef", cx);
    editor.update(cx, |editor, cx| {
        let mut options = editor.options().clone();
        options.multi_cursor_modifier = MultiCursorModifier::CtrlCmd;
        editor.update_options(options, cx);
        editor.set_block_selection_mode(true, cx);
    });
    let draw = |cx: &mut VisualTestContext| {
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
    };
    draw(cx);
    let at = |cx: &mut VisualTestContext, row, column| {
        editor
            .read_with(cx, |editor, _| {
                editor.scrolled_visible_position(PointUtf16::new(row, column))
            })
            .unwrap()
            + point(px(1.), px(2.))
    };
    let ctrl = if cfg!(target_os = "macos") {
        Modifiers {
            platform: true,
            ..Default::default()
        }
    } else {
        Modifiers {
            control: true,
            ..Default::default()
        }
    };
    let start = at(cx, 0, 1);
    let end = at(cx, 2, 4);
    cx.simulate_mouse_down(start, MouseButton::Left, ctrl);
    cx.simulate_mouse_move(point(start.x + px(3.), start.y), MouseButton::Left, ctrl);
    cx.simulate_mouse_move(end, MouseButton::Left, ctrl);
    cx.simulate_mouse_up(end, MouseButton::Left, ctrl);
    let selections = editor.read_with(cx, |editor, _| editor.selections());
    assert_eq!(selections.len(), 3);
    for (row, selection) in selections.iter().enumerate() {
        assert_eq!(selection.start().row as usize, row);
        assert_eq!(selection.start().column, 1);
        assert_eq!(selection.end().column, 4);
    }

    // A Ctrl click (no drag) still adds a cursor instead of starting a block.
    editor.update(cx, |editor, cx| {
        editor.set_selections(&[Selection::collapsed(PointUtf16::new(0, 0))], cx)
    });
    draw(cx);
    let click = at(cx, 1, 2);
    cx.simulate_mouse_down(click, MouseButton::Left, ctrl);
    cx.simulate_mouse_up(click, MouseButton::Left, ctrl);
    assert_eq!(
        editor.read_with(cx, |editor, _| editor.selections().len()),
        2
    );

    // With block mode off, Ctrl+drag keeps the normal cursor-plus-selection
    // behavior (two cursors after the down and drag).
    editor.update(cx, |editor, cx| {
        editor.set_block_selection_mode(false, cx);
        editor.set_selections(&[Selection::collapsed(PointUtf16::new(0, 0))], cx);
    });
    draw(cx);
    let start = at(cx, 0, 1);
    let end = at(cx, 2, 4);
    cx.simulate_mouse_down(start, MouseButton::Left, ctrl);
    cx.simulate_mouse_move(end, MouseButton::Left, ctrl);
    cx.simulate_mouse_up(end, MouseButton::Left, ctrl);
    assert_eq!(
        editor.read_with(cx, |editor, _| editor.selections().len()),
        2
    );
}

#[gpui::test]
fn mouse_drag_selection_uses_press_and_release_columns(cx: &mut TestAppContext) {
    let (editor, cx) = setup("0123456789abcdefghij\nsecond line", cx);
    let draw = |cx: &mut VisualTestContext| {
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
    };
    draw(cx);
    let at = |cx: &mut VisualTestContext, row, column| {
        editor
            .read_with(cx, |editor, _| {
                editor.scrolled_visible_position(PointUtf16::new(row, column))
            })
            .unwrap()
            + point(px(1.), px(2.))
    };
    let start = at(cx, 0, 8);
    let end = at(cx, 0, 3);
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
    let selections = editor.read_with(cx, |editor, _| editor.selections());
    assert_eq!(selections.len(), 1);
    assert_eq!(selections[0].start(), PointUtf16::new(0, 3));
    assert_eq!(selections[0].end(), PointUtf16::new(0, 8));
    let spans = editor.read_with(cx, |editor, _| editor.selection_spans_for_tests());
    assert_eq!(spans.len(), 1);
    assert!(spans[0].1 < spans[0].2);
}

#[gpui::test]
fn drag_inside_existing_selection_starts_a_new_selection(cx: &mut TestAppContext) {
    let (editor, cx) = setup("abcdefghij\nsecond line", cx);
    let draw = |cx: &mut VisualTestContext| {
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
    };
    editor.update(cx, |editor, cx| {
        editor.set_selections(
            &[Selection::new(
                PointUtf16::new(0, 0),
                PointUtf16::new(0, 10),
            )],
            cx,
        )
    });
    draw(cx);
    let at = |cx: &mut VisualTestContext, row, column| {
        editor
            .read_with(cx, |editor, _| {
                editor.scrolled_visible_position(PointUtf16::new(row, column))
            })
            .unwrap()
            + point(px(1.), px(2.))
    };
    let start = at(cx, 0, 3);
    let end = at(cx, 0, 7);
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
    let selections = editor.read_with(cx, |editor, _| editor.selections());
    assert_eq!(selections.len(), 1);
    assert_eq!(selections[0].start(), PointUtf16::new(0, 3));
    assert_eq!(selections[0].end(), PointUtf16::new(0, 7));
}
