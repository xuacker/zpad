//! 远程 SSH：连接管理、主机表单、远程目录浏览器与 SSH 交互询问（askpass）。
//!
//! 远端文件路径在应用内用合成 URI `ssh://<target>/<绝对路径>` 表示；[`RemoteLoc`] 负责
//! 解析与构造。连接由后台线程建立并部署 `zpad-server`（见 `zpad_remote`），界面只通过事件
//! 通道接收阶段、询问、连接结果、断开和目录变化通知。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, IntoElement, SharedString, UniformListScrollHandle, WeakEntity, Window,
    div, px, rgba, uniform_list,
};

use zpad_core::settings::RemoteHostConfig;
use zpad_remote::askpass::{AskpassAnswer, AskpassHost, AskpassKind, AskpassPrompt};
use zpad_remote::types::{join_remote_path, normalize_remote_path, parent_remote_path};
use zpad_remote::{Abort, Connection, Deploy, ServerProgram, SshOptions, Stage, Target};
use zpad_theme::Theme;

use crate::{ZPad, clip_text, tasks};

pub const URI_SCHEME: &str = "ssh://";

/// 远端文件或目录的位置。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RemoteLoc {
    pub target: String,
    pub path: String,
}

impl RemoteLoc {
    pub fn new(target: impl Into<String>, path: impl AsRef<str>) -> Self {
        Self {
            target: target.into(),
            path: normalize_remote_path(path.as_ref()),
        }
    }

    pub fn parse_str(text: &str) -> Option<Self> {
        let rest = text.strip_prefix(URI_SCHEME)?;
        let (target, path) = rest.split_once('/')?;
        let target = Target::new(target)?;
        let path = normalize_remote_path(&format!("/{path}"));
        Some(Self {
            target: target.as_str().to_string(),
            path,
        })
    }

    pub fn parse_path(path: &Path) -> Option<Self> {
        Self::parse_str(path.to_str()?)
    }

    pub fn uri_string(&self) -> String {
        format!("{URI_SCHEME}{}{}", self.target, self.path)
    }

    pub fn uri_path(&self) -> PathBuf {
        PathBuf::from(self.uri_string())
    }

    pub fn display(&self) -> String {
        format!("{}:{}", self.target, self.path)
    }

    pub fn join(&self, name: &str) -> Self {
        Self {
            target: self.target.clone(),
            path: join_remote_path(&self.path, name),
        }
    }

    pub fn parent(&self) -> Option<Self> {
        parent_remote_path(&self.path).map(|path| Self {
            target: self.target.clone(),
            path,
        })
    }
}

pub fn is_remote_path(path: &Path) -> bool {
    path.to_str().is_some_and(|text| text.starts_with(URI_SCHEME))
}

/// 远端路径的规范形：绝对路径、无结尾斜杠（根目录除外）。
pub fn normalize_remote(input: &str) -> String {
    normalize_remote_path(input.trim())
}

/// 把用户在路径栏输入的内容解析为远端绝对路径：支持 `~`、`~/…`、绝对路径和相对当前目录。
pub fn resolve_remote_input(home: &str, current: &str, input: &str) -> String {
    let input = input.trim();
    let home = if home.is_empty() { "/" } else { home };
    if input.is_empty() {
        return normalize_remote(current);
    }
    if input == "~" {
        return normalize_remote(home);
    }
    if let Some(rest) = input.strip_prefix("~/") {
        return normalize_remote(&format!("{home}/{rest}"));
    }
    if input.starts_with('/') {
        return normalize_remote(input);
    }
    let base = if current.is_empty() { "/" } else { current };
    normalize_remote(&format!("{base}/{input}"))
}

/// 本地 `~` 展开（用于私钥路径）。
pub fn expand_local_tilde(input: &str) -> PathBuf {
    let input = input.trim();
    if input == "~" || input.starts_with("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            let mut path = PathBuf::from(home);
            if let Some(rest) = input.strip_prefix("~/") {
                path.push(rest);
            }
            return path;
        }
    }
    PathBuf::from(input)
}

/// 把主机表单的 `host` 与 `port` 合并成合法的连接目标。
pub fn resolve_host_target(host: &str, port: Option<u16>) -> Result<Target, String> {
    let host = host.trim();
    if host.is_empty() {
        return Err("Enter a host, for example user@example.com or an ssh config alias".into());
    }
    let parsed = Target::new(host).ok_or_else(|| {
        "Invalid host. Use [user@]host[:port]; wildcards and spaces are not allowed".to_string()
    })?;
    match port {
        Some(port) if port > 0 => Target::with_port(&parsed.host(), Some(port))
            .ok_or_else(|| "Invalid port".to_string()),
        _ => Ok(parsed),
    }
}

#[derive(Clone, Debug)]
pub struct ConnectParams {
    pub target: String,
    pub identity_file: String,
    pub server_dir: String,
    pub label: String,
}

impl ConnectParams {
    fn from_config(config: &RemoteHostConfig) -> Result<Self, String> {
        let target = resolve_host_target(&config.host, config.port)?;
        Ok(Self {
            target: target.as_str().to_string(),
            identity_file: config.identity_file.clone(),
            server_dir: config.server_dir.clone(),
            label: config.label().to_string(),
        })
    }

    fn adhoc(target: &str) -> Result<Self, String> {
        let parsed = Target::new(target).ok_or_else(|| "Invalid host".to_string())?;
        Ok(Self {
            target: parsed.as_str().to_string(),
            identity_file: String::new(),
            server_dir: String::new(),
            label: parsed.as_str().to_string(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectPurpose {
    Browse,
    Reconnect,
}

#[derive(Clone, Debug)]
pub struct RemoteWorkspace {
    pub target: String,
}

pub enum RemoteEvent {
    Stage {
        target: String,
        generation: u64,
        stage: Stage,
    },
    Connected {
        target: String,
        generation: u64,
        result: Result<Arc<Connection>, String>,
    },
    Askpass {
        target: String,
        generation: u64,
        kind: AskpassKind,
        prompt: String,
        reply: SyncSender<AskpassAnswer>,
    },
    Closed {
        target: String,
        generation: u64,
    },
    Watch {
        target: String,
        generation: u64,
        event: zpad_remote::WatchEvent,
    },
}

pub struct PendingAskpass {
    pub kind: AskpassKind,
    pub prompt: String,
    pub reply: SyncSender<AskpassAnswer>,
    pub input: String,
}

#[derive(Clone, Debug)]
pub struct RemoteEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
}

pub struct HostsOverlay {
    pub query: String,
    pub selected: usize,
    pub scroll: UniformListScrollHandle,
    pub error: String,
}

pub struct HostForm {
    pub original_id: Option<String>,
    pub fields: [String; 6],
    pub focus: usize,
    pub cursor: usize,
    pub error: String,
}

pub const HOST_FIELD_LABELS: [&str; 6] = [
    "Name (optional)",
    "Host *",
    "Port",
    "Identity file",
    "Default folder",
    "Server directory",
];

pub const HOST_FIELD_PLACEHOLDERS: [&str; 6] = [
    "Friendly label shown in the host list",
    "user@host, host, or ~/.ssh/config alias",
    "22 (optional)",
    "~/.ssh/id_ed25519 (optional; ssh config/agent still apply)",
    "Folder opened by default, e.g. ~/project",
    "~/.zpad-server (optional)",
];

impl HostForm {
    pub fn new() -> Self {
        Self {
            original_id: None,
            fields: Default::default(),
            focus: 1,
            cursor: 0,
            error: String::new(),
        }
    }

    pub fn from_config(config: &RemoteHostConfig) -> Self {
        let fields = [
            config.name.clone(),
            config.host.clone(),
            config.port.map(|port| port.to_string()).unwrap_or_default(),
            config.identity_file.clone(),
            config.default_dir.clone(),
            config.server_dir.clone(),
        ];
        let cursor = fields[1].len();
        Self {
            original_id: Some(config.id.clone()),
            fields,
            focus: 1,
            cursor,
            error: String::new(),
        }
    }

    fn set_focus(&mut self, index: usize) {
        self.focus = index.min(5);
        self.cursor = self.fields[self.focus].len();
    }

    fn field_mut(&mut self) -> &mut String {
        &mut self.fields[self.focus]
    }

    fn clamp_cursor(&mut self) {
        let mut cursor = self.cursor.min(self.fields[self.focus].len());
        while cursor > 0 && !self.fields[self.focus].is_char_boundary(cursor) {
            cursor -= 1;
        }
        self.cursor = cursor;
    }

    fn insert(&mut self, text: &str) {
        self.clamp_cursor();
        let cursor = self.cursor;
        let focus = self.focus;
        self.fields[focus].insert_str(cursor, text);
        self.cursor = cursor + text.len();
        self.error.clear();
    }

    fn backspace(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        let focus = self.focus;
        let start = self.fields[focus][..self.cursor]
            .char_indices()
            .next_back()
            .map(|(index, _)| index)
            .unwrap_or(0);
        let cursor = self.cursor;
        self.fields[focus].replace_range(start..cursor, "");
        self.cursor = start;
        self.error.clear();
    }

    fn delete(&mut self) {
        self.clamp_cursor();
        let focus = self.focus;
        let cursor = self.cursor;
        let end = self.fields[focus][cursor..]
            .char_indices()
            .nth(1)
            .map(|(index, _)| cursor + index)
            .unwrap_or_else(|| self.fields[focus].len());
        self.fields[focus].replace_range(cursor..end, "");
        self.error.clear();
    }

    fn move_cursor(&mut self, forward: bool) {
        self.clamp_cursor();
        let focus = self.focus;
        if forward {
            let len = self.fields[focus].len();
            if self.cursor < len {
                let cursor = self.cursor;
                self.cursor = self.fields[focus][cursor..]
                    .char_indices()
                    .nth(1)
                    .map(|(index, _)| cursor + index)
                    .unwrap_or(len);
            }
        } else if self.cursor > 0 {
            let cursor = self.cursor;
            self.cursor = self.fields[focus][..cursor]
                .char_indices()
                .next_back()
                .map(|(index, _)| index)
                .unwrap_or(0);
        }
    }

    fn display_value(&self) -> String {
        let value = &self.fields[self.focus];
        let cursor = self.cursor.min(value.len());
        format!("{}|{}", &value[..cursor], &value[cursor..])
    }
}

pub struct BrowseOverlay {
    pub target: String,
    pub label: String,
    pub home: String,
    pub current_dir: String,
    pub input: String,
    pub entries: Vec<RemoteEntry>,
    pub selected: usize,
    pub loading: bool,
    pub connecting: bool,
    pub connected: bool,
    pub error: String,
    pub generation: u64,
    pub scroll: UniformListScrollHandle,
    pub stage: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemotePathPrompt {
    pub doc_id: u64,
    pub value: String,
    pub error: String,
}

pub enum RemoteOverlay {
    Hosts(HostsOverlay),
    Browse(BrowseOverlay),
    EditHost(HostForm),
}

#[derive(Default)]
pub struct RemoteUi {
    pub connections: HashMap<String, Arc<Connection>>,
    /// 连接身份代号；只有与当前代号相符的回调才被接受。
    pub connection_generations: HashMap<String, u64>,
    pub connecting: HashMap<String, String>,
    pub connect_abort: Option<(String, Abort)>,
    pub connect_generation: u64,
    pub connect_params: HashMap<String, ConnectParams>,
    pub overlay: Option<RemoteOverlay>,
    pub askpass: Option<PendingAskpass>,
    pub path_prompt: Option<RemotePathPrompt>,
    pub workspace: Option<RemoteWorkspace>,
    pub watch: Option<(String, u64)>,
    pub events_tx: Option<async_channel::Sender<RemoteEvent>>,
    pub pending_reveal: HashMap<PathBuf, (usize, usize, usize)>,
    pub refresh_scheduled: bool,
    pub reconnect_attempts: HashMap<String, u32>,
}

impl RemoteUi {
    fn connected(&self, target: &str) -> bool {
        self.connections
            .get(target)
            .is_some_and(|connection| !connection.is_closed())
    }
}

/// 扫描可用的 `zpad-server` 程序：环境变量、可执行文件旁、安装目录与数据目录。
pub fn available_server_programs(data_dir: &Path) -> Result<Vec<ServerProgram>, String> {
    let local_system = ServerProgram::local_system();
    let mut candidates: Vec<(String, PathBuf)> = Vec::new();
    if let Some(path) = std::env::var_os("ZPAD_REMOTE_SERVER") {
        candidates.push((local_system.clone(), PathBuf::from(path)));
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(dir) = std::env::var_os("ZPAD_SERVER_DIR") {
        dirs.push(PathBuf::from(dir));
    }
    let exe = std::env::current_exe().ok();
    if let Some(parent) = exe.as_deref().and_then(Path::parent) {
        dirs.push(parent.to_path_buf());
        if let Some(prefix) = parent.parent() {
            dirs.push(prefix.join("lib").join("zpad"));
        }
    }
    dirs.push(data_dir.join("servers"));
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if name == "zpad-server" {
                candidates.push((local_system.clone(), path));
            } else if let Some(system) = name.strip_prefix("zpad-server-") {
                if is_system_name(system) {
                    candidates.push((system.to_string(), path));
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut programs = Vec::new();
    let mut first_error: Option<String> = None;
    for (system, path) in candidates {
        if !seen.insert(system.clone()) {
            continue;
        }
        match ServerProgram::from_file(system.clone(), &path) {
            Ok(program) => {
                if program.size > 0 {
                    programs.push(program);
                }
            }
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
    }
    if programs.is_empty() {
        return Err(first_error.unwrap_or_else(|| {
            format!(
                "the remote server program (zpad-server) for {local_system} was not found. \
                 Build it with `cargo build -p zpad-server` or set ZPAD_REMOTE_SERVER"
            )
        }));
    }
    Ok(programs)
}

fn is_system_name(name: &str) -> bool {
    let word = |part: &str| {
        !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    name.split_once('-')
        .is_some_and(|(system, machine)| word(system) && word(machine))
}

/// 读取本机 `~/.ssh/config` 中显式列出的主机名（不展开 `Include`）。
fn ssh_config_hosts() -> Vec<String> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(PathBuf::from(home).join(".ssh").join("config")) else {
        return Vec::new();
    };
    let mut hosts = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut words = line.split_whitespace();
        let Some(keyword) = words.next() else {
            continue;
        };
        if !keyword.eq_ignore_ascii_case("host") {
            continue;
        }
        for token in words {
            if token.contains(['*', '?', '!']) {
                continue;
            }
            if let Some(target) = Target::new(token) {
                let target = target.as_str().to_string();
                if seen.insert(target.clone()) {
                    hosts.push(target);
                }
            }
        }
    }
    hosts
}

fn next_host_id(hosts: &[RemoteHostConfig]) -> String {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let mut suffix = 0u32;
    loop {
        let candidate = if suffix == 0 {
            format!("host-{stamp:x}")
        } else {
            format!("host-{stamp:x}-{suffix}")
        };
        if !hosts.iter().any(|host| host.id == candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

#[derive(Clone)]
enum HostsRow {
    QuickConnect { target: String },
    Saved { index: usize },
    SshConfig { host: String },
    NewHost,
}

#[derive(Clone)]
enum BrowseRow {
    OpenFolder,
    Parent { path: String },
    Entry { path: String, name: String, is_dir: bool },
}

fn is_path_query(input: &str) -> bool {
    input.starts_with('/') || input.starts_with('~') || input.contains('/')
}

fn browse_filter(overlay: &BrowseOverlay) -> Option<String> {
    let input = overlay.input.trim();
    if input.is_empty() || is_path_query(input) {
        None
    } else {
        Some(input.to_lowercase())
    }
}

fn browse_rows(overlay: &BrowseOverlay) -> Vec<BrowseRow> {
    if let Some(filter) = browse_filter(overlay) {
        return overlay
            .entries
            .iter()
            .filter(|entry| entry.name.to_lowercase().contains(&filter))
            .map(|entry| BrowseRow::Entry {
                path: entry.path.clone(),
                name: entry.name.clone(),
                is_dir: entry.is_dir,
            })
            .collect();
    }
    let mut rows = vec![BrowseRow::OpenFolder];
    if let Some(parent) = parent_remote_path(&overlay.current_dir) {
        rows.push(BrowseRow::Parent { path: parent });
    }
    rows.extend(overlay.entries.iter().map(|entry| BrowseRow::Entry {
        path: entry.path.clone(),
        name: entry.name.clone(),
        is_dir: entry.is_dir,
    }));
    rows
}

fn hosts_rows(hosts: &[RemoteHostConfig], query: &str) -> Vec<HostsRow> {
    let trimmed = query.trim();
    let lowered = trimmed.to_lowercase();
    let matches = |config: &RemoteHostConfig| {
        if lowered.is_empty() {
            return true;
        }
        if config.label().to_lowercase().contains(&lowered)
            || config.host.to_lowercase().contains(&lowered)
            || config.name.to_lowercase().contains(&lowered)
        {
            return true;
        }
        resolve_host_target(&config.host, config.port)
            .map(|target| target.as_str().to_lowercase().contains(&lowered))
            .unwrap_or(false)
    };
    let saved: Vec<(usize, &RemoteHostConfig)> = hosts
        .iter()
        .enumerate()
        .filter(|(_, config)| matches(config))
        .collect();
    let saved_targets: Vec<String> = hosts
        .iter()
        .filter_map(|config| resolve_host_target(&config.host, config.port).ok())
        .map(|target| target.as_str().to_string())
        .collect();
    let mut rows = Vec::new();
    for (index, _) in &saved {
        rows.push(HostsRow::Saved { index: *index });
    }
    if !trimmed.is_empty()
        && let Some(target) = Target::new(trimmed)
        && !saved_targets.iter().any(|saved| saved == target.as_str())
    {
        rows.push(HostsRow::QuickConnect {
            target: target.as_str().to_string(),
        });
    }
    for host in ssh_config_hosts() {
        if !saved_targets.iter().any(|saved| saved == &host)
            && (lowered.is_empty() || host.to_lowercase().contains(&lowered))
        {
            rows.push(HostsRow::SshConfig { host });
        }
    }
    rows.push(HostsRow::NewHost);
    rows
}

impl ZPad {
    fn remote_palette(&self) -> Theme {
        self.palette().clone()
    }

    pub(crate) fn open_remote_workspace(
        &mut self,
        target: String,
        path: String,
        cx: &mut Context<Self>,
    ) {
        crate::remote_ops::open_remote_workspace(self, RemoteLoc::new(target, path), cx);
    }

    pub fn remote_conn(&self, target: &str) -> Option<Arc<Connection>> {
        self.remote
            .connections
            .get(target)
            .filter(|connection| !connection.is_closed())
            .cloned()
    }

    /// 状态栏/侧栏显示的远程标记：优先活动文档的主机，其次是远程工作区。
    pub fn remote_status_badge(&self) -> Option<(String, bool)> {
        // The workspace host is the primary remote context; fall back to the
        // active document's host when no remote workspace is open.
        let target = self
            .remote
            .workspace
            .as_ref()
            .map(|workspace| workspace.target.clone())
            .or_else(|| {
                self.active_doc()
                    .and_then(|doc| doc.remote.as_ref())
                    .map(|loc| loc.target.clone())
            })
            .or_else(|| self.remote.connecting.keys().next().cloned())?;
        let connected = self.remote.connected(&target);
        let connecting = self.remote.connecting.get(&target);
        let label = if let Some(stage) = connecting {
            format!("SSH · {target} · {stage}")
        } else if connected {
            format!("SSH · {target}")
        } else {
            format!("SSH · {target} · offline")
        };
        Some((label, connected || connecting.is_some()))
    }

    pub fn start_remote_events(&mut self, cx: &mut Context<Self>) {
        let (tx, rx) = async_channel::unbounded::<RemoteEvent>();
        self.remote.events_tx = Some(tx);
        cx.spawn(async move |this, cx| {
            tracing::debug!("remote event loop started");
            loop {
                let event = match rx.recv().await {
                    Ok(event) => event,
                    Err(_) => {
                        tracing::warn!("remote event loop ended");
                        break;
                    }
                };
                let _ = this.update(cx, |this, cx| this.handle_remote_event(event, cx));
            }
        })
        .detach();
    }

    pub(crate) fn handle_remote_event(&mut self, event: RemoteEvent, cx: &mut Context<Self>) {
        match &event {
            RemoteEvent::Stage { target, stage, .. } => {
                tracing::debug!(%target, ?stage, "remote connect stage")
            }
            RemoteEvent::Connected {
                target,
                generation,
                result,
            } => tracing::info!(%target, generation, ok = result.is_ok(), "remote connected"),
            RemoteEvent::Askpass { target, .. } => tracing::debug!(%target, "remote askpass"),
            RemoteEvent::Closed { target, .. } => tracing::info!(%target, "remote closed"),
            RemoteEvent::Watch { target, .. } => tracing::trace!(%target, "remote watch event"),
        }
        match event {
            RemoteEvent::Stage {
                target,
                generation,
                stage,
            } => {
                if self.remote.connect_generation != generation
                    || !self.remote.connecting.contains_key(&target)
                {
                    return;
                }
                let label = match stage {
                    Stage::Uploading => "Installing server…",
                    Stage::Starting => "Starting server…",
                };
                self.remote
                    .connecting
                    .insert(target.clone(), label.to_string());
                if let Some(RemoteOverlay::Browse(overlay)) = self.remote.overlay.as_mut()
                    && overlay.target == target
                {
                    overlay.stage = label.to_string();
                }
                cx.notify();
            }
            RemoteEvent::Askpass {
                target,
                generation,
                kind,
                prompt,
                reply,
            } => {
                if self.remote.connect_generation != generation {
                    let _ = reply.send(AskpassAnswer::cancel());
                    return;
                }
                let _ = target;
                self.remote.askpass = Some(PendingAskpass {
                    kind,
                    prompt,
                    reply,
                    input: String::new(),
                });
                cx.notify();
            }
            RemoteEvent::Connected {
                target,
                generation,
                result,
            } => {
                if self.remote.connecting.contains_key(&target) {
                    self.remote.connecting.remove(&target);
                }
                if self
                    .remote
                    .connect_abort
                    .as_ref()
                    .is_some_and(|(abort_target, _)| abort_target == &target)
                {
                    self.remote.connect_abort = None;
                }
                let accepted = self.remote.connect_generation == generation;
                if !accepted {
                    if let Ok(connection) = result {
                        connection.shutdown();
                    }
                    return;
                }
                self.remote.askpass = None;
                match result {
                    Ok(connection) => {
                        let info = connection.host_info().clone();
                        self.remote
                            .connection_generations
                            .insert(target.clone(), generation);
                        self.remote.connections.insert(target.clone(), connection);
                        self.remote.reconnect_attempts.remove(&target);
                        let label = self
                            .remote
                            .connect_params
                            .get(&target)
                            .map(|params| params.label.clone())
                            .unwrap_or_else(|| target.clone());
                        self.status = format!("Connected to {label} ({target})");
                        if let Some(RemoteOverlay::Browse(overlay)) = self.remote.overlay.as_mut()
                            && overlay.target == target
                        {
                            overlay.connecting = false;
                            overlay.connected = true;
                            overlay.loading = false;
                            overlay.home = info.home.clone();
                            overlay.stage.clear();
                            overlay.error.clear();
                            overlay.label = label.clone();
                            let requested = if overlay.current_dir.is_empty() {
                                "~"
                            } else {
                                overlay.current_dir.as_str()
                            };
                            let dir = resolve_remote_input(&info.home, &info.home, requested);
                            overlay.current_dir = dir.clone();
                            self.remote_browse_list(target.clone(), dir, cx);
                        } else if let Some(workspace) = self.remote.workspace.clone()
                            && workspace.target == target
                        {
                            // 自动重连成功：重新加载目录树并监听变化。
                            self.refresh_workspace(cx);
                            self.watch_workspace(cx);
                        }
                    }
                    Err(error) => {
                        let label = self
                            .remote
                            .connect_params
                            .get(&target)
                            .map(|params| params.label.clone())
                            .unwrap_or_else(|| target.clone());
                        self.status = format!("Connection to {label} failed: {error}");
                        if let Some(RemoteOverlay::Browse(overlay)) = self.remote.overlay.as_mut()
                            && overlay.target == target
                        {
                            overlay.connecting = false;
                            overlay.connected = false;
                            overlay.loading = false;
                            overlay.stage.clear();
                            overlay.error = error.clone();
                        }
                        if self
                            .remote
                            .workspace
                            .as_ref()
                            .is_some_and(|workspace| workspace.target == target)
                        {
                            self.status = format!(
                                "Connection to {label} failed: {error} — use Remote: Reconnect"
                            );
                        }
                    }
                }
                cx.notify();
            }
            RemoteEvent::Closed { target, generation } => {
                if self.remote.connection_generations.get(&target) != Some(&generation) {
                    return;
                }
                self.remote.connections.remove(&target);
                self.remote.connection_generations.remove(&target);
                self.remote.watch = None;
                if let Some(RemoteOverlay::Browse(overlay)) = self.remote.overlay.as_mut()
                    && overlay.target == target
                {
                    overlay.connected = false;
                    overlay.connecting = false;
                    overlay.loading = false;
                    overlay.stage.clear();
                    overlay.error =
                        "Connection lost — reconnect from the Remote menu (Esc to close)".into();
                }
                let label = self
                    .remote
                    .connect_params
                    .get(&target)
                    .map(|params| params.label.clone())
                    .unwrap_or_else(|| target.clone());
                if self
                    .remote
                    .workspace
                    .as_ref()
                    .is_some_and(|workspace| workspace.target == target)
                {
                    let attempts = self
                        .remote
                        .reconnect_attempts
                        .entry(target.clone())
                        .or_insert(0);
                    *attempts += 1;
                    if *attempts <= 3 {
                        self.status = format!(
                            "Connection to {label} was lost — reconnecting (attempt {attempts})…"
                        );
                    } else {
                        self.status = format!(
                            "Connection to {label} was lost — use Remote: Connect to reconnect"
                        );
                    }
                    if *attempts <= 3 {
                        let params = self.remote.connect_params.get(&target).cloned();
                        if let Some(params) = params {
                            self.start_remote_connect(
                                params,
                                None,
                                ConnectPurpose::Reconnect,
                                cx,
                            );
                        }
                    }
                } else {
                    self.status = format!("Disconnected from {label}");
                }
                cx.notify();
            }
            RemoteEvent::Watch {
                target,
                generation,
                event,
            } => {
                if self.remote.connection_generations.get(&target) != Some(&generation) {
                    return;
                }
                if self.remote.watch.as_ref().is_some_and(|(watch_target, watch_id)| {
                    watch_target == &target && *watch_id == event.watch_id
                }) {
                    self.handle_remote_watch_event(event, cx);
                }
            }
        }
    }

    fn handle_remote_watch_event(&mut self, event: zpad_remote::WatchEvent, cx: &mut Context<Self>) {
        if self.remote.refresh_scheduled {
            // 合并到已排定的刷新：路径由刷新时的目录读取覆盖。
            return;
        }
        self.remote.refresh_scheduled = true;
        let watch_paths = event.paths;
        let rescan = event.rescan;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(180))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.remote.refresh_scheduled = false;
                if rescan {
                    this.refresh_workspace(cx);
                } else {
                    let mut dirs: Vec<PathBuf> = Vec::new();
                    for path in &watch_paths {
                        let loc = crate::remote_ui::RemoteLoc::new(
                            this.remote
                                .workspace
                                .as_ref()
                                .map(|workspace| workspace.target.clone())
                                .unwrap_or_default(),
                            path.clone(),
                        );
                        if let Some(parent) = loc.parent() {
                            dirs.push(parent.uri_path());
                        }
                    }
                    if !dirs.is_empty() {
                        this.refresh_tree_dirs(dirs, cx);
                    }
                }
                crate::remote_ops::check_remote_external_changes(this, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn open_remote_overlay(&mut self, cx: &mut Context<Self>) {
        if self.remote.events_tx.is_none() {
            self.start_remote_events(cx);
        }
        self.show_settings = false;
        self.show_app_menu = false;
        self.show_recent = false;
        self.context_menu = None;
        self.tab_context = None;
        self.show_command_palette = false;
        self.quick_open = false;
        self.workspace_symbol_open = false;
        self.show_tools = false;
        self.search_open = false;
        self.search_live_generation = self.search_live_generation.wrapping_add(1);
        self.dialog = None;
        match self.remote.overlay.as_mut() {
            Some(RemoteOverlay::Hosts(hosts)) => {
                hosts.scroll = UniformListScrollHandle::new();
            }
            _ => {
                self.remote.overlay = Some(RemoteOverlay::Hosts(HostsOverlay {
                    query: String::new(),
                    selected: 0,
                    scroll: UniformListScrollHandle::new(),
                    error: String::new(),
                }));
            }
        }
        cx.notify();
    }

    pub fn close_remote_overlay(&mut self, cx: &mut Context<Self>) {
        self.remote.overlay = None;
        cx.notify();
    }

    pub fn cancel_remote_connect(&mut self, cx: &mut Context<Self>) {
        if let Some((target, abort)) = self.remote.connect_abort.take() {
            abort.abort();
            self.remote.connecting.remove(&target);
            self.remote.connect_generation = self.remote.connect_generation.wrapping_add(1);
            if let Some(prompt) = self.remote.askpass.take() {
                let _ = prompt.reply.send(AskpassAnswer::cancel());
            }
            if let Some(RemoteOverlay::Browse(overlay)) = self.remote.overlay.as_mut()
                && overlay.target == target
            {
                overlay.connecting = false;
                overlay.loading = false;
                overlay.stage.clear();
                overlay.error = "Connection cancelled".into();
            }
            self.status = format!("Connection to {target} cancelled");
        } else if let Some(RemoteOverlay::Browse(overlay)) = self.remote.overlay.as_mut()
            && overlay.connecting
        {
            overlay.connecting = false;
            overlay.loading = false;
            overlay.stage.clear();
        }
        self.remote.askpass = None;
        cx.notify();
    }

    pub fn disconnect_remote(&mut self, target: &str, cx: &mut Context<Self>) {
        if let Some(connection) = self.remote.connections.remove(target) {
            self.remote.connection_generations.remove(target);
            connection.shutdown();
            self.remote.watch = None;
            self.remote.reconnect_attempts.remove(target);
            if self
                .remote
                .workspace
                .as_ref()
                .is_some_and(|workspace| workspace.target == target)
            {
                self.close_workspace(cx);
            }
            self.status = format!("Disconnected from {target}");
        } else {
            self.status = format!("Not connected to {target}");
        }
        cx.notify();
    }

    pub fn start_remote_connect(
        &mut self,
        params: ConnectParams,
        desired_dir: Option<String>,
        purpose: ConnectPurpose,
        cx: &mut Context<Self>,
    ) {
        if self.remote.events_tx.is_none() {
            self.start_remote_events(cx);
        }
        let target = params.target.clone();
        if self.remote.connected(&target) {
            match purpose {
                ConnectPurpose::Browse => {
                    self.show_browse_overlay(&params, desired_dir, None, cx);
                }
                ConnectPurpose::Reconnect => {}
            }
            return;
        }
        if self.remote.connecting.contains_key(&target) {
            if purpose == ConnectPurpose::Browse {
                let home = self
                    .remote_conn(&target)
                    .map(|connection| connection.host_info().home.clone())
                    .unwrap_or_else(|| "~".into());
                let dir = desired_dir.unwrap_or(home);
                self.show_browse_overlay(&params, Some(dir), None, cx);
            }
            return;
        }
        if let Some(connection) = self.remote.connections.remove(&target) {
            connection.shutdown();
        }
        self.remote
            .connect_params
            .insert(target.clone(), params.clone());
        self.remote.connect_generation = self.remote.connect_generation.wrapping_add(1);
        let generation = self.remote.connect_generation;
        self.remote
            .connecting
            .insert(target.clone(), "Connecting…".into());
        let abort = Abort::new();
        self.remote.connect_abort = Some((target.clone(), abort.clone()));
        if purpose == ConnectPurpose::Browse {
            self.show_browse_overlay(&params, desired_dir, None, cx);
        }
        let Some(tx) = self.remote.events_tx.clone() else {
            self.remote.connecting.remove(&target);
            self.status = "Remote event loop is not running".into();
            cx.notify();
            return;
        };
        let exe = std::env::current_exe().unwrap_or_default();
        let socket_path = self.data_dir.join("run").join(format!(
            "a{}-{:x}.sock",
            std::process::id(),
            generation
        ));
        let data_dir = self.data_dir.clone();
        let worker_params = params.clone();
        let worker_target = target.clone();
        tasks::spawn_with(
            tasks::TaskLane::Blocking,
            tasks::TaskOptions::new(tasks::Priority::High).label("remote-connect"),
            move || {
                tracing::debug!(%worker_target, generation, "remote connect worker start");
                let result = (|| -> Result<Arc<Connection>, String> {
                    let parsed = Target::new(&worker_target)
                        .ok_or_else(|| "Invalid host".to_string())?;
                    let programs = available_server_programs(&data_dir)?;
                    let mut options = SshOptions::filling(&parsed);
                    options.batch = false;
                    options.identity = if worker_params.identity_file.trim().is_empty() {
                        None
                    } else {
                        Some(expand_local_tilde(&worker_params.identity_file))
                    };
                    let deploy = Deploy {
                        dir: worker_params.server_dir.trim().to_string(),
                        programs,
                    };
                    let mut command = deploy
                        .ssh_command(&parsed, options)
                        .map_err(|err| err.to_string())?;
                    let tx_prompt = tx.clone();
                    let prompt_target = worker_target.clone();
                    let on_prompt = Arc::new(move |prompt: AskpassPrompt| {
                        let _ = tx_prompt.send_blocking(RemoteEvent::Askpass {
                            target: prompt_target.clone(),
                            generation,
                            kind: prompt.kind,
                            prompt: prompt.prompt,
                            reply: prompt.reply,
                        });
                    });
                    let askpass_host =
                        AskpassHost::bind(&socket_path, on_prompt).map_err(|err| {
                            format!("cannot create the askpass socket {}: {err}", socket_path.display())
                        })?;
                    zpad_remote::askpass::configure_command(&mut command, &exe, askpass_host.path());
                    let tx_stage = tx.clone();
                    let stage_target = worker_target.clone();
                    let connection = Connection::deploy(command, &deploy, &abort, &move |stage| {
                        let _ = tx_stage.send_blocking(RemoteEvent::Stage {
                            target: stage_target.clone(),
                            generation,
                            stage,
                        });
                    })
                    .map_err(|err| err.to_string())?;
                    tracing::debug!("remote deploy finished");
                    drop(askpass_host);
                    let tx_close = tx.clone();
                    let close_target = worker_target.clone();
                    connection.set_on_close(move || {
                        let _ = tx_close.send_blocking(RemoteEvent::Closed {
                            target: close_target.clone(),
                            generation,
                        });
                    });
                    let tx_watch = tx.clone();
                    let watch_target = worker_target.clone();
                    connection.set_event_handler(move |event| {
                        let _ = tx_watch.send_blocking(RemoteEvent::Watch {
                            target: watch_target.clone(),
                            generation,
                            event,
                        });
                    });
                    Ok(Arc::new(connection))
                })();
                if let Err(error) = &result {
                    tracing::warn!(%worker_target, %error, "remote connect failed");
                }
                let _ = tx.send_blocking(RemoteEvent::Connected {
                    target: worker_target,
                    generation,
                    result,
                });
            },
        );
        cx.notify();
    }

    fn show_browse_overlay(
        &mut self,
        params: &ConnectParams,
        desired_dir: Option<String>,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let (home, current_dir) = if let Some(connection) = self.remote_conn(&params.target) {
            let home = connection.host_info().home.clone();
            let dir = desired_dir
                .as_deref()
                .filter(|dir| !dir.trim().is_empty())
                .map(|dir| resolve_remote_input(&home, &home, dir))
                .unwrap_or_else(|| normalize_remote(&home));
            (home, dir)
        } else {
            let raw = desired_dir.unwrap_or_else(|| "~".into());
            (String::new(), raw)
        };
        let connecting = self.remote.connecting.contains_key(&params.target);
        let connected = self.remote.connected(&params.target);
        let stage = self
            .remote
            .connecting
            .get(&params.target)
            .cloned()
            .unwrap_or_default();
        self.remote.overlay = Some(RemoteOverlay::Browse(BrowseOverlay {
            target: params.target.clone(),
            label: params.label.clone(),
            home,
            current_dir: current_dir.clone(),
            input: String::new(),
            entries: Vec::new(),
            selected: 0,
            loading: connecting || connected,
            connecting,
            connected,
            error: error.unwrap_or_default(),
            generation: 0,
            scroll: UniformListScrollHandle::new(),
            stage,
        }));
        if connected {
            self.remote_browse_list(params.target.clone(), current_dir, cx);
        }
        cx.notify();
    }

    pub fn remote_browse_list(&mut self, target: String, dir: String, cx: &mut Context<Self>) {
        let dir = normalize_remote(&dir);
        let Some(connection) = self.remote_conn(&target) else {
            if let Some(RemoteOverlay::Browse(overlay)) = self.remote.overlay.as_mut()
                && overlay.target == target
            {
                overlay.loading = false;
                overlay.connected = false;
                overlay.error = "Not connected to this host".into();
            }
            cx.notify();
            return;
        };
        let (generation, home) = match self.remote.overlay.as_mut() {
            Some(RemoteOverlay::Browse(overlay)) if overlay.target == target => {
                overlay.generation = overlay.generation.wrapping_add(1);
                overlay.current_dir = dir.clone();
                overlay.input.clear();
                overlay.entries.clear();
                overlay.selected = 0;
                overlay.loading = true;
                overlay.error.clear();
                if overlay.home.is_empty() {
                    overlay.home = connection.host_info().home.clone();
                }
                (overlay.generation, overlay.home.clone())
            }
            _ => return,
        };
        let _ = home;
        let dir_for_worker = dir.clone();
        let rx = tasks::submit_with(
            tasks::TaskLane::Blocking,
            tasks::TaskOptions::new(tasks::Priority::Normal).label("remote-list"),
            move || -> Result<Vec<RemoteEntry>, String> {
                let mut entries: Vec<RemoteEntry> = connection
                    .read_dir(&dir_for_worker)
                    .map_err(|err| err.to_string())?
                    .into_iter()
                    .map(|entry| RemoteEntry {
                        path: join_remote_path(&dir_for_worker, &entry.name),
                        name: entry.name,
                        is_dir: entry.kind == zpad_remote::EntryKind::Dir,
                    })
                    .collect();
                entries.sort_by(|a, b| {
                    b.is_dir
                        .cmp(&a.is_dir)
                        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                });
                Ok(entries)
            },
        );
        cx.spawn(async move |this, cx| {
            let Some(result) = rx.recv().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let Some(RemoteOverlay::Browse(overlay)) = this.remote.overlay.as_mut() else {
                    return;
                };
                if overlay.target != target
                    || overlay.generation != generation
                    || overlay.current_dir != dir
                {
                    return;
                }
                overlay.loading = false;
                match result {
                    Ok(entries) => {
                        overlay.entries = entries;
                        overlay.error.clear();
                        overlay.selected = 0;
                        overlay.scroll = UniformListScrollHandle::new();
                    }
                    Err(error) => {
                        overlay.entries.clear();
                        overlay.error = error;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn remote_browse_navigate(&mut self, dir: String, cx: &mut Context<Self>) {
        let target = match self.remote.overlay.as_ref() {
            Some(RemoteOverlay::Browse(overlay)) => overlay.target.clone(),
            _ => return,
        };
        if self.remote.connected(&target) {
            self.remote_browse_list(target, dir, cx);
        } else if let Some(RemoteOverlay::Browse(overlay)) = self.remote.overlay.as_mut()
            && overlay.target == target
        {
            overlay.current_dir = normalize_remote(&dir);
            overlay.error = "Not connected to this host".into();
        }
        cx.notify();
    }

    pub(crate) fn remote_browse_activate(
        &mut self,
        row_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(RemoteOverlay::Browse(overlay)) = self.remote.overlay.as_ref() else {
            return;
        };
        let target = overlay.target.clone();
        let rows = browse_rows(overlay);
        let Some(row) = rows.get(row_index).cloned() else {
            return;
        };
        match row {
            BrowseRow::OpenFolder => {
                let dir = overlay.current_dir.clone();
                self.remote.overlay = None;
                self.open_remote_workspace(target, dir, cx);
            }
            BrowseRow::Parent { path } => {
                self.remote_browse_navigate(path, cx);
            }
            BrowseRow::Entry {
                path, is_dir, ..
            } => {
                if is_dir {
                    self.remote_browse_navigate(path, cx);
                } else {
                    self.remote.overlay = None;
                    let loc = RemoteLoc::new(target, path);
                    self.open_remote_path_uri(loc, false, window, cx);
                }
            }
        }
        cx.notify();
    }

    pub fn remote_hosts_activate(&mut self, row_index: usize, cx: &mut Context<Self>) {
        let Some(RemoteOverlay::Hosts(hosts)) = self.remote.overlay.as_ref() else {
            return;
        };
        let rows = hosts_rows(&self.settings.remote_hosts, &hosts.query);
        let Some(row) = rows.get(row_index).cloned() else {
            return;
        };
        let configs = self.settings.remote_hosts.clone();
        match row {
            HostsRow::NewHost => {
                self.remote.overlay = Some(RemoteOverlay::EditHost(HostForm::new()));
            }
            HostsRow::Saved { index } => {
                if let Some(config) = configs.get(index) {
                    match ConnectParams::from_config(config) {
                        Ok(params) => {
                            let desired = if config.default_dir.trim().is_empty() {
                                None
                            } else {
                                Some(config.default_dir.clone())
                            };
                            self.start_remote_connect(params, desired, ConnectPurpose::Browse, cx);
                        }
                        Err(error) => {
                            if let Some(RemoteOverlay::Hosts(overlay)) =
                                self.remote.overlay.as_mut()
                            {
                                overlay.error = error;
                            }
                        }
                    }
                }
            }
            HostsRow::QuickConnect { target } => match ConnectParams::adhoc(&target) {
                Ok(params) => {
                    self.start_remote_connect(params, None, ConnectPurpose::Browse, cx);
                }
                Err(error) => {
                    if let Some(RemoteOverlay::Hosts(overlay)) = self.remote.overlay.as_mut() {
                        overlay.error = error;
                    }
                }
            },
            HostsRow::SshConfig { host } => match ConnectParams::adhoc(&host) {
                Ok(params) => {
                    self.start_remote_connect(params, None, ConnectPurpose::Browse, cx);
                }
                Err(error) => {
                    if let Some(RemoteOverlay::Hosts(overlay)) = self.remote.overlay.as_mut() {
                        overlay.error = error;
                    }
                }
            },
        }
        cx.notify();
    }

    pub fn remote_edit_host(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(config) = self.settings.remote_hosts.get(index) {
            self.remote.overlay = Some(RemoteOverlay::EditHost(HostForm::from_config(config)));
        } else {
            self.remote.overlay = Some(RemoteOverlay::EditHost(HostForm::new()));
        }
        cx.notify();
    }

    pub fn remote_delete_host(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.settings.remote_hosts.len() {
            let removed = self.settings.remote_hosts.remove(index);
            self.persist.settings(&self.settings);
            self.status = format!("Removed remote host {}", removed.label());
            if let Some(RemoteOverlay::Hosts(overlay)) = self.remote.overlay.as_mut() {
                overlay.selected = overlay.selected.saturating_sub(1);
                overlay.error.clear();
            }
        }
        cx.notify();
    }

    pub fn remote_save_host_form(&mut self, connect_after: bool, cx: &mut Context<Self>) {
        let Some(RemoteOverlay::EditHost(form)) = self.remote.overlay.as_ref() else {
            return;
        };
        let mut form = HostForm {
            original_id: form.original_id.clone(),
            fields: form.fields.clone(),
            focus: form.focus,
            cursor: form.cursor,
            error: form.error.clone(),
        };
        let host = form.fields[1].trim().to_string();
        let port = if form.fields[2].trim().is_empty() {
            None
        } else {
            match form.fields[2].trim().parse::<u16>() {
                Ok(port) if port > 0 => Some(port),
                _ => {
                    form.error = "Port must be a number between 1 and 65535".into();
                    self.remote.overlay = Some(RemoteOverlay::EditHost(form));
                    cx.notify();
                    return;
                }
            }
        };
        if let Err(error) = resolve_host_target(&host, port) {
            form.error = error;
            self.remote.overlay = Some(RemoteOverlay::EditHost(form));
            cx.notify();
            return;
        }
        let id = form
            .original_id
            .clone()
            .unwrap_or_else(|| next_host_id(&self.settings.remote_hosts));
        let config = RemoteHostConfig {
            id: id.clone(),
            name: form.fields[0].trim().to_string(),
            host,
            port,
            identity_file: form.fields[3].trim().to_string(),
            default_dir: form.fields[4].trim().to_string(),
            server_dir: form.fields[5].trim().to_string(),
        };
        let label = config.label().to_string();
        if let Some(existing) = self
            .settings
            .remote_hosts
            .iter_mut()
            .find(|existing| existing.id == id)
        {
            *existing = config.clone();
        } else {
            self.settings.remote_hosts.push(config.clone());
        }
        self.persist.settings(&self.settings);
        self.status = format!("Saved remote host {label}");
        self.remote.overlay = Some(RemoteOverlay::Hosts(HostsOverlay {
            query: String::new(),
            selected: 0,
            scroll: UniformListScrollHandle::new(),
            error: String::new(),
        }));
        if connect_after {
            match ConnectParams::from_config(&config) {
                Ok(params) => {
                    let desired = if config.default_dir.trim().is_empty() {
                        None
                    } else {
                        Some(config.default_dir.clone())
                    };
                    self.start_remote_connect(params, desired, ConnectPurpose::Browse, cx);
                }
                Err(error) => {
                    if let Some(RemoteOverlay::Hosts(overlay)) = self.remote.overlay.as_mut() {
                        overlay.error = error;
                    }
                }
            }
        }
        cx.notify();
    }

    fn remote_submit_askpass(&mut self, accepted: bool, cx: &mut Context<Self>) {
        let Some(prompt) = self.remote.askpass.take() else {
            return;
        };
        let answer = match prompt.kind {
            AskpassKind::Confirm => {
                if accepted {
                    AskpassAnswer::yes()
                } else {
                    AskpassAnswer::no()
                }
            }
            _ if accepted => AskpassAnswer::accept(prompt.input),
            _ => AskpassAnswer::cancel(),
        };
        let _ = prompt.reply.send(answer);
        cx.notify();
    }

    fn remote_submit_path_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = self.remote.path_prompt.clone() else {
            return;
        };
        let Some(doc_index) = self.doc_index_by_id(prompt.doc_id) else {
            self.remote.path_prompt = None;
            cx.notify();
            return;
        };
        let Some(loc) = self.docs[doc_index].remote.clone() else {
            self.remote.path_prompt = None;
            cx.notify();
            return;
        };
        let raw = prompt.value.trim();
        if raw.is_empty() {
            if let Some(prompt) = self.remote.path_prompt.as_mut() {
                prompt.error = "Enter a remote file path".into();
            }
            cx.notify();
            return;
        }
        let home = self
            .remote_conn(&loc.target)
            .map(|connection| connection.host_info().home.clone())
            .unwrap_or_default();
        let path = resolve_remote_input(&home, &loc.path, raw);
        if path == "/" || raw.trim_end().ends_with('/') {
            if let Some(prompt) = self.remote.path_prompt.as_mut() {
                prompt.error = "Enter a file path, not a folder".into();
            }
            cx.notify();
            return;
        }
        let new_loc = RemoteLoc::new(loc.target.clone(), path);
        self.remote.path_prompt = None;
        crate::remote_ops::save_remote_doc_as(self, doc_index, new_loc, window, cx);
    }

    /// 截获远程遮罩、askpass 与路径提示的按键；打开时吞掉其他快捷键。
    pub(crate) fn remote_ui_key(
        &mut self,
        key: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.remote.askpass.is_some() {
            let kind = self.remote.askpass.as_ref().map(|prompt| prompt.kind);
            match key.key.as_str() {
                "escape" => self.remote_submit_askpass(false, cx),
                "enter" => self.remote_submit_askpass(true, cx),
                "backspace" => {
                    if let Some(prompt) = self.remote.askpass.as_mut() {
                        prompt.input.pop();
                    }
                    cx.notify();
                }
                "y" if kind == Some(AskpassKind::Confirm) => self.remote_submit_askpass(true, cx),
                "n" if kind == Some(AskpassKind::Confirm) => self.remote_submit_askpass(false, cx),
                _ => {
                    if kind != Some(AskpassKind::Confirm)
                        && !key.modifiers.control
                        && !key.modifiers.alt
                        && !key.modifiers.platform
                        && let Some(text) = &key.key_char
                        && !text.chars().any(|ch| ch.is_control())
                        && let Some(prompt) = self.remote.askpass.as_mut()
                    {
                        prompt.input.push_str(text);
                        cx.notify();
                    }
                }
            }
            return true;
        }
        if self.remote.path_prompt.is_some() {
            if key.modifiers.control && key.key == "u" {
                if let Some(prompt) = self.remote.path_prompt.as_mut() {
                    prompt.value.clear();
                    prompt.error.clear();
                }
                cx.notify();
                return true;
            }
            match key.key.as_str() {
                "escape" => {
                    self.remote.path_prompt = None;
                    cx.notify();
                }
                "enter" => self.remote_submit_path_prompt(window, cx),
                "backspace" => {
                    if let Some(prompt) = self.remote.path_prompt.as_mut() {
                        prompt.value.pop();
                        prompt.error.clear();
                    }
                    cx.notify();
                }
                _ => {
                    if !key.modifiers.control
                        && !key.modifiers.alt
                        && !key.modifiers.platform
                        && let Some(text) = &key.key_char
                        && !text.chars().any(|ch| ch.is_control())
                        && let Some(prompt) = self.remote.path_prompt.as_mut()
                    {
                        prompt.value.push_str(text);
                        prompt.error.clear();
                        cx.notify();
                    }
                }
            }
            return true;
        }
        let Some(overlay) = self.remote.overlay.as_mut() else {
            return false;
        };
        match overlay {
            RemoteOverlay::Hosts(hosts) => match key.key.as_str() {
                "escape" => {
                    self.remote.overlay = None;
                    cx.notify();
                }
                "up" => {
                    hosts.selected = hosts.selected.saturating_sub(1);
                    hosts.scroll.scroll_to_item(hosts.selected, gpui::ScrollStrategy::Nearest);
                    cx.notify();
                }
                "down" => {
                    let rows = hosts_rows(&self.settings.remote_hosts, &hosts.query);
                    if hosts.selected + 1 < rows.len() {
                        hosts.selected += 1;
                    }
                    hosts.scroll.scroll_to_item(hosts.selected, gpui::ScrollStrategy::Nearest);
                    cx.notify();
                }
                "enter" => {
                    let selected = hosts.selected;
                    self.remote_hosts_activate(selected, cx);
                }
                "backspace" => {
                    hosts.query.pop();
                    hosts.selected = 0;
                    hosts.error.clear();
                    cx.notify();
                }
                _ if key.modifiers.control && key.key == "n" => {
                    self.remote.overlay = Some(RemoteOverlay::EditHost(HostForm::new()));
                    cx.notify();
                }
                "f2" => {
                    let hosts_borrow = match self.remote.overlay.as_ref() {
                        Some(RemoteOverlay::Hosts(hosts)) => hosts,
                        _ => return true,
                    };
                    let rows = hosts_rows(&self.settings.remote_hosts, &hosts_borrow.query);
                    match rows.get(hosts_borrow.selected) {
                        Some(HostsRow::Saved { index }) => {
                            let index = *index;
                            self.remote_edit_host(index, cx);
                        }
                        _ => {}
                    }
                }
                "delete" => {
                    let hosts_borrow = match self.remote.overlay.as_ref() {
                        Some(RemoteOverlay::Hosts(hosts)) => hosts,
                        _ => return true,
                    };
                    let rows = hosts_rows(&self.settings.remote_hosts, &hosts_borrow.query);
                    match rows.get(hosts_borrow.selected) {
                        Some(HostsRow::Saved { index }) => {
                            let index = *index;
                            self.remote_delete_host(index, cx);
                        }
                        _ => {}
                    }
                }
                _ => {
                    if !key.modifiers.control
                        && !key.modifiers.alt
                        && !key.modifiers.platform
                        && let Some(text) = &key.key_char
                        && !text.chars().any(|ch| ch.is_control())
                        && let Some(RemoteOverlay::Hosts(hosts)) = self.remote.overlay.as_mut()
                    {
                        hosts.query.push_str(text);
                        hosts.selected = 0;
                        hosts.error.clear();
                        cx.notify();
                    } else if key.modifiers.control && key.key == "u" {
                        if let Some(RemoteOverlay::Hosts(hosts)) = self.remote.overlay.as_mut() {
                            hosts.query.clear();
                            hosts.selected = 0;
                            hosts.error.clear();
                        }
                        cx.notify();
                    }
                }
            },
            RemoteOverlay::EditHost(form) => match key.key.as_str() {
                "escape" => {
                    self.remote.overlay = Some(RemoteOverlay::Hosts(HostsOverlay {
                        query: String::new(),
                        selected: 0,
                        scroll: UniformListScrollHandle::new(),
                        error: String::new(),
                    }));
                    cx.notify();
                }
                "enter" => self.remote_save_host_form(key.modifiers.control, cx),
                "tab" | "down" => {
                    let next = (form.focus + 1) % 6;
                    form.set_focus(next);
                    cx.notify();
                }
                "up" | "iso_left_tab" => {
                    let next = (form.focus + 5) % 6;
                    form.set_focus(next);
                    cx.notify();
                }
                "left" => {
                    form.move_cursor(false);
                    cx.notify();
                }
                "right" => {
                    form.move_cursor(true);
                    cx.notify();
                }
                "home" => {
                    form.cursor = 0;
                    cx.notify();
                }
                "end" => {
                    let len = form.fields[form.focus].len();
                    form.cursor = len;
                    cx.notify();
                }
                "backspace" => {
                    form.backspace();
                    cx.notify();
                }
                "delete" => {
                    form.delete();
                    cx.notify();
                }
                _ => {
                    if key.modifiers.control && key.key == "u" {
                        form.field_mut().clear();
                        form.cursor = 0;
                        form.error.clear();
                        cx.notify();
                    } else if !key.modifiers.control
                        && !key.modifiers.alt
                        && !key.modifiers.platform
                        && let Some(text) = &key.key_char
                        && !text.chars().any(|ch| ch.is_control())
                    {
                        form.insert(text);
                        cx.notify();
                    }
                }
            },
            RemoteOverlay::Browse(overlay) => match key.key.as_str() {
                "escape" => {
                    if overlay.connecting {
                        self.cancel_remote_connect(cx);
                    } else {
                        self.remote.overlay = None;
                    }
                    cx.notify();
                }
                "enter" => {
                    let rows = browse_rows(overlay);
                    let input = overlay.input.trim().to_string();
                    if !input.is_empty() && is_path_query(&input) {
                        let home = overlay.home.clone();
                        let current = overlay.current_dir.clone();
                        let dir = resolve_remote_input(&home, &current, &input);
                        self.remote_browse_navigate(dir, cx);
                    } else if input.is_empty() || browse_filter(overlay).is_some() {
                        let selected = overlay.selected;
                        if selected < rows.len() {
                            self.remote_browse_activate(selected, window, cx);
                        }
                    }
                }
                "up" => {
                    let rows = browse_rows(overlay);
                    if overlay.selected > 0 {
                        overlay.selected -= 1;
                    } else if !rows.is_empty() {
                        overlay.selected = 0;
                    }
                    overlay
                        .scroll
                        .scroll_to_item(overlay.selected, gpui::ScrollStrategy::Nearest);
                    cx.notify();
                }
                "down" => {
                    let rows = browse_rows(overlay);
                    if overlay.selected + 1 < rows.len() {
                        overlay.selected += 1;
                    }
                    overlay
                        .scroll
                        .scroll_to_item(overlay.selected, gpui::ScrollStrategy::Nearest);
                    cx.notify();
                }
                "backspace" => {
                    if !overlay.input.is_empty() {
                        overlay.input.pop();
                        overlay.selected = 0;
                        overlay.error.clear();
                    } else {
                        let current = overlay.current_dir.clone();
                        if let Some(parent) = parent_remote_path(&current) {
                            self.remote_browse_navigate(parent, cx);
                        }
                    }
                    cx.notify();
                }
                _ => {
                    if !key.modifiers.control
                        && !key.modifiers.alt
                        && !key.modifiers.platform
                        && let Some(text) = &key.key_char
                        && !text.chars().any(|ch| ch.is_control())
                    {
                        overlay.input.push_str(text);
                        overlay.selected = 0;
                        overlay.error.clear();
                        cx.notify();
                    } else if key.modifiers.control && key.key == "u" {
                        overlay.input.clear();
                        overlay.selected = 0;
                        overlay.error.clear();
                        cx.notify();
                    }
                }
            },
        }
        true
    }

    fn remote_layer_props(&self) -> RemoteLayerProps {
        let overlay = match &self.remote.overlay {
            Some(RemoteOverlay::Hosts(hosts)) => {
                let rows = hosts_rows(&self.settings.remote_hosts, &hosts.query);
                let mut views = Vec::with_capacity(rows.len());
                for row in rows {
                    match row {
                        HostsRow::QuickConnect { target } => views.push(HostRowView {
                            kind: HostRowKind::QuickConnect,
                            saved_index: None,
                            primary: format!("Connect to {target}"),
                            secondary: "One-time connection using your ssh config, agent or key".into(),
                            status: self
                                .remote
                                .connecting
                                .get(&target)
                                .map(|stage| (stage.clone(), true)),
                        }),
                        HostsRow::Saved { index } => {
                            if let Some(config) = self.settings.remote_hosts.get(index) {
                                let target = resolve_host_target(&config.host, config.port)
                                    .map(|target| target.as_str().to_string())
                                    .unwrap_or_else(|_| config.host.clone());
                                let status = if self.remote.connected(&target) {
                                    Some(("Connected".to_string(), true))
                                } else if let Some(stage) = self.remote.connecting.get(&target) {
                                    Some((stage.clone(), true))
                                } else {
                                    None
                                };
                                views.push(HostRowView {
                                    kind: HostRowKind::Saved,
                                    saved_index: Some(index),
                                    primary: config.label().to_string(),
                                    secondary: if config.default_dir.trim().is_empty() {
                                        target
                                    } else {
                                        format!(
                                            "{target} · default: {}",
                                            crate::truncate_path_middle(
                                                config.default_dir.trim(),
                                                36
                                            )
                                        )
                                    },
                                    status,
                                });
                            }
                        }
                        HostsRow::SshConfig { host } => views.push(HostRowView {
                            kind: HostRowKind::SshConfig,
                            saved_index: None,
                            primary: host.clone(),
                            secondary: "~/.ssh/config".into(),
                            status: self
                                .remote
                                .connecting
                                .get(&host)
                                .map(|stage| (stage.clone(), true)),
                        }),
                        HostsRow::NewHost => views.push(HostRowView {
                            kind: HostRowKind::NewHost,
                            saved_index: None,
                            primary: "New host…".into(),
                            secondary: "Save a host with a name, key file and default folder".into(),
                            status: None,
                        }),
                    }
                }
                Some(OverlayProps::Hosts(HostsProps {
                    query: hosts.query.clone(),
                    selected: hosts.selected,
                    rows: views,
                    scroll: hosts.scroll.clone(),
                    error: hosts.error.clone(),
                    connecting: self
                        .remote
                        .connecting
                        .iter()
                        .map(|(target, stage)| format!("{target} — {stage}"))
                        .collect(),
                }))
            }
            Some(RemoteOverlay::Browse(overlay)) => {
                let rows = browse_rows(overlay);
                let views = rows
                    .into_iter()
                    .map(|row| match row {
                        BrowseRow::OpenFolder => BrowseRowView {
                            kind: BrowseRowKind::OpenFolder,
                            label: format!("Open this folder: {}", overlay.current_dir),
                            detail: "Open as the workspace".into(),
                        },
                        BrowseRow::Parent { path } => {
                            let _ = path;
                            BrowseRowView {
                                kind: BrowseRowKind::Parent,
                                label: ".. (parent folder)".into(),
                                detail: "Backspace".into(),
                            }
                        }
                        BrowseRow::Entry { name, is_dir, .. } => BrowseRowView {
                            kind: if is_dir {
                                BrowseRowKind::Dir
                            } else {
                                BrowseRowKind::File
                            },
                            label: name,
                            detail: if is_dir {
                                "Folder".into()
                            } else {
                                String::new()
                            },
                        },
                    })
                    .collect();
                Some(OverlayProps::Browse(BrowseProps {
                    target: overlay.target.clone(),
                    label: overlay.label.clone(),
                    home: overlay.home.clone(),
                    current_dir: overlay.current_dir.clone(),
                    input: overlay.input.clone(),
                    rows: views,
                    selected: overlay.selected,
                    loading: overlay.loading,
                    connecting: overlay.connecting,
                    error: overlay.error.clone(),
                    stage: overlay.stage.clone(),
                    scroll: overlay.scroll.clone(),
                }))
            }
            Some(RemoteOverlay::EditHost(form)) => Some(OverlayProps::EditHost(EditHostProps {
                fields: form.fields.clone(),
                focus: form.focus,
                display: form.display_value(),
                editing: form.original_id.is_some(),
                error: form.error.clone(),
            })),
            None => None,
        };
        let askpass = self.remote.askpass.as_ref().map(|prompt| AskpassProps {
            kind: prompt.kind,
            prompt: prompt.prompt.clone(),
            input: prompt.input.clone(),
        });
        let path_prompt = self.remote.path_prompt.as_ref().map(|prompt| PathPromptProps {
            value: prompt.value.clone(),
            error: prompt.error.clone(),
        });
        RemoteLayerProps {
            overlay,
            askpass,
            path_prompt,
        }
    }

    pub(crate) fn render_remote_layer(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let props = self.remote_layer_props();
        if props.overlay.is_none() && props.askpass.is_none() && props.path_prompt.is_none() {
            return None;
        }
        let theme = self.remote_palette();
        let colors = RemoteColors {
            surface: theme.surface,
            hover: theme.surface_hover,
            border: theme.border,
            text: theme.text,
            muted: theme.muted,
            accent: theme.accent,
            danger: theme.danger,
        };
        let view = cx.entity().downgrade();
        Some(remote_layer_view(props, colors, view, cx).into_any_element())
    }
}

// ---- 渲染视图属性（克隆自状态，供自由函数构建元素树） ----

enum HostRowKind {
    QuickConnect,
    Saved,
    SshConfig,
    NewHost,
}

struct HostRowView {
    kind: HostRowKind,
    saved_index: Option<usize>,
    primary: String,
    secondary: String,
    status: Option<(String, bool)>,
}

struct HostsProps {
    query: String,
    selected: usize,
    rows: Vec<HostRowView>,
    scroll: UniformListScrollHandle,
    error: String,
    connecting: Vec<String>,
}

enum BrowseRowKind {
    OpenFolder,
    Parent,
    Dir,
    File,
}

struct BrowseRowView {
    kind: BrowseRowKind,
    label: String,
    detail: String,
}

struct BrowseProps {
    target: String,
    label: String,
    home: String,
    current_dir: String,
    input: String,
    rows: Vec<BrowseRowView>,
    selected: usize,
    loading: bool,
    connecting: bool,
    error: String,
    stage: String,
    scroll: UniformListScrollHandle,
}

struct EditHostProps {
    fields: [String; 6],
    focus: usize,
    display: String,
    editing: bool,
    error: String,
}

enum OverlayProps {
    Hosts(HostsProps),
    Browse(BrowseProps),
    EditHost(EditHostProps),
}

struct AskpassProps {
    kind: AskpassKind,
    prompt: String,
    input: String,
}

struct PathPromptProps {
    value: String,
    error: String,
}

struct RemoteLayerProps {
    overlay: Option<OverlayProps>,
    askpass: Option<AskpassProps>,
    path_prompt: Option<PathPromptProps>,
}

#[derive(Clone, Copy)]
struct RemoteColors {
    surface: u32,
    hover: u32,
    border: u32,
    text: u32,
    muted: u32,
    accent: u32,
    danger: u32,
}

fn remote_panel(width: f32, colors: RemoteColors) -> gpui::Div {
    div()
        .w(px(width))
        .max_h(px(600.))
        .flex()
        .flex_col()
        .gap(px(10.))
        .p(px(16.))
        .rounded(px(12.))
        .bg(rgba(colors.surface))
        .border(px(1.))
        .border_color(rgba(colors.border))
        .shadow_lg()
}

fn remote_backdrop(child: impl IntoElement) -> impl IntoElement {
    div()
        .absolute()
        .inset(px(0.))
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .bg(rgba(0x00000055))
        .child(child)
}

fn remote_primary_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    colors: RemoteColors,
    cx: &mut Context<ZPad>,
    on_click: impl Fn(&mut ZPad, &mut Context<ZPad>) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .h(px(28.))
        .px(px(12.))
        .flex()
        .items_center()
        .rounded(px(6.))
        .cursor_pointer()
        .bg(rgba(colors.accent))
        .text_color(gpui::white())
        .text_size(px(12.))
        .hover(move |style| style.opacity(0.9))
        .on_click(cx.listener(move |this, _, _window, cx| {
            on_click(this, cx);
            cx.notify();
        }))
        .child(label.into())
}

fn remote_ghost_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    colors: RemoteColors,
    cx: &mut Context<ZPad>,
    on_click: impl Fn(&mut ZPad, &mut Context<ZPad>) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .h(px(28.))
        .px(px(10.))
        .flex()
        .items_center()
        .rounded(px(6.))
        .cursor_pointer()
        .bg(rgba(colors.hover))
        .text_color(rgba(colors.text))
        .text_size(px(12.))
        .hover(move |style| style.bg(rgba(colors.border)))
        .on_click(cx.listener(move |this, _, _window, cx| {
            on_click(this, cx);
            cx.notify();
        }))
        .child(label.into())
}

fn remote_layer_view(
    props: RemoteLayerProps,
    colors: RemoteColors,
    view: WeakEntity<ZPad>,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut layer = div()
        .absolute()
        .inset(px(0.))
        .occlude();
    if let Some(overlay) = props.overlay {
        match overlay {
            OverlayProps::Hosts(hosts) => {
                layer = layer.child(hosts_overlay_view(hosts, colors, view.clone(), cx));
            }
            OverlayProps::Browse(browse) => {
                layer = layer.child(browse_overlay_view(browse, colors, view.clone(), cx));
            }
            OverlayProps::EditHost(form) => {
                layer = layer.child(edit_host_overlay_view(form, colors, cx));
            }
        }
    }
    if let Some(askpass) = props.askpass {
        layer = layer.child(askpass_overlay_view(askpass, colors, cx));
    }
    if let Some(path_prompt) = props.path_prompt {
        layer = layer.child(path_prompt_overlay_view(path_prompt, colors, cx));
    }
    layer
}

fn hosts_overlay_view(
    hosts: HostsProps,
    colors: RemoteColors,
    view: WeakEntity<ZPad>,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let selected = hosts.selected;
    let rows = hosts.rows;
    let row_count = rows.len();
    let list_height = row_count.clamp(1, 8) as f32 * 42.0;
    let view_for_list = view.clone();
    let list = uniform_list(
        "remote-hosts-list",
        row_count,
        move |range, _window, _cx| {
            let mut items = Vec::with_capacity(range.len());
            for index in range {
                let Some(row) = rows.get(index) else {
                    continue;
                };
                let is_selected = index == selected;
                let click_view = view_for_list.clone();
                let primary = row.primary.clone();
                let secondary = row.secondary.clone();
                let status = row.status.clone();
                let kind_marker = match row.kind {
                    HostRowKind::QuickConnect => "↗",
                    HostRowKind::Saved => "▣",
                    HostRowKind::SshConfig => "⚙",
                    HostRowKind::NewHost => "+",
                };
                let saved_index = row.saved_index;
                let mut row_el = div()
                    .id(("remote-host-row", index))
                    .h(px(42.))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(8.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgba(colors.hover)))
                    .when(is_selected, |el| el.bg(rgba(colors.hover)))
                    .on_click(move |_, _window, cx| {
                        let _ = click_view.update(cx, |this, cx| {
                            this.remote_hosts_activate(index, cx);
                        });
                    })
                    .child(
                        div()
                            .w(px(18.))
                            .flex().justify_center()
                            .text_size(px(13.))
                            .text_color(rgba(colors.accent))
                            .child(kind_marker),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(rgba(colors.text))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(clip_text(&primary, 56)),
                            )
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(rgba(colors.muted))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(clip_text(&secondary, 80)),
                            ),
                    );
                if let Some((label, active)) = status {
                    row_el = row_el.child(
                        div()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .text_size(px(10.))
                            .text_color(rgba(if active { colors.accent } else { colors.muted }))
                            .child(clip_text(&label, 24)),
                    );
                }
                if let Some(saved_index) = saved_index {
                    let edit_view = view_for_list.clone();
                    let edit_el = div()
                        .id(("remote-host-edit", index))
                        .px(px(6.))
                        .py(px(3.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .text_size(px(11.))
                        .text_color(rgba(colors.muted))
                        .hover(move |style| style.bg(rgba(colors.border)))
                        .on_click(move |_, _window, cx| {
                            let _ = edit_view.update(cx, |this, cx| {
                                cx.stop_propagation();
                                this.remote_edit_host(saved_index, cx);
                            });
                        })
                        .child("Edit");
                    let delete_view = view_for_list.clone();
                    let delete_el = div()
                        .id(("remote-host-delete", index))
                        .px(px(6.))
                        .py(px(3.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .text_size(px(11.))
                        .text_color(rgba(colors.muted))
                        .hover(move |style| style.bg(rgba(colors.border)))
                        .on_click(move |_, _window, cx| {
                            let _ = delete_view.update(cx, |this, cx| {
                                cx.stop_propagation();
                                this.remote_delete_host(saved_index, cx);
                            });
                        })
                        .child("Remove");
                    row_el = row_el.child(edit_el).child(delete_el);
                }
                items.push(row_el.into_any_element());
            }
            items
        },
    )
    .track_scroll(&hosts.scroll)
    .h(px(list_height));
    let mut panel = remote_panel(620., colors)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(15.))
                        .text_color(rgba(colors.text))
                        .child("Remote SSH"),
                )
                .child(remote_ghost_button(
                    "remote-hosts-close",
                    "×",
                    colors,
                    cx,
                    |this, cx| this.close_remote_overlay(cx),
                )),
        )
        .child(
            div()
                .h(px(34.))
                .px(px(10.))
                .flex()
                .items_center()
                .rounded(px(6.))
                .bg(rgba(colors.border))
                .text_size(px(13.))
                .text_color(rgba(if hosts.query.is_empty() {
                    colors.muted
                } else {
                    colors.text
                }))
                .child(if hosts.query.is_empty() {
                    "Filter hosts, or type user@host[:port]…".to_string()
                } else {
                    format!("{}|", hosts.query)
                }),
        );
    if !hosts.connecting.is_empty() {
        panel = panel.child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .p(px(8.))
                .rounded(px(6.))
                .bg(rgba(colors.hover))
                .text_size(px(11.))
                .text_color(rgba(colors.accent))
                .children(hosts.connecting.iter().map(|line| {
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(line.clone())
                        .child(remote_ghost_button(
                            "remote-cancel-connect",
                            "Cancel",
                            colors,
                            cx,
                            |this, cx| this.cancel_remote_connect(cx),
                        ))
                        .into_any_element()
                })),
        );
    }
    panel = panel.child(
        div()
            .w_full()
            .h(px(list_height))
            .child(list),
    );
    if !hosts.error.is_empty() {
        panel = panel.child(
            div()
                .text_size(px(11.))
                .text_color(rgba(colors.danger))
                .child(hosts.error),
        );
    }
    panel = panel.child(
        div()
            .text_size(px(10.))
            .text_color(rgba(colors.muted))
            .child("Enter: connect · Ctrl+N: new host · F2: edit · Del: remove · Esc: close"),
    );
    remote_backdrop(panel)
}

fn edit_host_overlay_view(
    form: EditHostProps,
    colors: RemoteColors,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut panel = remote_panel(560., colors).child(
        div()
            .text_size(px(15.))
            .text_color(rgba(colors.text))
            .child(if form.editing {
                "Edit SSH host"
            } else {
                "Add SSH host"
            }),
    );
    for (index, label) in HOST_FIELD_LABELS.iter().enumerate() {
        let focused = form.focus == index;
        let value = if focused {
            form.display.clone()
        } else {
            form.fields[index].clone()
        };
        let placeholder = HOST_FIELD_PLACEHOLDERS[index];
        let click_index = index;
        let box_el = div()
            .id(("remote-host-field", index))
            .h(px(30.))
            .px(px(8.))
            .flex()
            .items_center()
            .rounded(px(5.))
            .cursor_pointer()
            .bg(rgba(colors.border))
            .border(px(1.))
            .border_color(rgba(if focused { colors.accent } else { colors.border }))
            .text_size(px(12.))
            .text_color(rgba(if value.is_empty() {
                colors.muted
            } else {
                colors.text
            }))
            .child(if value.is_empty() {
                placeholder.to_string()
            } else {
                value
            })
            .on_click(cx.listener(move |this, _, _window, cx| {
                if let Some(RemoteOverlay::EditHost(form)) = this.remote.overlay.as_mut() {
                    form.set_focus(click_index);
                }
                cx.notify();
            }));
        panel = panel.child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(rgba(colors.muted))
                        .child(*label),
                )
                .child(box_el),
        );
    }
    if !form.error.is_empty() {
        panel = panel.child(
            div()
                .text_size(px(11.))
                .text_color(rgba(colors.danger))
                .child(form.error),
        );
    }
    panel = panel
        .child(
            div()
                .text_size(px(10.))
                .text_color(rgba(colors.muted))
                .child("Tab/↑↓: move between fields · Enter: save · Ctrl+Enter: save and connect · Esc: cancel"),
        )
        .child(
            div()
                .flex()
                .justify_end()
                .gap(px(8.))
                .child(remote_ghost_button(
                    "remote-host-cancel",
                    "Cancel",
                    colors,
                    cx,
                    |this, cx| {
                        this.remote.overlay = Some(RemoteOverlay::Hosts(HostsOverlay {
                            query: String::new(),
                            selected: 0,
                            scroll: UniformListScrollHandle::new(),
                            error: String::new(),
                        }));
                        cx.notify();
                    },
                ))
                .child(remote_ghost_button(
                    "remote-host-save-connect",
                    "Save & Connect",
                    colors,
                    cx,
                    |this, cx| this.remote_save_host_form(true, cx),
                ))
                .child(remote_primary_button(
                    "remote-host-save",
                    "Save",
                    colors,
                    cx,
                    |this, cx| this.remote_save_host_form(false, cx),
                )),
        );
    remote_backdrop(panel)
}

fn browse_overlay_view(
    browse: BrowseProps,
    colors: RemoteColors,
    view: WeakEntity<ZPad>,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let selected = browse.selected;
    let rows = std::rc::Rc::new(browse.rows);
    let row_count = rows.len();
    let list_height = row_count.clamp(1, 10) as f32 * 28.0;
    let view_for_list = view.clone();
    let target_for_list = browse.target.clone();
    let list = uniform_list(
        "remote-browse-list",
        row_count,
        move |range, _window, _cx| {
            let mut items = Vec::with_capacity(range.len());
            for index in range {
                let Some(row) = rows.get(index) else {
                    continue;
                };
                let is_selected = index == selected;
                let click_view = view_for_list.clone();
                let marker = match row.kind {
                    BrowseRowKind::OpenFolder => "✓",
                    BrowseRowKind::Parent => "↑",
                    BrowseRowKind::Dir => "▣",
                    BrowseRowKind::File => "▤",
                };
                let label = row.label.clone();
                let detail = row.detail.clone();
                let _ = &target_for_list;
                items.push(
                    div()
                        .id(("remote-browse-row", index))
                        .h(px(28.))
                        .w_full()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(8.))
                        .rounded(px(5.))
                        .cursor_pointer()
                        .hover(move |style| style.bg(rgba(colors.hover)))
                        .when(is_selected, |el| el.bg(rgba(colors.hover)))
                        .on_click(move |_, window, cx| {
                            let _ = click_view.update(cx, |this, cx| {
                                this.remote_browse_activate(index, window, cx);
                            });
                        })
                        .child(
                            div()
                                .w(px(16.))
                                .flex().justify_center()
                                .text_size(px(11.))
                                .text_color(rgba(colors.accent))
                                .child(marker),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_size(px(12.))
                                .text_color(rgba(if matches!(row.kind, BrowseRowKind::OpenFolder) {
                                    colors.accent
                                } else {
                                    colors.text
                                }))
                                .child(clip_text(&label, 72)),
                        )
                        .when(!detail.is_empty(), |el| {
                            el.child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(rgba(colors.muted))
                                    .child(detail.clone()),
                            )
                        })
                        .into_any_element(),
                );
            }
            items
        },
    )
    .track_scroll(&browse.scroll)
    .h(px(list_height));
    let mut panel = remote_panel(660., colors).child(
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_size(px(15.))
                            .text_color(rgba(colors.text))
                            .child(format!("Remote Files — {}", clip_text(&browse.label, 48))),
                    )
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(rgba(colors.muted))
                            .child(format!("SSH · {}", browse.target)),
                    ),
            )
            .child(remote_ghost_button(
                "remote-browse-close",
                "×",
                colors,
                cx,
                |this, cx| this.close_remote_overlay(cx),
            )),
    );
    let current_dir = browse.current_dir.clone();
    panel = panel.child(
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(rgba(colors.muted))
                    .child("Folder"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(12.))
                    .text_color(rgba(colors.text))
                    .child(crate::truncate_path_middle(&current_dir, 76)),
            ),
    );
    if browse.connecting {
        panel = panel.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .p(px(10.))
                .rounded(px(6.))
                .bg(rgba(colors.hover))
                .text_size(px(12.))
                .text_color(rgba(colors.accent))
                .child(format!(
                    "Connecting to {}… {}",
                    browse.target,
                    if browse.stage.is_empty() {
                        "Connecting…"
                    } else {
                        browse.stage.as_str()
                    }
                ))
                .child(remote_ghost_button(
                    "remote-browse-cancel-connect",
                    "Cancel",
                    colors,
                    cx,
                    |this, cx| this.cancel_remote_connect(cx),
                )),
        );
    }
    panel = panel.child(
        div()
            .h(px(32.))
            .px(px(10.))
            .flex()
            .items_center()
            .rounded(px(6.))
            .bg(rgba(colors.border))
            .text_size(px(12.))
            .text_color(rgba(if browse.input.is_empty() {
                colors.muted
            } else {
                colors.text
            }))
            .child(if browse.input.is_empty() {
                "Type a path (~/project, /srv/app) or filter this folder…".to_string()
            } else {
                format!("{}|", browse.input)
            }),
    );
    if !browse.error.is_empty() {
        panel = panel.child(
            div()
                .text_size(px(11.))
                .text_color(rgba(colors.danger))
                .child(browse.error.clone()),
        );
    }
    if browse.loading {
        panel = panel.child(
            div()
                .p(px(12.))
                .text_size(px(12.))
                .text_color(rgba(colors.muted))
                .child(if browse.connecting {
                    "Waiting for connection…"
                } else {
                    "Reading folder…"
                }),
        );
    } else if row_count == 0 {
        panel = panel.child(
            div()
                .p(px(12.))
                .text_size(px(12.))
                .text_color(rgba(colors.muted))
                .child("No matching entries"),
        );
    } else {
        panel = panel.child(
            div()
                .w_full()
                .h(px(list_height))
                .child(list),
        );
    }
    let home = browse.home.clone();
    let current = browse.current_dir.clone();
    let target = browse.target.clone();
    let current_up = current.clone();
    let current_refresh = current.clone();
    let current_open = current.clone();
    let target_open = target.clone();
    panel = panel
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .flex_wrap()
                .child(remote_ghost_button(
                    "remote-browse-home",
                    "Home",
                    colors,
                    cx,
                    move |this, cx| {
                        let dir = if home.is_empty() {
                            "~".to_string()
                        } else {
                            home.clone()
                        };
                        this.remote_browse_navigate(dir, cx);
                    },
                ))
                .child(remote_ghost_button(
                    "remote-browse-up",
                    "Up",
                    colors,
                    cx,
                    move |this, cx| {
                        if let Some(parent) = parent_remote_path(&current_up) {
                            this.remote_browse_navigate(parent, cx);
                        }
                    },
                ))
                .child(remote_ghost_button(
                    "remote-browse-refresh",
                    "Refresh",
                    colors,
                    cx,
                    move |this, cx| {
                        this.remote_browse_navigate(current_refresh.clone(), cx);
                    },
                ))
                .child(div().flex_1())
                .child(remote_ghost_button(
                    "remote-browse-cancel",
                    "Cancel",
                    colors,
                    cx,
                    |this, cx| this.close_remote_overlay(cx),
                ))
                .child(remote_primary_button(
                    "remote-browse-open",
                    "Open Folder",
                    colors,
                    cx,
                    move |this, cx| {
                        this.remote.overlay = None;
                        this.open_remote_workspace(target_open.clone(), current_open.clone(), cx);
                    },
                )),
        )
        .child(
            div()
                .text_size(px(10.))
                .text_color(rgba(colors.muted))
                .child("Enter: open/enter · Backspace: up · ↑↓: select · Esc: close"),
        );
    remote_backdrop(panel)
}

fn askpass_overlay_view(
    askpass: AskpassProps,
    colors: RemoteColors,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let title = match askpass.kind {
        AskpassKind::Confirm => "Confirm SSH host key",
        AskpassKind::Secret => "SSH authentication",
        AskpassKind::Text => "SSH login",
    };
    let input_display = match askpass.kind {
        AskpassKind::Confirm => String::new(),
        AskpassKind::Secret => format!("{}|", "•".repeat(askpass.input.chars().count())),
        AskpassKind::Text => format!("{}|", askpass.input),
    };
    let mut panel = remote_panel(480., colors)
        .child(
            div()
                .text_size(px(15.))
                .text_color(rgba(colors.text))
                .child(title),
        )
        .child(
            div()
                .id("remote-askpass-prompt")
                .max_h(px(200.))
                .overflow_y_scroll()
                .text_size(px(12.))
                .text_color(rgba(colors.text))
                .child(askpass.prompt.clone()),
        );
    if askpass.kind != AskpassKind::Confirm {
        panel = panel
            .child(
                div()
                    .h(px(32.))
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .rounded(px(6.))
                    .bg(rgba(colors.border))
                    .text_size(px(13.))
                    .text_color(rgba(colors.text))
                    .child(input_display),
            )
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(rgba(colors.muted))
                    .child("Enter: send · Esc: cancel"),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(8.))
                    .child(remote_ghost_button(
                        "remote-askpass-cancel",
                        "Cancel",
                        colors,
                        cx,
                        |this, cx| this.remote_submit_askpass(false, cx),
                    ))
                    .child(remote_primary_button(
                        "remote-askpass-ok",
                        "Authenticate",
                        colors,
                        cx,
                        |this, cx| this.remote_submit_askpass(true, cx),
                    )),
            );
    } else {
        panel = panel
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(rgba(colors.muted))
                    .child("Enter/Y: trust and continue · Esc/N: reject"),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(8.))
                    .child(remote_ghost_button(
                        "remote-askpass-no",
                        "No, reject",
                        colors,
                        cx,
                        |this, cx| this.remote_submit_askpass(false, cx),
                    ))
                    .child(remote_primary_button(
                        "remote-askpass-yes",
                        "Yes, continue",
                        colors,
                        cx,
                        |this, cx| this.remote_submit_askpass(true, cx),
                    )),
            );
    }
    remote_backdrop(panel)
}

fn path_prompt_overlay_view(
    prompt: PathPromptProps,
    colors: RemoteColors,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let panel = remote_panel(520., colors)
        .child(
            div()
                .text_size(px(15.))
                .text_color(rgba(colors.text))
                .child("Save As on remote host"),
        )
        .child(
            div()
                .h(px(32.))
                .px(px(10.))
                .flex()
                .items_center()
                .rounded(px(6.))
                .bg(rgba(colors.border))
                .text_size(px(13.))
                .text_color(rgba(colors.text))
                .child(format!("{}|", prompt.value)),
        )
        .child(
            div()
                .text_size(px(11.))
                .text_color(rgba(if prompt.error.is_empty() {
                    colors.muted
                } else {
                    colors.danger
                }))
                .child(if prompt.error.is_empty() {
                    "Absolute path or ~/… relative to the remote home. Enter to save · Esc to cancel"
                        .to_string()
                } else {
                    prompt.error
                }),
        )
        .child(
            div()
                .flex()
                .justify_end()
                .gap(px(8.))
                .child(remote_ghost_button(
                    "remote-path-prompt-cancel",
                    "Cancel",
                    colors,
                    cx,
                    |this, cx| {
                        this.remote.path_prompt = None;
                        cx.notify();
                    },
                ))
                .child(
                    div()
                        .id("remote-path-prompt-save")
                        .h(px(28.))
                        .px(px(12.))
                        .flex()
                        .items_center()
                        .rounded(px(6.))
                        .cursor_pointer()
                        .bg(rgba(colors.accent))
                        .text_color(gpui::white())
                        .text_size(px(12.))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.remote_submit_path_prompt(window, cx);
                        }))
                        .child("Save"),
                ),
        );
    remote_backdrop(panel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_locations_round_trip_and_resolve() {
        let loc = RemoteLoc::new("test@127.0.0.1:22422", "/srv/app/");
        assert_eq!(loc.path, "/srv/app");
        assert_eq!(loc.uri_string(), "ssh://test@127.0.0.1:22422/srv/app");
        assert_eq!(RemoteLoc::parse_path(&loc.uri_path()).unwrap(), loc);
        assert_eq!(loc.join("main.rs").path, "/srv/app/main.rs");
        assert_eq!(loc.parent().unwrap().path, "/srv");
        assert!(RemoteLoc::parse_str("ssh://[fe80::1]:22/a/b").is_some());
        assert!(RemoteLoc::parse_str("ssh://bad host/a").is_none());
        assert!(is_remote_path(&loc.uri_path()));
        assert!(!is_remote_path(Path::new("/local/path")));
        assert_eq!(
            resolve_remote_input("/home/test", "/srv", "~/project"),
            "/home/test/project"
        );
        assert_eq!(resolve_remote_input("/home/test", "/srv", "../etc"), "/etc");
        assert_eq!(resolve_remote_input("/home/test", "/srv", "sub"), "/srv/sub");
        assert_eq!(resolve_remote_input("/home/test", "/srv", "/var/log"), "/var/log");
    }

    #[test]
    fn host_target_and_form_helpers() {
        let target = resolve_host_target("test@127.0.0.1", Some(22422)).unwrap();
        assert_eq!(target.as_str(), "test@127.0.0.1:22422");
        assert!(resolve_host_target("", None).is_err());
        assert!(resolve_host_target("bad host", None).is_err());
        let config = RemoteHostConfig {
            id: "h1".into(),
            name: "Dev".into(),
            host: "test@127.0.0.1".into(),
            port: Some(2222),
            ..Default::default()
        };
        let params = ConnectParams::from_config(&config).unwrap();
        assert_eq!(params.target, "test@127.0.0.1:2222");
        assert_eq!(params.label, "Dev");

        let mut form = HostForm::from_config(&config);
        assert_eq!(form.fields[0], "Dev");
        assert_eq!(form.fields[1], "test@127.0.0.1");
        assert_eq!(form.fields[2], "2222");
        form.set_focus(0);
        form.insert("X");
        assert_eq!(form.fields[0], "DevX");
        form.backspace();
        assert_eq!(form.fields[0], "Dev");
    }
}
