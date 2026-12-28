//! 协议中交换的数据结构及其编解码。

use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::wire::{self, Reader, Writer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Other,
}

impl EntryKind {
    pub fn from_u8(value: u8) -> io::Result<Self> {
        match value {
            0 => Ok(Self::File),
            1 => Ok(Self::Dir),
            2 => Ok(Self::Symlink),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "invalid entry kind")),
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::File => 0,
            Self::Dir => 1,
            Self::Symlink => 2,
            Self::Other => 3,
        }
    }
}

/// 文件信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Metadata {
    pub kind: EntryKind,
    pub size: u64,
    pub mtime_ns: i64,
    pub mode: u32,
    pub readonly: bool,
}

impl Metadata {
    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Dir
    }

    pub fn is_file(&self) -> bool {
        self.kind == EntryKind::File
    }

    pub fn is_symlink(&self) -> bool {
        self.kind == EntryKind::Symlink
    }

    pub fn modified(&self) -> SystemTime {
        if self.mtime_ns >= 0 {
            UNIX_EPOCH + Duration::from_nanos(self.mtime_ns as u64)
        } else {
            UNIX_EPOCH
                .checked_sub(Duration::from_nanos(self.mtime_ns.unsigned_abs()))
                .unwrap_or(UNIX_EPOCH)
        }
    }

    pub fn encode(&self, w: &mut Writer) {
        w.u8(self.kind.to_u8())
            .u64(self.size)
            .i64(self.mtime_ns)
            .u32(self.mode)
            .u8(u8::from(self.readonly));
    }

    pub fn decode(r: &mut Reader) -> io::Result<Self> {
        let kind = EntryKind::from_u8(r.u8()?)?;
        let size = r.u64()?;
        let mtime_ns = r.i64()?;
        let mode = r.u32()?;
        let readonly = r.u8()? != 0;
        Ok(Self {
            kind,
            size,
            mtime_ns,
            mode,
            readonly,
        })
    }

    pub fn from_std(meta: &std::fs::Metadata) -> Self {
        let kind = if meta.file_type().is_symlink() {
            EntryKind::Symlink
        } else if meta.is_dir() {
            EntryKind::Dir
        } else if meta.is_file() {
            EntryKind::File
        } else {
            EntryKind::Other
        };
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos().min(i64::MAX as u128) as i64)
            .unwrap_or(0);
        let (mode, readonly) = mode_of(meta);
        Self {
            kind,
            size: meta.len(),
            mtime_ns,
            mode,
            readonly,
        }
    }
}

#[cfg(unix)]
fn mode_of(meta: &std::fs::Metadata) -> (u32, bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = meta.permissions().mode() & 0o7777;
    (mode, mode & 0o222 == 0)
}

#[cfg(not(unix))]
fn mode_of(meta: &std::fs::Metadata) -> (u32, bool) {
    (if meta.is_dir() { 0o755 } else { 0o644 }, meta.permissions().readonly())
}

/// 服务进程报告的主机信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostInfo {
    pub version: u32,
    /// `uname -s` 或 `std::env::consts::OS`，如 `linux`、`macos`。
    pub system: String,
    pub arch: String,
    pub home: String,
    pub server_path: String,
}

impl HostInfo {
    pub fn encode(&self, w: &mut Writer) {
        w.u32(self.version)
            .str(&self.system)
            .str(&self.arch)
            .str(&self.home)
            .str(&self.server_path);
    }

    pub fn decode(r: &mut Reader) -> io::Result<Self> {
        Ok(Self {
            version: r.u32()?,
            system: r.str()?,
            arch: r.str()?,
            home: r.str()?,
            server_path: r.str()?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub kind: EntryKind,
}

impl DirEntry {
    pub fn encode(&self, w: &mut Writer) {
        w.u8(self.kind.to_u8()).str(&self.name);
    }

    pub fn decode(r: &mut Reader) -> io::Result<Self> {
        let kind = EntryKind::from_u8(r.u8()?)?;
        let name = r.str()?;
        Ok(Self { name, kind })
    }
}

/// 一次目录读取的一批目录项。
pub fn encode_entries(entries: &[DirEntry]) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32(entries.len() as u32);
    for entry in entries {
        entry.encode(&mut w);
    }
    w.finish()
}

pub fn decode_entries(r: &mut Reader) -> io::Result<Vec<DirEntry>> {
    let count = r.u32()? as usize;
    if count > 1_000_000 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too many entries"));
    }
    let mut entries = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        entries.push(DirEntry::decode(r)?);
    }
    Ok(entries)
}

/// 一次远端搜索的条件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchRequest {
    pub root: String,
    pub query: String,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
    pub show_hidden: bool,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub max_total: u32,
    pub max_per_file: u32,
    pub max_file_bytes: u64,
}

impl SearchRequest {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        let mut flags = 0u8;
        if self.case_sensitive {
            flags |= 1;
        }
        if self.whole_word {
            flags |= 2;
        }
        if self.regex {
            flags |= 4;
        }
        if self.show_hidden {
            flags |= 8;
        }
        w.str(&self.root)
            .str(&self.query)
            .u8(flags)
            .strs(&self.include)
            .strs(&self.exclude)
            .u32(self.max_total)
            .u32(self.max_per_file)
            .u64(self.max_file_bytes);
        w.finish()
    }

    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        let mut r = Reader::new(bytes);
        let root = r.str()?;
        let query = r.str()?;
        let flags = r.u8()?;
        let include = r.strs()?;
        let exclude = r.strs()?;
        let max_total = r.u32()?;
        let max_per_file = r.u32()?;
        let max_file_bytes = r.u64()?;
        r.finish()?;
        Ok(Self {
            root,
            query,
            case_sensitive: flags & 1 != 0,
            whole_word: flags & 2 != 0,
            regex: flags & 4 != 0,
            show_hidden: flags & 8 != 0,
            include,
            exclude,
            max_total,
            max_per_file,
            max_file_bytes,
        })
    }
}

/// 一条搜索命中。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub path: String,
    pub line: u64,
    pub column: u64,
    pub start: usize,
    pub end: usize,
    pub preview: String,
}

pub fn encode_hits(hits: &[SearchHit]) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32(hits.len() as u32);
    for hit in hits {
        w.str(&hit.path)
            .u64(hit.line as u64)
            .u64(hit.column as u64)
            .u64(hit.start as u64)
            .u64(hit.end as u64)
            .str(&hit.preview);
    }
    w.finish()
}

pub fn decode_hits(r: &mut Reader) -> io::Result<Vec<SearchHit>> {
    let count = r.u32()? as usize;
    if count > 100_000 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too many hits"));
    }
    let mut hits = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        hits.push(SearchHit {
            path: r.str()?,
            line: r.u64()?,
            column: r.u64()?,
            start: r.u64()? as usize,
            end: r.u64()? as usize,
            preview: r.str()?,
        });
    }
    Ok(hits)
}

/// 目录文件列表（快速打开用）。
pub fn encode_paths(paths: &[String]) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32(paths.len() as u32);
    for path in paths {
        w.str(path);
    }
    w.finish()
}

pub fn decode_paths(r: &mut Reader) -> io::Result<Vec<String>> {
    let count = r.u32()? as usize;
    if count > 1_000_000 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too many paths"));
    }
    let mut paths = Vec::with_capacity(count.min(8192));
    for _ in 0..count {
        paths.push(r.str()?);
    }
    Ok(paths)
}

/// 运行命令的请求。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecRequest {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: Vec<(String, String)>,
    pub stdin: Vec<u8>,
}

impl ExecRequest {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.str(&self.program).str(&self.cwd).strs(&self.args);
        w.u32(self.env.len() as u32);
        for (name, value) in &self.env {
            w.str(name).str(value);
        }
        w.bytes(&self.stdin);
        w.finish()
    }

    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        let mut r = Reader::new(bytes);
        let program = r.str()?;
        let cwd = r.str()?;
        let args = r.strs()?;
        let count = r.u32()? as usize;
        if count > 4096 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "too many env vars"));
        }
        let mut env = Vec::with_capacity(count);
        for _ in 0..count {
            env.push((r.str()?, r.str()?));
        }
        let stdin = r.bytes()?.to_vec();
        r.finish()?;
        Ok(Self {
            program,
            args,
            cwd,
            env,
            stdin,
        })
    }
}

/// 命令输出的来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputSource {
    Stdout,
    Stderr,
}

impl OutputSource {
    pub fn from_u8(value: u8) -> io::Result<Self> {
        match value {
            wire::kind::STDOUT => Ok(Self::Stdout),
            wire::kind::STDERR => Ok(Self::Stderr),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "invalid output source")),
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::Stdout => wire::kind::STDOUT,
            Self::Stderr => wire::kind::STDERR,
        }
    }
}

/// 服务端推送的一次目录变化。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchEvent {
    pub watch_id: u64,
    pub paths: Vec<String>,
    pub rescan: bool,
}

pub fn encode_watch_events(watch_id: u64, paths: &[String], rescan: bool) -> Vec<u8> {
    let mut w = Writer::new();
    w.u64(watch_id).u8(u8::from(rescan)).u32(paths.len() as u32);
    for path in paths {
        w.str(path);
    }
    w.finish()
}

pub fn decode_watch_events(r: &mut Reader) -> io::Result<WatchEvent> {
    let watch_id = r.u64()?;
    let rescan = r.u8()? != 0;
    let count = r.u32()? as usize;
    if count > 100_000 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too many events"));
    }
    let mut paths = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        paths.push(r.str()?);
    }
    Ok(WatchEvent {
        watch_id,
        paths,
        rescan,
    })
}

/// 远端文件路径的规范形式：绝对路径、没有结尾斜杠（根目录除外）。
pub fn normalize_remote_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                // 不越过根目录。
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("/{}", parts.join("/"))
}

pub fn join_remote_path(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{parent}/{name}")
    }
}

pub fn parent_remote_path(path: &str) -> Option<String> {
    let normalized = normalize_remote_path(path);
    if normalized == "/" {
        return None;
    }
    let parent = normalized.rfind('/').map(|index| &normalized[..index]).unwrap_or("");
    Some(if parent.is_empty() {
        "/".to_string()
    } else {
        parent.to_string()
    })
}

pub fn file_name_remote_path(path: &str) -> String {
    let normalized = normalize_remote_path(path);
    normalized
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_and_search_round_trip() {
        let meta = Metadata {
            kind: EntryKind::File,
            size: 42,
            mtime_ns: 1_700_000_000_000_000_000,
            mode: 0o100644,
            readonly: false,
        };
        let mut w = Writer::new();
        meta.encode(&mut w);
        let bytes = w.finish();
        let mut r = Reader::new(&bytes);
        assert_eq!(Metadata::decode(&mut r).unwrap(), meta);

        let request = SearchRequest {
            root: "/srv".into(),
            query: "needle".into(),
            case_sensitive: true,
            whole_word: true,
            regex: false,
            show_hidden: true,
            include: vec!["*.rs".into()],
            exclude: vec!["target".into()],
            max_total: 2000,
            max_per_file: 200,
            max_file_bytes: 64 << 20,
        };
        assert_eq!(SearchRequest::decode(&request.encode()).unwrap(), request);
        let hits = vec![SearchHit {
            path: "/srv/a.rs".into(),
            line: 3,
            column: 4,
            start: 90,
            end: 96,
            preview: "needle".into(),
        }];
        let encoded = encode_hits(&hits);
        let mut r = Reader::new(&encoded);
        assert_eq!(decode_hits(&mut r).unwrap(), hits);
    }

    #[test]
    fn remote_paths_normalize() {
        assert_eq!(normalize_remote_path("/a/b/../c/./d/"), "/a/c/d");
        assert_eq!(normalize_remote_path("//"), "/");
        assert_eq!(join_remote_path("/", "etc"), "/etc");
        assert_eq!(join_remote_path("/etc", "hosts"), "/etc/hosts");
        assert_eq!(parent_remote_path("/etc/hosts").as_deref(), Some("/etc"));
        assert_eq!(parent_remote_path("/"), None);
        assert_eq!(file_name_remote_path("/etc/hosts"), "hosts");
    }
}
