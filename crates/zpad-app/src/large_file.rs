//! Read-only virtual view state for files that are too large for the
//! editable `TextModel`/`Rope` path.
//!
//! The editor path is deliberately untouched: these files are mapped with
//! `zpad-text`, indexed in the background, and rendered a screen at a time by
//! the GPUI `uniform_list` in `main.rs`. The mmap is shared with the search
//! worker, so opening and searching a 1 GiB file does not copy its text.

use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use gpui::{FocusHandle, ScrollStrategy, UniformListScrollHandle};
use zpad_text::{DEFAULT_BLOCK_SIZE, DocumentSnapshot, LineIndex, MmapDocument};

const FIRST_LINES: usize = 128;

/// Immutable data the virtual renderer and search workers share. Replacing
/// the index (after a background build) replaces this value atomically from
/// the UI's point of view.
#[derive(Clone)]
pub struct LargeSource {
    snapshot: DocumentSnapshot,
    index: Option<Arc<LineIndex>>,
    first_lines: Arc<Vec<String>>,
    eol: &'static str,
}

impl LargeSource {
    fn new(snapshot: DocumentSnapshot, index: Option<Arc<LineIndex>>) -> Result<Self> {
        let first = snapshot
            .first_lines(FIRST_LINES)
            .context("read the first lines")?;
        // A malformed file can have a multi-gigabyte first line. The first
        // screen only needs a fragment; the full line stays in the mmap.
        let first_lines = Arc::new(first.into_iter().map(|line| clip(line, 4096)).collect());
        let eol = detect_eol(snapshot.bytes());
        Ok(Self {
            snapshot,
            index,
            first_lines,
            eol,
        })
    }

    pub fn snapshot(&self) -> &DocumentSnapshot {
        &self.snapshot
    }

    pub fn index(&self) -> Option<&Arc<LineIndex>> {
        self.index.as_ref()
    }

    pub fn version(&self) -> u64 {
        self.snapshot.version()
    }

    /// Number of rows the virtual list can currently address. Before the
    /// background index lands this is the small first screen, which keeps
    /// the first frame immediate.
    pub fn row_count(&self) -> usize {
        match self.index.as_ref() {
            Some(index) => usize::try_from(index.line_count()).unwrap_or(usize::MAX),
            None => self.first_lines.len(),
        }
    }

    /// The real line count is unknown until the index exists.
    pub fn known_line_count(&self) -> Option<u64> {
        self.index.as_ref().map(|index| index.line_count())
    }

    /// Visible rows for one frame. The first line start is resolved once and
    /// the rest follow terminators, so a 40-row screen does one block scan
    /// rather than forty.
    pub fn lines(&self, first: u64, count: usize) -> Vec<String> {
        match self.index.as_ref() {
            Some(index) => self
                .snapshot
                .line_ranges(index, first, count)
                .into_iter()
                .map(|range| line_fragment(&self.snapshot, range, 4096))
                .collect(),
            None => {
                let start = usize::try_from(first).unwrap_or(usize::MAX);
                self.first_lines
                    .iter()
                    .skip(start)
                    .take(count)
                    .cloned()
                    .collect()
            }
        }
    }

    pub fn eol(&self) -> &'static str {
        self.eol
    }

    pub fn size(&self) -> u64 {
        self.snapshot.file_len()
    }
}

/// UI-local state for one read-only large-file tab.
pub struct LargeFileState {
    pub source: Arc<LargeSource>,
    pub scroll: UniformListScrollHandle,
    pub focus: FocusHandle,
    pub indexing: bool,
    pub index_error: Option<String>,
    /// Selected whole-line range for copying from the read-only view.
    pub selection: Option<(u64, u64)>,
    /// Horizontal pixel offset for Shift+wheel scrolling.
    pub horizontal_offset: f32,
    /// A session/scroll restore requested before the index existed. It is
    /// applied as soon as the list can address the target line.
    restore_scroll_y: Option<f32>,
}

impl LargeFileState {
    pub fn from_snapshot(
        snapshot: DocumentSnapshot,
        focus: FocusHandle,
        scroll: UniformListScrollHandle,
    ) -> Result<Self> {
        let source = Arc::new(LargeSource::new(snapshot, None)?);
        Ok(Self {
            source,
            scroll,
            focus,
            indexing: true,
            index_error: None,
            selection: None,
            horizontal_offset: 0.0,
            restore_scroll_y: None,
        })
    }

    /// Re-maps a changed file while keeping the focus and scroll handles the
    /// existing tab already owns.
    pub fn reload(&mut self, path: &Path) -> Result<()> {
        let snapshot = Arc::new(MmapDocument::open(path)?);
        self.replace_snapshot(snapshot)
    }

    /// Installs a new snapshot (e.g. the cached UTF-8 conversion of an
    /// encoded large file) and marks the line index for rebuilding.
    pub fn replace_snapshot(&mut self, snapshot: DocumentSnapshot) -> Result<()> {
        self.source = Arc::new(LargeSource::new(snapshot, None)?);
        self.indexing = true;
        self.index_error = None;
        Ok(())
    }

    pub fn install_index(&mut self, index: LineIndex, row_height: f32) {
        let source = LargeSource::new(self.source.snapshot().clone(), Some(Arc::new(index)));
        match source {
            Ok(source) => {
                self.source = Arc::new(source);
                self.index_error = None;
            }
            Err(err) => self.index_error = Some(err.to_string()),
        }
        self.indexing = false;
        if let Some(y) = self.restore_scroll_y.take() {
            self.scroll_to_pixel_y(y, row_height);
        }
    }

    pub fn mark_index_error(&mut self, error: String) {
        self.indexing = false;
        self.index_error = Some(error);
    }

    pub fn set_pending_scroll_y(&mut self, y: f32) {
        self.restore_scroll_y = Some(y.max(0.0));
    }

    /// Applies a saved pixel scroll position even when the index has not
    /// arrived yet; it is replayed by `install_index` later.
    pub fn scroll_to_pixel_y(&mut self, y: f32, row_height: f32) {
        let y = y.max(0.0);
        if self.source.index().is_none() {
            self.restore_scroll_y = Some(y);
            return;
        }
        let row_height = row_height.max(1.0);
        let line = (y / row_height).round().max(0.0) as u64;
        self.scroll_to_line(line);
    }

    pub fn scroll_to_line(&self, line: u64) {
        let rows = self.source.row_count();
        if rows == 0 {
            return;
        }
        let line = usize::try_from(line)
            .unwrap_or(usize::MAX)
            .min(rows.saturating_sub(1));
        self.scroll.scroll_to_item(line, ScrollStrategy::Top);
    }

    pub fn select_line(&mut self, line: u64, extend: bool) {
        match (self.selection, extend) {
            (Some((first, last)), true) => {
                self.selection = Some((first.min(line), last.max(line)));
            }
            _ => self.selection = Some((line, line)),
        }
    }

    pub fn selected_text(&self, max_bytes: usize) -> Option<String> {
        let (first, last) = self.selection?;
        let mut out = String::new();
        for line in first..=last {
            let text = match self.source.index() {
                Some(index) => self.snapshot_text(index, line).unwrap_or_default(),
                None => self.source.lines(line, 1).pop().unwrap_or_default(),
            };
            if !out.is_empty() {
                out.push('\n');
            }
            if out.len() + text.len() > max_bytes {
                let room = max_bytes.saturating_sub(out.len());
                let mut end = room.min(text.len());
                while end > 0 && !text.is_char_boundary(end) {
                    end -= 1;
                }
                out.push_str(&text[..end]);
                break;
            }
            out.push_str(&text);
        }
        Some(out)
    }

    fn snapshot_text(&self, index: &Arc<LineIndex>, line: u64) -> Option<String> {
        Some(
            self.source
                .snapshot()
                .line_text(index, line)
                .ok()?
                .to_string(),
        )
    }

    pub fn top_line(&self, fallback_row_height: f32) -> usize {
        let state = self.scroll.0.borrow();
        let offset = state.base_handle.offset().y;
        let distance = (-f32::from(offset)).max(0.0);
        let rows = self.source.row_count();
        // `uniform_list` reports the measured content height after its first
        // layout. Using that exact item height avoids a one-line drift in the
        // header when text metrics round differently from our CSS height.
        let measured = state
            .last_item_size
            .filter(|_| rows > 0)
            .map(|size| f32::from(size.contents.height) / rows as f32)
            .filter(|height| *height >= 1.0);
        let row_height = measured.unwrap_or(fallback_row_height).max(1.0);
        (distance / row_height).floor() as usize
    }

    /// Session files store a positive distance from the top.
    pub fn scroll_y(&self) -> f32 {
        let offset = self.scroll.0.borrow().base_handle.offset().y;
        (-f32::from(offset)).max(0.0)
    }
}

/// Runs on the indexing thread. UTF-8 validation is deliberately done here,
/// not at open, so the first screen never waits for a 1 GiB pass.
pub fn build_large_index(snapshot: &DocumentSnapshot) -> Result<LineIndex, String> {
    snapshot
        .validate_utf8()
        .map_err(|_| "large files must be valid UTF-8 in this phase".to_string())?;
    Ok(LineIndex::build(snapshot.bytes(), DEFAULT_BLOCK_SIZE))
}

/// Cheap gate for a file's first 64 KiB. The background index still validates
/// the whole file before the list switches to it.
pub fn utf8_prefix_ok(bytes: &[u8]) -> bool {
    let end = bytes.len().min(64 * 1024);
    if simdutf8::basic::from_utf8(&bytes[..end]).is_ok() {
        return true;
    }
    match std::str::from_utf8(&bytes[..end]) {
        Ok(_) => true,
        Err(err) => err.error_len().is_none() && err.valid_up_to() + 3 >= end,
    }
}

/// Returns the first head/middle/tail sample that is not valid UTF-8, or
/// `None` when all sampled windows are valid. This lets a huge file choose
/// between the mmap path and an encoding conversion without scanning
/// gigabytes on every open. Lines cut by a window boundary are skipped to a
/// newline (or leading continuation bytes) before validation.
pub fn invalid_utf8_sample(
    path: &Path,
    file_len: u64,
    sample_bytes: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    let sample_bytes = sample_bytes.max(1) as u64;
    let starts = [
        (0, false),
        (file_len.saturating_sub(sample_bytes) / 2, true),
        (file_len.saturating_sub(sample_bytes), true),
    ];
    for (start, skip_partial) in starts {
        if start > 0 && start >= file_len {
            continue;
        }
        let bytes = read_sample(path, start, sample_bytes)?;
        if bytes.is_empty() {
            continue;
        }
        if !sample_is_utf8(&bytes, skip_partial) {
            return Ok(Some(bytes));
        }
    }
    Ok(None)
}

fn read_sample(path: &Path, offset: u64, len: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::with_capacity(len.min(4 << 20) as usize);
    file.take(len).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Validates a whole file as UTF-8 with bounded memory. Used for files up to
/// the 200 MB decoder cap, where the ~50 ms scan is cheap and avoids any
/// sampling false negative; huge files use [`invalid_utf8_sample`] instead.
pub fn file_is_utf8(path: &Path) -> std::io::Result<bool> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path)?;
    let mut buffer = vec![0u8; 1 << 20];
    let mut carry = Vec::new();
    loop {
        let start = carry.len();
        let read = file.read(&mut buffer[start..])?;
        if read == 0 {
            return Ok(carry.is_empty());
        }
        let end = start + read;
        carry.extend_from_slice(&buffer[start..end]);
        if simdutf8::basic::from_utf8(&carry).is_ok() {
            carry.clear();
            continue;
        }
        match std::str::from_utf8(&carry) {
            Ok(_) => carry.clear(),
            Err(err) if err.error_len().is_none() => {
                // Keep the incomplete trailing sequence for the next chunk.
                carry.drain(..err.valid_up_to());
            }
            Err(_) => return Ok(false),
        }
    }
}

fn sample_is_utf8(bytes: &[u8], skip_partial: bool) -> bool {
    let mut start = 0;
    if skip_partial {
        if let Some(newline) = bytes.iter().position(|byte| *byte == b'\n') {
            start = newline + 1;
        } else {
            while start < 3
                && bytes
                    .get(start)
                    .is_some_and(|byte| (0x80..=0xBF).contains(byte))
            {
                start += 1;
            }
        }
    }
    if simdutf8::basic::from_utf8(&bytes[start..]).is_ok() {
        return true;
    }
    match std::str::from_utf8(&bytes[start..]) {
        Ok(_) => true,
        Err(err) => err.error_len().is_none(),
    }
}

/// Reads at most `max_bytes` from a line before UTF-8 validation. A file can
/// contain a single multi-gigabyte line; validating the whole line for every
/// repaint would stall the UI even though only a fragment is visible.
fn line_fragment(snapshot: &MmapDocument, range: Range<u64>, max_bytes: usize) -> String {
    let end = range.start.saturating_add(max_bytes as u64).min(range.end);
    let Ok(bytes) = snapshot.read(range.start..end) else {
        return String::new();
    };
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        // The fragment ends in the middle of a code point. The bytes before
        // that point are valid; dropping the partial code point is correct.
        Err(err) if err.error_len().is_none() => std::str::from_utf8(&bytes[..err.valid_up_to()])
            .unwrap_or("")
            .to_string(),
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn clip(line: &str, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + 4);
    out.push_str(&line[..end]);
    out.push('…');
    out
}

fn detect_eol(bytes: &[u8]) -> &'static str {
    let head = &bytes[..bytes.len().min(64 * 1024)];
    if head.windows(2).any(|window| window == b"\r\n") {
        "CRLF"
    } else if head.contains(&b'\r') {
        "CR"
    } else {
        "LF"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_prefix_allows_a_split_code_point() {
        let mut text = "a".repeat(65_535);
        text.push('中');
        assert!(utf8_prefix_ok(text.as_bytes()));
    }

    #[test]
    fn utf8_prefix_rejects_invalid_bytes() {
        assert!(!utf8_prefix_ok(b"ok\xffbad"));
    }

    #[test]
    fn detects_line_endings() {
        assert_eq!(detect_eol(b"a\r\nb\n"), "CRLF");
        assert_eq!(detect_eol(b"a\rb\n"), "CR");
        assert_eq!(detect_eol(b"a\nb"), "LF");
    }

    #[test]
    fn contiguous_rows_share_the_index_lookup() {
        let path = std::env::temp_dir().join(format!(
            "zpad-large-source-{}-{:?}.txt",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::write(&path, "a\r\nb\r\nc\r\nd\r\n").unwrap();
        let snapshot = Arc::new(MmapDocument::open(&path).unwrap());
        let index = Arc::new(LineIndex::build(snapshot.bytes(), 4));
        let source = LargeSource::new(snapshot, Some(index)).unwrap();
        assert_eq!(source.lines(1, 2), vec!["b", "c"]);
        assert_eq!(source.known_line_count(), Some(5));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_huge_line_is_validated_only_to_the_visible_fragment() {
        let path = std::env::temp_dir().join(format!(
            "zpad-large-fragment-{}-{:?}.txt",
            std::process::id(),
            std::thread::current().id()
        ));
        let mut text = "a".repeat(10_000);
        text.push('中');
        text.push('\n');
        std::fs::write(&path, text).unwrap();
        let snapshot = Arc::new(MmapDocument::open(&path).unwrap());
        let index = Arc::new(LineIndex::build(snapshot.bytes(), 4));
        let source = LargeSource::new(snapshot, Some(index)).unwrap();
        let line = source.lines(0, 1).pop().unwrap();
        assert_eq!(line.len(), 4096);
        assert!(line.is_char_boundary(line.len()));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn utf8_validation_spans_read_chunks() {
        let path = std::env::temp_dir().join(format!(
            "zpad-large-utf8-{}-{:?}.txt",
            std::process::id(),
            std::thread::current().id()
        ));
        let mut text = "a".repeat((1 << 20) - 1);
        text.push('中');
        std::fs::write(&path, text).unwrap();
        assert!(file_is_utf8(&path).unwrap());

        // A trailing partial code point is not valid UTF-8.
        std::fs::write(&path, [b'a', 0xE4, 0xB8]).unwrap();
        assert!(!file_is_utf8(&path).unwrap());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn sampling_finds_legacy_bytes_after_an_ascii_head() {
        let path = std::env::temp_dir().join(format!(
            "zpad-large-legacy-{}-{:?}.txt",
            std::process::id(),
            std::thread::current().id()
        ));
        let mut bytes = vec![b'a'; 3 << 20];
        let legacy = crate::encoding::encode("中文内容", crate::encoding::Encoding::Gbk).unwrap();
        bytes[2 << 20..(2 << 20) + legacy.len()].copy_from_slice(&legacy);
        std::fs::write(&path, &bytes).unwrap();
        assert!(!file_is_utf8(&path).unwrap());
        let sample = invalid_utf8_sample(&path, bytes.len() as u64, 1 << 20)
            .unwrap()
            .expect("a sampled window should be invalid");
        assert!(sample.contains(&legacy[0]));
        let _ = std::fs::remove_file(path);
    }
}
