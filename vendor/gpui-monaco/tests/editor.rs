//! Integration tests for `CodeEditor` running in a GPUI test window: input
//! routing, keymap, model synchronisation, undo cursor restore, clipboard and
//! IME composition.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    AppContext as _, ClipboardItem, Entity, EntityInputHandler, Focusable, TestAppContext,
    VisualTestContext,
};
use gpui_monaco::cursor::Selection;
use gpui_monaco::text::PointUtf16;
use gpui_monaco::{CodeEditor, CodeEditorEvent, EditorOptions, TextModel};

fn p(line: u32, column: u32) -> PointUtf16 {
    PointUtf16::from_monaco(line, column)
}

fn editor_with_text<'a>(
    text: &str,
    cx: &'a mut TestAppContext,
) -> (Entity<CodeEditor>, &'a mut VisualTestContext) {
    cx.update(gpui_monaco::init);
    let text = text.to_string();
    let (editor, cx) = cx.add_window_view(|window, cx| CodeEditor::with_text(&text, window, cx));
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
fn typing_and_keymap(cx: &mut TestAppContext) {
    let (editor, cx) = editor_with_text("", cx);
    cx.simulate_input("hello");
    assert_eq!(text(&editor, cx), "hello");
    cx.simulate_keystrokes("enter");
    cx.simulate_input("world");
    assert_eq!(text(&editor, cx), "hello\nworld");
    cx.simulate_keystrokes("left left backspace");
    assert_eq!(text(&editor, cx), "hello\nwold");
    assert_eq!(heads(&editor, cx), vec![(2, 3)]);
    cx.simulate_keystrokes("up");
    assert_eq!(heads(&editor, cx), vec![(1, 3)]);
    cx.simulate_keystrokes("secondary-a backspace");
    assert_eq!(text(&editor, cx), "");
}

#[gpui::test]
fn undo_groups_typing_and_restores_cursor(cx: &mut TestAppContext) {
    let (editor, cx) = editor_with_text("x", cx);
    cx.simulate_keystrokes("secondary-right");
    cx.simulate_input("abc");
    cx.simulate_keystrokes("left");
    cx.simulate_input("Z");
    assert_eq!(text(&editor, cx), "xabZc");
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(text(&editor, cx), "xabc");
    assert_eq!(heads(&editor, cx), vec![(1, 4)]);
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(text(&editor, cx), "x");
    assert_eq!(heads(&editor, cx), vec![(1, 2)]);
    redo(&editor, cx);
    assert_eq!(text(&editor, cx), "xabc");
}

fn redo(editor: &Entity<CodeEditor>, cx: &mut VisualTestContext) {
    editor.update(cx, |editor, cx| editor.redo(cx));
    cx.run_until_parked();
}

#[gpui::test]
fn trim_auto_whitespace(cx: &mut TestAppContext) {
    let (editor, cx) = editor_with_text("    x", cx);
    cx.simulate_keystrokes("end enter enter");
    // The next edit removed the indentation Enter inserted on line 2.
    assert_eq!(text(&editor, cx), "    x\n\n    ");
    assert_eq!(heads(&editor, cx), vec![(3, 5)]);
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(text(&editor, cx), "    x\n    ");

    let model = editor.read_with(cx, |editor, _| editor.model().clone());
    model.update(cx, |model, cx| {
        let options = gpui_monaco::ModelOptions {
            trim_auto_whitespace: false,
            ..model.options().clone()
        };
        model.update_options(options, cx);
    });
    cx.simulate_keystrokes("enter");
    assert_eq!(text(&editor, cx), "    x\n    \n    ");
}

#[gpui::test]
fn two_editors_share_a_model(cx: &mut TestAppContext) {
    cx.update(gpui_monaco::init);
    let model = cx.new(|_| TextModel::new("one\ntwo"));
    let model_for_window = model.clone();
    let (first, cx) =
        cx.add_window_view(|window, cx| CodeEditor::new(model_for_window, window, cx));
    let second = cx.update(|window, cx| cx.new(|cx| CodeEditor::new(model.clone(), window, cx)));

    // Put the second editor's cursor at the start of "two".
    second.update(cx, |editor, cx| {
        editor.set_selections(&[Selection::collapsed(p(2, 1))], cx)
    });
    cx.update(|window, cx| window.focus(&first.focus_handle(cx), cx));
    cx.run_until_parked();
    cx.simulate_input(">> ");
    cx.run_until_parked();
    assert_eq!(model.read_with(cx, |m, _| m.text()), ">> one\ntwo");
    // Edits on another row don't move it.
    assert_eq!(
        second.read_with(cx, |e, _| e.selections()[0].head.to_monaco()),
        (2, 1)
    );
    cx.simulate_keystrokes("enter");
    assert_eq!(model.read_with(cx, |m, _| m.text()), ">> \none\ntwo");
    assert_eq!(
        second.read_with(cx, |e, _| e.selections()[0].head.to_monaco()),
        (3, 1)
    );
}

#[gpui::test]
fn copy_empty_selection_pastes_full_line_above(cx: &mut TestAppContext) {
    let (editor, cx) = editor_with_text("first\nsecond", cx);
    cx.simulate_keystrokes("right secondary-c down");
    let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(clipboard.as_deref(), Some("first\n"));
    cx.simulate_keystrokes("secondary-v");
    assert_eq!(text(&editor, cx), "first\nfirst\nsecond");
}

#[gpui::test]
fn plain_clipboard_paste_replaces_selection(cx: &mut TestAppContext) {
    let (editor, cx) = editor_with_text("abc", cx);
    cx.write_to_clipboard(ClipboardItem::new_string("XY".into()));
    cx.simulate_keystrokes("shift-right secondary-v");
    assert_eq!(text(&editor, cx), "XYbc");
    assert_eq!(heads(&editor, cx), vec![(1, 3)]);
}

#[gpui::test]
fn ime_composition(cx: &mut TestAppContext) {
    let (editor, cx) = editor_with_text("a", cx);
    cx.simulate_keystrokes("secondary-right");
    cx.update(|window, cx| {
        editor.update(cx, |editor, cx| {
            editor.replace_and_mark_text_in_range(None, "に", None, window, cx);
            assert_eq!(editor.marked_text_range(window, cx), Some(1..2));
            editor.replace_and_mark_text_in_range(None, "にほ", None, window, cx);
            assert_eq!(editor.marked_text_range(window, cx), Some(1..3));
            editor.replace_text_in_range(None, "日本", window, cx);
            assert_eq!(editor.marked_text_range(window, cx), None);
        })
    });
    assert_eq!(text(&editor, cx), "a日本");
    assert_eq!(heads(&editor, cx), vec![(1, 4)]);
}

#[gpui::test]
fn read_only_ignores_input(cx: &mut TestAppContext) {
    let (editor, cx) = editor_with_text("keep", cx);
    editor.update(cx, |editor, cx| {
        let options = EditorOptions {
            read_only: true,
            ..editor.options().clone()
        };
        editor.update_options(options, cx);
    });
    cx.simulate_input("x");
    cx.simulate_keystrokes("backspace enter");
    assert_eq!(text(&editor, cx), "keep");
}

#[gpui::test]
fn view_state_round_trip(cx: &mut TestAppContext) {
    let (editor, cx) = editor_with_text("a\nb\nc", cx);
    cx.simulate_keystrokes("down shift-down");
    let state = editor.read_with(cx, |e, cx| e.save_view_state(cx));
    cx.simulate_keystrokes("secondary-up");
    assert_eq!(heads(&editor, cx), vec![(1, 1)]);
    editor.update(cx, |e, cx| e.restore_view_state(&state, cx));
    assert_eq!(heads(&editor, cx), vec![(3, 1)]);
}

#[gpui::test]
fn shift_end_after_merging_multicursor_selections(cx: &mut TestAppContext) {
    let (editor, cx) = editor_with_text("aa\nbb\ncc\n    dddd\nee", cx);
    cx.simulate_keystrokes("secondary-alt-down secondary-alt-down");
    assert_eq!(heads(&editor, cx).len(), 3);
    cx.simulate_keystrokes("down shift-down shift-down");
    cx.simulate_keystrokes("shift-end");
    let selections = editor.read_with(cx, |e, _| e.selections());
    assert!(
        selections
            .iter()
            .all(|s| s.head.column == if s.head.row == 3 { 8 } else { 2 }),
        "{selections:?}"
    );
}

#[gpui::test]
fn folding_hides_rows_and_cursor_skips_them(cx: &mut TestAppContext) {
    let (editor, cx) = editor_with_text("fn a() {\n    one\n    two\n}\nafter", cx);
    // Let the background fold-range computation finish.
    cx.run_until_parked();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    cx.simulate_keystrokes("down");
    cx.simulate_keystrokes("secondary-alt-[");
    let lines = editor.read_with(cx, |e, _| e.view_lines.line_count());
    assert_eq!(lines, 3, "rows 1-2 hidden");
    // The cursor moved out of the hidden row to the end of the fold start.
    assert_eq!(heads(&editor, cx), vec![(1, 9)]);
    cx.simulate_keystrokes("down");
    assert_eq!(heads(&editor, cx), vec![(4, 2)]);
    // Back up restores the remembered column; up again on the first line
    // goes to column 1, like Monaco.
    cx.simulate_keystrokes("up");
    assert_eq!(heads(&editor, cx), vec![(1, 9)]);
    cx.simulate_keystrokes("up");
    assert_eq!(heads(&editor, cx), vec![(1, 1)]);
    // Typing inside the region's visible start line keeps it folded;
    // unfold restores the rows.
    cx.simulate_keystrokes("secondary-alt-]");
    assert_eq!(editor.read_with(cx, |e, _| e.view_lines.line_count()), 5);
}

#[gpui::test]
fn decorations_follow_edits_and_respect_owner(cx: &mut TestAppContext) {
    use gpui_monaco::DecorationOptions;
    let (editor, cx) = editor_with_text("let value = 1;", cx);
    let model = editor.read_with(cx, |e, _| e.model().clone());
    let editor_id = editor.entity_id();
    let ids = model.update(cx, |model, cx| {
        let shared =
            model.delta_decorations(None, &[], vec![(4..9, DecorationOptions::default())], cx);
        let own = model.delta_decorations(
            Some(editor_id),
            &[],
            vec![(0..3, DecorationOptions::default())],
            cx,
        );
        [shared[0], own[0]]
    });
    cx.simulate_keystrokes("secondary-right");
    cx.simulate_input(" // done");
    cx.simulate_keystrokes("secondary-left");
    cx.simulate_input("  ");
    model.update(cx, |model, _| {
        assert_eq!(model.decoration(ids[0]).unwrap().range, 6..11);
        // Default stickiness grows when typing at the start edge.
        assert_eq!(model.decoration(ids[1]).unwrap().range, 0..5);
        assert_eq!(model.decorations_in_range(0..100, None).len(), 1);
        assert_eq!(model.decorations_in_range(0..100, Some(editor_id)).len(), 2);
    });
}

#[gpui::test]
fn view_zone_follows_its_line(cx: &mut TestAppContext) {
    use gpui_monaco::{ViewZone, ZoneHeight};
    let (editor, cx) = editor_with_text("a\nb\nc", cx);
    let view = cx.update(|_, cx| cx.new(|_| gpui::Empty).into());
    editor.update(cx, |editor, cx| {
        editor.add_view_zone(ViewZone::new(2, ZoneHeight::Lines(3.), view), cx);
    });
    cx.run_until_parked();
    // Clicking below the zone lands on line 3; the zone pushed it down.
    let line_3_top = editor.read_with(cx, |e, _| {
        let layout = e.layout_for_tests().unwrap();
        layout.0
    });
    let line_height = editor.read_with(cx, |e, _| e.layout_for_tests().unwrap().1);
    assert_eq!(line_3_top, line_height * 5.);
    // Typing a newline above moves the zone with line 2.
    cx.simulate_keystrokes("enter");
    let line_4_top = editor.read_with(cx, |e, _| e.layout_for_tests().unwrap().0);
    assert_eq!(line_4_top, line_height * 6.);
}

#[gpui::test]
fn find_and_replace_through_the_widget(cx: &mut TestAppContext) {
    let (editor, cx) = editor_with_text("foo bar\nfoo baz foo\nqux", cx);
    // Cmd-F seeds the query with the word under the cursor.
    cx.simulate_keystrokes("secondary-f");
    cx.run_until_parked();
    let (visible, query) = editor.read_with(cx, |e, _| {
        (e.is_find_visible(), e.find_options().query.clone())
    });
    assert!(visible);
    assert_eq!(query, "foo");
    assert_eq!(
        editor.read_with(cx, |e, _| e.find_status()),
        Some("1 of 3".into())
    );
    // Typing in the (focused) find input replaces the selected seed.
    cx.simulate_input("ba");
    cx.run_until_parked();
    assert_eq!(
        editor.read_with(cx, |e, _| e.find_options().query.clone()),
        "ba"
    );
    assert_eq!(
        editor.read_with(cx, |e, _| e.find_status()),
        Some("1 of 2".into())
    );
    assert_eq!(heads(&editor, cx), vec![(1, 7)]);
    // Enter moves to the next match; shift-enter back.
    cx.simulate_keystrokes("enter");
    assert_eq!(heads(&editor, cx), vec![(2, 7)]);
    cx.simulate_keystrokes("shift-enter");
    assert_eq!(heads(&editor, cx), vec![(1, 7)]);
    // Regex toggle + replace all.
    editor.update(cx, |e, cx| {
        let mut options = e.find_options().clone();
        options.query = "ba(.)".into();
        options.is_regex = true;
        options.replace = "B$1!".into();
        e.set_find_options(options, cx);
        e.replace_all(cx);
    });
    cx.run_until_parked();
    assert_eq!(text(&editor, cx), "foo Br!\nfoo Bz! foo\nqux");
    // Escape closes the widget and returns focus to the editor.
    cx.simulate_keystrokes("escape");
    assert!(!editor.read_with(cx, |e, _| e.is_find_visible()));
    cx.simulate_input("!");
    assert!(text(&editor, cx).contains('!'));
}

#[gpui::test]
fn escape_in_editor_closes_find(cx: &mut TestAppContext) {
    let (editor, cx) = editor_with_text("foo bar foo", cx);
    cx.simulate_keystrokes("secondary-f");
    cx.run_until_parked();
    assert!(editor.read_with(cx, |e, _| e.is_find_visible()));
    // Focus the editor again (as by clicking into the text), then Escape.
    cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
    cx.simulate_keystrokes("escape");
    assert!(!editor.read_with(cx, |e, _| e.is_find_visible()));
}

#[gpui::test]
fn read_only_blocks_undo(cx: &mut TestAppContext) {
    let (editor, cx) = editor_with_text("", cx);
    cx.simulate_input("abc");
    editor.update(cx, |e, cx| {
        let mut options = e.options().clone();
        options.read_only = true;
        e.update_options(options, cx);
    });
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(text(&editor, cx), "abc");
}

#[gpui::test]
fn set_model_drops_decorations_owned_in_the_old_model(cx: &mut TestAppContext) {
    use gpui_monaco::DecorationOptions;
    // Bracket highlights are decorations the editor owns in its model.
    let (editor, cx) = editor_with_text("(a)", cx);
    let old_model = editor.read_with(cx, |e, _| e.model().clone());
    editor.update(cx, |e, cx| {
        e.set_selections(&[Selection::collapsed(p(1, 1))], cx)
    });
    cx.run_until_parked();
    let other = cx.new(|_| TextModel::new("x\ny"));
    let host = other.update(cx, |model, cx| {
        model.delta_decorations(None, &[], vec![(0..1, DecorationOptions::default())], cx)
    });
    editor.update(cx, |e, cx| e.set_model(other.clone(), cx));
    // Moving the cursor updates bracket highlights in the new model; that
    // must not delete the host's decoration with a stale id.
    cx.simulate_keystrokes("right right");
    cx.run_until_parked();
    other.read_with(cx, |model, _| assert!(model.decoration(host[0]).is_some()));
    let editor_id = editor.entity_id();
    old_model.update(cx, |model, _| {
        assert!(model.all_decorations(Some(editor_id)).is_empty())
    });
}

fn rust_editor<'a>(
    text: &str,
    cx: &'a mut TestAppContext,
) -> (Entity<CodeEditor>, &'a mut VisualTestContext) {
    language_editor(text, "rust", cx)
}

fn language_editor<'a>(
    text: &str,
    language: &'static str,
    cx: &'a mut TestAppContext,
) -> (Entity<CodeEditor>, &'a mut VisualTestContext) {
    cx.update(|cx| {
        gpui_monaco::init(cx);
        gpui_monaco::set_language_registry(cx, gpui_monaco_languages::registry());
    });
    let text = text.to_string();
    let (editor, cx) = cx.add_window_view(|window, cx| {
        let model = cx.new(|_| TextModel::new(&text).with_language(language));
        CodeEditor::new(model, window, cx)
    });
    cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
    cx.run_until_parked();
    (editor, cx)
}

#[gpui::test]
fn toggle_comments_by_language(cx: &mut TestAppContext) {
    let (editor, cx) = rust_editor("fn a() {\n    b();\n}", cx);
    cx.simulate_keystrokes("secondary-a secondary-/");
    assert_eq!(text(&editor, cx), "// fn a() {\n//     b();\n// }");
    cx.simulate_keystrokes("secondary-/");
    assert_eq!(text(&editor, cx), "fn a() {\n    b();\n}");
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(text(&editor, cx), "// fn a() {\n//     b();\n// }");
}

#[gpui::test]
fn toggle_comments_use_the_injected_language(cx: &mut TestAppContext) {
    let (editor, cx) = language_editor("# T\n\n```rust\nlet x = 1;\n```\n\ntext\n", "markdown", cx);
    // Inside the Rust fence: Rust's line comment.
    editor.update(cx, |e, cx| {
        e.set_selections(&[Selection::collapsed(p(4, 1))], cx)
    });
    cx.simulate_keystrokes("secondary-/");
    assert_eq!(
        text(&editor, cx),
        "# T\n\n```rust\n// let x = 1;\n```\n\ntext\n"
    );
    // In Markdown text: Markdown has only block comments.
    editor.update(cx, |e, cx| {
        e.set_selections(&[Selection::collapsed(p(7, 1))], cx)
    });
    cx.simulate_keystrokes("secondary-/");
    assert_eq!(
        text(&editor, cx),
        "# T\n\n```rust\n// let x = 1;\n```\n\n<!-- text -->\n"
    );
}

#[gpui::test]
fn rust_auto_close_and_indent(cx: &mut TestAppContext) {
    let (editor, cx) = rust_editor("", cx);
    cx.simulate_input("fn main() {");
    assert_eq!(text(&editor, cx), "fn main() {}");
    cx.simulate_keystrokes("enter");
    assert_eq!(text(&editor, cx), "fn main() {\n    \n}");
    assert_eq!(heads(&editor, cx), vec![(2, 5)]);
    cx.simulate_input("let s = \"");
    assert_eq!(text(&editor, cx), "fn main() {\n    let s = \"\"\n}");
    // Typing the closing quote overtypes the auto-inserted one.
    cx.simulate_input("x\"");
    assert_eq!(text(&editor, cx), "fn main() {\n    let s = \"x\"\n}");
    // Backspace between an auto-closed pair deletes both.
    cx.simulate_input("(");
    assert_eq!(text(&editor, cx), "fn main() {\n    let s = \"x\"()\n}");
    cx.simulate_keystrokes("backspace");
    assert_eq!(text(&editor, cx), "fn main() {\n    let s = \"x\"\n}");
}

#[gpui::test]
fn bracket_matching_highlights_and_jumps(cx: &mut TestAppContext) {
    let (editor, cx) = rust_editor("fn f() { let v = [1, (2)]; }", cx);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let model = editor.read_with(cx, |e, _| e.model().clone());
    let editor_id = editor.entity_id();
    // The bracket highlights (boxed), with whether they're marked in the
    // overview ruler, once Monaco's 50ms update after the cursor moved ran.
    let brackets = |cx: &mut VisualTestContext| {
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(50));
        cx.run_until_parked();
        model.update(cx, |m, _| {
            m.decorations_in_range(0..100, Some(editor_id))
                .into_iter()
                .filter(|d| d.options.background.is_some() && d.options.border.is_some())
                .map(|d| (d.range, d.options.overview_ruler.is_some()))
                .collect::<Vec<_>>()
        })
    };
    // Cursor right after `[`: `[` is byte 17 and its `]` byte 24, next to
    // the cursor, so marked in the overview ruler, as in Monaco.
    editor.update(cx, |e, cx| {
        e.set_selections(&[Selection::collapsed(p(1, 19))], cx)
    });
    assert_eq!(brackets(cx), vec![(17..18, true), (24..25, true)]);
    // Monaco's default `matchBrackets: "always"`: inside `[1, (2)]` but next
    // to no bracket, the enclosing pair is highlighted, without the mark.
    editor.update(cx, |e, cx| {
        e.set_selections(&[Selection::collapsed(p(1, 21))], cx)
    });
    assert_eq!(brackets(cx), vec![(17..18, false), (24..25, false)]);
    // `"near"`: only pairs next to the cursor.
    editor.update(cx, |e, cx| {
        let mut options = e.options().clone();
        options.match_brackets = gpui_monaco::options::MatchBrackets::Near;
        e.update_options(options, cx);
        e.set_selections(&[Selection::collapsed(p(1, 20))], cx);
    });
    assert_eq!(brackets(cx), vec![]);
    editor.update(cx, |e, cx| {
        let mut options = e.options().clone();
        options.match_brackets = gpui_monaco::options::MatchBrackets::Always;
        e.update_options(options, cx);
        e.set_selections(&[Selection::collapsed(p(1, 19))], cx);
    });
    cx.simulate_keystrokes("secondary-shift-\\");
    assert_eq!(heads(&editor, cx), vec![(1, 25)]);
    cx.simulate_keystrokes("secondary-shift-\\");
    assert_eq!(heads(&editor, cx), vec![(1, 18)]);
}

#[gpui::test]
fn sticky_scroll_and_minimap_layout(cx: &mut TestAppContext) {
    let mut text = String::from("fn outer() {\n    fn inner() {\n");
    for i in 0..200 {
        text.push_str(&format!("        let v{i} = {i};\n"));
    }
    text.push_str("    }\n}\n");
    let (editor, cx) = editor_with_text(&text, cx);
    cx.run_until_parked();
    // Scroll into the inner body: both scope headers stick.
    editor.update(cx, |e, cx| {
        e.set_scroll_position(gpui::point(gpui::px(0.), gpui::px(1000.)), cx)
    });
    cx.run_until_parked();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let (sticky_rows, has_minimap) = editor.read_with(cx, |e, _| e.sticky_rows_for_tests());
    assert_eq!(sticky_rows, vec![0, 1]);
    assert!(has_minimap);
}

#[gpui::test]
fn word_start_end_and_delete_commands(cx: &mut TestAppContext) {
    use gpui_monaco::actions::*;
    let (editor, cx) = editor_with_text("fooBar baz qux", cx);
    cx.dispatch_action(CursorWordEndRight);
    assert_eq!(heads(&editor, cx), vec![(1, 7)]);
    cx.dispatch_action(CursorWordStartRight);
    assert_eq!(heads(&editor, cx), vec![(1, 8)]);
    cx.dispatch_action(CursorWordEndLeftSelect);
    assert_eq!(heads(&editor, cx), vec![(1, 7)]);
    // With an empty selection it deletes the word and the space after it.
    editor.update(cx, |e, cx| {
        e.set_selections(&[Selection::collapsed(p(1, 3))], cx)
    });
    cx.dispatch_action(DeleteInsideWord::default());
    assert_eq!(text(&editor, cx), "baz qux");
    editor.update(cx, |e, cx| {
        e.set_selections(&[Selection::collapsed(p(1, 4))], cx)
    });
    cx.dispatch_action(DeleteWordStartRight);
    assert_eq!(text(&editor, cx), "bazqux");
    cx.dispatch_action(LineBreakInsert);
    assert_eq!(text(&editor, cx), "baz\nqux");
    assert_eq!(heads(&editor, cx), vec![(1, 4)]);
    editor.update(cx, |e, cx| {
        e.set_selections(&[Selection::collapsed(p(2, 4))], cx)
    });
    cx.dispatch_action(DeleteWordPartLeft);
    assert_eq!(text(&editor, cx), "baz\n");
}

#[gpui::test]
fn cursor_undo_and_redo(cx: &mut TestAppContext) {
    use gpui_monaco::actions::*;
    let (editor, cx) = editor_with_text("one\ntwo\nthree", cx);
    cx.simulate_keystrokes("down down end");
    assert_eq!(heads(&editor, cx), vec![(3, 6)]);
    cx.simulate_keystrokes("secondary-u");
    assert_eq!(heads(&editor, cx), vec![(3, 1)]);
    cx.simulate_keystrokes("secondary-u secondary-u");
    assert_eq!(heads(&editor, cx), vec![(1, 1)]);
    cx.dispatch_action(CursorRedo);
    assert_eq!(heads(&editor, cx), vec![(2, 1)]);
    // An edit clears the cursor history.
    cx.simulate_input("x");
    cx.simulate_keystrokes("secondary-u");
    assert_eq!(heads(&editor, cx), vec![(2, 2)]);
}

#[gpui::test]
fn selection_anchor(cx: &mut TestAppContext) {
    let (editor, cx) = editor_with_text("hello world", cx);
    cx.simulate_keystrokes("right right secondary-k secondary-b");
    assert_eq!(
        editor.read_with(cx, |e, cx| e.selection_anchor(cx)),
        Some(p(1, 3))
    );
    // Monaco's `.selection-anchor`: an empty range drawn as a 2px #007ACC
    // bar, with a hover message.
    let id = editor.entity_id();
    let model = editor.read_with(cx, |e, _| e.model().clone());
    let anchors: Vec<_> = model.update(cx, |m, _| {
        m.all_decorations(Some(id))
            .into_iter()
            .filter(|d| {
                d.options.hover_message.first().map(|m| m.as_str()) == Some("Selection Anchor")
            })
            .map(|d| {
                let o = &d.options;
                (d.range, o.background, o.border, o.min_width)
            })
            .collect()
    });
    assert_eq!(
        anchors,
        vec![(2..2, Some(gpui::rgb(0x007acc).into()), None, gpui::px(2.))]
    );
    cx.simulate_keystrokes("end secondary-k secondary-k");
    let selection = editor.read_with(cx, |e, _| e.selections()[0]);
    assert_eq!((selection.anchor, selection.head), (p(1, 3), p(1, 12)));
    // Selecting consumes the anchor.
    assert_eq!(editor.read_with(cx, |e, cx| e.selection_anchor(cx)), None);
    cx.simulate_keystrokes("secondary-k secondary-b escape");
    assert_eq!(editor.read_with(cx, |e, cx| e.selection_anchor(cx)), None);
}

#[gpui::test]
fn keyboard_column_select_and_scroll_commands(cx: &mut TestAppContext) {
    use gpui_monaco::actions::*;
    let (editor, cx) = editor_with_text("abcd\nabcd\nabcd", cx);
    cx.dispatch_action(CursorColumnSelectRight);
    cx.dispatch_action(CursorColumnSelectRight);
    cx.dispatch_action(CursorColumnSelectDown);
    let selections: Vec<_> = editor.read_with(cx, |e, _| {
        e.selections()
            .iter()
            .map(|s| (s.anchor.to_monaco(), s.head.to_monaco()))
            .collect()
    });
    assert_eq!(selections, vec![((1, 1), (1, 3)), ((2, 1), (2, 3))]);

    cx.dispatch_action(CancelSelection);
    cx.dispatch_action(CursorLineEnd);
    cx.dispatch_action(CursorLineStartSelect);
    let selection = editor.read_with(cx, |e, _| e.selections()[0]);
    assert!(selection.head.column == 0 && !selection.is_empty());

    cx.dispatch_action(ScrollLineDown);
    let top = editor.read_with(cx, |e, _| e.scroll_position().y);
    assert!(top > gpui::px(0.));
    cx.dispatch_action(ScrollEditorTop);
    assert_eq!(
        editor.read_with(cx, |e, _| e.scroll_position().y),
        gpui::px(0.)
    );
}

/// Monaco "Overtype Mode": composition type. The composition is inserted,
/// then overtypes as many characters when it's committed.
#[gpui::test]
fn overtype_mode_typing_and_composition(cx: &mut TestAppContext) {
    let (editor, cx) = editor_with_text("123456789", cx);
    cx.simulate_keystrokes("insert");
    assert!(editor.read_with(cx, |e, _| e.is_overtype()));
    cx.simulate_keystrokes("right right");
    cx.simulate_input("a");
    assert_eq!(text(&editor, cx), "12a456789");
    editor.update(cx, |e, cx| {
        e.set_selections(&[Selection::collapsed(p(1, 5))], cx)
    });
    editor.update_in(cx, |e, window, cx| {
        e.replace_and_mark_text_in_range(None, "セ", None, window, cx)
    });
    assert_eq!(text(&editor, cx), "12a4セ56789");
    editor.update_in(cx, |e, window, cx| {
        e.replace_text_in_range(None, "セ", window, cx)
    });
    assert_eq!(text(&editor, cx), "12a4セ6789");
    cx.simulate_keystrokes("insert");
    cx.simulate_input("b");
    assert_eq!(text(&editor, cx), "12a4セb6789");
}

#[gpui::test]
fn line_and_text_transform_actions(cx: &mut TestAppContext) {
    use gpui_monaco::actions::*;
    let (editor, cx) = editor_with_text("gamma\nalpha\nbeta  \nalpha", cx);
    cx.dispatch_action(SortLinesAscending);
    assert_eq!(text(&editor, cx), "alpha\nalpha\nbeta  \ngamma");
    cx.dispatch_action(DeleteDuplicateLines);
    assert_eq!(text(&editor, cx), "alpha\nbeta  \ngamma");
    cx.simulate_keystrokes("secondary-k secondary-x");
    assert_eq!(text(&editor, cx), "alpha\nbeta\ngamma");
    cx.dispatch_action(ReverseLines);
    assert_eq!(text(&editor, cx), "gamma\nbeta\nalpha");
    editor.update(cx, |e, cx| {
        e.set_selections(&[Selection::collapsed(p(1, 3))], cx)
    });
    cx.dispatch_action(TransformToUppercase);
    assert_eq!(text(&editor, cx), "GAMMA\nbeta\nalpha");
    cx.dispatch_action(JoinLines);
    assert_eq!(text(&editor, cx), "GAMMA beta\nalpha");
    cx.dispatch_action(DuplicateSelection);
    assert_eq!(text(&editor, cx), "GAMMA beta\nGAMMA beta\nalpha");
}

#[gpui::test]
fn reindent_lines_and_selected_lines(cx: &mut TestAppContext) {
    use gpui_monaco::actions::*;
    let (editor, cx) = rust_editor("fn a() {\nif x {\nb();\n}\n}", cx);
    cx.dispatch_action(ReindentLines);
    assert_eq!(
        text(&editor, cx),
        "fn a() {\n    if x {\n        b();\n    }\n}"
    );

    editor.update(cx, |e, cx| {
        e.model().clone().update(cx, |m, cx| {
            m.set_value("fn a() {\n    x();\ny();\n        z();\n}", cx)
        });
    });
    editor.update(cx, |e, cx| {
        e.set_selections(
            &[Selection {
                anchor: p(3, 1),
                head: p(3, 4),
            }],
            cx,
        )
    });
    cx.dispatch_action(ReindentSelectedLines);
    // Only the selected line changes, based on the line above it.
    assert_eq!(
        text(&editor, cx),
        "fn a() {\n    x();\n    y();\n        z();\n}"
    );
}

#[gpui::test]
fn in_place_replace_and_remove_brackets(cx: &mut TestAppContext) {
    use gpui_monaco::actions::*;
    let (editor, cx) = rust_editor("let x = foo(1, true);", cx);
    editor.update(cx, |e, cx| {
        e.set_selections(&[Selection::collapsed(p(1, 13))], cx)
    });
    // Monaco: `inPlaceReplace.up` ("Replace with Previous Value", -1) is
    // Cmd/Ctrl+Shift+, and `.down` ("Replace with Next Value", +1) is
    // Cmd/Ctrl+Shift+.
    cx.simulate_keystrokes("secondary-shift-,");
    assert_eq!(text(&editor, cx), "let x = foo(0, true);");
    cx.simulate_keystrokes("secondary-shift-. secondary-shift-.");
    assert_eq!(text(&editor, cx), "let x = foo(2, true);");
    editor.update(cx, |e, cx| {
        e.set_selections(&[Selection::collapsed(p(1, 16))], cx)
    });
    // The previous value of `true` wraps around to `false`.
    cx.dispatch_action(InPlaceReplaceUp);
    assert_eq!(text(&editor, cx), "let x = foo(2, false);");
    // Inside the parentheses: the enclosing pair goes.
    editor.update(cx, |e, cx| {
        e.set_selections(&[Selection::collapsed(p(1, 14))], cx)
    });
    cx.dispatch_action(RemoveBrackets);
    cx.run_until_parked();
    assert_eq!(text(&editor, cx), "let x = foo2, false;");
}

/// Monaco's `valueSetReplacement` flash is styled only in the `vs` theme: a
/// 2px `editorBracketMatch.border` outline, for 350ms.
#[gpui::test]
fn in_place_replace_flash_only_in_vs(cx: &mut TestAppContext) {
    use gpui_monaco::Theme;
    use gpui_monaco::actions::InPlaceReplaceDown;
    use std::sync::Arc;
    let (editor, cx) = rust_editor("let x = 1;", cx);
    let model = editor.read_with(cx, |e, _| e.model().clone());
    let id = editor.entity_id();
    let outlines = |cx: &mut VisualTestContext| {
        model.update(cx, |m, _| {
            m.all_decorations(Some(id))
                .into_iter()
                .filter_map(|d| d.options.outline.map(|outline| (d.range, outline)))
                .collect::<Vec<_>>()
        })
    };
    editor.update(cx, |e, cx| {
        e.set_selections(&[Selection::collapsed(p(1, 9))], cx)
    });
    for theme in [Theme::vs_dark(), Theme::hc_black(), Theme::hc_light()] {
        editor.update(cx, |e, cx| e.set_theme(Arc::new(theme), cx));
        cx.dispatch_action(InPlaceReplaceDown);
        assert!(outlines(cx).is_empty());
    }
    assert_eq!(text(&editor, cx), "let x = 4;");
    let vs = Theme::vs();
    let border = vs.colors.bracket_match_border;
    editor.update(cx, |e, cx| e.set_theme(Arc::new(vs), cx));
    cx.dispatch_action(InPlaceReplaceDown);
    assert_eq!(text(&editor, cx), "let x = 5;");
    assert_eq!(outlines(cx), vec![(8..9, (border, gpui::px(2.)))]);
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(350));
    cx.run_until_parked();
    assert!(outlines(cx).is_empty());
}

/// Trim Trailing Whitespace leaves whitespace that starts in a string, as
/// standalone Monaco does (`files.trimTrailingWhitespaceInRegexAndStrings`
/// unset).
#[gpui::test]
fn trim_trailing_whitespace_skips_strings(cx: &mut TestAppContext) {
    use gpui_monaco::actions::TrimTrailingWhitespace;
    let (editor, cx) = language_editor(
        "const a = `x  \n  y  \n`;  \nlet b = 1;  ",
        "javascript",
        cx,
    );
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(200));
    cx.run_until_parked();
    cx.dispatch_action(TrimTrailingWhitespace);
    assert_eq!(text(&editor, cx), "const a = `x  \n  y  \n`;\nlet b = 1;");
}

/// Without a language, Trim Trailing Whitespace trims every line.
#[gpui::test]
fn trim_trailing_whitespace_without_a_language(cx: &mut TestAppContext) {
    use gpui_monaco::actions::TrimTrailingWhitespace;
    let (editor, cx) = editor_with_text("a = `x  \n`;  ", cx);
    cx.dispatch_action(TrimTrailingWhitespace);
    assert_eq!(text(&editor, cx), "a = `x\n`;");
}

#[gpui::test]
fn bracket_pair_colorization(cx: &mut TestAppContext) {
    let (editor, cx) = rust_editor("fn a() { b(\"(\", [1]); }", cx);
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(200));
    cx.run_until_parked();
    let (colors, ranges) = editor.read_with(cx, |e, cx| {
        (e.colors().clone(), e.bracket_colors_for_tests(cx))
    });
    let level = |l: u32| colors.bracket_color(l).unwrap();
    // The `(` inside the string isn't a bracket.
    assert_eq!(
        ranges,
        vec![
            (4..5, level(0)),
            (5..6, level(0)),
            (7..8, level(0)),
            (10..11, level(1)),
            (16..17, level(2)),
            (18..19, level(2)),
            (19..20, level(1)),
            (22..23, level(0)),
        ]
    );
    // Monaco `independentColorPoolPerBracketType`: each kind counts its
    // own nesting, so the `[` inside `(` gets the first color.
    editor.update(cx, |e, cx| {
        let mut options = e.options().clone();
        options
            .bracket_pair_colorization
            .independent_color_pool_per_bracket_type = true;
        e.update_options(options, cx);
    });
    let ranges = editor.read_with(cx, |e, cx| e.bracket_colors_for_tests(cx));
    assert!(
        ranges.iter().all(|(_, color)| *color == level(0)),
        "{ranges:?}"
    );
    // Turning it off removes the colors.
    editor.update(cx, |e, cx| {
        let mut options = e.options().clone();
        options.bracket_pair_colorization.enabled = false;
        e.update_options(options, cx);
    });
    assert!(
        editor
            .read_with(cx, |e, cx| e.bracket_colors_for_tests(cx))
            .is_empty()
    );
}

/// Monaco builds no bracket pair tree for a document longer than
/// 5,000,000 (`BracketPairsTextModelPart.canBuildAST`): no bracket colors
/// and no bracket pair guides, and they come back once it's short enough.
#[gpui::test]
fn bracket_pair_colorization_off_in_huge_documents(cx: &mut TestAppContext) {
    const MAX: usize = 50_000 * 100;
    let code = "fn a() { b(); }\n// ";
    let padding = "x".repeat(MAX - code.len());
    let (editor, cx) = rust_editor(&format!("{code}{padding}y"), cx);
    editor.update(cx, |e, cx| {
        let mut options = e.options().clone();
        options.guides.bracket_pairs = gpui_monaco::options::BracketPairGuides::On;
        e.update_options(options, cx);
    });
    let settle = |cx: &mut VisualTestContext| {
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(200));
        cx.run_until_parked();
    };
    let brackets = |cx: &mut VisualTestContext| {
        editor.read_with(cx, |e, cx| {
            (
                e.bracket_colors_for_tests(cx).len(),
                e.bracket_pairs_for_tests(0..1, cx).len(),
            )
        })
    };
    settle(cx);
    assert_eq!(
        editor.read_with(cx, |e, cx| e.model().read(cx).value_length()),
        MAX + 1
    );
    assert_eq!(brackets(cx), (0, 0));
    // At the limit, the brackets are paired.
    let model = editor.read_with(cx, |e, _| e.model().clone());
    model.update(cx, |m, cx| m.edit([(MAX..MAX + 1, "")], cx).unwrap());
    settle(cx);
    assert_eq!(brackets(cx), (6, 3));
    // Past it again, they aren't.
    model.update(cx, |m, cx| m.edit([(MAX..MAX, "y")], cx).unwrap());
    assert_eq!(brackets(cx), (0, 0));
    settle(cx);
    assert_eq!(brackets(cx), (0, 0));
}

#[gpui::test]
fn cursor_options_from_editor_options(cx: &mut TestAppContext) {
    let (editor, cx) = rust_editor("a\n    b", cx);
    // `trim_whitespace_on_delete`: deleting the line break also deletes the
    // next line's indentation.
    editor.update(cx, |e, cx| {
        let mut options = e.options().clone();
        options.trim_whitespace_on_delete = true;
        e.update_options(options, cx);
        e.set_selections(&[Selection::collapsed(p(1, 2))], cx)
    });
    cx.simulate_keystrokes("delete");
    assert_eq!(text(&editor, cx), "ab");
    // `use_tab_stops: false`: Backspace in indentation deletes one space.
    editor.update(cx, |e, cx| {
        let mut options = e.options().clone();
        options.use_tab_stops = false;
        e.update_options(options, cx);
        e.model().update(cx, |m, cx| m.set_value("        x", cx));
        e.set_selections(&[Selection::collapsed(p(1, 9))], cx)
    });
    cx.simulate_keystrokes("backspace");
    assert_eq!(text(&editor, cx), "       x");
}

#[gpui::test]
fn insert_final_new_line(cx: &mut TestAppContext) {
    let (editor, cx) = editor_with_text("a\nbc", cx);
    let run = |editor: &Entity<CodeEditor>, cx: &mut VisualTestContext| {
        cx.update(|window, cx| {
            editor.update(cx, |e, cx| {
                e.run_action("editor.action.insertFinalNewLine", window, cx)
            })
        });
        cx.run_until_parked();
    };
    // Monaco keeps the selection, even at the end of the document.
    editor.update(cx, |e, cx| {
        e.set_selections(&[Selection::collapsed(p(2, 3))], cx)
    });
    run(&editor, cx);
    assert_eq!(text(&editor, cx), "a\nbc\n");
    assert_eq!(heads(&editor, cx), vec![(2, 3)]);
    // Monaco inserts one even after an empty last line.
    run(&editor, cx);
    assert_eq!(text(&editor, cx), "a\nbc\n\n");
    // One undo step each.
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(text(&editor, cx), "a\nbc\n");
    // Not in a read-only editor.
    editor.update(cx, |e, cx| {
        let mut options = e.options().clone();
        options.read_only = true;
        e.update_options(options, cx);
    });
    run(&editor, cx);
    assert_eq!(text(&editor, cx), "a\nbc\n");
}

/// Monaco `columnSelectionPaste.test.ts`, "copy retains rectangular
/// identity" and "pastes a copied rectangle into another editor": a
/// column selection's copy pastes as a block at one cursor (audit 3
/// §A.17). A copy of the same ranges selected otherwise pastes as text, as
/// does any paste with `multi_cursor_paste: Full`.
#[gpui::test]
fn column_selection_copies_paste_as_a_block(cx: &mut TestAppContext) {
    use gpui_monaco::actions::{CursorColumnSelectDown, CursorColumnSelectRight};
    let source = "<AA>\n<BB>\n<CC>\n";
    let target = "left--right\nleft--right\nleft--right";
    let (editor, cx) = editor_with_text(&format!("{source}{target}"), cx);
    let pasted = Rc::new(RefCell::new(Vec::new()));
    let sink = pasted.clone();
    cx.update(|_, cx| {
        cx.subscribe(&editor, move |_, event: &CodeEditorEvent, _| {
            if let CodeEditorEvent::DidPaste(paste) = event {
                sink.borrow_mut().push(paste.range.clone());
            }
        })
        .detach()
    });
    let select_block = |editor: &Entity<CodeEditor>, cx: &mut VisualTestContext| {
        editor.update(cx, |e, cx| {
            e.set_selections(&[Selection::collapsed(p(1, 2))], cx)
        });
        cx.dispatch_action(CursorColumnSelectRight);
        cx.dispatch_action(CursorColumnSelectRight);
        cx.dispatch_action(CursorColumnSelectDown);
        cx.dispatch_action(CursorColumnSelectDown);
    };
    let paste_at = |editor: &Entity<CodeEditor>, cx: &mut VisualTestContext, line, column| {
        editor.update(cx, |e, cx| {
            e.set_selections(&[Selection::collapsed(p(line, column))], cx)
        });
        cx.simulate_keystrokes("secondary-v");
    };
    let target_lines = |editor: &Entity<CodeEditor>, cx: &mut VisualTestContext| {
        text(editor, cx)
            .lines()
            .skip(3)
            .collect::<Vec<_>>()
            .join("\n")
    };

    select_block(&editor, cx);
    cx.simulate_keystrokes("secondary-c");
    let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(clipboard.as_deref(), Some("AA\nBB\nCC"));
    paste_at(&editor, cx, 4, 5);
    assert_eq!(
        target_lines(&editor, cx),
        "leftAA--right\nleftBB--right\nleftCC--right"
    );
    assert_eq!(heads(&editor, cx), vec![(6, 7)]);
    // Monaco `onDidPaste`: from the cursor to the end of the last row.
    assert_eq!(pasted.borrow().as_slice(), &[p(4, 5)..p(6, 7)]);
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(target_lines(&editor, cx), target);

    // The same selections made otherwise aren't a block.
    editor.update(cx, |e, cx| {
        e.set_selections(
            &[
                Selection::new(p(1, 2), p(1, 4)),
                Selection::new(p(2, 2), p(2, 4)),
                Selection::new(p(3, 2), p(3, 4)),
            ],
            cx,
        )
    });
    cx.simulate_keystrokes("secondary-c");
    paste_at(&editor, cx, 4, 5);
    assert_eq!(
        target_lines(&editor, cx),
        "leftAA\nBB\nCC--right\nleft--right\nleft--right"
    );
    cx.simulate_keystrokes("secondary-z");

    // Nor with `multi_cursor_paste: Full`.
    editor.update(cx, |e, cx| {
        let mut options = e.options().clone();
        options.multi_cursor_paste = gpui_monaco::cursor::MultiCursorPaste::Full;
        e.update_options(options, cx);
    });
    select_block(&editor, cx);
    cx.simulate_keystrokes("secondary-c");
    paste_at(&editor, cx, 4, 5);
    assert_eq!(
        target_lines(&editor, cx),
        "leftAA\nBB\nCC--right\nleft--right\nleft--right"
    );
}

/// Monaco `getPlainTextToCopy`: copies use the model's line ending (audit
/// 3 §A.18).
#[gpui::test]
fn copies_use_the_models_line_ending(cx: &mut TestAppContext) {
    let (editor, cx) = editor_with_text("one\r\ntwo\r\nthree", cx);
    editor.update(cx, |e, cx| {
        e.set_selections(&[Selection::new(p(1, 2), p(2, 3))], cx)
    });
    cx.simulate_keystrokes("secondary-c");
    let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(clipboard.as_deref(), Some("ne\r\ntw"));
    // A whole line copied from an empty selection.
    editor.update(cx, |e, cx| {
        e.set_selections(&[Selection::collapsed(p(3, 1))], cx)
    });
    cx.simulate_keystrokes("secondary-c");
    let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(clipboard.as_deref(), Some("three\r\n"));
    // Pasting it back still inserts a line above.
    cx.simulate_keystrokes("secondary-v");
    assert_eq!(text(&editor, cx), "one\r\ntwo\r\nthree\r\nthree");
}

/// A block-selection-mode editor with deterministic layout for mouse tests.
fn block_editor<'a>(
    source: &str,
    wrap_column: Option<u32>,
    cx: &'a mut TestAppContext,
) -> (Entity<CodeEditor>, &'a mut VisualTestContext) {
    let (editor, cx) = editor_with_text(source, cx);
    editor.update(cx, |e, cx| {
        let mut options = e.options().clone();
        options.multi_cursor_modifier = gpui_monaco::options::MultiCursorModifier::CtrlCmd;
        options.sticky_scroll.enabled = false;
        options.minimap.enabled = false;
        options.drag_and_drop = false;
        if let Some(column) = wrap_column {
            options.word_wrap = gpui_monaco::options::WordWrap::WordWrapColumn;
            options.word_wrap_column = column;
        }
        e.update_options(options, cx);
        e.set_block_selection_mode(true, cx);
    });
    block_draw(cx);
    (editor, cx)
}

fn block_draw(cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
    });
    cx.run_until_parked();
}

fn block_modifiers() -> gpui::Modifiers {
    if cfg!(target_os = "macos") {
        gpui::Modifiers {
            platform: true,
            ..Default::default()
        }
    } else {
        gpui::Modifiers {
            control: true,
            ..Default::default()
        }
    }
}

/// A mouse point over 0-based model `(row, column)`, at the cell's start
/// offset like Monaco's mouse columns.
fn block_point(
    editor: &Entity<CodeEditor>,
    cx: &mut VisualTestContext,
    row: u32,
    column: u32,
) -> gpui::Point<gpui::Pixels> {
    editor
        .read_with(cx, |editor, _| {
            editor.scrolled_visible_position(PointUtf16::new(row, column))
        })
        .unwrap()
        + gpui::point(gpui::px(1.), gpui::px(2.))
}

fn block_drag(
    editor: &Entity<CodeEditor>,
    cx: &mut VisualTestContext,
    from: (u32, u32),
    to: (u32, u32),
) {
    let modifiers = block_modifiers();
    let start = block_point(editor, cx, from.0, from.1);
    let end = block_point(editor, cx, to.0, to.1);
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, modifiers);
    cx.simulate_mouse_move(
        gpui::point(start.x + gpui::px(2.), start.y),
        gpui::MouseButton::Left,
        modifiers,
    );
    cx.simulate_mouse_move(end, gpui::MouseButton::Left, modifiers);
    cx.simulate_mouse_up(end, gpui::MouseButton::Left, modifiers);
    block_draw(cx);
}

/// A host block selection copies a true rectangle: short and empty rows are
/// padded to the selected visible width, and dragging upward still copies
/// rows top to bottom.
#[gpui::test]
fn block_selection_copy_pads_short_rows_and_reversed_drag(cx: &mut TestAppContext) {
    let (editor, cx) = block_editor("abcdef\nxy\n\nabcdef", None, cx);
    block_drag(&editor, cx, (0, 1), (3, 4));
    cx.simulate_keystrokes("secondary-c");
    let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(clipboard.as_deref(), Some("bcd\ny  \n   \nbcd"));

    block_drag(&editor, cx, (3, 4), (0, 1));
    cx.simulate_keystrokes("secondary-c");
    let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(clipboard.as_deref(), Some("bcd\ny  \n   \nbcd"));
}

/// The block selection is drawn as one uniform rectangle over every selected
/// view line, including short and empty rows.
#[gpui::test]
fn block_selection_spans_are_uniform_rectangles_over_short_rows(cx: &mut TestAppContext) {
    let (editor, cx) = block_editor("abcdef\nxy\n\nabcdef", None, cx);
    block_drag(&editor, cx, (0, 1), (3, 4));
    let spans = editor.read_with(cx, |editor, _| editor.selection_spans_for_tests());
    assert_eq!(
        spans.iter().map(|&(line, _, _)| line).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    let (left, right) = (spans[0].1, spans[0].2);
    assert!(right > left);
    for &(_, from, to) in &spans {
        assert!((from - left).abs() < gpui::px(0.6), "{spans:?}");
        assert!((to - right).abs() < gpui::px(0.6), "{spans:?}");
    }
}

/// Block selection rows are view lines: a wrapped model row contributes one
/// row per segment to both the rectangle and its copy.
#[gpui::test]
fn block_selection_copy_uses_wrapped_view_line_rows(cx: &mut TestAppContext) {
    let (editor, cx) = block_editor("aaaa bbbb cccc dddd\nxy\n123456", Some(10), cx);
    assert!(
        editor
            .read_with(cx, |editor, _| editor.view_line_segments_for_tests())
            .len()
            >= 4
    );
    // From the first wrapped segment to the "123456" row, visible columns
    // 1..3.
    block_drag(&editor, cx, (0, 1), (2, 3));
    cx.simulate_keystrokes("secondary-c");
    let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(clipboard.as_deref(), Some("aa\ncc\ny \n23"));
    let spans = editor.read_with(cx, |editor, _| editor.selection_spans_for_tests());
    assert_eq!(
        spans.iter().map(|&(line, _, _)| line).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    let width = spans[0].2 - spans[0].1;
    for &(_, from, to) in &spans {
        assert!((to - from - width).abs() < gpui::px(0.6), "{spans:?}");
    }
}

/// Cutting a block keeps working with short and empty rows: the clipboard
/// gets the padded rectangle while only existing characters are deleted.
#[gpui::test]
fn block_selection_cut_deletes_existing_characters_only(cx: &mut TestAppContext) {
    let (editor, cx) = block_editor("abcdef\nxy\n\nabcdef", None, cx);
    block_drag(&editor, cx, (0, 1), (3, 4));
    cx.simulate_keystrokes("secondary-x");
    let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(clipboard.as_deref(), Some("bcd\ny  \n   \nbcd"));
    assert_eq!(text(&editor, cx), "aef\nx\n\naef");
}

/// A plain line model for testing rectangular copy math directly.
struct BlockModel(Vec<String>);

impl gpui_monaco::cursor::CursorModel for BlockModel {
    fn line_count(&self) -> u32 {
        self.0.len() as u32
    }

    fn line_content(&self, row: u32) -> String {
        self.0.get(row as usize).cloned().unwrap_or_default()
    }

    fn line_max_column(&self, row: u32) -> u32 {
        self.line_content(row).encode_utf16().count() as u32
    }
}

fn block_copy_rows(
    source: &str,
    tab_size: u32,
    from_row: u32,
    from: u32,
    to_row: u32,
    to: u32,
) -> Vec<String> {
    let model = BlockModel(source.split('\n').map(str::to_string).collect());
    let config = gpui_monaco::cursor::CursorConfig {
        tab_size,
        ..Default::default()
    };
    gpui_monaco::cursor::block_copy_rows(
        &config,
        &model,
        gpui_monaco::cursor::ColumnSelectData {
            from_row,
            from_visible_column: from,
            to_row,
            to_visible_column: to,
        },
    )
}

fn block_visible_width(row: &str, tab_size: u32) -> u32 {
    let mut visible = 0;
    for ch in row.chars() {
        visible = if ch == '\t' {
            visible + tab_size - visible % tab_size
        } else if (ch as u32) >= 0x2e80 && (ch as u32) <= 0xd7af {
            visible + 2
        } else {
            visible + 1
        };
    }
    visible
}

#[test]
fn block_copy_pads_short_and_empty_rows_to_equal_visible_width() {
    let rows = block_copy_rows("abcdef\nxy\n\nabcdef", 4, 0, 1, 3, 4);
    assert_eq!(rows, ["bcd", "y  ", "   ", "bcd"]);
    assert!(rows.iter().all(|row| block_visible_width(row, 4) == 3));
}

#[test]
fn block_copy_reversed_drag_copies_top_to_bottom() {
    let rows = block_copy_rows("abcdef\nxy\n123456", 4, 2, 4, 0, 1);
    assert_eq!(rows, ["bcd", "y  ", "234"]);
    assert!(rows.iter().all(|row| block_visible_width(row, 4) == 3));
}

#[test]
fn block_copy_wide_char_boundaries_pad_to_equal_visible_width() {
    // Visible column 1 is inside the first wide character (nearest boundary
    // is its start), and column 3 is just past the next character: "你a" is
    // three visible columns, so the other rows pad to three.
    let rows = block_copy_rows("你abcd\nabcdef\nxy", 4, 0, 1, 2, 3);
    assert_eq!(rows, ["你a", "bc ", "y  "]);
    assert!(rows.iter().all(|row| block_visible_width(row, 4) == 3));
}

#[test]
fn block_copy_tab_boundaries_pad_to_equal_visible_width() {
    // A tab split by the boundaries is kept whole and measured in visible
    // columns; every other row is padded to the same visible width.
    let rows = block_copy_rows("a\tbc\nabcdef\nxy", 4, 0, 1, 2, 4);
    assert_eq!(rows, ["\t", "bcd ", "y   "]);
    assert!(rows.iter().all(|row| block_visible_width(row, 4) == 4));
}
