use std::fs::File;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use memchr::memchr2;
use memmap2::Mmap;

use crate::index::{DEFAULT_BLOCK_SIZE, LineIndex};

const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];
const UTF16_LE_BOM: &[u8] = &[0xFF, 0xFE];
const UTF16_BE_BOM: &[u8] = &[0xFE, 0xFF];
const SNIFF_BYTES: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextEncoding {
    Utf8,
    Utf8Bom,
}

enum Backing {
    Mapped(Mmap),
    Empty,
}

impl Backing {
    fn bytes(&self) -> &[u8] {
        match self {
            Backing::Mapped(mmap) => mmap,
            Backing::Empty => &[],
        }
    }
}

/// A file mapped read-only, addressed by UTF-8 byte offsets. The BOM, if
/// any, is outside `bytes()`/`len()`; offsets are relative to the editor
/// text, not the file.
pub struct MmapDocument {
    path: PathBuf,
    backing: Backing,
    bom_len: usize,
    file_len: u64,
    encoding: TextEncoding,
    modified: Option<SystemTime>,
    /// Identifies this immutable snapshot. Background results are only
    /// installed if they were produced for the version still on screen.
    version: u64,
}

static NEXT_VERSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The worker-side view of a document. It shares the mmap and never lets a
/// worker touch the GPUI model.
pub type DocumentSnapshot = Arc<MmapDocument>;

impl MmapDocument {
    pub fn open(path: &Path) -> Result<Self> {
        let path = path.to_path_buf();
        let file = File::open(&path).with_context(|| format!("open {}", path.display()))?;
        let meta = file
            .metadata()
            .with_context(|| format!("stat {}", path.display()))?;
        if meta.is_dir() {
            bail!("{} is a directory", path.display());
        }
        let file_len = meta.len();
        if file_len > usize::MAX as u64 {
            bail!("file is too large for this platform");
        }
        let backing = if file_len == 0 {
            Backing::Empty
        } else {
            // Safety: the mapping is read-only and lives as long as the
            // document. A later editing layer will replace it with a
            // versioned snapshot before mmap-backed files can change.
            unsafe { Mmap::map(&file).with_context(|| format!("mmap {}", path.display()))? }.into()
        };
        let raw = backing.bytes();
        let head = &raw[..raw.len().min(SNIFF_BYTES)];

        if head.starts_with(UTF16_LE_BOM) || head.starts_with(UTF16_BE_BOM) {
            bail!("UTF-16 files are not supported by the large-file path yet");
        }
        if head.contains(&0) {
            bail!("binary file");
        }
        let (bom_len, encoding) = if raw.starts_with(UTF8_BOM) {
            (UTF8_BOM.len(), TextEncoding::Utf8Bom)
        } else {
            (0, TextEncoding::Utf8)
        };

        Ok(Self {
            path,
            backing,
            bom_len,
            file_len,
            encoding,
            modified: meta.modified().ok(),
            version: NEXT_VERSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        })
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn file_len(&self) -> u64 {
        self.file_len
    }

    /// Text length in UTF-8 bytes, excluding a BOM.
    pub fn len(&self) -> u64 {
        self.bytes().len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.bytes().is_empty()
    }

    pub fn encoding(&self) -> TextEncoding {
        self.encoding
    }

    pub fn modified(&self) -> Option<SystemTime> {
        self.modified
    }

    /// The mapped text without a BOM.
    pub fn bytes(&self) -> &[u8] {
        &self.backing.bytes()[self.bom_len..]
    }

    pub fn snapshot(self: &Arc<Self>) -> DocumentSnapshot {
        Arc::clone(self)
    }

    pub fn read(&self, range: Range<u64>) -> Result<&[u8]> {
        let start = usize::try_from(range.start).context("range start")?;
        let end = usize::try_from(range.end).context("range end")?;
        if start > end || end > self.bytes().len() {
            bail!("range {range:?} is outside the document");
        }
        Ok(&self.bytes()[start..end])
    }

    pub fn text(&self, range: Range<u64>) -> Result<&str> {
        std::str::from_utf8(self.read(range)?).context("range is not valid UTF-8")
    }

    /// Validates the whole file lazily. `open` deliberately skips this scan
    /// so first-screen latency does not include a 1 GiB UTF-8 pass.
    pub fn validate_utf8(&self) -> Result<()> {
        if simdutf8::basic::from_utf8(self.bytes()).is_ok() {
            return Ok(());
        }
        std::str::from_utf8(self.bytes()).context("file is not valid UTF-8")?;
        Ok(())
    }

    pub fn line_index(&self) -> LineIndex {
        self.line_index_with_block_size(DEFAULT_BLOCK_SIZE)
    }

    pub fn line_index_with_block_size(&self, block_size: usize) -> LineIndex {
        LineIndex::build(self.bytes(), block_size)
    }

    /// Builds a full line index off the calling thread. The thread owns only
    /// the mmap snapshot, never the GPUI model.
    pub fn spawn_line_index(
        snapshot: DocumentSnapshot,
        block_size: usize,
    ) -> std::thread::JoinHandle<LineIndex> {
        std::thread::spawn(move || LineIndex::build(snapshot.bytes(), block_size))
    }

    /// Reads up to `count` lines from the start without building the full
    /// index, for the first screen. Each line is scanned only up to
    /// `max_bytes`, so a file with one multi-gigabyte line is not walked in
    /// full merely to paint the first screen. A line that does not end
    /// inside that window is returned truncated with a trailing `…` and is
    /// the last row until the background index lands.
    pub fn first_lines(&self, count: usize, max_bytes: usize) -> Result<Vec<String>> {
        let bytes = self.bytes();
        let window = max_bytes.max(1);
        let mut lines = Vec::with_capacity(count);
        let mut at = 0usize;
        for _ in 0..count {
            if at >= bytes.len() {
                break;
            }
            // Scan one byte past the window so a terminator exactly at
            // `at + window` still ends a full-width line instead of being
            // mistaken for a truncated one.
            let scan_end = bytes.len().min(at.saturating_add(window).saturating_add(1));
            let (content_end, next) = match memchr2(b'\r', b'\n', &bytes[at..scan_end]) {
                Some(relative) => {
                    let break_at = at + relative;
                    // CRLF belongs to the same terminator; the content range
                    // excludes the CR.
                    let next =
                        if bytes[break_at] == b'\r' && bytes.get(break_at + 1) == Some(&b'\n') {
                            break_at + 2
                        } else {
                            break_at + 1
                        };
                    (break_at, Some(next))
                }
                None => (bytes.len().min(at.saturating_add(window)), None),
            };
            let slice = &bytes[at..content_end];
            let mut text = match std::str::from_utf8(slice) {
                Ok(text) => text.to_string(),
                // The window ended inside a code point; keep the valid prefix.
                Err(err) if err.error_len().is_none() => {
                    std::str::from_utf8(&slice[..err.valid_up_to()])
                        .unwrap_or("")
                        .to_string()
                }
                Err(_) => String::from_utf8_lossy(slice).into_owned(),
            };
            match next {
                Some(next) => {
                    at = next;
                    lines.push(text);
                }
                None => {
                    if content_end < bytes.len() {
                        text.push('…');
                    }
                    lines.push(text);
                    break;
                }
            }
        }
        Ok(lines)
    }

    pub fn line_count(&self, index: &LineIndex) -> u64 {
        index.line_count()
    }

    pub fn line_start(&self, index: &LineIndex, line: u64) -> Option<u64> {
        index.line_start(self.bytes(), line)
    }

    pub fn line_of_offset(&self, index: &LineIndex, offset: u64) -> Option<u64> {
        index.line_of_offset(self.bytes(), offset)
    }

    pub fn line_range(&self, index: &LineIndex, line: u64) -> Option<Range<u64>> {
        index.line_range(self.bytes(), line)
    }

    pub fn line_ranges(&self, index: &LineIndex, first: u64, count: usize) -> Vec<Range<u64>> {
        index.line_ranges(self.bytes(), first, count)
    }

    pub fn line_text<'a>(&'a self, index: &LineIndex, line: u64) -> Result<&'a str> {
        let range = self
            .line_range(index, line)
            .with_context(|| format!("line {line} is outside the document"))?;
        self.text(range)
    }
}

impl From<Mmap> for Backing {
    fn from(mmap: Mmap) -> Self {
        Backing::Mapped(mmap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_file(name: &str, bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        let mut file = File::create(&path).unwrap();
        file.write_all(bytes).unwrap();
        (dir, path)
    }

    #[test]
    fn opens_utf8_and_bom_without_copying() {
        let (dir, path) = temp_file("note.txt", b"one\r\ntwo\nthree");
        let doc = MmapDocument::open(&path).unwrap();
        assert_eq!(doc.encoding(), TextEncoding::Utf8);
        assert_eq!(doc.bytes(), b"one\r\ntwo\nthree");
        let index = doc.line_index_with_block_size(4);
        assert_eq!(doc.line_count(&index), 3);
        assert_eq!(doc.line_text(&index, 0).unwrap(), "one");
        assert_eq!(doc.line_text(&index, 1).unwrap(), "two");
        assert_eq!(doc.line_text(&index, 2).unwrap(), "three");
        assert_eq!(doc.line_of_offset(&index, 0), Some(0));
        assert_eq!(doc.line_of_offset(&index, 5), Some(1));
        drop((dir, doc));
    }

    #[test]
    fn strips_bom_from_offsets() {
        let (dir, path) = temp_file("bom.txt", b"\xEF\xBB\xBFhello\nworld\n");
        let doc = MmapDocument::open(&path).unwrap();
        assert_eq!(doc.encoding(), TextEncoding::Utf8Bom);
        assert_eq!(doc.len(), 12);
        assert_eq!(doc.bytes(), b"hello\nworld\n");
        let index = doc.line_index();
        assert_eq!(doc.line_text(&index, 0).unwrap(), "hello");
        drop((dir, doc));
    }

    #[test]
    fn first_lines_does_not_need_the_full_index() {
        let (dir, path) = temp_file("first.txt", b"a\nb\nc\n");
        let doc = MmapDocument::open(&path).unwrap();
        assert_eq!(doc.first_lines(2, 4096).unwrap(), ["a", "b"]);
        assert_eq!(doc.first_lines(10, 4096).unwrap(), ["a", "b", "c"]);
        drop((dir, doc));

        let (dir, path) = temp_file("mixed.txt", b"a\r\nb\rc\n");
        let doc = MmapDocument::open(&path).unwrap();
        assert_eq!(doc.first_lines(3, 4096).unwrap(), ["a", "b", "c"]);
        drop((dir, doc));
    }

    #[test]
    fn first_lines_is_bounded_for_a_huge_single_line() {
        let mut text = vec![b'x'; 1 << 20];
        text.extend_from_slice(b"\nnext\n");
        let (dir, path) = temp_file("huge-line.txt", &text);
        let doc = MmapDocument::open(&path).unwrap();
        let lines = doc.first_lines(8, 4096).unwrap();
        assert_eq!(lines.len(), 1, "a truncated line ends the first screen");
        assert!(lines[0].ends_with('…'));
        assert_eq!(lines[0].trim_end_matches('…').len(), 4096);
        drop((dir, doc));
    }

    #[test]
    fn first_lines_keeps_a_line_that_ends_at_the_window() {
        let mut text = vec![b'x'; 4096];
        text.extend_from_slice(b"\nnext\n");
        let (dir, path) = temp_file("window-line.txt", &text);
        let doc = MmapDocument::open(&path).unwrap();
        let lines = doc.first_lines(8, 4096).unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].len(), 4096);
        assert!(!lines[0].ends_with('…'));
        assert_eq!(lines[1], "next");
        drop((dir, doc));
    }

    #[test]
    fn rejects_binary_utf16_and_invalid_ranges() {
        let (dir, bin) = temp_file("bin", b"ab\0cd");
        assert!(MmapDocument::open(&bin).is_err());
        let (dir2, utf16) = temp_file("utf16", b"\xFF\xFEa\0");
        assert!(MmapDocument::open(&utf16).is_err());
        let (dir3, text) = temp_file("text", b"ok");
        let doc = MmapDocument::open(&text).unwrap();
        assert!(doc.read(1..3).is_err());
        assert!(doc.text(0..2).is_ok());
        drop((dir, dir2, dir3, doc));
    }

    #[test]
    fn snapshots_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<DocumentSnapshot>();
        assert_send_sync::<LineIndex>();
    }
}
