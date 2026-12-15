use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};

use crate::encoding::{self, Encoding};
use crate::settings;

pub const HARD_MAX_BYTES: u64 = 200 << 20;
pub const HEX_MAX_BYTES: u64 = 64 << 20;
pub const MAX_LINES: usize = 500_000;
const SNIFF_BYTES: usize = 8192;

/// A file decoded into UTF-8 and ready for the editor.
#[derive(Debug)]
pub struct OpenedFile {
    pub path: PathBuf,
    pub text: String,
    pub encoding: Encoding,
    pub size: u64,
    pub modified: SystemTime,
    pub read_only: bool,
    pub line_count: usize,
    /// The dominant ending when the file mixes LF/CRLF/CR, for the status
    /// bar warning; computed in the same pass as `line_count`.
    pub mixed_eol: Option<&'static str>,
}

/// One-pass line and line-ending statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LineStats {
    pub lines: usize,
    pub lf: usize,
    pub crlf: usize,
    pub cr: usize,
}

impl LineStats {
    /// The dominant ending when more than one style is present.
    pub fn mixed(&self) -> Option<&'static str> {
        let styles =
            usize::from(self.crlf > 0) + usize::from(self.lf > 0) + usize::from(self.cr > 0);
        if styles <= 1 {
            return None;
        }
        Some(if self.crlf >= self.lf && self.crlf >= self.cr {
            "CRLF"
        } else if self.lf >= self.cr {
            "LF"
        } else {
            "CR"
        })
    }
}

#[derive(Debug)]
pub struct OpenedBinary {
    pub path: PathBuf,
    pub bytes: Vec<u8>,
    pub size: u64,
    pub modified: SystemTime,
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("the path is a folder")]
    IsFolder,
    #[error("files larger than 200 MB cannot be opened")]
    TooLarge,
    #[error("this is a binary file and cannot be edited as text")]
    Binary,
    #[error("binary files larger than 64 MB cannot be opened in the hex editor")]
    BinaryTooLarge,
    #[error("the encoding could not be detected")]
    UnknownEncoding,
    #[error("the file could not be decoded")]
    Decode,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Reads and decodes a text file. Metadata and the first 8 KiB are checked
/// before the rest is read, so a directory, a binary, or a 200 MB file is
/// rejected without loading it.
pub fn open(path: &Path, large_file_mb: u32) -> Result<OpenedFile, OpenError> {
    let (path, data, meta) = read_checked(path)?;
    let size = data.len() as u64;
    let (text, encoding) = encoding::detect_and_decode_owned(data).map_err(decode_error)?;
    Ok(finish_open(path, size, text, encoding, meta, large_file_mb))
}

/// Opens a file with an encoding chosen by the user ("Reopen with
/// Encoding"), skipping detection.
pub fn open_with(
    path: &Path,
    encoding: Encoding,
    large_file_mb: u32,
) -> Result<OpenedFile, OpenError> {
    let (path, data, meta) = read_checked(path)?;
    let size = data.len() as u64;
    let text = encoding::decode_owned(data, encoding).map_err(decode_error)?;
    Ok(finish_open(path, size, text, encoding, meta, large_file_mb))
}

fn read_checked(path: &Path) -> Result<(PathBuf, Vec<u8>, fs::Metadata), OpenError> {
    let path = absolute(path)?;
    let meta = fs::metadata(&path)?;
    if meta.is_dir() {
        return Err(OpenError::IsFolder);
    }
    if meta.len() > HARD_MAX_BYTES {
        return Err(OpenError::TooLarge);
    }

    let mut file = fs::File::open(&path)?;
    let mut head = [0u8; SNIFF_BYTES];
    let read = read_up_to(&mut file, &mut head)?;
    if !encoding::is_utf16(&head[..read])
        && !encoding::is_utf32(&head[..read])
        && head[..read].contains(&0)
    {
        return Err(OpenError::Binary);
    }

    let mut data = Vec::with_capacity(meta.len() as usize);
    data.extend_from_slice(&head[..read]);
    file.read_to_end(&mut data)?;
    if data.len() as u64 > HARD_MAX_BYTES {
        return Err(OpenError::TooLarge);
    }
    Ok((path, data, meta))
}

fn decode_error(err: encoding::DecodeError) -> OpenError {
    match err {
        encoding::DecodeError::Unknown => OpenError::UnknownEncoding,
        encoding::DecodeError::Invalid(_) => OpenError::Decode,
    }
}

fn finish_open(
    path: PathBuf,
    size: u64,
    text: String,
    encoding: Encoding,
    meta: fs::Metadata,
    large_file_mb: u32,
) -> OpenedFile {
    let stats = line_stats(&text);
    let line_count = stats.lines;
    let mixed_eol = stats.mixed();
    let read_only = meta.permissions().readonly()
        || meta.len() > settings::max_file_bytes(large_file_mb)
        || line_count > MAX_LINES;
    OpenedFile {
        path,
        text,
        encoding,
        size,
        modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        read_only,
        line_count,
        mixed_eol,
    }
}

/// Reads any file as raw bytes for the hex editor. Directories and files
/// above [`HEX_MAX_BYTES`] are rejected before the contents are loaded.
pub fn open_binary(path: &Path) -> Result<OpenedBinary, OpenError> {
    let path = absolute(path)?;
    let meta = fs::metadata(&path)?;
    if meta.is_dir() {
        return Err(OpenError::IsFolder);
    }
    if meta.len() > HEX_MAX_BYTES {
        return Err(OpenError::BinaryTooLarge);
    }
    let bytes = fs::read(&path)?;
    Ok(OpenedBinary {
        path,
        size: bytes.len() as u64,
        modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        bytes,
    })
}

/// Writes raw bytes through the same atomic helper as text saves.
pub fn save_bytes(path: &Path, bytes: &[u8]) -> Result<u64> {
    crate::atomic::write_atomic(path, bytes, 0o644)
        .with_context(|| format!("save {}", path.display()))?;
    Ok(bytes.len() as u64)
}

/// Writes text in its encoding through the atomic file helper, preserving
/// an existing file's mode.
pub fn save(path: &Path, text: &str, encoding: Encoding) -> Result<u64> {
    let bytes = encoding::encode(text, encoding)
        .map_err(|_| anyhow::anyhow!("the selected encoding cannot represent this text"))?;
    crate::atomic::write_atomic(path, &bytes, 0o644)
        .with_context(|| format!("save {}", path.display()))?;
    Ok(bytes.len() as u64)
}

/// The line count ZPad uses for its limits: the editor's last synthetic
/// empty line after a trailing newline does not count.
pub fn line_count(text: &str) -> usize {
    line_stats(text).lines
}

/// Counts lines and each ending style in one pass. Callers that need the
/// mixed-ending warning avoid scanning the text a second time.
pub fn line_stats(text: &str) -> LineStats {
    if text.is_empty() {
        return LineStats::default();
    }
    let bytes = text.as_bytes();
    let mut stats = LineStats {
        lines: 1,
        ..Default::default()
    };
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'\r' if bytes.get(index + 1) == Some(&b'\n') => {
                stats.crlf += 1;
                stats.lines += 1;
                index += 2;
                continue;
            }
            b'\r' => {
                stats.cr += 1;
                stats.lines += 1;
            }
            b'\n' => {
                stats.lf += 1;
                stats.lines += 1;
            }
            _ => {}
        }
        index += 1;
    }
    if (text.ends_with('\n') || text.ends_with('\r')) && stats.lines > 1 {
        stats.lines -= 1;
    }
    stats
}

fn absolute(path: &Path) -> Result<PathBuf, OpenError> {
    match fs::canonicalize(path) {
        Ok(path) => Ok(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(path.to_path_buf()),
        Err(err) => Err(err.into()),
    }
}

fn read_up_to(file: &mut fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut read = 0;
    while read < buf.len() {
        match file.read(&mut buf[read..])? {
            0 => break,
            n => read += n,
        }
    }
    Ok(read)
}

/// Rejects an encoding that would silently replace characters.
pub fn ensure_encodable(text: &str, encoding: Encoding) -> Result<()> {
    if encoding::encode(text, encoding).is_err() {
        bail!("the selected encoding cannot represent this text");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_stats_match_the_old_line_count_and_report_mixing() {
        assert_eq!(line_count(""), 0);
        assert_eq!(line_count("a\n"), 1);
        assert_eq!(line_count("\r\n"), 1);
        assert_eq!(line_stats("a\nb\r\nc\rd").lines, 4);
        assert_eq!(line_stats("a\nb\r\nc\rd").mixed(), Some("CRLF"));
        assert_eq!(line_stats("a\r\nb\r\n").mixed(), None);
        assert_eq!(line_stats("a\nb\rc\r\n").lf, 1);
        assert_eq!(line_stats("a\nb\rc\r\n").cr, 1);
        assert_eq!(line_stats("a\nb\rc\r\n").crlf, 1);
    }

    #[test]
    fn opens_and_saves_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        fs::write(&path, "hello\n世界\n").unwrap();
        let file = open(&path, 20).unwrap();
        assert_eq!(file.text, "hello\n世界\n");
        assert_eq!(file.encoding, Encoding::Utf8);
        assert_eq!(file.line_count, 2);
        assert!(!file.read_only);

        save(&path, "changed\n", Encoding::Utf8Bom).unwrap();
        let file = open(&path, 20).unwrap();
        assert_eq!(file.text, "changed\n");
        assert_eq!(file.encoding, Encoding::Utf8Bom);
    }

    #[cfg(unix)]
    #[test]
    fn readonly_permissions_mark_opened_file_read_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locked.txt");
        fs::write(&path, "data\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        let opened = open(&path, 20).unwrap();
        assert!(opened.read_only);
    }

    #[test]
    fn opens_gbk_with_an_explicit_encoding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.txt");
        let bytes = encoding::encode("简体中文\n", Encoding::Gbk).unwrap();
        fs::write(&path, &bytes).unwrap();
        let detected = open(&path, 20).unwrap();
        assert_eq!(detected.encoding, Encoding::Gb18030);
        assert_eq!(detected.text, "简体中文\n");
        let explicit = open_with(&path, Encoding::Gbk, 20).unwrap();
        assert_eq!(explicit.encoding, Encoding::Gbk);
        assert_eq!(explicit.text, "简体中文\n");
    }

    #[test]
    fn rejects_binary_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("image.png");
        fs::write(&binary, [0x89, b'P', b'N', b'G', 0, 0, 0]).unwrap();
        assert!(matches!(open(&binary, 20), Err(OpenError::Binary)));
        assert!(matches!(open(dir.path(), 20), Err(OpenError::IsFolder)));
    }

    #[test]
    fn opens_and_saves_raw_bytes_for_hex() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        fs::write(&path, [0x00, 0xff, b'A', 0x0a]).unwrap();
        let opened = open_binary(&path).unwrap();
        assert_eq!(opened.bytes, vec![0x00, 0xff, b'A', 0x0a]);
        assert_eq!(opened.size, 4);
        save_bytes(&path, &[0x10, 0x20]).unwrap();
        assert_eq!(fs::read(&path).unwrap(), vec![0x10, 0x20]);
        assert!(matches!(open_binary(dir.path()), Err(OpenError::IsFolder)));
    }

    #[test]
    fn counts_lines_like_the_editor() {
        assert_eq!(line_count(""), 0);
        assert_eq!(line_count("a"), 1);
        assert_eq!(line_count("a\n"), 1);
        assert_eq!(line_count("a\nb\n"), 2);
        assert_eq!(line_count("a\n\n"), 2);
        assert_eq!(line_count("a\r\nb\r\n"), 2);
        assert_eq!(line_count("a\rb\r"), 2);
        assert_eq!(line_count("a\rb\nc"), 3);
    }
}
