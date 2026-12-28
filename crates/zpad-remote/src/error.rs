//! 远端请求的错误：错误种类与服务端或连接给出的说明。

use std::fmt;
use std::io;

use crate::wire::err;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteError {
    pub code: u8,
    pub message: String,
}

impl RemoteError {
    pub fn new(code: u8, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn other(message: impl Into<String>) -> Self {
        Self::new(err::OTHER, message)
    }

    pub fn lost() -> Self {
        Self::new(err::OTHER, "connection to the remote host was lost")
    }

    pub fn cancelled() -> Self {
        Self::new(err::CANCELLED, "cancelled")
    }

    pub fn is_not_found(&self) -> bool {
        self.code == err::NOT_FOUND
    }

    pub fn is_already_exists(&self) -> bool {
        self.code == err::ALREADY_EXISTS
    }

    pub fn is_conflict(&self) -> bool {
        self.code == err::CONFLICT
    }

    pub fn is_read_only(&self) -> bool {
        self.code == err::READ_ONLY
    }

    pub fn is_cancelled(&self) -> bool {
        self.code == err::CANCELLED
    }

    pub fn is_permission_denied(&self) -> bool {
        self.code == err::PERMISSION
    }

    pub fn is_too_large(&self) -> bool {
        self.code == err::TOO_LARGE
    }

    /// 协议错误帧的载荷：`[u8 种类][说明]`。
    pub fn decode(payload: &[u8]) -> Self {
        if let Some((&code, rest)) = payload.split_first() {
            Self::new(code, String::from_utf8_lossy(rest).into_owned())
        } else {
            Self::other("remote request failed")
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.message.len() + 1);
        out.push(self.code);
        out.extend_from_slice(self.message.as_bytes());
        out
    }
}

impl fmt::Display for RemoteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.message.is_empty() {
            match self.code {
                err::NOT_FOUND => f.write_str("file or folder not found"),
                err::PERMISSION => f.write_str("permission denied"),
                err::ALREADY_EXISTS => f.write_str("already exists"),
                err::NOT_A_DIRECTORY => f.write_str("not a folder"),
                err::IS_A_DIRECTORY => f.write_str("is a folder"),
                err::READ_ONLY => f.write_str("file is read-only"),
                err::CONFLICT => f.write_str("the file changed on the remote host"),
                err::CANCELLED => f.write_str("cancelled"),
                err::UNSUPPORTED => f.write_str("unsupported operation"),
                err::TOO_LARGE => f.write_str("file is too large"),
                _ => f.write_str("remote request failed"),
            }
        } else {
            f.write_str(&self.message)
        }
    }
}

impl std::error::Error for RemoteError {}

impl From<io::Error> for RemoteError {
    fn from(error: io::Error) -> Self {
        if matches!(
            error.kind(),
            io::ErrorKind::BrokenPipe
                | io::ErrorKind::UnexpectedEof
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
        ) {
            return Self::lost();
        }
        Self::new(code_for_kind(error.kind(), error.raw_os_error()), error.to_string())
    }
}

/// 把 `io::ErrorKind` 映射为协议错误种类。
pub fn code_for_kind(kind: io::ErrorKind, raw: Option<i32>) -> u8 {
    let mapped = match kind {
        io::ErrorKind::NotFound => Some(err::NOT_FOUND),
        io::ErrorKind::PermissionDenied => Some(err::PERMISSION),
        io::ErrorKind::AlreadyExists => Some(err::ALREADY_EXISTS),
        io::ErrorKind::NotADirectory => Some(err::NOT_A_DIRECTORY),
        io::ErrorKind::IsADirectory => Some(err::IS_A_DIRECTORY),
        io::ErrorKind::InvalidInput => Some(err::INVALID),
        io::ErrorKind::Interrupted => Some(err::CANCELLED),
        _ => None,
    };
    if let Some(code) = mapped {
        return code;
    }
    if let Some(raw) = raw {
        #[cfg(unix)]
        {
            if raw == libc::EACCES || raw == libc::EPERM {
                return err::PERMISSION;
            }
            if raw == libc::EROFS {
                return err::READ_ONLY;
            }
            if raw == libc::ENOENT {
                return err::NOT_FOUND;
            }
            if raw == libc::EEXIST {
                return err::ALREADY_EXISTS;
            }
            if raw == libc::ENOTDIR {
                return err::NOT_A_DIRECTORY;
            }
            if raw == libc::EISDIR {
                return err::IS_A_DIRECTORY;
            }
            if raw == libc::ENOSPC || raw == libc::EDQUOT {
                return err::TOO_LARGE;
            }
        }
        let _ = raw;
    }
    err::IO
}

/// 把 `io::Error` 映射为 `RemoteError`（带协议错误种类）。
pub fn io_error(error: &io::Error) -> RemoteError {
    RemoteError::new(
        code_for_kind(error.kind(), error.raw_os_error()),
        error.to_string(),
    )
}
