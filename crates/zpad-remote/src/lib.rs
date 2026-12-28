//! 经 SSH 连接远端主机上的服务进程，提供文件编辑、搜索、命令执行与目录监视。
//!
//! 模块划分：
//! - [`target`]：连接目标（`[user@]host[:port]`）的校验与解析。
//! - [`wire`]：在标准输入输出上交换的帧编解码。
//! - [`connection`]：连接、请求分发、取消与事件。
//! - [`deploy`]：通过 `ssh` 引导、上传并启动 `zpad-server`。
//! - [`fs`]：连接上的文件、搜索、列表与命令操作。
//! - [`server`]：远端服务进程一侧的请求处理。
//! - [`askpass`]：SSH 口令与主机密钥确认的界面转交。

pub mod askpass;
pub mod connection;
pub mod deploy;
pub mod error;
pub mod fs;
pub mod server;
pub mod target;
pub mod types;
pub mod wire;

pub use connection::Connection;
pub use deploy::{Abort, ConnectError, Deploy, ServerProgram, SshOptions, Stage};
pub use error::RemoteError;
pub use fs::SearchOutcome;
pub use target::Target;
pub use types::{
    DirEntry, EntryKind, ExecRequest, HostInfo, Metadata, OutputSource, SearchHit, SearchRequest,
    WatchEvent,
};
