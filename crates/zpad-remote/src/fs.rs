//! 连接上的文件、搜索与命令操作。

use std::sync::atomic::{AtomicBool, Ordering};

use crate::connection::Connection;
use crate::error::RemoteError;
use crate::types::{
    self, DirEntry, ExecRequest, Metadata, OutputSource, SearchHit, SearchRequest,
};
use crate::wire::{self, Reader, Writer, kind};

/// 搜索的统计结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchOutcome {
    pub hits: Vec<SearchHit>,
    pub scanned: u32,
    pub skipped: u32,
    pub truncated: bool,
}

impl Connection {
    pub fn ping(&self) -> Result<(), RemoteError> {
        self.call(kind::PING, &[], None, |_| {})?;
        Ok(())
    }

    /// 取文件信息；`follow` 为真时跟随符号链接。
    pub fn stat(&self, path: &str, follow: bool) -> Result<Metadata, RemoteError> {
        require_absolute(path)?;
        let mut w = Writer::new();
        w.str(path).u8(u8::from(follow));
        let reply = self.call(kind::STAT, &w.finish(), None, |_| {})?;
        let mut r = Reader::new(&reply);
        let meta = Metadata::decode(&mut r)
            .map_err(|error| RemoteError::new(wire::err::INVALID, error.to_string()))?;
        r.finish()
            .map_err(|error| RemoteError::new(wire::err::INVALID, error.to_string()))?;
        Ok(meta)
    }

    /// 列出目录内容。
    pub fn read_dir(&self, path: &str) -> Result<Vec<DirEntry>, RemoteError> {
        require_absolute(path)?;
        let mut w = Writer::new();
        w.str(path);
        let mut entries = Vec::new();
        let mut decode_error = None;
        self.call(kind::READ_DIR, &w.finish(), None, |chunk| {
            if decode_error.is_some() {
                return;
            }
            let mut r = Reader::new(chunk);
            match types::decode_entries(&mut r) {
                Ok(batch) => {
                    if r.finish().is_ok() {
                        entries.extend(batch);
                    } else {
                        decode_error = Some(RemoteError::new(
                            wire::err::INVALID,
                            "invalid directory reply",
                        ));
                    }
                }
                Err(error) => {
                    decode_error = Some(RemoteError::new(wire::err::INVALID, error.to_string()));
                }
            }
        })?;
        if let Some(error) = decode_error {
            return Err(error);
        }
        Ok(entries)
    }

    /// 读取远端文件 `path` 从 `offset` 起至多 `len` 字节（不超过 [`wire::MAX_READ`]），
    /// 返回数据和是否已到末尾。
    pub fn read_range(&self, path: &str, offset: u64, len: u32) -> Result<(Vec<u8>, bool), RemoteError> {
        require_absolute(path)?;
        let len = len.min(wire::MAX_READ);
        let mut w = Writer::new();
        w.str(path).u64(offset).u32(len);
        let reply = self.call(kind::READ, &w.finish(), None, |_| {})?;
        let mut r = Reader::new(&reply);
        let eof = r
            .u8()
            .map_err(|error| RemoteError::new(wire::err::INVALID, error.to_string()))?
            != 0;
        let data = r.rest();
        if data.len() > len as usize {
            return Err(RemoteError::new(
                wire::err::INVALID,
                "read returned more than requested",
            ));
        }
        Ok((data.to_vec(), eof))
    }

    /// 读取整个远端文件，超过 `max_bytes` 时返回错误；返回内容与文件信息。
    pub fn read_file(
        &self,
        path: &str,
        max_bytes: u64,
        cancel: Option<&AtomicBool>,
    ) -> Result<(Vec<u8>, Metadata), RemoteError> {
        let meta = self.stat(path, true)?;
        if meta.is_dir() {
            return Err(RemoteError::new(wire::err::IS_A_DIRECTORY, "the path is a folder"));
        }
        if meta.size > max_bytes {
            return Err(RemoteError::new(
                wire::err::TOO_LARGE,
                format!("file is larger than {} MB", max_bytes >> 20),
            ));
        }
        let mut content = Vec::with_capacity(meta.size.min(64 << 20) as usize);
        let mut offset = 0u64;
        loop {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err(RemoteError::cancelled());
            }
            let (data, eof) = self.read_range(path, offset, wire::MAX_READ)?;
            offset += data.len() as u64;
            content.extend_from_slice(&data);
            if content.len() as u64 > max_bytes {
                return Err(RemoteError::new(
                    wire::err::TOO_LARGE,
                    format!("file is larger than {} MB", max_bytes >> 20),
                ));
            }
            if eof || data.is_empty() {
                break;
            }
        }
        Ok((content, meta))
    }

    /// 原子写入远端文件：分块上传到临时文件、同步后改名替换。
    ///
    /// `expected` 给出期望的文件修改时间（纳秒）和字节数；远端文件已变化且 `overwrite` 为假时
    /// 返回 `CONFLICT` 错误。`overwrite` 为真时不检查。
    pub fn write_file(
        &self,
        path: &str,
        bytes: &[u8],
        expected: Option<(i64, u64)>,
        overwrite: bool,
    ) -> Result<Metadata, RemoteError> {
        require_absolute(path)?;
        if bytes.len() as u64 > wire::MAX_SAVE {
            return Err(RemoteError::new(
                wire::err::TOO_LARGE,
                format!("file is larger than {} MB", wire::MAX_SAVE >> 20),
            ));
        }
        let (expected_mtime, expected_size) = expected.unwrap_or((0, u64::MAX));
        let mut begin = Writer::new();
        begin
            .str(path)
            .u8(u8::from(overwrite))
            .i64(expected_mtime)
            .u64(expected_size);
        let (id, receiver) = self.stream_request(kind::SAVE_BEGIN, &begin.finish())?;
        if let Err(error) = self.wait_reply(id, &receiver, None, |_| {}) {
            return Err(error);
        }
        let receiver = self.rearm_waiter(id)?;
        for chunk in bytes.chunks(wire::SAVE_CHUNK) {
            if let Err(error) = self.send_chunk(kind::SAVE_DATA, id, chunk) {
                self.cancel(id);
                self.forget(id);
                return Err(error);
            }
        }
        if let Err(error) = self.send_chunk(kind::SAVE_END, id, &[]) {
            self.cancel(id);
            self.forget(id);
            return Err(error);
        }
        let reply = self.wait_reply(id, &receiver, None, |_| {})?;
        let mut r = Reader::new(&reply);
        let meta = Metadata::decode(&mut r)
            .map_err(|error| RemoteError::new(wire::err::INVALID, error.to_string()))?;
        r.finish()
            .map_err(|error| RemoteError::new(wire::err::INVALID, error.to_string()))?;
        Ok(meta)
    }

    pub fn create_dir(&self, path: &str, recursive: bool) -> Result<(), RemoteError> {
        require_absolute(path)?;
        let mut w = Writer::new();
        w.str(path).u8(u8::from(recursive));
        self.call(kind::CREATE_DIR, &w.finish(), None, |_| {})?;
        Ok(())
    }

    /// 新建文件并写入内容；已有条目时不覆盖。
    pub fn create_new(&self, path: &str, content: &[u8]) -> Result<Metadata, RemoteError> {
        require_absolute(path)?;
        let mut w = Writer::new();
        w.str(path).bytes(content);
        let reply = self.call(kind::CREATE_NEW, &w.finish(), None, |_| {})?;
        let mut r = Reader::new(&reply);
        let meta = Metadata::decode(&mut r)
            .map_err(|error| RemoteError::new(wire::err::INVALID, error.to_string()))?;
        r.finish()
            .map_err(|error| RemoteError::new(wire::err::INVALID, error.to_string()))?;
        Ok(meta)
    }

    pub fn rename(&self, from: &str, to: &str, overwrite: bool) -> Result<(), RemoteError> {
        require_absolute(from)?;
        require_absolute(to)?;
        let mut w = Writer::new();
        w.str(from).str(to).u8(u8::from(overwrite));
        self.call(kind::RENAME, &w.finish(), None, |_| {})?;
        Ok(())
    }

    /// 复制文件、符号链接或整个目录；返回复制的文件字节数。
    pub fn copy(&self, from: &str, to: &str) -> Result<u64, RemoteError> {
        require_absolute(from)?;
        require_absolute(to)?;
        let mut w = Writer::new();
        w.str(from).str(to);
        let reply = self.call(kind::COPY, &w.finish(), None, |_| {})?;
        let mut r = Reader::new(&reply);
        let copied = r
            .u64()
            .map_err(|error| RemoteError::new(wire::err::INVALID, error.to_string()))?;
        Ok(copied)
    }

    pub fn remove_file(&self, path: &str) -> Result<(), RemoteError> {
        require_absolute(path)?;
        let mut w = Writer::new();
        w.str(path);
        self.call(kind::REMOVE_FILE, &w.finish(), None, |_| {})?;
        Ok(())
    }

    pub fn remove_all(&self, path: &str) -> Result<(), RemoteError> {
        require_absolute(path)?;
        let mut w = Writer::new();
        w.str(path);
        self.call(kind::REMOVE_ALL, &w.finish(), None, |_| {})?;
        Ok(())
    }

    /// 开始监视目录；返回监视编号。目录变化经 [`Connection::set_event_handler`] 推送。
    pub fn watch(&self, path: &str) -> Result<u64, RemoteError> {
        require_absolute(path)?;
        let mut w = Writer::new();
        w.str(path);
        let reply = self.call(kind::WATCH, &w.finish(), None, |_| {})?;
        let mut r = Reader::new(&reply);
        let id = r
            .u64()
            .map_err(|error| RemoteError::new(wire::err::INVALID, error.to_string()))?;
        Ok(id)
    }

    pub fn unwatch(&self, watch_id: u64) -> Result<(), RemoteError> {
        let mut w = Writer::new();
        w.u64(watch_id);
        self.call(kind::UNWATCH, &w.finish(), None, |_| {})?;
        Ok(())
    }

    /// 在远端搜索；命中结果经 `on_hit` 逐条回调。
    pub fn search(
        &self,
        request: &SearchRequest,
        cancel: Option<&AtomicBool>,
        mut on_hit: impl FnMut(SearchHit),
    ) -> Result<SearchOutcome, RemoteError> {
        let mut outcome = SearchOutcome::default();
        let mut decode_error = None;
        let reply = self.call(kind::SEARCH, &request.encode(), cancel, |chunk| {
            if decode_error.is_some() {
                return;
            }
            let mut r = Reader::new(chunk);
            match types::decode_hits(&mut r) {
                Ok(hits) if r.finish().is_ok() => {
                    for hit in hits {
                        on_hit(hit);
                    }
                }
                _ => {
                    decode_error = Some(RemoteError::new(
                        wire::err::INVALID,
                        "invalid search reply",
                    ));
                }
            }
        })?;
        if let Some(error) = decode_error {
            return Err(error);
        }
        let mut r = Reader::new(&reply);
        let invalid = |error: std::io::Error| RemoteError::new(wire::err::INVALID, error.to_string());
        outcome.scanned = r.u32().map_err(invalid)?;
        outcome.skipped = r.u32().map_err(invalid)?;
        outcome.truncated = r.u8().map_err(invalid)? != 0;
        r.finish().map_err(invalid)?;
        Ok(outcome)
    }

    /// 列出远端目录下的可搜索文件（快速打开用）；返回路径与是否被截断。
    pub fn list_files(
        &self,
        root: &str,
        show_hidden: bool,
        limit: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<(Vec<String>, bool), RemoteError> {
        require_absolute(root)?;
        let mut w = Writer::new();
        w.str(root).u8(u8::from(show_hidden)).u32(limit);
        let mut paths = Vec::new();
        let mut decode_error = None;
        let reply = self.call(kind::LIST_FILES, &w.finish(), cancel, |chunk| {
            if decode_error.is_some() {
                return;
            }
            let mut r = Reader::new(chunk);
            match types::decode_paths(&mut r) {
                Ok(batch) if r.finish().is_ok() => paths.extend(batch),
                _ => {
                    decode_error = Some(RemoteError::new(
                        wire::err::INVALID,
                        "invalid file list reply",
                    ));
                }
            }
        })?;
        if let Some(error) = decode_error {
            return Err(error);
        }
        let mut r = Reader::new(&reply);
        let invalid = |error: std::io::Error| RemoteError::new(wire::err::INVALID, error.to_string());
        let truncated = r.u8().map_err(invalid)? != 0;
        r.finish().map_err(invalid)?;
        Ok((paths, truncated))
    }

    /// 在远端运行命令；输出经 `on_output` 流式回调，返回退出码（被信号结束时为 `None`）。
    pub fn exec(
        &self,
        request: &ExecRequest,
        cancel: Option<&AtomicBool>,
        mut on_output: impl FnMut(OutputSource, &[u8]),
    ) -> Result<Option<i32>, RemoteError> {
        let payload = request.encode();
        let reply = self.call(kind::EXEC, &payload, cancel, |chunk| {
            if let Some((&source, data)) = chunk.split_first()
                && let Ok(source) = OutputSource::from_u8(source)
            {
                on_output(source, data);
            }
        })?;
        let mut r = Reader::new(&reply);
        let invalid = |error: std::io::Error| RemoteError::new(wire::err::INVALID, error.to_string());
        let has_code = r.u8().map_err(invalid)? != 0;
        let code = r.u32().map_err(invalid)? as i64;
        r.finish().map_err(invalid)?;
        Ok(has_code.then_some(code as i32))
    }
}

fn require_absolute(path: &str) -> Result<(), RemoteError> {
    if path.is_empty() || !path.starts_with('/') || path.contains('\0') {
        return Err(RemoteError::new(
            wire::err::INVALID,
            "remote path must be absolute",
        ));
    }
    Ok(())
}
