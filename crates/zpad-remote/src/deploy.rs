//! 部署：在一条 `ssh` 连接上确认远端有与本机一致的服务进程，没有时上传，然后启动它。
//!
//! 连接的子进程先在远端运行一段引导脚本：报告主机的系统和架构，在上传目录中查找对应的服务
//! 进程，缺少时从标准输入接收并保存，最后以服务进程替换自身。此后同一对标准输入输出上就是
//! 请求和应答，不需要第二次登录。
//!
//! 引导脚本经标准输入交给 `sh -s`，交给远端登录 shell 的命令行只有普通的词，脚本本身不受
//! 远端登录 shell（csh、fish 等）对引号解释差异的影响。
//!
//! 服务进程保存在 `<上传目录>/<内容摘要>/zpad-server`：不同版本的程序摘要不同，互不覆盖。
//! 上传中断留下的临时文件在下次连接时清理；旧版本目录仅当其中只有服务程序时删除。

use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::connection::{hello_sync, Connection};
use crate::target::Target;

/// 引导脚本，经标准输入交给远端的 `sh -s` 运行。参数依次是上传目录，以及每个服务进程的
/// 系统、摘要和字节数。输出的每一行以 `zpad:` 开头。
const SCRIPT: &str = concat!(
    "dir=$1; shift; sys=$(uname -s)-$(uname -m); digest=; x=; ",
    "case $sys in MINGW*|MSYS*|CYGWIN*) echo \"zpad:unsupported $sys\"; exit 0 ;; esac; ",
    "echo \"zpad:host $sys\"; ",
    "while [ $# -ge 3 ]; do ",
    "if [ \"$1\" = \"$sys\" ]; then digest=$2; size=$3; fi; shift 3; ",
    "done; ",
    "if [ -z \"$digest\" ]; then echo \"zpad:unsupported $sys\"; exit 0; fi; ",
    "case $dir in ",
    "\"\") if [ -n \"$HOME\" ] && [ \"$HOME\" != \"/\" ] && [ -w \"$HOME\" ]; then dir=$HOME/.zpad-server; else dir=/tmp/.zpad-server-$(id -u); ",
    "mkdir -m 700 \"$dir\" 2>/dev/null; ",
    "if [ -L \"$dir\" ] || [ ! -d \"$dir\" ] || [ ! -O \"$dir\" ] || ! chmod 700 \"$dir\"; then ",
    "echo \"$dir is not a directory of the current user\" >&2; echo \"zpad:failed\"; exit 1; fi; fi ;; ",
    "\"~/\"*) dir=$HOME/${dir#\"~/\"} ;; ",
    "esac; ",
    "bin=$dir/$digest/zpad-server; ",
    "if [ ! -x \"$bin\" ] || [ \"$(wc -c < \"$bin\")\" -ne \"$size\" ]; then ",
    "echo \"zpad:need $sys\"; mask=$(umask); umask 077; ",
    "mkdir -p \"$dir/$digest\" && tmp=$bin.$$ && head -c \"$size\" > \"$tmp\" && ",
    "[ \"$(wc -c < \"$tmp\")\" -eq \"$size\" ] && chmod 700 \"$tmp\" && mv -f \"$tmp\" \"$bin\" || ",
    "{ rm -f \"$tmp\"; echo \"zpad:failed\"; exit 1; }; ",
    "umask \"$mask\"; fi; ",
    "for old in \"$dir\"/*; do name=${old##*/}; rest=$(printf %s \"$name\" | tr -d 0-9a-f); ",
    "[ -n \"$name\" ] && [ -z \"$rest\" ] || continue; ",
    "for tmp in \"$old/zpad-server\".*; do pid=${tmp##*.}; ",
    "case $pid in \"\"|*[!0-9]*) continue ;; esac; ",
    "kill -0 \"$pid\" 2>/dev/null || rm -f \"$tmp\"; ",
    "done; ",
    "[ \"$name\" = \"$digest\" ] && continue; ",
    "[ \"$(ls -A \"$old\" 2>/dev/null)\" = zpad-server ] && rm -f \"$old/zpad-server\"; ",
    "rmdir \"$old\" 2>/dev/null; ",
    "done 2>/dev/null; ",
    "echo \"zpad:ready\"; exec \"$bin\"",
);

const MARKER: &[u8] = b"zpad:";
const PREAMBLE_MAX: usize = 64 << 10;
const MESSAGE_MAX: usize = 8 << 10;
const UPLOAD_CHUNK: usize = 64 << 10;
const CONFIG_TIMEOUT: Duration = Duration::from_secs(5);
const KEEP_ALIVE: &str = "ServerAliveInterval=15";
const KEEP_ALIVE_COUNT: &str = "ServerAliveCountMax=3";
const CONNECT_TIMEOUT: &str = "ConnectTimeout=15";

/// 取出服务进程内容的函数：远端缺少这一版本、要求上传时才调用。
pub type Fetch = Arc<dyn Fn() -> Result<Vec<u8>, String> + Send + Sync>;

/// 一个系统上的服务进程。
#[derive(Clone)]
pub struct ServerProgram {
    /// 系统和架构，写法与远端 `uname -s`、`uname -m` 相连一致，如 `Linux-x86_64`。
    pub system: String,
    /// 内容的摘要（SHA-256 前 16 位小写十六进制），用作远端的目录名。
    pub digest: String,
    /// 程序的字节数。
    pub size: u64,
    pub fetch: Fetch,
}

impl std::fmt::Debug for ServerProgram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerProgram")
            .field("system", &self.system)
            .field("digest", &self.digest)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl ServerProgram {
    /// 本地系统名，与远端 `uname -s-uname -m` 的输出一致。
    pub fn local_system() -> String {
        let system = match std::env::consts::OS {
            "linux" => "Linux",
            "macos" => "Darwin",
            "windows" => "Windows",
            other => other,
        };
        format!("{system}-{}", std::env::consts::ARCH)
    }

    pub fn from_content(system: String, content: Vec<u8>) -> Self {
        let size = content.len() as u64;
        let digest = digest_of(&content);
        let content = Arc::new(content);
        Self {
            system,
            digest,
            size,
            fetch: Arc::new(move || Ok(content.as_ref().clone())),
        }
    }

    /// 从本地文件登记服务程序：此时只流式计算摘要和字节数，内容在远端确实需要上传时再读取，
    /// 这样每次连接不必把几 MB 的程序读入内存。
    pub fn from_file(system: String, path: &std::path::Path) -> Result<Self, String> {
        let mut file = std::fs::File::open(path).map_err(|error| {
            format!("cannot read remote server program {}: {error}", path.display())
        })?;
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        let mut buffer = [0u8; 64 << 10];
        loop {
            let read = file.read(&mut buffer).map_err(|error| {
                format!("cannot read remote server program {}: {error}", path.display())
            })?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            size = size.saturating_add(read as u64);
        }
        if size == 0 {
            return Err(format!("remote server program {} is empty", path.display()));
        }
        let hex: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let digest = hex[..16].to_string();
        let path = path.to_path_buf();
        Ok(Self {
            system,
            digest,
            size,
            fetch: Arc::new(move || {
                std::fs::read(&path).map_err(|error| {
                    format!("cannot read remote server program {}: {error}", path.display())
                })
            }),
        })
    }
}

fn digest_of(bytes: &[u8]) -> String {
    let hash = Sha256::digest(bytes);
    let hex: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
    hex[..16].to_string()
}

fn is_system(name: &str) -> bool {
    let word = |part: &str| {
        !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    name.split_once('-')
        .is_some_and(|(system, machine)| word(system) && word(machine))
}

/// 部署所需的内容。
#[derive(Clone, Debug, Default)]
pub struct Deploy {
    /// 远端上传目录；空表示 `~/.zpad-server`，以 `~/` 开头表示相对远端主目录。
    pub dir: String,
    pub programs: Vec<ServerProgram>,
}

impl Deploy {
    /// 检查上传目录与程序表，返回传给远端 shell 的参数（尚未加单引号）。
    fn words(&self) -> io::Result<Vec<String>> {
        if self.programs.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no remote server program is available",
            ));
        }
        if self
            .dir
            .chars()
            .any(|c| c == '\\' || c == '\'' || c.is_control() || c == '\n' || c == '\r')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "server directory has unsupported characters",
            ));
        }
        let mut words = vec!["sh".to_string(), "-s".to_string(), "--".to_string()];
        // 第一个位置参数是上传目录（`$1`，`$0` 仍是 sh）。
        words.push(if self.dir.is_empty() {
            String::new()
        } else {
            self.dir.clone()
        });
        for program in &self.programs {
            if !is_system(&program.system) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid remote system name",
                ));
            }
            if program.digest.is_empty()
                || program.digest.len() > 32
                || !program.digest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid server digest",
                ));
            }
            words.push(program.system.clone());
            words.push(program.digest.clone());
            words.push(program.size.to_string());
        }
        Ok(words)
    }

    /// 未加 shell 引号的引导命令词（第一个是 `sh`），供本机测试与调试使用。
    pub fn command_words(&self) -> io::Result<Vec<String>> {
        self.words()
    }

    /// 返回运行引导脚本的远端命令词；脚本本体经标准输入送达。
    pub fn remote_words(&self) -> io::Result<Vec<String>> {
        let words = self.words()?;
        // 前三个词是 `sh -s --`；其后第一个位置参数是 `$0`，`$1` 起才是脚本参数。
        let (prefix, rest) = words.split_at(3);
        let mut out: Vec<String> = prefix.to_vec();
        for word in rest {
            out.push(quote_word(word));
        }
        Ok(out)
    }

    /// 经 `ssh` 在 `target` 上运行引导命令的命令。
    pub fn ssh_command(&self, target: &Target, options: SshOptions) -> io::Result<Command> {
        let words = self.remote_words()?;
        let mut command = ssh_command(target, &words, options);
        command.stdin(Stdio::piped());
        command.stdout(Stdio::piped());
        command.stderr(Stdio::piped());
        Ok(command)
    }
}

/// 把 `text` 写成远端 shell 中的一个词：包在单引号内，其中的单引号写成 `'\''`。
fn quote_word(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// `ssh` 的可选行为。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SshOptions {
    /// 不向用户提问（`BatchMode=yes`）。
    pub batch: bool,
    /// 用户配置未设置时补上保活探测。
    pub keep_alive: bool,
    /// 用户配置未设置时补上连接时限。
    pub connect_timeout: bool,
    /// 登录使用的私钥文件（`-i`）。
    pub identity: Option<PathBuf>,
    /// 附加的 ssh 选项或参数（放在主机之前）。
    pub extra_args: Vec<String>,
}

impl SshOptions {
    /// 读取 `ssh -G` 的生效配置，只对用户没有设置的项目补默认值。
    pub fn filling(target: &Target) -> Self {
        let mut command = ssh_program();
        if let Some(port) = target.port() {
            command.arg("-p").arg(port.to_string());
        }
        command.arg("-G").arg(target.host());
        match output_within(&mut command, CONFIG_TIMEOUT) {
            Some(output) => Self::missing(&String::from_utf8_lossy(&output)),
            None => Self::default(),
        }
    }

    fn missing(config: &str) -> Self {
        let value = |name: &str| {
            config.lines().find_map(|line| {
                let (key, value) = line.split_once(' ')?;
                key.eq_ignore_ascii_case(name).then_some(value.trim())
            })
        };
        if config.trim().is_empty() {
            return Self::default();
        }
        Self {
            batch: false,
            keep_alive: value("serveraliveinterval") == Some("0"),
            connect_timeout: matches!(value("connecttimeout"), Some("none" | "0" | "-1")),
            identity: None,
            extra_args: Vec::new(),
        }
    }
}

fn ssh_program() -> Command {
    let program = std::env::var_os("ZPAD_SSH").unwrap_or_else(|| "ssh".into());
    Command::new(program)
}

/// 运行 `command` 并返回标准输出；失败或超时返回 `None`。
fn output_within(command: &mut Command, timeout: Duration) -> Option<Vec<u8>> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut output = Vec::new();
        io::Read::read_to_end(&mut stdout, &mut output).map(|_| output)
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let output = reader.join().ok()?.ok()?;
    status?.success().then_some(output)
}

/// 返回连接 `target` 的 `ssh` 命令：随后追加远端命令的词。
pub fn ssh_command(target: &Target, remote_words: &[String], options: SshOptions) -> Command {
    let mut command = ssh_program();
    command.args(["-T", "-o", "RemoteCommand=none"]);
    if options.batch {
        command.args(["-o", "BatchMode=yes"]);
    }
    if options.keep_alive {
        command.args(["-o", KEEP_ALIVE, "-o", KEEP_ALIVE_COUNT]);
    }
    if options.connect_timeout {
        command.args(["-o", CONNECT_TIMEOUT]);
    }
    if let Some(identity) = options.identity.as_ref() {
        command.arg("-i").arg(identity);
    }
    if let Some(port) = target.port() {
        command.arg("-p").arg(port.to_string());
    }
    command.args(&options.extra_args);
    command.arg(target.host());
    command.args(remote_words);
    command
}

/// 部署进行到的阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// 已登录，正在上传服务程序。
    Uploading,
    /// 服务程序已就绪，正在启动。
    Starting,
}

/// 建立连接失败的原因。
#[derive(Debug)]
pub enum ConnectError {
    /// 远端系统或架构没有对应的服务进程；内容是远端报告的系统名。
    Unsupported(String),
    /// 子进程没有启动服务进程就结束了，内容是错误输出或说明。
    Failed(String),
    /// 没能取出要上传的服务进程。
    Fetch(String),
    /// 无法启动子进程，或交换协议版本失败。
    Io(io::Error),
    /// 调用方中止了连接。
    Aborted,
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(system) => write!(
                f,
                "the remote system {system} is not supported (no zpad-server program available for it)"
            ),
            Self::Failed(message) if message.is_empty() => f.write_str("connection failed"),
            Self::Failed(message) => f.write_str(message),
            Self::Fetch(reason) => write!(f, "cannot get the server program: {reason}"),
            Self::Io(error) => error.fmt(f),
            Self::Aborted => f.write_str("connection aborted"),
        }
    }
}

impl std::error::Error for ConnectError {}

impl From<io::Error> for ConnectError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// 中止正在进行的连接：结束承载它的子进程，[`Connection::deploy`] 随即返回
/// [`ConnectError::Aborted`]。可以在连接开始之前、进行当中或结束之后调用。
#[derive(Clone, Default)]
pub struct Abort(Arc<Mutex<Aborting>>);

impl std::fmt::Debug for Abort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Abort").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Aborting {
    aborted: bool,
    child: Option<Child>,
}

impl Abort {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn abort(&self) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.aborted = true;
        if let Some(mut child) = state.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    pub fn is_aborted(&self) -> bool {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).aborted
    }

    fn register(&self, child: Child) -> Result<(), Child> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.aborted {
            return Err(child);
        }
        state.child = Some(child);
        Ok(())
    }

    fn take(&self) -> Option<Child> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).child.take()
    }

    fn kill_child(&self) {
        if let Some(mut child) = self.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Connection {
    /// 运行 `command`（通常是 [`Deploy::ssh_command`] 的结果），把引导脚本写进它的标准输入，
    /// 按需上传服务进程，并与启动后的服务进程交换协议版本。
    pub fn deploy(
        mut command: Command,
        deploy: &Deploy,
        abort: &Abort,
        progress: &dyn Fn(Stage),
    ) -> Result<Self, ConnectError> {
        if abort.is_aborted() {
            return Err(ConnectError::Aborted);
        }
        // 先校验目录和程序表，避免启动了子进程才发现参数不合法。
        deploy.remote_words().map_err(ConnectError::Io)?;
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(ConnectError::Io)?;
        let Some(stdin) = child.stdin.take() else {
            abort.kill_child();
            return Err(ConnectError::Io(io::Error::other("missing stdin")));
        };
        let Some(stdout) = child.stdout.take() else {
            abort.kill_child();
            return Err(ConnectError::Io(io::Error::other("missing stdout")));
        };
        let Some(stderr) = child.stderr.take() else {
            abort.kill_child();
            return Err(ConnectError::Io(io::Error::other("missing stderr")));
        };
        if let Err(mut child) = abort.register(child) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ConnectError::Aborted);
        }
        let stderr_text = Arc::new(Mutex::new(Vec::new()));
        {
            let stderr_text = Arc::clone(&stderr_text);
            thread::Builder::new()
                .name("zpad-remote-stderr".into())
                .spawn(move || {
                    let mut reader = stderr;
                    let mut buf = [0u8; 1024];
                    loop {
                        match reader.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let mut text =
                                    stderr_text.lock().unwrap_or_else(PoisonError::into_inner);
                                text.extend_from_slice(&buf[..n]);
                                if text.len() > MESSAGE_MAX {
                                    let excess = text.len() - MESSAGE_MAX;
                                    text.drain(..excess);
                                }
                            }
                        }
                    }
                })
                .ok();
        }
        let mut input = BufWriter::new(stdin);
        let mut reader = BufReader::new(stdout);
        if let Err(error) = input
            .write_all(SCRIPT.as_bytes())
            .and_then(|()| input.write_all(b"\n"))
            .and_then(|()| input.flush())
        {
            return Err(fail_io(abort, error, &stderr_text));
        }
        let mut preamble = 0usize;
        let mut line_buf = Vec::new();
        let program_for = |system: &str| -> Option<&ServerProgram> {
            deploy.programs.iter().find(|program| program.system == system)
        };
        loop {
            line_buf.clear();
            let read = match reader.read_until(b'\n', &mut line_buf) {
                Ok(read) => read,
                Err(error) => return Err(fail_io(abort, error, &stderr_text)),
            };
            if abort.is_aborted() {
                return Err(ConnectError::Aborted);
            }
            if read == 0 {
                let message = stderr_message(&stderr_text);
                if message.is_empty() {
                    return Err(ConnectError::Failed("connection closed before the server started".into()));
                }
                return Err(ConnectError::Failed(message));
            }
            let line = trim_line(&line_buf);
            if !line.starts_with(MARKER) {
                preamble += line.len() + 1;
                if preamble > PREAMBLE_MAX {
                    abort.kill_child();
                    return Err(ConnectError::Failed(
                        "the remote host did not run the login script".into(),
                    ));
                }
                continue;
            }
            let text = String::from_utf8_lossy(line);
            if let Some(system) = text.strip_prefix("zpad:host ") {
                let system = system.trim();
                if program_for(system).is_none() && !system.is_empty() {
                    // 等脚本报告 unsupported 并退出；这里先记下也无妨。
                }
            } else if let Some(system) = text.strip_prefix("zpad:need ") {
                let system = system.trim();
                let Some(program) = program_for(system).cloned() else {
                    abort.kill_child();
                    return Err(ConnectError::Unsupported(system.to_string()));
                };
                progress(Stage::Uploading);
                let content = match (program.fetch)() {
                    Ok(content) => content,
                    Err(reason) => {
                        abort.kill_child();
                        return Err(ConnectError::Fetch(reason));
                    }
                };
                if content.len() as u64 != program.size {
                    abort.kill_child();
                    return Err(ConnectError::Fetch(format!(
                        "server program size mismatch: expected {} bytes, got {}",
                        program.size,
                        content.len()
                    )));
                }
                for chunk in content.chunks(UPLOAD_CHUNK) {
                    if abort.is_aborted() {
                        return Err(ConnectError::Aborted);
                    }
                    if let Err(error) = input.write_all(chunk) {
                        return Err(fail_io(abort, error, &stderr_text));
                    }
                }
                if let Err(error) = input.flush() {
                    return Err(fail_io(abort, error, &stderr_text));
                }
            } else if let Some(system) = text.strip_prefix("zpad:unsupported ") {
                let system = system.trim();
                abort.kill_child();
                return Err(ConnectError::Unsupported(system.to_string()));
            } else if text.starts_with("zpad:failed") {
                let message = stderr_message(&stderr_text);
                abort.kill_child();
                return Err(ConnectError::Failed(message));
            } else if text.starts_with("zpad:ready") {
                break;
            }
        }
        progress(Stage::Starting);
        let Some(child) = abort.take() else {
            return Err(ConnectError::Aborted);
        };
        let mut output = input;
        match hello_sync(&mut reader, &mut output) {
            Ok(info) => Ok(Connection::start(
                Box::new(reader),
                Box::new(output),
                info,
                Some(child),
            )),
            Err(error) => {
                let mut child = child;
                let _ = child.kill();
                let _ = child.wait();
                if abort.is_aborted() {
                    return Err(ConnectError::Aborted);
                }
                let stderr = stderr_message(&stderr_text);
                if stderr.is_empty() {
                    Err(ConnectError::Io(error))
                } else {
                    Err(ConnectError::Failed(stderr))
                }
            }
        }
    }
}

fn fail_io(
    abort: &Abort,
    error: io::Error,
    stderr: &Arc<Mutex<Vec<u8>>>,
) -> ConnectError {
    if abort.is_aborted() {
        return ConnectError::Aborted;
    }
    let message = stderr_message(stderr);
    abort.kill_child();
    if message.is_empty() {
        ConnectError::Io(error)
    } else {
        ConnectError::Failed(message)
    }
}

fn stderr_message(stderr: &Arc<Mutex<Vec<u8>>>) -> String {
    // 给读取 stderr 的线程一点时间收完最后几行。
    thread::sleep(Duration::from_millis(30));
    let bytes = stderr.lock().unwrap_or_else(PoisonError::into_inner).clone();
    String::from_utf8_lossy(&bytes).trim().to_string()
}

fn trim_line(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && matches!(bytes[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    &bytes[..end]
}

/// 本地系统对应的可执行文件名（测试与打包使用）。
pub fn server_file_name() -> String {
    if cfg!(windows) {
        "zpad-server.exe".into()
    } else {
        "zpad-server".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deploy_words_quote_paths_and_validate() {
        let deploy = Deploy {
            dir: "~/.zpad server".into(),
            programs: vec![ServerProgram::from_content("Linux-x86_64".into(), b"abc".to_vec())],
        };
        let words = deploy.remote_words().unwrap();
        assert_eq!(&words[..3], &["sh", "-s", "--"]);
        assert_eq!(words[3], "'~/.zpad server'");
        assert_eq!(words[4], "'Linux-x86_64'");
        assert_eq!(words[6], "'3'");

        let bad = Deploy {
            dir: "bad'dir".into(),
            programs: deploy.programs.clone(),
        };
        assert!(bad.remote_words().is_err());
        let empty = Deploy::default();
        assert!(empty.remote_words().is_err());
    }

    #[test]
    fn digest_is_stable() {
        assert_eq!(digest_of(b"abc").len(), 16);
        assert_ne!(digest_of(b"abc"), digest_of(b"abd"));
    }
}
