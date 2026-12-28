//! 到远端服务进程的连接。
//!
//! 连接是一个子进程（通常是 `ssh`）的标准输入输出，对端是服务进程（[`crate::server`]）。
//! 请求同步应答，但同一连接上可以同时有多个请求，各自等待自己的应答：一个耗时的读取、
//! 搜索或命令不会挡住其他请求。响应按请求号分发给等待的线程。

use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use crate::error::RemoteError;
use crate::types::{HostInfo, WatchEvent};
use crate::wire::{self, Frame, Reader, Writer, kind, PROTOCOL_VERSION};

/// 等待应答的请求。
#[derive(Default)]
struct Waiting {
    next: u32,
    replies: HashMap<u32, Sender<Frame>>,
    closed: bool,
}

struct Inner {
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    waiting: Mutex<Waiting>,
    closed: AtomicBool,
    closing: AtomicBool,
    on_close: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    on_event: Mutex<Option<Arc<dyn Fn(WatchEvent) + Send + Sync>>>,
}

impl Inner {
    fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn mark_closed(&self) {
        self.closed.store(true, Ordering::Release);
        let (replies, had_closed) = {
            let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
            if waiting.closed {
                (Vec::new(), true)
            } else {
                waiting.closed = true;
                (waiting.replies.drain().map(|(_, tx)| tx).collect(), false)
            }
        };
        drop(replies);
        if !had_closed && !self.closing.load(Ordering::Acquire) {
            let callback = self.on_close.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(callback) = callback {
                callback();
            }
        }
    }

    fn reserve(&self) -> io::Result<(u32, mpsc::Receiver<Frame>)> {
        let (sender, receiver) = mpsc::channel();
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        if waiting.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection closed",
            ));
        }
        // 请求号 0 留给服务端事件。
        let mut id = waiting.next;
        if id == 0 {
            id = 1;
        }
        waiting.next = id.wrapping_add(1);
        waiting.replies.insert(id, sender);
        Ok((id, receiver))
    }

    fn forget(&self, id: u32) -> bool {
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        waiting.replies.remove(&id).is_some()
    }

    fn write_frame(&self, kind: u8, id: u32, payload: &[u8]) -> io::Result<()> {
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(writer) = writer.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection closed",
            ));
        };
        wire::write_frame(writer, kind, id, payload)?;
        writer.flush()
    }

    /// 写出请求；载荷超过一帧时前面拆成若干 `PART`。调用方负责在失败时取消等待。
    fn send(&self, kind: u8, id: u32, mut payload: &[u8]) -> io::Result<()> {
        if self.closed() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection closed",
            ));
        }
        loop {
            if payload.len() <= wire::MAX_READ as usize {
                return self.write_frame(kind, id, payload);
            }
            let (part, rest) = payload.split_at(wire::MAX_READ as usize);
            self.write_frame(wire::kind::PART, id, part)?;
            payload = rest;
        }
    }

    fn receive(&self, mut input: impl Read) {
        loop {
            match wire::read_frame(&mut input) {
                Ok(Some(frame)) => {
                    if frame.kind == kind::EVENT {
                        let callback = self
                            .on_event
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .clone();
                        if let Some(callback) = callback {
                            let mut reader = Reader::new(&frame.payload);
                            if let Ok(event) = crate::types::decode_watch_events(&mut reader) {
                                callback(event);
                            }
                        }
                        continue;
                    }
                    let sender = {
                        let waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
                        waiting.replies.get(&frame.id).cloned()
                    };
                    if let Some(sender) = sender {
                        let _ = sender.send(frame);
                    }
                }
                _ => break,
            }
        }
        self.mark_closed();
    }
}

/// 到远端服务进程的一条连接。
pub struct Connection {
    inner: Arc<Inner>,
    info: HostInfo,
    reader: Mutex<Option<thread::JoinHandle<()>>>,
    child: Mutex<Option<Child>>,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("host", &self.info.home)
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

impl Connection {
    /// 从已经完成握手的输入输出建立连接，并启动读取应答的线程。
    pub(crate) fn start(
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        info: HostInfo,
        child: Option<Child>,
    ) -> Self {
        let inner = Arc::new(Inner {
            writer: Mutex::new(Some(writer)),
            waiting: Mutex::new(Waiting::default()),
            closed: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            on_close: Mutex::new(None),
            on_event: Mutex::new(None),
        });
        let thread_inner = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("zpad-remote-reader".into())
            .spawn(move || thread_inner.receive(reader))
            .ok();
        Self {
            inner,
            info,
            reader: Mutex::new(handle),
            child: Mutex::new(child),
        }
    }

    /// 启动一个已经完成引导握手前的子进程：标准输入输出是服务进程协议，先交换 `HELLO`。
    ///
    /// 主要用于测试：直接在子进程里运行 `zpad-server`。
    pub fn spawn(mut command: Command) -> io::Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = command.spawn()?;
        let stdout = child.stdout.take().expect("piped stdout");
        let stdin = child.stdin.take().expect("piped stdin");
        let mut reader = BufReader::new(stdout);
        let mut writer = BufWriter::new(stdin);
        match hello_sync(&mut reader, &mut writer) {
            Ok(info) => Ok(Self::start(
                Box::new(reader),
                Box::new(writer),
                info,
                Some(child),
            )),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(error)
            }
        }
    }

    /// 主机信息（系统、架构、主目录、服务程序位置）。
    pub fn host_info(&self) -> &HostInfo {
        &self.info
    }

    pub fn is_closed(&self) -> bool {
        self.inner.closed()
    }

    /// 连接意外中断时调用一次；主动断开或连接已经中断时不会再调用。
    pub fn set_on_close(&self, callback: impl FnOnce() + Send + 'static) {
        *self.inner.on_close.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(callback));
    }

    /// 服务端推送的目录变化事件交给 `handler`。回调在读取线程上运行，不能做耗时操作。
    pub fn set_event_handler(&self, handler: impl Fn(WatchEvent) + Send + Sync + 'static) {
        *self.inner.on_event.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(handler));
    }

    /// 发出请求并等待结果，期间收到 `CHUNK` 时调用 `on_chunk`。
    ///
    /// `cancel` 置位时放弃等待并向服务端发送取消；其他情况下等待到对端应答、连接中断或
    /// 取消。返回最终 `OK` 载荷。
    pub fn call(
        &self,
        kind: u8,
        payload: &[u8],
        cancel: Option<&AtomicBool>,
        on_chunk: impl FnMut(&[u8]),
    ) -> Result<Vec<u8>, RemoteError> {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(RemoteError::cancelled());
        }
        let (id, receiver) = self.stream_request(kind, payload)?;
        self.wait_reply(id, &receiver, cancel, on_chunk)
    }

    /// 发出请求但不等待应答，返回请求号和接收应答的通道，用于需要随后连续发送 `DATA` 帧的
    /// 保存操作。
    pub(crate) fn stream_request(
        &self,
        kind: u8,
        payload: &[u8],
    ) -> Result<(u32, mpsc::Receiver<Frame>), RemoteError> {
        if self.inner.closed() {
            return Err(RemoteError::lost());
        }
        let (id, receiver) = self.inner.reserve().map_err(RemoteError::from)?;
        if let Err(error) = self.inner.send(kind, id, payload) {
            self.inner.forget(id);
            return Err(RemoteError::from(error));
        }
        Ok((id, receiver))
    }

    /// 等待指定请求号的结果，期间收到 `CHUNK` 时调用 `on_chunk`。
    pub(crate) fn wait_reply(
        &self,
        id: u32,
        receiver: &mpsc::Receiver<Frame>,
        cancel: Option<&AtomicBool>,
        mut on_chunk: impl FnMut(&[u8]),
    ) -> Result<Vec<u8>, RemoteError> {
        loop {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                self.inner.forget(id);
                self.cancel(id);
                return Err(RemoteError::cancelled());
            }
            match receiver.recv_timeout(Duration::from_millis(50)) {
                Ok(frame) => match frame.kind {
                    kind::OK => {
                        self.inner.forget(id);
                        return Ok(frame.payload);
                    }
                    kind::ERROR => {
                        self.inner.forget(id);
                        return Err(RemoteError::decode(&frame.payload));
                    }
                    kind::CHUNK => on_chunk(&frame.payload),
                    _ => {
                        self.inner.forget(id);
                        self.cancel(id);
                        return Err(RemoteError::other("invalid reply from remote server"));
                    }
                },
                Err(RecvTimeoutError::Timeout) => {
                    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                        self.inner.forget(id);
                        self.cancel(id);
                        return Err(RemoteError::cancelled());
                    }
                    if self.inner.closed() {
                        return Err(RemoteError::lost());
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(if self.inner.closed() {
                        RemoteError::lost()
                    } else {
                        RemoteError::other("remote request cancelled")
                    });
                }
            }
        }
    }

    /// 发送一个数据帧（不拆分，用于 `SAVE_DATA`/`SAVE_END` 等小帧）。
    pub(crate) fn send_chunk(&self, kind: u8, id: u32, payload: &[u8]) -> Result<(), RemoteError> {
        self.inner.write_frame(kind, id, payload).map_err(RemoteError::from)
    }

    pub(crate) fn cancel(&self, id: u32) {
        if self.inner.closed() {
            return;
        }
        let _ = self.inner.write_frame(kind::CANCEL, id, &[]);
    }

    pub(crate) fn forget(&self, id: u32) {
        self.inner.forget(id);
    }

    /// 为同一请求号重新登记应答通道（保存操作在 `SAVE_BEGIN` 与 `SAVE_END` 之间复用请求号）。
    pub(crate) fn rearm_waiter(&self, id: u32) -> Result<mpsc::Receiver<Frame>, RemoteError> {
        let (sender, receiver) = mpsc::channel();
        let mut waiting = self.inner.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        if waiting.closed {
            return Err(RemoteError::lost());
        }
        waiting.replies.insert(id, sender);
        Ok(receiver)
    }

    /// 主动断开连接：结束子进程并释放相关资源。连接已经中断时也可安全调用。
    pub fn shutdown(&self) {
        self.inner.closing.store(true, Ordering::SeqCst);
        if let Some(mut child) = self.child.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let writer = self.inner.writer.lock().unwrap_or_else(PoisonError::into_inner).take();
        drop(writer);
        self.inner.mark_closed();
        if let Some(handle) = self.reader.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 同步交换 `HELLO`，检查协议版本并取回主机信息。
pub(crate) fn hello_sync(
    reader: &mut impl Read,
    writer: &mut impl Write,
) -> io::Result<HostInfo> {
    let mut payload = Writer::new();
    payload.u32(PROTOCOL_VERSION);
    wire::write_frame(writer, kind::HELLO, 1, &payload.finish())?;
    writer.flush()?;
    loop {
        let Some(frame) = wire::read_frame(reader)? else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "remote server closed the connection during handshake",
            ));
        };
        if frame.id != 1 {
            continue;
        }
        match frame.kind {
            kind::OK => {
                let mut reply = Reader::new(&frame.payload);
                let info = HostInfo::decode(&mut reply)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                reply.finish()?;
                if info.version != PROTOCOL_VERSION {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "remote server version {} does not match client version {}",
                            info.version, PROTOCOL_VERSION
                        ),
                    ));
                }
                return Ok(info);
            }
            kind::ERROR => {
                let error = RemoteError::decode(&frame.payload);
                return Err(io::Error::other(error.message));
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected reply during handshake",
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_exchange_round_trips() {
        let mut input: &[u8] = &[];
        let mut output = Vec::new();
        let result = hello_sync(&mut input, &mut output);
        assert!(result.is_err());
        // 手工拼出一个 HELLO 帧并解码。
        let info = HostInfo {
            version: PROTOCOL_VERSION,
            system: "linux".into(),
            arch: "x86_64".into(),
            home: "/home/u".into(),
            server_path: "/home/u/.zpad-server/x/zpad-server".into(),
        };
        let mut w = Writer::new();
        info.encode(&mut w);
        let mut bytes = Vec::new();
        wire::write_frame(&mut bytes, kind::OK, 1, &w.finish()).unwrap();
        let mut reader = Reader::new(&bytes[9..]);
        assert_eq!(HostInfo::decode(&mut reader).unwrap(), info);
    }
}
