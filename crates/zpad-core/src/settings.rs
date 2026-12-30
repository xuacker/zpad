use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::atomic::write_atomic;

pub const FILE_NAME: &str = "settings.json";
pub const SCHEMA_VERSION: u32 = 2;

pub const DEFAULT_SIDEBAR_WIDTH: f32 = 240.0;
pub const MIN_SIDEBAR_WIDTH: f32 = 180.0;
pub const MAX_SIDEBAR_WIDTH: f32 = 360.0;

pub const DEFAULT_WINDOW_WIDTH: f32 = 1200.0;
pub const DEFAULT_WINDOW_HEIGHT: f32 = 800.0;
pub const MIN_WINDOW_WIDTH: f32 = 800.0;
pub const MIN_WINDOW_HEIGHT: f32 = 520.0;

pub const MAX_RECENT_FILES: usize = 20;
pub const MAX_SEARCH_HISTORY: usize = 20;
pub const MAX_REPLACE_HISTORY: usize = 20;
pub const MAX_RECENT_COMMANDS: usize = 12;

/// Files at or above this size open in the read-only mmap view. It is
/// aligned with the legacy read-only threshold: a file that cannot be edited
/// through the rope path should not pay for a full decode and rope build.
pub const DEFAULT_LARGE_FILE_VIEW_MB: u32 = 20;
pub const MIN_LARGE_FILE_VIEW_MB: u32 = 1;
/// The old whole-file reader rejects files over 200 MB, so a larger virtual
/// view threshold would leave a range that neither path can open.
pub const MAX_LARGE_FILE_VIEW_MB: u32 = 200;
/// Files at or above this size use the Qem editable huge-file engine.
pub const MIN_HUGE_FILE_MB: u32 = 16;
pub const MAX_HUGE_FILE_MB: u32 = 65_536;
pub const DEFAULT_HUGE_FILE_MB: u32 = 256;

/// Last window geometry in global logical pixels. `maximized` restores the
/// zoomed state while `x/y/width/height` keep the restore geometry. All
/// fields are optional so older settings files and first launches default to
/// a centered 1200x800 window.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowState {
    #[serde(default)]
    pub x: Option<f32>,
    #[serde(default)]
    pub y: Option<f32>,
    #[serde(default)]
    pub width: Option<f32>,
    #[serde(default)]
    pub height: Option<f32>,
    #[serde(default)]
    pub maximized: bool,
}

impl WindowState {
    pub fn has_geometry(&self) -> bool {
        self.x.is_some() && self.y.is_some() && self.width.is_some() && self.height.is_some()
    }

    pub fn normalize(&mut self) {
        let valid_coord =
            |value: Option<f32>| value.filter(|v| v.is_finite() && v.abs() <= 1_000_000.0);
        self.x = valid_coord(self.x);
        self.y = valid_coord(self.y);
        let valid_size = |value: Option<f32>, min: f32| {
            value
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(min, 32_768.0))
        };
        self.width = valid_size(self.width, MIN_WINDOW_WIDTH);
        self.height = valid_size(self.height, MIN_WINDOW_HEIGHT);
        if self.x.is_none() || self.y.is_none() {
            self.x = None;
            self.y = None;
        }
        if self.width.is_none() || self.height.is_none() {
            self.width = None;
            self.height = None;
        }
    }
}

/// Per-language editing defaults. Every field is optional so a language can
/// override only what it needs; `.editorconfig` still takes precedence for a
/// matching file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LanguageOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_size: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_tabs: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soft_wrap: Option<bool>,
}

/// A saved remote SSH host shown in the Remote picker. Connection credentials
/// are never stored here: authentication uses the user's ssh config, agent,
/// key files or the interactive askpass prompt.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RemoteHostConfig {
    /// Stable identifier used to keep selection state across renames.
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// ssh destination (`alias`, `user@host`, `host:port`, `user@host:port`).
    #[serde(default)]
    pub host: String,
    /// Optional port override appended as `:port`; kept separate so editing
    /// the address field stays simple.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Optional private key file passed with `ssh -i`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub identity_file: String,
    /// Folder opened by default when connecting (`~` means the remote home).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub default_dir: String,
    /// Remote upload directory for zpad-server; empty means `~/.zpad-server`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server_dir: String,
}

impl RemoteHostConfig {
    /// Display label: the user's name, or the host when unnamed.
    pub fn label(&self) -> &str {
        if self.name.trim().is_empty() {
            &self.host
        } else {
            &self.name
        }
    }
}

/// Per-language-server configuration from `lsp.servers` (keyed by program
/// name, for example `rust-analyzer`). `settings` answers the server's
/// `workspace/configuration` queries, `initialization_options` is sent in
/// the initialize request, and `env` is added to the server process.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LspServerConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initialization_options: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

impl LspServerConfig {
    pub fn is_empty(&self) -> bool {
        self.settings.is_none() && self.initialization_options.is_none() && self.env.is_empty()
    }
}

/// Every preference the rewrite persists. Field semantics mirror ZPad; the
/// schema is the rewrite's own, so it deliberately does not promise to read
/// or write the Go version's settings file.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,

    #[serde(default = "default_theme")]
    pub theme: String,
    /// Opacity of the acrylic background tint, 0–100%. Zero is crystal clear;
    /// 100 is fully opaque.
    #[serde(default = "default_background_tint_opacity")]
    pub background_tint_opacity: f32,
    #[serde(default)]
    pub language: String,

    #[serde(default)]
    pub font_family: String,
    #[serde(default = "default_font_size")]
    pub font_size: f32,
    #[serde(default = "default_line_height")]
    pub line_height: f32,
    /// normal | medium | semibold | bold
    #[serde(default = "default_font_weight")]
    pub font_weight: String,
    #[serde(default)]
    pub font_ligatures: bool,

    #[serde(default)]
    pub soft_wrap: bool,
    #[serde(default = "default_line_numbers")]
    pub line_numbers: String,
    #[serde(default = "default_tab_size")]
    pub tab_size: u32,
    #[serde(default)]
    pub use_tabs: bool,
    #[serde(default = "default_true")]
    pub indent_detect: bool,
    #[serde(default = "default_true")]
    pub show_guides: bool,
    /// Keep the current scope's enclosing lines pinned at the top.
    #[serde(default = "default_true")]
    pub sticky_scroll: bool,
    /// Enable code folding for editable text documents.
    #[serde(default = "default_true")]
    pub folding: bool,
    /// Gutter fold controls: `always`, `mouseover` or `never`.
    #[serde(default = "default_folding_controls")]
    pub folding_controls: String,
    /// Shade the first line of collapsed regions.
    #[serde(default = "default_true")]
    pub folding_highlight: bool,
    #[serde(default = "default_whitespace")]
    pub whitespace: String,
    /// Highlight zero-width and other invisible Unicode characters.
    /// Disabled by default.
    #[serde(default)]
    pub highlight_invisible: bool,
    /// Highlight lookalike Unicode characters from other scripts (for
    /// example Cyrillic `а`). Disabled by default.
    #[serde(default)]
    pub highlight_ambiguous: bool,
    /// Vertical and horizontal bracket pair guides: `off`, `active` (around
    /// the cursor) or `on` (every pair).
    #[serde(default = "default_bracket_pair_guides")]
    pub bracket_pair_guides: String,
    /// Show color swatches before colors in the text.
    #[serde(default = "default_true")]
    pub color_decorators: bool,
    /// Animate scrolling for reveals, cursor moves and wheel input.
    #[serde(default)]
    pub smooth_scrolling: bool,
    /// In overtype mode, pasting overwrites characters too.
    #[serde(default = "default_true")]
    pub overtype_on_paste: bool,
    /// Cursor shape in overtype mode: `block`, `line` or `underline`.
    #[serde(default = "default_overtype_cursor_style")]
    pub overtype_cursor_style: String,
    /// Render the final newline as a line number: `on`, `off` or `dimmed`.
    #[serde(default = "default_render_final_newline")]
    pub render_final_newline: String,
    /// Draw control characters as visible symbols.
    #[serde(default = "default_true")]
    pub render_control_characters: bool,
    /// Re-indent pasted lines to the cursor line.
    #[serde(default)]
    pub auto_indent_on_paste: bool,
    /// On Linux, middle-click paste and primary-selection copy.
    #[serde(default = "default_true")]
    pub selection_clipboard: bool,
    #[serde(default = "default_true")]
    pub auto_close: bool,
    /// Word-based autocomplete popup while typing.
    #[serde(default = "default_true")]
    pub word_completion: bool,
    /// Accept the best suggestion with Tab (and cycle with Tab/Shift+Tab).
    #[serde(default = "default_true")]
    pub tab_completion: bool,
    /// Ctrl/Cmd-click adds a cursor; Alt-click jumps to a definition.
    #[serde(default = "default_true")]
    pub ctrl_click_multi_cursor: bool,
    /// Make drag selections column selections. Alt-drag is always column
    /// selection; this extends it to normal mouse/Shift selections.
    #[serde(default)]
    pub column_selection: bool,
    /// Show Monaco's minimap/overview column.
    #[serde(default)]
    pub show_minimap: bool,
    #[serde(default)]
    pub vim_mode: bool,

    #[serde(default = "default_encoding")]
    pub default_encoding: String,
    #[serde(default = "default_eol")]
    pub default_line_ending: String,
    #[serde(default = "default_large_file_mb")]
    pub large_file_mb: u32,
    /// Files at or above this many MiB open in the read-only mmap view.
    #[serde(default = "default_large_file_view_mb")]
    pub large_file_view_mb: u32,
    /// Files at or above this size use the Qem editable huge-file engine.
    #[serde(default = "default_huge_file_mb")]
    pub huge_file_mb: u32,
    /// Save edited files after an idle period. Off by default.
    #[serde(default)]
    pub auto_save: bool,

    #[serde(default)]
    pub sidebar_open: bool,
    #[serde(default = "default_sidebar_width")]
    pub sidebar_width: f32,
    /// Last main-window bounds and maximized state.
    #[serde(default)]
    pub window: WindowState,
    #[serde(default)]
    pub show_hidden: bool,
    /// Most recently opened paths, newest first. Independent of the session
    /// so it survives when session restore is disabled.
    #[serde(default)]
    pub recent_files: Vec<String>,
    /// Recently opened workspace folders, newest first.
    #[serde(default)]
    pub recent_dirs: Vec<String>,
    /// Unix seconds for each recent path, used for relative timestamps.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub recent_times: BTreeMap<String, u64>,
    /// Recently executed search queries, newest first.
    #[serde(default)]
    pub search_history: Vec<String>,
    /// Recently used replacement strings, newest first.
    #[serde(default)]
    pub replace_history: Vec<String>,
    /// Recently executed command ids, newest first, for command palette ranking.
    #[serde(default)]
    pub recent_commands: Vec<String>,
    #[serde(default = "default_true")]
    pub restore_session: bool,
    #[serde(default = "default_true")]
    pub confirm_close: bool,
    #[serde(default = "default_true")]
    pub preview_tabs: bool,
    #[serde(default = "default_true")]
    pub keep_unsaved: bool,
    #[serde(default = "default_true")]
    pub usage_stats: bool,

    #[serde(default = "default_true")]
    pub image_paste: bool,
    #[serde(default = "default_image_store")]
    pub image_store: String,
    #[serde(default = "default_image_dir_mode")]
    pub image_dir_mode: String,
    #[serde(default)]
    pub image_dir: String,
    #[serde(default)]
    pub image_token: String,
    #[serde(default)]
    pub image_album_id: i64,
    #[serde(default)]
    pub image_compress: bool,
    #[serde(default)]
    pub image_notice_shown: bool,

    /// Keep compressed previous versions before manual saves and workspace
    /// replacements.
    #[serde(default = "default_true")]
    pub local_history: bool,
    #[serde(default = "default_history_max_versions")]
    pub history_max_versions: u32,
    #[serde(default = "default_history_retention_days")]
    pub history_retention_days: u32,
    #[serde(default = "default_history_max_total_mb")]
    pub history_max_total_mb: u32,
    #[serde(default = "default_history_max_file_mb")]
    pub history_max_file_mb: u32,
    /// Enable external formatter integration (manual formatting and format on
    /// save). When off, formatter commands are not run.
    #[serde(default = "default_true")]
    pub format_enabled: bool,
    /// Run the configured formatter before a manual save.
    #[serde(default)]
    pub format_on_save: bool,
    /// Language id -> formatter selection: `auto`, `off`, a preset id (for
    /// example `prettier`, `black`, `ruff`, `rustfmt`) or `custom`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub formatter_tools: BTreeMap<String, String>,
    /// Language id -> argv used for `custom` formatters. `{path}`, `{file}`,
    /// `{name}`, `{temp-file}` and `{rust-edition}` are expanded in arguments.
    #[serde(default = "default_formatters")]
    pub formatters: BTreeMap<String, Vec<String>>,
    #[serde(default = "default_language_overrides")]
    pub language_overrides: BTreeMap<String, LanguageOverride>,

    /// Start the language server module on launch (default off). The toolbar
    /// LSP button and `LSP: Toggle Language Servers` enable it for a session.
    #[serde(default)]
    pub lsp_enabled: bool,
    /// Show inlay hints (inferred types and parameter names) from language
    /// servers. Editor-level switch independent of the LSP module.
    #[serde(default = "default_true")]
    pub lsp_inlay_hints: bool,
    /// Seconds to wait for a server's initialize handshake.
    #[serde(default = "default_lsp_initialize_timeout")]
    pub lsp_initialize_timeout: u64,
    /// Language id -> language server command lines (run in order). An empty
    /// list disables language servers for that language; a missing entry
    /// selects the first installed built-in server automatically.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lsp_commands: BTreeMap<String, Vec<String>>,
    /// Program name -> server options.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lsp_servers: BTreeMap<String, LspServerConfig>,

    /// Action id -> accelerator. A missing action keeps its default; an
    /// empty string disables it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub shortcuts: BTreeMap<String, String>,

    /// Saved remote SSH hosts (Remote picker).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote_hosts: Vec<RemoteHostConfig>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            theme: default_theme(),
            background_tint_opacity: default_background_tint_opacity(),
            language: String::new(),
            font_family: String::new(),
            font_size: default_font_size(),
            line_height: default_line_height(),
            font_weight: default_font_weight(),
            font_ligatures: false,
            soft_wrap: false,
            line_numbers: default_line_numbers(),
            tab_size: default_tab_size(),
            use_tabs: false,
            indent_detect: true,
            show_guides: true,
            sticky_scroll: true,
            folding: true,
            folding_controls: default_folding_controls(),
            folding_highlight: true,
            whitespace: default_whitespace(),
            highlight_invisible: false,
            highlight_ambiguous: false,
            bracket_pair_guides: default_bracket_pair_guides(),
            color_decorators: true,
            smooth_scrolling: false,
            overtype_on_paste: true,
            overtype_cursor_style: default_overtype_cursor_style(),
            render_final_newline: default_render_final_newline(),
            render_control_characters: true,
            auto_indent_on_paste: false,
            selection_clipboard: true,
            auto_close: true,
            word_completion: true,
            tab_completion: true,
            ctrl_click_multi_cursor: true,
            column_selection: false,
            show_minimap: false,
            vim_mode: false,
            default_encoding: default_encoding(),
            default_line_ending: default_eol(),
            large_file_mb: default_large_file_mb(),
            large_file_view_mb: default_large_file_view_mb(),
            huge_file_mb: default_huge_file_mb(),
            auto_save: false,
            sidebar_open: false,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            window: WindowState::default(),
            show_hidden: false,
            recent_files: Vec::new(),
            recent_dirs: Vec::new(),
            recent_times: BTreeMap::new(),
            search_history: Vec::new(),
            replace_history: Vec::new(),
            recent_commands: Vec::new(),
            restore_session: true,
            confirm_close: true,
            preview_tabs: true,
            keep_unsaved: true,
            usage_stats: true,
            image_paste: true,
            image_store: default_image_store(),
            image_dir_mode: default_image_dir_mode(),
            image_dir: String::new(),
            image_token: String::new(),
            image_album_id: 0,
            image_compress: false,
            image_notice_shown: false,
            local_history: true,
            history_max_versions: default_history_max_versions(),
            history_retention_days: default_history_retention_days(),
            history_max_total_mb: default_history_max_total_mb(),
            history_max_file_mb: default_history_max_file_mb(),
            format_enabled: true,
            format_on_save: false,
            formatter_tools: BTreeMap::new(),
            formatters: default_formatters(),
            language_overrides: default_language_overrides(),
            lsp_enabled: false,
            lsp_inlay_hints: true,
            lsp_initialize_timeout: default_lsp_initialize_timeout(),
            lsp_commands: BTreeMap::new(),
            lsp_servers: BTreeMap::new(),
            shortcuts: BTreeMap::new(),
            remote_hosts: Vec::new(),
        }
    }
}

pub const DEFAULT_HISTORY_MAX_VERSIONS: u32 = 20;
pub const DEFAULT_HISTORY_RETENTION_DAYS: u32 = 30;
pub const DEFAULT_HISTORY_MAX_TOTAL_MB: u32 = 2048;
pub const DEFAULT_HISTORY_MAX_FILE_MB: u32 = 16;

fn default_history_max_versions() -> u32 {
    DEFAULT_HISTORY_MAX_VERSIONS
}
fn default_history_retention_days() -> u32 {
    DEFAULT_HISTORY_RETENTION_DAYS
}
fn default_history_max_total_mb() -> u32 {
    DEFAULT_HISTORY_MAX_TOTAL_MB
}
fn default_history_max_file_mb() -> u32 {
    DEFAULT_HISTORY_MAX_FILE_MB
}

/// Default custom/legacy formatter commands. New installations use automatic
/// preset detection instead, so this map starts empty; custom commands remain
/// available under `formatter_tools[language] = "custom"`.
pub fn default_formatters() -> BTreeMap<String, Vec<String>> {
    BTreeMap::new()
}

/// The hard-coded formatter table shipped before automatic preset detection
/// (version 1 settings). Used only to migrate old settings files so those
/// entries fall back to the new automatic formatter selection.
fn legacy_default_formatters() -> BTreeMap<String, Vec<String>> {
    let mut map = BTreeMap::new();
    let mut put = |id: &str, argv: Vec<&str>| {
        map.insert(
            id.to_string(),
            argv.into_iter().map(str::to_string).collect(),
        );
    };
    put(
        "rust",
        vec!["rustfmt", "--emit", "stdout", "--edition", "2021"],
    );
    put("go", vec!["gofmt"]);
    put("python", vec!["black", "-q", "-"]);
    put("c", vec!["clang-format", "--assume-filename={name}"]);
    put("cpp", vec!["clang-format", "--assume-filename={name}"]);
    put("java", vec!["clang-format", "--assume-filename={name}"]);
    put("javascript", vec!["prettier", "--stdin-filepath", "{path}"]);
    put("typescript", vec!["prettier", "--stdin-filepath", "{path}"]);
    put(
        "typescriptreact",
        vec!["prettier", "--stdin-filepath", "{path}"],
    );
    put("json", vec!["prettier", "--stdin-filepath", "{path}"]);
    put("yaml", vec!["prettier", "--stdin-filepath", "{path}"]);
    put("toml", vec!["prettier", "--stdin-filepath", "{path}"]);
    put("markdown", vec!["prettier", "--stdin-filepath", "{path}"]);
    put("html", vec!["prettier", "--stdin-filepath", "{path}"]);
    put("css", vec!["prettier", "--stdin-filepath", "{path}"]);
    put("shell", vec!["shfmt"]);
    put("sql", vec!["sqlfmt", "-"]);
    put("xml", vec!["xmllint", "--format", "-"]);
    map
}

pub fn default_language_overrides() -> BTreeMap<String, LanguageOverride> {
    let mut map = BTreeMap::new();
    let spaces = |size: u32| LanguageOverride {
        tab_size: Some(size),
        use_tabs: Some(false),
        soft_wrap: None,
    };
    for id in [
        "rust",
        "go",
        "python",
        "c",
        "cpp",
        "java",
        "kotlin",
        "swift",
        "dart",
        "csharp",
        "php",
        "lua",
        "ruby",
        "sql",
        "zig",
        "protobuf",
        "graphql",
        "hcl",
        "nix",
        "dockerfile",
        "shell",
        "r",
    ] {
        map.insert(id.to_string(), spaces(4));
    }
    map.insert(
        "makefile".into(),
        LanguageOverride {
            tab_size: Some(4),
            use_tabs: Some(true),
            soft_wrap: None,
        },
    );
    for id in ["json", "yaml", "toml", "html", "css", "xml", "ini"] {
        map.insert(id.to_string(), spaces(2));
    }
    map.insert(
        "markdown".into(),
        LanguageOverride {
            tab_size: None,
            use_tabs: None,
            soft_wrap: Some(true),
        },
    );
    map
}

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}
fn default_theme() -> String {
    "system".into()
}
pub const DEFAULT_BACKGROUND_TINT_OPACITY: f32 = 75.0;
fn default_background_tint_opacity() -> f32 {
    DEFAULT_BACKGROUND_TINT_OPACITY
}
fn default_font_size() -> f32 {
    13.0
}
fn default_line_height() -> f32 {
    1.5
}
fn default_font_weight() -> String {
    "normal".into()
}
fn default_line_numbers() -> String {
    "absolute".into()
}
fn default_tab_size() -> u32 {
    4
}
fn default_whitespace() -> String {
    "selection".into()
}

fn default_folding_controls() -> String {
    "always".into()
}
fn default_bracket_pair_guides() -> String {
    "off".into()
}
fn default_render_final_newline() -> String {
    "dimmed".into()
}
fn default_overtype_cursor_style() -> String {
    "block".into()
}
fn default_encoding() -> String {
    "utf-8".into()
}
fn default_eol() -> String {
    "\n".into()
}
fn default_large_file_mb() -> u32 {
    20
}
fn default_large_file_view_mb() -> u32 {
    DEFAULT_LARGE_FILE_VIEW_MB
}
fn default_huge_file_mb() -> u32 {
    DEFAULT_HUGE_FILE_MB
}
fn default_sidebar_width() -> f32 {
    DEFAULT_SIDEBAR_WIDTH
}
fn default_image_store() -> String {
    "local".into()
}
fn default_image_dir_mode() -> String {
    "app".into()
}
pub const DEFAULT_LSP_INITIALIZE_TIMEOUT: u64 = 15;
pub const MIN_LSP_INITIALIZE_TIMEOUT: u64 = 5;
pub const MAX_LSP_INITIALIZE_TIMEOUT: u64 = 600;

fn default_lsp_initialize_timeout() -> u64 {
    DEFAULT_LSP_INITIALIZE_TIMEOUT
}

fn default_true() -> bool {
    true
}

pub fn path(dir: &Path) -> PathBuf {
    dir.join(FILE_NAME)
}

/// Reads `dir/settings.json`. A missing file gives defaults. A corrupt file
/// is copied to `settings.json.bak` and defaults are returned, so a hand
/// edit cannot stop the app from starting.
pub fn load(dir: &Path) -> Settings {
    let path = path(dir);
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Settings::default(),
        Err(err) => {
            tracing::warn!(path = %path.display(), %err, "cannot read settings");
            return Settings::default();
        }
    };
    match serde_json::from_slice::<Settings>(&data) {
        Ok(mut settings) => {
            settings.normalize();
            settings
        }
        Err(err) => {
            tracing::warn!(path = %path.display(), %err, "invalid settings, using defaults");
            let _ = fs::write(path.with_extension("json.bak"), &data);
            Settings::default()
        }
    }
}

/// Writes the settings atomically with the private mode they deserve: the
/// file can hold an ImgURL token.
pub fn save(dir: &Path, settings: &Settings) -> Result<()> {
    let mut settings = settings.clone();
    settings.normalize();
    let mut data = serde_json::to_vec_pretty(&settings).context("serialize settings")?;
    data.push(b'\n');
    write_atomic(&path(dir), &data, 0o600)
}

/// Writes defaults only when the file does not exist yet, so a first launch
/// leaves an inspectable settings file behind.
pub fn ensure(dir: &Path, settings: &Settings) -> Result<()> {
    let path = path(dir);
    if path.exists() {
        return Ok(());
    }
    save(dir, settings)
}

impl Settings {
    pub fn normalize(&mut self) {
        let loaded_schema = self.schema_version;
        if self.schema_version == 0 {
            self.schema_version = SCHEMA_VERSION;
        }
        if loaded_schema < 2 {
            // Version 1 materialized the hard-coded formatter table into
            // every settings file. Drop those exact defaults so the new
            // automatic preset/project detection applies; user-customized
            // commands are preserved.
            let legacy = legacy_default_formatters();
            self.formatters
                .retain(|language, argv| legacy.get(language) != Some(argv));
        }
        self.schema_version = SCHEMA_VERSION;
        if self.theme.is_empty() {
            self.theme = default_theme();
        }
        if !self.background_tint_opacity.is_finite() {
            self.background_tint_opacity = default_background_tint_opacity();
        }
        self.background_tint_opacity = self.background_tint_opacity.clamp(0.0, 100.0);
        if !matches!(self.language.as_str(), "" | "zh-Hans" | "en") {
            self.language.clear();
        }
        if !(10.0..=28.0).contains(&self.font_size) {
            self.font_size = default_font_size();
        }
        if !(1.2..=2.0).contains(&self.line_height) {
            self.line_height = default_line_height();
        }
        self.window.normalize();
        self.font_family = self.font_family.trim().to_string();
        if !matches!(
            self.font_weight.as_str(),
            "normal" | "medium" | "semibold" | "bold"
        ) {
            self.font_weight = default_font_weight();
        }
        if !matches!(self.line_numbers.as_str(), "absolute" | "relative" | "off") {
            self.line_numbers = default_line_numbers();
        }
        if !matches!(
            self.folding_controls.as_str(),
            "always" | "mouseover" | "never"
        ) {
            self.folding_controls = default_folding_controls();
        }
        if !matches!(self.tab_size, 2 | 4 | 8) {
            self.tab_size = default_tab_size();
        }
        if !matches!(
            self.whitespace.as_str(),
            "selection" | "none" | "all" | "trailing"
        ) {
            self.whitespace = default_whitespace();
        }
        if !matches!(self.bracket_pair_guides.as_str(), "off" | "active" | "on") {
            self.bracket_pair_guides = default_bracket_pair_guides();
        }
        if !matches!(self.render_final_newline.as_str(), "on" | "off" | "dimmed") {
            self.render_final_newline = default_render_final_newline();
        }
        if !matches!(
            self.overtype_cursor_style.as_str(),
            "block" | "line" | "underline"
        ) {
            self.overtype_cursor_style = default_overtype_cursor_style();
        }
        if !matches!(
            self.default_encoding.as_str(),
            "utf-8" | "utf-8-bom" | "utf-16le" | "utf-16be" | "gbk" | "gb18030" | "big5"
        ) {
            self.default_encoding = default_encoding();
        }
        if !matches!(self.default_line_ending.as_str(), "\n" | "\r\n" | "\r") {
            self.default_line_ending = default_eol();
        }
        if !matches!(self.large_file_mb, 10 | 20 | 50) {
            self.large_file_mb = default_large_file_mb();
        }
        if !(MIN_LARGE_FILE_VIEW_MB..=MAX_LARGE_FILE_VIEW_MB).contains(&self.large_file_view_mb) {
            self.large_file_view_mb = default_large_file_view_mb();
        }
        // Keep the virtual view at or below the read-only rope threshold:
        // above it the document could only be opened read-only anyway.
        let aligned = (max_file_bytes(self.large_file_mb) >> 20) as u32;
        if self.large_file_view_mb > aligned {
            self.large_file_view_mb = aligned.max(MIN_LARGE_FILE_VIEW_MB);
        }
        if !(MIN_HUGE_FILE_MB..=MAX_HUGE_FILE_MB).contains(&self.huge_file_mb) {
            self.huge_file_mb = default_huge_file_mb();
        }
        if !matches!(self.image_store.as_str(), "local" | "imgurl") {
            self.image_store = default_image_store();
        }
        if !matches!(self.image_dir_mode.as_str(), "app" | "document" | "custom") {
            self.image_dir_mode = default_image_dir_mode();
        }
        self.image_dir = self.image_dir.trim().to_string();
        if self.image_dir_mode == "custom" && self.image_dir.is_empty() {
            self.image_dir_mode = default_image_dir_mode();
        }
        self.image_token = self.image_token.trim().to_string();
        if self.image_album_id < 0 {
            self.image_album_id = 0;
        }
        self.sidebar_width = clamp_sidebar_width(self.sidebar_width);
        self.history_max_versions = self.history_max_versions.clamp(1, 200);
        self.history_retention_days = self.history_retention_days.clamp(1, 3650);
        self.history_max_total_mb = self.history_max_total_mb.clamp(16, 65_536);
        self.history_max_file_mb = self.history_max_file_mb.clamp(1, 200);
        let mut formatters = BTreeMap::new();
        for (language, argv) in std::mem::take(&mut self.formatters) {
            let language = language.trim().to_ascii_lowercase();
            let mut argv: Vec<String> =
                argv.into_iter().map(|arg| arg.trim().to_string()).collect();
            if let Some(first) = argv.first_mut() {
                *first = first.trim().to_string();
            }
            if !language.is_empty() && argv.first().is_some_and(|arg| !arg.is_empty()) {
                formatters.insert(language, argv);
            }
        }
        self.formatters = formatters;
        let mut tools = BTreeMap::new();
        for (language, choice) in std::mem::take(&mut self.formatter_tools) {
            let language = language.trim().to_ascii_lowercase();
            let choice = choice.trim().to_ascii_lowercase();
            if language.is_empty() || choice.is_empty() {
                continue;
            }
            if matches!(choice.as_str(), "auto" | "off" | "custom") {
                tools.insert(language, choice);
            } else if crate::formatter::preset_by_id(&choice)
                .is_some_and(|preset| preset.supports(&language))
            {
                tools.insert(language, choice);
            }
        }
        tools.retain(|language, choice| {
            choice != crate::formatter::CHOICE_CUSTOM || self.formatters.contains_key(language)
        });
        self.formatter_tools = tools;
        let mut overrides = BTreeMap::new();
        for (language, mut value) in std::mem::take(&mut self.language_overrides) {
            let language = language.trim().to_ascii_lowercase();
            if !language.is_empty() {
                if let Some(size) = value.tab_size
                    && !(1..=16).contains(&size)
                {
                    value.tab_size = None;
                }
                overrides.insert(language, value);
            }
        }
        self.language_overrides = overrides;
        if !(MIN_LSP_INITIALIZE_TIMEOUT..=MAX_LSP_INITIALIZE_TIMEOUT)
            .contains(&self.lsp_initialize_timeout)
        {
            self.lsp_initialize_timeout = DEFAULT_LSP_INITIALIZE_TIMEOUT;
        }
        let mut lsp_commands = BTreeMap::new();
        for (language, commands) in std::mem::take(&mut self.lsp_commands) {
            let language = language.trim().to_ascii_lowercase();
            if language.is_empty() {
                continue;
            }
            let commands: Vec<String> = commands
                .into_iter()
                .map(|command| command.trim().to_string())
                .filter(|command| !command.is_empty())
                .collect();
            // Keep an empty list: it explicitly disables servers for this
            // language (Winc's `false`/empty-list convention).
            lsp_commands.insert(language, commands);
        }
        self.lsp_commands = lsp_commands;
        let mut lsp_servers = BTreeMap::new();
        for (name, mut config) in std::mem::take(&mut self.lsp_servers) {
            let name = name.trim().to_string();
            if name.is_empty() {
                continue;
            }
            config.env = std::mem::take(&mut config.env)
                .into_iter()
                .filter_map(|(key, value)| {
                    let key = key.trim().to_string();
                    (!key.is_empty()).then_some((key, value))
                })
                .collect();
            if !config.is_empty() {
                lsp_servers.insert(name, config);
            }
        }
        self.lsp_servers = lsp_servers;
        normalize_string_list(&mut self.recent_files, MAX_RECENT_FILES);
        normalize_string_list(&mut self.recent_dirs, MAX_RECENT_FILES.min(10));
        self.recent_times
            .retain(|path, _| self.recent_files.contains(path) || self.recent_dirs.contains(path));
        normalize_string_list(&mut self.search_history, MAX_SEARCH_HISTORY);
        normalize_string_list(&mut self.replace_history, MAX_REPLACE_HISTORY);
        normalize_string_list(&mut self.recent_commands, MAX_RECENT_COMMANDS);
        let mut seen_ids = std::collections::HashSet::new();
        let mut hosts = Vec::new();
        for mut host in std::mem::take(&mut self.remote_hosts) {
            host.id = host.id.trim().to_string();
            host.name = host.name.trim().to_string();
            host.host = host.host.trim().to_string();
            host.identity_file = host.identity_file.trim().to_string();
            host.default_dir = host.default_dir.trim().to_string();
            host.server_dir = host.server_dir.trim().to_string();
            if host.port == Some(0) {
                host.port = None;
            }
            if host.host.is_empty()
                || host.host.starts_with('-')
                || host.host.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                continue;
            }
            if host.id.is_empty() {
                host.id = format!("host-{}", hosts.len() + 1);
            }
            if !seen_ids.insert(host.id.clone()) {
                continue;
            }
            hosts.push(host);
        }
        self.remote_hosts = hosts;
    }

    fn now_unix_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0)
    }

    /// Moves `path` to the front of the recent-files list.
    pub fn record_recent(&mut self, path: &Path) {
        let path = path.display().to_string();
        self.recent_files.retain(|item| item != &path);
        self.recent_files.insert(0, path.clone());
        self.recent_files.truncate(MAX_RECENT_FILES);
        self.recent_times.insert(path, Self::now_unix_secs());
    }

    /// Moves a workspace directory to the front of the recent-folders list.
    pub fn record_recent_dir(&mut self, path: &Path) {
        let path = path.display().to_string();
        self.recent_dirs.retain(|item| item != &path);
        self.recent_dirs.insert(0, path.clone());
        self.recent_dirs.truncate(MAX_RECENT_FILES.min(10));
        self.recent_times.insert(path, Self::now_unix_secs());
    }

    pub fn recent_time(&self, path: &str) -> Option<u64> {
        self.recent_times.get(path).copied()
    }

    pub fn remove_recent_file(&mut self, path: &str) {
        self.recent_files.retain(|item| item != path);
        self.recent_times.remove(path);
    }

    pub fn remove_recent_dir(&mut self, path: &str) {
        self.recent_dirs.retain(|item| item != path);
        self.recent_times.remove(path);
    }

    pub fn clear_recent(&mut self) {
        self.recent_files.clear();
        self.recent_dirs.clear();
        self.recent_times.clear();
    }

    /// Moves `query` to the front of the search-history list.
    pub fn record_search(&mut self, query: &str) {
        let query = query.trim();
        if query.is_empty() {
            return;
        }
        self.search_history.retain(|item| item != query);
        self.search_history.insert(0, query.to_string());
        self.search_history.truncate(MAX_SEARCH_HISTORY);
    }

    /// Moves a replacement string to the front of its history.
    pub fn record_replace(&mut self, replacement: &str) {
        if replacement.is_empty() {
            return;
        }
        self.replace_history.retain(|item| item != replacement);
        self.replace_history.insert(0, replacement.to_string());
        self.replace_history.truncate(MAX_REPLACE_HISTORY);
    }

    /// Moves a command id to the front of the command palette recents.
    /// Returns whether the list changed, so callers avoid a redundant write.
    pub fn record_command(&mut self, id: &str) -> bool {
        if id.is_empty() || self.recent_commands.first().is_some_and(|item| item == id) {
            return false;
        }
        self.recent_commands.retain(|item| item != id);
        self.recent_commands.insert(0, id.to_string());
        self.recent_commands.truncate(MAX_RECENT_COMMANDS);
        true
    }

    pub fn language_override(&self, id: Option<&str>) -> Option<&LanguageOverride> {
        let id = id?.trim().to_ascii_lowercase();
        self.language_overrides.get(&id)
    }

    pub fn history_limits(&self) -> crate::history::Limits {
        crate::history::Limits {
            max_file_bytes: u64::from(self.history_max_file_mb) << 20,
            max_versions: self.history_max_versions as usize,
            retention_secs: u64::from(self.history_retention_days) * 86_400,
            max_total_bytes: u64::from(self.history_max_total_mb) << 20,
        }
    }
}

fn normalize_string_list(items: &mut Vec<String>, max: usize) {
    let mut seen = std::collections::HashSet::new();
    items.retain(|item| {
        let item = item.trim();
        !item.is_empty() && seen.insert(item.to_string())
    });
    for item in items.iter_mut() {
        *item = item.trim().to_string();
    }
    items.truncate(max);
}

/// The configured large-file threshold in bytes: files past it open
/// read-only. 0 and other out-of-range values mean 20 MB.
pub fn max_file_bytes(large_file_mb: u32) -> u64 {
    let mb = if matches!(large_file_mb, 10 | 20 | 50) {
        large_file_mb
    } else {
        20
    };
    u64::from(mb) << 20
}

/// Threshold for the Qem editable huge-file engine.
pub fn huge_file_bytes(mb: u32) -> u64 {
    u64::from(mb.clamp(MIN_HUGE_FILE_MB, MAX_HUGE_FILE_MB)) << 20
}

/// Threshold for the read-only mmap virtual view. Values written by an older
/// or hand-edited file are normalized before this is called.
pub fn large_file_view_bytes(large_file_view_mb: u32) -> u64 {
    let mb = if (MIN_LARGE_FILE_VIEW_MB..=MAX_LARGE_FILE_VIEW_MB).contains(&large_file_view_mb) {
        large_file_view_mb
    } else {
        DEFAULT_LARGE_FILE_VIEW_MB
    };
    u64::from(mb) << 20
}

pub fn clamp_sidebar_width(width: f32) -> f32 {
    if width <= 0.0 {
        DEFAULT_SIDEBAR_WIDTH
    } else {
        width.clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_gives_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let settings = load(dir.path());
        assert_eq!(settings.theme, "system");
        assert_eq!(settings.background_tint_opacity, 75.0);
        assert!(settings.format_enabled);
        assert!(settings.formatter_tools.is_empty());
        assert!(settings.formatters.is_empty());
        assert_eq!(settings.font_size, 13.0);
        assert_eq!(settings.large_file_view_mb, 20);
        assert!(!settings.highlight_invisible);
        assert!(settings.keep_unsaved);
    }

    #[test]
    fn missing_fields_keep_defaults() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(path(dir.path()), br#"{"theme":"dark"}"#).unwrap();
        let settings = load(dir.path());
        assert_eq!(settings.theme, "dark");
        assert_eq!(settings.tab_size, 4);
        assert!(settings.indent_detect);
        assert!(settings.folding);
        assert_eq!(settings.folding_controls, "always");
        assert!(settings.folding_highlight);
        assert_eq!(settings.bracket_pair_guides, "off");
        assert!(settings.color_decorators);
        assert!(!settings.smooth_scrolling);
        assert!(settings.overtype_on_paste);
        assert_eq!(settings.overtype_cursor_style, "block");
        assert_eq!(settings.render_final_newline, "dimmed");
        assert!(settings.render_control_characters);
        assert!(!settings.highlight_ambiguous);
        assert!(!settings.auto_indent_on_paste);
        assert!(settings.selection_clipboard);
    }

    #[test]
    fn background_tint_opacity_is_clamped() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(path(dir.path()), br#"{"backgroundTintOpacity": 250}"#).unwrap();
        assert_eq!(load(dir.path()).background_tint_opacity, 100.0);
        fs::write(path(dir.path()), br#"{"backgroundTintOpacity": -12}"#).unwrap();
        assert_eq!(load(dir.path()).background_tint_opacity, 0.0);
        let mut settings = Settings {
            background_tint_opacity: f32::NAN,
            ..Settings::default()
        };
        settings.normalize();
        assert_eq!(settings.background_tint_opacity, 75.0);
        let settings = Settings {
            background_tint_opacity: 42.5,
            ..Settings::default()
        };
        save(dir.path(), &settings).unwrap();
        assert_eq!(load(dir.path()).background_tint_opacity, 42.5);
    }

    #[test]
    fn lsp_settings_defaults_and_normalize() {
        let dir = tempfile::tempdir().unwrap();
        let defaults = load(dir.path());
        assert!(!defaults.lsp_enabled);
        assert!(defaults.lsp_inlay_hints);
        assert_eq!(defaults.lsp_initialize_timeout, 15);
        assert!(defaults.lsp_commands.is_empty());
        assert!(defaults.lsp_servers.is_empty());

        fs::write(
            path(dir.path()),
            r#"{
                "lspEnabled": true,
                "lspInlayHints": false,
                "lspInitializeTimeout": 1,
                "lspCommands": {
                    "RUST": [" rust-analyzer ", "  "],
                    "Python": [""],
                    "": ["x"]
                },
                "lspServers": {
                    " rust-analyzer ": {
                        "settings": {"rust-analyzer": {"check": {"command": "clippy"}}},
                        "initializationOptions": {"cargo": {"allFeatures": true}},
                        "env": {"RUST_LOG": "info", " ": "ignored"}
                    },
                    "empty": {}
                }
            }"#,
        )
        .unwrap();
        let loaded = load(dir.path());
        assert!(loaded.lsp_enabled);
        assert!(!loaded.lsp_inlay_hints);
        assert_eq!(loaded.lsp_initialize_timeout, 15);
        assert_eq!(
            loaded.lsp_commands.get("rust").unwrap(),
            &vec!["rust-analyzer".to_string()]
        );
        assert_eq!(loaded.lsp_commands.get("python").unwrap().len(), 0);
        assert!(!loaded.lsp_commands.contains_key(""));
        let server = loaded.lsp_servers.get("rust-analyzer").unwrap();
        assert_eq!(
            server.settings.as_ref().unwrap()["rust-analyzer"]["check"]["command"],
            "clippy"
        );
        assert_eq!(
            server.initialization_options.as_ref().unwrap()["cargo"]["allFeatures"],
            true
        );
        assert_eq!(server.env.get("RUST_LOG").map(String::as_str), Some("info"));
        assert_eq!(server.env.len(), 1);
        assert!(!loaded.lsp_servers.contains_key("empty"));

        save(dir.path(), &loaded).unwrap();
        let text = fs::read_to_string(path(dir.path())).unwrap();
        assert!(text.contains("\"lspEnabled\": true"));
        assert!(text.contains("lspInitializeTimeout"));
        let reloaded = load(dir.path());
        assert_eq!(reloaded.lsp_commands, loaded.lsp_commands);
        assert_eq!(reloaded.lsp_servers, loaded.lsp_servers);
    }

    #[test]
    fn formatter_settings_migrate_and_normalize() {
        let dir = tempfile::tempdir().unwrap();
        let old_default_rust = vec![
            "rustfmt".to_string(),
            "--emit".to_string(),
            "stdout".to_string(),
            "--edition".to_string(),
            "2021".to_string(),
        ];
        let legacy = serde_json::json!({
            "schemaVersion": 1,
            "formatters": {
                "rust": old_default_rust,
                "python": ["myfmt", "--stdin"],
                "go": ["gofmt"]
            },
            "formatterTools": {
                "RUST": " Rustfmt ",
                "python": "custom",
                "javascript": "prettier",
                "json": "jq",
                "shell": "off",
                "ruby": "custom",
                "typescript": "bogus"
            }
        });
        fs::write(path(dir.path()), legacy.to_string()).unwrap();
        let loaded = load(dir.path());
        assert_eq!(loaded.schema_version, 2);
        // Exact legacy defaults are dropped so automatic detection applies.
        assert!(!loaded.formatters.contains_key("rust"));
        assert!(!loaded.formatters.contains_key("go"));
        // User-defined custom commands survive.
        assert_eq!(
            loaded.formatters.get("python").unwrap(),
            &vec!["myfmt".to_string(), "--stdin".to_string()]
        );
        assert_eq!(loaded.formatter_tools.get("python").map(String::as_str), Some("custom"));
        assert_eq!(loaded.formatter_tools.get("rust").map(String::as_str), Some("rustfmt"));
        assert_eq!(loaded.formatter_tools.get("javascript").map(String::as_str), Some("prettier"));
        assert_eq!(loaded.formatter_tools.get("json").map(String::as_str), Some("jq"));
        assert_eq!(loaded.formatter_tools.get("shell").map(String::as_str), Some("off"));
        // Presets that do not support the language and custom choices without
        // a saved command are removed.
        assert!(!loaded.formatter_tools.contains_key("ruby"));
        assert!(!loaded.formatter_tools.contains_key("typescript"));
        assert!(loaded.format_enabled);

        save(dir.path(), &loaded).unwrap();
        let text = fs::read_to_string(path(dir.path())).unwrap();
        assert!(text.contains("\"schemaVersion\": 2"));
        assert!(!text.contains("--emit"));
        assert_eq!(load(dir.path()).formatter_tools, loaded.formatter_tools);
    }

    #[test]
    fn format_enabled_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            format_enabled: false,
            ..Settings::default()
        };
        save(dir.path(), &settings).unwrap();
        assert!(!load(dir.path()).format_enabled);
    }

    #[test]
    fn corrupt_file_is_backed_up() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(path(dir.path()), b"{not json").unwrap();
        let settings = load(dir.path());
        assert_eq!(settings.theme, "system");
        assert!(dir.path().join("settings.json.bak").exists());
    }

    #[test]
    fn round_trips_and_normalizes() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            font_size: 99.0,
            sidebar_width: 10.0,
            line_numbers: "bogus".into(),
            folding_controls: "bogus".into(),
            bracket_pair_guides: "bogus".into(),
            render_final_newline: "bogus".into(),
            overtype_cursor_style: "bogus".into(),
            ..Settings::default()
        };
        save(dir.path(), &settings).unwrap();
        let loaded = load(dir.path());
        assert_eq!(loaded.font_size, 13.0);
        assert_eq!(loaded.sidebar_width, MIN_SIDEBAR_WIDTH);
        assert_eq!(loaded.line_numbers, "absolute");
        assert_eq!(loaded.folding_controls, "always");
        assert_eq!(loaded.bracket_pair_guides, "off");
        assert_eq!(loaded.render_final_newline, "dimmed");
        assert_eq!(loaded.overtype_cursor_style, "block");
        assert_eq!(Settings::default().default_encoding, "utf-8");

        let settings = Settings {
            default_encoding: "gbk".into(),
            font_family: "DejaVu Sans Mono".into(),
            font_weight: "semibold".into(),
            font_ligatures: true,
            highlight_invisible: true,
            highlight_ambiguous: true,
            bracket_pair_guides: "on".into(),
            color_decorators: false,
            smooth_scrolling: true,
            overtype_on_paste: false,
            overtype_cursor_style: "underline".into(),
            render_final_newline: "off".into(),
            render_control_characters: false,
            auto_indent_on_paste: true,
            selection_clipboard: false,
            large_file_view_mb: 80,
            ..Settings::default()
        };
        save(dir.path(), &settings).unwrap();
        let loaded = load(dir.path());
        assert_eq!(loaded.default_encoding, "gbk");
        assert_eq!(loaded.font_family, "DejaVu Sans Mono");
        assert_eq!(loaded.font_weight, "semibold");
        assert!(loaded.font_ligatures);
        assert!(loaded.highlight_invisible);
        assert!(loaded.highlight_ambiguous);
        assert_eq!(loaded.bracket_pair_guides, "on");
        assert!(!loaded.color_decorators);
        assert!(loaded.smooth_scrolling);
        assert!(!loaded.overtype_on_paste);
        assert_eq!(loaded.overtype_cursor_style, "underline");
        assert_eq!(loaded.render_final_newline, "off");
        assert!(!loaded.render_control_characters);
        assert!(loaded.auto_indent_on_paste);
        assert!(!loaded.selection_clipboard);
        assert_eq!(loaded.large_file_view_mb, 20); // clamped to the read-only threshold
        assert_eq!(large_file_view_bytes(50), 50 << 20);
        assert_eq!(large_file_view_bytes(80), 80 << 20);
        assert_eq!(large_file_view_bytes(999), 20 << 20);

        let settings = Settings {
            large_file_view_mb: 0,
            ..Settings::default()
        };
        save(dir.path(), &settings).unwrap();
        assert_eq!(load(dir.path()).large_file_view_mb, 20);
    }

    #[test]
    fn recent_and_search_history_are_deduped_and_bounded() {
        let mut settings = Settings::default();
        for index in 0..(MAX_RECENT_FILES + 5) {
            settings.record_recent(Path::new(&format!("/tmp/zpad-{index}.txt")));
        }
        assert_eq!(settings.recent_files.len(), MAX_RECENT_FILES);
        assert_eq!(
            settings.recent_files.first().unwrap(),
            &format!("/tmp/zpad-{}.txt", MAX_RECENT_FILES + 4)
        );
        settings.record_recent(Path::new("/tmp/zpad-0.txt"));
        assert_eq!(settings.recent_files.first().unwrap(), "/tmp/zpad-0.txt");
        assert_eq!(settings.recent_files.len(), MAX_RECENT_FILES);
        assert!(settings.recent_time("/tmp/zpad-0.txt").is_some());
        settings.remove_recent_file("/tmp/zpad-0.txt");
        assert!(
            !settings
                .recent_files
                .iter()
                .any(|item| item == "/tmp/zpad-0.txt")
        );
        assert!(settings.recent_time("/tmp/zpad-0.txt").is_none());

        for index in 0..(MAX_SEARCH_HISTORY + 3) {
            settings.record_search(&format!("query {index}"));
        }
        settings.record_search("query 0");
        settings.record_search("   ");
        assert_eq!(settings.search_history.len(), MAX_SEARCH_HISTORY);
        assert_eq!(settings.search_history.first().unwrap(), "query 0");

        for index in 0..(MAX_RECENT_COMMANDS + 3) {
            assert!(settings.record_command(&format!("command-{index}")));
        }
        assert!(!settings.record_command(&format!("command-{}", MAX_RECENT_COMMANDS + 2)));
        assert!(settings.record_command("command-0"));
        assert_eq!(settings.recent_commands.len(), MAX_RECENT_COMMANDS);
        assert_eq!(settings.recent_commands.first().unwrap(), "command-0");
    }

    #[test]
    fn window_state_round_trips_and_normalizes() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            window: WindowState {
                x: Some(120.0),
                y: Some(80.0),
                width: Some(1400.0),
                height: Some(900.0),
                maximized: true,
            },
            ..Settings::default()
        };
        save(dir.path(), &settings).unwrap();
        let loaded = load(dir.path());
        assert_eq!(
            loaded.window,
            WindowState {
                x: Some(120.0),
                y: Some(80.0),
                width: Some(1400.0),
                height: Some(900.0),
                maximized: true,
            }
        );
        assert!(loaded.window.has_geometry());

        let mut bad = WindowState {
            x: Some(f32::NAN),
            y: Some(10.0),
            width: Some(100.0),
            height: Some(f32::INFINITY),
            maximized: true,
        };
        bad.normalize();
        assert_eq!(bad.x, None);
        assert_eq!(bad.y, None);
        assert_eq!(bad.width, None);
        assert_eq!(bad.height, None);
        assert!(!bad.has_geometry());
        assert!(bad.maximized);
    }

    #[test]
    fn ensure_does_not_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(path(dir.path()), br#"{"theme":"dark"}"#).unwrap();
        ensure(dir.path(), &Settings::default()).unwrap();
        assert_eq!(load(dir.path()).theme, "dark");
    }
}
