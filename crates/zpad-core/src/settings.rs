use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::atomic::write_atomic;

pub const FILE_NAME: &str = "settings.json";
pub const SCHEMA_VERSION: u32 = 1;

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
    #[serde(default = "default_whitespace")]
    pub whitespace: String,
    /// Highlight zero-width and other invisible Unicode characters.
    /// Disabled by default.
    #[serde(default)]
    pub highlight_invisible: bool,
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

    /// Action id -> accelerator. A missing action keeps its default; an
    /// empty string disables it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub shortcuts: BTreeMap<String, String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            theme: default_theme(),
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
            whitespace: default_whitespace(),
            highlight_invisible: false,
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
            shortcuts: BTreeMap::new(),
        }
    }
}

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}
fn default_theme() -> String {
    "system".into()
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
        if self.schema_version == 0 {
            self.schema_version = SCHEMA_VERSION;
        }
        if self.theme.is_empty() {
            self.theme = default_theme();
        }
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
        if !matches!(self.tab_size, 2 | 4 | 8) {
            self.tab_size = default_tab_size();
        }
        if !matches!(
            self.whitespace.as_str(),
            "selection" | "none" | "all" | "trailing"
        ) {
            self.whitespace = default_whitespace();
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
        normalize_string_list(&mut self.recent_files, MAX_RECENT_FILES);
        normalize_string_list(&mut self.recent_dirs, MAX_RECENT_FILES.min(10));
        self.recent_times
            .retain(|path, _| self.recent_files.contains(path) || self.recent_dirs.contains(path));
        normalize_string_list(&mut self.search_history, MAX_SEARCH_HISTORY);
        normalize_string_list(&mut self.replace_history, MAX_REPLACE_HISTORY);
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
            ..Settings::default()
        };
        save(dir.path(), &settings).unwrap();
        let loaded = load(dir.path());
        assert_eq!(loaded.font_size, 13.0);
        assert_eq!(loaded.sidebar_width, MIN_SIDEBAR_WIDTH);
        assert_eq!(loaded.line_numbers, "absolute");
        assert_eq!(Settings::default().default_encoding, "utf-8");

        let settings = Settings {
            default_encoding: "gbk".into(),
            font_family: "DejaVu Sans Mono".into(),
            font_weight: "semibold".into(),
            font_ligatures: true,
            highlight_invisible: true,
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
