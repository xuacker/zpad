//! 客户端与远端服务进程之间的帧编解码。
//!
//! 一帧是 `[u32 长度][u8 类型][u32 请求号][载荷]`，整数为小端，长度不含自身的四个字节。
//! 应答沿用请求的请求号，以 [`kind::OK`] 或 [`kind::ERROR`] 结束，之前可以有若干
//! [`kind::CHUNK`]；不同请求的帧可以交错。载荷由定长整数和带 `u32` 长度前缀的字节串依次
//! 排列，没有自描述结构，双方按请求类型约定的顺序读写。

use std::io::{self, Read, Write};

/// 协议版本。连接建立时双方交换，不一致时不继续。
pub const PROTOCOL_VERSION: u32 = 1;

/// 一次读取请求最多返回的字节数（1 MiB）。
pub const MAX_READ: u32 = 1 << 20;
/// 一帧的最大长度（不含长度字段）。超过时按协议错误处理并断开。
pub const MAX_FRAME: usize = MAX_READ as usize + 4096;
/// 请求载荷的上限（64 MiB），超过时不接受。
pub const MAX_REQUEST: usize = 64 << 20;
/// 分块写入保存时每帧数据的字节数（256 KiB）。
pub const SAVE_CHUNK: usize = 256 << 10;
/// 分块写入保存时每个文件的总字节上限（128 MiB）。
pub const MAX_SAVE: u64 = 128 << 20;
/// 类型和请求号的长度（字节）。
const HEADER: usize = 5;

/// 帧的类型。
pub mod kind {
    /// 交换协议版本：载荷是 `u32` 版本号；应答带版本号、系统、架构、主目录和服务程序路径。
    pub const HELLO: u8 = 1;
    /// 取文件信息：载荷是路径和是否跟随符号链接（`u8`），应答是文件信息。
    pub const STAT: u8 = 2;
    /// 列目录：载荷是路径，应答是若干分批的目录项（`CHUNK`）和最后的空 `OK`。
    pub const READ_DIR: u8 = 3;
    /// 读取文件一段：载荷是路径、`u64` 偏移和 `u32` 字节数，应答载荷是是否已到末尾（`u8`）
    /// 和取到的数据。
    pub const READ: u8 = 4;
    /// 运行命令：载荷是程序、工作目录（空表示不指定）、参数列表、环境变量列表和标准输入。
    /// 运行期间以 `CHUNK` 送回 `[来源 u8][数据]`，结束时应答是否有退出码（`u8`）和退出码（`i32`）。
    pub const EXEC: u8 = 5;
    /// 取消请求号相同的 `EXEC`、`SEARCH` 或 `LIST_FILES`；没有应答。
    pub const CANCEL: u8 = 6;
    /// 开始一次原子保存：载荷是路径、覆盖标志（`u8`）、期望的修改时间纳秒（`i64`，0 不检查）
    /// 和期望字节数（`u64`，`u64::MAX` 不检查）。成功时应答空载荷；失败时立即应答错误。
    pub const SAVE_BEGIN: u8 = 7;
    /// 保存的一段数据；没有应答。
    pub const SAVE_DATA: u8 = 8;
    /// 结束一次保存：应答是写入后的文件信息。
    pub const SAVE_END: u8 = 9;
    /// 创建目录：载荷是路径和是否递归创建（`u8`），应答为空。
    pub const CREATE_DIR: u8 = 10;
    /// 新建文件并写入内容，已有条目时不覆盖：载荷是路径和内容，应答是文件信息。
    pub const CREATE_NEW: u8 = 11;
    /// 改名：载荷是原路径、新路径和覆盖标志（`u8`），应答为空。
    pub const RENAME: u8 = 12;
    /// 复制文件、符号链接或整个目录：载荷是源路径和目标路径，应答是复制的字节数（`u64`）。
    pub const COPY: u8 = 13;
    /// 删除文件或符号链接：载荷是路径，应答为空。
    pub const REMOVE_FILE: u8 = 14;
    /// 删除文件，或目录连同其中的全部内容：载荷是路径，应答为空。
    pub const REMOVE_ALL: u8 = 15;
    /// 监视目录：载荷是路径，应答是监视编号（`u64`）。
    pub const WATCH: u8 = 16;
    /// 停止监视：载荷是监视编号，应答为空。
    pub const UNWATCH: u8 = 17;
    /// 搜索：载荷是搜索条件，运行期间以 `CHUNK` 送回命中记录，结束时应答统计信息。
    pub const SEARCH: u8 = 18;
    /// 列出目录下的文件：载荷是根目录、是否包含隐藏文件和数量上限，以 `CHUNK` 送回路径。
    pub const LIST_FILES: u8 = 19;
    /// 探测对端是否还在应答：没有载荷，应答也是空的。
    pub const PING: u8 = 20;
    /// 一个请求的载荷放不进一帧时在前面发出的部分；没有应答。
    pub const PART: u8 = 21;
    /// 请求成功，载荷是结果。
    pub const OK: u8 = 0x80;
    /// 请求尚未结束，载荷是结果的一段。
    pub const CHUNK: u8 = 0x81;
    /// 服务端主动通知的事件（目录变化）：请求号为 0，载荷是事件批次。
    pub const EVENT: u8 = 0x82;
    /// 请求失败，载荷是错误种类（`u8`）和说明（UTF-8）。
    pub const ERROR: u8 = 0xFF;
    /// `CHUNK` 的来源：标准输出。
    pub const STDOUT: u8 = 1;
    /// `CHUNK` 的来源：标准错误。
    pub const STDERR: u8 = 2;
}

/// 错误种类，随 `ERROR` 帧的第一个字节发送。
pub mod err {
    pub const OTHER: u8 = 0;
    pub const NOT_FOUND: u8 = 1;
    pub const PERMISSION: u8 = 2;
    pub const ALREADY_EXISTS: u8 = 3;
    pub const NOT_A_DIRECTORY: u8 = 4;
    pub const IS_A_DIRECTORY: u8 = 5;
    pub const READ_ONLY: u8 = 6;
    pub const CONFLICT: u8 = 7;
    pub const CANCELLED: u8 = 8;
    pub const UNSUPPORTED: u8 = 9;
    pub const TOO_LARGE: u8 = 10;
    pub const IO: u8 = 11;
    pub const INVALID: u8 = 12;
}

/// 收到的一帧。
#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub id: u32,
    pub payload: Vec<u8>,
}

/// 写出一帧。
pub fn write_frame(
    out: &mut impl Write,
    kind: u8,
    id: u32,
    payload: &[u8],
) -> io::Result<()> {
    let len = HEADER + payload.len();
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "frame too large"));
    }
    let mut header = [0u8; 4 + HEADER];
    header[..4].copy_from_slice(&(len as u32).to_le_bytes());
    header[4] = kind;
    header[5..].copy_from_slice(&id.to_le_bytes());
    out.write_all(&header)?;
    out.write_all(payload)?;
    Ok(())
}

/// 读出一帧。输入结束时返回 `None`。
pub fn read_frame(input: &mut impl Read) -> io::Result<Option<Frame>> {
    let mut len = [0u8; 4];
    match input.read_exact(&mut len) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let len = u32::from_le_bytes(len) as usize;
    if !(HEADER..=MAX_FRAME).contains(&len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid frame length",
        ));
    }
    let mut header = [0u8; HEADER];
    input.read_exact(&mut header)?;
    let kind = header[0];
    let id = u32::from_le_bytes([header[1], header[2], header[3], header[4]]);
    let mut payload = vec![0u8; len - HEADER];
    input.read_exact(&mut payload)?;
    Ok(Some(Frame { kind, id, payload }))
}

/// 协议字段的顺序写入器。
#[derive(Default, Debug)]
pub struct Writer {
    pub buf: Vec<u8>,
}

impl Writer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn u8(&mut self, value: u8) -> &mut Self {
        self.buf.push(value);
        self
    }

    pub fn u32(&mut self, value: u32) -> &mut Self {
        self.buf.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub fn u64(&mut self, value: u64) -> &mut Self {
        self.buf.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub fn i64(&mut self, value: i64) -> &mut Self {
        self.buf.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub fn raw(&mut self, bytes: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(bytes);
        self
    }

    pub fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        self.u32(bytes.len() as u32).raw(bytes)
    }

    pub fn str(&mut self, text: &str) -> &mut Self {
        self.bytes(text.as_bytes())
    }

    pub fn strs(&mut self, items: &[String]) -> &mut Self {
        self.u32(items.len() as u32);
        for item in items {
            self.str(item);
        }
        self
    }

    pub fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }
}

/// 协议字段的顺序读取器；数据不完整时返回 `InvalidData`。
pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn take(&mut self, len: usize) -> io::Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|end| *end <= self.data.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "truncated payload"))?;
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    pub fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn u32(&mut self) -> io::Result<u32> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    pub fn u64(&mut self) -> io::Result<u64> {
        let bytes = self.take(8)?;
        let mut array = [0u8; 8];
        array.copy_from_slice(bytes);
        Ok(u64::from_le_bytes(array))
    }

    pub fn i64(&mut self) -> io::Result<i64> {
        Ok(self.u64()? as i64)
    }

    pub fn rest(&mut self) -> &'a [u8] {
        let rest = &self.data[self.pos..];
        self.pos = self.data.len();
        rest
    }

    pub fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let len = self.u32()? as usize;
        self.take(len)
    }

    pub fn str(&mut self) -> io::Result<String> {
        let bytes = self.bytes()?;
        String::from_utf8(bytes.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid utf-8"))
    }

    pub fn strs(&mut self) -> io::Result<Vec<String>> {
        let count = self.u32()? as usize;
        if count > 65536 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "too many items"));
        }
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            items.push(self.str()?);
        }
        Ok(items)
    }

    pub fn finish(&mut self) -> io::Result<()> {
        if self.pos == self.data.len() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "trailing payload bytes",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_reject_bad_lengths() {
        let mut out = Vec::new();
        write_frame(&mut out, kind::PING, 42, b"hello").unwrap();
        let mut input = &out[..];
        let frame = read_frame(&mut input).unwrap().unwrap();
        assert_eq!(frame.kind, kind::PING);
        assert_eq!(frame.id, 42);
        assert_eq!(frame.payload, b"hello");
        assert!(read_frame(&mut input).unwrap().is_none());

        let mut bad = Vec::new();
        bad.extend_from_slice(&(2u32).to_le_bytes());
        bad.extend_from_slice(&[0; 8]);
        assert!(read_frame(&mut &bad[..]).is_err());
    }

    #[test]
    fn field_encoding_round_trips() {
        let mut writer = Writer::new();
        writer.u8(7).u32(123456).u64(u64::MAX).i64(-9).str("路径").strs(&["a".into(), "b".into()]);
        let bytes = writer.finish();
        let mut reader = Reader::new(&bytes);
        assert_eq!(reader.u8().unwrap(), 7);
        assert_eq!(reader.u32().unwrap(), 123456);
        assert_eq!(reader.u64().unwrap(), u64::MAX);
        assert_eq!(reader.i64().unwrap(), -9);
        assert_eq!(reader.str().unwrap(), "路径");
        assert_eq!(reader.strs().unwrap(), vec!["a".to_string(), "b".to_string()]);
        reader.finish().unwrap();
    }
}
