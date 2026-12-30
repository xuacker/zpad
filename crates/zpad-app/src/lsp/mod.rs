//! Language Server Protocol runtime and ZPad integration.
//!
//! The client crate (`zpad-lsp`, adapted from Winc) runs each language
//! server in the background. This module owns server discovery and process
//! lifecycle, document synchronization, diagnostics and the shared bridge
//! that `providers.rs` exposes to gpui-monaco.

mod providers;

pub use providers::register_providers;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gpui::{Context, SharedString};
use gpui_monaco::providers::MarkdownString;
use gpui_monaco::text::PointUtf16;
use zpad_core::settings::{LspServerConfig, Settings};
use zpad_lsp::{
    Capabilities, Client, Diagnostic, DocumentChanges, Event, Failure, InteractiveRequest,
    InteractiveResponse, Launch, Position, ProgressToken, ProgressValue, Range as LspRange,
    Request, RequestError, RequestId, Response, SyncKind, TextEdit as LspTextEdit,
};

use crate::{PromptKind, ZPad};

/// Default timeout for editor features such as hover and completion.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Rename, formatting and server command operations may walk a workspace.
const WORKSPACE_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Keep the tail of protocol logs for the server log panel.
const LOG_LINES: usize = 500;
/// Bound the completion item bridge cache.
const COMPLETION_CACHE_LIMIT: usize = 1024;
/// Bound the code action bridge cache.
const ACTION_CACHE_LIMIT: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LspServerState {
    Starting,
    Ready,
    Failed,
}

impl LspServerState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Starting => "Starting…",
            Self::Ready => "Ready",
            Self::Failed => "Could not start",
        }
    }
}

#[derive(Clone, Debug)]
pub struct LspServerSummary {
    pub id: u64,
    pub name: String,
    pub language: String,
    pub root: PathBuf,
    pub command_line: String,
    pub state: LspServerState,
    pub error: Option<String>,
    pub progress: Vec<String>,
    pub open_docs: usize,
}

impl LspSnapshot {
    /// Compact label for the status bar so the status message keeps room.
    pub fn bar_label(&self) -> String {
        if !self.active {
            return "LSP Off".into();
        }
        if self.errors > 0 || self.warnings > 0 {
            if self.errors > 0 && self.warnings > 0 {
                return format!("LSP · {}E {}W", self.errors, self.warnings);
            }
            if self.errors > 0 {
                return format!(
                    "LSP · {} error{}",
                    self.errors,
                    if self.errors == 1 { "" } else { "s" }
                );
            }
            return format!(
                "LSP · {} warning{}",
                self.warnings,
                if self.warnings == 1 { "" } else { "s" }
            );
        }
        if let Some(server) = self.servers.first() {
            return match server.state {
                LspServerState::Starting => "LSP · Starting…".into(),
                LspServerState::Ready => "LSP · Ready".into(),
                LspServerState::Failed => "LSP · Failed".into(),
            };
        }
        if self.doc_error.is_some() {
            "LSP · Unavailable".into()
        } else if self.servers.is_empty() {
            "LSP · No server".into()
        } else {
            "LSP · Idle".into()
        }
    }
}

#[derive(Clone, Debug)]
pub struct LspProblem {
    pub path: Option<PathBuf>,
    pub line: u32,
    pub column: u32,
    pub severity: u8,
    pub message: String,
    pub source: Option<String>,
    pub code: Option<String>,
    pub server: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LspPanelTab {
    Servers,
    Problems,
    Log,
}

#[derive(Clone, Debug)]
pub enum LspChoiceKind {
    Auto,
    Disabled,
    Command(String),
}

#[derive(Clone, Debug)]
pub struct LspPlanPreview {
    pub title: String,
    pub detail: String,
    pub installed: Option<bool>,
    pub server_name: Option<String>,
}

pub fn preview_plan(
    settings: &Settings,
    language: &str,
    path: Option<&Path>,
    workspace: Option<&Path>,
) -> LspPlanPreview {
    let language = normalize_language(language);
    match plan_for(
        settings,
        &language,
        path.unwrap_or(Path::new("")),
        workspace,
    ) {
        LspPlan::Disabled => LspPlanPreview {
            title: "Disabled".into(),
            detail: "Language servers are disabled for this language.".into(),
            installed: None,
            server_name: None,
        },
        LspPlan::Unavailable(message) => {
            let server_name = selected_server_name(settings, &language);
            LspPlanPreview {
                title: "Unavailable".into(),
                detail: message,
                installed: Some(false),
                server_name,
            }
        }
        LspPlan::Servers(specs) => {
            let Some(spec) = specs.first() else {
                return LspPlanPreview {
                    title: "Unavailable".into(),
                    detail: "No language server configured.".into(),
                    installed: Some(false),
                    server_name: None,
                };
            };
            LspPlanPreview {
                title: spec.display_name.clone(),
                detail: format!("{} · {}", spec.command_line, spec.program_path.display()),
                installed: Some(true),
                server_name: Some(spec.name.clone()),
            }
        }
    }
}

pub fn selected_server_name(settings: &Settings, language: &str) -> Option<String> {
    let language = normalize_language(language);
    if let Some(commands) = settings.lsp_commands.get(&language) {
        let first = commands.first()?;
        if let Some(server) = zpad_lsp::server_with_command(&language, first) {
            return Some(server.name.to_string());
        }
        let words = zpad_core::formatter::parse_command_line(first).ok()?;
        let program = words.first()?;
        return Some(
            Path::new(program)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| program.clone()),
        );
    }
    let mut first_auto = None;
    for server in zpad_lsp::auto_servers(&language) {
        first_auto.get_or_insert_with(|| server.name.to_string());
        let env: Vec<(String, String)> =
            config_for(settings, server.name).env.into_iter().collect();
        if find_program(server.name, &env).is_some() {
            return Some(server.name.to_string());
        }
    }
    first_auto
}

pub fn server_program_available(settings: &Settings, server_name: &str) -> bool {
    let env: Vec<(String, String)> = config_for(settings, server_name).env.into_iter().collect();
    find_program(server_name, &env).is_some()
}

#[derive(Clone, Debug)]
pub struct LspSnapshot {
    pub active: bool,
    pub label: String,
    pub detail: String,
    pub errors: usize,
    pub warnings: usize,
    pub servers: Vec<LspServerSummary>,
    pub doc_error: Option<String>,
}

#[derive(Clone, Default)]
pub struct LspConfig {
    pub inlay_hints: bool,
    pub initialize_timeout: u64,
    pub commands: BTreeMap<String, Vec<String>>,
    pub servers: BTreeMap<String, LspServerConfig>,
}

impl LspConfig {
    fn from_settings(settings: &Settings) -> Self {
        Self {
            inlay_hints: settings.lsp_inlay_hints,
            initialize_timeout: settings.lsp_initialize_timeout,
            commands: settings.lsp_commands.clone(),
            servers: settings.lsp_servers.clone(),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ServerKey {
    root: PathBuf,
    program: PathBuf,
    args: Vec<String>,
    env: Vec<(String, String)>,
    init: Option<String>,
}

struct ServerInstance {
    id: u64,
    name: String,
    command_line: String,
    language: String,
    root: PathBuf,
    settings_json: Option<String>,
    key: ServerKey,
    client: Option<Client>,
    caps: Option<Capabilities>,
    state: LspServerState,
    error: Option<String>,
    progress: Vec<(ProgressToken, String, Option<u32>)>,
    documents: HashSet<u64>,
}

impl ServerInstance {
    fn is_ready(&self) -> bool {
        self.state == LspServerState::Ready && self.caps.is_some()
    }
}

#[derive(Clone)]
struct DocLink {
    server_id: u64,
    version: i32,
    opened: bool,
    result_id: Option<String>,
}

struct LspDocument {
    id: u64,
    path: PathBuf,
    uri: String,
    language: String,
    language_id: String,
    revision: u64,
    links: Vec<DocLink>,
    error: Option<String>,
    diagnostics: HashMap<u64, Vec<Diagnostic>>,
    pulled: HashMap<u64, Vec<Diagnostic>>,
}

struct Waiter {
    sender: async_channel::Sender<LspResponse>,
    doc_id: u64,
    uri: String,
    revision: u64,
}

pub struct LspResponse {
    pub server_id: u64,
    pub result: Result<Response, RequestError>,
}

#[derive(Clone, Debug)]
struct LogLine {
    server: String,
    message: String,
    show: bool,
}

struct LspCore {
    active: bool,
    config: LspConfig,
    servers: HashMap<u64, ServerInstance>,
    next_server: u64,
    docs: HashMap<u64, LspDocument>,
    by_path: HashMap<PathBuf, u64>,
    by_uri: HashMap<String, u64>,
    waiters: HashMap<(u64, RequestId), Waiter>,
    completion_items: HashMap<u64, (u64, zpad_lsp::CompletionItem)>,
    next_completion_key: u64,
    code_actions: HashMap<u64, (u64, zpad_lsp::CodeAction)>,
    next_action_key: u64,
    logs: Vec<LogLine>,
}

impl LspCore {
    fn new() -> Self {
        Self {
            active: false,
            config: LspConfig::default(),
            servers: HashMap::new(),
            next_server: 1,
            docs: HashMap::new(),
            by_path: HashMap::new(),
            by_uri: HashMap::new(),
            waiters: HashMap::new(),
            completion_items: HashMap::new(),
            next_completion_key: 1,
            code_actions: HashMap::new(),
            next_action_key: 1,
            logs: Vec::new(),
        }
    }

    fn log(&mut self, server: impl Into<String>, message: impl Into<String>, show: bool) {
        let server = server.into();
        let message = message.into();
        self.logs.push(LogLine {
            server,
            message,
            show,
        });
        if self.logs.len() > LOG_LINES {
            let excess = self.logs.len() - LOG_LINES;
            self.logs.drain(..excess);
        }
    }

    fn doc_for_resource(&self, resource: &str) -> Option<&LspDocument> {
        let path = crate::navigation::path_from_uri(resource)?;
        let id = self.by_path.get(&path)?;
        self.docs.get(id)
    }

    fn doc_for_uri(&self, uri: &str) -> Option<&LspDocument> {
        if let Some(id) = self.by_uri.get(uri) {
            return self.docs.get(id);
        }
        let path = zpad_lsp::file_path(uri).or_else(|| crate::navigation::path_from_uri(uri))?;
        let id = self.by_path.get(&path)?;
        self.docs.get(id)
    }

    fn request_supported(caps: &Capabilities, request: &Request) -> bool {
        match request {
            Request::Hover(_) => caps.hover,
            Request::Definition(_) => caps.definition,
            Request::Navigate(kind, _) => kind.supported(caps),
            Request::References { .. } => caps.references,
            Request::Completion { .. } => caps.completion.is_some(),
            Request::Resolve(_) => caps
                .completion
                .as_ref()
                .is_some_and(|completion| completion.resolve),
            Request::Interactive(request) => match request {
                InteractiveRequest::Format(format) => {
                    if format.range.is_some() {
                        caps.interactive.range_formatting
                    } else {
                        caps.interactive.formatting
                    }
                }
                InteractiveRequest::Symbols => caps.interactive.symbols,
                InteractiveRequest::PrepareRename(_) | InteractiveRequest::Rename { .. } => {
                    caps.interactive.rename
                }
                InteractiveRequest::Highlights(_) => caps.interactive.highlights,
                InteractiveRequest::Actions { .. } => caps.interactive.code_actions,
                InteractiveRequest::ResolveAction(_) => {
                    caps.interactive.code_actions && caps.interactive.resolve_action
                }
                InteractiveRequest::Execute(_) => caps.interactive.execute_command,
                InteractiveRequest::Signature(_) => caps.interactive.signature.is_some(),
                InteractiveRequest::SemanticFull(_) => caps
                    .interactive
                    .semantic
                    .as_ref()
                    .is_some_and(|semantic| semantic.full),
                InteractiveRequest::SemanticRange(_) => caps
                    .interactive
                    .semantic
                    .as_ref()
                    .is_some_and(|semantic| semantic.range),
                InteractiveRequest::InlayHints(_) => caps.interactive.inlay_hints.is_some(),
                InteractiveRequest::ResolveInlay(_) => caps.interactive.inlay_hints == Some(true),
                InteractiveRequest::Diagnostics(_) => caps.interactive.diagnostic.is_some(),
                InteractiveRequest::PrepareTypeHierarchy(_)
                | InteractiveRequest::TypeHierarchySupertypes(_) => caps.interactive.type_hierarchy,
                InteractiveRequest::SwitchSourceHeader => false,
                InteractiveRequest::Tsserver(_) => false,
            },
        }
    }
}

/// Shared handle used by ZPad and gpui-monaco providers.
#[derive(Clone)]
pub struct LspHandle {
    inner: Rc<RefCell<LspCore>>,
    wake: async_channel::Sender<()>,
}

pub struct LspInit {
    pub handle: LspHandle,
    pub wake_rx: async_channel::Receiver<()>,
}

impl LspHandle {
    pub fn new() -> LspInit {
        let (wake, wake_rx) = async_channel::unbounded();
        LspInit {
            handle: LspHandle {
                inner: Rc::new(RefCell::new(LspCore::new())),
                wake,
            },
            wake_rx,
        }
    }

    pub fn is_active(&self) -> bool {
        self.inner.borrow().active
    }

    pub fn set_active(&self, active: bool) {
        self.inner.borrow_mut().active = active;
    }

    pub fn set_config(&self, settings: &Settings) {
        self.inner.borrow_mut().config = LspConfig::from_settings(settings);
    }

    pub fn inlay_hints_enabled(&self) -> bool {
        self.inner.borrow().config.inlay_hints
    }

    pub fn serves_with(&self, resource: &str, check: impl Fn(&Capabilities) -> bool) -> bool {
        let core = self.inner.borrow();
        let Some(doc) = core.doc_for_resource(resource) else {
            return false;
        };
        doc.links.iter().any(|link| {
            core.servers
                .get(&link.server_id)
                .is_some_and(|server| server.is_ready() && server.caps.as_ref().is_some_and(&check))
        })
    }

    pub(crate) fn request(
        &self,
        resource: &str,
        request: Request,
        timeout: Duration,
    ) -> Option<async_channel::Receiver<LspResponse>> {
        let path = crate::navigation::path_from_uri(resource)?;
        let mut core = self.inner.borrow_mut();
        let doc_id = *core.by_path.get(&path)?;
        let (uri, revision, links) = {
            let doc = core.docs.get(&doc_id)?;
            (
                doc.uri.clone(),
                doc.revision,
                doc.links
                    .iter()
                    .map(|link| link.server_id)
                    .collect::<Vec<_>>(),
            )
        };
        let server_id = links.into_iter().find(|server_id| {
            core.servers.get(server_id).is_some_and(|server| {
                server.is_ready()
                    && server
                        .caps
                        .as_ref()
                        .is_some_and(|caps| LspCore::request_supported(caps, &request))
            })
        })?;
        let (tx, rx) = async_channel::bounded(1);
        let id = {
            let server = core.servers.get_mut(&server_id)?;
            let client = server.client.as_mut()?;
            client.request(uri.clone(), revision, request, timeout)?
        };
        core.waiters.insert(
            (server_id, id),
            Waiter {
                sender: tx,
                doc_id,
                uri,
                revision,
            },
        );
        Some(rx)
    }

    pub fn server_name(&self, server_id: u64) -> Option<String> {
        self.inner
            .borrow()
            .servers
            .get(&server_id)
            .map(|server| server.name.clone())
    }

    pub fn store_completion_item(&self, server_id: u64, item: zpad_lsp::CompletionItem) -> u64 {
        let mut core = self.inner.borrow_mut();
        if core.completion_items.len() >= COMPLETION_CACHE_LIMIT {
            core.completion_items.clear();
        }
        let key = core.next_completion_key;
        core.next_completion_key = core.next_completion_key.wrapping_add(1).max(1);
        core.completion_items.insert(key, (server_id, item));
        key
    }

    pub fn completion_item(&self, key: u64) -> Option<(u64, zpad_lsp::CompletionItem)> {
        self.inner.borrow().completion_items.get(&key).cloned()
    }

    pub fn store_code_action(&self, server_id: u64, action: zpad_lsp::CodeAction) -> u64 {
        let mut core = self.inner.borrow_mut();
        if core.code_actions.len() >= ACTION_CACHE_LIMIT {
            core.code_actions.clear();
        }
        let key = core.next_action_key;
        core.next_action_key = core.next_action_key.wrapping_add(1).max(1);
        core.code_actions.insert(key, (server_id, action));
        key
    }

    pub fn code_action(&self, key: u64) -> Option<zpad_lsp::CodeAction> {
        self.inner
            .borrow()
            .code_actions
            .get(&key)
            .map(|(_, action)| action.clone())
    }

    pub fn code_action_server(&self, key: u64) -> Option<u64> {
        self.inner
            .borrow()
            .code_actions
            .get(&key)
            .map(|(server_id, _)| *server_id)
    }

    pub fn update_code_action(&self, key: u64, action: zpad_lsp::CodeAction) {
        let mut core = self.inner.borrow_mut();
        let Some(server_id) = core.code_actions.get(&key).map(|(server_id, _)| *server_id) else {
            return;
        };
        core.code_actions.insert(key, (server_id, action));
    }

    pub fn is_open_doc_path(&self, path: &Path) -> bool {
        self.inner.borrow().by_path.contains_key(path)
    }

    pub fn request_on_server(
        &self,
        server_id: u64,
        request: Request,
        timeout: Duration,
    ) -> Option<async_channel::Receiver<LspResponse>> {
        let mut core = self.inner.borrow_mut();
        let (tx, rx) = async_channel::bounded(1);
        let id = {
            let server = core.servers.get_mut(&server_id)?;
            if !server.is_ready() {
                return None;
            }
            let caps = server.caps.as_ref()?;
            if !LspCore::request_supported(caps, &request) {
                return None;
            }
            let client = server.client.as_mut()?;
            client.request(String::new(), 0, request, timeout)?
        };
        core.waiters.insert(
            (server_id, id),
            Waiter {
                sender: tx,
                doc_id: 0,
                uri: String::new(),
                revision: 0,
            },
        );
        Some(rx)
    }

    pub(crate) fn request_pull_diagnostics(
        &self,
        doc_id: u64,
    ) -> Option<async_channel::Receiver<LspResponse>> {
        let mut core = self.inner.borrow_mut();
        let (uri, revision, server_id, query) = {
            let doc = core.docs.get(&doc_id)?;
            let mut found = None;
            for link in &doc.links {
                let Some(server) = core.servers.get(&link.server_id) else {
                    continue;
                };
                if !server.is_ready() {
                    continue;
                }
                let Some(caps) = &server.caps else {
                    continue;
                };
                let Some(options) = &caps.interactive.diagnostic else {
                    continue;
                };
                found = Some((
                    link.server_id,
                    zpad_lsp::DiagnosticQuery {
                        identifier: options.identifier.clone(),
                        previous: link.result_id.clone(),
                    },
                ));
                break;
            }
            let (server_id, query) = found?;
            (doc.uri.clone(), doc.revision, server_id, query)
        };
        let (tx, rx) = async_channel::bounded(1);
        let id = {
            let server = core.servers.get_mut(&server_id)?;
            let client = server.client.as_mut()?;
            client.request(
                uri.clone(),
                revision,
                Request::Interactive(InteractiveRequest::Diagnostics(query)),
                WORKSPACE_REQUEST_TIMEOUT,
            )?
        };
        core.waiters.insert(
            (server_id, id),
            Waiter {
                sender: tx,
                doc_id,
                uri,
                revision,
            },
        );
        Some(rx)
    }

    pub fn execute_code_action_command(&self, arguments: &[serde_json::Value]) {
        let Some(value) = arguments.first() else {
            return;
        };
        let Some(server_id) = value.get("server_id").and_then(|value| value.as_u64()) else {
            return;
        };
        let Some(key) = value.get("action").and_then(|value| value.as_u64()) else {
            return;
        };
        let mut core = self.inner.borrow_mut();
        let Some((owner_server, action)) = core.code_actions.get(&key).cloned() else {
            return;
        };
        if owner_server != server_id {
            return;
        }
        let Some(command) = action.command else {
            return;
        };
        let Some(server) = core.servers.get_mut(&server_id) else {
            return;
        };
        if !server.is_ready() {
            return;
        }
        let Some(client) = server.client.as_mut() else {
            return;
        };
        let request = Request::Interactive(InteractiveRequest::Execute(command));
        let Some(id) = client.request(String::new(), 0, request, WORKSPACE_REQUEST_TIMEOUT) else {
            return;
        };
        let (tx, _rx) = async_channel::bounded(1);
        core.waiters.insert(
            (server_id, id),
            Waiter {
                sender: tx,
                doc_id: 0,
                uri: String::new(),
                revision: 0,
            },
        );
    }

    pub fn server_semantic_legend(&self, server_id: u64) -> Option<(Vec<String>, Vec<String>)> {
        let core = self.inner.borrow();
        let server = core.servers.get(&server_id)?;
        let semantic = server.caps.as_ref()?.interactive.semantic.as_ref()?;
        Some((semantic.types.clone(), semantic.modifiers.clone()))
    }

    pub fn completion_triggers(&self) -> Vec<char> {
        let core = self.inner.borrow();
        let mut chars = Vec::new();
        for server in core.servers.values() {
            let Some(caps) = &server.caps else { continue };
            let Some(completion) = &caps.completion else {
                continue;
            };
            for trigger in &completion.trigger_characters {
                if let Some(ch) = trigger.chars().next() {
                    if !chars.contains(&ch) {
                        chars.push(ch);
                    }
                }
            }
        }
        chars
    }

    pub fn signature_triggers(&self) -> (Vec<char>, Vec<char>) {
        let core = self.inner.borrow();
        let mut triggers = Vec::new();
        let mut retriggers = Vec::new();
        for server in core.servers.values() {
            let Some(caps) = &server.caps else { continue };
            let Some(sig) = &caps.interactive.signature else {
                continue;
            };
            for trigger in &sig.triggers {
                if let Some(ch) = trigger.chars().next()
                    && !triggers.contains(&ch)
                {
                    triggers.push(ch);
                }
            }
            for trigger in &sig.retriggers {
                if let Some(ch) = trigger.chars().next()
                    && !retriggers.contains(&ch)
                {
                    retriggers.push(ch);
                }
            }
        }
        (triggers, retriggers)
    }

    pub fn snapshot(&self, resource: Option<&str>) -> LspSnapshot {
        let core = self.inner.borrow();
        let mut servers: Vec<LspServerSummary> = core
            .servers
            .values()
            .map(|server| LspServerSummary {
                id: server.id,
                name: server.name.clone(),
                language: server.language.clone(),
                root: server.root.clone(),
                command_line: server.command_line.clone(),
                state: server.state,
                error: server.error.clone(),
                progress: server
                    .progress
                    .iter()
                    .map(|(_, title, percentage)| match percentage {
                        Some(percent) => format!("{title} {percent}%"),
                        None => title.clone(),
                    })
                    .collect(),
                open_docs: server.documents.len(),
            })
            .collect();
        servers.sort_by_key(|server| server.id);

        let doc = resource.and_then(|resource| core.doc_for_resource(resource));
        let doc_error = doc.and_then(|doc| doc.error.clone());
        let mut errors = 0usize;
        let mut warnings = 0usize;
        let mut doc_server: Option<&ServerInstance> = None;
        if let Some(doc) = doc {
            for items in doc.diagnostics.values().chain(doc.pulled.values()) {
                count_items(items, &mut errors, &mut warnings);
            }
            for link in &doc.links {
                if let Some(server) = core.servers.get(&link.server_id) {
                    if doc_server.is_none() || server.is_ready() {
                        doc_server = Some(server);
                    }
                    if server.is_ready() {
                        doc_server = Some(server);
                        break;
                    }
                }
            }
        } else {
            for doc in core.docs.values() {
                for items in doc.diagnostics.values().chain(doc.pulled.values()) {
                    count_items(items, &mut errors, &mut warnings);
                }
            }
        }

        let (label, detail) = if !core.active {
            (
                "LSP Off".to_string(),
                "Language servers are off. Use the toolbar LSP button or Ctrl+Shift+P → LSP: Toggle Language Servers.".to_string(),
            )
        } else if let Some(server) = doc_server {
            let mut label = format!("{} · {}", server.name, server.state.label());
            let detail = if let Some(error) = &server.error {
                format!("{}\n{}", server.command_line, error)
            } else {
                format!("{}\nRoot: {}", server.command_line, server.root.display())
            };
            if let Some((_, title, percent)) = server.progress.first() {
                let progress = match percent {
                    Some(percent) => format!("{title} {percent}%"),
                    None => title.clone(),
                };
                label = format!("{} · {progress}", server.name);
            }
            (label, detail)
        } else if let Some(error) = &doc_error {
            ("LSP · Unavailable".to_string(), error.clone())
        } else if servers.is_empty() {
            (
                "LSP · No server".to_string(),
                "No language server is running. Open a supported file or configure a server in Settings.".to_string(),
            )
        } else {
            let mut label = "LSP · Idle".to_string();
            let mut detail = String::new();
            for server in &servers {
                if !detail.is_empty() {
                    detail.push('\n');
                }
                detail.push_str(&format!("{} · {}", server.name, server.state.label()));
            }
            if let Some(server) = servers.first() {
                label = format!("{} · {}", server.name, server.state.label());
            }
            (label, detail)
        };
        finish_snapshot(
            core.active,
            &label,
            &detail,
            errors,
            warnings,
            servers,
            doc_error,
        )
    }

    pub fn problems(&self) -> Vec<LspProblem> {
        let core = self.inner.borrow();
        let mut problems = Vec::new();
        for doc in core.docs.values() {
            for (server_id, items) in &doc.diagnostics {
                let server = core
                    .servers
                    .get(server_id)
                    .map(|server| server.name.clone())
                    .unwrap_or_else(|| "Language server".into());
                for item in items {
                    problems.push(problem_of(doc, &server, item));
                }
            }
            for (server_id, items) in &doc.pulled {
                let server = core
                    .servers
                    .get(server_id)
                    .map(|server| server.name.clone())
                    .unwrap_or_else(|| "Language server".into());
                for item in items {
                    problems.push(problem_of(doc, &server, item));
                }
            }
        }
        problems.sort_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then(a.line.cmp(&b.line))
                .then(a.column.cmp(&b.column))
                .then(a.message.cmp(&b.message))
        });
        problems
    }

    pub fn log_text(&self) -> String {
        let core = self.inner.borrow();
        let mut out = String::new();
        for line in &core.logs {
            if line.show {
                out.push_str("[message] ");
            }
            out.push_str(&line.server);
            out.push_str(": ");
            out.push_str(&line.message);
            out.push('\n');
        }
        for server in core.servers.values() {
            if let Some(client) = &server.client {
                let stderr = client.stderr();
                let stderr = stderr.trim();
                if !stderr.is_empty() {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&format!("--- {} stderr ---\n", server.name));
                    out.push_str(stderr);
                    out.push('\n');
                }
            }
        }
        out
    }
}

fn finish_snapshot(
    active: bool,
    label: &str,
    detail: &str,
    errors: usize,
    warnings: usize,
    servers: Vec<LspServerSummary>,
    doc_error: Option<String>,
) -> LspSnapshot {
    let mut label = label.to_string();
    if errors > 0 || warnings > 0 {
        let mut parts = Vec::new();
        if errors > 0 {
            parts.push(format!(
                "{errors} error{}",
                if errors == 1 { "" } else { "s" }
            ));
        }
        if warnings > 0 {
            parts.push(format!(
                "{warnings} warning{}",
                if warnings == 1 { "" } else { "s" }
            ));
        }
        label = format!("{label} · {}", parts.join(", "));
    }
    LspSnapshot {
        active,
        label,
        detail: detail.to_string(),
        errors,
        warnings,
        servers,
        doc_error,
    }
}

fn count_items(items: &[Diagnostic], errors: &mut usize, warnings: &mut usize) {
    for item in items {
        match item.severity {
            Some(zpad_lsp::Severity::Error) => *errors += 1,
            Some(zpad_lsp::Severity::Warning) => *warnings += 1,
            _ => {}
        }
    }
}

fn problem_of(doc: &LspDocument, server: &str, item: &Diagnostic) -> LspProblem {
    LspProblem {
        path: Some(doc.path.clone()),
        line: item.range.start.line as u32,
        column: item.range.start.character as u32,
        severity: match item.severity {
            Some(zpad_lsp::Severity::Error) => 0,
            Some(zpad_lsp::Severity::Warning) => 1,
            Some(zpad_lsp::Severity::Information) => 2,
            _ => 3,
        },
        message: item.message.clone(),
        source: item.source.clone(),
        code: item.code.clone(),
        server: server.to_string(),
    }
}

pub(crate) fn point(position: Position) -> PointUtf16 {
    PointUtf16::new(position.line as u32, position.character as u32)
}

pub(crate) fn range(range: LspRange) -> std::ops::Range<PointUtf16> {
    point(range.start)..point(range.end)
}

pub(crate) fn markup(markup: zpad_lsp::Markup) -> MarkdownString {
    match markup.kind {
        zpad_lsp::MarkupKind::PlainText => MarkdownString::from_plain_text(&markup.value),
        zpad_lsp::MarkupKind::Markdown => MarkdownString::new(markup.value),
        zpad_lsp::MarkupKind::Code(language) => {
            MarkdownString::new(format!("```{language}\n{}\n```", markup.value))
        }
    }
}

fn marker_of(item: &Diagnostic) -> gpui_monaco::Marker {
    use gpui_monaco::{Marker, MarkerSeverity, MarkerTag};
    let mut tags = Vec::new();
    if item.tags.unnecessary {
        tags.push(MarkerTag::Unnecessary);
    }
    if item.tags.deprecated {
        tags.push(MarkerTag::Deprecated);
    }
    Marker {
        severity: match item.severity {
            Some(zpad_lsp::Severity::Error) => MarkerSeverity::Error,
            Some(zpad_lsp::Severity::Warning) => MarkerSeverity::Warning,
            Some(zpad_lsp::Severity::Information) => MarkerSeverity::Info,
            Some(zpad_lsp::Severity::Hint) => MarkerSeverity::Hint,
            None => MarkerSeverity::Error,
        },
        message: SharedString::from(item.message.clone()),
        range: range(item.range),
        source: item.source.clone().map(SharedString::from),
        code: item.code.clone().map(SharedString::from),
        code_target: None,
        tags,
        related_information: Vec::new(),
    }
}

fn markers_for_server(doc: &LspDocument, server_id: u64) -> Vec<gpui_monaco::Marker> {
    let mut markers: Vec<gpui_monaco::Marker> = doc
        .diagnostics
        .get(&server_id)
        .into_iter()
        .flatten()
        .map(marker_of)
        .collect();
    if let Some(items) = doc.pulled.get(&server_id) {
        markers.extend(items.iter().map(marker_of));
    }
    markers
}

fn marker_owner(server_id: u64) -> String {
    format!("zpad-lsp-{server_id}")
}

#[derive(Clone)]
struct LaunchSpec {
    name: String,
    display_name: String,
    program_path: PathBuf,
    args: Vec<String>,
    env: Vec<(String, String)>,
    init_options: Option<String>,
    settings_json: Option<String>,
    command_line: String,
    language: String,
}

enum LspPlan {
    Disabled,
    Unavailable(String),
    Servers(Vec<LaunchSpec>),
}

fn normalize_language(language: &str) -> String {
    match language.trim().to_ascii_lowercase().as_str() {
        "tsx" => "typescriptreact".into(),
        "jsx" => "javascriptreact".into(),
        other => other.to_string(),
    }
}

fn home_dirs() -> Vec<PathBuf> {
    let mut homes = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        homes.push(home.clone());
        if let Ok(real) = home.canonicalize()
            && real != home
        {
            homes.push(real);
        }
    }
    homes
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn expand_tilde(program: &str) -> String {
    if let Some(rest) = program.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(rest)
                .to_string_lossy()
                .into_owned();
        }
    }
    program.to_string()
}

fn find_program(program: &str, env: &[(String, String)]) -> Option<PathBuf> {
    let program = expand_tilde(program.trim());
    if program.is_empty() {
        return None;
    }
    let path = Path::new(&program);
    if path.is_absolute() || path.components().count() > 1 {
        return is_executable(path).then(|| path.to_path_buf());
    }
    let env_path = env
        .iter()
        .find(|(key, _)| key == "PATH")
        .map(|(_, value)| value.clone());
    let path_var = env_path
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"))?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(&program);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn serialized_value(value: &Option<serde_json::Value>) -> Option<String> {
    value.as_ref().map(|value| value.to_string())
}

fn config_for(settings: &Settings, key: &str) -> LspServerConfig {
    settings.lsp_servers.get(key).cloned().unwrap_or_default()
}

fn spec_from_builtin(
    settings: &Settings,
    server: &'static zpad_lsp::Server,
    language: &str,
    program_path: PathBuf,
) -> LaunchSpec {
    let config = config_for(settings, server.name);
    let env: Vec<(String, String)> = config.env.into_iter().collect();
    LaunchSpec {
        name: server.name.to_string(),
        display_name: server.name.to_string(),
        program_path,
        args: server.args.iter().map(|arg| (*arg).to_string()).collect(),
        env,
        init_options: serialized_value(&config.initialization_options),
        settings_json: serialized_value(&config.settings),
        command_line: server.command_line(),
        language: language.to_string(),
    }
}

fn plan_for(settings: &Settings, language: &str, path: &Path, workspace: Option<&Path>) -> LspPlan {
    let language = normalize_language(language);
    let commands = settings.lsp_commands.get(&language);
    if let Some(commands) = commands {
        if commands.is_empty() {
            return LspPlan::Disabled;
        }
        let mut specs = Vec::new();
        let mut failures = Vec::new();
        for line in commands {
            let parsed = zpad_core::formatter::parse_command_line(line);
            let Ok(words) = parsed else {
                failures.push(format!("{line}: invalid command line"));
                continue;
            };
            let Some((program, args)) = words.split_first() else {
                failures.push(format!("{line}: empty command"));
                continue;
            };
            let builtin = zpad_lsp::server_with_command(&language, line);
            let config_key = builtin
                .map(|server| server.name.to_string())
                .unwrap_or_else(|| {
                    Path::new(program)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| program.clone())
                });
            let config = config_for(settings, &config_key);
            let env: Vec<(String, String)> = config.env.clone().into_iter().collect();
            let Some(program_path) = find_program(program, &env) else {
                failures.push(format!("{program} was not found in PATH"));
                continue;
            };
            let display_name = builtin
                .map(|server| server.name.to_string())
                .unwrap_or_else(|| {
                    Path::new(program)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| program.clone())
                });
            specs.push(LaunchSpec {
                name: config_key,
                display_name,
                program_path,
                args: args.to_vec(),
                env,
                init_options: serialized_value(&config.initialization_options),
                settings_json: serialized_value(&config.settings),
                command_line: line.clone(),
                language: language.clone(),
            });
        }
        if !specs.is_empty() {
            return LspPlan::Servers(specs);
        }
        return LspPlan::Unavailable(format!(
            "No configured language server for {language} could be started ({}).",
            failures.join("; ")
        ));
    }

    let mut tried = Vec::new();
    for server in zpad_lsp::auto_servers(&language) {
        tried.push(server.name);
        let env: Vec<(String, String)> =
            config_for(settings, server.name).env.into_iter().collect();
        if let Some(program_path) = find_program(server.name, &env) {
            return LspPlan::Servers(vec![spec_from_builtin(
                settings,
                server,
                &language,
                program_path,
            )]);
        }
    }
    let hint = zpad_lsp::servers_for(&language)
        .next()
        .map(|server| server.install_hint)
        .unwrap_or("");
    let message = if tried.is_empty() {
        format!("No language server is available for {language}.")
    } else if hint.is_empty() {
        format!(
            "No language server installed for {language} (tried: {}).",
            tried.join(", ")
        )
    } else {
        format!(
            "No language server installed for {language} (tried: {}). {hint}",
            tried.join(", ")
        )
    };
    let _ = path;
    let _ = workspace;
    LspPlan::Unavailable(message)
}

impl ZPad {
    pub(crate) fn start_lsp_runtime(&mut self, cx: &mut Context<Self>) {
        self.lsp.set_config(&self.settings);
        self.lsp.set_active(self.settings.lsp_enabled);
        if let Some(rx) = self.lsp_wake_rx.take() {
            cx.spawn(async move |this, cx| {
                while rx.recv().await.is_ok() {
                    let _ = this.update(cx, |this, cx| this.pump_lsp(cx));
                }
            })
            .detach();
        }
    }

    pub(crate) fn lsp_toggle_active(&mut self, cx: &mut Context<Self>) {
        let active = !self.lsp.is_active();
        self.lsp_set_active(active, cx);
    }

    pub(crate) fn lsp_set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.lsp.is_active() == active {
            return;
        }
        self.lsp.set_config(&self.settings);
        self.lsp.set_active(active);
        if active {
            self.status = "Language servers enabled".into();
            self.lsp_probe_all(cx);
        } else {
            self.lsp_shutdown_servers(cx);
            self.status = "Language servers disabled".into();
        }
        cx.notify();
    }

    pub(crate) fn lsp_settings_changed(&mut self, cx: &mut Context<Self>) {
        let old = self.lsp.inner.borrow().config.clone();
        let new = LspConfig::from_settings(&self.settings);
        let restart_needed = old.initialize_timeout != new.initialize_timeout
            || old.commands != new.commands
            || old
                .servers
                .iter()
                .any(|(name, config)| new.servers.get(name) != Some(config))
            || new
                .servers
                .iter()
                .any(|(name, config)| old.servers.get(name) != Some(config));
        let settings_only = old.inlay_hints != new.inlay_hints && !restart_needed;
        self.lsp.set_config(&self.settings);
        if !self.lsp.is_active() {
            return;
        }
        if restart_needed {
            self.lsp_shutdown_servers_preserving_active(cx);
            self.lsp_probe_all(cx);
        } else if settings_only {
            self.lsp_configure_running_servers(cx);
        }
        self.lsp_configure_running_servers(cx);
        if old.inlay_hints != new.inlay_hints {
            gpui_monaco::providers::refresh_inlay_hints(cx);
        }
        cx.notify();
    }

    fn lsp_configure_running_servers(&mut self, _cx: &mut Context<Self>) {
        let core = &self.lsp.inner;
        let mut borrow = core.borrow_mut();
        let config = borrow.config.clone();
        let updates: Vec<(u64, Option<String>)> = borrow
            .servers
            .values()
            .filter_map(|server| {
                let settings = config
                    .servers
                    .get(&server.name)
                    .and_then(|config| serialized_value(&config.settings));
                (settings != server.settings_json).then_some((server.id, settings))
            })
            .collect();
        for (server_id, settings) in updates {
            if let Some(server) = borrow.servers.get_mut(&server_id) {
                server.settings_json = settings.clone();
                if let Some(client) = &server.client {
                    client.configure(settings);
                }
            }
        }
    }

    pub(crate) fn lsp_restart(&mut self, cx: &mut Context<Self>) {
        if !self.lsp.is_active() {
            self.status = "Language servers are off".into();
            cx.notify();
            return;
        }
        self.lsp_shutdown_servers_preserving_active(cx);
        self.lsp.set_config(&self.settings);
        self.lsp_probe_all(cx);
        self.status = "Restarting language servers…".into();
        cx.notify();
    }

    fn lsp_shutdown_servers_preserving_active(&mut self, cx: &mut Context<Self>) {
        let active = self.lsp.is_active();
        self.lsp_shutdown_servers(cx);
        self.lsp.set_active(active);
    }

    fn lsp_shutdown_servers(&mut self, cx: &mut Context<Self>) {
        let markers_clear: Vec<(String, String)> = {
            let mut core = self.lsp.inner.borrow_mut();
            let mut owners = HashSet::new();
            let mut uris: Vec<String> = Vec::new();
            let mut close_list: Vec<(u64, String)> = Vec::new();
            for server in core.servers.values() {
                owners.insert(server.id);
                for doc_id in &server.documents {
                    if let Some(doc) = core.docs.get(doc_id) {
                        if !uris.contains(&doc.uri) {
                            uris.push(doc.uri.clone());
                        }
                        close_list.push((server.id, doc.uri.clone()));
                    }
                }
            }
            let mut clear = Vec::new();
            for owner_id in &owners {
                for uri in &uris {
                    clear.push((marker_owner(*owner_id), uri.clone()));
                }
            }
            for (server_id, uri) in &close_list {
                if let Some(server) = core.servers.get(server_id)
                    && let Some(client) = &server.client
                {
                    client.did_close(uri.clone());
                }
            }
            for server in core.servers.values_mut() {
                if let Some(client) = &server.client {
                    client.shutdown();
                }
            }
            core.waiters.clear();
            core.docs.clear();
            core.by_path.clear();
            core.by_uri.clear();
            core.servers.clear();
            clear
        };
        for (owner, uri) in markers_clear {
            gpui_monaco::set_markers_for_uri(cx, owner, &uri, Vec::new());
        }
        gpui_monaco::providers::refresh_semantic_tokens(cx);
        gpui_monaco::providers::refresh_inlay_hints(cx);
    }

    pub(crate) fn lsp_probe_all(&mut self, cx: &mut Context<Self>) {
        if !self.lsp.is_active() {
            return;
        }
        let ids: Vec<u64> = self.docs.iter().map(|doc| doc.id).collect();
        for doc_id in ids {
            if let Some(index) = self.doc_index_by_id(doc_id) {
                self.lsp_probe_document(index, cx);
            }
        }
    }

    pub(crate) fn lsp_probe_document(&mut self, doc_index: usize, cx: &mut Context<Self>) {
        if !self.lsp.is_active() {
            return;
        }
        let Some(doc) = self.docs.get(doc_index) else {
            return;
        };
        let doc_id = doc.id;
        let Some(model) = doc.model().cloned() else {
            return;
        };
        let Some(path) = doc.path.clone() else {
            return;
        };
        if doc.remote.is_some()
            || doc.read_only
            || doc.is_large()
            || doc.is_qem()
            || doc.is_hex()
            || doc.pending.is_some()
            || doc.deferred
            || !path.is_absolute()
            || crate::remote_ui::is_remote_path(&path)
        {
            self.lsp_detach_document(doc_id, cx);
            return;
        }
        let Some(language) = crate::document_language_id(cx, Some(&model), Some(&path)) else {
            self.lsp_detach_document(doc_id, cx);
            return;
        };
        let language = normalize_language(&language);
        if language.is_empty() || language == "plaintext" {
            self.lsp_detach_document(doc_id, cx);
            return;
        }
        let Some(uri) = zpad_lsp::file_uri(&path) else {
            self.lsp_detach_document(doc_id, cx);
            return;
        };
        let language_id = zpad_lsp::language_id(&language, &path).to_string();
        let model_version = model.read(cx).version() as u64;

        let plan = plan_for(&self.settings, &language, &path, self.workspace.as_deref());
        let specs = match plan {
            LspPlan::Disabled => {
                self.lsp_detach_document(doc_id, cx);
                return;
            }
            LspPlan::Unavailable(message) => {
                self.lsp_apply_unavailable(
                    doc_id,
                    path,
                    uri,
                    language,
                    language_id,
                    model_version,
                    message,
                    cx,
                );
                return;
            }
            LspPlan::Servers(specs) => specs,
        };
        let folder = self
            .workspace
            .as_deref()
            .filter(|folder| path.starts_with(folder) && !crate::remote_ui::is_remote_path(folder));
        let homes = home_dirs();
        let Some(root) =
            zpad_lsp::root_for(&path, &language, folder, &homes, zpad_lsp::RootFs::LOCAL)
        else {
            self.lsp_apply_unavailable(
                doc_id,
                path,
                uri,
                language,
                language_id,
                model_version,
                "Language servers cannot be used for this document (no project root).".into(),
                cx,
            );
            return;
        };

        // Build keys and decide whether the existing association already matches.
        let keyed: Vec<(ServerKey, LaunchSpec)> = specs
            .into_iter()
            .map(|spec| {
                let key = ServerKey {
                    root: root.clone(),
                    program: spec.program_path.clone(),
                    args: spec.args.clone(),
                    env: spec.env.clone(),
                    init: spec.init_options.clone(),
                };
                (key, spec)
            })
            .collect();
        let same = {
            let core = self.lsp.inner.borrow();
            core.docs.get(&doc_id).is_some_and(|doc| {
                doc.path == path
                    && doc.uri == uri
                    && doc.language == language
                    && doc.links.len() == keyed.len()
                    && doc.links.iter().all(|link| {
                        core.servers
                            .get(&link.server_id)
                            .is_some_and(|server| keyed.iter().any(|(key, _)| key == &server.key))
                    })
            })
        };
        if same {
            self.lsp_update_doc_settings(doc_id, &keyed, cx);
            self.lsp_open_pending_links(doc_id, cx);
            return;
        }

        self.lsp_detach_document(doc_id, cx);
        let mut started = Vec::new();
        {
            let mut core = self.lsp.inner.borrow_mut();
            let mut links = Vec::new();
            let mut doc_error = None;
            let mut seen_servers = Vec::new();
            core.docs.insert(
                doc_id,
                LspDocument {
                    id: doc_id,
                    path: path.clone(),
                    uri: uri.clone(),
                    language: language.clone(),
                    language_id: language_id.clone(),
                    revision: model_version,
                    links: Vec::new(),
                    error: None,
                    diagnostics: HashMap::new(),
                    pulled: HashMap::new(),
                },
            );
            core.by_path.insert(path.clone(), doc_id);
            core.by_uri.insert(uri.clone(), doc_id);

            for (key, spec) in keyed {
                let existing = core
                    .servers
                    .values()
                    .find(|server| {
                        server.key == key
                            && matches!(
                                server.state,
                                LspServerState::Starting | LspServerState::Ready
                            )
                    })
                    .map(|server| server.id);
                let server_id = if let Some(server_id) = existing {
                    server_id
                } else {
                    let id = core.next_server;
                    core.next_server = core.next_server.wrapping_add(1).max(1);
                    let wake = self.lsp.wake.clone();
                    let timeout = Duration::from_secs(core.config.initialize_timeout.clamp(5, 600));
                    let mut setup =
                        match zpad_lsp::Setup::local(root.clone(), spec.init_options.clone()) {
                            Some(setup) => setup,
                            None => {
                                doc_error = Some(format!(
                                    "Cannot prepare language server {}.",
                                    spec.display_name
                                ));
                                continue;
                            }
                        };
                    setup.settings = spec.settings_json.clone();
                    setup.initialize_timeout = Some(timeout);
                    let mut command = std::process::Command::new(&spec.program_path);
                    command.args(&spec.args);
                    for (key, value) in &spec.env {
                        command.env(key, value);
                    }
                    let launch =
                        move || -> std::io::Result<Launch> { Ok(Launch::Command(command)) };
                    let wake = move || {
                        let _ = wake.try_send(());
                    };
                    match Client::start(setup, launch, wake) {
                        Ok(client) => {
                            core.log(
                                &spec.display_name,
                                format!("Started in {}", root.display()),
                                false,
                            );
                            let name = spec.display_name.clone();
                            core.servers.insert(
                                id,
                                ServerInstance {
                                    id,
                                    name,
                                    command_line: spec.command_line.clone(),
                                    language: spec.language.clone(),
                                    root: root.clone(),
                                    settings_json: spec.settings_json.clone(),
                                    key: key.clone(),
                                    client: Some(client),
                                    caps: None,
                                    state: LspServerState::Starting,
                                    error: None,
                                    progress: Vec::new(),
                                    documents: HashSet::new(),
                                },
                            );
                            started.push(id);
                            id
                        }
                        Err(err) => {
                            let message = format!("Could not start {}: {err}", spec.display_name);
                            core.log(&spec.display_name, message.clone(), true);
                            core.servers.insert(
                                id,
                                ServerInstance {
                                    id,
                                    name: spec.display_name.clone(),
                                    command_line: spec.command_line.clone(),
                                    language: spec.language.clone(),
                                    root: root.clone(),
                                    settings_json: spec.settings_json.clone(),
                                    key: key.clone(),
                                    client: None,
                                    caps: None,
                                    state: LspServerState::Failed,
                                    error: Some(message.clone()),
                                    progress: Vec::new(),
                                    documents: HashSet::new(),
                                },
                            );
                            doc_error = Some(message);
                            continue;
                        }
                    }
                };
                if seen_servers.contains(&server_id) {
                    continue;
                }
                seen_servers.push(server_id);
                if let Some(server) = core.servers.get_mut(&server_id) {
                    server.documents.insert(doc_id);
                    if let Some(doc) = core.docs.get_mut(&doc_id) {
                        doc.links.push(DocLink {
                            server_id,
                            version: 0,
                            opened: false,
                            result_id: None,
                        });
                    }
                }
                links.push(server_id);
            }
            if let Some(doc) = core.docs.get_mut(&doc_id) {
                doc.error = doc_error;
            }
        }
        let _ = started;
        self.lsp_open_pending_links(doc_id, cx);
    }

    fn lsp_update_doc_settings(
        &mut self,
        doc_id: u64,
        keyed: &[(ServerKey, LaunchSpec)],
        _cx: &mut Context<Self>,
    ) {
        let mut core = self.lsp.inner.borrow_mut();
        let Some(links) = core.docs.get(&doc_id).map(|doc| doc.links.clone()) else {
            return;
        };
        for link in links {
            let Some(server) = core.servers.get_mut(&link.server_id) else {
                continue;
            };
            if let Some((_, spec)) = keyed.iter().find(|(key, _)| *key == server.key)
                && server.settings_json != spec.settings_json
            {
                server.settings_json = spec.settings_json.clone();
                if let Some(client) = &server.client {
                    client.configure(spec.settings_json.clone());
                }
            }
        }
    }

    fn lsp_apply_unavailable(
        &mut self,
        doc_id: u64,
        path: PathBuf,
        uri: String,
        language: String,
        language_id: String,
        revision: u64,
        message: String,
        cx: &mut Context<Self>,
    ) {
        self.lsp_detach_document(doc_id, cx);
        let mut core = self.lsp.inner.borrow_mut();
        if core.active {
            core.docs.insert(
                doc_id,
                LspDocument {
                    id: doc_id,
                    path: path.clone(),
                    uri: uri.clone(),
                    language,
                    language_id,
                    revision,
                    links: Vec::new(),
                    error: Some(message),
                    diagnostics: HashMap::new(),
                    pulled: HashMap::new(),
                },
            );
            core.by_path.insert(path, doc_id);
            core.by_uri.insert(uri, doc_id);
        }
    }

    pub(crate) fn lsp_detach_document(&mut self, doc_id: u64, cx: &mut Context<Self>) {
        let mut clear = Vec::new();
        {
            let mut core = self.lsp.inner.borrow_mut();
            let Some(doc) = core.docs.remove(&doc_id) else {
                return;
            };
            if core.by_path.get(&doc.path) == Some(&doc_id) {
                core.by_path.remove(&doc.path);
            }
            if core.by_uri.get(&doc.uri) == Some(&doc_id) {
                core.by_uri.remove(&doc.uri);
            }
            let owners: Vec<u64> = doc.links.iter().map(|link| link.server_id).collect();
            let mut idle_servers = Vec::new();
            for link in &doc.links {
                if let Some(server) = core.servers.get_mut(&link.server_id) {
                    server.documents.remove(&doc_id);
                    if let Some(client) = &server.client {
                        if link.opened {
                            client.did_close(doc.uri.clone());
                        }
                    }
                    if server.documents.is_empty() {
                        idle_servers.push(link.server_id);
                    }
                }
            }
            for server_id in idle_servers {
                if let Some(server) = core.servers.remove(&server_id) {
                    if let Some(client) = &server.client {
                        client.shutdown();
                    }
                    core.log(&server.name, "Stopped (no open documents)", false);
                }
            }
            core.waiters.retain(|_, waiter| waiter.doc_id != doc_id);
            for owner in owners {
                clear.push((marker_owner(owner), doc.uri.clone()));
            }
        }
        for (owner, uri) in clear {
            gpui_monaco::set_markers_for_uri(cx, owner, &uri, Vec::new());
        }
    }

    fn lsp_open_pending_links(&mut self, doc_id: u64, cx: &mut Context<Self>) {
        let pending: Vec<u64> = {
            let core = self.lsp.inner.borrow();
            let Some(doc) = core.docs.get(&doc_id) else {
                return;
            };
            doc.links
                .iter()
                .filter(|link| {
                    !link.opened
                        && core
                            .servers
                            .get(&link.server_id)
                            .is_some_and(ServerInstance::is_ready)
                })
                .map(|link| link.server_id)
                .collect()
        };
        if pending.is_empty() {
            return;
        }
        let Some(doc_index) = self.doc_index_by_id(doc_id) else {
            return;
        };
        let Some(model) = self
            .docs
            .get(doc_index)
            .and_then(|doc| doc.model())
            .cloned()
        else {
            return;
        };
        let (uri, language_id, version) = {
            let model = model.read(cx);
            let buffer = model.buffer();
            let rope = buffer.rope();
            let text = rope.text_for_range(0..rope.len());
            let _ = &text;
            let version = model.version() as u64;
            let core = self.lsp.inner.borrow();
            let Some(doc) = core.docs.get(&doc_id) else {
                return;
            };
            (doc.uri.clone(), doc.language_id.clone(), version)
        };
        // Build the rope on demand only when at least one link is ready.
        let text = model.read(cx).text();
        let rope = ropey::Rope::from_str(&text);
        let mut opened_any = false;
        let mut core = self.lsp.inner.borrow_mut();
        let LspCore { docs, servers, .. } = &mut *core;
        for server_id in pending {
            let Some(doc) = docs.get_mut(&doc_id) else {
                return;
            };
            let Some(link) = doc
                .links
                .iter_mut()
                .find(|link| link.server_id == server_id)
            else {
                continue;
            };
            if link.opened {
                continue;
            }
            let Some(server) = servers.get_mut(&server_id) else {
                continue;
            };
            if !server.is_ready() {
                continue;
            }
            if let Some(client) = &server.client {
                link.version = 1;
                link.opened = true;
                doc.revision = version;
                client.did_open(uri.clone(), language_id.clone(), 1, rope.clone());
                opened_any = true;
            }
        }
        drop(core);
        if opened_any {
            gpui_monaco::providers::refresh_inlay_hints(cx);
            gpui_monaco::providers::refresh_semantic_tokens(cx);
            self.lsp_pull_diagnostics(doc_id, cx);
        }
    }

    pub(crate) fn lsp_pull_diagnostics(&mut self, doc_id: u64, cx: &mut Context<Self>) {
        let Some(rx) = self.lsp.request_pull_diagnostics(doc_id) else {
            return;
        };
        let handle = self.lsp.clone();
        cx.spawn(async move |_this, _cx| {
            let Ok(response) = rx.recv().await else {
                return;
            };
            let update = {
                let mut core = handle.inner.borrow_mut();
                let server_id = response.server_id;
                let apply = match response.result {
                    Ok(Response::Interactive(InteractiveResponse::Diagnostics(report))) => {
                        Some(report)
                    }
                    _ => None,
                };
                let Some(report) = apply else {
                    return;
                };
                let Some(doc) = core.docs.get_mut(&doc_id) else {
                    return;
                };
                let Some(link) = doc
                    .links
                    .iter_mut()
                    .find(|link| link.server_id == server_id)
                else {
                    return;
                };
                match report {
                    zpad_lsp::DiagnosticReport::Full { result_id, items } => {
                        link.result_id = result_id;
                        if items.is_empty() {
                            doc.pulled.remove(&server_id);
                        } else {
                            doc.pulled.insert(server_id, items);
                        }
                    }
                    zpad_lsp::DiagnosticReport::Unchanged { result_id } => {
                        link.result_id = Some(result_id);
                    }
                }
                (
                    doc.uri.clone(),
                    marker_owner(server_id),
                    markers_for_server(doc, server_id),
                )
            };
            let _ = _this.update(_cx, |_this, cx| {
                gpui_monaco::set_markers_for_uri(cx, update.1, &update.0, update.2);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn lsp_on_document_edited(
        &mut self,
        doc_index: usize,
        version: usize,
        changes: &[gpui_monaco::ContentChange],
        is_eol_change: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.lsp.is_active() {
            return;
        }
        let Some(doc_id) = self.docs.get(doc_index).map(|doc| doc.id) else {
            return;
        };
        let links: Vec<(u64, String, i32, bool)> = {
            let core = self.lsp.inner.borrow();
            let Some(doc) = core.docs.get(&doc_id) else {
                return;
            };
            doc.links
                .iter()
                .filter_map(|link| {
                    let server = core.servers.get(&link.server_id)?;
                    if !server.is_ready() || !link.opened {
                        return None;
                    }
                    let sync = server.caps.as_ref()?.sync.change;
                    if sync == SyncKind::None {
                        return None;
                    }
                    Some((
                        server.id,
                        doc.uri.clone(),
                        link.version,
                        sync == SyncKind::Full,
                    ))
                })
                .collect()
        };
        if links.is_empty() {
            return;
        }
        let single_change = if changes.len() == 1 && !is_eol_change {
            let change = &changes[0];
            Some(zpad_lsp::Change {
                range: LspRange {
                    start: Position {
                        line: change.range.start.row as usize,
                        character: change.range.start.column as usize,
                    },
                    end: Position {
                        line: change.range.end.row as usize,
                        character: change.range.end.column as usize,
                    },
                },
                text: change.text.clone(),
            })
        } else {
            None
        };
        let need_full = single_change.is_none() || links.iter().any(|(_, _, _, full)| *full);
        let full_rope = if need_full {
            let Some(model) = self
                .docs
                .get(doc_index)
                .and_then(|doc| doc.model())
                .cloned()
            else {
                return;
            };
            Some(ropey::Rope::from_str(&model.read(cx).text()))
        } else {
            None
        };
        let mut core = self.lsp.inner.borrow_mut();
        let LspCore { docs, servers, .. } = &mut *core;
        if let Some(doc) = docs.get_mut(&doc_id) {
            doc.revision = version as u64;
        }
        for (server_id, uri, link_version, _) in links {
            let full = full_rope.is_some();
            let Some(doc) = docs.get_mut(&doc_id) else {
                return;
            };
            let Some(link) = doc
                .links
                .iter_mut()
                .find(|link| link.server_id == server_id)
            else {
                continue;
            };
            if !link.opened {
                continue;
            }
            let Some(server) = servers.get_mut(&server_id) else {
                continue;
            };
            if !server.is_ready() {
                continue;
            }
            let Some(client) = &server.client else {
                continue;
            };
            let next_version = link_version.saturating_add(1);
            if full {
                let rope = full_rope.as_ref().unwrap().clone();
                client.did_change(uri, next_version, DocumentChanges::Full(rope));
            } else if let Some(change) = &single_change {
                client.did_change(
                    uri,
                    next_version,
                    DocumentChanges::Incremental(vec![change.clone()]),
                );
            }
            link.version = next_version;
        }
    }

    pub(crate) fn lsp_on_language_changed(&mut self, doc_index: usize, cx: &mut Context<Self>) {
        if !self.lsp.is_active() {
            return;
        }
        let Some(doc_id) = self.docs.get(doc_index).map(|doc| doc.id) else {
            return;
        };
        self.lsp_detach_document(doc_id, cx);
        if self.doc_index_by_id(doc_id).is_some() {
            if let Some(index) = self.doc_index_by_id(doc_id) {
                self.lsp_probe_document(index, cx);
            }
        }
    }

    pub(crate) fn lsp_rebind_document(&mut self, doc_index: usize, cx: &mut Context<Self>) {
        if !self.lsp.is_active() {
            return;
        }
        let Some(doc_id) = self.docs.get(doc_index).map(|doc| doc.id) else {
            return;
        };
        self.lsp_detach_document(doc_id, cx);
        if let Some(index) = self.doc_index_by_id(doc_id) {
            self.lsp_probe_document(index, cx);
        }
    }

    pub(crate) fn lsp_did_save(&mut self, doc_index: usize, cx: &mut Context<Self>) {
        if !self.lsp.is_active() {
            return;
        }
        let Some(doc_id) = self.docs.get(doc_index).map(|doc| doc.id) else {
            return;
        };
        let links: Vec<(u64, String, bool)> = {
            let core = self.lsp.inner.borrow();
            let Some(doc) = core.docs.get(&doc_id) else {
                return;
            };
            doc.links
                .iter()
                .filter_map(|link| {
                    let server = core.servers.get(&link.server_id)?;
                    if !server.is_ready() || !link.opened {
                        return None;
                    }
                    let caps = server.caps.as_ref()?;
                    let save = caps.sync.save?;
                    Some((server.id, doc.uri.clone(), save))
                })
                .collect()
        };
        if links.is_empty() {
            return;
        }
        let include_text = links.iter().any(|(_, _, include)| *include);
        let rope = if include_text {
            self.docs
                .get(doc_index)
                .and_then(|doc| doc.model())
                .map(|model| ropey::Rope::from_str(&model.read(cx).text()))
        } else {
            None
        };
        {
            let core = self.lsp.inner.borrow();
            for (server_id, uri, include) in links {
                let Some(server) = core.servers.get(&server_id) else {
                    continue;
                };
                let Some(client) = &server.client else {
                    continue;
                };
                client.did_save(uri, if include { rope.clone() } else { None });
            }
        }
        self.lsp_pull_diagnostics(doc_id, cx);
    }

    fn lsp_ready(&mut self, server_id: u64, caps: Capabilities, cx: &mut Context<Self>) {
        let docs: Vec<u64> = {
            let mut core = self.lsp.inner.borrow_mut();
            let Some(server) = core.servers.get_mut(&server_id) else {
                return;
            };
            server.caps = Some(caps);
            server.state = LspServerState::Ready;
            server.error = None;
            server.progress.clear();
            server.documents.iter().copied().collect()
        };
        for doc_id in docs {
            self.lsp_open_pending_links(doc_id, cx);
        }
        gpui_monaco::providers::refresh_inlay_hints(cx);
        gpui_monaco::providers::refresh_semantic_tokens(cx);
        self.lsp_maybe_pull_diagnostics(server_id, cx);
    }

    fn lsp_maybe_pull_diagnostics(&mut self, _server_id: u64, _cx: &mut Context<Self>) {
        // Pull diagnostics are optional; publishing servers are handled by
        // the Diagnostics event. The hook is kept for servers that only
        // advertise pull support once pull requests are wired.
    }

    fn lsp_handle_event(&mut self, server_id: u64, event: Event, cx: &mut Context<Self>) -> bool {
        match event {
            Event::Ready(caps) => {
                self.lsp_ready(server_id, caps, cx);
                true
            }
            Event::Diagnostics(diagnostics) => {
                let update = {
                    let mut core = self.lsp.inner.borrow_mut();
                    let uri = diagnostics.uri.clone();
                    let Some(doc_id) = core
                        .by_uri
                        .get(&uri)
                        .copied()
                        .or_else(|| core.doc_for_uri(&uri).map(|doc| doc.id))
                    else {
                        return false;
                    };
                    let link_version = core.docs.get(&doc_id).and_then(|doc| {
                        doc.links
                            .iter()
                            .find(|link| link.server_id == server_id)
                            .map(|link| link.version)
                    });
                    let stale = diagnostics.version.is_some_and(|version| {
                        link_version.is_some_and(|current| version < current)
                    });
                    if stale {
                        return false;
                    }
                    let Some(doc) = core.docs.get_mut(&doc_id) else {
                        return false;
                    };
                    if diagnostics.items.is_empty() {
                        doc.diagnostics.remove(&server_id);
                    } else {
                        doc.diagnostics.insert(server_id, diagnostics.items);
                    }
                    let markers = markers_for_server(doc, server_id);
                    (uri, marker_owner(server_id), markers)
                };
                gpui_monaco::set_markers_for_uri(cx, update.1, &update.0, update.2);
                true
            }
            Event::Progress(progress) => {
                let mut core = self.lsp.inner.borrow_mut();
                let Some(server) = core.servers.get_mut(&server_id) else {
                    return false;
                };
                let index = server
                    .progress
                    .iter()
                    .position(|(token, _, _)| token == &progress.token);
                match progress.value {
                    ProgressValue::Begin {
                        title, percentage, ..
                    } => {
                        if let Some(index) = index {
                            server.progress.remove(index);
                        }
                        server.progress.push((progress.token, title, percentage));
                    }
                    ProgressValue::Report { percentage, .. } => {
                        if let Some(index) = index {
                            let mut entry = server.progress.remove(index);
                            if percentage.is_some() {
                                entry.2 = percentage;
                            }
                            server.progress.push(entry);
                        }
                    }
                    ProgressValue::End { .. } => {
                        if let Some(index) = index {
                            server.progress.remove(index);
                        }
                    }
                }
                true
            }
            Event::Log(log) => {
                let name = {
                    let mut core = self.lsp.inner.borrow_mut();
                    let name = core
                        .servers
                        .get(&server_id)
                        .map(|server| server.name.clone())
                        .unwrap_or_else(|| "Language server".into());
                    core.log(&name, log.message.clone(), log.show);
                    name
                };
                if log.show {
                    self.status = format!("{name}: {}", log.message);
                }
                true
            }
            Event::Response {
                id,
                uri,
                revision,
                result,
            } => {
                let mut core = self.lsp.inner.borrow_mut();
                let waiter = core.waiters.remove(&(server_id, id));
                let sent = waiter.is_some_and(|waiter| {
                    let _ = (waiter.uri, waiter.revision);
                    let _ = (&uri, revision);
                    waiter
                        .sender
                        .try_send(LspResponse { server_id, result })
                        .is_ok()
                });
                sent
            }
            Event::SemanticRefresh => {
                gpui_monaco::providers::refresh_semantic_tokens(cx);
                true
            }
            Event::InlayRefresh => {
                gpui_monaco::providers::refresh_inlay_hints(cx);
                true
            }
            Event::DiagnosticRefresh => {
                let docs: Vec<u64> = {
                    let core = self.lsp.inner.borrow();
                    core.docs
                        .values()
                        .filter(|doc| doc.links.iter().any(|link| link.server_id == server_id))
                        .map(|doc| doc.id)
                        .collect()
                };
                for doc_id in docs {
                    self.lsp_pull_diagnostics(doc_id, cx);
                }
                true
            }
            Event::Stopped { error } => {
                let (name, clear, message) = {
                    let mut core = self.lsp.inner.borrow_mut();
                    let doc_uris: Vec<(String, u64)> = core
                        .docs
                        .values()
                        .filter(|doc| doc.links.iter().any(|link| link.server_id == server_id))
                        .map(|doc| (doc.uri.clone(), doc.id))
                        .collect();
                    let Some(server) = core.servers.get_mut(&server_id) else {
                        return false;
                    };
                    let name = server.name.clone();
                    let stderr = server
                        .client
                        .as_ref()
                        .map(|client| client.stderr())
                        .unwrap_or_default();
                    let failure = server
                        .client
                        .as_ref()
                        .and_then(|client| client.termination().0);
                    let message = match (failure, error) {
                        (Some(Failure::Timeout), _) => {
                            "Server timed out during startup".to_string()
                        }
                        (_, Some(error)) if !error.is_empty() => error,
                        (Some(failure), None) => format!("Server stopped ({failure:?})"),
                        _ => "The language server exited".to_string(),
                    };
                    server.client = None;
                    server.caps = None;
                    server.state = LspServerState::Failed;
                    server.error = Some(message.clone());
                    server.progress.clear();
                    let clear: Vec<(String, String)> = doc_uris
                        .iter()
                        .map(|(uri, _)| (marker_owner(server_id), uri.clone()))
                        .collect();
                    if !stderr.trim().is_empty() {
                        core.log(&name, stderr, false);
                    }
                    core.log(&name, message.clone(), true);
                    (name, clear, message)
                };
                for (owner, uri) in clear {
                    gpui_monaco::set_markers_for_uri(cx, owner, &uri, Vec::new());
                }
                self.status = format!("{name}: {message}");
                true
            }
            Event::ApplyEdit { id, edit } => {
                let result = self.apply_lsp_workspace_edit(edit, cx);
                let core = self.lsp.inner.borrow_mut();
                if let Some(server) = core.servers.get(&server_id)
                    && let Some(client) = &server.client
                {
                    client.reply_edit(id, result.clone());
                }
                true
            }
            Event::ShowDocument { id, request } => {
                let success = if request.external {
                    let uri = request.uri.clone();
                    std::thread::spawn(move || {
                        let _ = open::that(uri);
                    });
                    true
                } else if let Some(path) = zpad_lsp::file_path(&request.uri)
                    .or_else(|| crate::navigation::path_from_uri(&request.uri))
                {
                    let selection = request.selection.map(range);
                    let window_handle = self.window_handle;
                    cx.spawn(async move |this, cx| {
                        let _ = window_handle.update(cx, |_, window, cx| {
                            let _ = this.update(cx, |this, cx| {
                                this.open_path(path.clone(), window, cx);
                                if let Some(range) = selection {
                                    if let Some(doc_index) = this.active_tab().map(|tab| tab.doc) {
                                        if let Some(model) = this
                                            .docs
                                            .get(doc_index)
                                            .and_then(|doc| doc.model())
                                            .cloned()
                                        {
                                            let start = model.read(cx).offset_at(range.start);
                                            if let Some(editor) =
                                                this.active_tab().and_then(|tab| tab.editor.clone())
                                            {
                                                let model_text = model.read(cx);
                                                let _ = model_text;
                                                let _ = editor;
                                                let _ = start;
                                            }
                                            let start_point = range.start;
                                            if let Some(editor) =
                                                this.active_tab().and_then(|tab| tab.editor.clone())
                                            {
                                                editor.update(cx, |editor, cx| {
                                                    editor.set_selections(
                                                        &[gpui_monaco::cursor::Selection::collapsed(
                                                            start_point,
                                                        )],
                                                        cx,
                                                    );
                                                });
                                            }
                                        }
                                    }
                                }
                            });
                        });
                    })
                    .detach();
                    true
                } else {
                    false
                };
                let core = self.lsp.inner.borrow_mut();
                if let Some(server) = core.servers.get(&server_id)
                    && let Some(client) = &server.client
                {
                    client.reply_show_document(id, success);
                }
                true
            }
            Event::TsserverRequest(request) => {
                let core = self.lsp.inner.borrow_mut();
                if let Some(server) = core.servers.get(&server_id)
                    && let Some(client) = &server.client
                {
                    client.tsserver_response(&request, None);
                }
                false
            }
        }
    }

    pub(crate) fn pump_lsp(&mut self, cx: &mut Context<Self>) {
        let mut events = Vec::new();
        {
            let core = self.lsp.inner.borrow();
            for (server_id, server) in &core.servers {
                if let Some(client) = &server.client {
                    for event in client.drain() {
                        events.push((*server_id, event));
                    }
                }
            }
        }
        let mut changed = false;
        for (server_id, event) in events {
            changed |= self.lsp_handle_event(server_id, event, cx);
        }
        if changed {
            cx.notify();
        }
    }

    pub(crate) fn lsp_format_document(
        &mut self,
        doc_index: usize,
        selection_only: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(doc) = self.docs.get(doc_index) else {
            return false;
        };
        if doc.remote.is_some() || doc.read_only || doc.is_hex() || doc.is_qem() || doc.is_large() {
            return false;
        }
        let Some(path) = doc.path.clone() else {
            return false;
        };
        let Some(model) = doc.model().cloned() else {
            return false;
        };
        let Some(resource) = zpad_lsp::file_uri(&path) else {
            return false;
        };
        let range = if selection_only {
            let Some(editor) = self
                .active_tab()
                .or_else(|| self.tabs.iter().find(|tab| tab.doc == doc_index))
                .and_then(|tab| tab.editor.as_ref())
            else {
                return false;
            };
            let selections: Vec<gpui_monaco::cursor::Selection> = editor
                .read(cx)
                .selections()
                .into_iter()
                .filter(|selection| !selection.is_empty())
                .collect();
            if selections.len() != 1 {
                self.status = "Select one piece of text to format".into();
                cx.notify();
                return true;
            }
            let selection = selections[0];
            Some(LspRange {
                start: Position {
                    line: selection.start().row as usize,
                    character: selection.start().column as usize,
                },
                end: Position {
                    line: selection.end().row as usize,
                    character: selection.end().column as usize,
                },
            })
        } else {
            None
        };
        let options = model.read(cx).options();
        let request = Request::Interactive(InteractiveRequest::Format(zpad_lsp::Formatting {
            range,
            tab_size: options.tab_size as usize,
            insert_spaces: options.insert_spaces,
        }));
        let Some(rx) = self
            .lsp
            .request(&resource, request, WORKSPACE_REQUEST_TIMEOUT)
        else {
            return false;
        };
        let doc_id = doc.id;
        let version = model.read(cx).version();
        let handle = self.lsp.clone();
        self.status = "Formatting with language server…".into();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let response = rx.recv().await;
            let _ = this.update(cx, |this, cx| {
                let Some(index) = this.doc_index_by_id(doc_id) else {
                    return;
                };
                let Some(model) = this.docs[index].model().cloned() else {
                    return;
                };
                let name = response
                    .as_ref()
                    .ok()
                    .and_then(|response| handle.server_name(response.server_id))
                    .unwrap_or_else(|| "language server".into());
                let result = match response {
                    Ok(response) => match response.result {
                        Ok(Response::Interactive(InteractiveResponse::Format(edits))) => Ok(edits),
                        Ok(_) => Ok(Vec::new()),
                        Err(err) => Err(format!("{err:?}")),
                    },
                    Err(_) => Err("language server connection closed".into()),
                };
                match result {
                    Ok(edits) => {
                        if model.read(cx).version() != version {
                            this.status = "The document changed while formatting".into();
                        } else if edits.is_empty() {
                            this.status = format!("Already formatted ({name})");
                        } else {
                            let spans: Vec<(std::ops::Range<usize>, String)> = edits
                                .into_iter()
                                .map(|edit| {
                                    let model = model.read(cx);
                                    (
                                        model.offset_at(point(edit.range.start))
                                            ..model.offset_at(point(edit.range.end)),
                                        edit.new_text,
                                    )
                                })
                                .collect();
                            match model.update(cx, |model, cx| model.edit(spans, cx)) {
                                Ok(_) => {
                                    this.status = if selection_only {
                                        format!("Formatted selection with {name}")
                                    } else {
                                        format!("Formatted document with {name}")
                                    };
                                }
                                Err(err) => {
                                    this.status = format!("Format apply failed: {err}");
                                }
                            }
                        }
                    }
                    Err(err) => this.status = format!("Format failed ({name}): {err}"),
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    pub(crate) fn lsp_active_snapshot(&self) -> LspSnapshot {
        let resource = self.active_doc().and_then(|doc| {
            if doc.remote.is_some() {
                return None;
            }
            let path = doc.path.as_ref()?;
            (!crate::remote_ui::is_remote_path(path))
                .then(|| crate::navigation::file_uri(path).to_string())
        });
        self.lsp.snapshot(resource.as_deref())
    }

    pub(crate) fn open_lsp_panel(&mut self, tab: LspPanelTab, cx: &mut Context<Self>) {
        self.lsp_panel = Some(tab);
        self.show_settings = false;
        self.show_command_palette = false;
        self.show_app_menu = false;
        self.quick_open = false;
        self.search_open = false;
        self.context_menu = None;
        self.tab_context = None;
        cx.notify();
    }

    pub(crate) fn close_lsp_panel(&mut self, cx: &mut Context<Self>) {
        if self.lsp_panel.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn lsp_panel_key(&mut self, key: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        if self.lsp_panel.is_none() {
            return false;
        }
        if key.key == "escape" {
            self.lsp_panel = None;
            cx.notify();
        }
        true
    }

    pub(crate) fn lsp_jump_to_problem(
        &mut self,
        problem: LspProblem,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = problem.path else {
            return;
        };
        self.lsp_panel = None;
        self.jump_to_file_location(path, problem.line, problem.column, window, cx);
        self.status = format!("{}: {}", problem.server, problem.message);
        cx.notify();
    }

    pub(crate) fn lsp_set_default_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.lsp_enabled = enabled;
        self.persist.settings(&self.settings);
        self.lsp_set_active(enabled, cx);
        cx.notify();
    }

    pub(crate) fn lsp_set_inlay_hints(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.lsp_inlay_hints = enabled;
        self.persist.settings(&self.settings);
        self.lsp.set_config(&self.settings);
        gpui_monaco::providers::refresh_inlay_hints(cx);
        self.status = if enabled {
            "Language server inlay hints enabled".into()
        } else {
            "Language server inlay hints disabled".into()
        };
        cx.notify();
    }

    pub(crate) fn open_lsp_settings(&mut self, cx: &mut Context<Self>) {
        self.show_settings = true;
        self.prepare_settings(cx);
        self.settings_query = "lsp".into();
        self.lsp_panel = None;
        self.show_command_palette = false;
        self.quick_open = false;
        self.search_open = false;
        cx.notify();
    }

    pub(crate) fn lsp_set_language_choice(
        &mut self,
        language: &str,
        choice: LspChoiceKind,
        cx: &mut Context<Self>,
    ) {
        let language = normalize_language(language);
        if language.is_empty() {
            return;
        }
        match choice {
            LspChoiceKind::Auto => {
                self.settings.lsp_commands.remove(&language);
                self.status = format!("Language server for {language}: Auto");
            }
            LspChoiceKind::Disabled => {
                self.settings
                    .lsp_commands
                    .insert(language.clone(), Vec::new());
                self.status = format!("Language server disabled for {language}");
            }
            LspChoiceKind::Command(line) => {
                self.settings
                    .lsp_commands
                    .insert(language.clone(), vec![line]);
                self.status = format!("Language server for {language} updated");
            }
        }
        self.persist.settings(&self.settings);
        self.lsp_settings_changed(cx);
        cx.notify();
    }

    pub(crate) fn configure_lsp_command_for(&mut self, language: String, cx: &mut Context<Self>) {
        let current = self
            .settings
            .lsp_commands
            .get(&normalize_language(&language))
            .and_then(|commands| commands.first())
            .cloned()
            .unwrap_or_default();
        self.begin_prompt(PromptKind::LspCommand { language }, current, cx);
    }

    pub(crate) fn configure_lsp_server_field(
        &mut self,
        server: String,
        field: u8,
        cx: &mut Context<Self>,
    ) {
        let config = self
            .settings
            .lsp_servers
            .get(&server)
            .cloned()
            .unwrap_or_default();
        let (kind, value) = match field {
            0 => (
                PromptKind::LspServerSettings {
                    server: server.clone(),
                },
                config
                    .settings
                    .map(|value| value.to_string())
                    .unwrap_or_default(),
            ),
            1 => (
                PromptKind::LspServerInitOptions {
                    server: server.clone(),
                },
                config
                    .initialization_options
                    .map(|value| value.to_string())
                    .unwrap_or_default(),
            ),
            _ => (
                PromptKind::LspServerEnv {
                    server: server.clone(),
                },
                config
                    .env
                    .iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect::<Vec<_>>()
                    .join("; "),
            ),
        };
        self.begin_prompt(kind, value, cx);
    }

    fn apply_lsp_workspace_edit(
        &mut self,
        edit: zpad_lsp::WorkspaceEdit,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if edit.resource_operations {
            return Err(
                "The language server requested file operations that ZPad does not support yet"
                    .into(),
            );
        }
        for document in edit.documents {
            let path = zpad_lsp::file_path(&document.uri)
                .or_else(|| crate::navigation::path_from_uri(&document.uri))
                .ok_or_else(|| format!("Unsupported document URI: {}", document.uri))?;
            if let Some(doc_index) = self
                .docs
                .iter()
                .position(|doc| doc.path.as_deref() == Some(path.as_path()) && doc.remote.is_none())
            {
                let Some(model) = self.docs[doc_index].model().cloned() else {
                    continue;
                };
                let mut edits: Vec<(std::ops::Range<usize>, String)> = document
                    .edits
                    .into_iter()
                    .map(|edit| {
                        let model = model.read(cx);
                        (
                            model.offset_at(point(edit.range.start))
                                ..model.offset_at(point(edit.range.end)),
                            edit.new_text,
                        )
                    })
                    .collect();
                edits.sort_by_key(|(range, _)| range.start);
                model
                    .update(cx, |model, cx| model.edit(edits, cx))
                    .map_err(|err| format!("Could not apply language server edits: {err}"))?;
            } else {
                apply_edits_to_file(&path, &document.edits)?;
            }
        }
        Ok(())
    }
}

pub(crate) fn apply_edits_to_file(path: &Path, edits: &[LspTextEdit]) -> Result<(), String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("Cannot read {}: {err}", path.display()))?;
    let mut spans: Vec<(std::ops::Range<usize>, String)> = Vec::with_capacity(edits.len());
    for edit in edits {
        let start = position_to_offset(&text, edit.range.start)?;
        let end = position_to_offset(&text, edit.range.end)?;
        if start > end {
            return Err("Language server returned an invalid edit range".into());
        }
        spans.push((start..end, edit.new_text.clone()));
    }
    spans.sort_by_key(|(range, _)| range.start);
    for pair in spans.windows(2) {
        if pair[0].0.end > pair[1].0.start {
            return Err("Language server returned overlapping edits".into());
        }
    }
    let mut updated = text;
    for (range, new_text) in spans.into_iter().rev() {
        updated.replace_range(range, &new_text);
    }
    std::fs::write(path, updated).map_err(|err| format!("Cannot write {}: {err}", path.display()))
}

fn position_to_offset(text: &str, position: Position) -> Result<usize, String> {
    let mut line = 0usize;
    let mut offset = 0usize;
    for (index, ch) in text.char_indices() {
        if line == position.line {
            break;
        }
        offset = index + ch.len_utf8();
        if ch == '\n' {
            line += 1;
        }
    }
    if line != position.line {
        return Ok(text.len());
    }
    let line_start = if position.line == 0 {
        0
    } else {
        text[..offset.min(text.len())]
            .rfind('\n')
            .map(|index| index + 1)
            .unwrap_or(0)
    };
    let line_end = text[line_start..]
        .find('\n')
        .map(|index| line_start + index)
        .unwrap_or(text.len());
    let line_text = &text[line_start..line_end];
    let mut units = 0usize;
    let mut byte = line_start;
    for ch in line_text.chars() {
        if units >= position.character {
            break;
        }
        units += ch.len_utf16();
        byte += ch.len_utf8();
    }
    if units < position.character {
        byte = line_end;
    }
    Ok(byte.min(text.len()))
}
