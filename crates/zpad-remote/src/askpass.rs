//! SSH askpass：`ssh` 需要口令或确认主机密钥时，通过本机套接字转交给界面询问。
//!
//! `ssh` 启动时设置 `SSH_ASKPASS` 为 zpad 可执行文件、`SSH_ASKPASS_REQUIRE=force` 和
//! `ZPAD_ASKPASS_SOCKET=<套接字路径>`；`ssh` 需要输入时以提示文字为参数运行它，辅助进程经
//! 套接字把提示交给本进程，界面给出答复后把结果写回标准输出（确认类问题用退出码表示）。

use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

/// 传给 `ssh` 与辅助进程的环境变量：套接字路径。
pub const SOCKET_ENV: &str = "ZPAD_ASKPASS_SOCKET";
/// 命令行参数：以 askpass 辅助进程方式运行。
pub const ASKPASS_FLAG: &str = "--ssh-askpass";

/// 请求的最大长度（64 KiB）。
const MAX_REQUEST: usize = 64 << 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskpassKind {
    /// 口令或密钥口令：答复作为标准输出交给 `ssh`，界面上不应回显。
    Secret,
    /// 确认主机密钥等是非问题：答复 `yes`/`no`，接受时退出码为 0。
    Confirm,
    /// 用户名等可见输入：答复原样输出，界面上回显。
    Text,
}

impl AskpassKind {
    fn to_u8(self) -> u8 {
        match self {
            Self::Secret => 0,
            Self::Confirm => 1,
            Self::Text => 2,
        }
    }

    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Confirm,
            2 => Self::Text,
            _ => Self::Secret,
        }
    }
}

/// 按 `SSH_ASKPASS_PROMPT` 与提示文字判断问题种类。
///
/// 部分 OpenSSH 版本不设置 `SSH_ASKPASS_PROMPT`（或只对确认类问题设置），所以主机密钥确认
/// 还要根据提示文字识别，用户名提示按可见输入处理。
pub fn classify_prompt(prompt: &str, kind_env: Option<&str>) -> AskpassKind {
    if kind_env == Some("confirm") {
        return AskpassKind::Confirm;
    }
    let lower = prompt.to_lowercase();
    if lower.contains("are you sure you want to continue connecting")
        || lower.contains("(yes/no")
        || lower.contains("yes/no/[fingerprint]")
    {
        return AskpassKind::Confirm;
    }
    if lower.trim_start().starts_with("username for") || lower.contains("user name for") {
        return AskpassKind::Text;
    }
    AskpassKind::Secret
}

/// 界面收到的一次询问；答复经 `reply` 送回等待的 `ssh` 辅助进程。
#[derive(Debug)]
pub struct AskpassPrompt {
    pub kind: AskpassKind,
    pub prompt: String,
    pub reply: SyncSender<AskpassAnswer>,
}

#[derive(Clone, Debug, Default)]
pub struct AskpassAnswer {
    pub accepted: bool,
    pub answer: String,
}

impl AskpassAnswer {
    pub fn accept(answer: impl Into<String>) -> Self {
        Self {
            accepted: true,
            answer: answer.into(),
        }
    }

    pub fn cancel() -> Self {
        Self::default()
    }

    pub fn yes() -> Self {
        Self::accept("")
    }

    pub fn no() -> Self {
        Self::default()
    }
}

/// 一次连接尝试使用的 askpass 套接字服务端。
///
/// 随连接结束丢弃：停止接受、删除套接字文件并等待接受线程退出。
pub struct AskpassHost {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    join: Mutex<Option<thread::JoinHandle<()>>>,
}

impl AskpassHost {
    /// 在 `path` 上监听；每个来自 `ssh` 辅助进程的询问交给 `on_prompt`，其答复经返回的通道送回。
    pub fn bind(
        path: &Path,
        on_prompt: Arc<dyn Fn(AskpassPrompt) + Send + Sync>,
    ) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                // Keep the socket directory private: other local users must
                // not be able to answer SSH prompts on this user's behalf.
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let join = thread::Builder::new()
            .name("zpad-askpass".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(stream) = stream else {
                        continue;
                    };
                    let on_prompt = Arc::clone(&on_prompt);
                    thread::spawn(move || serve_helper(stream, &*on_prompt));
                }
            })?;
        Ok(Self {
            path: path.to_path_buf(),
            stop,
            join: Mutex::new(Some(join)),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for AskpassHost {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // 连接一次唤醒阻塞在 accept 上的线程。
        let _ = UnixStream::connect(&self.path);
        if let Some(join) = self.join.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = join.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

fn serve_helper(mut stream: UnixStream, on_prompt: &dyn Fn(AskpassPrompt)) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let mut prefix = [0u8; 5];
    if stream.read_exact(&mut prefix).is_err() {
        return;
    }
    let kind = AskpassKind::from_u8(prefix[0]);
    let len = u32::from_le_bytes([prefix[1], prefix[2], prefix[3], prefix[4]]) as usize;
    if len > MAX_REQUEST {
        return;
    }
    let mut prompt = vec![0u8; len];
    if stream.read_exact(&mut prompt).is_err() {
        return;
    }
    let prompt = String::from_utf8_lossy(&prompt).into_owned();
    let (reply, receiver) = sync_channel::<AskpassAnswer>(1);
    on_prompt(AskpassPrompt {
        kind,
        prompt,
        reply,
    });
    let answer = receiver.recv_timeout(Duration::from_secs(600)).unwrap_or_default();
    let bytes = answer.answer.as_bytes();
    let mut out = Vec::with_capacity(5 + bytes.len());
    out.push(u8::from(answer.accepted));
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
    let _ = stream.write_all(&out);
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

/// 以 askpass 辅助进程方式运行：`prompt` 是 `ssh` 传入的提示文字，`kind_env` 是
/// `SSH_ASKPASS_PROMPT` 的值。返回进程退出码。
pub fn run_helper(socket: &Path, prompt: &str, kind_env: Option<&str>) -> i32 {
    let kind = classify_prompt(prompt, kind_env);
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return 1;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(600)));
    let bytes = prompt.as_bytes();
    let mut out = Vec::with_capacity(5 + bytes.len());
    out.push(kind.to_u8());
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
    if stream.write_all(&out).is_err() || stream.flush().is_err() {
        return 1;
    }
    let mut prefix = [0u8; 5];
    if stream.read_exact(&mut prefix).is_err() {
        return 1;
    }
    let accepted = prefix[0] != 0;
    let len = u32::from_le_bytes([prefix[1], prefix[2], prefix[3], prefix[4]]) as usize;
    if len > MAX_REQUEST {
        return 1;
    }
    let mut answer = vec![0u8; len];
    if stream.read_exact(&mut answer).is_err() {
        return 1;
    }
    match kind {
        AskpassKind::Confirm => {
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(if accepted { b"yes\n" } else { b"no\n" });
            let _ = stdout.flush();
            if accepted { 0 } else { 1 }
        }
        _ if !accepted => 1,
        AskpassKind::Secret | AskpassKind::Text => {
            let mut stdout = io::stdout().lock();
            if stdout.write_all(&answer).is_err() || stdout.write_all(b"\n").is_err() {
                return 1;
            }
            let _ = stdout.flush();
            0
        }
    }
}

/// 从进程环境读取套接字并运行辅助进程；用于 zpad 主程序在 GUI 初始化之前处理
/// `--ssh-askpass <提示>`。
pub fn helper_from_args(args: &[String]) -> Option<i32> {
    let prompt = args.first().map(String::as_str).unwrap_or("");
    let socket = std::env::var_os(SOCKET_ENV)?;
    let kind = std::env::var("SSH_ASKPASS_PROMPT").ok();
    Some(run_helper(Path::new(&socket), prompt, kind.as_deref()))
}

/// 为启动 `ssh` 的命令设置 askpass 环境。
pub fn configure_command(command: &mut Command, executable: &Path, socket: &Path) {
    command.env("SSH_ASKPASS", executable);
    command.env("SSH_ASKPASS_REQUIRE", "force");
    command.env(SOCKET_ENV, socket);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_classification_matches_openssh_texts() {
        assert_eq!(
            classify_prompt(
                "The authenticity of host 'x' can't be established.\nAre you sure you want to continue connecting (yes/no/[fingerprint])?",
                None
            ),
            AskpassKind::Confirm
        );
        assert_eq!(classify_prompt("user@host's password: ", None), AskpassKind::Secret);
        assert_eq!(classify_prompt("Enter passphrase for key '/k': ", None), AskpassKind::Secret);
        assert_eq!(classify_prompt("Username for 'host': ", None), AskpassKind::Text);
        assert_eq!(classify_prompt("anything", Some("confirm")), AskpassKind::Confirm);
    }

    #[test]
    fn helper_round_trips_through_host() {
        let dir = std::env::temp_dir().join(format!("zpad-askpass-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.sock");
        let host = AskpassHost::bind(
            &path,
            Arc::new(|prompt: AskpassPrompt| {
                assert_eq!(prompt.kind, AskpassKind::Secret);
                assert_eq!(prompt.prompt, "Password: ");
                let _ = prompt.reply.send(AskpassAnswer::accept("s3cret"));
            }),
        )
        .unwrap();
        // 直接在本进程里模拟辅助进程的请求。
        let mut stream = UnixStream::connect(&path).unwrap();
        let mut out = vec![0u8];
        out.extend_from_slice(&10u32.to_le_bytes());
        out.extend_from_slice(b"Password: ");
        stream.write_all(&out).unwrap();
        let mut prefix = [0u8; 5];
        stream.read_exact(&mut prefix).unwrap();
        assert_eq!(prefix[0], 1);
        let len = u32::from_le_bytes([prefix[1], prefix[2], prefix[3], prefix[4]]) as usize;
        let mut answer = vec![0u8; len];
        stream.read_exact(&mut answer).unwrap();
        assert_eq!(answer, b"s3cret");
        drop(host);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
