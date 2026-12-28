//! 服务进程一侧：从标准输入读取请求，在本机执行，把结果写到标准输出。
//!
//! 运行在远端主机上，由 `zpad-server` 程序调用。只使用标准输入输出，不监听端口；输入结束
//! （连接断开）时结束仍在运行的命令并返回，进程随之退出。
//!
//! 只读请求（列目录、取文件信息、读取内容）交给一小群读取线程；运行命令、搜索、列出文件、
//! 复制和整个删除各用一个线程，其间取消、心跳和其他请求仍然应答。保存分块在读取请求的
//! 线程上顺序写入临时文件，结束时同步并原子改名。

use std::collections::HashMap;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use notify::Watcher;

use crate::error::{RemoteError, io_error};
use crate::types::{
    self, DirEntry, EntryKind, ExecRequest, HostInfo, Metadata, OutputSource, SearchHit,
    SearchRequest,
};
use crate::wire::{self, Frame, Reader, Writer, kind, PROTOCOL_VERSION};

/// 执行只读请求的线程数。
const READERS: usize = 4;
/// 目录项每批发送的条数。
const DIR_BATCH: usize = 512;
/// 搜索命中每批发送的条数。
const HIT_BATCH: usize = 64;
/// 文件列表每批发送的条数。
const PATH_BATCH: usize = 2048;
/// 命令输出每段最大长度。
const OUT_CHUNK: usize = 32 << 10;

/// 写应答的一端，由读取请求的线程和各工作线程共用。
pub struct Output {
    writer: Mutex<BufWriter<Box<dyn Write + Send>>>,
}

impl Output {
    fn new(output: impl Write + Send + 'static) -> Self {
        Self {
            writer: Mutex::new(BufWriter::new(Box::new(output))),
        }
    }

    fn frame(&self, kind: u8, id: u32, payload: &[u8]) -> io::Result<()> {
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        wire::write_frame(&mut *writer, kind, id, payload)?;
        writer.flush()
    }

    fn ok(&self, id: u32, payload: &[u8]) -> io::Result<()> {
        self.frame(kind::OK, id, payload)
    }

    fn chunk(&self, id: u32, payload: &[u8]) -> io::Result<()> {
        self.frame(kind::CHUNK, id, payload)
    }

    fn error(&self, id: u32, error: RemoteError) -> io::Result<()> {
        self.frame(kind::ERROR, id, &error.encode())
    }

    fn reply(&self, id: u32, result: Result<Vec<u8>, RemoteError>) {
        let _ = match result {
            Ok(payload) => self.ok(id, &payload),
            Err(error) => self.error(id, error),
        };
    }

    fn event(&self, watch_id: u64, paths: &[String], rescan: bool) {
        let payload = types::encode_watch_events(watch_id, paths, rescan);
        let _ = self.frame(kind::EVENT, 0, &payload);
    }
}

/// 逐个处理 `input` 中的请求并把应答写到 `output`，直到输入结束。
pub fn serve(mut input: impl Read, output: impl Write + Send + 'static) -> io::Result<()> {
    let output = Arc::new(Output::new(output));
    let readers = Readers::start(&output);
    let running: Arc<Mutex<HashMap<u32, Arc<AtomicBool>>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut uploads: HashMap<u32, Upload> = HashMap::new();
    let mut watchers: HashMap<u64, WatchEntry> = HashMap::new();
    let mut next_watch = 1u64;
    let mut parts: HashMap<u32, Option<Vec<u8>>> = HashMap::new();
    let host = HostInfo {
        version: PROTOCOL_VERSION,
        system: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        home: std::env::var("HOME").unwrap_or_else(|_| "/".to_string()),
        server_path: std::env::current_exe()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default(),
    };
    let result = loop {
        let mut frame = match wire::read_frame(&mut input) {
            Ok(Some(frame)) => frame,
            Ok(None) => break Ok(()),
            Err(error) => break Err(error),
        };
        if frame.kind == kind::PART {
            let body = parts.entry(frame.id).or_insert_with(|| Some(Vec::new()));
            match body {
                Some(sofar) if sofar.len() + frame.payload.len() <= wire::MAX_REQUEST => {
                    sofar.extend_from_slice(&frame.payload);
                }
                _ => *body = None,
            }
            continue;
        }
        match parts.remove(&frame.id) {
            None => {}
            Some(Some(mut body)) if body.len() + frame.payload.len() <= wire::MAX_REQUEST => {
                body.extend_from_slice(&frame.payload);
                frame.payload = body;
            }
            Some(_) => {
                let _ = output.error(
                    frame.id,
                    RemoteError::new(wire::err::INVALID, "request too large"),
                );
                continue;
            }
        }
        match frame.kind {
            kind::HELLO => {
                let selected = frame
                    .payload
                    .get(..4)
                    .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
                if selected != Some(PROTOCOL_VERSION) {
                    let _ = output.error(
                        frame.id,
                        RemoteError::new(
                            wire::err::UNSUPPORTED,
                            format!(
                                "protocol version mismatch: client {}, server {}",
                                selected.map_or("invalid".to_string(), |v| v.to_string()),
                                PROTOCOL_VERSION
                            ),
                        ),
                    );
                } else {
                    let mut w = Writer::new();
                    host.encode(&mut w);
                    let _ = output.ok(frame.id, &w.finish());
                }
            }
            kind::PING => {
                let _ = output.ok(frame.id, &[]);
            }
            kind::CANCEL => {
                let flag = running
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&frame.id)
                    .cloned();
                if let Some(flag) = flag {
                    flag.store(true, Ordering::Relaxed);
                }
                if let Some(upload) = uploads.remove(&frame.id) {
                    upload.cancel();
                }
            }
            kind::SAVE_BEGIN => {
                let result = decode_save_begin(&frame.payload).and_then(|(path, overwrite, mtime, size)| {
                    Upload::begin(frame.id, &path, overwrite, mtime, size)
                });
                match result {
                    Ok(upload) => {
                        uploads.insert(frame.id, upload);
                        let _ = output.ok(frame.id, &[]);
                    }
                    Err(error) => {
                        let _ = output.error(frame.id, error);
                    }
                }
            }
            kind::SAVE_DATA => {
                if let Some(upload) = uploads.get_mut(&frame.id) {
                    upload.write(&frame.payload);
                }
            }
            kind::SAVE_END => {
                let Some(upload) = uploads.remove(&frame.id) else {
                    let _ = output.error(
                        frame.id,
                        RemoteError::new(wire::err::INVALID, "no active upload"),
                    );
                    continue;
                };
                let result = upload.finish();
                let _ = match result {
                    Ok(meta) => {
                        let mut w = Writer::new();
                        meta.encode(&mut w);
                        output.ok(frame.id, &w.finish())
                    }
                    Err(error) => output.error(frame.id, error),
                };
            }
            kind::STAT | kind::READ_DIR | kind::READ => readers.push(frame),
            kind::CREATE_DIR | kind::CREATE_NEW | kind::RENAME | kind::REMOVE_FILE => {
                output.reply(frame.id, handle_quick(&frame));
            }
            kind::COPY => {
                let id = frame.id;
                spawn_worker(&running, &output, id, move |output, cancel| {
                    output.reply(id, handle_copy(&frame.payload, &cancel));
                });
            }
            kind::REMOVE_ALL => {
                let id = frame.id;
                spawn_worker(&running, &output, id, move |output, _cancel| {
                    output.reply(id, handle_remove_all(&frame.payload));
                });
            }
            kind::SEARCH => {
                let id = frame.id;
                spawn_worker(&running, &output, id, move |output, cancel| {
                    handle_search(&frame, &output, &cancel);
                });
            }
            kind::LIST_FILES => {
                let id = frame.id;
                spawn_worker(&running, &output, id, move |output, cancel| {
                    handle_list_files(&frame, &output, &cancel);
                });
            }
            kind::WATCH => {
                let result = decode_path(&frame.payload).and_then(|path| {
                    let host = host_path(&path)?;
                    let meta = std::fs::symlink_metadata(&host).map_err(|e| io_error(&e))?;
                    if !meta.is_dir() {
                        return Err(RemoteError::new(
                            wire::err::NOT_A_DIRECTORY,
                            "not a folder",
                        ));
                    }
                    let watch_id = next_watch;
                    next_watch += 1;
                    let entry = WatchEntry::start(watch_id, host, Arc::clone(&output))?;
                    Ok((watch_id, entry))
                });
                match result {
                    Ok((watch_id, entry)) => {
                        watchers.insert(watch_id, entry);
                        let _ = output.ok(frame.id, &watch_id.to_le_bytes());
                    }
                    Err(error) => {
                        let _ = output.error(frame.id, error);
                    }
                }
            }
            kind::UNWATCH => {
                let decoded = frame
                    .payload
                    .get(..8)
                    .map(|bytes| {
                        let mut array = [0u8; 8];
                        array.copy_from_slice(bytes);
                        u64::from_le_bytes(array)
                    });
                match decoded {
                    Some(watch_id) => {
                        watchers.remove(&watch_id);
                        let _ = output.ok(frame.id, &[]);
                    }
                    None => {
                        let _ = output.error(
                            frame.id,
                            RemoteError::new(wire::err::INVALID, "invalid unwatch payload"),
                        );
                    }
                }
            }
            kind::EXEC => {
                let id = frame.id;
                spawn_worker(&running, &output, id, move |output, cancel| {
                    handle_exec(&frame, &output, &cancel);
                });
            }
            _ => {
                let _ = output.error(
                    frame.id,
                    RemoteError::new(wire::err::UNSUPPORTED, "unsupported request"),
                );
            }
        }
    };
    // 连接结束：取消所有任务、清理上传临时文件并停止监视。
    for (_, flag) in running.lock().unwrap_or_else(PoisonError::into_inner).drain() {
        flag.store(true, Ordering::Relaxed);
    }
    uploads.clear();
    watchers.clear();
    result
}

/// 在一个受跟踪的工作线程上执行任务。
fn spawn_worker<F>(
    running: &Arc<Mutex<HashMap<u32, Arc<AtomicBool>>>>,
    output: &Arc<Output>,
    id: u32,
    work: F,
) where
    F: FnOnce(Arc<Output>, Arc<AtomicBool>) + Send + 'static,
{
    let flag = Arc::new(AtomicBool::new(false));
    running
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(id, Arc::clone(&flag));
    let running_bg = Arc::clone(running);
    let output_clone = Arc::clone(output);
    let result = thread::Builder::new()
        .name("zpad-server-worker".into())
        .spawn(move || {
            work(output_clone, flag);
            running_bg.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
        });
    if let Err(error) = result {
        running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        let _ = output.error(id, RemoteError::other(format!("cannot start worker: {error}")));
    }
}

/// 执行只读请求的线程池。
struct Readers {
    queue: mpsc::Sender<Frame>,
}

impl Readers {
    fn start(output: &Arc<Output>) -> Self {
        let (queue, frames) = mpsc::channel::<Frame>();
        let frames = Arc::new(Mutex::new(frames));
        for _ in 0..READERS {
            let frames = Arc::clone(&frames);
            let output = Arc::clone(output);
            thread::spawn(move || loop {
                let next = frames
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .recv();
                let Ok(frame) = next else {
                    return;
                };
                answer_read(&frame, &output);
            });
        }
        Self { queue }
    }

    fn push(&self, frame: Frame) {
        let _ = self.queue.send(frame);
    }
}

fn answer_read(frame: &Frame, output: &Output) {
    let id = frame.id;
    match frame.kind {
        kind::READ_DIR => {
            let result = (|| -> Result<(), RemoteError> {
                let path = decode_path(&frame.payload)?;
                let host = host_path(&path)?;
                let read = std::fs::read_dir(&host).map_err(|e| io_error(&e))?;
                let mut batch: Vec<DirEntry> = Vec::with_capacity(DIR_BATCH);
                for entry in read {
                    let Ok(entry) = entry else {
                        continue;
                    };
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
                        continue;
                    }
                    let kind = match entry.file_type() {
                        Ok(file_type) if file_type.is_symlink() => EntryKind::Symlink,
                        Ok(file_type) if file_type.is_dir() => EntryKind::Dir,
                        Ok(file_type) if file_type.is_file() => EntryKind::File,
                        _ => EntryKind::Other,
                    };
                    batch.push(DirEntry { name, kind });
                    if batch.len() >= DIR_BATCH {
                        let payload = types::encode_entries(&batch);
                        output.chunk(id, &payload).map_err(|e| io_error(&e))?;
                        batch.clear();
                    }
                }
                if !batch.is_empty() {
                    let payload = types::encode_entries(&batch);
                    output.chunk(id, &payload).map_err(|e| io_error(&e))?;
                }
                output.ok(id, &[]).map_err(|e| io_error(&e))?;
                Ok(())
            })();
            if let Err(error) = result {
                let _ = output.error(id, error);
            }
        }
        kind::STAT => {
            let result = (|| -> Result<Vec<u8>, RemoteError> {
                let mut r = Reader::new(&frame.payload);
                let path = r
                    .str()
                    .map_err(|e| RemoteError::new(wire::err::INVALID, e.to_string()))?;
                let follow = r.u8().map_err(|e| RemoteError::new(wire::err::INVALID, e.to_string()))? != 0;
                let host = host_path(&path)?;
                let meta = if follow {
                    std::fs::metadata(&host)
                } else {
                    std::fs::symlink_metadata(&host)
                }
                .map_err(|e| io_error(&e))?;
                let mut w = Writer::new();
                Metadata::from_std(&meta).encode(&mut w);
                Ok(w.finish())
            })();
            output.reply(id, result);
        }
        kind::READ => {
            let result = (|| -> Result<Vec<u8>, RemoteError> {
                let mut r = Reader::new(&frame.payload);
                let path = r
                    .str()
                    .map_err(|e| RemoteError::new(wire::err::INVALID, e.to_string()))?;
                let offset = r.u64().map_err(|e| RemoteError::new(wire::err::INVALID, e.to_string()))?;
                let len = r.u32().map_err(|e| RemoteError::new(wire::err::INVALID, e.to_string()))?;
                let host = host_path(&path)?;
                let mut file = std::fs::File::open(&host).map_err(|e| io_error(&e))?;
                use std::io::{Seek, SeekFrom};
                file.seek(SeekFrom::Start(offset)).map_err(|e| io_error(&e))?;
                let want = len.min(wire::MAX_READ) as usize;
                let mut data = vec![0u8; want];
                let mut filled = 0usize;
                while filled < want {
                    match file.read(&mut data[filled..]) {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => return Err(io_error(&error)),
                    }
                }
                data.truncate(filled);
                let eof = filled < want;
                let mut w = Writer::new();
                w.u8(u8::from(eof)).raw(&data);
                Ok(w.finish())
            })();
            output.reply(id, result);
        }
        _ => {
            let _ = output.error(
                id,
                RemoteError::new(wire::err::UNSUPPORTED, "unsupported read request"),
            );
        }
    }
}

/// 规范的远端路径：绝对、无 NUL。
fn host_path(raw: &str) -> Result<PathBuf, RemoteError> {
    if raw.is_empty() || !raw.starts_with('/') || raw.contains('\0') {
        return Err(RemoteError::new(
            wire::err::INVALID,
            "remote path must be absolute",
        ));
    }
    Ok(PathBuf::from(raw))
}

fn decode_path(payload: &[u8]) -> Result<String, RemoteError> {
    let mut r = Reader::new(payload);
    let path = r
        .str()
        .map_err(|e| RemoteError::new(wire::err::INVALID, e.to_string()))?;
    r.finish()
        .map_err(|e| RemoteError::new(wire::err::INVALID, e.to_string()))?;
    Ok(path)
}

fn decode_save_begin(payload: &[u8]) -> Result<(String, bool, i64, u64), RemoteError> {
    let invalid = |e: io::Error| RemoteError::new(wire::err::INVALID, e.to_string());
    let mut r = Reader::new(payload);
    let path = r.str().map_err(invalid)?;
    let overwrite = r.u8().map_err(invalid)? != 0;
    let expected_mtime = r.i64().map_err(invalid)?;
    let expected_size = r.u64().map_err(invalid)?;
    r.finish().map_err(invalid)?;
    Ok((path, overwrite, expected_mtime, expected_size))
}

/// 一次进行中的保存：写入目标目录中的临时文件，结束时同步并原子改名。
struct Upload {
    target: PathBuf,
    temp: PathBuf,
    writer: Option<BufWriter<std::fs::File>>,
    written: u64,
    error: Option<RemoteError>,
    finished: bool,
}

impl Upload {
    fn begin(
        id: u32,
        raw_path: &str,
        overwrite: bool,
        expected_mtime_ns: i64,
        expected_size: u64,
    ) -> Result<Self, RemoteError> {
        let target = host_path(raw_path)?;
        let parent = target.parent().unwrap_or_else(|| Path::new("/"));
        let name = target
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| RemoteError::new(wire::err::INVALID, "invalid target file name"))?;
        if let Ok(existing) = std::fs::metadata(&target) {
            if existing.is_dir() {
                return Err(RemoteError::new(
                    wire::err::IS_A_DIRECTORY,
                    "cannot save over a folder",
                ));
            }
            if !overwrite {
                let current_size = existing.len();
                let current_mtime = Metadata::from_std(&existing).mtime_ns;
                let mtime_changed =
                    expected_mtime_ns != 0 && current_mtime != expected_mtime_ns;
                let size_changed =
                    expected_size != u64::MAX && current_size != expected_size;
                if mtime_changed || size_changed {
                    return Err(RemoteError::new(
                        wire::err::CONFLICT,
                        "the file changed on the remote host",
                    ));
                }
            }
        }
        let temp = parent.join(format!(".{name}.zpad-save-{}-{id}", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&temp).map_err(|error| {
            // 临时文件无法创建时保留更具体的原因。
            io_error(&error)
        })?;
        Ok(Self {
            target,
            temp,
            writer: Some(BufWriter::with_capacity(64 << 10, file)),
            written: 0,
            error: None,
            finished: false,
        })
    }

    fn write(&mut self, data: &[u8]) {
        if self.error.is_some() {
            return;
        }
        if let Some(limit) = self.written.checked_add(data.len() as u64)
            && limit > wire::MAX_SAVE
        {
            self.error = Some(RemoteError::new(
                wire::err::TOO_LARGE,
                "file is larger than the remote save limit",
            ));
            return;
        }
        self.written += data.len() as u64;
        if let Some(writer) = self.writer.as_mut()
            && let Err(error) = writer.write_all(data)
        {
            self.error = Some(io_error(&error));
        }
    }

    fn finish(mut self) -> Result<Metadata, RemoteError> {
        if let Some(error) = self.error.take() {
            self.cleanup();
            return Err(error);
        }
        let result = (|| -> Result<Metadata, RemoteError> {
            let Some(mut writer) = self.writer.take() else {
                return Err(RemoteError::other("upload already finished"));
            };
            writer.flush().map_err(|e| io_error(&e))?;
            writer.get_ref().sync_all().map_err(|e| io_error(&e))?;
            drop(writer);
            // 保留已有文件的权限位；新文件用默认的 0600 以外的常规权限。
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = std::fs::metadata(&self.target) {
                    let mode = meta.permissions().mode() & 0o7777;
                    let _ = std::fs::set_permissions(&self.temp, std::fs::Permissions::from_mode(mode));
                } else {
                    let _ = std::fs::set_permissions(
                        &self.temp,
                        std::fs::Permissions::from_mode(0o644),
                    );
                }
            }
            std::fs::rename(&self.temp, &self.target).map_err(|e| io_error(&e))?;
            self.finished = true;
            if let Some(parent) = self.target.parent()
                && let Ok(dir) = std::fs::File::open(parent)
            {
                let _ = dir.sync_all();
            }
            let meta = std::fs::metadata(&self.target).map_err(|e| io_error(&e))?;
            Ok(Metadata::from_std(&meta))
        })();
        if result.is_err() {
            self.cleanup();
        }
        result
    }

    fn cancel(mut self) {
        self.cleanup();
    }

    fn cleanup(&mut self) {
        self.writer.take();
        if !self.finished {
            let _ = std::fs::remove_file(&self.temp);
            self.finished = true;
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn handle_quick(frame: &Frame) -> Result<Vec<u8>, RemoteError> {
    let invalid = |e: io::Error| RemoteError::new(wire::err::INVALID, e.to_string());
    match frame.kind {
        kind::CREATE_DIR => {
            let mut r = Reader::new(&frame.payload);
            let path = r.str().map_err(invalid)?;
            let recursive = r.u8().map_err(invalid)? != 0;
            r.finish().map_err(invalid)?;
            let host = host_path(&path)?;
            if recursive {
                std::fs::create_dir_all(&host).map_err(|e| io_error(&e))?;
            } else {
                std::fs::create_dir(&host).map_err(|e| io_error(&e))?;
            }
            Ok(Vec::new())
        }
        kind::CREATE_NEW => {
            let mut r = Reader::new(&frame.payload);
            let path = r.str().map_err(invalid)?;
            let content = r.bytes().map_err(invalid)?;
            r.finish().map_err(invalid)?;
            let host = host_path(&path)?;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&host)
                .map_err(|e| io_error(&e))?;
            if let Err(error) = file.write_all(content).and_then(|()| file.sync_all()) {
                drop(file);
                let _ = std::fs::remove_file(&host);
                return Err(io_error(&error));
            }
            drop(file);
            let meta = std::fs::metadata(&host).map_err(|e| io_error(&e))?;
            let mut w = Writer::new();
            Metadata::from_std(&meta).encode(&mut w);
            Ok(w.finish())
        }
        kind::RENAME => {
            let mut r = Reader::new(&frame.payload);
            let from = r.str().map_err(invalid)?;
            let to = r.str().map_err(invalid)?;
            let overwrite = r.u8().map_err(invalid)? != 0;
            r.finish().map_err(invalid)?;
            let from_path = host_path(&from)?;
            let to_path = host_path(&to)?;
            if !overwrite && std::fs::symlink_metadata(&to_path).is_ok() {
                return Err(RemoteError::new(
                    wire::err::ALREADY_EXISTS,
                    "the destination already exists",
                ));
            }
            if from_path == to_path {
                return Ok(Vec::new());
            }
            if let Ok(meta) = std::fs::symlink_metadata(&to_path)
                && meta.is_dir()
            {
                return Err(RemoteError::new(
                    wire::err::IS_A_DIRECTORY,
                    "cannot rename over a folder",
                ));
            }
            std::fs::rename(&from_path, &to_path).map_err(|e| io_error(&e))?;
            Ok(Vec::new())
        }
        kind::REMOVE_FILE => {
            let path = decode_path(&frame.payload)?;
            let host = host_path(&path)?;
            let meta = std::fs::symlink_metadata(&host).map_err(|e| io_error(&e))?;
            if meta.is_dir() {
                return Err(RemoteError::new(
                    wire::err::IS_A_DIRECTORY,
                    "is a folder",
                ));
            }
            std::fs::remove_file(&host).map_err(|e| io_error(&e))?;
            Ok(Vec::new())
        }
        _ => Err(RemoteError::new(wire::err::UNSUPPORTED, "unsupported request")),
    }
}

fn handle_remove_all(payload: &[u8]) -> Result<Vec<u8>, RemoteError> {
    let path = decode_path(payload)?;
    let host = host_path(&path)?;
    let meta = std::fs::symlink_metadata(&host).map_err(|e| io_error(&e))?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        std::fs::remove_dir_all(&host).map_err(|e| io_error(&e))?;
    } else {
        std::fs::remove_file(&host).map_err(|e| io_error(&e))?;
    }
    Ok(Vec::new())
}

fn handle_copy(payload: &[u8], cancel: &AtomicBool) -> Result<Vec<u8>, RemoteError> {
    let invalid = |e: io::Error| RemoteError::new(wire::err::INVALID, e.to_string());
    let mut r = Reader::new(payload);
    let from = r.str().map_err(invalid)?;
    let to = r.str().map_err(invalid)?;
    r.finish().map_err(invalid)?;
    let from_path = host_path(&from)?;
    let to_path = host_path(&to)?;
    if std::fs::symlink_metadata(&to_path).is_ok() {
        return Err(RemoteError::new(
            wire::err::ALREADY_EXISTS,
            "the destination already exists",
        ));
    }
    let mut copied = 0u64;
    let result = copy_recursive(&from_path, &to_path, cancel, &mut copied);
    if let Err(error) = result {
        let _ = remove_any(&to_path);
        return Err(error);
    }
    let mut w = Writer::new();
    w.u64(copied);
    Ok(w.finish())
}

fn remove_any(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn copy_recursive(
    from: &Path,
    to: &Path,
    cancel: &AtomicBool,
    copied: &mut u64,
) -> Result<(), RemoteError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(RemoteError::cancelled());
    }
    let meta = std::fs::symlink_metadata(from).map_err(|e| io_error(&e))?;
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        let target = std::fs::read_link(from).map_err(|e| io_error(&e))?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, to).map_err(|e| io_error(&e))?;
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = (target, to);
            Err(RemoteError::new(
                wire::err::UNSUPPORTED,
                "symlink copy is unsupported on this platform",
            ))
        }
    } else if file_type.is_dir() {
        std::fs::create_dir(to).map_err(|e| io_error(&e))?;
        let entries = std::fs::read_dir(from).map_err(|e| io_error(&e))?;
        for entry in entries {
            let entry = entry.map_err(|e| io_error(&e))?;
            copy_recursive(&entry.path(), &to.join(entry.file_name()), cancel, copied)?;
        }
        let _ = std::fs::set_permissions(to, meta.permissions());
        Ok(())
    } else if file_type.is_file() {
        let bytes = std::fs::copy(from, to).map_err(|e| io_error(&e))?;
        *copied = copied.saturating_add(bytes);
        let _ = std::fs::set_permissions(to, meta.permissions());
        Ok(())
    } else {
        Err(RemoteError::new(
            wire::err::UNSUPPORTED,
            "unsupported file type",
        ))
    }
}

/// 远端搜索与文件列表共用的目录遍历。
fn collect_files(
    root: &Path,
    show_hidden: bool,
    cancel: &AtomicBool,
    limit: usize,
    allow: &dyn Fn(&Path) -> bool,
) -> (Vec<PathBuf>, bool) {
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(!show_hidden)
        .parents(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(false)
        .require_git(false)
        .follow_links(false)
        .max_depth(Some(32))
        .filter_entry(move |entry| {
            let name = entry.file_name().to_string_lossy();
            !should_skip_search_entry(&name, !show_hidden)
        });
    let mut files = Vec::new();
    let mut truncated = false;
    for entry in builder.build() {
        if cancel.load(Ordering::Relaxed) {
            return (files, true);
        }
        let Ok(entry) = entry else {
            continue;
        };
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() || !file_type.is_file() {
            continue;
        }
        let path = entry.into_path();
        if !is_searchable_file(&path) || !allow(&path) {
            continue;
        }
        if files.len() >= limit {
            truncated = true;
            break;
        }
        files.push(path);
    }
    files.sort();
    (files, truncated)
}

fn should_skip_search_entry(name: &str, skip_hidden: bool) -> bool {
    name == ".DS_Store"
        || name == ".git"
        || name == ".mygo"
        || name == "node_modules"
        || (skip_hidden && name.starts_with('.'))
}

fn is_searchable_file(path: &Path) -> bool {
    let ext = path
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    !matches!(
        ext.as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "bmp"
            | "ico"
            | "pdf"
            | "zip"
            | "gz"
            | "xz"
            | "bz2"
            | "7z"
            | "tar"
            | "rar"
            | "exe"
            | "dll"
            | "so"
            | "o"
            | "a"
            | "class"
            | "woff"
            | "woff2"
            | "ttf"
            | "otf"
            | "mp3"
            | "mp4"
            | "mkv"
            | "mov"
            | "avi"
            | "db"
            | "sqlite"
            | "sqlite3"
    )
}

struct SearchFilter {
    include: Vec<String>,
    exclude: Vec<String>,
}

impl SearchFilter {
    fn new(include: &[String], exclude: &[String]) -> Self {
        Self {
            include: include.to_vec(),
            exclude: exclude.to_vec(),
        }
    }

    fn allows(&self, root: &Path, path: &Path) -> bool {
        let relative = path.strip_prefix(root).unwrap_or(path);
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let relative = relative.to_string_lossy().replace('\\', "/");
        let matches = |patterns: &[String]| {
            patterns.iter().any(|pattern| {
                if pattern.contains('/') {
                    wildcard_match(pattern, &relative)
                } else {
                    wildcard_match(pattern, &name)
                }
            })
        };
        (self.include.is_empty() || matches(&self.include)) && !matches(&self.exclude)
    }
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.to_lowercase().chars().collect();
    let text: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star = None;
    let mut star_text = 0usize;
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some(pi);
            star_text = ti;
            pi += 1;
        } else if let Some(star_pos) = star {
            pi = star_pos + 1;
            star_text += 1;
            ti = star_text;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

/// 与本地打开文件一致的二进制判断：前 8 KiB 中出现 NUL 且不是 UTF-16/32。
fn looks_binary(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(8192)];
    if zpad_core::encoding::is_utf16(head) || zpad_core::encoding::is_utf32(head) {
        return false;
    }
    head.contains(&0)
}

fn clip_preview(line: &str, column: usize) -> String {
    let line = line.replace('\t', "    ");
    let column = column.min(line.len());
    let mut start = column.saturating_sub(60);
    while start > 0 && !line.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (start + 240).min(line.len());
    while end < line.len() && !line.is_char_boundary(end) {
        end += 1;
    }
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(&line[start..end]);
    if end < line.len() {
        out.push('…');
    }
    out
}

fn handle_search(frame: &Frame, output: &Output, cancel: &AtomicBool) {
    let id = frame.id;
    let result = (|| -> Result<(), RemoteError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(RemoteError::cancelled());
        }
        let request = SearchRequest::decode(&frame.payload)
            .map_err(|e| RemoteError::new(wire::err::INVALID, e.to_string()))?;
        let root = host_path(&request.root)?;
        let options = zpad_core::search::SearchOptions {
            case_sensitive: request.case_sensitive,
            whole_word: request.whole_word,
            regex: request.regex,
        };
        let searcher = zpad_core::search::Searcher::new(&request.query, options)
            .map_err(|e| RemoteError::new(wire::err::INVALID, e.to_string()))?;
        let max_total = request.max_total as usize;
        let max_per_file = request.max_per_file as usize;
        if max_total == 0 || max_per_file == 0 {
            let payload = Writer::new().u32(0).u32(0).u8(0).finish();
            output.ok(id, &payload).map_err(|e| io_error(&e))?;
            return Ok(());
        }
        let filter = SearchFilter::new(&request.include, &request.exclude);
        let (files, mut truncated) = collect_files(
            &root,
            request.show_hidden,
            cancel,
            200_000,
            &|path| filter.allows(&root, path),
        );
        if cancel.load(Ordering::Relaxed) {
            return Err(RemoteError::cancelled());
        }
        let mut scanned = 0u32;
        let mut skipped = 0u32;
        let mut total = 0usize;
        let mut batch: Vec<SearchHit> = Vec::new();
        let send_batch = |batch: &mut Vec<SearchHit>| -> Result<(), RemoteError> {
            if batch.is_empty() {
                return Ok(());
            }
            let payload = types::encode_hits(batch);
            batch.clear();
            output.chunk(id, &payload).map_err(|e| io_error(&e))
        };
        'files: for path in files {
            if cancel.load(Ordering::Relaxed) {
                return Err(RemoteError::cancelled());
            }
            let meta = match std::fs::metadata(&path) {
                Ok(meta) => meta,
                Err(_) => {
                    scanned = scanned.saturating_add(1);
                    skipped = skipped.saturating_add(1);
                    continue;
                }
            };
            if !meta.is_file() || meta.len() == 0 {
                scanned = scanned.saturating_add(1);
                continue;
            }
            if meta.len() > request.max_file_bytes {
                scanned = scanned.saturating_add(1);
                skipped = skipped.saturating_add(1);
                continue;
            }
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(_) => {
                    scanned = scanned.saturating_add(1);
                    skipped = skipped.saturating_add(1);
                    continue;
                }
            };
            scanned = scanned.saturating_add(1);
            if looks_binary(&bytes) {
                skipped = skipped.saturating_add(1);
                continue;
            }
            let text = match zpad_core::encoding::detect_and_decode_owned(bytes) {
                Ok((text, _)) => text,
                Err(_) => {
                    skipped = skipped.saturating_add(1);
                    continue;
                }
            };
            let (mut hits, cancelled) =
                searcher.search_cancellable(&text, max_per_file + 1, Some(cancel));
            if cancelled {
                return Err(RemoteError::cancelled());
            }
            if hits.is_empty() {
                continue;
            }
            let file_truncated = hits.len() > max_per_file;
            if file_truncated {
                hits.truncate(max_per_file);
                truncated = true;
            }
            let path_text = path.to_string_lossy().into_owned();
            let mut lines = text.lines();
            let mut line_index = 0usize;
            let mut line_text = lines.next().unwrap_or("");
            for hit in hits {
                while line_index < hit.line {
                    line_text = lines.next().unwrap_or("");
                    line_index += 1;
                }
                batch.push(SearchHit {
                    path: path_text.clone(),
                    line: hit.line as u64,
                    column: hit.column as u64,
                    start: hit.start,
                    end: hit.end,
                    preview: clip_preview(line_text, hit.column),
                });
                total += 1;
                if batch.len() >= HIT_BATCH {
                    send_batch(&mut batch)?;
                }
                if total >= max_total {
                    truncated = true;
                    break 'files;
                }
            }
        }
        send_batch(&mut batch)?;
        if cancel.load(Ordering::Relaxed) {
            return Err(RemoteError::cancelled());
        }
        let payload = Writer::new()
            .u32(scanned)
            .u32(skipped)
            .u8(u8::from(truncated))
            .finish();
        output.ok(id, &payload).map_err(|e| io_error(&e))?;
        Ok(())
    })();
    if let Err(error) = result
        && error.code != wire::err::CANCELLED
    {
        let _ = output.error(id, error);
    }
}

fn handle_list_files(frame: &Frame, output: &Output, cancel: &AtomicBool) {
    let id = frame.id;
    let result = (|| -> Result<(), RemoteError> {
        let invalid = |e: io::Error| RemoteError::new(wire::err::INVALID, e.to_string());
        let mut r = Reader::new(&frame.payload);
        let root_str = r.str().map_err(invalid)?;
        let show_hidden = r.u8().map_err(invalid)? != 0;
        let limit = r.u32().map_err(invalid)? as usize;
        r.finish().map_err(invalid)?;
        let root = host_path(&root_str)?;
        let meta = std::fs::metadata(&root).map_err(|e| io_error(&e))?;
        if !meta.is_dir() {
            return Err(RemoteError::new(wire::err::NOT_A_DIRECTORY, "not a folder"));
        }
        let limit = limit.clamp(1, 500_000);
        let (files, truncated) = collect_files(&root, show_hidden, cancel, limit, &|_| true);
        if cancel.load(Ordering::Relaxed) {
            return Err(RemoteError::cancelled());
        }
        let strings: Vec<String> = files
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        for chunk in strings.chunks(PATH_BATCH) {
            let payload = types::encode_paths(chunk);
            output.chunk(id, &payload).map_err(|e| io_error(&e))?;
        }
        let payload = Writer::new().u8(u8::from(truncated)).finish();
        output.ok(id, &payload).map_err(|e| io_error(&e))?;
        Ok(())
    })();
    if let Err(error) = result
        && error.code != wire::err::CANCELLED
    {
        let _ = output.error(id, error);
    }
}

fn handle_exec(frame: &Frame, output: &Output, cancel: &AtomicBool) {
    let id = frame.id;
    let request = match ExecRequest::decode(&frame.payload) {
        Ok(request) => request,
        Err(error) => {
            let _ = output.error(
                id,
                RemoteError::new(wire::err::INVALID, error.to_string()),
            );
            return;
        }
    };
    if request.program.is_empty() {
        let _ = output.error(id, RemoteError::new(wire::err::INVALID, "empty program"));
        return;
    }
    let mut command = Command::new(&request.program);
    command
        .args(&request.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if !request.cwd.is_empty() {
        command.current_dir(&request.cwd);
    }
    for (name, value) in &request.env {
        command.env(name, value);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = output.error(id, io_error(&error));
            return;
        }
    };
    let pid = child.id() as i32;
    let kill_process = || {
        #[cfg(unix)]
        {
            // SAFETY: 负的进程号表示进程组；kill 只发送信号。
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = pid;
        }
    };
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx, rx) = mpsc::sync_channel::<(OutputSource, Vec<u8>)>(32);
    // 标准输入在线程里写入，避免程序先输出后读取输入时互相等待。
    if let Some(mut stdin) = stdin {
        let input = request.stdin.clone();
        let tx_in = tx.clone();
        thread::spawn(move || {
            if !input.is_empty() {
                let _ = stdin.write_all(&input);
            }
            let _ = stdin.flush();
        });
        drop(tx_in);
    }
    let mut readers = Vec::new();
    for (pipe, source) in [
        (stdout.map(|p| Box::new(p) as Box<dyn Read + Send>), OutputSource::Stdout),
        (stderr.map(|p| Box::new(p) as Box<dyn Read + Send>), OutputSource::Stderr),
    ] {
        let Some(mut pipe) = pipe else {
            continue;
        };
        let tx = tx.clone();
        if let Ok(handle) = thread::Builder::new()
            .name("zpad-server-output".into())
            .spawn(move || {
                let mut buf = vec![0u8; OUT_CHUNK];
                loop {
                    match pipe.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if tx.send((source, buf[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                    }
                }
            })
        {
            readers.push(handle);
        }
    }
    drop(tx);
    let mut cancelled = false;
    let mut send_failed = false;
    loop {
        if cancel.load(Ordering::Relaxed) && !cancelled {
            cancelled = true;
            kill_process();
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok((source, data)) => {
                if send_failed {
                    continue;
                }
                let mut payload = Vec::with_capacity(data.len() + 1);
                payload.push(source.to_u8());
                payload.extend_from_slice(&data);
                if output.chunk(id, &payload).is_err() {
                    send_failed = true;
                    cancelled = true;
                    kill_process();
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if cancel.load(Ordering::Relaxed) && !cancelled {
                    cancelled = true;
                    kill_process();
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let status = if cancel.load(Ordering::Relaxed) {
        let _ = child.kill();
        child.wait().ok()
    } else {
        child.wait().ok()
    };
    for handle in readers {
        let _ = handle.join();
    }
    if cancelled && cancel.load(Ordering::Relaxed) {
        let _ = output.error(id, RemoteError::cancelled());
        return;
    }
    let Some(status) = status else {
        let _ = output.error(id, RemoteError::other("command did not finish"));
        return;
    };
    let code = status.code();
    let mut w = Writer::new();
    w.u8(u8::from(code.is_some()));
    w.u32(code.unwrap_or(0) as u32);
    let _ = output.ok(id, &w.finish());
}

/// 一个正在运行的目录监视。丢弃时停止监视线程并等待其退出。
struct WatchEntry {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    _watcher: notify::RecommendedWatcher,
}

impl WatchEntry {
    fn start(watch_id: u64, root: PathBuf, output: Arc<Output>) -> Result<Self, RemoteError> {
        let (tx, rx) = mpsc::channel::<Vec<PathBuf>>();
        let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else {
                return;
            };
            if event.kind.is_access() {
                return;
            }
            let mut paths = event.paths;
            if event.kind.is_modify() || event.kind.is_create() || event.kind.is_remove() {
                // 路径会在调用方按需过滤；这里只转发。
            }
            if paths.is_empty() {
                paths.push(PathBuf::new());
            }
            let _ = tx.send(paths);
        })
        .map_err(|e| io_error(&io::Error::other(e)))?;
        watcher
            .watch(&root, notify::RecursiveMode::Recursive)
            .map_err(|e| io_error(&io::Error::other(e)))?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let root_for_thread = root.clone();
        let thread = thread::Builder::new()
            .name("zpad-server-watch".into())
            .spawn(move || {
                let mut pending: Vec<String> = Vec::new();
                let mut rescan = false;
                let mut last_flush = std::time::Instant::now();
                let flush = |pending: &mut Vec<String>, rescan: &mut bool, output: &Output| {
                    if pending.is_empty() && !*rescan {
                        return;
                    }
                    if *rescan {
                        pending.clear();
                    }
                    let paths = std::mem::take(pending);
                    output.event(watch_id, &paths, *rescan);
                    *rescan = false;
                };
                loop {
                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }
                    match rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(paths) => {
                            for path in paths {
                                if path.as_os_str().is_empty() {
                                    rescan = true;
                                    continue;
                                }
                                if !path.starts_with(&root_for_thread) {
                                    continue;
                                }
                                if pending.len() >= 512 {
                                    rescan = true;
                                    break;
                                }
                                let text = path.to_string_lossy().into_owned();
                                if !pending.contains(&text) {
                                    pending.push(text);
                                }
                            }
                            if rescan || pending.len() >= 256 || last_flush.elapsed() >= Duration::from_millis(120) {
                                flush(&mut pending, &mut rescan, &output);
                                last_flush = std::time::Instant::now();
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if rescan || last_flush.elapsed() >= Duration::from_millis(120) {
                                flush(&mut pending, &mut rescan, &output);
                                last_flush = std::time::Instant::now();
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            flush(&mut pending, &mut rescan, &output);
                            break;
                        }
                    }
                }
            })
            .map_err(|e| io_error(&e))?;
        Ok(Self {
            stop,
            thread: Some(thread),
            _watcher: watcher,
        })
    }
}

impl Drop for WatchEntry {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// 供 `zpad-server` 的 `main` 调用：读标准输入、写标准输出。
pub fn run_stdio() -> io::Result<()> {
    let input = io::BufReader::new(io::stdin().lock());
    let output = io::BufWriter::new(io::stdout());
    serve(input, output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_sniff_matches_file_open() {
        assert!(looks_binary(b"abc\0def"));
        assert!(!looks_binary(b"hello"));
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend("hi".encode_utf16().flat_map(|u| u.to_le_bytes()));
        assert!(!looks_binary(&utf16));
    }

    #[test]
    fn wildcard_and_filter_match_local_rules() {
        assert!(wildcard_match("*.rs", "main.rs"));
        assert!(wildcard_match("src/*", "src/main.rs"));
        assert!(!wildcard_match("*.rs", "main.py"));
        let filter = SearchFilter::new(&["*.rs".into()], &["test*".into()]);
        assert!(filter.allows(Path::new("/r"), Path::new("/r/src/main.rs")));
        assert!(!filter.allows(Path::new("/r"), Path::new("/r/src/test.rs")));
        assert!(!filter.allows(Path::new("/r"), Path::new("/r/src/main.py")));
    }
}
