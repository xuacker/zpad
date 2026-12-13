//! Qem-backed huge-file editing view.
//!
//! Normal documents stay on `TextModel`/gpui-monaco; files above the
//! configured huge-file threshold use Qem as a second, isolated engine. Qem
//! owns its mmap/piece-table and background indexing; this module keeps the
//! single UI owner and maps its viewport/cursor/edit types into the app.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::{FocusHandle, ScrollStrategy, UniformListScrollHandle};
pub use qem::TextPosition as QemPosition;
use qem::{
    DocumentEncoding, DocumentOpenOptions, DocumentSession, TextPosition, TextSelection,
    ViewportRequest,
};
use zpad_core::encoding::Encoding;

const VIEWPORT_MAX_COLS: usize = 4096;

pub struct QemState {
    pub session: DocumentSession,
    pub path: PathBuf,
    pub cursor: TextPosition,
    pub anchor: TextPosition,
    pub scroll: UniformListScrollHandle,
    pub focus: FocusHandle,
    pub horizontal_cols: usize,
    pub find_query: String,
}

impl QemState {
    pub fn open(
        path: PathBuf,
        encoding: Encoding,
        focus: FocusHandle,
        scroll: UniformListScrollHandle,
    ) -> Result<Self, String> {
        let mut session = DocumentSession::new();
        let fallback = qem_encoding(encoding);
        session
            .open_file_with_options(
                path.clone(),
                DocumentOpenOptions::new().with_auto_encoding_detection_and_fallback(fallback),
            )
            .map_err(|error| error.to_string())?;
        Ok(Self {
            session,
            path,
            cursor: TextPosition::new(0, 0),
            anchor: TextPosition::new(0, 0),
            scroll,
            focus,
            horizontal_cols: 0,
            find_query: String::new(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_dirty(&self) -> bool {
        self.session.is_dirty()
    }

    pub fn is_indexing(&self) -> bool {
        self.session.document().is_indexing()
    }

    pub fn encoding_label(&self) -> String {
        self.session.document().encoding().name().to_string()
    }

    pub fn file_len(&self) -> usize {
        self.session.file_len()
    }

    pub fn line_count(&self) -> usize {
        self.session.display_line_count().max(1)
    }

    pub fn cursor(&self) -> TextPosition {
        self.cursor
    }

    pub fn anchor(&self) -> TextPosition {
        self.anchor
    }

    pub fn selection(&self) -> TextSelection {
        TextSelection::new(self.anchor, self.cursor)
    }

    pub fn is_caret(&self) -> bool {
        self.cursor == self.anchor
    }

    pub fn line_len(&self, line0: usize) -> usize {
        self.session.document().line_len_chars(line0)
    }

    pub fn set_cursor(&mut self, position: TextPosition, extend: bool) {
        let position = self.session.clamp_position(position);
        self.cursor = position;
        if !extend {
            self.anchor = position;
        }
        self.reveal_cursor();
    }

    pub fn move_cursor(&mut self, movement: CursorMove, page: usize, extend: bool) {
        let mut line = self.cursor.line0();
        let mut col = self.cursor.col0();
        let rows = self.line_count();
        match movement {
            CursorMove::Left => {
                if col > 0 {
                    col -= 1;
                } else if line > 0 {
                    line -= 1;
                    col = self.line_len(line);
                }
            }
            CursorMove::Right => {
                let len = self.line_len(line);
                if col < len {
                    col += 1;
                } else if line + 1 < rows {
                    line += 1;
                    col = 0;
                }
            }
            CursorMove::Up => line = line.saturating_sub(1),
            CursorMove::Down => line = (line + 1).min(rows.saturating_sub(1)),
            CursorMove::PageUp => line = line.saturating_sub(page.max(1)),
            CursorMove::PageDown => line = (line + page.max(1)).min(rows.saturating_sub(1)),
            CursorMove::Home => col = 0,
            CursorMove::End => col = self.line_len(line),
        }
        let col = col.min(self.line_len(line));
        self.set_cursor(TextPosition::new(line, col), extend);
    }

    pub fn viewport_lines(&self, first: usize, count: usize) -> Vec<String> {
        let request = ViewportRequest::new(first, count)
            .with_columns(self.horizontal_cols, VIEWPORT_MAX_COLS);
        self.session
            .document()
            .read_viewport(request)
            .rows()
            .iter()
            .map(|row| row.text().to_string())
            .collect()
    }

    pub fn row_count(&self) -> usize {
        self.line_count()
    }

    pub fn scroll_to_line(&self, line: usize) {
        let line = line.min(self.line_count().saturating_sub(1));
        self.scroll.scroll_to_item(line, ScrollStrategy::Top);
    }

    pub fn top_line(&self, fallback_row_height: f32) -> usize {
        let state = self.scroll.0.borrow();
        let distance = (-f32::from(state.base_handle.offset().y)).max(0.0);
        let rows = self.line_count();
        let measured = state
            .last_item_size
            .filter(|_| rows > 0)
            .map(|size| f32::from(size.contents.height) / rows as f32)
            .filter(|height| *height >= 1.0);
        let row_height = measured.unwrap_or(fallback_row_height).max(1.0);
        (distance / row_height).floor() as usize
    }

    pub fn scroll_y(&self) -> f32 {
        let offset = self.scroll.0.borrow().base_handle.offset().y;
        (-f32::from(offset)).max(0.0)
    }

    pub fn restore_scroll_y(&self, y: f32, row_height: f32) {
        if y > 0.0 {
            let line = (y / row_height.max(1.0)).floor() as usize;
            self.scroll_to_line(line);
        }
    }

    fn reveal_cursor(&mut self) {
        let line = self.cursor.line0();
        self.scroll.scroll_to_item(line, ScrollStrategy::Nearest);
        let col = self.cursor.col0();
        if col < self.horizontal_cols {
            self.horizontal_cols = col.saturating_sub(8);
        } else if col > self.horizontal_cols + 160 {
            self.horizontal_cols = col.saturating_sub(32);
        }
    }

    pub fn find(&mut self, needle: &str, forward: bool) -> bool {
        if needle.is_empty() {
            return false;
        }
        let found = {
            let document = self.session.document();
            if forward {
                document.find_next(needle, self.cursor)
            } else {
                document.find_prev(needle, self.cursor)
            }
        };
        let Some(found) = found else {
            return false;
        };
        self.cursor = found.start();
        self.anchor = found.end();
        self.reveal_cursor();
        true
    }

    /// Literal matches from the document start, capped by the caller. Qem's
    /// find API is literal-only, so regex/hex fall back to a clear error in
    /// the unified search panel.
    pub fn find_all(&self, needle: &str, limit: usize) -> Vec<(TextPosition, TextPosition)> {
        if needle.is_empty() {
            return Vec::new();
        }
        let document = self.session.document();
        let mut at = TextPosition::new(0, 0);
        let mut hits = Vec::new();
        while hits.len() < limit {
            let Some(found) = document.find_next(needle, at) else {
                break;
            };
            let start = found.start();
            let end = found.end();
            if start == end {
                break;
            }
            hits.push((start, end));
            at = end;
        }
        hits
    }

    /// Replaces every literal match in one pass, applying from the end so
    /// earlier positions remain valid. Returns the number of replacements.
    pub fn replace_all_literal(
        &mut self,
        needle: &str,
        replacement: &str,
        limit: usize,
    ) -> Result<usize, String> {
        let hits = self.find_all(needle, limit);
        for (start, end) in hits.iter().rev() {
            self.session
                .try_replace_selection(TextSelection::new(*start, *end), replacement)
                .map_err(|error| error.to_string())?;
        }
        Ok(hits.len())
    }

    pub fn selected_text(&self) -> Option<String> {
        if self.is_caret() {
            None
        } else {
            Some(
                self.session
                    .read_selection(self.selection())
                    .text()
                    .to_string(),
            )
        }
    }

    pub fn cut_selection(&mut self) -> Result<Option<String>, String> {
        if self.is_caret() {
            return Ok(None);
        }
        let cut = self
            .session
            .try_cut_selection(self.selection())
            .map_err(|error| error.to_string())?;
        self.cursor = cut.cursor();
        self.anchor = self.cursor;
        self.reveal_cursor();
        Ok(Some(cut.text().to_string()))
    }

    pub fn insert(&mut self, text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Ok(());
        }
        let selection = self.selection();
        let cursor = if selection.is_caret() {
            self.session
                .try_insert(self.cursor, text)
                .map_err(|error| error.to_string())?
        } else {
            self.session
                .try_replace_selection(selection, text)
                .map_err(|error| error.to_string())?
        };
        self.cursor = cursor;
        self.anchor = cursor;
        self.reveal_cursor();
        Ok(())
    }

    pub fn backspace(&mut self) -> Result<(), String> {
        let result = if self.is_caret() {
            self.session
                .try_backspace(self.cursor)
                .map_err(|error| error.to_string())?
        } else {
            self.session
                .try_backspace_selection(self.selection())
                .map_err(|error| error.to_string())?
        };
        if result.changed() {
            self.cursor = result.cursor();
            self.anchor = self.cursor;
            self.reveal_cursor();
        }
        Ok(())
    }

    pub fn delete_forward(&mut self) -> Result<(), String> {
        let result = if self.is_caret() {
            self.session
                .try_delete_forward(self.cursor)
                .map_err(|error| error.to_string())?
        } else {
            self.session
                .try_delete_forward_selection(self.selection())
                .map_err(|error| error.to_string())?
        };
        if result.changed() {
            self.cursor = result.cursor();
            self.anchor = self.cursor;
            self.reveal_cursor();
        }
        Ok(())
    }

    pub fn undo(&mut self) -> Result<(), String> {
        let result = self.session.try_undo().map_err(|error| error.to_string())?;
        if let Some(cursor) = result.cursor() {
            self.cursor = cursor;
            self.anchor = cursor;
            self.reveal_cursor();
        }
        Ok(())
    }

    pub fn redo(&mut self) -> Result<(), String> {
        let result = self.session.try_redo().map_err(|error| error.to_string())?;
        if let Some(cursor) = result.cursor() {
            self.cursor = cursor;
            self.anchor = cursor;
            self.reveal_cursor();
        }
        Ok(())
    }

    pub fn save(&mut self) -> Result<(), String> {
        self.session.save().map_err(|error| error.to_string())
    }

    pub fn save_as(&mut self, path: PathBuf) -> Result<(), String> {
        self.session
            .save_as(path.clone())
            .map_err(|error| error.to_string())?;
        self.path = path;
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub enum CursorMove {
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

pub type SharedQem = Rc<RefCell<QemState>>;

fn qem_encoding(encoding: Encoding) -> DocumentEncoding {
    let label = match encoding {
        Encoding::Utf8 | Encoding::Utf8Bom => "utf-8",
        Encoding::Utf16Le => "utf-16le",
        Encoding::Utf16Be => "utf-16be",
        Encoding::Utf32Le | Encoding::Utf32Be => "utf-8",
        Encoding::Gbk => "gbk",
        Encoding::Gb18030 => "gb18030",
        Encoding::Big5 => "big5",
        Encoding::ShiftJis => "shift-jis",
        Encoding::EucJp => "euc-jp",
        Encoding::EucKr => "euc-kr",
        Encoding::Iso88591 => "windows-1252",
        Encoding::Windows1251 => "windows-1251",
        Encoding::Windows1252 => "windows-1252",
    };
    DocumentEncoding::from_label(label).unwrap_or_else(DocumentEncoding::utf8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qem_restores_unsaved_edits_from_sidecar() {
        let dir = std::env::temp_dir().join(format!(
            "zpad-qem-recovery-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("huge.txt");
        let chunk = "recovery line\n".repeat(4096);
        let mut body = String::new();
        while body.len() < 2 * 1024 * 1024 {
            body.push_str(&chunk);
        }
        std::fs::write(&path, &body).unwrap();
        {
            let mut session = DocumentSession::new();
            session
                .open_file_with_options(
                    path.clone(),
                    DocumentOpenOptions::new()
                        .with_auto_encoding_detection_and_fallback(DocumentEncoding::utf8()),
                )
                .unwrap();
            session
                .try_insert(TextPosition::new(0, 0), "RECOVERED ")
                .unwrap();
            assert!(session.is_dirty());
            session.document_mut().flush_session().unwrap();
        }
        {
            let mut session = DocumentSession::new();
            session
                .open_file_with_options(
                    path.clone(),
                    DocumentOpenOptions::new()
                        .with_auto_encoding_detection_and_fallback(DocumentEncoding::utf8()),
                )
                .unwrap();
            assert!(session.is_dirty(), "Qem should restore its editlog sidecar");
            assert!(session.text().starts_with("RECOVERED "));
            // Saving clears the recovery sidecar.
            session.save().unwrap();
        }
        let mut session = DocumentSession::new();
        session
            .open_file_with_options(
                path.clone(),
                DocumentOpenOptions::new()
                    .with_auto_encoding_detection_and_fallback(DocumentEncoding::utf8()),
            )
            .unwrap();
        assert!(session.text().starts_with("RECOVERED "));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn qem_edits_saves_and_undoes() {
        let dir = std::env::temp_dir().join(format!(
            "zpad-qem-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("huge.txt");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        {
            let mut session = DocumentSession::new();
            session
                .open_file_with_options(
                    path.clone(),
                    DocumentOpenOptions::new()
                        .with_auto_encoding_detection_and_fallback(DocumentEncoding::utf8()),
                )
                .unwrap();
            assert_eq!(session.text(), "one\ntwo\nthree\n");
            let cursor = session.try_insert(TextPosition::new(1, 0), "new ").unwrap();
            assert_eq!(cursor.line0(), 1);
            assert_eq!(cursor.col0(), 4);
            assert!(session.is_dirty());
            session.save().unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "one\nnew two\nthree\n"
            );
            assert!(!session.is_dirty());
            assert!(session.try_undo().unwrap().changed());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
