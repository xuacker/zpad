use async_channel::Receiver;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use gpui::prelude::*;
use gpui::{
    AnyView, App, AppContext, ClickEvent, ClipboardItem, Context, DispatchPhase, Entity,
    ExternalPaths, Focusable, FontWeight, IntoElement, KeyDownEvent, MouseButton, ParentElement,
    Pixels, Point, Render, ScrollDelta, ScrollStrategy, ScrollWheelEvent, SharedString,
    Subscription, UniformListScrollHandle, Window, WindowOptions, actions, canvas, div, point, px,
    rgba, uniform_list,
};
use gpui_monaco::cursor::Selection;
use gpui_monaco::cursor::{AutoClosingEditStrategy, AutoClosingStrategy};
use gpui_monaco::markdown::{
    CodeBlockRenderer, MarkdownAst, MarkdownStyle, parse_markdown,
    render_markdown_ast_with_outline_and_code,
};
use gpui_monaco::options::{
    EditorOptions, FontLigatures, GuideOptions, InlayHintsMode, LineNumbers, MinimapOptions,
    MultiCursorModifier, OccurrencesHighlight, QuickSuggestions, RenderWhitespace,
    SemanticHighlighting, TabCompletion, UnicodeHighlightOptions, WordBasedSuggestions, WordWrap,
};
use gpui_monaco::providers::MarkdownString;
use gpui_monaco::text::PointUtf16;
use gpui_monaco::{
    CodeEditor, CodeEditorEvent, DecorationId, DecorationOptions, DiffEditor, EndOfLinePreference,
    ModelOptions, TextModel, TextModelEvent,
};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};

use zpad_core::encoding::{self, Encoding};
use zpad_core::settings::{self, Settings};
use zpad_core::{atomic, data_dir, draft, file, files, search, session, snippets, texttools};
use zpad_text::{DocumentSnapshot, LineIndex, MmapDocument};

mod hex_tools;
mod icons;
mod image_cache;
mod languages;
mod large_file;
mod mermaid;
mod persist;
mod qem_engine;
mod single_instance;
use hex_tools::{
    HexAnalysis, HexDisplayEncoding, HexEndian, HexPanel, InspectorValues, decode_row, decode_text,
    to_hex_string,
};
use large_file::{LargeFileState, build_large_index, invalid_utf8_sample, utf8_prefix_ok};
use persist::Persist;
use qem_engine::{CursorMove, QemState, SharedQem};
use zpad_theme::Theme;

actions!(
    zpad,
    [
        NewFileAction,
        OpenFileAction,
        SaveFileAction,
        SaveAsFileAction,
        CloseTabAction,
        ToggleSidebarAction
    ]
);

#[derive(Clone, Copy)]
enum Keys {
    Tools,
    FontIncrease,
    FontDecrease,
    FontReset,
}

static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);

/// Returns free heap pages to the OS after a large file left its decode
/// buffers behind. glibc keeps them in the arena otherwise, which shows up
/// as RSS for the rest of the session.
fn trim_allocator() {
    #[cfg(target_os = "linux")]
    unsafe {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        let _ = malloc_trim(0);
    }
}

fn process_rss_kb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        line.strip_prefix("VmRSS:")
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|value| value.parse().ok())
    })
}

const TOOLBAR_HEIGHT: f32 = 45.;
const TAB_BAR_HEIGHT: f32 = 34.;
const STATUS_BAR_HEIGHT: f32 = 26.;
const DEFAULT_EDITOR_FONT: &str = "JetBrains Mono";
/// Largest encoded large file ZPad will transcode to UTF-8 for the mmap view.
const LARGE_ENCODED_MAX_BYTES: u64 = 1 << 30;
/// Disk budget for cached UTF-8 conversions of large encoded files.
const LARGE_UTF8_CACHE_BYTES: u64 = 2 << 30;
/// Bytes sampled at the head, middle and tail when checking a huge file's
/// UTF-8 validity without scanning it.
const LARGE_UTF8_SAMPLE_BYTES: usize = 1 << 20;
/// Monaco's large-file tokenization thresholds. Models above either one skip
/// syntax highlighting and the features that scan the whole buffer.
const DEGRADE_BYTES: u64 = 20 << 20;
const DEGRADE_LINES: usize = 300_000;

/// Five bookmark colors, cycled as new marks are added.
const BOOKMARK_COLORS: u8 = 5;
const MAX_INVERT_MARKS: usize = 5_000;
const MAX_MARK_RESULTS: usize = 2_000;
const MAX_SEQUENCE_LINES: usize = 10_000;

/// The concrete family for the editor. An empty setting means the app's
/// built-in monospace choice.
fn editor_font_family(settings: &Settings) -> String {
    let family = settings.font_family.trim();
    if family.is_empty() {
        DEFAULT_EDITOR_FONT.to_string()
    } else {
        family.to_string()
    }
}

fn editor_font_weight(settings: &Settings) -> FontWeight {
    match settings.font_weight.as_str() {
        "medium" => FontWeight::MEDIUM,
        "semibold" => FontWeight::SEMIBOLD,
        "bold" => FontWeight::BOLD,
        _ => FontWeight::NORMAL,
    }
}

/// Editor options derived from the current settings. `degrade` disables
/// expensive editor features for read-only or very large documents.
fn editor_options_for(settings: &Settings, read_only: bool, degrade: bool) -> EditorOptions {
    let mut options = EditorOptions {
        font_family: editor_font_family(settings).into(),
        font_size: px(settings.font_size),
        line_height: Some(px(settings.font_size * settings.line_height)),
        font_weight: editor_font_weight(settings),
        font_ligatures: if settings.font_ligatures {
            FontLigatures::On
        } else {
            FontLigatures::Off
        },
        line_numbers: match settings.line_numbers.as_str() {
            "relative" => LineNumbers::Relative,
            "off" => LineNumbers::Off,
            _ => LineNumbers::On,
        },
        folding: !degrade,
        word_wrap: if settings.soft_wrap && !degrade {
            WordWrap::On
        } else {
            WordWrap::Off
        },
        render_whitespace: match settings.whitespace.as_str() {
            "all" => RenderWhitespace::All,
            "trailing" => RenderWhitespace::Trailing,
            "none" => RenderWhitespace::None,
            _ => RenderWhitespace::Selection,
        },
        minimap: MinimapOptions {
            enabled: settings.show_minimap,
            ..Default::default()
        },
        multi_cursor_modifier: if settings.ctrl_click_multi_cursor {
            MultiCursorModifier::CtrlCmd
        } else {
            MultiCursorModifier::Alt
        },
        column_selection: settings.column_selection,
        word_based_suggestions: if settings.word_completion {
            WordBasedSuggestions::CurrentDocument
        } else {
            WordBasedSuggestions::Off
        },
        quick_suggestions: if settings.word_completion {
            QuickSuggestions::ON
        } else {
            QuickSuggestions::OFF
        },
        tab_completion: if settings.tab_completion {
            TabCompletion::On
        } else {
            TabCompletion::Off
        },
        guides: GuideOptions {
            indentation: settings.show_guides,
            ..Default::default()
        },
        sticky_scroll: gpui_monaco::options::StickyScrollOptions {
            enabled: settings.sticky_scroll,
            ..Default::default()
        },
        auto_closing_brackets: if settings.auto_close {
            AutoClosingStrategy::Always
        } else {
            AutoClosingStrategy::Never
        },
        auto_closing_quotes: if settings.auto_close {
            AutoClosingStrategy::Always
        } else {
            AutoClosingStrategy::Never
        },
        auto_closing_overtype: AutoClosingEditStrategy::Always,
        ..Default::default()
    };
    if degrade {
        // Monaco's large-file optimizations plus the scans that would
        // otherwise walk the whole buffer on the first frame: link
        // computation, unicode highlighting, occurrences/selection
        // highlighting, code lenses, inlay hints, semantic tokens and the
        // minimap's section headers.
        options.links = false;
        options.unicode_highlight = UnicodeHighlightOptions {
            non_basic_ascii: false,
            invisible_characters: false,
            ambiguous_characters: false,
            ..Default::default()
        };
        options.occurrences_highlight = OccurrencesHighlight::Off;
        options.selection_highlight = false;
        options.code_lens = false;
        options.inlay_hints.enabled = InlayHintsMode::Off;
        options.semantic_highlighting = SemanticHighlighting::Off;
        options.color_decorators = false;
        options.sticky_scroll.enabled = false;
        options.minimap.enabled = false;
        options.word_based_suggestions = WordBasedSuggestions::Off;
        options.quick_suggestions = QuickSuggestions::OFF;
        options.tab_completion = TabCompletion::Off;
    }
    options.read_only = read_only;
    options
}

/// Applies settings that do not depend on the file's detected indentation.
/// The model keeps its detected `indent_size`; resetting it to the settings
/// tab size makes 2-space files render only every second indent guide.
fn apply_model_settings(options: &mut ModelOptions, settings: &Settings) {
    options.tab_size = settings.tab_size;
    options.indent_size_is_tab_size = false;
    options.insert_spaces = !settings.use_tabs;
    options.detect_indentation = settings.indent_detect;
}

const FONT_WEIGHTS: [(&str, &str); 4] = [
    ("normal", "Normal"),
    ("medium", "Medium"),
    ("semibold", "Semibold"),
    ("bold", "Bold"),
];

fn font_weight_label(value: &str) -> &'static str {
    FONT_WEIGHTS
        .iter()
        .find(|(id, _)| *id == value)
        .map(|(_, label)| *label)
        .unwrap_or("Normal")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SidebarTab {
    OpenFiles,
    Workspace,
    FunctionList,
    Home,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchScope {
    CurrentFile,
    Selection,
    OpenFiles,
    Workspace,
}

#[derive(Clone)]
struct TreeRow {
    path: PathBuf,
    name: String,
    is_dir: bool,
    depth: usize,
    open: bool,
    selected: bool,
    renaming: Option<String>,
}

struct ContextMenu {
    path: PathBuf,
    is_dir: bool,
    x: f32,
    y: f32,
}

/// Parameters for inserting a generated text/number sequence into a column
/// or a line range. The prompt chain fills one stage at a time.
#[derive(Clone)]
struct SequenceConfig {
    start: i128,
    step: i128,
    base: u32,
    pad: usize,
    prefix: String,
    suffix: String,
    repeat: usize,
}

impl Default for SequenceConfig {
    fn default() -> Self {
        Self {
            start: 1,
            step: 1,
            base: 10,
            pad: 0,
            prefix: String::new(),
            suffix: String::new(),
            repeat: 1,
        }
    }
}

enum PromptKind {
    NewFile(PathBuf),
    NewFolder(PathBuf),
    LargeFileViewMb,
    HugeFileMb,
    GotoLine,
    SearchReplace,
    SearchFilter { include: bool },
    WorkspaceFilter,
    InsertCharacter,
    HexByte { doc_index: usize, offset: usize },
    HexGoto,
    Sequence { config: SequenceConfig, stage: u8 },
}

struct Prompt {
    kind: PromptKind,
    value: String,
    error: String,
}

/// Decisions that used to open a synchronous GTK dialog on the UI thread.
/// They now render as an in-app modal; the action carries the document or
/// tab it applies to so it survives while the dialog is open.
#[derive(Clone)]
enum DialogKind {
    Unencodable {
        doc_id: u64,
        path: PathBuf,
        encoding: Encoding,
        verb: String,
        batch: bool,
    },
    SaveFailed {
        doc_id: u64,
        error: String,
    },
    ReadOnlySave {
        doc_id: u64,
    },
    ExternalChange {
        doc_id: u64,
        path: PathBuf,
        size: u64,
        modified: SystemTime,
    },
    CloseTab {
        tab_id: u64,
    },
    ReplaceText {
        doc_id: u64,
        version: usize,
        count: usize,
        sample: String,
        new_text: String,
    },
}

struct DecisionDialog {
    title: String,
    message: String,
    buttons: Vec<&'static str>,
    kind: DialogKind,
}

#[derive(Clone, Copy)]
struct Bookmark {
    decoration: DecorationId,
    color: u8,
}

/// One entry of the editor navigation history. Text documents keep the
/// cursor selections and pixel scroll; the other backends keep the position
/// their own engine understands.
#[derive(Clone)]
enum NavPosition {
    Text {
        selections: Vec<Selection>,
        scroll: Point<Pixels>,
    },
    Large {
        line: usize,
    },
    Qem {
        line: usize,
        column: usize,
    },
    Hex {
        offset: usize,
    },
}

#[derive(Clone)]
struct NavEntry {
    doc_id: u64,
    position: NavPosition,
}

/// A compare request waiting for its file to finish opening.
#[derive(Clone)]
struct PendingCompare {
    base_doc: u64,
    target: PathBuf,
}

#[derive(Clone)]
struct RecoveryRow {
    entry: draft::Entry,
    label: String,
    detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SearchTarget {
    Doc(usize),
    Path(PathBuf),
}

#[derive(Clone)]
struct ReplaceFilePlan {
    path: PathBuf,
    count: usize,
    sample: String,
    size: u64,
    modified: SystemTime,
    encoding: Encoding,
}

#[derive(Clone)]
struct ReplacePreview {
    query: String,
    replacement: String,
    options: search::SearchOptions,
    files: Vec<ReplaceFilePlan>,
    total_matches: usize,
    skipped: usize,
}

struct ReplaceReport {
    matches: usize,
    files: usize,
    skipped: usize,
    conflicts: usize,
    replaced_paths: Vec<PathBuf>,
}

struct SearchRow {
    target: SearchTarget,
    hit: Option<search::Hit>,
    preview: String,
    count: usize,
}

/// Search work is either an editable model snapshot or an mmap snapshot.
/// The worker never touches a GPUI model or an Entity.
enum SearchInput {
    Snapshot {
        target: SearchTarget,
        snapshot: gpui_monaco::text::BufferSnapshot,
    },
    Mmap {
        target: SearchTarget,
        snapshot: DocumentSnapshot,
        index: Arc<LineIndex>,
    },
}

/// One row of the search list as drawn: a file header, or a hit with the
/// file name and line/column copied for the row's label.
#[derive(Clone)]
struct SearchListRow {
    target: SearchTarget,
    key: String,
    index: usize,
    name: String,
    line: usize,
    column: usize,
    preview: String,
    start: usize,
    end: usize,
    count: usize,
    header: bool,
    collapsed: bool,
}

impl SearchRow {
    fn header(target: SearchTarget, count: usize) -> Self {
        Self {
            target,
            hit: None,
            preview: String::new(),
            count,
        }
    }

    fn hit(target: SearchTarget, hit: search::Hit, preview: String) -> Self {
        Self {
            target,
            hit: Some(hit),
            preview,
            count: 0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SnippetField {
    Name,
    Prefix,
    Description,
    Body,
}

struct SnippetForm {
    group: usize,
    original_group: usize,
    snippet: Option<usize>,
    name: String,
    prefix: String,
    description: String,
    body: String,
    field: SnippetField,
    cursor: usize,
}

impl SnippetForm {
    fn text(&self) -> &str {
        match self.field {
            SnippetField::Name => &self.name,
            SnippetField::Prefix => &self.prefix,
            SnippetField::Description => &self.description,
            SnippetField::Body => &self.body,
        }
    }

    fn text_mut(&mut self) -> &mut String {
        match self.field {
            SnippetField::Name => &mut self.name,
            SnippetField::Prefix => &mut self.prefix,
            SnippetField::Description => &mut self.description,
            SnippetField::Body => &mut self.body,
        }
    }

    fn clamp_cursor(&mut self) {
        let len = self.text().len();
        self.cursor = self.cursor.min(len);
        while !self.text().is_char_boundary(self.cursor) {
            self.cursor = self.cursor.saturating_sub(1);
        }
    }

    fn set_field(&mut self, field: SnippetField) {
        self.field = field;
        self.cursor = self.text().len();
    }

    fn insert_text(&mut self, text: &str) {
        self.clamp_cursor();
        let cursor = self.cursor;
        self.text_mut().insert_str(cursor, text);
        self.cursor = cursor + text.len();
    }

    fn backspace(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        let start = self.text()[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(index, _)| index)
            .unwrap_or(0);
        let cursor = self.cursor;
        self.text_mut().replace_range(start..cursor, "");
        self.cursor = start;
    }

    fn delete(&mut self) {
        self.clamp_cursor();
        if self.cursor >= self.text().len() {
            return;
        }
        let cursor = self.cursor;
        let end = self.text()[cursor..]
            .char_indices()
            .nth(1)
            .map(|(index, _)| cursor + index)
            .unwrap_or_else(|| self.text().len());
        self.text_mut().replace_range(cursor..end, "");
    }

    fn move_cursor(&mut self, forward: bool) {
        self.clamp_cursor();
        if forward {
            if self.cursor < self.text().len() {
                self.cursor = self.text()[self.cursor..]
                    .char_indices()
                    .nth(1)
                    .map(|(index, _)| self.cursor + index)
                    .unwrap_or_else(|| self.text().len());
            }
        } else if self.cursor > 0 {
            self.cursor = self.text()[..self.cursor]
                .char_indices()
                .next_back()
                .map(|(index, _)| index)
                .unwrap_or(0);
        }
    }

    fn display_text(&self) -> String {
        if self.cursor > self.text().len() || !self.text().is_char_boundary(self.cursor) {
            return self.text().to_string();
        }
        format!(
            "{}|{}",
            &self.text()[..self.cursor],
            &self.text()[self.cursor..]
        )
    }
}

#[derive(Clone)]
struct SnippetGroupForm {
    /// The group being renamed; `None` creates a new group.
    original: Option<usize>,
    name: String,
    cursor: usize,
}

impl SnippetGroupForm {
    fn new(original: Option<usize>, name: String) -> Self {
        let cursor = name.len();
        Self {
            original,
            name,
            cursor,
        }
    }

    fn clamp_cursor(&mut self) {
        self.cursor = self.cursor.min(self.name.len());
        while !self.name.is_char_boundary(self.cursor) {
            self.cursor = self.cursor.saturating_sub(1);
        }
    }

    fn insert_text(&mut self, text: &str) {
        self.clamp_cursor();
        let cursor = self.cursor;
        self.name.insert_str(cursor, text);
        self.cursor = cursor + text.len();
    }

    fn backspace(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        let start = self.name[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(index, _)| index)
            .unwrap_or(0);
        let cursor = self.cursor;
        self.name.replace_range(start..cursor, "");
        self.cursor = start;
    }

    fn delete(&mut self) {
        self.clamp_cursor();
        let cursor = self.cursor;
        if cursor >= self.name.len() {
            return;
        }
        let end = self.name[cursor..]
            .char_indices()
            .nth(1)
            .map(|(index, _)| cursor + index)
            .unwrap_or_else(|| self.name.len());
        self.name.replace_range(cursor..end, "");
    }

    fn move_cursor(&mut self, forward: bool) {
        self.clamp_cursor();
        if forward {
            if self.cursor < self.name.len() {
                self.cursor = self.name[self.cursor..]
                    .char_indices()
                    .nth(1)
                    .map(|(index, _)| self.cursor + index)
                    .unwrap_or_else(|| self.name.len());
            }
        } else if self.cursor > 0 {
            self.cursor = self.name[..self.cursor]
                .char_indices()
                .next_back()
                .map(|(index, _)| index)
                .unwrap_or(0);
        }
    }

    fn display_text(&self) -> String {
        if self.cursor > self.name.len() || !self.name.is_char_boundary(self.cursor) {
            return self.name.clone();
        }
        format!(
            "{}|{}",
            &self.name[..self.cursor],
            &self.name[self.cursor..]
        )
    }
}

#[derive(Clone, Copy)]
enum Tool {
    FormatJson,
    MinifyJson,
    FormatIni,
    FormatXml,
    FormatYaml,
    FormatToml,
    FormatHtml,
    MinifyHtml,
    YamlToJson,
    TomlToJson,
    JsonSortKeys,
    UrlEncode,
    UrlDecode,
    UnicodeEscape,
    UnicodeUnescape,
    Timestamp,
    HexEncode,
    HexDecode,
    Base64Encode,
    Base64Decode,
    Md5Lower32,
    Md5Lower16,
    Md5Upper32,
    Md5Upper16,
    NumberLines,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SplitAxis {
    Horizontal,
    Vertical,
}

/// Which editor pane a tab belongs to. Both panes keep independent tab
/// collections and active tabs; a document may be open in both at once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PaneKind {
    #[default]
    Primary,
    Secondary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommandId {
    NewFile,
    OpenFile,
    OpenFolder,
    SaveFile,
    SaveAs,
    SaveSessionAs,
    LoadSession,
    SaveAll,
    RecentFiles,
    CloseTab,
    CloseAll,
    ReopenClosedTab,
    DuplicateTab,
    TogglePinTab,
    FilterWorkspace,
    QuickOpen,
    SplitRight,
    SplitDown,
    CloseSplit,
    ToggleSplit,
    ToggleCodeOutline,
    ToggleFunctionList,
    ToggleMinimap,
    ToggleStickyScroll,
    SelectNextOccurrence,
    SelectAllOccurrences,
    AddCursorAbove,
    AddCursorBelow,
    AddCursorsToLineEnds,
    ToggleLineComment,
    ToggleBlockComment,
    IndentLines,
    OutdentLines,
    ReindentLines,
    ToggleHex,
    ToggleIndentGuides,
    InsertSnippet,
    FindOpenFiles,
    SearchWorkspace,
    SearchReplace,
    SearchHistory,
    GoToLine,
    ToggleSidebar,
    Fullscreen,
    Settings,
    SortLinesAscending,
    SortLinesDescending,
    DeleteDuplicateLines,
    JoinLines,
    TrimTrailingWhitespace,
    DeleteLine,
    CopyLineUp,
    CopyLineDown,
    MoveLineUp,
    MoveLineDown,
    UpperCase,
    LowerCase,
    TitleCase,
    DocumentStatistics,
    CharacterPanel,
    CommandPalette,
    CompareOpenTabs,
    CompareWithFile,
    CompareWithRecent,
    InsertSequence,
    ToggleBookmark,
    NextBookmark,
    PrevBookmark,
    ClearBookmarks,
    CopyMarkedLines,
    CutMarkedLines,
    DeleteMarkedLines,
    InvertMarks,
    CycleBookmarkColor,
    MarkSearchResults,
    NavigateBack,
    NavigateForward,
}

impl CommandId {
    const ALL: [CommandId; 77] = [
        CommandId::NewFile,
        CommandId::OpenFile,
        CommandId::OpenFolder,
        CommandId::SaveFile,
        CommandId::SaveAs,
        CommandId::SaveSessionAs,
        CommandId::LoadSession,
        CommandId::SaveAll,
        CommandId::RecentFiles,
        CommandId::CloseTab,
        CommandId::CloseAll,
        CommandId::ReopenClosedTab,
        CommandId::DuplicateTab,
        CommandId::TogglePinTab,
        CommandId::FilterWorkspace,
        CommandId::QuickOpen,
        CommandId::SplitRight,
        CommandId::SplitDown,
        CommandId::CloseSplit,
        CommandId::ToggleSplit,
        CommandId::ToggleCodeOutline,
        CommandId::ToggleFunctionList,
        CommandId::ToggleMinimap,
        CommandId::ToggleStickyScroll,
        CommandId::SelectNextOccurrence,
        CommandId::SelectAllOccurrences,
        CommandId::AddCursorAbove,
        CommandId::AddCursorBelow,
        CommandId::AddCursorsToLineEnds,
        CommandId::ToggleLineComment,
        CommandId::ToggleBlockComment,
        CommandId::IndentLines,
        CommandId::OutdentLines,
        CommandId::ReindentLines,
        CommandId::ToggleHex,
        CommandId::ToggleIndentGuides,
        CommandId::InsertSnippet,
        CommandId::FindOpenFiles,
        CommandId::SearchWorkspace,
        CommandId::SearchReplace,
        CommandId::SearchHistory,
        CommandId::GoToLine,
        CommandId::ToggleSidebar,
        CommandId::Fullscreen,
        CommandId::Settings,
        CommandId::SortLinesAscending,
        CommandId::SortLinesDescending,
        CommandId::DeleteDuplicateLines,
        CommandId::JoinLines,
        CommandId::TrimTrailingWhitespace,
        CommandId::DeleteLine,
        CommandId::CopyLineUp,
        CommandId::CopyLineDown,
        CommandId::MoveLineUp,
        CommandId::MoveLineDown,
        CommandId::UpperCase,
        CommandId::LowerCase,
        CommandId::TitleCase,
        CommandId::DocumentStatistics,
        CommandId::CharacterPanel,
        CommandId::CommandPalette,
        CommandId::CompareOpenTabs,
        CommandId::CompareWithFile,
        CommandId::CompareWithRecent,
        CommandId::InsertSequence,
        CommandId::ToggleBookmark,
        CommandId::NextBookmark,
        CommandId::PrevBookmark,
        CommandId::ClearBookmarks,
        CommandId::CopyMarkedLines,
        CommandId::CutMarkedLines,
        CommandId::DeleteMarkedLines,
        CommandId::InvertMarks,
        CommandId::CycleBookmarkColor,
        CommandId::MarkSearchResults,
        CommandId::NavigateBack,
        CommandId::NavigateForward,
    ];

    fn label(self) -> &'static str {
        match self {
            CommandId::NewFile => "File: New File",
            CommandId::OpenFile => "File: Open File…",
            CommandId::OpenFolder => "File: Open Folder…",
            CommandId::SaveFile => "File: Save",
            CommandId::SaveAs => "File: Save As…",
            CommandId::SaveSessionAs => "File: Save Session As…",
            CommandId::LoadSession => "File: Load Session…",
            CommandId::SaveAll => "File: Save All",
            CommandId::RecentFiles => "File: Open Recent…",
            CommandId::CloseTab => "File: Close Tab",
            CommandId::CloseAll => "File: Close All",
            CommandId::ReopenClosedTab => "File: Reopen Closed Tab",
            CommandId::DuplicateTab => "File: Duplicate Tab",
            CommandId::TogglePinTab => "File: Toggle Pinned Tab",
            CommandId::FilterWorkspace => "Workspace: Filter Files…",
            CommandId::QuickOpen => "File: Quick Open…",
            CommandId::SplitRight => "View: Split Right",
            CommandId::SplitDown => "View: Split Down",
            CommandId::CloseSplit => "View: Close Split",
            CommandId::ToggleSplit => "View: Toggle Split",
            CommandId::ToggleCodeOutline => "View: Toggle Code Outline",
            CommandId::ToggleFunctionList => "View: Toggle Function List",
            CommandId::ToggleMinimap => "View: Toggle Minimap",
            CommandId::ToggleStickyScroll => "View: Toggle Sticky Scroll",
            CommandId::SelectNextOccurrence => "Edit: Select Next Occurrence",
            CommandId::SelectAllOccurrences => "Edit: Select All Occurrences",
            CommandId::AddCursorAbove => "Edit: Add Cursor Above",
            CommandId::AddCursorBelow => "Edit: Add Cursor Below",
            CommandId::AddCursorsToLineEnds => "Edit: Add Cursors to Line Ends",
            CommandId::ToggleLineComment => "Edit: Toggle Line Comment",
            CommandId::ToggleBlockComment => "Edit: Toggle Block Comment",
            CommandId::IndentLines => "Edit: Indent Lines",
            CommandId::OutdentLines => "Edit: Outdent Lines",
            CommandId::ReindentLines => "Edit: Reindent Lines",
            CommandId::ToggleHex => "View: Toggle Hex Mode",
            CommandId::ToggleIndentGuides => "View: Toggle Indent Guides",
            CommandId::InsertSnippet => "Snippets: Insert…",
            CommandId::FindOpenFiles => "Search: Unified Find…",
            CommandId::SearchWorkspace => "Search: Find in Workspace",
            CommandId::SearchReplace => "Search: Replace in Workspace…",
            CommandId::SearchHistory => "Search: Show History",
            CommandId::GoToLine => "Go to Line…",
            CommandId::ToggleSidebar => "View: Toggle Sidebar",
            CommandId::Fullscreen => "View: Toggle Fullscreen",
            CommandId::Settings => "View: Settings",
            CommandId::SortLinesAscending => "Edit: Sort Lines Ascending",
            CommandId::SortLinesDescending => "Edit: Sort Lines Descending",
            CommandId::DeleteDuplicateLines => "Edit: Delete Duplicate Lines",
            CommandId::JoinLines => "Edit: Join Lines",
            CommandId::TrimTrailingWhitespace => "Edit: Trim Trailing Whitespace",
            CommandId::DeleteLine => "Edit: Delete Line",
            CommandId::CopyLineUp => "Edit: Copy Line Up",
            CommandId::CopyLineDown => "Edit: Copy Line Down",
            CommandId::MoveLineUp => "Edit: Move Line Up",
            CommandId::MoveLineDown => "Edit: Move Line Down",
            CommandId::UpperCase => "Edit: Transform to Uppercase",
            CommandId::LowerCase => "Edit: Transform to Lowercase",
            CommandId::TitleCase => "Edit: Transform to Title Case",
            CommandId::DocumentStatistics => "Tools: Document Statistics",
            CommandId::CharacterPanel => "Tools: Character Panel",
            CommandId::CommandPalette => "View: Command Palette",
            CommandId::CompareOpenTabs => "Compare: Compare Open Tabs",
            CommandId::CompareWithFile => "Compare: Compare with File…",
            CommandId::CompareWithRecent => "Compare: Compare with Recent…",
            CommandId::InsertSequence => "Edit: Insert Column Sequence…",
            CommandId::ToggleBookmark => "Bookmarks: Toggle",
            CommandId::NextBookmark => "Bookmarks: Next",
            CommandId::PrevBookmark => "Bookmarks: Previous",
            CommandId::ClearBookmarks => "Bookmarks: Clear",
            CommandId::CopyMarkedLines => "Bookmarks: Copy Marked Lines",
            CommandId::CutMarkedLines => "Bookmarks: Cut Marked Lines",
            CommandId::DeleteMarkedLines => "Bookmarks: Delete Marked Lines",
            CommandId::InvertMarks => "Bookmarks: Invert Marks",
            CommandId::CycleBookmarkColor => "Bookmarks: Cycle Color",
            CommandId::MarkSearchResults => "Search: Mark All Results",
            CommandId::NavigateBack => "Go: Back",
            CommandId::NavigateForward => "Go: Forward",
        }
    }

    fn id(self) -> &'static str {
        match self {
            CommandId::NewFile => "new-file",
            CommandId::OpenFile => "open-file",
            CommandId::OpenFolder => "open-folder",
            CommandId::SaveFile => "save-file",
            CommandId::SaveAs => "save-as",
            CommandId::SaveSessionAs => "save-session-as",
            CommandId::LoadSession => "load-session",
            CommandId::SaveAll => "save-all",
            CommandId::RecentFiles => "recent-files",
            CommandId::CloseTab => "close-tab",
            CommandId::CloseAll => "close-all",
            CommandId::ReopenClosedTab => "reopen-closed-tab",
            CommandId::DuplicateTab => "duplicate-tab",
            CommandId::TogglePinTab => "toggle-pin-tab",
            CommandId::FilterWorkspace => "filter-workspace",
            CommandId::QuickOpen => "quick-open",
            CommandId::SplitRight => "split-right",
            CommandId::SplitDown => "split-down",
            CommandId::CloseSplit => "close-split",
            CommandId::ToggleSplit => "toggle-split",
            CommandId::ToggleCodeOutline => "toggle-code-outline",
            CommandId::ToggleFunctionList => "toggle-function-list",
            CommandId::ToggleMinimap => "toggle-minimap",
            CommandId::ToggleStickyScroll => "toggle-sticky-scroll",
            CommandId::SelectNextOccurrence => "select-next-occurrence",
            CommandId::SelectAllOccurrences => "select-all-occurrences",
            CommandId::AddCursorAbove => "add-cursor-above",
            CommandId::AddCursorBelow => "add-cursor-below",
            CommandId::AddCursorsToLineEnds => "add-cursors-to-line-ends",
            CommandId::ToggleLineComment => "toggle-line-comment",
            CommandId::ToggleBlockComment => "toggle-block-comment",
            CommandId::IndentLines => "indent-lines",
            CommandId::OutdentLines => "outdent-lines",
            CommandId::ReindentLines => "reindent-lines",
            CommandId::ToggleHex => "toggle-hex",
            CommandId::ToggleIndentGuides => "toggle-indent-guides",
            CommandId::InsertSnippet => "insert-snippet",
            CommandId::FindOpenFiles => "find-open-files",
            CommandId::SearchWorkspace => "search-workspace",
            CommandId::SearchReplace => "search-replace",
            CommandId::SearchHistory => "search-history",
            CommandId::GoToLine => "goto-line",
            CommandId::ToggleSidebar => "toggle-sidebar",
            CommandId::Fullscreen => "fullscreen",
            CommandId::Settings => "settings",
            CommandId::SortLinesAscending => "sort-lines-ascending",
            CommandId::SortLinesDescending => "sort-lines-descending",
            CommandId::DeleteDuplicateLines => "delete-duplicate-lines",
            CommandId::JoinLines => "join-lines",
            CommandId::TrimTrailingWhitespace => "trim-trailing-whitespace",
            CommandId::DeleteLine => "delete-line",
            CommandId::CopyLineUp => "copy-line-up",
            CommandId::CopyLineDown => "copy-line-down",
            CommandId::MoveLineUp => "move-line-up",
            CommandId::MoveLineDown => "move-line-down",
            CommandId::UpperCase => "uppercase",
            CommandId::LowerCase => "lowercase",
            CommandId::TitleCase => "title-case",
            CommandId::DocumentStatistics => "document-statistics",
            CommandId::CharacterPanel => "character-panel",
            CommandId::CommandPalette => "command-palette",
            CommandId::CompareOpenTabs => "compare-open-tabs",
            CommandId::CompareWithFile => "compare-with-file",
            CommandId::CompareWithRecent => "compare-with-recent",
            CommandId::InsertSequence => "insert-column-sequence",
            CommandId::ToggleBookmark => "toggle-bookmark",
            CommandId::NextBookmark => "next-bookmark",
            CommandId::PrevBookmark => "prev-bookmark",
            CommandId::ClearBookmarks => "clear-bookmarks",
            CommandId::CopyMarkedLines => "copy-marked-lines",
            CommandId::CutMarkedLines => "cut-marked-lines",
            CommandId::DeleteMarkedLines => "delete-marked-lines",
            CommandId::InvertMarks => "invert-marks",
            CommandId::CycleBookmarkColor => "cycle-bookmark-color",
            CommandId::MarkSearchResults => "mark-search-results",
            CommandId::NavigateBack => "navigate-back",
            CommandId::NavigateForward => "navigate-forward",
        }
    }

    fn default_accelerator(self) -> &'static str {
        match self {
            CommandId::NewFile => "secondary-n",
            CommandId::OpenFile => "secondary-o",
            CommandId::SaveFile => "secondary-s",
            CommandId::SaveAs => "secondary-shift-s",
            CommandId::SaveAll => "secondary-alt-s",
            CommandId::CloseTab => "secondary-w",
            CommandId::ReopenClosedTab => "secondary-shift-t",
            CommandId::QuickOpen => "secondary-p",
            CommandId::SplitRight => "ctrl-\\",
            CommandId::SplitDown => "ctrl-shift-\\",
            CommandId::ToggleHex => "ctrl-shift-h",
            CommandId::ToggleIndentGuides => "ctrl-alt-i",
            CommandId::ToggleCodeOutline => "ctrl-alt-o",
            CommandId::SelectNextOccurrence => "secondary-d",
            CommandId::SelectAllOccurrences => "secondary-shift-l",
            CommandId::AddCursorAbove => "ctrl-alt-up",
            CommandId::AddCursorBelow => "ctrl-alt-down",
            CommandId::AddCursorsToLineEnds => "shift-alt-i",
            CommandId::ToggleLineComment => "secondary-/",
            CommandId::ToggleBlockComment => "shift-alt-a",
            CommandId::IndentLines => "secondary-]",
            CommandId::OutdentLines => "secondary-[",
            CommandId::InsertSnippet => "ctrl-alt-k",
            CommandId::FindOpenFiles => "secondary-shift-f",
            CommandId::ToggleSidebar => "secondary-b",
            CommandId::Settings => "secondary-,",
            CommandId::CommandPalette => "secondary-shift-p",
            CommandId::GoToLine => "ctrl-g",
            CommandId::JoinLines => "ctrl-j",
            CommandId::DeleteLine => "secondary-shift-k",
            CommandId::CopyLineUp => "shift-alt-up",
            CommandId::CopyLineDown => "shift-alt-down",
            CommandId::MoveLineUp => "alt-up",
            CommandId::MoveLineDown => "alt-down",
            CommandId::ToggleBookmark => "ctrl-f2",
            CommandId::NextBookmark => "f2",
            CommandId::PrevBookmark => "shift-f2",
            CommandId::ClearBookmarks => "ctrl-shift-f2",
            CommandId::InsertSequence => "ctrl-alt-n",
            CommandId::CompareOpenTabs => "ctrl-alt-d",
            CommandId::NavigateBack => "alt-left",
            CommandId::NavigateForward => "alt-right",
            _ => "",
        }
    }

    fn shortcut(self) -> &'static str {
        match self {
            CommandId::NewFile => "Ctrl+N",
            CommandId::OpenFile => "Ctrl+O",
            CommandId::SaveFile => "Ctrl+S",
            CommandId::SaveAs => "Ctrl+Shift+S",
            CommandId::SaveAll => "Ctrl+Alt+S",
            CommandId::CloseTab => "Ctrl+W",
            CommandId::ReopenClosedTab => "Ctrl+Shift+T",
            CommandId::QuickOpen => "Ctrl+P",
            CommandId::SplitRight => "Ctrl+\\",
            CommandId::SplitDown => "Ctrl+Shift+\\",
            CommandId::ToggleHex => "Ctrl+Shift+H",
            CommandId::ToggleIndentGuides => "Ctrl+Alt+I",
            CommandId::ToggleCodeOutline => "Ctrl+Alt+O",
            CommandId::SelectNextOccurrence => "Ctrl+D",
            CommandId::SelectAllOccurrences => "Ctrl+Shift+L",
            CommandId::AddCursorAbove => "Ctrl+Alt+↑",
            CommandId::AddCursorBelow => "Ctrl+Alt+↓",
            CommandId::AddCursorsToLineEnds => "Shift+Alt+I",
            CommandId::ToggleLineComment => "Ctrl+/",
            CommandId::ToggleBlockComment => "Shift+Alt+A",
            CommandId::IndentLines => "Ctrl+]",
            CommandId::OutdentLines => "Ctrl+[",
            CommandId::InsertSnippet => "Ctrl+Alt+K",
            CommandId::FindOpenFiles => "Ctrl+Shift+F",
            CommandId::GoToLine => "Ctrl+G",
            CommandId::ToggleSidebar => "Ctrl+B",
            CommandId::Fullscreen => "F11",
            CommandId::Settings => "Ctrl+,",
            CommandId::SearchWorkspace => "",
            CommandId::SearchReplace => "",
            CommandId::SearchHistory => "",
            CommandId::CopyLineUp => "Shift+Alt+↑",
            CommandId::CopyLineDown => "Shift+Alt+↓",
            CommandId::MoveLineUp => "Alt+↑",
            CommandId::MoveLineDown => "Alt+↓",
            CommandId::DeleteLine => "Ctrl+Shift+K",
            CommandId::JoinLines => "Ctrl+J",
            CommandId::CommandPalette => "Ctrl+Shift+P",
            CommandId::ToggleBookmark => "Ctrl+F2",
            CommandId::NextBookmark => "F2",
            CommandId::PrevBookmark => "Shift+F2",
            CommandId::ClearBookmarks => "Ctrl+Shift+F2",
            CommandId::InsertSequence => "Ctrl+Alt+N",
            CommandId::CompareOpenTabs => "Ctrl+Alt+D",
            CommandId::NavigateBack => "Alt+←",
            CommandId::NavigateForward => "Alt+→",
            _ => "",
        }
    }

    fn action_name(self) -> Option<&'static str> {
        match self {
            CommandId::SortLinesAscending => Some("editor.action.sortLinesAscending"),
            CommandId::SortLinesDescending => Some("editor.action.sortLinesDescending"),
            CommandId::DeleteDuplicateLines => Some("editor.action.removeDuplicateLines"),
            CommandId::JoinLines => Some("editor.action.joinLines"),
            CommandId::TrimTrailingWhitespace => Some("editor.action.trimTrailingWhitespace"),
            CommandId::DeleteLine => Some("editor.action.deleteLines"),
            CommandId::CopyLineUp => Some("editor.action.copyLinesUpAction"),
            CommandId::CopyLineDown => Some("editor.action.copyLinesDownAction"),
            CommandId::MoveLineUp => Some("editor.action.moveLinesUpAction"),
            CommandId::MoveLineDown => Some("editor.action.moveLinesDownAction"),
            CommandId::UpperCase => Some("editor.action.transformToUppercase"),
            CommandId::LowerCase => Some("editor.action.transformToLowercase"),
            CommandId::TitleCase => Some("editor.action.transformToTitlecase"),
            CommandId::SelectNextOccurrence => Some("editor.action.addSelectionToNextFindMatch"),
            CommandId::SelectAllOccurrences => Some("editor.action.selectHighlights"),
            CommandId::AddCursorAbove => Some("editor.action.insertCursorAbove"),
            CommandId::AddCursorBelow => Some("editor.action.insertCursorBelow"),
            CommandId::AddCursorsToLineEnds => {
                Some("editor.action.insertCursorAtEndOfEachLineSelected")
            }
            CommandId::ToggleLineComment => Some("editor.action.commentLine"),
            CommandId::ToggleBlockComment => Some("editor.action.blockComment"),
            CommandId::IndentLines => Some("editor.action.indentLines"),
            CommandId::OutdentLines => Some("editor.action.outdentLines"),
            CommandId::ReindentLines => Some("editor.action.reindentlines"),
            _ => None,
        }
    }
}

fn collect_tree_rows(
    tree: &mut files::Tree,
    dir: &Path,
    depth: usize,
    open: &HashSet<PathBuf>,
    selection: &HashSet<PathBuf>,
    rename: Option<(&Path, &str)>,
    out: &mut Vec<TreeRow>,
) {
    if depth > 16 {
        return;
    }
    for path in tree.children(dir) {
        let is_dir = tree.is_dir(&path);
        let expanded = is_dir && open.contains(&path);
        out.push(TreeRow {
            name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            path: path.clone(),
            is_dir,
            depth,
            open: expanded,
            selected: selection.contains(&path),
            renaming: rename
                .filter(|(renaming, _)| *renaming == path.as_path())
                .map(|(_, value)| value.to_string()),
        });
        if expanded {
            collect_tree_rows(tree, &path, depth + 1, open, selection, rename, out);
        }
    }
}

#[derive(Clone)]
enum HexEdit {
    Set {
        offset: usize,
        before: u8,
        after: u8,
    },
    Insert {
        offset: usize,
        bytes: Vec<u8>,
    },
    Delete {
        offset: usize,
        bytes: Vec<u8>,
    },
    Replace {
        offset: usize,
        before: Vec<u8>,
        after: Vec<u8>,
    },
}

struct HexDocument {
    path: Option<PathBuf>,
    bytes: Arc<Vec<u8>>,
    size: u64,
    modified: SystemTime,
    dirty: bool,
    cursor: usize,
    selected_anchor: Option<usize>,
    dragging: bool,
    pending_nibble: Option<u8>,
    undo: Vec<HexEdit>,
    redo: Vec<HexEdit>,
    search_hits: Vec<usize>,
    search_sel: usize,
    encoding: HexDisplayEncoding,
    endian: HexEndian,
    panel: HexPanel,
    analysis: Option<HexAnalysis>,
    analysis_busy: bool,
    analysis_gen: u64,
    scroll: UniformListScrollHandle,
    focus: gpui::FocusHandle,
}

impl HexDocument {
    fn selection(&self) -> Option<(usize, usize)> {
        let anchor = self.selected_anchor?;
        if anchor == self.cursor {
            return None;
        }
        Some((anchor.min(self.cursor), anchor.max(self.cursor)))
    }

    fn clear_selection(&mut self) {
        self.selected_anchor = None;
        self.dragging = false;
    }

    fn invalidate_analysis(&mut self) {
        self.analysis = None;
        self.analysis_busy = false;
        self.analysis_gen = self.analysis_gen.wrapping_add(1);
    }
}

#[derive(Clone, Debug)]
enum RemoteImage {
    Pending,
    Ready(PathBuf),
    Failed,
}

/// A background open that has not installed its backend yet. The generation
/// rejects a result whose tab was replaced, and `cancel` lets closing the tab
/// skip the remaining phases.
struct PendingOpen {
    generation: u64,
    cancel: Arc<AtomicBool>,
}

/// Caps concurrent decodes/transcodes so a burst of opens (or a large session
/// restore) cannot multiply peak memory and disk contention.
#[derive(Clone)]
struct OpenLimiter {
    permits: async_channel::Receiver<()>,
    release: async_channel::Sender<()>,
}

impl OpenLimiter {
    fn new(count: usize) -> Self {
        let count = count.max(1);
        let (release, permits) = async_channel::bounded(count);
        for _ in 0..count {
            let _ = release.try_send(());
        }
        Self { permits, release }
    }

    async fn acquire(&self) -> bool {
        self.permits.recv().await.is_ok()
    }

    fn release(&self) {
        let _ = self.release.try_send(());
    }
}

/// Everything the open worker needs. Only owned data crosses the thread
/// boundary; the UI keeps the document shell and its tab.
struct OpenJob {
    path: PathBuf,
    large_file_mb: u32,
    huge_bytes: u64,
    large_view_bytes: u64,
    data_dir: PathBuf,
    drafts_dir: Option<PathBuf>,
    draft_entries: Vec<draft::Entry>,
    cancel: Arc<AtomicBool>,
    /// Skip the Qem branch; set when Qem already declined this file.
    force_large: bool,
}

/// What the worker decided about a recovery copy for this open.
enum DraftUse {
    None,
    Applied(String),
    /// The file already matches the draft; the stale copy can be dropped.
    Retire(String),
}

struct HexDraft {
    id: String,
    bytes: Vec<u8>,
    retire: bool,
}

/// A decoded document whose rope was built on the open worker.
struct PreparedText {
    path: PathBuf,
    buffer: gpui_monaco::text::Buffer,
    encoding: Encoding,
    size: u64,
    modified: SystemTime,
    read_only: bool,
    line_count: usize,
    mixed_eol: Option<&'static str>,
    draft: DraftUse,
}

enum OpenOutcome {
    Text {
        prepared: PreparedText,
    },
    Large {
        path: PathBuf,
        source_path: PathBuf,
        encoding: Encoding,
        size: u64,
        modified: SystemTime,
    },
    Hex {
        opened: file::OpenedBinary,
        draft: Option<HexDraft>,
    },
    Qem {
        path: PathBuf,
        size: u64,
        encoding: Encoding,
    },
    Failed(String),
}

struct DocumentState {
    id: u64,
    /// The index this document currently has in `ZPad::docs`, shared with
    /// its edit subscription so closing another document can shift it.
    slot: std::rc::Rc<std::cell::Cell<usize>>,
    /// Kept here, not on the app: dropping the document releases its model.
    _subscription: Option<Subscription>,
    path: Option<PathBuf>,
    /// `None` for a large-file virtual document.
    model: Option<Entity<TextModel>>,
    /// Large files keep their mapped snapshot and line index here instead of
    /// a rope. Exactly one of `model`/`large`/`qem`/`hex` is set once the
    /// document is ready.
    large: Option<LargeFileState>,
    /// Qem-backed editable huge-file engine; shares no Rope with TextModel.
    qem: Option<SharedQem>,
    /// Raw bytes for the basic hex editor. Exactly one of
    /// `model`/`large`/`qem`/`hex` is set once the document is ready.
    hex: Option<HexDocument>,
    /// `Some` while the open executor is reading, detecting, decoding or
    /// transcoding this document off the UI thread.
    pending: Option<PendingOpen>,
    /// Restored from the session but not read yet; the first activation
    /// starts the background open. Keeps startup independent of tab count.
    deferred: bool,
    encoding: Encoding,
    read_only: bool,
    size: u64,
    line_count: usize,
    saved_version: usize,
    modified: SystemTime,
    draft_id: Option<String>,
    draft_dirty: bool,
    draft_gen: u64,
    draft_since: Option<Instant>,
    suppress_edit_events: bool,
    autosave_conflict: bool,
    /// Gutter-click subscriptions keyed by the editor that emits them.
    bookmark_subscriptions: Vec<(gpui::EntityId, Subscription)>,
}

impl DocumentState {
    fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    fn is_deferred(&self) -> bool {
        self.deferred
    }

    fn is_large(&self) -> bool {
        self.large.is_some()
    }

    fn is_qem(&self) -> bool {
        self.qem.is_some()
    }

    fn qem(&self) -> Option<&SharedQem> {
        self.qem.as_ref()
    }

    fn model(&self) -> Option<&Entity<TextModel>> {
        self.model.as_ref()
    }

    fn large(&self) -> Option<&LargeFileState> {
        self.large.as_ref()
    }

    fn large_mut(&mut self) -> Option<&mut LargeFileState> {
        self.large.as_mut()
    }

    fn is_hex(&self) -> bool {
        self.hex.is_some()
    }

    fn hex(&self) -> Option<&HexDocument> {
        self.hex.as_ref()
    }

    fn hex_mut(&mut self) -> Option<&mut HexDocument> {
        self.hex.as_mut()
    }
}

struct DocumentStats {
    name: String,
    path: String,
    encoding: String,
    lines: usize,
    words: Option<usize>,
    chars: Option<usize>,
    non_whitespace: Option<usize>,
    bytes: u64,
    selection: Option<String>,
}

/// Counting result for one document version. The statistics panel is open
/// across frames and typing invalidates it, so the counts are computed on a
/// worker and reused until the model version changes.
struct StatsCache {
    doc_id: u64,
    version: usize,
    lines: usize,
    words: usize,
    chars: usize,
    non_whitespace: usize,
    bytes: u64,
}

/// Flattened sidebar rows, cached until the tree listing or the filter,
/// expansion, selection or inline rename changes.
struct WorkspaceRowCache {
    tree_revision: u64,
    filter: String,
    open: HashSet<PathBuf>,
    selection: HashSet<PathBuf>,
    rename: Option<(PathBuf, String)>,
    rows: Rc<Vec<TreeRow>>,
}

struct CommandCache {
    query: String,
    commands: Vec<CommandId>,
}

/// One parsed Markdown preview. The source clone, image localization and
/// pulldown-cmark pass only run when the document version, theme or remote
/// image state changes; scrolling reuses the AST.
struct PreviewCache {
    tab_id: u64,
    doc_id: u64,
    version: usize,
    theme_id: String,
    remote_revision: u64,
    markdown: MarkdownString,
    ast: MarkdownAst,
}

#[derive(Clone)]
enum PreparedImage {
    Pending,
    Ready(PathBuf),
    Rejected,
}

/// Counts lines/words/chars over rope chunks without building a full `String`.
fn snapshot_counts(
    snapshot: gpui_monaco::text::BufferSnapshot,
) -> (usize, usize, usize, usize, u64) {
    let mut lines = 1usize;
    let mut words = 0usize;
    let mut chars = 0usize;
    let mut non_whitespace = 0usize;
    let mut in_word = false;
    for chunk in snapshot.rope().chunks() {
        for ch in chunk.chars() {
            chars += 1;
            if ch == '\n' {
                lines += 1;
            }
            if ch.is_whitespace() {
                in_word = false;
            } else {
                non_whitespace += 1;
                if !in_word {
                    words += 1;
                    in_word = true;
                }
            }
        }
    }
    (
        lines,
        words,
        chars,
        non_whitespace,
        snapshot.rope().len() as u64,
    )
}

struct Tab {
    id: u64,
    doc: usize,
    pane: PaneKind,
    /// `None` for the read-only large-file virtual view.
    editor: Option<Entity<CodeEditor>>,
    /// A single-click preview tab is replaced by the next workspace preview.
    transient: bool,
    /// Pinned tabs survive Close All and are marked in the tab strip.
    pinned: bool,
    preview: bool,
    preview_scroll: gpui::ScrollHandle,
    show_outline: bool,
    outline: Vec<(u8, String)>,
    outline_anchors: Vec<gpui::ScrollAnchor>,
    /// The large-file line last revealed by cross-file search.
    large_search_line: Option<u64>,
    /// Code outline panel and its latest tree-sitter symbols.
    show_code_outline: bool,
    code_outline: Vec<gpui_monaco::providers::DocumentSymbol>,
    /// A source/preview scroll ratio waiting for the preview layout.
    preview_sync: Option<f32>,
    /// Scroll position restored from the session while the document is still
    /// opening; applied once the backend is installed.
    pending_scroll: Option<f32>,
}

#[derive(Clone)]
struct TabDrag {
    from: usize,
    name: String,
}

impl Render for TabDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(10.))
            .py(px(4.))
            .rounded(px(5.))
            .bg(gpui::rgba(0x333333ee))
            .text_size(px(11.))
            .text_color(gpui::white())
            .child(self.name.clone())
    }
}

#[derive(Clone)]
struct FileDrag {
    paths: Vec<PathBuf>,
}

impl Render for FileDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let label = if self.paths.len() == 1 {
            self.paths[0]
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "File".into())
        } else {
            format!("{} items", self.paths.len())
        };
        div()
            .px(px(10.))
            .py(px(4.))
            .rounded(px(5.))
            .bg(gpui::rgba(0x333333ee))
            .text_size(px(11.))
            .text_color(gpui::white())
            .child(label)
    }
}

struct InlineRename {
    path: PathBuf,
    value: String,
    cursor: usize,
}

impl InlineRename {
    fn new(path: PathBuf, value: String) -> Self {
        let cursor = value.len();
        Self {
            path,
            value,
            cursor,
        }
    }

    fn clamp(&mut self) {
        self.cursor = self.cursor.min(self.value.len());
        while !self.value.is_char_boundary(self.cursor) {
            self.cursor = self.cursor.saturating_sub(1);
        }
    }

    fn insert(&mut self, text: &str) {
        self.clamp();
        let cursor = self.cursor;
        self.value.insert_str(cursor, text);
        self.cursor = cursor + text.len();
    }

    fn backspace(&mut self) {
        self.clamp();
        if self.cursor == 0 {
            return;
        }
        let start = self.value[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(index, _)| index)
            .unwrap_or(0);
        let cursor = self.cursor;
        self.value.replace_range(start..cursor, "");
        self.cursor = start;
    }

    fn delete(&mut self) {
        self.clamp();
        let cursor = self.cursor;
        if cursor >= self.value.len() {
            return;
        }
        let end = self.value[cursor..]
            .char_indices()
            .nth(1)
            .map(|(index, _)| cursor + index)
            .unwrap_or_else(|| self.value.len());
        self.value.replace_range(cursor..end, "");
    }

    fn move_cursor(&mut self, forward: bool) {
        self.clamp();
        if forward {
            if self.cursor < self.value.len() {
                self.cursor = self.value[self.cursor..]
                    .char_indices()
                    .nth(1)
                    .map(|(index, _)| self.cursor + index)
                    .unwrap_or_else(|| self.value.len());
            }
        } else if self.cursor > 0 {
            self.cursor = self.value[..self.cursor]
                .char_indices()
                .next_back()
                .map(|(index, _)| index)
                .unwrap_or(0);
        }
    }

    fn display(&self) -> String {
        format!(
            "{}|{}",
            &self.value[..self.cursor],
            &self.value[self.cursor..]
        )
    }
}

struct ZPad {
    docs: Vec<DocumentState>,
    tabs: Vec<Tab>,
    active: usize,
    split: Option<SplitAxis>,
    secondary: Option<usize>,
    split_ratio: f32,
    focused_pane: PaneKind,
    split_dragging: bool,
    tab_scroll: gpui::ScrollHandle,
    secondary_scroll: gpui::ScrollHandle,
    next_doc: u64,
    next_tab: u64,
    next_untitled: u32,
    /// Generation counter for background opens.
    next_open: u64,
    /// Opens requested during startup wait until the first frame is presented.
    startup_gate: bool,
    startup_queue: Vec<(u64, PathBuf, bool, bool)>,
    open_limiter: OpenLimiter,
    settings: Settings,
    data_dir: PathBuf,
    /// Serializes settings/session/draft/autosave writes on a worker thread.
    persist: Arc<Persist>,
    dark: bool,
    sidebar_open: bool,
    sidebar_width: f32,
    sidebar_resizing: bool,
    sidebar_tab: SidebarTab,
    workspace: Option<PathBuf>,
    workspace_tree: Option<files::Tree>,
    workspace_watcher: Option<RecommendedWatcher>,
    docs_watcher: Option<RecommendedWatcher>,
    docs_watch_paths: Vec<PathBuf>,
    activation_subscription: Option<gpui::Subscription>,
    open_folders: HashSet<PathBuf>,
    tree_selection: HashSet<PathBuf>,
    tree_filter: String,
    tree_anchor: Option<PathBuf>,
    tree_visible: Vec<PathBuf>,
    inline_rename: Option<InlineRename>,
    show_settings: bool,
    settings_query: String,
    show_recent: bool,
    show_recovery: bool,
    recovery_rows: Vec<RecoveryRow>,
    show_command_palette: bool,
    command_query: String,
    command_sel: usize,
    quick_open: bool,
    quick_query: String,
    quick_sel: usize,
    quick_files: Vec<PathBuf>,
    quick_results: Vec<PathBuf>,
    quick_scanning: bool,
    quick_scan_root: Option<PathBuf>,
    quick_generation: u64,
    quick_cancel: Option<Arc<AtomicBool>>,
    closed_tabs: Vec<PathBuf>,
    snippet_store: snippets::Store,
    show_snippets: bool,
    snippet_query: String,
    snippet_sel: usize,
    snippet_group_filter: Option<usize>,
    snippet_form: Option<SnippetForm>,
    snippet_group_form: Option<SnippetGroupForm>,
    recording_shortcut: Option<CommandId>,
    show_app_menu: bool,
    show_encoding_menu: bool,
    show_hex_encoding_menu: bool,
    show_eol_menu: bool,
    show_language_menu: bool,
    show_font_picker: bool,
    font_families: Vec<String>,
    font_wheel_accum: f32,
    font_wheel_last: Option<Instant>,
    context_menu: Option<ContextMenu>,
    prompt: Option<Prompt>,
    dialog: Option<DecisionDialog>,
    /// Text documents waiting for a background reload after an external
    /// change; render starts them with the open executor.
    pending_reloads: Vec<(u64, PathBuf)>,
    show_tools: bool,
    show_statistics: bool,
    show_characters: bool,
    search_open: bool,
    search_scope: SearchScope,
    search_query: String,
    search_case: bool,
    search_word: bool,
    search_regex: bool,
    search_hex: bool,
    search_rows: Vec<SearchRow>,
    search_sel: usize,
    search_error: String,
    search_busy: bool,
    search_truncated: bool,
    search_skipped: usize,
    search_collapsed: HashSet<String>,
    search_file_filter: Option<String>,
    search_include_filter: String,
    search_exclude_filter: String,
    search_generation: u64,
    search_cancel: Option<Arc<AtomicBool>>,
    replace_preview: Option<ReplacePreview>,
    replace_checked: HashSet<PathBuf>,
    replace_busy: bool,
    replace_cancel: Option<Arc<AtomicBool>>,
    replace_generation: u64,
    large_find_open: bool,
    large_find_query: String,
    large_find_case: bool,
    large_find_word: bool,
    large_find_regex: bool,
    large_find_hits: Vec<u64>,
    large_find_sel: usize,
    large_find_busy: bool,
    large_find_generation: u64,
    large_find_cancel: Option<Arc<AtomicBool>>,
    remote_images: HashMap<String, RemoteImage>,
    mermaid_cache: Rc<RefCell<mermaid::MermaidCache>>,
    mermaid_queue: VecDeque<mermaid::MermaidJob>,
    mermaid_inflight: usize,
    function_list_loading: Option<u64>,
    function_list_loaded: Option<u64>,
    outline_hover_tab: Option<u64>,
    outline_hover_button: bool,
    outline_hover_panel: bool,
    outline_hover_gen: u64,
    code_outline_gen: u64,
    code_outline_request_gen: u64,
    pending_focus_tab: Option<usize>,
    external_drop_hover: bool,
    show_diff: bool,
    diff: Option<Entity<DiffEditor>>,
    diff_a: Option<usize>,
    diff_b: Option<usize>,
    diff_picker: Option<u8>,
    diff_identical: bool,
    diff_ignore_whitespace: bool,
    diff_ignore_case: bool,
    diff_ignore_blank_lines: bool,
    /// Per-document gutter bookmarks/marks, addressed by stable document id.
    bookmarks: HashMap<u64, Vec<Bookmark>>,
    /// Next color for a newly toggled bookmark.
    bookmark_color: u8,
    nav_back: Vec<NavEntry>,
    nav_forward: Vec<NavEntry>,
    /// Set while applying a history entry so it is not recorded again.
    nav_suppress: bool,
    /// A line/column requested on the command line, applied when its file
    /// finishes opening.
    cli_goto: Option<(PathBuf, u32, u32)>,
    /// Compare that waits for a file being opened (picker or recent list).
    pending_compare: Option<PendingCompare>,
    /// The recent-files overlay was opened to pick a compare target.
    compare_recent: bool,
    status: String,
    startup_ms: f64,
    /// One-shot maintenance (cache pruning, starter snippets) deferred past
    /// the first frame so startup is not waiting on readdir/stat/fsync.
    startup_maintenance: bool,
    snippet_needs_save: bool,
    /// Recent render durations in milliseconds, logged as p50/p95/max every
    /// few hundred frames.
    frame_times: VecDeque<f32>,
    frame_count: u64,
    /// Debounces shell re-renders while the user types; the editor paints
    /// itself independently.
    edit_notify_gen: u64,
    /// Least-recent document statistics computation for the open panel.
    stats_cache: Option<StatsCache>,
    stats_pending: Option<(u64, usize)>,
    stats_generation: u64,
    preview_cache: Option<PreviewCache>,
    /// Local preview images already prepared (or rejected) by the background
    /// resize step, so the render path never decodes a large image.
    prepared_images: HashMap<PathBuf, PreparedImage>,
    workspace_row_cache: Option<WorkspaceRowCache>,
    command_cache: Option<CommandCache>,
    /// Bumped when a remote image download finishes, so the cached preview
    /// picks up the local path.
    remote_image_revision: u64,
    /// A tab that asked to close after its asynchronous save finishes.
    close_after_save: Option<(u64, u64)>,
    /// Pending text saves from Save All, with their completed counts.
    save_batch_remaining: Option<usize>,
    save_batch_saved: usize,
    save_batch_failed: usize,
    drafts: Option<draft::Store>,
    draft_by_path: HashMap<String, String>,
    instance_rx: Option<Receiver<Vec<String>>>,
    pending_instance_paths: Vec<String>,
    languages_requested: bool,
    first_frame_logged: bool,
}

impl ZPad {
    #[allow(clippy::too_many_arguments)]
    fn new(
        settings: Settings,
        data_dir: PathBuf,
        persist: Arc<Persist>,
        restored: session::Session,
        initial: Option<PathBuf>,
        initial_goto: Option<(u32, u32)>,
        instance_rx: Option<Receiver<Vec<String>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let dark = zpad_theme::resolve(&settings.theme, true).dark;
        // Qem's mmap snapshot files can be as large as the source; keep them
        // in ZPad's cache instead of beside the user's document. Qem accepts
        // an absolute scratch directory through QEM_TMP_DIR.
        let qem_tmp = data_dir.join("cache").join("qem");
        let _ = std::fs::create_dir_all(&qem_tmp);
        unsafe {
            std::env::set_var("QEM_TMP_DIR", &qem_tmp);
        }
        let restore_session = settings.restore_session;
        let (drafts, draft_by_path) = if settings.keep_unsaved {
            match draft::Store::open(&data_dir.join("drafts")) {
                Ok(store) => {
                    let by_path = store
                        .entries()
                        .iter()
                        .filter_map(|entry| entry.path.clone().map(|path| (path, entry.id.clone())))
                        .collect();
                    (Some(store), by_path)
                }
                Err(err) => {
                    tracing::warn!(%err, "open drafts");
                    (None, HashMap::new())
                }
            }
        } else {
            (None, HashMap::new())
        };
        let sidebar_open = if restore_session {
            restored.sidebar_open
        } else {
            settings.sidebar_open
        };
        let sidebar_width = if restore_session {
            restored.sidebar_width
        } else {
            settings.sidebar_width
        }
        .clamp(180.0, 360.0);
        let mut snippet_store =
            snippets::Store::open(&data_dir).unwrap_or_else(|_| snippets::Store::empty(&data_dir));
        // Cache pruning walks directory trees and stats every entry; the
        // starter snippet write is an fsync. Both are deferred past the first
        // frame in `render` so startup never waits for them.
        let snippet_needs_save = snippet_store.groups().is_empty();
        if snippet_needs_save {
            *snippet_store.groups_mut() = snippets::default_store().groups;
        }
        let mut this = Self {
            docs: Vec::new(),
            tabs: Vec::new(),
            active: 0,
            split: None,
            secondary: None,
            split_ratio: 0.5,
            focused_pane: PaneKind::Primary,
            split_dragging: false,
            tab_scroll: gpui::ScrollHandle::new(),
            secondary_scroll: gpui::ScrollHandle::new(),
            next_doc: 1,
            next_tab: 1,
            next_untitled: 1,
            next_open: 1,
            startup_gate: true,
            startup_queue: Vec::new(),
            open_limiter: OpenLimiter::new(3),
            settings,
            data_dir,
            persist,
            dark,
            sidebar_open,
            sidebar_width,
            sidebar_resizing: false,
            sidebar_tab: if restored
                .root
                .as_ref()
                .is_some_and(|root| PathBuf::from(root).is_dir())
            {
                SidebarTab::Workspace
            } else {
                SidebarTab::OpenFiles
            },
            workspace: restored
                .root
                .as_ref()
                .map(PathBuf::from)
                .filter(|path| path.is_dir()),
            workspace_tree: None,
            workspace_watcher: None,
            docs_watcher: None,
            docs_watch_paths: Vec::new(),
            activation_subscription: None,
            open_folders: HashSet::new(),
            tree_selection: HashSet::new(),
            tree_filter: String::new(),
            tree_anchor: None,
            tree_visible: Vec::new(),
            inline_rename: None,
            show_settings: false,
            settings_query: String::new(),
            show_recent: false,
            show_recovery: false,
            recovery_rows: Vec::new(),
            show_command_palette: false,
            command_query: String::new(),
            command_sel: 0,
            quick_open: false,
            quick_query: String::new(),
            quick_sel: 0,
            quick_files: Vec::new(),
            quick_results: Vec::new(),
            quick_scanning: false,
            quick_scan_root: None,
            quick_generation: 0,
            quick_cancel: None,
            closed_tabs: Vec::new(),
            snippet_store,
            show_snippets: false,
            snippet_query: String::new(),
            snippet_sel: 0,
            snippet_group_filter: None,
            snippet_form: None,
            snippet_group_form: None,
            recording_shortcut: None,
            show_app_menu: false,
            show_encoding_menu: false,
            show_hex_encoding_menu: false,
            show_eol_menu: false,
            show_language_menu: false,
            show_font_picker: false,
            font_families: Vec::new(),
            font_wheel_accum: 0.0,
            font_wheel_last: None,
            context_menu: None,
            prompt: None,
            dialog: None,
            pending_reloads: Vec::new(),
            show_tools: false,
            show_statistics: false,
            show_characters: false,
            search_open: false,
            search_scope: SearchScope::CurrentFile,
            search_query: String::new(),
            search_case: false,
            search_word: false,
            search_regex: false,
            search_hex: false,
            search_rows: Vec::new(),
            search_sel: 0,
            search_error: String::new(),
            search_busy: false,
            search_truncated: false,
            search_skipped: 0,
            search_collapsed: HashSet::new(),
            search_file_filter: None,
            search_include_filter: String::new(),
            search_exclude_filter: String::new(),
            search_generation: 0,
            search_cancel: None,
            replace_preview: None,
            replace_checked: HashSet::new(),
            replace_busy: false,
            replace_cancel: None,
            replace_generation: 0,
            large_find_open: false,
            large_find_query: String::new(),
            large_find_case: false,
            large_find_word: false,
            large_find_regex: false,
            large_find_hits: Vec::new(),
            large_find_sel: 0,
            large_find_busy: false,
            large_find_generation: 0,
            large_find_cancel: None,
            remote_images: HashMap::new(),
            mermaid_cache: Rc::new(RefCell::new(mermaid::MermaidCache::default())),
            mermaid_queue: VecDeque::new(),
            mermaid_inflight: 0,
            function_list_loading: None,
            function_list_loaded: None,
            outline_hover_tab: None,
            outline_hover_button: false,
            outline_hover_panel: false,
            outline_hover_gen: 0,
            code_outline_gen: 0,
            code_outline_request_gen: 0,
            pending_focus_tab: None,
            external_drop_hover: false,
            show_diff: false,
            diff: None,
            diff_a: None,
            diff_b: None,
            diff_picker: None,
            diff_identical: false,
            diff_ignore_whitespace: true,
            diff_ignore_case: false,
            diff_ignore_blank_lines: false,
            bookmarks: HashMap::new(),
            bookmark_color: 0,
            nav_back: Vec::new(),
            nav_forward: Vec::new(),
            nav_suppress: false,
            cli_goto: initial
                .clone()
                .zip(initial_goto)
                .map(|(path, (line, column))| (path, line, column)),
            pending_compare: None,
            compare_recent: false,
            status: String::new(),
            startup_ms: START.elapsed().as_secs_f64() * 1000.0,
            startup_maintenance: true,
            snippet_needs_save,
            frame_times: VecDeque::with_capacity(240),
            frame_count: 0,
            edit_notify_gen: 0,
            stats_cache: None,
            stats_pending: None,
            stats_generation: 0,
            preview_cache: None,
            prepared_images: HashMap::new(),
            workspace_row_cache: None,
            command_cache: None,
            remote_image_revision: 0,
            close_after_save: None,
            save_batch_remaining: None,
            save_batch_saved: 0,
            save_batch_failed: 0,
            drafts,
            draft_by_path,
            instance_rx,
            pending_instance_paths: Vec::new(),
            languages_requested: false,
            first_frame_logged: false,
        };

        if let Some(root) = this.workspace.clone() {
            this.workspace_tree = Some(files::Tree::new(root, this.settings.show_hidden));
        }
        this.watch_workspace(cx);
        if restore_session {
            let mut missing = 0usize;
            this.focused_pane = PaneKind::Primary;
            let mut left_indices = Vec::new();
            let active_left = usize::try_from(restored.left.active).unwrap_or(0);
            for (position, tab) in restored.left.tabs.iter().enumerate() {
                let Some(path) = tab.path.as_ref() else {
                    continue;
                };
                let path = PathBuf::from(path);
                // The active tab and documents with an unsaved draft load
                // immediately; the rest stay deferred until first activation.
                // Deferred tabs skip the existence stat here: the worker
                // reports a missing file on activation, and a large session
                // does not pay one stat per tab before the first frame.
                let has_draft = this.draft_by_path.contains_key(&path.display().to_string());
                let load = position == active_left || has_draft;
                if load && !path.is_file() {
                    missing += 1;
                    continue;
                }
                let index = if load {
                    this.open_path(path.clone(), window, cx);
                    this.focused_index()
                } else {
                    this.push_deferred_document(path.clone(), PaneKind::Primary, cx);
                    Some(this.tabs.len() - 1)
                };
                if let Some(index) = index {
                    this.tabs[index].pinned = tab.pinned;
                    this.restore_tab_scroll(index, tab.scroll_y, cx);
                    left_indices.push(index);
                }
            }
            if let Some(&index) = restored
                .left
                .active
                .try_into()
                .ok()
                .and_then(|active: usize| left_indices.get(active))
            {
                this.active = index;
            }

            let axis = match restored.split.as_deref() {
                Some("vertical") => Some(SplitAxis::Vertical),
                Some("horizontal") => Some(SplitAxis::Horizontal),
                _ => None,
            };
            if !restored.right.tabs.is_empty() {
                this.split = axis.or(Some(SplitAxis::Horizontal));
                this.focused_pane = PaneKind::Secondary;
                let mut right_indices = Vec::new();
                let active_right = usize::try_from(restored.right.active).unwrap_or(0);
                for (position, tab) in restored.right.tabs.iter().enumerate() {
                    let Some(path) = tab.path.as_ref() else {
                        continue;
                    };
                    let path = PathBuf::from(path);
                    let has_draft = this.draft_by_path.contains_key(&path.display().to_string());
                    let load = position == active_right || has_draft;
                    if load && !path.is_file() {
                        missing += 1;
                        continue;
                    }
                    let index = if load {
                        this.open_path(path.clone(), window, cx);
                        this.focused_index()
                    } else {
                        this.push_deferred_document(path.clone(), PaneKind::Secondary, cx);
                        Some(this.tabs.len() - 1)
                    };
                    if let Some(index) = index {
                        this.tabs[index].pinned = tab.pinned;
                        this.restore_tab_scroll(index, tab.scroll_y, cx);
                        right_indices.push(index);
                    }
                }
                this.secondary = restored
                    .right
                    .active
                    .try_into()
                    .ok()
                    .and_then(|active: usize| right_indices.get(active).copied())
                    .or_else(|| this.pane_first(PaneKind::Secondary));
                this.focused_pane = if restored.active_pane == 1 {
                    PaneKind::Secondary
                } else {
                    PaneKind::Primary
                };
            } else if axis.is_some() && restored.secondary >= 0 {
                // Legacy shared-tab-list session: duplicate the remembered
                // tab into the new secondary pane.
                let old_index = restored.secondary as usize;
                if let Some(&tab_index) = left_indices.get(old_index) {
                    this.split = axis;
                    let doc_index = this.tabs[tab_index].doc;
                    let scroll_y = restored
                        .left
                        .tabs
                        .get(old_index)
                        .map(|tab| tab.scroll_y)
                        .unwrap_or(0.0);
                    this.focused_pane = PaneKind::Secondary;
                    let new_index =
                        this.add_tab_for_doc(doc_index, PaneKind::Secondary, false, window, cx);
                    this.secondary = Some(new_index);
                    this.restore_tab_scroll(new_index, scroll_y, cx);
                    this.focused_pane = if restored.active_pane == 1 {
                        PaneKind::Secondary
                    } else {
                        PaneKind::Primary
                    };
                }
            }
            if missing > 0 {
                this.status = format!(
                    "{missing} session file{} no longer exist{}",
                    if missing == 1 { "" } else { "s" },
                    if missing == 1 { "s" } else { "" }
                );
            }
        }
        // Drafts that were not already applied while restoring the session
        // are surfaced in the recovery dialog instead of being opened
        // silently or dropped.
        this.refresh_recovery_rows();
        this.show_recovery = !this.recovery_rows.is_empty();
        this.split_ratio = restored.split_ratio.clamp(0.2, 0.8);
        this.clamp_secondary();
        if restore_session {
            // The restore loops focus each tab as it opens; move focus back
            // to the saved active tab (and pane) so typing goes there.
            let pane = if restored.active_pane == 1 && this.split.is_some() {
                PaneKind::Secondary
            } else {
                PaneKind::Primary
            };
            this.focused_pane = pane;
            this.pending_focus_tab = this.pane_active(pane);
            // Restoring panes opens tabs one by one; persist the final
            // active pane so the next launch starts the same way.
            this.save_session(cx);
        }
        if let Some(path) = initial {
            this.open_any(path, window, cx);
        }
        this
    }

    fn palette(&self) -> &'static Theme {
        zpad_theme::resolve(&self.settings.theme, self.dark)
    }

    /// Coalesces edit-driven shell re-renders. Typing still repaints the
    /// editor immediately; only the surrounding chrome (status line, tab
    /// dirty marker, sidebar rows) waits for a short idle gap.
    fn schedule_edit_notify(&mut self, cx: &mut Context<Self>) {
        self.edit_notify_gen = self.edit_notify_gen.wrapping_add(1);
        let generation = self.edit_notify_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(120))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.edit_notify_gen == generation {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Records one render duration and logs p50/p95/max every 300 frames.
    /// This is the measurement the optimization work is judged against.
    fn note_frame(&mut self, elapsed: Duration) {
        self.frame_count += 1;
        if self.frame_times.len() >= 240 {
            self.frame_times.pop_front();
        }
        self.frame_times.push_back(elapsed.as_secs_f32() * 1000.0);
        if self.frame_count.is_multiple_of(300) && !self.frame_times.is_empty() {
            let mut sorted: Vec<f32> = self.frame_times.iter().copied().collect();
            sorted.sort_by(f32::total_cmp);
            let p50 = sorted[sorted.len() / 2];
            let p95 = sorted[(sorted.len() * 95 / 100).min(sorted.len() - 1)];
            let max = *sorted.last().unwrap_or(&0.0);
            tracing::info!(
                frames = sorted.len(),
                p50_ms = p50,
                p95_ms = p95,
                max_ms = max,
                "render frame time"
            );
        }
    }

    fn focused_index(&self) -> Option<usize> {
        match self.focused_pane {
            PaneKind::Primary => self
                .tabs
                .get(self.active)
                .filter(|tab| tab.pane == PaneKind::Primary)
                .map(|_| self.active),
            PaneKind::Secondary => self.secondary.filter(|index| {
                self.tabs
                    .get(*index)
                    .is_some_and(|tab| tab.pane == PaneKind::Secondary)
            }),
        }
    }

    fn pane_active(&self, pane: PaneKind) -> Option<usize> {
        match pane {
            PaneKind::Primary => self
                .tabs
                .get(self.active)
                .filter(|tab| tab.pane == PaneKind::Primary)
                .map(|_| self.active),
            PaneKind::Secondary => self.secondary.filter(|index| {
                self.tabs
                    .get(*index)
                    .is_some_and(|tab| tab.pane == PaneKind::Secondary)
            }),
        }
    }

    fn pane_first(&self, pane: PaneKind) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.pane == pane)
    }

    fn pane_has_tabs(&self, pane: PaneKind) -> bool {
        self.tabs.iter().any(|tab| tab.pane == pane)
    }

    fn set_pane_active(&mut self, pane: PaneKind, index: usize) {
        match pane {
            PaneKind::Primary => self.active = index,
            PaneKind::Secondary => self.secondary = Some(index),
        }
    }

    fn active_tab(&self) -> Option<&Tab> {
        self.focused_index().and_then(|index| self.tabs.get(index))
    }

    fn active_doc(&self) -> Option<&DocumentState> {
        self.active_tab().map(|tab| &self.docs[tab.doc])
    }

    fn active_editor(&self) -> Option<Entity<CodeEditor>> {
        self.active_tab().and_then(|tab| tab.editor.clone())
    }

    fn active_status(&self, cx: &App) -> String {
        let Some(doc) = self.active_doc() else {
            return "ZPad".into();
        };
        if doc.is_pending() {
            return format!(
                "{} · opening…",
                doc.path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| self.doc_name(doc))
            );
        }
        if doc.is_deferred() {
            return format!(
                "{} · not loaded yet",
                doc.path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| self.doc_name(doc))
            );
        }
        if let Some(large) = doc.large() {
            let lines = large
                .source
                .known_line_count()
                .map(|count| format!("{count} lines"))
                .unwrap_or_else(|| "indexing…".into());
            let suffix = if let Some(error) = large.index_error.as_ref() {
                format!(" · {error}")
            } else if large.indexing {
                " · indexing".to_string()
            } else {
                String::new()
            };
            return format!(
                "{} · Plain Text · {} · read-only mmap · {} · {} bytes{}",
                doc.path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| self.doc_name(doc)),
                large.source.eol(),
                lines,
                doc.size,
                suffix
            );
        }
        if let Some(qem) = doc.qem() {
            let qem = qem.borrow();
            let cursor = qem.cursor();
            return format!(
                "{} · Qem huge · {} · Ln {}, Col {} · {} lines · {} bytes{}{}",
                doc.path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| self.doc_name(doc)),
                qem.encoding_label(),
                cursor.line0() + 1,
                cursor.col0() + 1,
                qem.row_count(),
                doc.size,
                if qem.is_dirty() { " · unsaved" } else { "" },
                if qem.is_indexing() {
                    " · indexing"
                } else {
                    ""
                }
            );
        }
        if let Some(hex) = doc.hex() {
            return format!(
                "{} · Binary · Hex · {} bytes · offset 0x{:X}{}",
                hex.path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "Untitled".into()),
                hex.size,
                hex.cursor,
                if hex.dirty { " · unsaved" } else { "" }
            );
        }
        let Some(model) = doc.model() else {
            return "ZPad".into();
        };
        let model = model.read(cx);
        let (line, column, selected) = self
            .active_editor()
            .map(|editor| {
                let editor = editor.read(cx);
                let selections = editor.selections();
                let head = selections
                    .first()
                    .map(|s| s.head.to_monaco())
                    .unwrap_or((1, 1));
                let selected = selections.iter().filter(|s| !s.is_empty()).count();
                (head.0, head.1, selected)
            })
            .unwrap_or((1, 1, 0));
        let (line_count, size) = if doc.size <= 1 << 20 {
            let text = model.text();
            (file::line_count(&text), text.len() as u64)
        } else {
            (doc.line_count, doc.size)
        };
        format!(
            "{} · Ln {}, Col {}{} · {} lines · {} bytes{}",
            doc.path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| self.doc_name(doc)),
            line,
            column,
            if selected > 0 {
                format!(" · {selected} selected")
            } else {
                String::new()
            },
            line_count,
            size,
            if self.doc_is_dirty(doc, cx) {
                " · unsaved"
            } else {
                ""
            }
        )
    }

    fn doc_name(&self, doc: &DocumentState) -> String {
        doc.path
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("untitled-{}.txt", doc.id))
    }

    fn search_target_name(&self, target: &SearchTarget) -> String {
        match target {
            SearchTarget::Doc(doc) => self.doc_name(&self.docs[*doc]),
            SearchTarget::Path(path) => self
                .workspace
                .as_ref()
                .and_then(|root| path.strip_prefix(root).ok())
                .unwrap_or(path)
                .display()
                .to_string(),
        }
    }

    fn doc_is_dirty(&self, doc: &DocumentState, cx: &App) -> bool {
        if doc.is_large() {
            return false;
        }
        if let Some(qem) = doc.qem() {
            return qem.borrow().is_dirty();
        }
        if let Some(hex) = doc.hex() {
            return hex.dirty;
        }
        doc.draft_dirty
            || doc
                .model()
                .is_some_and(|model| model.read(cx).version() != doc.saved_version)
    }

    fn find_open_doc(&self, path: &PathBuf) -> Option<usize> {
        self.docs
            .iter()
            .position(|doc| doc.path.as_ref() == Some(path))
    }

    /// Creates a document and tab with no backend yet. The synchronous
    /// `add_document` path fills it immediately; the background open
    /// executor fills it when its worker finishes, so the tab (name, pane,
    /// position) exists before any disk I/O starts.
    fn push_document_shell(
        &mut self,
        path: Option<PathBuf>,
        transient: bool,
        cx: &mut Context<Self>,
    ) -> usize {
        if self.active_tab().is_some() {
            self.record_navigation(cx);
        }
        let pane = self.focused_pane;
        let doc = self.push_document_shell_in_pane(path, transient, pane, cx);
        self.set_pane_active(pane, self.tabs.len() - 1);
        doc
    }

    fn push_document_shell_in_pane(
        &mut self,
        path: Option<PathBuf>,
        transient: bool,
        pane: PaneKind,
        _cx: &mut Context<Self>,
    ) -> usize {
        let id = self.next_doc;
        self.next_doc += 1;
        let doc_slot = std::rc::Rc::new(std::cell::Cell::new(usize::MAX));
        self.docs.push(DocumentState {
            id,
            slot: doc_slot.clone(),
            _subscription: None,
            path,
            model: None,
            large: None,
            qem: None,
            hex: None,
            pending: None,
            deferred: false,
            encoding: Encoding::Utf8,
            read_only: false,
            size: 0,
            line_count: 0,
            saved_version: 0,
            modified: SystemTime::UNIX_EPOCH,
            draft_id: None,
            draft_dirty: false,
            draft_gen: 0,
            draft_since: None,
            suppress_edit_events: false,
            autosave_conflict: false,
            bookmark_subscriptions: Vec::new(),
        });
        let doc = self.docs.len() - 1;
        doc_slot.set(doc);
        let tab_id = self.next_tab;
        self.next_tab += 1;
        self.tabs.push(Tab {
            id: tab_id,
            doc,
            pane,
            editor: None,
            transient,
            pinned: false,
            preview: false,
            preview_scroll: gpui::ScrollHandle::new(),
            show_outline: false,
            outline: Vec::new(),
            outline_anchors: Vec::new(),
            large_search_line: None,
            show_code_outline: false,
            code_outline: Vec::new(),
            preview_sync: None,
            pending_scroll: None,
        });
        doc
    }

    /// Creates a tab whose file is only read when the tab is first
    /// activated. Session restore uses this for every non-active tab, so
    /// startup cost no longer grows with the number of restored files.
    fn push_deferred_document(
        &mut self,
        path: PathBuf,
        pane: PaneKind,
        cx: &mut Context<Self>,
    ) -> usize {
        let doc = self.push_document_shell_in_pane(Some(path), false, pane, cx);
        self.docs[doc].deferred = true;
        self.set_pane_active(pane, self.tabs.len() - 1);
        doc
    }

    #[allow(clippy::too_many_arguments)]
    fn add_document(
        &mut self,
        path: Option<PathBuf>,
        text: String,
        encoding: Encoding,
        read_only: bool,
        line_count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let doc = self.push_document_shell(path.clone(), false, cx);
        let buffer = gpui_monaco::text::Buffer::new(&text);
        self.install_text_document(
            doc, path, buffer, encoding, read_only, line_count, window, cx,
        );
        doc
    }

    #[allow(clippy::too_many_arguments)]
    fn install_text_document(
        &mut self,
        doc_index: usize,
        path: Option<PathBuf>,
        buffer: gpui_monaco::text::Buffer,
        encoding: Encoding,
        read_only: bool,
        line_count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let doc_id = self.docs[doc_index].id;
        self.bookmarks.remove(&doc_id);
        let size = buffer.len() as u64;
        let uri = path
            .as_ref()
            .map(|path| format!("file://{}", path.display()))
            .unwrap_or_else(|| {
                format!(
                    "file:///untitled-{}.txt",
                    self.docs.get(doc_index).map(|doc| doc.id).unwrap_or(0)
                )
            });
        let settings = self.settings.clone();
        let degrade = read_only || size > DEGRADE_BYTES || line_count > DEGRADE_LINES;
        let model_options = ModelOptions {
            tab_size: settings.tab_size,
            indent_size: settings.tab_size,
            insert_spaces: !settings.use_tabs,
            detect_indentation: settings.indent_detect,
            default_eol: match settings.default_line_ending.as_str() {
                "\r\n" => gpui_monaco::text::LineEnding::Crlf,
                "\r" => gpui_monaco::text::LineEnding::Cr,
                _ => gpui_monaco::text::LineEnding::Lf,
            },
            ..Default::default()
        };
        let model = cx.new(|_| {
            TextModel::from_buffer(buffer)
                .with_options(model_options)
                .with_uri(&uri)
        });
        if degrade {
            model.update(cx, |model, cx| model.set_language(None, cx));
        }
        let editor = cx.new(|cx| CodeEditor::new(model.clone(), window, cx));
        let options = editor_options_for(&settings, read_only, degrade);
        editor.update(cx, |editor, cx| editor.update_options(options, cx));
        let bookmark_subscription = self.gutter_bookmark_subscription(&editor, doc_id, cx);
        if let Some(doc) = self.docs.get_mut(doc_index) {
            doc.bookmark_subscriptions.clear();
            doc.bookmark_subscriptions
                .push((editor.entity_id(), bookmark_subscription));
        }

        let doc_slot = self
            .docs
            .get(doc_index)
            .map(|doc| doc.slot.clone())
            .unwrap_or_else(|| std::rc::Rc::new(std::cell::Cell::new(usize::MAX)));
        let slot = doc_slot.clone();
        let subscription = cx.subscribe(
            &model,
            move |this: &mut Self, _, event: &TextModelEvent, cx| {
                if matches!(event, TextModelEvent::Edited { .. }) {
                    let index = slot.get();
                    if index < this.docs.len() && !this.docs[index].suppress_edit_events {
                        this.docs[index].draft_gen += 1;
                        this.docs[index].draft_dirty = true;
                        this.schedule_draft(index, cx);
                        if this.docs[index].draft_since.is_none() {
                            this.docs[index].draft_since = Some(Instant::now());
                            this.schedule_draft_max(index, cx);
                        }
                        if this.settings.auto_save {
                            this.schedule_autosave(index, cx);
                        }
                        let function_list_active = this.sidebar_open
                            && this.sidebar_tab == SidebarTab::FunctionList
                            && this
                                .focused_index()
                                .and_then(|focused| this.tabs.get(focused))
                                .is_some_and(|tab| tab.doc == index);
                        if function_list_active {
                            this.function_list_loaded = None;
                        }
                        if function_list_active
                            || this
                                .tabs
                                .iter()
                                .any(|tab| tab.doc == index && tab.show_code_outline)
                        {
                            this.schedule_code_outline_refresh(index, cx);
                        }
                    }
                    let suppressed = this
                        .docs
                        .get(index)
                        .is_some_and(|doc| doc.suppress_edit_events);
                    this.status.clear();
                    if !suppressed {
                        // The editor repaints itself; rebuild the shell
                        // (toolbar, sidebar, tabs, status) on a short delay
                        // instead of on every keystroke.
                        this.schedule_edit_notify(cx);
                    }
                } else if matches!(event, TextModelEvent::LanguageChanged { .. }) {
                    // A manually chosen language has a different grammar and
                    // therefore a different set of Function List symbols.
                    let index = slot.get();
                    if index < this.docs.len() {
                        this.function_list_loaded = None;
                        this.function_list_loading = None;
                        let function_list_active = this.sidebar_open
                            && this.sidebar_tab == SidebarTab::FunctionList
                            && this
                                .focused_index()
                                .and_then(|focused| this.tabs.get(focused))
                                .is_some_and(|tab| tab.doc == index);
                        if function_list_active
                            || this
                                .tabs
                                .iter()
                                .any(|tab| tab.doc == index && tab.show_code_outline)
                        {
                            this.schedule_code_outline_refresh(index, cx);
                        }
                    }
                    cx.notify();
                }
            },
        );
        let saved_version = model.read(cx).version();
        {
            let doc = &mut self.docs[doc_index];
            doc._subscription = Some(subscription);
            doc.path = path;
            doc.model = Some(model.clone());
            doc.large = None;
            doc.qem = None;
            doc.hex = None;
            doc.pending = None;
            doc.deferred = false;
            doc.encoding = encoding;
            doc.read_only = read_only;
            doc.size = size;
            doc.line_count = line_count;
            doc.saved_version = saved_version;
            doc.modified = SystemTime::UNIX_EPOCH;
            doc.draft_dirty = false;
            doc.autosave_conflict = false;
        }
        for tab in &mut self.tabs {
            if tab.doc == doc_index {
                tab.editor = Some(editor.clone());
            }
        }
        let active_is_doc = self
            .focused_index()
            .and_then(|index| self.tabs.get(index))
            .is_some_and(|tab| tab.doc == doc_index);
        if active_is_doc {
            window.focus(&editor.focus_handle(cx), cx);
        }
        cx.notify();
    }

    fn schedule_draft(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.drafts.is_none() {
            return;
        }
        let generation = self.docs[index].draft_gen;
        let doc_id = self.docs[index].id;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let _ = this.update(cx, |this, cx| {
                this.write_draft(index, generation, doc_id, cx)
            });
        })
        .detach();
    }

    fn schedule_draft_max(&mut self, index: usize, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            let _ = this.update(cx, |this, cx| {
                let Some((generation, doc_id)) =
                    this.docs.get(index).map(|doc| (doc.draft_gen, doc.id))
                else {
                    return;
                };
                this.write_draft(index, generation, doc_id, cx);
                if let Some(doc) = this.docs.get_mut(index) {
                    doc.draft_since = None;
                }
            });
        })
        .detach();
    }

    fn schedule_hex_draft(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.drafts.is_none() {
            return;
        }
        let Some(doc) = self.docs.get_mut(index) else {
            return;
        };
        if !doc.hex().is_some_and(|hex| hex.dirty) {
            return;
        }
        let first = doc.draft_since.is_none();
        doc.draft_gen = doc.draft_gen.wrapping_add(1);
        doc.draft_dirty = true;
        if first {
            doc.draft_since = Some(Instant::now());
        }
        self.schedule_draft(index, cx);
        if first {
            self.schedule_draft_max(index, cx);
        }
    }

    fn schedule_autosave(&mut self, index: usize, cx: &mut Context<Self>) {
        if !self.settings.auto_save {
            return;
        }
        let generation = self.docs[index].draft_gen;
        let doc_id = self.docs[index].id;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1200))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.autosave_doc(index, generation, doc_id, cx)
            });
        })
        .detach();
    }

    fn autosave_doc(&mut self, index: usize, generation: u64, doc_id: u64, cx: &mut Context<Self>) {
        if !self.settings.auto_save {
            return;
        }
        let Some(doc) = self.docs.get(index) else {
            return;
        };
        if doc.id != doc_id
            || doc.draft_gen != generation
            || doc.read_only
            || doc.size > 20 << 20
            || doc.line_count > 500_000
        {
            return;
        }
        let Some(path) = doc.path.clone() else {
            return;
        };
        let Some(model) = doc.model().cloned() else {
            return;
        };
        if model.read(cx).version() == doc.saved_version {
            return;
        }
        let expected_modified = doc.modified;
        let expected_size = doc.size;
        let encoding = doc.encoding;
        let Ok(meta) = std::fs::metadata(&path) else {
            if let Some(doc) = self.docs.get_mut(index) {
                doc.autosave_conflict = true;
            }
            self.status = format!("Auto-save paused: {} is no longer on disk", path.display());
            cx.notify();
            return;
        };
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if meta.len() != expected_size || modified != expected_modified {
            if let Some(doc) = self.docs.get_mut(index) {
                doc.autosave_conflict = true;
            }
            self.status = format!(
                "Auto-save paused: {} changed on disk; save manually to resolve",
                path.display()
            );
            cx.notify();
            return;
        }
        let snapshot = model.read(cx).buffer().snapshot();
        let version = model.read(cx).version();
        let (tx, rx) = async_channel::bounded(1);
        self.persist.autosave(
            path.clone(),
            encoding,
            snapshot,
            expected_size,
            expected_modified,
            tx,
        );
        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    this.finish_autosave(doc_id, version, result, cx)
                });
            }
        })
        .detach();
    }

    /// Applies the worker's auto-save outcome. `version` is the model
    /// version captured when the snapshot was taken, so edits made while the
    /// write was in flight keep the document dirty and keep their draft.
    fn finish_autosave(
        &mut self,
        doc_id: u64,
        version: usize,
        outcome: persist::AutosaveOutcome,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.docs.iter().position(|doc| doc.id == doc_id) else {
            return;
        };
        let current_version = self.docs[index]
            .model()
            .map(|model| model.read(cx).version());
        let clean = current_version.is_some_and(|current| current <= version);
        match outcome {
            persist::AutosaveOutcome::Written {
                written,
                modified,
                line_count,
            } => {
                {
                    let doc = &mut self.docs[index];
                    doc.size = written;
                    doc.line_count = line_count;
                    doc.saved_version = doc.saved_version.max(version);
                    doc.modified = modified;
                    doc.autosave_conflict = false;
                    if clean {
                        doc.draft_dirty = false;
                    }
                }
                if clean {
                    self.remove_draft(index, cx);
                }
                let path = self.docs[index]
                    .path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default();
                self.status = if clean {
                    format!("Auto-saved {path}")
                } else {
                    format!("Auto-saved {path} (newer edits pending)")
                };
            }
            persist::AutosaveOutcome::Conflict => {
                self.docs[index].autosave_conflict = true;
                let path = self.docs[index]
                    .path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default();
                self.status =
                    format!("Auto-save paused: {path} changed on disk; save manually to resolve");
            }
            persist::AutosaveOutcome::Failed(err) => {
                self.status = format!("Auto-save failed: {err}");
            }
        }
        cx.notify();
    }

    fn write_draft(&mut self, index: usize, generation: u64, doc_id: u64, cx: &mut Context<Self>) {
        let Some(doc) = self.docs.get(index) else {
            return;
        };
        if doc.id != doc_id {
            return;
        }
        if doc.draft_gen != generation || doc.read_only || !doc.draft_dirty {
            return;
        }
        if let Some(hex) = doc.hex() {
            if !hex.dirty || hex.bytes.len() > 64 << 20 {
                return;
            }
            let id = doc
                .draft_id
                .clone()
                .unwrap_or_else(zpad_core::draft::new_id);
            let entry = draft::Entry {
                id: id.clone(),
                path: doc.path.as_ref().map(|path| path.display().to_string()),
                untitled: if doc.path.is_none() { doc.id as u32 } else { 0 },
                encoding: "binary".into(),
                saved_at: 0,
                binary: true,
            };
            let bytes = hex.bytes.clone();
            let entries = match self.drafts.as_mut() {
                Some(store) => store.stage(entry),
                None => return,
            };
            self.persist.draft_bytes(&id, entries, bytes);
            self.docs[index].draft_id = Some(id.clone());
            if let Some(path) = self.docs[index].path.as_ref() {
                self.draft_by_path.insert(path.display().to_string(), id);
            }
            return;
        }
        if doc.size > 20 << 20 || doc.line_count > 500_000 {
            return;
        }
        let Some(model) = doc.model() else {
            return;
        };
        let snapshot = model.read(cx).buffer().snapshot();
        if doc.path.is_none() && snapshot.is_empty() {
            return;
        }
        let id = doc
            .draft_id
            .clone()
            .unwrap_or_else(zpad_core::draft::new_id);
        let entry = draft::Entry {
            id: id.clone(),
            path: doc.path.as_ref().map(|path| path.display().to_string()),
            untitled: if doc.path.is_none() { doc.id as u32 } else { 0 },
            encoding: doc.encoding.id().to_string(),
            saved_at: 0,
            binary: false,
        };
        let entries = match self.drafts.as_mut() {
            Some(store) => store.stage(entry),
            None => return,
        };
        self.persist.draft_text(&id, entries, snapshot);
        self.docs[index].draft_id = Some(id.clone());
        if let Some(path) = self.docs[index].path.as_ref() {
            self.draft_by_path.insert(path.display().to_string(), id);
        }
    }

    fn remove_draft(&mut self, index: usize, _cx: &mut Context<Self>) {
        let Some(doc) = self.docs.get_mut(index) else {
            return;
        };
        let id = doc.draft_id.take();
        doc.draft_dirty = false;
        if let Some(id) = id {
            if let Some(entries) = self.drafts.as_mut().map(|store| store.stage_remove(&id)) {
                self.persist.draft_remove(&id, entries);
            }
            self.draft_by_path.retain(|_, value| value != &id);
        }
    }

    /// Rebuilds the startup recovery list from drafts that are not already
    /// loaded into an open document.
    fn refresh_recovery_rows(&mut self) {
        let loaded: HashSet<String> = self
            .docs
            .iter()
            .filter_map(|doc| doc.draft_id.clone())
            .collect();
        self.recovery_rows = self
            .drafts
            .as_ref()
            .map(|store| {
                store
                    .entries()
                    .iter()
                    .filter(|entry| !loaded.contains(&entry.id))
                    .map(|entry| {
                        let label = entry
                            .path
                            .as_deref()
                            .and_then(|path| Path::new(path).file_name())
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| format!("Untitled {}", entry.untitled.max(1)));
                        let kind = if entry.binary { "Binary" } else { "Text" };
                        let detail = match entry.path.as_deref() {
                            Some(path) if Path::new(path).is_file() => {
                                format!("{kind} · {path}")
                            }
                            Some(path) => format!("{kind} · missing: {path}"),
                            None => format!("{kind} · untitled document"),
                        };
                        RecoveryRow {
                            entry: entry.clone(),
                            label,
                            detail,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
    }

    fn recover_entry(&mut self, entry: draft::Entry, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = entry.path.as_deref().map(PathBuf::from) {
            if path.is_file() {
                self.open_path(path, window, cx);
                self.refresh_recovery_rows();
                self.show_recovery = !self.recovery_rows.is_empty();
                cx.notify();
                return;
            }
            if entry.binary {
                self.status = format!(
                    "Cannot recover binary draft: {} no longer exists",
                    path.display()
                );
                cx.notify();
                return;
            }
        }
        if entry.binary {
            self.status = "Binary drafts require the original file".into();
            cx.notify();
            return;
        }
        let Some(store) = self.drafts.as_ref() else {
            return;
        };
        let Ok(text) = store.text(&entry.id) else {
            self.status = "Could not read recovery copy".into();
            cx.notify();
            return;
        };
        let encoding = Encoding::parse(&entry.encoding);
        let line_count = file::line_count(&text);
        let doc = self.add_document(None, text, encoding, false, line_count, window, cx);
        self.docs[doc].id = u64::from(entry.untitled.max(1));
        self.docs[doc].draft_id = Some(entry.id);
        self.docs[doc].draft_dirty = true;
        self.docs[doc].draft_since = Some(Instant::now());
        if entry.path.is_some() {
            self.status = "Original file is missing; recovered as an untitled document".into();
        }
        self.refresh_recovery_rows();
        self.show_recovery = !self.recovery_rows.is_empty();
        cx.notify();
    }

    fn recover_all_drafts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entries: Vec<draft::Entry> = self
            .recovery_rows
            .iter()
            .map(|row| row.entry.clone())
            .collect();
        for entry in entries {
            self.recover_entry(entry, window, cx);
        }
        self.refresh_recovery_rows();
        self.show_recovery = !self.recovery_rows.is_empty();
        self.save_session(cx);
        cx.notify();
    }

    fn discard_recovery(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(entries) = self.drafts.as_mut().map(|store| store.stage_remove(id)) {
            self.persist.draft_remove(id, entries);
        }
        self.refresh_recovery_rows();
        self.show_recovery = !self.recovery_rows.is_empty();
        cx.notify();
    }

    fn discard_all_recovery(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<String> = self
            .recovery_rows
            .iter()
            .map(|row| row.entry.id.clone())
            .collect();
        if let Some(entries) = self.drafts.as_mut().and_then(|store| {
            let mut last = None;
            for id in &ids {
                last = Some(store.stage_remove(id));
            }
            last
        }) {
            self.persist.draft_purge(ids, entries);
        }
        self.recovery_rows.clear();
        self.show_recovery = false;
        cx.notify();
    }

    fn new_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let seq = self.next_untitled;
        self.next_untitled += 1;
        let encoding = Encoding::parse(&self.settings.default_encoding);
        let doc = self.add_document(None, String::new(), encoding, false, 0, window, cx);
        self.docs[doc].id = u64::from(seq);
        self.scroll_active_into_view();
        self.status.clear();
        self.save_session(cx);
        cx.notify();
    }

    /// Builds and installs the bundled tree-sitter languages on demand. A Go
    /// or plain-text session never needs them; opening Markdown, Rust, JSON
    /// and so on starts this once, in the background, and models re-resolve
    /// their languages when it lands.
    fn ensure_bundled_languages(&mut self, cx: &mut Context<Self>) {
        if self.languages_requested {
            return;
        }
        self.languages_requested = true;
        let (tx, rx) = async_channel::bounded(1);
        let _ = std::thread::Builder::new()
            .name("zpad-languages".into())
            .spawn(move || {
                let _ = tx.send_blocking(languages::registry());
            });
        cx.spawn(async move |this, cx| {
            if let Ok(registry) = rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    gpui_monaco::set_language_registry(cx, registry);
                    // A Function List opened during the startup window saw
                    // Monarch languages (no tags). They all need re-resolving
                    // now that the tree-sitter grammars are installed.
                    this.function_list_loaded = None;
                    this.function_list_loading = None;
                    if let Some(index) = this.focused_index() {
                        let doc_index = this.tabs[index].doc;
                        if this.tabs[index].show_code_outline {
                            this.schedule_code_outline_refresh(doc_index, cx);
                        }
                    }
                    trim_allocator();
                    cx.notify();
                });
                tracing::info!(
                    elapsed_ms = START.elapsed().as_secs_f64() * 1000.0,
                    rss_kb = process_rss_kb().unwrap_or(0),
                    "bundled languages applied"
                );
            }
        })
        .detach();
    }

    fn large_row_height(&self) -> f32 {
        (self.settings.font_size * self.settings.line_height).max(1.0)
    }

    /// `uniform_list` applies a deferred scroll during prepaint, after the
    /// header for that frame was built. One follow-up frame lets the "Ln"
    /// readout reflect the position that was just requested.
    fn schedule_large_repaint(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(16))
                .await;
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }

    /// Picks the source encoding for the large-file path. UTF-16 is detected
    /// from BOM/NUL patterns; otherwise three 1 MiB windows decide whether
    /// the file is UTF-8. Only when a window is invalid do we run the legacy
    /// GB18030/BIG5 detector on that window.
    fn large_file_encoding(path: &Path, file_len: u64) -> Result<Encoding, String> {
        use std::io::Read as _;
        let mut head = Vec::new();
        std::fs::File::open(path)
            .and_then(|file| {
                file.take(LARGE_UTF8_SAMPLE_BYTES as u64)
                    .read_to_end(&mut head)
            })
            .map_err(|err| err.to_string())?;
        if head.starts_with(&[0xEF, 0xBB, 0xBF]) {
            return Ok(Encoding::Utf8Bom);
        }
        if let Ok(kind) = encoding::detect_sample(&head)
            && matches!(
                kind,
                Encoding::Utf16Le | Encoding::Utf16Be | Encoding::Utf32Le | Encoding::Utf32Be
            )
        {
            return Ok(kind);
        }
        // Keep the huge-file engines aligned with `file::open`: a NUL byte in
        // a non-UTF-16/UTF-32 head means binary data, not text. Without this
        // check a zero-filled file can pass UTF-8 sample validation and reach
        // Qem.
        if !encoding::is_utf16(&head) && !encoding::is_utf32(&head) && head.contains(&0) {
            return Err(file::OpenError::Binary.to_string());
        }
        // Sample the head/middle/tail instead of walking the whole file on
        // the UI thread. The background line index validates UTF-8 in full
        // once the mmap is installed, so a sampling false positive surfaces
        // as an index error rather than the wrong decoder choice.
        match invalid_utf8_sample(path, file_len, LARGE_UTF8_SAMPLE_BYTES) {
            Ok(None) => Ok(Encoding::Utf8),
            Ok(Some(sample)) => encoding::detect_sample(&sample).map_err(|err| err.to_string()),
            Err(err) => Err(err.to_string()),
        }
    }

    /// Returns the cached UTF-8 conversion for this file version, creating it
    /// with a streaming transcode when it is missing.
    fn converted_large_path(
        data_dir: &Path,
        path: &Path,
        encoding: Encoding,
        meta: Option<&std::fs::Metadata>,
    ) -> Result<PathBuf, String> {
        use std::hash::{Hash as _, Hasher as _};
        use std::io::{BufReader, BufWriter, Write as _};

        let meta = meta.ok_or_else(|| "cannot stat the file".to_string())?;
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let modified_nanos = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        canonical.hash(&mut hasher);
        meta.len().hash(&mut hasher);
        modified_nanos.hash(&mut hasher);
        encoding.id().hash(&mut hasher);
        b"zpad-large-utf8-v1".hash(&mut hasher);
        let cache_dir = data_dir.join("cache").join("large-utf8");
        let cached = cache_dir.join(format!("{:016x}-{:x}.utf8", hasher.finish(), meta.len()));
        if cached
            .metadata()
            .map(|metadata| metadata.len() > 0)
            .unwrap_or(false)
        {
            return Ok(cached);
        }
        std::fs::create_dir_all(&cache_dir).map_err(|err| err.to_string())?;
        let temp = cache_dir.join(format!(
            ".convert-{}-{}.tmp",
            std::process::id(),
            modified_nanos
        ));
        let convert = (|| -> Result<(), String> {
            let mut reader = BufReader::new(
                std::fs::File::open(path).map_err(|err| format!("open source: {err}"))?,
            );
            let mut writer = BufWriter::new(
                std::fs::File::create(&temp).map_err(|err| format!("create cache: {err}"))?,
            );
            encoding::transcode_to_utf8(&mut reader, &mut writer, encoding)
                .map_err(|err| err.to_string())?;
            writer.flush().map_err(|err| err.to_string())?;
            std::fs::rename(&temp, &cached).map_err(|err| format!("publish cache: {err}"))?;
            Ok(())
        })();
        if let Err(err) = convert {
            let _ = std::fs::remove_file(&temp);
            return Err(err);
        }
        image_cache::prune(&cache_dir, LARGE_UTF8_CACHE_BYTES);
        Ok(cached)
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_arguments)]
    fn install_large_document(
        &mut self,
        doc_index: usize,
        path: PathBuf,
        large: LargeFileState,
        encoding: Encoding,
        size: u64,
        modified: SystemTime,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let doc_id = self.docs[doc_index].id;
        self.bookmarks.remove(&doc_id);
        self.docs[doc_index].bookmark_subscriptions.clear();
        let snapshot = large.source.snapshot().clone();
        let focus = large.focus.clone();
        {
            let doc = &mut self.docs[doc_index];
            doc.path = Some(path);
            doc.model = None;
            doc.large = Some(large);
            doc.qem = None;
            doc.hex = None;
            doc.pending = None;
            doc.deferred = false;
            doc.encoding = encoding;
            doc.read_only = true;
            doc.size = size;
            doc.line_count = 0;
            doc.saved_version = 0;
            doc.modified = modified;
            doc.draft_dirty = false;
        }
        for tab in &mut self.tabs {
            if tab.doc == doc_index {
                tab.editor = None;
            }
        }
        let active_is_doc = self
            .focused_index()
            .and_then(|index| self.tabs.get(index))
            .is_some_and(|tab| tab.doc == doc_index);
        if active_is_doc {
            window.focus(&focus, cx);
        }
        let doc_id = self.docs[doc_index].id;
        self.spawn_large_index(doc_id, snapshot, cx);
    }

    #[allow(clippy::too_many_arguments)]
    fn install_qem_document(
        &mut self,
        doc_index: usize,
        path: PathBuf,
        qem: QemState,
        encoding: Encoding,
        size: u64,
        modified: SystemTime,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let line_count = qem.line_count();
        let focus = qem.focus.clone();
        let qem = Rc::new(RefCell::new(qem));
        {
            let doc = &mut self.docs[doc_index];
            doc.path = Some(path);
            doc.model = None;
            doc.large = None;
            doc.qem = Some(qem);
            doc.hex = None;
            doc.pending = None;
            doc.deferred = false;
            doc.encoding = encoding;
            doc.read_only = false;
            doc.size = size;
            doc.line_count = line_count;
            doc.saved_version = 0;
            doc.modified = modified;
            doc.draft_dirty = false;
        }
        for tab in &mut self.tabs {
            if tab.doc == doc_index {
                tab.editor = None;
            }
        }
        let active_is_doc = self
            .focused_index()
            .and_then(|index| self.tabs.get(index))
            .is_some_and(|tab| tab.doc == doc_index);
        if active_is_doc {
            window.focus(&focus, cx);
        }
        let doc_id = self.docs[doc_index].id;
        self.spawn_qem_index_poll(doc_id, cx);
    }

    fn spawn_qem_index_poll(&mut self, doc_id: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                let keep = this
                    .update(cx, |this, cx| {
                        let Some(index) = this.docs.iter().position(|doc| doc.id == doc_id) else {
                            return false;
                        };
                        let Some(qem) = this.docs[index].qem() else {
                            return false;
                        };
                        let (lines, indexing) = {
                            let qem = qem.borrow();
                            (qem.line_count(), qem.is_indexing())
                        };
                        if this.docs[index].line_count != lines {
                            this.docs[index].line_count = lines;
                            cx.notify();
                        }
                        indexing
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    fn install_hex_document(
        &mut self,
        doc_index: usize,
        opened: file::OpenedBinary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let doc_id = self.docs[doc_index].id;
        self.bookmarks.remove(&doc_id);
        self.docs[doc_index].bookmark_subscriptions.clear();
        let size = opened.size;
        let modified = opened.modified;
        let path = opened.path;
        let focus = cx.focus_handle();
        {
            let doc = &mut self.docs[doc_index];
            doc.path = Some(path.clone());
            doc.model = None;
            doc.large = None;
            doc.qem = None;
            doc.hex = Some(HexDocument {
                path: Some(path),
                bytes: Arc::new(opened.bytes),
                size,
                modified,
                dirty: false,
                cursor: 0,
                selected_anchor: None,
                dragging: false,
                pending_nibble: None,
                undo: Vec::new(),
                redo: Vec::new(),
                search_hits: Vec::new(),
                search_sel: 0,
                encoding: HexDisplayEncoding::default(),
                endian: HexEndian::default(),
                panel: HexPanel::None,
                analysis: None,
                analysis_busy: false,
                analysis_gen: 0,
                scroll: UniformListScrollHandle::new(),
                focus: focus.clone(),
            });
            doc.pending = None;
            doc.deferred = false;
            doc.encoding = Encoding::Utf8;
            doc.read_only = false;
            doc.size = size;
            doc.line_count = 0;
            doc.saved_version = 0;
            doc.modified = modified;
            doc.draft_dirty = false;
        }
        for tab in &mut self.tabs {
            if tab.doc == doc_index {
                tab.editor = None;
            }
        }
        let active_is_doc = self
            .focused_index()
            .and_then(|index| self.tabs.get(index))
            .is_some_and(|tab| tab.doc == doc_index);
        if active_is_doc {
            window.focus(&focus, cx);
            self.scroll_active_into_view();
        }
    }

    fn spawn_large_index(
        &mut self,
        doc_id: u64,
        snapshot: DocumentSnapshot,
        cx: &mut Context<Self>,
    ) {
        let (tx, rx) = async_channel::bounded(1);
        let _ = std::thread::Builder::new()
            .name("zpad-large-index".into())
            .spawn(move || {
                let _ = tx.send_blocking(build_large_index(&snapshot));
            });
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.recv().await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let Some(index) = this.docs.iter().position(|doc| doc.id == doc_id) else {
                    return;
                };
                let row_height = this.large_row_height();
                let mut error = None;
                let known = {
                    let Some(large) = this.docs[index].large.as_mut() else {
                        return;
                    };
                    match result {
                        Ok(index) => large.install_index(index, row_height),
                        Err(err) => {
                            error = Some(err.clone());
                            large.mark_index_error(err);
                        }
                    }
                    large.source.known_line_count()
                };
                if let Some(count) = known {
                    this.docs[index].line_count = usize::try_from(count).unwrap_or(usize::MAX);
                }
                if let Some(error) = error {
                    this.status = error;
                } else {
                    tracing::info!(
                        doc_id,
                        lines = known.unwrap_or(0),
                        elapsed_ms = START.elapsed().as_secs_f64() * 1000.0,
                        rss_kb = process_rss_kb().unwrap_or(0),
                        "large line index ready"
                    );
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.open_path_mode(path, false, window, cx);
    }

    fn open_preview_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.open_path_mode(path, true, window, cx);
    }

    fn open_path_mode(
        &mut self,
        path: PathBuf,
        transient: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // `absolute` normalizes the working directory without touching the
        // disk; the worker canonicalizes (and resolves symlinks) off-thread.
        let path = std::path::absolute(&path).unwrap_or(path);
        if languages::needs_bundled_language(&path) {
            self.ensure_bundled_languages(cx);
        }
        if let Some(doc) = self.find_open_doc(&path) {
            let pane = self.focused_pane;
            if let Some(index) = self
                .tabs
                .iter()
                .position(|tab| tab.doc == doc && tab.pane == pane)
            {
                if !transient {
                    self.tabs[index].transient = false;
                }
                self.activate_tab(index, pane, window, cx);
            } else {
                if transient && self.settings.preview_tabs {
                    self.evict_preview_tab(cx);
                }
                self.add_tab_for_doc(
                    doc,
                    pane,
                    transient && self.settings.preview_tabs,
                    window,
                    cx,
                );
                self.save_session(cx);
            }
            self.settings.record_recent(&path);
            self.persist.settings(&self.settings);
            self.apply_pending_goto(doc, &path, window, cx);
            self.finish_pending_compare_for(doc, &path, window, cx);
            return;
        }
        if transient && self.settings.preview_tabs {
            self.evict_preview_tab(cx);
        }
        // The tab is created immediately and paints a loading state; the
        // worker does metadata, encoding detection, decoding, transcoding and
        // line counting off the UI thread.
        let preview = transient && self.settings.preview_tabs;
        let doc = self.push_document_shell(Some(path.clone()), preview, cx);
        let generation = self.next_open;
        self.next_open += 1;
        self.docs[doc].pending = Some(PendingOpen {
            generation,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        self.save_session(cx);
        self.start_open(doc, path, false, false, window, cx);
        self.scroll_active_into_view();
        cx.notify();
    }

    /// Queues the background open for a pending document. `force_large` skips
    /// the Qem branch after Qem declined the file.
    fn start_open(
        &mut self,
        doc_index: usize,
        path: PathBuf,
        force_large: bool,
        draftless: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self
            .docs
            .get(doc_index)
            .and_then(|doc| doc.pending.as_ref())
        else {
            return;
        };
        let generation = pending.generation;
        let cancel = pending.cancel.clone();
        let doc_id = self.docs[doc_index].id;
        if self.startup_gate && !draftless {
            // Let the window reach its first presented frame before decoding
            // competes with GPUI/wgpu startup.
            self.startup_queue
                .push((doc_id, path, force_large, draftless));
            return;
        }
        let job = OpenJob {
            path,
            large_file_mb: self.settings.large_file_mb,
            huge_bytes: settings::huge_file_bytes(self.settings.huge_file_mb),
            large_view_bytes: settings::large_file_view_bytes(self.settings.large_file_view_mb)
                .min(settings::max_file_bytes(self.settings.large_file_mb)),
            data_dir: self.data_dir.clone(),
            drafts_dir: if draftless {
                None
            } else {
                self.drafts.as_ref().map(|store| store.dir().to_path_buf())
            },
            draft_entries: if draftless {
                Vec::new()
            } else {
                self.drafts
                    .as_ref()
                    .map(|store| store.entries().to_vec())
                    .unwrap_or_default()
            },
            cancel,
            force_large,
        };
        let limiter = self.open_limiter.clone();
        cx.spawn_in(window, async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let acquired = limiter.acquire().await;
                    let outcome = open_worker(job);
                    if acquired {
                        limiter.release();
                    }
                    outcome
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.finish_open(doc_id, generation, outcome, window, cx)
            });
        })
        .detach();
    }

    /// Starts the opens queued while the startup gate was closed, in
    /// submission order (the active session tab was queued first).
    fn start_queued_opens(
        &mut self,
        queued: Vec<(u64, PathBuf, bool, bool)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for (doc_id, path, force_large, draftless) in queued {
            let Some(index) = self.docs.iter().position(|doc| doc.id == doc_id) else {
                continue;
            };
            if self.docs[index].pending.is_none() {
                continue;
            }
            self.start_open(index, path, force_large, draftless, window, cx);
        }
    }

    fn finish_open(
        &mut self,
        doc_id: u64,
        generation: u64,
        outcome: OpenOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(doc_index) = self.docs.iter().position(|doc| doc.id == doc_id) else {
            // The tab was closed (and the document dropped) while opening.
            return;
        };
        let current = self.docs[doc_index]
            .pending
            .as_ref()
            .map(|pending| pending.generation);
        if current != Some(generation) {
            return;
        }
        self.docs[doc_index].pending = None;
        match outcome {
            OpenOutcome::Failed(err) => {
                self.status = err;
                self.remove_document_shell(doc_index);
                self.save_session(cx);
            }
            OpenOutcome::Qem {
                path,
                size,
                encoding,
            } => {
                if !self.open_qem_into(doc_index, &path, size, encoding, window, cx) {
                    // Qem is picky about encodings and damaged files; fall
                    // back to the read-only virtual view on the same tab.
                    let generation = self.next_open;
                    self.next_open += 1;
                    self.docs[doc_index].pending = Some(PendingOpen {
                        generation,
                        cancel: Arc::new(AtomicBool::new(false)),
                    });
                    self.start_open(doc_index, path, true, false, window, cx);
                }
            }
            OpenOutcome::Text { prepared } => {
                self.finish_text(doc_index, prepared, window, cx);
            }
            OpenOutcome::Large {
                path,
                source_path,
                encoding,
                size,
                modified,
            } => {
                self.finish_large(
                    doc_index,
                    path,
                    source_path,
                    encoding,
                    size,
                    modified,
                    window,
                    cx,
                );
            }
            OpenOutcome::Hex { opened, draft } => {
                self.finish_hex(doc_index, opened, draft, window, cx);
            }
        }
        if let Some(path) = self.docs.get(doc_index).and_then(|doc| doc.path.clone()) {
            self.apply_pending_goto(doc_index, &path, window, cx);
            self.finish_pending_compare_for(doc_index, &path, window, cx);
        }
        cx.notify();
    }

    fn finish_text(
        &mut self,
        doc_index: usize,
        prepared: PreparedText,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let PreparedText {
            path,
            buffer,
            encoding,
            size: disk_size,
            modified,
            read_only,
            line_count,
            mixed_eol,
            draft,
        } = prepared;
        if let Some(existing) = self.find_ready_doc(&path, self.docs[doc_index].id) {
            self.activate_doc(existing, window, cx);
            self.remove_document_shell(doc_index);
            self.save_session(cx);
            return;
        }
        self.install_text_document(
            doc_index,
            Some(path.clone()),
            buffer,
            encoding,
            read_only,
            line_count,
            window,
            cx,
        );
        // The virtual view and the external-change watcher compare the
        // on-disk byte size, which differs from the decoded UTF-8 length for
        // GBK/UTF-16 files.
        self.docs[doc_index].size = disk_size;
        self.docs[doc_index].modified = modified;
        match draft {
            DraftUse::Applied(id) => {
                self.docs[doc_index].draft_id = Some(id.clone());
                self.docs[doc_index].draft_dirty = true;
                self.draft_by_path
                    .insert(path.display().to_string(), id.clone());
                tracing::info!(path = %path.display(), draft = %id, "restored unsaved draft");
            }
            DraftUse::Retire(id) => {
                if let Some(entries) = self.drafts.as_mut().map(|store| store.stage_remove(&id)) {
                    self.persist.draft_remove(&id, entries);
                }
            }
            DraftUse::None => {}
        }
        self.apply_pending_scroll(doc_index, cx);
        self.settings.record_recent(&path);
        self.persist.settings(&self.settings);
        self.scroll_active_into_view();
        tracing::info!(
            path = %path.display(),
            bytes = disk_size,
            elapsed_ms = START.elapsed().as_secs_f64() * 1000.0,
            "opened text document"
        );
        if let Some(dominant) = mixed_eol {
            self.status = format!("Mixed line endings detected; saving normalizes to {dominant}");
        } else {
            self.status.clear();
        }
        self.save_session(cx);
        trim_allocator();
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_large(
        &mut self,
        doc_index: usize,
        path: PathBuf,
        source_path: PathBuf,
        encoding: Encoding,
        size: u64,
        modified: SystemTime,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(existing) = self.find_ready_doc(&path, self.docs[doc_index].id) {
            self.activate_doc(existing, window, cx);
            self.remove_document_shell(doc_index);
            self.save_session(cx);
            return;
        }
        let snapshot = match MmapDocument::open(&source_path) {
            Ok(snapshot) => Arc::new(snapshot),
            Err(err) => {
                self.status = err.to_string();
                self.remove_document_shell(doc_index);
                self.save_session(cx);
                return;
            }
        };
        if matches!(encoding, Encoding::Utf8 | Encoding::Utf8Bom)
            && !utf8_prefix_ok(snapshot.bytes())
        {
            self.status = "Cannot open large file: invalid UTF-8".into();
            self.remove_document_shell(doc_index);
            self.save_session(cx);
            return;
        }
        let focus = cx.focus_handle();
        let scroll = UniformListScrollHandle::new();
        let large = match LargeFileState::from_snapshot(snapshot, focus, scroll) {
            Ok(large) => large,
            Err(err) => {
                self.status = err.to_string();
                self.remove_document_shell(doc_index);
                self.save_session(cx);
                return;
            }
        };
        self.install_large_document(
            doc_index,
            path.clone(),
            large,
            encoding,
            size,
            modified,
            window,
            cx,
        );
        self.apply_pending_scroll(doc_index, cx);
        self.settings.record_recent(&path);
        self.persist.settings(&self.settings);
        self.status.clear();
        self.scroll_active_into_view();
        tracing::info!(
            path = %path.display(),
            bytes = size,
            elapsed_ms = START.elapsed().as_secs_f64() * 1000.0,
            "opened large document"
        );
        self.save_session(cx);
        trim_allocator();
    }

    fn finish_hex(
        &mut self,
        doc_index: usize,
        opened: file::OpenedBinary,
        draft: Option<HexDraft>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = opened.path.clone();
        if let Some(existing) = self.find_ready_doc(&path, self.docs[doc_index].id) {
            self.activate_doc(existing, window, cx);
            self.remove_document_shell(doc_index);
            self.save_session(cx);
            return;
        }
        self.install_hex_document(doc_index, opened, window, cx);
        let mut recovered = false;
        if let Some(draft) = draft {
            if draft.retire {
                if let Some(entries) = self
                    .drafts
                    .as_mut()
                    .map(|store| store.stage_remove(&draft.id))
                {
                    self.persist.draft_remove(&draft.id, entries);
                }
            } else {
                if let Some(hex) = self.docs[doc_index].hex_mut() {
                    hex.bytes = Arc::new(draft.bytes);
                    hex.dirty = true;
                    hex.undo.clear();
                    hex.redo.clear();
                    hex.cursor = 0;
                    hex.selected_anchor = None;
                    hex.search_hits.clear();
                }
                self.docs[doc_index].draft_id = Some(draft.id.clone());
                self.docs[doc_index].draft_dirty = true;
                self.docs[doc_index].draft_since = Some(Instant::now());
                self.draft_by_path
                    .insert(path.display().to_string(), draft.id);
                recovered = true;
            }
        }
        self.status = if recovered {
            "Recovered unsaved hex edits".into()
        } else {
            "Binary file opened in hex view".into()
        };
        self.apply_pending_scroll(doc_index, cx);
        self.settings.record_recent(&path);
        self.persist.settings(&self.settings);
        self.scroll_active_into_view();
        tracing::info!(
            path = %path.display(),
            bytes = self.docs[doc_index].size,
            elapsed_ms = START.elapsed().as_secs_f64() * 1000.0,
            "opened hex document"
        );
        self.save_session(cx);
        trim_allocator();
    }

    /// Opens a huge file with Qem into an existing (pending) document. Qem
    /// owns GPUI handles, so construction stays on the UI thread; the size
    /// and encoding were already decided by the worker.
    fn open_qem_into(
        &mut self,
        doc_index: usize,
        path: &Path,
        file_len: u64,
        encoding: Encoding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let doc_id = self.docs[doc_index].id;
        self.bookmarks.remove(&doc_id);
        self.docs[doc_index].bookmark_subscriptions.clear();
        let focus = cx.focus_handle();
        let scroll = UniformListScrollHandle::new();
        let qem = match QemState::open(path.to_path_buf(), encoding, focus, scroll) {
            Ok(qem) => qem,
            Err(err) => {
                tracing::warn!(%err, path = %path.display(), "qem open failed; falling back");
                return false;
            }
        };
        let size = std::fs::metadata(path)
            .map(|meta| meta.len())
            .unwrap_or(file_len);
        let modified = std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let restored = qem.is_dirty();
        self.install_qem_document(
            doc_index,
            path.to_path_buf(),
            qem,
            encoding,
            size,
            modified,
            window,
            cx,
        );
        self.apply_pending_scroll(doc_index, cx);
        self.settings.record_recent(path);
        self.persist.settings(&self.settings);
        // Qem keeps an append-only `.qem.editlog` sidecar; a dirty document
        // immediately after opening means its unsaved changes were restored.
        self.status = if restored {
            "Recovered unsaved Qem edits".into()
        } else {
            "Opened with Qem huge-file engine".into()
        };
        tracing::info!(
            path = %path.display(),
            bytes = size,
            elapsed_ms = START.elapsed().as_secs_f64() * 1000.0,
            "opened qem document"
        );
        self.save_session(cx);
        true
    }

    fn find_ready_doc(&self, path: &Path, except_id: u64) -> Option<usize> {
        self.docs.iter().position(|doc| {
            doc.id != except_id
                && doc.path.as_deref() == Some(path)
                && (doc.model.is_some()
                    || doc.large.is_some()
                    || doc.hex.is_some()
                    || doc.qem.is_some())
        })
    }

    fn activate_doc(&mut self, doc: usize, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.focused_pane;
        if let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.doc == doc && tab.pane == pane)
        {
            self.activate_tab(index, pane, window, cx);
        } else {
            self.add_tab_for_doc(doc, pane, false, window, cx);
        }
    }

    /// Drops a placeholder tab whose background open failed. The document is
    /// released by `drop_unused_docs`, which also renumbers the remaining
    /// document indices.
    fn remove_document_shell(&mut self, doc_index: usize) {
        let mut positions: Vec<usize> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.doc == doc_index)
            .map(|(index, _)| index)
            .collect();
        positions.sort_unstable_by(|a, b| b.cmp(a));
        for index in positions {
            let _ = self.remove_tab_at(index);
        }
        self.drop_unused_docs();
    }

    fn evict_preview_tab(&mut self, cx: &mut Context<Self>) {
        let pane = self.focused_pane;
        let Some(index) = self.tabs.iter().position(|tab| {
            tab.pane == pane
                && tab.transient
                && !self
                    .docs
                    .get(tab.doc)
                    .is_some_and(|doc| self.doc_is_dirty(doc, cx))
        }) else {
            return;
        };
        self.remove_tab_at(index);
        self.drop_unused_docs();
        self.scroll_active_into_view();
    }

    fn open_any(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if path.is_dir() {
            self.open_workspace(path, cx);
        } else {
            self.open_path(path, window, cx);
        }
    }

    fn open_workspace(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.workspace = Some(path.clone());
        self.workspace_tree = Some(files::Tree::new(path.clone(), self.settings.show_hidden));
        self.watch_workspace(cx);
        self.open_folders.clear();
        self.sidebar_open = true;
        self.sidebar_tab = SidebarTab::Workspace;
        self.settings.sidebar_open = true;
        self.settings.record_recent_dir(&path);
        self.persist.settings(&self.settings);
        self.save_session(cx);
        cx.notify();
    }

    fn open_file_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(paths) = rfd::FileDialog::new()
            .add_filter(
                "Text files",
                &[
                    "txt", "md", "markdown", "json", "go", "rs", "js", "ts", "css", "html", "yaml",
                    "toml", "log",
                ],
            )
            .add_filter("All files", &["*"])
            .pick_files()
        else {
            return;
        };
        for path in paths {
            self.open_path(path, window, cx);
        }
    }

    fn open_folder_dialog(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = rfd::FileDialog::new().pick_folder() else {
            return;
        };
        self.open_workspace(path, cx);
    }

    fn save_hex_to_path(
        &mut self,
        doc_index: usize,
        path: PathBuf,
        verb: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(hex) = self.docs.get(doc_index).and_then(DocumentState::hex) else {
            return;
        };
        let bytes = hex.bytes.clone();
        match file::save_bytes(&path, &bytes) {
            Ok(size) => {
                let modified = std::fs::metadata(&path)
                    .and_then(|meta| meta.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                let doc = &mut self.docs[doc_index];
                doc.path = Some(path.clone());
                doc.size = size;
                doc.modified = modified;
                if let Some(hex) = doc.hex_mut() {
                    hex.path = Some(path.clone());
                    hex.size = size;
                    hex.modified = modified;
                    hex.dirty = false;
                }
                self.remove_draft(doc_index, cx);
                self.status = format!("{verb} {}", path.display());
                self.settings.record_recent(&path);
                self.persist.settings(&self.settings);
                self.save_session(cx);
                cx.notify();
            }
            Err(err) => {
                self.status = format!("Save failed: {err}");
                cx.notify();
            }
        }
    }

    fn save_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            return;
        };
        if self.docs[doc_index].is_pending() || self.docs[doc_index].is_deferred() {
            self.status = "The file is still opening".into();
            cx.notify();
            return;
        }
        if self.docs[doc_index].is_hex() {
            let path = self.docs[doc_index].path.clone();
            let path = match path {
                Some(path) => path,
                None => {
                    let Some(picked) = rfd::FileDialog::new().save_file() else {
                        return;
                    };
                    picked
                }
            };
            self.save_hex_to_path(doc_index, path, "Saved", window, cx);
            return;
        }
        if self.docs[doc_index].is_qem() {
            self.save_qem_document(doc_index, None, window, cx);
            return;
        }
        if self.docs[doc_index].is_large() {
            self.save_large_copy(doc_index, cx);
            return;
        }
        if self.docs[doc_index].read_only && self.docs[doc_index].path.is_some() {
            let doc_id = self.docs[doc_index].id;
            self.show_decision(
                DialogKind::ReadOnlySave { doc_id },
                "Read-only file",
                "This file is read-only. Save a copy with Save As instead?",
                vec!["Save As…", "Cancel"],
                cx,
            );
            return;
        }
        let (path, encoding) = {
            let doc = &self.docs[doc_index];
            (doc.path.clone(), doc.encoding)
        };
        let path = match path {
            Some(path) if !self.docs[doc_index].read_only => path,
            _ => {
                let default_name = self.docs[doc_index]
                    .path
                    .as_ref()
                    .and_then(|path| path.file_name())
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| format!("untitled-{}.txt", self.docs[doc_index].id));
                let mut dialog = rfd::FileDialog::new().set_file_name(default_name);
                if let Some(parent) = self.docs[doc_index]
                    .path
                    .as_ref()
                    .and_then(|path| path.parent())
                {
                    dialog = dialog.set_directory(parent);
                }
                let Some(picked) = dialog.save_file() else {
                    return;
                };
                picked
            }
        };
        self.save_to_path(doc_index, path, encoding, "Saved", window, cx);
    }

    /// Always asks for a path, even when the document already has one.
    fn save_active_as(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            return;
        };
        if self.docs[doc_index].is_pending() || self.docs[doc_index].is_deferred() {
            self.status = "The file is still opening".into();
            cx.notify();
            return;
        }
        if self.docs[doc_index].is_hex() {
            let default_name = self.docs[doc_index]
                .path
                .as_ref()
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "binary.bin".into());
            let mut dialog = rfd::FileDialog::new().set_file_name(default_name);
            if let Some(parent) = self.docs[doc_index]
                .path
                .as_ref()
                .and_then(|path| path.parent())
            {
                dialog = dialog.set_directory(parent);
            }
            let Some(path) = dialog.save_file() else {
                return;
            };
            self.save_hex_to_path(doc_index, path, "Saved as", window, cx);
            return;
        }
        if self.docs[doc_index].is_qem() {
            let default_name = self.docs[doc_index]
                .path
                .as_ref()
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| "huge.txt".into());
            let mut dialog = rfd::FileDialog::new().set_file_name(default_name);
            if let Some(parent) = self.docs[doc_index]
                .path
                .as_ref()
                .and_then(|path| path.parent())
            {
                dialog = dialog.set_directory(parent);
            }
            if let Some(path) = dialog.save_file() {
                self.save_qem_document(doc_index, Some(path), window, cx);
            }
            return;
        }
        if self.docs[doc_index].is_large() {
            self.save_large_copy(doc_index, cx);
            return;
        }
        let default_name = self.docs[doc_index]
            .path
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("untitled-{}.txt", self.docs[doc_index].id));
        let mut dialog = rfd::FileDialog::new().set_file_name(default_name);
        if let Some(parent) = self.docs[doc_index]
            .path
            .as_ref()
            .and_then(|path| path.parent())
        {
            dialog = dialog.set_directory(parent);
        }
        let Some(path) = dialog.save_file() else {
            return;
        };
        let encoding = self.docs[doc_index].encoding;
        self.save_to_path(doc_index, path, encoding, "Saved as", window, cx);
    }

    /// Saves a separate UTF-8 copy of a read-only large file and opens it as
    /// a new document. The virtual view itself stays read-only.
    fn save_large_copy(&mut self, doc_index: usize, cx: &mut Context<Self>) {
        let Some(path) = self.docs.get(doc_index).and_then(|doc| doc.path.clone()) else {
            self.status = "This large file has no path".into();
            cx.notify();
            return;
        };
        let Some(source) = self
            .docs
            .get(doc_index)
            .and_then(|doc| doc.large())
            .map(|large| large.source.snapshot().path().to_path_buf())
        else {
            return;
        };
        let stem = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "copy".into());
        let extension = path
            .extension()
            .map(|ext| format!(".{}", ext.to_string_lossy()))
            .unwrap_or_default();
        let mut dialog = rfd::FileDialog::new().set_file_name(format!("{stem}-copy{extension}"));
        if let Some(parent) = path.parent() {
            dialog = dialog.set_directory(parent);
        }
        let Some(dest) = dialog.save_file() else {
            return;
        };
        if dest == source || dest == path {
            self.status = "Choose a different path for the copy".into();
            cx.notify();
            return;
        }
        self.status = format!("Copying {}…", path.display());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let copy_source = source.clone();
            let copy_dest = dest.clone();
            let result = cx
                .background_executor()
                .spawn(async move { copy_file_atomic(&copy_source, &copy_dest) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(bytes) => {
                        this.status =
                            format!("Saved UTF-8 copy to {} · {bytes} bytes", dest.display());
                        this.open_any(dest.clone(), window, cx);
                    }
                    Err(err) => this.status = format!("Copy failed: {err}"),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn save_to_path(
        &mut self,
        doc_index: usize,
        path: PathBuf,
        encoding: Encoding,
        verb: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_save(
            doc_index,
            path,
            encoding,
            false,
            verb.to_string(),
            false,
            window,
            cx,
        );
    }

    /// Encodes and writes the document on the persistence worker. The UI only
    /// hands over a cheap model snapshot, so a 20 MB save no longer blocks on
    /// encoding, the write or `fsync`.
    #[allow(clippy::too_many_arguments)]
    fn start_save(
        &mut self,
        doc_index: usize,
        path: PathBuf,
        encoding: Encoding,
        substitute: bool,
        verb: String,
        batch: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(model) = self
            .docs
            .get(doc_index)
            .and_then(|doc| doc.model())
            .cloned()
        else {
            return;
        };
        let doc_id = self.docs[doc_index].id;
        let snapshot = model.read(cx).buffer().snapshot();
        let version = model.read(cx).version();
        let (tx, rx) = async_channel::bounded(1);
        self.persist
            .save(path.clone(), encoding, snapshot, substitute, tx);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(outcome) = rx.recv().await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.finish_save(
                    doc_id,
                    path.clone(),
                    encoding,
                    version,
                    verb.clone(),
                    batch,
                    outcome,
                    window,
                    cx,
                )
            });
        })
        .detach();
    }

    fn take_pending_close(&mut self, doc_id: u64) -> Option<u64> {
        match self.close_after_save {
            Some((doc, tab)) if doc == doc_id => {
                self.close_after_save = None;
                Some(tab)
            }
            _ => None,
        }
    }

    /// Counts one finished Save All item and reports progress or the total.
    fn complete_batch_save(&mut self, success: bool, cx: &mut Context<Self>) {
        let Some(remaining) = self.save_batch_remaining else {
            return;
        };
        if success {
            self.save_batch_saved += 1;
        } else {
            self.save_batch_failed += 1;
        }
        let remaining = remaining.saturating_sub(1);
        self.save_batch_remaining = Some(remaining);
        if remaining == 0 {
            self.save_batch_remaining = None;
            self.status = if self.save_batch_failed == 0 {
                format!("Saved {} files", self.save_batch_saved)
            } else {
                format!(
                    "Saved {}, {} failed",
                    self.save_batch_saved, self.save_batch_failed
                )
            };
            self.save_session(cx);
        } else {
            self.status = format!("Saving… {remaining} remaining");
        }
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_save(
        &mut self,
        doc_id: u64,
        path: PathBuf,
        encoding: Encoding,
        version: usize,
        verb: String,
        batch: bool,
        outcome: persist::SaveOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(doc_index) = self.docs.iter().position(|doc| doc.id == doc_id) else {
            if batch {
                self.complete_batch_save(false, cx);
            }
            return;
        };
        match outcome {
            persist::SaveOutcome::Unencodable { count, sample } => {
                let doc_id = self.docs[doc_index].id;
                self.show_decision(
                    DialogKind::Unencodable {
                        doc_id,
                        path,
                        encoding,
                        verb,
                        batch,
                    },
                    "Characters cannot be saved",
                    format!(
                        "{count} characters cannot be represented in {}.\n\nSample: {sample}",
                        encoding.label()
                    ),
                    vec!["Save as UTF-8", "Replace with '?'", "Cancel"],
                    cx,
                );
            }
            persist::SaveOutcome::Saved {
                written,
                line_count,
                substituted,
            } => {
                let Some(model) = self.docs[doc_index].model().cloned() else {
                    if batch {
                        self.complete_batch_save(false, cx);
                    }
                    return;
                };
                let clean = model.read(cx).version() <= version;
                if substituted > 0 {
                    // Keep the buffer consistent with the substituted bytes.
                    let current = model.read(cx).text();
                    let replaced: String = current
                        .chars()
                        .map(|ch| {
                            if encoding.can_encode_char(ch) {
                                ch
                            } else {
                                '?'
                            }
                        })
                        .collect();
                    let old_len = current.len();
                    let _ =
                        model.update(cx, |model, cx| model.edit(vec![(0..old_len, replaced)], cx));
                }
                let old_path = self.docs[doc_index].path.replace(path.clone());
                if old_path.as_ref() != Some(&path)
                    && let Some(old) = old_path
                {
                    self.draft_by_path.remove(&old.display().to_string());
                }
                let language = gpui_monaco::language_registry(cx)
                    .language_for_path(&path)
                    .map(|language| gpui::SharedString::from(language.id.to_string()));
                model.update(cx, |model, cx| model.set_language(language, cx));
                // A substitution edit is applied above, so the saved version
                // is the post-edit one; otherwise the captured version keeps
                // edits made while the write was in flight dirty.
                let saved_version = if substituted > 0 && clean {
                    model.read(cx).version()
                } else {
                    version
                };
                {
                    let doc = &mut self.docs[doc_index];
                    doc.size = written;
                    doc.read_only = false;
                    doc.line_count = line_count;
                    doc.saved_version = doc.saved_version.max(saved_version);
                    doc.modified = std::fs::metadata(&path)
                        .and_then(|meta| meta.modified())
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    if clean {
                        doc.draft_dirty = false;
                    }
                    doc.autosave_conflict = false;
                }
                if clean {
                    self.remove_draft(doc_index, cx);
                }
                if batch {
                    self.complete_batch_save(true, cx);
                    return;
                }
                self.settings.record_recent(&path);
                self.persist.settings(&self.settings);
                self.status = if substituted > 0 {
                    format!(
                        "{verb} {} · replaced {substituted} unmappable characters",
                        path.display()
                    )
                } else if clean {
                    format!("{verb} {}", path.display())
                } else {
                    format!("{verb} {} · newer edits pending", path.display())
                };
                self.save_session(cx);
                let is_active = self.active_doc().is_some_and(|doc| doc.id == doc_id);
                if is_active {
                    window.set_window_title(&format!(
                        "{} — ZPad",
                        path.file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "ZPad".into())
                    ));
                    if let Some(index) = self.focused_index()
                        && let Some(editor) = self.tabs[index].editor.clone()
                    {
                        window.focus(&editor.focus_handle(cx), cx);
                    }
                }
                // A close request from `close_tab_at` waits for this save.
                if let Some(tab_id) = self.take_pending_close(doc_id)
                    && let Some(index) = self.tabs.iter().position(|tab| tab.id == tab_id)
                {
                    self.finish_close_tab(index, window, cx);
                }
            }
            persist::SaveOutcome::Failed(err) => {
                self.close_after_save = None;
                if batch {
                    self.complete_batch_save(false, cx);
                    return;
                }
                let doc_id = self.docs[doc_index].id;
                self.status = err.clone();
                self.show_decision(
                    DialogKind::SaveFailed {
                        doc_id,
                        error: err.clone(),
                    },
                    "Save failed",
                    format!("{err}\n\nSave a copy instead?"),
                    vec!["Save a copy…", "Cancel"],
                    cx,
                );
            }
        }
        cx.notify();
    }

    /// Saves the active document using `kind` for the bytes on disk. This is
    /// the "Save with Encoding" action: the editor buffer stays UTF-8, while
    /// an existing UTF-8 file can be converted to GBK/GB18030 and back.
    fn save_with_encoding(&mut self, kind: Encoding, window: &mut Window, cx: &mut Context<Self>) {
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            return;
        };
        self.show_encoding_menu = false;
        if self.docs[doc_index].is_large() {
            self.status = "Large files are read-only and stay UTF-8".into();
            cx.notify();
            return;
        }
        self.docs[doc_index].encoding = kind;
        self.save_active(window, cx);
    }

    /// Adds or removes a UTF-8 BOM. UTF-16/UTF-32 always carry their own BOM
    /// on save, so this command only exposes the meaningful UTF-8 toggle.
    fn change_bom(&mut self, add: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.show_encoding_menu = false;
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            return;
        };
        if self.docs[doc_index].is_hex() {
            let Some(hex) = self.docs[doc_index].hex_mut() else {
                return;
            };
            const BOMS: [&[u8]; 5] = [
                &[0xEF, 0xBB, 0xBF],
                &[0xFF, 0xFE, 0x00, 0x00],
                &[0x00, 0x00, 0xFE, 0xFF],
                &[0xFF, 0xFE],
                &[0xFE, 0xFF],
            ];
            let existing = BOMS.iter().find(|bom| hex.bytes.starts_with(bom)).copied();
            if add {
                if existing.is_some() {
                    self.status = "The file already has a BOM".into();
                    cx.notify();
                    return;
                }
                Arc::make_mut(&mut hex.bytes).splice(0..0, [0xEF, 0xBB, 0xBF]);
                hex.undo.push(HexEdit::Insert {
                    offset: 0,
                    bytes: vec![0xEF, 0xBB, 0xBF],
                });
                hex.size = hex.bytes.len() as u64;
                hex.dirty = true;
                hex.clear_selection();
                hex.invalidate_analysis();
                self.status = "Added UTF-8 BOM".into();
            } else if let Some(bom) = existing {
                let length = bom.len();
                Arc::make_mut(&mut hex.bytes).drain(0..length);
                hex.undo.push(HexEdit::Delete {
                    offset: 0,
                    bytes: bom.to_vec(),
                });
                hex.size = hex.bytes.len() as u64;
                hex.dirty = true;
                hex.clear_selection();
                hex.invalidate_analysis();
                hex.cursor = hex.cursor.saturating_sub(length);
                self.status = "Removed BOM".into();
            } else {
                self.status = "The file has no BOM".into();
            }
            self.schedule_hex_draft(doc_index, cx);
            cx.notify();
            return;
        }
        if self.docs[doc_index].is_large() || self.docs[doc_index].is_qem() {
            self.status = "BOM changes need an editable text document".into();
            cx.notify();
            return;
        }
        let current = self.docs[doc_index].encoding;
        let target = if add {
            match current {
                Encoding::Utf8 => Some(Encoding::Utf8Bom),
                Encoding::Utf8Bom => None,
                _ => {
                    self.status = "Switch to UTF-8 before adding a UTF-8 BOM".into();
                    cx.notify();
                    return;
                }
            }
        } else {
            match current {
                Encoding::Utf8Bom => Some(Encoding::Utf8),
                _ => {
                    self.status = "This document has no removable BOM".into();
                    cx.notify();
                    return;
                }
            }
        };
        let Some(target) = target else {
            self.status = if add {
                "The document already has a BOM".into()
            } else {
                "The document has no removable BOM".into()
            };
            cx.notify();
            return;
        };
        self.docs[doc_index].encoding = target;
        self.save_active(window, cx);
    }

    /// Re-reads the active file as `kind`, discarding the buffer first if it
    /// has unsaved changes. Detection is skipped, so a file misdetected as
    /// UTF-8 can be reopened correctly as GBK/GB18030.
    fn reopen_with_encoding(
        &mut self,
        kind: Encoding,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            return;
        };
        self.show_encoding_menu = false;
        if self.docs[doc_index].is_large() {
            let Some(path) = self.docs[doc_index].path.clone() else {
                return;
            };
            let meta = std::fs::metadata(&path).ok();
            let source_path = if matches!(kind, Encoding::Utf8 | Encoding::Utf8Bom) {
                path.clone()
            } else {
                match Self::converted_large_path(&self.data_dir, &path, kind, meta.as_ref()) {
                    Ok(converted) => converted,
                    Err(err) => {
                        self.status = format!("Reopen failed: {err}");
                        cx.notify();
                        return;
                    }
                }
            };
            let snapshot = match MmapDocument::open(&source_path) {
                Ok(snapshot) => Arc::new(snapshot),
                Err(err) => {
                    self.status = format!("Reopen failed: {err}");
                    cx.notify();
                    return;
                }
            };
            if matches!(kind, Encoding::Utf8 | Encoding::Utf8Bom)
                && !utf8_prefix_ok(snapshot.bytes())
            {
                self.status = format!("This file is not valid {}", kind.label());
                cx.notify();
                return;
            }
            let id = self.docs[doc_index].id;
            let replaced = {
                let Some(large) = self.docs[doc_index].large.as_mut() else {
                    return;
                };
                let scroll_y = large.scroll_y();
                match large.replace_snapshot(snapshot.clone()) {
                    Ok(()) => {
                        large.set_pending_scroll_y(scroll_y);
                        Ok(())
                    }
                    Err(err) => Err(err),
                }
            };
            match replaced {
                Ok(()) => {
                    self.docs[doc_index].encoding = kind;
                    self.docs[doc_index].size = meta.as_ref().map(|meta| meta.len()).unwrap_or(0);
                    self.docs[doc_index].modified = meta
                        .as_ref()
                        .and_then(|meta| meta.modified().ok())
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    self.docs[doc_index].line_count = 0;
                    self.spawn_large_index(id, snapshot, cx);
                    self.status = format!("Reopened as {}", kind.label());
                    self.save_session(cx);
                }
                Err(err) => self.status = format!("Reopen failed: {err}"),
            }
            cx.notify();
            return;
        }
        let Some(path) = self.docs[doc_index].path.clone() else {
            self.status = "Save the file before reopening it".into();
            cx.notify();
            return;
        };
        if self.doc_is_dirty(&self.docs[doc_index], cx) {
            let answer = rfd::MessageDialog::new()
                .set_title("Discard changes?")
                .set_description(format!(
                    "{}\nReopening with {} discards unsaved changes.",
                    path.display(),
                    kind.label()
                ))
                .set_buttons(rfd::MessageButtons::YesNo)
                .set_level(rfd::MessageLevel::Warning)
                .show();
            if !matches!(answer, rfd::MessageDialogResult::Yes) {
                cx.notify();
                return;
            }
        }
        match file::open_with(&path, kind, self.settings.large_file_mb) {
            Ok(opened) => {
                let text = opened.text;
                let Some(model) = self.docs[doc_index].model.clone() else {
                    return;
                };
                self.docs[doc_index].suppress_edit_events = true;
                model.update(cx, |model, cx| model.set_value(&text, cx));
                self.docs[doc_index].suppress_edit_events = false;
                let doc = &mut self.docs[doc_index];
                doc.encoding = kind;
                doc.size = opened.size;
                doc.line_count = opened.line_count;
                doc.read_only = opened.read_only;
                doc.modified = opened.modified;
                doc.saved_version = model.read(cx).version();
                doc.draft_dirty = false;
                self.remove_draft(doc_index, cx);
                self.status = format!("Reopened as {}", kind.label());
                self.save_session(cx);
            }
            Err(err) => {
                self.status = format!("Reopen failed: {err}");
            }
        }
        cx.notify();
    }

    fn close_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.focused_index() {
            self.close_tab_at(index, window, cx);
        }
    }

    fn close_tab_at(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        let doc_index = self.tabs[index].doc;
        let dirty = self.doc_is_dirty(&self.docs[doc_index], cx);
        if dirty {
            let tab_id = self.tabs[index].id;
            let name = self.doc_name(&self.docs[doc_index]);
            self.show_decision(
                DialogKind::CloseTab { tab_id },
                "Save changes?",
                name,
                vec!["Save", "Discard", "Cancel"],
                cx,
            );
            return;
        }
        self.finish_close_tab(index, window, cx);
    }

    /// Removes a tab after its save (if any) has completed.
    fn finish_close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        let doc_index = self.tabs[index].doc;
        let closed_path = self.docs[doc_index].path.clone();
        self.remove_tab_at(index);
        if let Some(path) = closed_path {
            self.closed_tabs.push(path);
            if self.closed_tabs.len() > 20 {
                self.closed_tabs.remove(0);
            }
        }
        if self.large_find_open {
            self.close_large_find(cx);
        }
        if !self.tabs.iter().any(|tab| tab.doc == doc_index) {
            self.remove_draft(doc_index, cx);
        }
        self.drop_unused_docs();
        if let Some(index) = self.focused_index() {
            self.focus_tab(index, window, cx);
        }
        self.save_session(cx);
        cx.notify();
    }

    fn confirm_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let dirty = self.docs.iter().any(|doc| self.doc_is_dirty(doc, cx));
        if !self.settings.confirm_close || !dirty {
            return true;
        }
        let answer = rfd::MessageDialog::new()
            .set_title("Close ZPad?")
            .set_description("There are unsaved changes.")
            .set_buttons(rfd::MessageButtons::YesNoCancel)
            .set_level(rfd::MessageLevel::Warning)
            .show();
        match answer {
            rfd::MessageDialogResult::Yes => {
                self.save_all(window, cx);
                !self.docs.iter().any(|doc| self.doc_is_dirty(doc, cx))
            }
            rfd::MessageDialogResult::No => true,
            _ => false,
        }
    }

    fn save_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.save_batch_remaining.is_some() {
            self.status = "A save is already in progress".into();
            cx.notify();
            return;
        }
        let mut saved = 0usize;
        let mut failed = 0usize;
        let mut batch_pending = 0usize;
        for tab_index in 0..self.tabs.len() {
            let doc_index = self.tabs[tab_index].doc;
            if !self.doc_is_dirty(&self.docs[doc_index], cx) {
                continue;
            }
            if self.docs[doc_index].is_large() || self.docs[doc_index].read_only {
                continue;
            }
            let path = self.docs[doc_index].path.clone();
            let Some(path) = path else {
                let pane = self.tabs[tab_index].pane;
                self.focused_pane = pane;
                self.set_pane_active(pane, tab_index);
                self.save_active(window, cx);
                if !self.doc_is_dirty(&self.docs[doc_index], cx) {
                    saved += 1;
                }
                continue;
            };
            if self.docs[doc_index].is_hex() {
                let bytes = self.docs[doc_index]
                    .hex()
                    .map(|hex| hex.bytes.clone())
                    .unwrap_or_default();
                match file::save_bytes(&path, &bytes) {
                    Ok(size) => {
                        let modified = std::fs::metadata(&path)
                            .and_then(|meta| meta.modified())
                            .unwrap_or(SystemTime::UNIX_EPOCH);
                        let doc = &mut self.docs[doc_index];
                        doc.size = size;
                        doc.modified = modified;
                        if let Some(hex) = doc.hex_mut() {
                            hex.size = size;
                            hex.modified = modified;
                            hex.dirty = false;
                        }
                        saved += 1;
                    }
                    Err(_) => failed += 1,
                }
                continue;
            }
            if self.docs[doc_index].is_qem() {
                let Some(shared) = self.docs[doc_index].qem().cloned() else {
                    continue;
                };
                let result = shared.borrow_mut().save();
                match result {
                    Ok(()) => {
                        let path = self.docs[doc_index].path.clone();
                        if let Some(path) = path {
                            self.docs[doc_index].size =
                                std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
                            self.docs[doc_index].modified = std::fs::metadata(&path)
                                .and_then(|meta| meta.modified())
                                .unwrap_or(SystemTime::UNIX_EPOCH);
                        }
                        self.docs[doc_index].line_count = shared.borrow().row_count();
                        saved += 1;
                    }
                    Err(_) => failed += 1,
                }
                continue;
            }
            let encoding = self.docs[doc_index].encoding;
            if self.docs[doc_index].model().is_none() {
                continue;
            }
            // Text documents go through the asynchronous save path; the
            // aggregate status is completed in `complete_batch_save`.
            self.start_save(
                doc_index,
                path,
                encoding,
                false,
                "Saved".to_string(),
                true,
                window,
                cx,
            );
            batch_pending += 1;
        }
        if batch_pending > 0 {
            self.save_batch_saved = saved;
            self.save_batch_failed = failed;
            self.save_batch_remaining = Some(batch_pending);
            self.status = format!("Saving {batch_pending} files…");
            self.save_session(cx);
            cx.notify();
            return;
        }
        self.status = if failed == 0 {
            format!("Saved {saved} file{}", if saved == 1 { "" } else { "s" })
        } else {
            format!("Saved {saved}, {failed} failed")
        };
        self.save_session(cx);
        cx.notify();
    }

    fn close_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut closed = 0usize;
        while let Some(index) = self
            .focused_index()
            .filter(|index| !self.tabs[*index].pinned)
            .or_else(|| self.tabs.iter().position(|tab| !tab.pinned))
        {
            let before = self.tabs.len();
            self.close_tab_at(index, window, cx);
            if self.tabs.len() == before {
                break;
            }
            closed += 1;
        }
        self.split = None;
        self.secondary = None;
        self.focused_pane = PaneKind::Primary;
        if closed > 0 {
            self.status = format!("Closed {closed} tab{}", if closed == 1 { "" } else { "s" });
            cx.notify();
        }
    }

    fn reopen_closed_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while let Some(path) = self.closed_tabs.pop() {
            if path.is_file() {
                self.open_path(path, window, cx);
                return;
            }
        }
        self.status = "No closed tab to reopen".into();
        cx.notify();
    }

    fn toggle_pin_tab(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.focused_index() else {
            return;
        };
        self.tabs[index].pinned = !self.tabs[index].pinned;
        self.status = if self.tabs[index].pinned {
            "Tab pinned (survives Close All)".into()
        } else {
            "Tab unpinned".into()
        };
        self.save_session(cx);
        cx.notify();
    }

    fn duplicate_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.focused_index() else {
            return;
        };
        let doc_index = self.tabs[index].doc;
        let pane = self.tabs[index].pane;
        let read_only = self.docs[doc_index].read_only;
        let degrade = read_only
            || self.docs[doc_index].is_large()
            || self.docs[doc_index].line_count > DEGRADE_LINES
            || self.docs[doc_index].size > DEGRADE_BYTES;
        let editor = self.docs[doc_index].model().cloned().map(|model| {
            let editor = cx.new(|cx| CodeEditor::new(model, window, cx));
            let options = editor_options_for(&self.settings, read_only, degrade);
            editor.update(cx, |editor, cx| editor.update_options(options, cx));
            editor
        });
        let tab_id = self.next_tab;
        self.next_tab += 1;
        let pinned = self.tabs[index].pinned;
        let tab = Tab {
            id: tab_id,
            doc: doc_index,
            pane,
            editor,
            transient: false,
            pinned,
            preview: false,
            preview_scroll: gpui::ScrollHandle::new(),
            show_outline: self.tabs[index].show_outline,
            outline: self.tabs[index].outline.clone(),
            outline_anchors: self.tabs[index].outline_anchors.clone(),
            large_search_line: None,
            show_code_outline: false,
            code_outline: Vec::new(),
            preview_sync: None,
            pending_scroll: None,
        };
        self.tabs.insert(index + 1, tab);
        self.set_pane_active(pane, index + 1);
        self.focused_pane = pane;
        self.focus_tab(index + 1, window, cx);
        self.scroll_active_into_view();
        self.save_session(cx);
        cx.notify();
    }

    /// Drops documents no tab shows any more, shifting the remaining tab
    /// references down. Without this, a closed 20 MB document kept its rope
    /// and editor alive for the rest of the session.
    fn drop_unused_docs(&mut self) {
        let used: HashSet<usize> = self.tabs.iter().map(|tab| tab.doc).collect();
        let mut unused: Vec<usize> = (0..self.docs.len())
            .filter(|index| !used.contains(index))
            .collect();
        if unused.is_empty() {
            return;
        }
        // Result rows and the diff sides store document indices, which are
        // about to move.
        self.stop_search();
        self.search_busy = false;
        self.search_rows.clear();
        self.search_sel = 0;
        self.show_diff = false;
        self.diff = None;
        self.diff_a = None;
        self.diff_b = None;
        self.diff_picker = None;
        unused.sort_unstable_by(|a, b| b.cmp(a));
        for index in &unused {
            if let Some(doc) = self.docs.get(*index) {
                self.bookmarks.remove(&doc.id);
            }
        }
        for index in unused {
            self.docs.remove(index);
            for tab in &mut self.tabs {
                if tab.doc > index {
                    tab.doc -= 1;
                }
            }
        }
        for (index, doc) in self.docs.iter().enumerate() {
            doc.slot.set(index);
        }
    }

    fn restore_tab_scroll(&mut self, index: usize, scroll_y: f32, cx: &mut Context<Self>) {
        if scroll_y <= 0.0 {
            return;
        }
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        if self.docs[tab.doc].is_pending() || self.docs[tab.doc].is_deferred() {
            // The editor/backend does not exist yet; apply it in
            // `apply_pending_scroll` when the open worker finishes.
            self.tabs[index].pending_scroll = Some(scroll_y);
            return;
        }
        let row_height = self.large_row_height();
        if let Some(qem) = self.docs[tab.doc].qem().cloned() {
            qem.borrow().restore_scroll_y(scroll_y, row_height);
            return;
        }
        if let Some(editor) = tab.editor.clone() {
            editor.update(cx, |editor, cx| {
                editor.set_scroll_position(gpui::point(gpui::px(0.), gpui::px(scroll_y)), cx);
            });
        } else if let Some(large) = self.docs[tab.doc].large.as_mut() {
            let row_height = (self.settings.font_size * self.settings.line_height).max(1.0);
            large.scroll_to_pixel_y(scroll_y, row_height);
        }
    }

    /// Applies a session scroll position that arrived while the document was
    /// still being prepared in the background.
    fn apply_pending_scroll(&mut self, doc_index: usize, cx: &mut Context<Self>) {
        let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.doc == doc_index && tab.pane == self.focused_pane)
            .or_else(|| self.tabs.iter().position(|tab| tab.doc == doc_index))
        else {
            return;
        };
        if let Some(scroll_y) = self.tabs[index].pending_scroll.take() {
            self.restore_tab_scroll(index, scroll_y, cx);
        }
    }

    fn reorder_tab(
        &mut self,
        from: usize,
        to: usize,
        target_pane: PaneKind,
        cx: &mut Context<Self>,
    ) {
        if from >= self.tabs.len() || from == to {
            return;
        }
        let to = to.min(self.tabs.len());
        if from == to {
            return;
        }
        let primary_id = self.tabs.get(self.active).map(|tab| tab.id);
        let secondary_id = self
            .secondary
            .and_then(|index| self.tabs.get(index))
            .map(|tab| tab.id);
        let mut tab = self.tabs.remove(from);
        let insert = if to > from { to - 1 } else { to }.min(self.tabs.len());
        tab.pane = target_pane;
        self.tabs.insert(insert, tab);
        self.active = primary_id
            .and_then(|id| self.tabs.iter().position(|tab| tab.id == id))
            .filter(|index| self.tabs[*index].pane == PaneKind::Primary)
            .or_else(|| self.pane_first(PaneKind::Primary))
            .unwrap_or(0);
        self.secondary = secondary_id
            .and_then(|id| self.tabs.iter().position(|tab| tab.id == id))
            .filter(|index| self.tabs[*index].pane == PaneKind::Secondary)
            .or_else(|| self.pane_first(PaneKind::Secondary));
        self.focused_pane = target_pane;
        self.normalize_panes_after_removal();
        if self.focused_pane == PaneKind::Secondary && self.secondary.is_none() {
            self.focused_pane = PaneKind::Primary;
        }
        self.scroll_active_into_view();
        self.save_session(cx);
        cx.notify();
    }

    fn activate_tab(
        &mut self,
        index: usize,
        _pane: PaneKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index >= self.tabs.len() {
            return;
        }
        let pane = self.tabs[index].pane;
        let old_doc = self.active_tab().map(|tab| tab.doc);
        if old_doc.is_some_and(|doc| doc != self.tabs[index].doc) {
            self.record_navigation(cx);
        }
        self.focused_pane = pane;
        self.set_pane_active(pane, index);
        // A tab restored lazily reads its file on first activation.
        let doc_index = self.tabs[index].doc;
        self.ensure_document_loaded(doc_index, window, cx);
        let new_doc = self.tabs[index].doc;
        if old_doc != Some(new_doc) && self.large_find_open {
            self.close_large_find(cx);
        }
        self.focus_tab(index, window, cx);
        if self.tabs[index].show_code_outline {
            self.refresh_code_outline(index, cx);
        }
        self.save_session(cx);
        cx.notify();
    }

    fn scroll_active_into_view(&self) {
        match self.focused_pane {
            PaneKind::Primary => self.tab_scroll.scroll_to_item(self.active),
            PaneKind::Secondary => {
                if let Some(index) = self.secondary {
                    self.secondary_scroll.scroll_to_item(index);
                }
            }
        }
    }

    /// Adds another tab for an already-open document, used by split and
    /// duplicate. It shares the document (and therefore the `TextModel`)
    /// while owning its own editor view.
    fn add_tab_for_doc(
        &mut self,
        doc_index: usize,
        pane: PaneKind,
        transient: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let read_only = self.docs[doc_index].read_only;
        let degrade = read_only
            || self.docs[doc_index].is_large()
            || self.docs[doc_index].line_count > DEGRADE_LINES
            || self.docs[doc_index].size > DEGRADE_BYTES;
        let doc_id = self.docs[doc_index].id;
        let editor = self.docs[doc_index].model().cloned().map(|model| {
            let editor = cx.new(|cx| CodeEditor::new(model, window, cx));
            let options = editor_options_for(&self.settings, read_only, degrade);
            editor.update(cx, |editor, cx| editor.update_options(options, cx));
            editor
        });
        if let Some(editor) = editor.as_ref() {
            let subscription = self.gutter_bookmark_subscription(editor, doc_id, cx);
            if let Some(doc) = self.docs.get_mut(doc_index) {
                doc.bookmark_subscriptions
                    .push((editor.entity_id(), subscription));
            }
        }
        let tab_id = self.next_tab;
        self.next_tab += 1;
        self.tabs.push(Tab {
            id: tab_id,
            doc: doc_index,
            pane,
            editor: editor.clone(),
            transient,
            pinned: false,
            preview: false,
            preview_scroll: gpui::ScrollHandle::new(),
            show_outline: false,
            outline: Vec::new(),
            outline_anchors: Vec::new(),
            large_search_line: None,
            show_code_outline: false,
            code_outline: Vec::new(),
            preview_sync: None,
            pending_scroll: None,
        });
        let index = self.tabs.len() - 1;
        self.focused_pane = pane;
        self.set_pane_active(pane, index);
        self.ensure_document_loaded(doc_index, window, cx);
        self.focus_tab(index, window, cx);
        self.scroll_active_into_view();
        index
    }

    /// Starts the background open for a session-restored tab that has not
    /// been read yet.
    fn ensure_document_loaded(
        &mut self,
        doc_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(doc) = self.docs.get(doc_index) else {
            return;
        };
        if !doc.deferred || doc.pending.is_some() {
            return;
        }
        let Some(path) = doc.path.clone() else {
            return;
        };
        let generation = self.next_open;
        self.next_open += 1;
        self.docs[doc_index].deferred = false;
        self.docs[doc_index].pending = Some(PendingOpen {
            generation,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        self.start_open(doc_index, path, false, false, window, cx);
        cx.notify();
    }

    fn focus_tab(&self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        if let Some(editor) = tab.editor.clone() {
            window.focus(&editor.focus_handle(cx), cx);
        } else if let Some(large) = self.docs[tab.doc].large() {
            let focus = large.focus.clone();
            window.focus(&focus, cx);
        } else if let Some(hex) = self.docs[tab.doc].hex() {
            let focus = hex.focus.clone();
            window.focus(&focus, cx);
        }
    }

    fn normalize_panes_after_removal(&mut self) {
        if !self.pane_has_tabs(PaneKind::Secondary) {
            self.split = None;
            self.secondary = None;
            if self.focused_pane == PaneKind::Secondary {
                self.focused_pane = PaneKind::Primary;
            }
        } else if !self.pane_has_tabs(PaneKind::Primary) {
            self.promote_secondary_to_primary();
        } else if self.secondary.is_none() {
            self.secondary = self.pane_first(PaneKind::Secondary);
        }
        if self
            .tabs
            .get(self.active)
            .is_none_or(|tab| tab.pane != PaneKind::Primary)
        {
            self.active = self.pane_first(PaneKind::Primary).unwrap_or(0);
        }
    }

    /// When the primary pane loses its last tab, its neighbour takes over the
    /// primary role so the window never ends up with an invisible tab set.
    fn promote_secondary_to_primary(&mut self) {
        let old_secondary = self.secondary;
        let mut promoted_active = 0;
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            if tab.pane == PaneKind::Secondary {
                tab.pane = PaneKind::Primary;
                if Some(index) == old_secondary {
                    promoted_active = index;
                }
            }
        }
        self.active = promoted_active;
        self.secondary = None;
        self.split = None;
        self.focused_pane = PaneKind::Primary;
    }

    /// Removes a tab and remaps both panes' active indexes by tab identity.
    fn remove_tab_at(&mut self, index: usize) -> Option<Tab> {
        if index >= self.tabs.len() {
            return None;
        }
        // Closing a tab while its background open is running: stop the
        // remaining phases and let `finish_open` drop the stale result.
        if let Some(pending) = self
            .tabs
            .get(index)
            .and_then(|tab| self.docs.get(tab.doc))
            .and_then(|doc| doc.pending.as_ref())
        {
            pending.cancel.store(true, Ordering::Relaxed);
        }
        let primary_id = self.tabs.get(self.active).map(|tab| tab.id);
        let secondary_id = self
            .secondary
            .and_then(|secondary| self.tabs.get(secondary))
            .map(|tab| tab.id);
        let removed = self.tabs.remove(index);
        let removed_editor = removed.editor.as_ref().map(|editor| editor.entity_id());
        if let Some(editor_id) = removed_editor {
            let still_used = self.tabs.iter().any(|tab| {
                tab.doc == removed.doc
                    && tab
                        .editor
                        .as_ref()
                        .is_some_and(|editor| editor.entity_id() == editor_id)
            });
            if !still_used && let Some(doc) = self.docs.get_mut(removed.doc) {
                doc.bookmark_subscriptions
                    .retain(|(id, _)| *id != editor_id);
            }
        }
        self.active = primary_id
            .and_then(|id| self.tabs.iter().position(|tab| tab.id == id))
            .filter(|index| self.tabs[*index].pane == PaneKind::Primary)
            .or_else(|| self.pane_first(PaneKind::Primary))
            .unwrap_or(0);
        self.secondary = secondary_id
            .and_then(|id| self.tabs.iter().position(|tab| tab.id == id))
            .filter(|index| self.tabs[*index].pane == PaneKind::Secondary)
            .or_else(|| self.pane_first(PaneKind::Secondary));
        self.normalize_panes_after_removal();
        Some(removed)
    }

    fn clamp_secondary(&mut self) {
        if self.split.is_none() {
            self.secondary = None;
            if self.focused_pane == PaneKind::Secondary {
                self.focused_pane = PaneKind::Primary;
            }
            return;
        }
        if !self.pane_has_tabs(PaneKind::Secondary) {
            self.split = None;
            self.secondary = None;
            if self.focused_pane == PaneKind::Secondary {
                self.focused_pane = PaneKind::Primary;
            }
            return;
        }
        if self.secondary.is_none_or(|index| {
            self.tabs
                .get(index)
                .is_none_or(|tab| tab.pane != PaneKind::Secondary)
        }) {
            self.secondary = self.pane_first(PaneKind::Secondary);
        }
        if !self.pane_has_tabs(PaneKind::Primary) {
            self.promote_secondary_to_primary();
        } else if self
            .tabs
            .get(self.active)
            .is_none_or(|tab| tab.pane != PaneKind::Primary)
        {
            self.active = self.pane_first(PaneKind::Primary).unwrap_or(0);
        }
        if self.focused_pane == PaneKind::Secondary && self.secondary.is_none() {
            self.focused_pane = PaneKind::Primary;
        }
    }

    fn split_view(&mut self, axis: SplitAxis, window: &mut Window, cx: &mut Context<Self>) {
        if self.split.is_some() {
            self.split = Some(axis);
            self.clamp_secondary();
            self.save_session(cx);
            cx.notify();
            return;
        }
        let Some(index) = self.focused_index() else {
            self.status = "Open a file to split the view".into();
            cx.notify();
            return;
        };
        let doc_index = self.tabs[index].doc;
        self.split = Some(axis);
        let tab_index = self.add_tab_for_doc(doc_index, PaneKind::Secondary, false, window, cx);
        self.secondary = Some(tab_index);
        self.focused_pane = PaneKind::Secondary;
        self.save_session(cx);
        cx.notify();
    }

    fn close_split(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.pane == PaneKind::Secondary)
        {
            self.remove_tab_at(index);
        }
        self.split = None;
        self.secondary = None;
        self.focused_pane = PaneKind::Primary;
        self.drop_unused_docs();
        if self.tabs.get(self.active).is_some() {
            self.focus_tab(self.active, window, cx);
        }
        self.save_session(cx);
        cx.notify();
    }

    fn toggle_hex_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_hex_encoding_menu = false;
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            self.status = "Open a file first".into();
            cx.notify();
            return;
        };
        if self.docs[doc_index].is_pending() || self.docs[doc_index].is_deferred() {
            self.status = "The file is still opening".into();
            cx.notify();
            return;
        }
        if self.docs[doc_index].is_hex() {
            self.hex_to_text(doc_index, window, cx);
        } else {
            self.text_to_hex(doc_index, window, cx);
        }
    }

    fn text_to_hex(&mut self, doc_index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.docs.get(doc_index).is_none() || self.docs[doc_index].is_hex() {
            return;
        }
        let dirty = self.doc_is_dirty(&self.docs[doc_index], cx);
        let bytes = if let Some(model) = self.docs[doc_index].model().cloned() {
            let text = model.read(cx).text();
            match encoding::encode(&text, self.docs[doc_index].encoding) {
                Ok(bytes) => bytes,
                Err(err) => {
                    self.status = format!("Cannot switch to hex: {err}");
                    cx.notify();
                    return;
                }
            }
        } else if let Some(path) = self.docs[doc_index].path.clone() {
            match file::open_binary(&path) {
                Ok(opened) => opened.bytes,
                Err(err) => {
                    self.status = err.to_string();
                    cx.notify();
                    return;
                }
            }
        } else {
            return;
        };
        let size = bytes.len() as u64;
        let path = self.docs[doc_index].path.clone();
        let modified = self.docs[doc_index].modified;
        let focus = cx.focus_handle();
        if let Some(tab_index) = self.tabs.iter().position(|tab| tab.doc == doc_index) {
            self.tabs[tab_index].editor = None;
            self.tabs[tab_index].preview = false;
            self.tabs[tab_index].show_outline = false;
            self.tabs[tab_index].outline.clear();
            self.tabs[tab_index].outline_anchors.clear();
        }
        if self.large_find_open {
            self.close_large_find(cx);
        }
        let doc = &mut self.docs[doc_index];
        doc.model = None;
        doc.large = None;
        doc._subscription = None;
        doc.read_only = false;
        doc.hex = Some(HexDocument {
            path,
            bytes: Arc::new(bytes),
            size,
            modified,
            dirty,
            cursor: 0,
            selected_anchor: None,
            dragging: false,
            pending_nibble: None,
            undo: Vec::new(),
            redo: Vec::new(),
            search_hits: Vec::new(),
            search_sel: 0,
            encoding: HexDisplayEncoding::default(),
            endian: HexEndian::default(),
            panel: HexPanel::None,
            analysis: None,
            analysis_busy: false,
            analysis_gen: 0,
            scroll: UniformListScrollHandle::new(),
            focus: focus.clone(),
        });
        doc.size = size;
        doc.line_count = 0;
        doc.saved_version = 0;
        doc.draft_dirty = false;
        window.focus(&focus, cx);
        self.status = "Switched to hex mode".into();
        self.save_session(cx);
        cx.notify();
    }

    fn hex_to_text(&mut self, doc_index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hex) = self.docs.get(doc_index).and_then(DocumentState::hex) else {
            return;
        };
        let bytes = hex.bytes.clone();
        let dirty = hex.dirty;
        let modified = hex.modified;
        let path = self.docs[doc_index].path.clone();
        let (text, detected) = match encoding::detect_and_decode(&bytes) {
            Ok(decoded) => decoded,
            Err(err) => {
                self.status = format!("Cannot decode as text: {err}");
                cx.notify();
                return;
            }
        };
        let line_count = file::line_count(&text);
        let settings = self.settings.clone();
        let uri = path
            .as_ref()
            .map(|path| format!("file://{}", path.display()))
            .unwrap_or_else(|| format!("file:///untitled-{}.txt", self.docs[doc_index].id));
        let model_options = ModelOptions {
            tab_size: settings.tab_size,
            indent_size: settings.tab_size,
            insert_spaces: !settings.use_tabs,
            detect_indentation: settings.indent_detect,
            default_eol: match settings.default_line_ending.as_str() {
                "\r\n" => gpui_monaco::text::LineEnding::Crlf,
                "\r" => gpui_monaco::text::LineEnding::Cr,
                _ => gpui_monaco::text::LineEnding::Lf,
            },
            ..Default::default()
        };
        let model = cx.new(|_| {
            TextModel::new(&text)
                .with_options(model_options)
                .with_uri(&uri)
        });
        let language = path
            .as_ref()
            .and_then(|path| gpui_monaco::language_registry(cx).language_for_path(path))
            .map(|language| gpui::SharedString::from(language.id.to_string()));
        model.update(cx, |model, cx| model.set_language(language, cx));
        let editor = cx.new(|cx| CodeEditor::new(model.clone(), window, cx));
        editor.update(cx, |editor, cx| {
            let mut options = EditorOptions {
                font_family: editor_font_family(&settings).into(),
                font_size: px(settings.font_size),
                line_height: Some(px(settings.font_size * settings.line_height)),
                font_weight: editor_font_weight(&settings),
                font_ligatures: if settings.font_ligatures {
                    FontLigatures::On
                } else {
                    FontLigatures::Off
                },
                line_numbers: match settings.line_numbers.as_str() {
                    "relative" => LineNumbers::Relative,
                    "off" => LineNumbers::Off,
                    _ => LineNumbers::On,
                },
                folding: true,
                word_wrap: if settings.soft_wrap {
                    WordWrap::On
                } else {
                    WordWrap::Off
                },
                render_whitespace: match settings.whitespace.as_str() {
                    "all" => RenderWhitespace::All,
                    "trailing" => RenderWhitespace::Trailing,
                    "none" => RenderWhitespace::None,
                    _ => RenderWhitespace::Selection,
                },
                minimap: MinimapOptions {
                    enabled: false,
                    ..Default::default()
                },
                guides: GuideOptions {
                    indentation: settings.show_guides,
                    ..Default::default()
                },
                auto_closing_brackets: if settings.auto_close {
                    AutoClosingStrategy::Always
                } else {
                    AutoClosingStrategy::Never
                },
                auto_closing_quotes: if settings.auto_close {
                    AutoClosingStrategy::Always
                } else {
                    AutoClosingStrategy::Never
                },
                auto_closing_overtype: AutoClosingEditStrategy::Always,
                ..Default::default()
            };
            options.read_only = false;
            editor.update_options(options, cx);
        });
        let doc_slot = self.docs[doc_index].slot.clone();
        let slot = doc_slot.clone();
        let subscription = cx.subscribe(
            &model,
            move |this: &mut Self, _, event: &TextModelEvent, cx| {
                if matches!(event, TextModelEvent::Edited { .. }) {
                    let index = slot.get();
                    if index < this.docs.len() && !this.docs[index].suppress_edit_events {
                        this.docs[index].draft_gen += 1;
                        this.docs[index].draft_dirty = true;
                        this.schedule_draft(index, cx);
                        if this.docs[index].draft_since.is_none() {
                            this.docs[index].draft_since = Some(Instant::now());
                            this.schedule_draft_max(index, cx);
                        }
                        if this.settings.auto_save {
                            this.schedule_autosave(index, cx);
                        }
                    }
                    this.status.clear();
                }
                cx.notify();
            },
        );
        let version = model.read(cx).version();
        if let Some(tab_index) = self.tabs.iter().position(|tab| tab.doc == doc_index) {
            self.tabs[tab_index].editor = Some(editor.clone());
        }
        let doc = &mut self.docs[doc_index];
        doc.hex = None;
        doc.large = None;
        doc.model = Some(model);
        doc._subscription = Some(subscription);
        doc.encoding = detected;
        doc.read_only = false;
        doc.size = bytes.len() as u64;
        doc.line_count = line_count;
        doc.saved_version = version;
        doc.modified = modified;
        doc.draft_dirty = dirty;
        doc.draft_gen += 1;
        window.focus(&editor.focus_handle(cx), cx);
        self.status = "Switched to text mode".into();
        self.save_session(cx);
        cx.notify();
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        self.settings.sidebar_open = self.sidebar_open;
        self.persist.settings(&self.settings);
        self.save_session(cx);
        cx.notify();
    }

    fn set_sidebar_width(&mut self, width: f32, cx: &mut Context<Self>) {
        let width = width.clamp(180.0, 360.0);
        if (width - self.sidebar_width).abs() > 0.5 {
            self.sidebar_width = width;
            self.settings.sidebar_width = width;
            cx.notify();
        }
    }

    fn finish_sidebar_resize(&mut self, cx: &mut Context<Self>) {
        self.sidebar_resizing = false;
        self.persist.settings(&self.settings);
        self.save_session(cx);
        cx.notify();
    }

    fn apply_theme(&mut self, id: &str, cx: &mut Context<Self>) {
        let theme = zpad_theme::resolve(id, self.dark);
        self.dark = theme.dark;
        self.mermaid_cache.borrow_mut().clear();
        self.settings.theme = id.to_string();
        self.persist.settings(&self.settings);
        define_monaco_theme(cx, theme);
        gpui_monaco::set_theme(cx, &theme.id);
        cx.notify();
    }

    fn toggle_soft_wrap(&mut self, cx: &mut Context<Self>) {
        self.settings.soft_wrap = !self.settings.soft_wrap;
        self.persist.settings(&self.settings);
        let value = self.settings.soft_wrap;
        for tab in &self.tabs {
            if let Some(editor) = &tab.editor {
                editor.update(cx, |editor, cx| {
                    editor.update_options_with(
                        |options| {
                            options.word_wrap = if value { WordWrap::On } else { WordWrap::Off };
                        },
                        cx,
                    );
                });
            }
        }
        cx.notify();
    }

    fn toggle_auto_save(&mut self, cx: &mut Context<Self>) {
        self.settings.auto_save = !self.settings.auto_save;
        self.persist.settings(&self.settings);
        if self.settings.auto_save {
            for index in 0..self.docs.len() {
                if self.doc_is_dirty(&self.docs[index], cx) {
                    self.schedule_autosave(index, cx);
                }
            }
        }
        self.status = if self.settings.auto_save {
            "Auto save enabled".into()
        } else {
            "Auto save disabled".into()
        };
        cx.notify();
    }

    fn editor_preferences_changed(&mut self, cx: &mut Context<Self>) {
        self.persist.settings(&self.settings);
        let settings = self.settings.clone();
        for index in 0..self.docs.len() {
            let Some(model) = self.docs[index].model().cloned() else {
                continue;
            };
            model.update(cx, |model, cx| {
                let mut options = model.options().clone();
                apply_model_settings(&mut options, &settings);
                model.update_options(options, cx);
            });
        }
        for tab in &self.tabs {
            let Some(editor) = &tab.editor else {
                continue;
            };
            let doc = &self.docs[tab.doc];
            let degrade = doc.read_only
                || doc.is_large()
                || doc.line_count > DEGRADE_LINES
                || doc.size > DEGRADE_BYTES;
            editor.update(cx, |editor, cx| {
                editor.update_options_with(
                    |options| {
                        options.line_numbers = match settings.line_numbers.as_str() {
                            "relative" => LineNumbers::Relative,
                            "off" => LineNumbers::Off,
                            _ => LineNumbers::On,
                        };
                        options.folding = !degrade;
                        options.word_wrap = if settings.soft_wrap && !degrade {
                            WordWrap::On
                        } else {
                            WordWrap::Off
                        };
                        options.render_whitespace = match settings.whitespace.as_str() {
                            "all" => RenderWhitespace::All,
                            "trailing" => RenderWhitespace::Trailing,
                            "none" => RenderWhitespace::None,
                            _ => RenderWhitespace::Selection,
                        };
                        options.guides.indentation = settings.show_guides;
                        options.sticky_scroll.enabled = settings.sticky_scroll && !degrade;
                        options.minimap.enabled = settings.show_minimap && !degrade;
                        options.multi_cursor_modifier = if settings.ctrl_click_multi_cursor {
                            MultiCursorModifier::CtrlCmd
                        } else {
                            MultiCursorModifier::Alt
                        };
                        options.column_selection = settings.column_selection;
                        options.word_based_suggestions = if settings.word_completion && !degrade {
                            WordBasedSuggestions::CurrentDocument
                        } else {
                            WordBasedSuggestions::Off
                        };
                        options.quick_suggestions = if settings.word_completion && !degrade {
                            QuickSuggestions::ON
                        } else {
                            QuickSuggestions::OFF
                        };
                        options.tab_completion = if settings.tab_completion && !degrade {
                            TabCompletion::On
                        } else {
                            TabCompletion::Off
                        };
                        options.auto_closing_brackets = if settings.auto_close {
                            AutoClosingStrategy::Always
                        } else {
                            AutoClosingStrategy::Never
                        };
                        options.auto_closing_quotes = if settings.auto_close {
                            AutoClosingStrategy::Always
                        } else {
                            AutoClosingStrategy::Never
                        };
                        if degrade {
                            options.links = false;
                            options.unicode_highlight = UnicodeHighlightOptions {
                                non_basic_ascii: false,
                                invisible_characters: false,
                                ambiguous_characters: false,
                                ..Default::default()
                            };
                            options.occurrences_highlight = OccurrencesHighlight::Off;
                            options.selection_highlight = false;
                            options.code_lens = false;
                            options.inlay_hints.enabled = InlayHintsMode::Off;
                            options.semantic_highlighting = SemanticHighlighting::Off;
                            options.color_decorators = false;
                            options.sticky_scroll.enabled = false;
                            options.minimap.enabled = false;
                            options.word_based_suggestions = WordBasedSuggestions::Off;
                            options.quick_suggestions = QuickSuggestions::OFF;
                            options.tab_completion = TabCompletion::Off;
                        }
                    },
                    cx,
                );
            });
        }
        cx.notify();
    }

    fn cycle_line_numbers(&mut self, cx: &mut Context<Self>) {
        self.settings.line_numbers = match self.settings.line_numbers.as_str() {
            "absolute" => "relative",
            "relative" => "off",
            _ => "absolute",
        }
        .into();
        self.editor_preferences_changed(cx);
    }

    fn cycle_tab_size(&mut self, cx: &mut Context<Self>) {
        self.settings.tab_size = match self.settings.tab_size {
            2 => 4,
            4 => 8,
            _ => 2,
        };
        self.editor_preferences_changed(cx);
    }

    fn cycle_whitespace(&mut self, cx: &mut Context<Self>) {
        self.settings.whitespace = match self.settings.whitespace.as_str() {
            "selection" => "none",
            "none" => "all",
            "all" => "trailing",
            _ => "selection",
        }
        .into();
        self.editor_preferences_changed(cx);
    }

    fn toggle_indent_guides(&mut self, cx: &mut Context<Self>) {
        self.settings.show_guides = !self.settings.show_guides;
        self.status = if self.settings.show_guides {
            "Indent guides enabled".into()
        } else {
            "Indent guides disabled".into()
        };
        self.editor_preferences_changed(cx);
    }

    fn toggle_sticky_scroll(&mut self, cx: &mut Context<Self>) {
        self.settings.sticky_scroll = !self.settings.sticky_scroll;
        self.status = if self.settings.sticky_scroll {
            "Sticky scroll enabled".into()
        } else {
            "Sticky scroll disabled".into()
        };
        self.editor_preferences_changed(cx);
    }

    fn ensure_function_list(&mut self, cx: &mut Context<Self>) {
        if !self.sidebar_open || self.sidebar_tab != SidebarTab::FunctionList {
            return;
        }
        let Some(index) = self.focused_index() else {
            return;
        };
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        if tab.editor.is_none() {
            return;
        }
        if self.function_list_loading == Some(tab.id) || self.function_list_loaded == Some(tab.id) {
            return;
        }
        self.function_list_loading = Some(tab.id);
        self.refresh_code_outline(index, cx);
    }

    fn toggle_function_list(&mut self, cx: &mut Context<Self>) {
        if self.sidebar_open && self.sidebar_tab == SidebarTab::FunctionList {
            self.sidebar_open = false;
            self.settings.sidebar_open = false;
            self.persist.settings(&self.settings);
            cx.notify();
            return;
        }
        self.sidebar_open = true;
        self.sidebar_tab = SidebarTab::FunctionList;
        self.settings.sidebar_open = true;
        self.persist.settings(&self.settings);
        self.ensure_function_list(cx);
        cx.notify();
    }

    fn toggle_minimap(&mut self, cx: &mut Context<Self>) {
        self.settings.show_minimap = !self.settings.show_minimap;
        self.status = if self.settings.show_minimap {
            "Minimap enabled".into()
        } else {
            "Minimap disabled".into()
        };
        self.editor_preferences_changed(cx);
    }

    fn open_document_statistics(&mut self, cx: &mut Context<Self>) {
        if self.active_tab().is_none() {
            self.status = "Open a file first".into();
            cx.notify();
            return;
        }
        self.show_statistics = true;
        self.show_characters = false;
        self.show_tools = false;
        cx.notify();
    }

    fn open_character_panel(&mut self, cx: &mut Context<Self>) {
        self.show_characters = true;
        self.show_statistics = false;
        self.show_tools = false;
        cx.notify();
    }

    fn insert_character(&mut self, ch: char, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else {
            self.status = "Open an editable file first".into();
            cx.notify();
            return;
        };
        if self.docs[tab.doc].is_large()
            || self.docs[tab.doc].is_hex()
            || self.docs[tab.doc].read_only
        {
            self.status = "This view is read-only".into();
            cx.notify();
            return;
        }
        let Some(editor) = tab.editor.clone() else {
            return;
        };
        let text = ch.to_string();
        editor.update(cx, |editor, cx| editor.type_text(&text, cx));
        self.status = format!("Inserted U+{:04X}", ch as u32);
        cx.notify();
    }

    fn modal_escape_key(&mut self, key: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        if key.key == "escape" && (self.show_statistics || self.show_characters) {
            self.show_statistics = false;
            self.show_characters = false;
            cx.notify();
            return true;
        }
        false
    }

    fn document_statistics(&mut self, cx: &mut Context<Self>) -> Option<DocumentStats> {
        let (doc_index, editor) = {
            let tab = self.active_tab()?;
            (tab.doc, tab.editor.clone())
        };
        let (name, path, encoding, line_count, size, hex_len, doc_id, model) = {
            let doc = self.docs.get(doc_index)?;
            (
                self.doc_name(doc),
                doc.path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "(untitled)".into()),
                doc.encoding.label().to_string(),
                doc.line_count,
                doc.size,
                doc.hex().map(|hex| hex.bytes.len()),
                doc.id,
                doc.model().cloned(),
            )
        };
        let mut stats = DocumentStats {
            name,
            path,
            encoding,
            lines: line_count.max(1),
            words: None,
            chars: None,
            non_whitespace: None,
            bytes: size,
            selection: None,
        };
        if let Some(hex_len) = hex_len {
            stats.lines = hex_len.div_ceil(16).max(1);
            stats.bytes = hex_len as u64;
            return Some(stats);
        }
        let Some(model) = model else {
            return Some(stats);
        };
        let version = model.read(cx).version();
        if let Some(cache) = self
            .stats_cache
            .as_ref()
            .filter(|cache| cache.doc_id == doc_id && cache.version == version)
        {
            stats.lines = cache.lines.max(1);
            stats.words = Some(cache.words);
            stats.chars = Some(cache.chars);
            stats.non_whitespace = Some(cache.non_whitespace);
            stats.bytes = cache.bytes;
        } else if self.stats_pending != Some((doc_id, version)) {
            // Debounce and count off the UI thread; the panel keeps the last
            // result (or "…") until this generation lands.
            self.stats_generation = self.stats_generation.wrapping_add(1);
            let generation = self.stats_generation;
            self.stats_pending = Some((doc_id, version));
            let snapshot = model.read(cx).buffer().snapshot();
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                let still_current = this
                    .update(cx, |this, _| this.stats_generation == generation)
                    .unwrap_or(false);
                if !still_current {
                    return;
                }
                let (lines, words, chars, non_whitespace, bytes) = cx
                    .background_executor()
                    .spawn(async move { snapshot_counts(snapshot) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.stats_generation == generation {
                        this.stats_cache = Some(StatsCache {
                            doc_id,
                            version,
                            lines,
                            words,
                            chars,
                            non_whitespace,
                            bytes,
                        });
                        this.stats_pending = None;
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        if let Some(editor) = editor {
            let selections = editor.read(cx).selections();
            let mut selected = String::new();
            let rope = model.read(cx).buffer().rope().clone();
            for selection in selections.iter().filter(|selection| !selection.is_empty()) {
                let start = rope.point_utf16_to_offset(selection.start());
                let end = rope.point_utf16_to_offset(selection.end());
                selected.push_str(&rope.slice(start.min(end)..start.max(end)).to_string());
            }
            if !selected.is_empty() {
                stats.selection = Some(format!(
                    "{} chars · {}",
                    selected.chars().count(),
                    clip_text(&selected, 120)
                ));
            }
        }
        Some(stats)
    }

    fn toggle_code_outline(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.focused_index() else {
            self.status = "Open an editable file first".into();
            cx.notify();
            return;
        };
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        if tab.editor.is_none() {
            self.status = "Code outline is available for editable text files".into();
            cx.notify();
            return;
        }
        let show = !tab.show_code_outline;
        self.tabs[index].show_code_outline = show;
        if show {
            self.refresh_code_outline(index, cx);
            self.status = "Code outline".into();
        } else {
            self.tabs[index].code_outline.clear();
            self.function_list_loaded = None;
            self.status.clear();
        }
        cx.notify();
    }

    fn reveal_code_symbol(
        &mut self,
        tab_index: usize,
        point: PointUtf16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(tab_index) else {
            return;
        };
        let Some(editor) = tab.editor.clone() else {
            return;
        };
        let pane = tab.pane;
        self.focused_pane = pane;
        self.set_pane_active(pane, tab_index);
        editor.update(cx, |editor, cx| {
            editor.set_selections(&[Selection::collapsed(point)], cx);
            editor.reveal_position_in_center(point, cx);
        });
        window.focus(&editor.focus_handle(cx), cx);
        cx.notify();
    }

    fn schedule_code_outline_refresh(&mut self, doc_index: usize, cx: &mut Context<Self>) {
        self.code_outline_gen = self.code_outline_gen.wrapping_add(1);
        let generation = self.code_outline_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(300))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.code_outline_gen != generation {
                    return;
                }
                let function_list_active = this.sidebar_open
                    && this.sidebar_tab == SidebarTab::FunctionList
                    && this
                        .focused_index()
                        .and_then(|focused| this.tabs.get(focused))
                        .is_some_and(|tab| tab.doc == doc_index);
                if let Some(index) = this.tabs.iter().position(|tab| {
                    tab.doc == doc_index && (tab.show_code_outline || function_list_active)
                }) {
                    this.refresh_code_outline(index, cx);
                }
            });
        })
        .detach();
    }

    fn refresh_code_outline(&mut self, tab_index: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(tab_index) else {
            return;
        };
        let Some(editor) = tab.editor.clone() else {
            return;
        };
        let tab_id = tab.id;
        self.code_outline_request_gen = self.code_outline_request_gen.wrapping_add(1);
        let request_generation = self.code_outline_request_gen;
        let task = editor.update(cx, |editor, cx| editor.document_symbols(cx));
        cx.spawn(async move |this, cx| {
            let symbols = task.await;
            let _ = this.update(cx, |this, cx| {
                // A newer edit or tab switch owns the Function List now.
                if this.code_outline_request_gen != request_generation {
                    return;
                }
                let active_tab_id = this.focused_index().map(|index| this.tabs[index].id);
                if let Some(tab) = this.tabs.iter_mut().find(|tab| tab.id == tab_id) {
                    tab.code_outline = symbols;
                    if this.function_list_loading == Some(tab_id) {
                        this.function_list_loading = None;
                    }
                    let sidebar_current = this.sidebar_open
                        && this.sidebar_tab == SidebarTab::FunctionList
                        && active_tab_id == Some(tab_id);
                    if tab.show_code_outline || sidebar_current {
                        this.function_list_loaded = Some(tab_id);
                    } else if this.function_list_loaded == Some(tab_id) {
                        this.function_list_loaded = None;
                    }
                    cx.notify();
                } else if this.function_list_loading == Some(tab_id) {
                    // The tab was closed while its symbols were loading.
                    this.function_list_loading = None;
                }
            });
        })
        .detach();
    }

    fn reset_all_settings(&mut self, cx: &mut Context<Self>) {
        let answer = rfd::MessageDialog::new()
            .set_title("Reset settings")
            .set_description("Restore all editor and appearance settings to defaults?\nRecent files and search history are kept.")
            .set_buttons(rfd::MessageButtons::YesNo)
            .set_level(rfd::MessageLevel::Warning)
            .show();
        if !matches!(answer, rfd::MessageDialogResult::Yes) {
            return;
        }
        let recent = std::mem::take(&mut self.settings.recent_files);
        let history = std::mem::take(&mut self.settings.search_history);
        let replace_history = std::mem::take(&mut self.settings.replace_history);
        self.settings = Settings::default();
        self.settings.recent_files = recent;
        self.settings.search_history = history;
        self.settings.replace_history = replace_history;
        self.sidebar_open = self.settings.sidebar_open;
        self.sidebar_width = self.settings.sidebar_width;
        let theme = self.settings.theme.clone();
        self.apply_theme(&theme, cx);
        self.apply_editor_font(cx);
        self.editor_preferences_changed(cx);
        self.status = "Settings reset to defaults".into();
        cx.notify();
    }

    fn set_show_hidden(&mut self, value: bool, cx: &mut Context<Self>) {
        self.settings.show_hidden = value;
        if let Some(root) = self.workspace.clone() {
            self.workspace_tree = Some(files::Tree::new(root, value));
            self.open_folders.clear();
        }
        self.editor_preferences_changed(cx);
    }

    fn set_default_line_ending(&mut self, value: &str, cx: &mut Context<Self>) {
        self.settings.default_line_ending = value.to_string();
        self.persist.settings(&self.settings);
        cx.notify();
    }

    fn set_active_eol(&mut self, ending: gpui_monaco::text::LineEnding, cx: &mut Context<Self>) {
        self.show_eol_menu = false;
        if self.active_doc().is_some_and(DocumentState::is_large) {
            self.status = "Large files are read-only".into();
            cx.notify();
            return;
        }
        let Some(model) = self.active_doc().and_then(DocumentState::model).cloned() else {
            return;
        };
        model.update(cx, |model, cx| model.set_line_ending(ending, cx));
        self.status = format!("Line ending set to {}", line_ending_label(ending));
        cx.notify();
    }

    fn set_active_language(&mut self, id: Option<&str>, cx: &mut Context<Self>) {
        self.show_language_menu = false;
        let Some(model) = self.active_doc().and_then(DocumentState::model).cloned() else {
            return;
        };
        let language = id.map(gpui::SharedString::from);
        model.update(cx, |model, cx| model.set_language(language, cx));
        self.status = format!("Language set to {}", id.unwrap_or("Plain Text"));
        cx.notify();
    }

    /// Loads the installed font families once, for the font picker.
    fn ensure_font_families(&mut self, cx: &mut Context<Self>) {
        if !self.font_families.is_empty() {
            return;
        }
        let mut names = cx.text_system().all_font_names();
        names.retain(|name| {
            let name = name.trim();
            !name.is_empty() && name.chars().any(|ch| ch.is_alphanumeric())
        });
        names.sort_by_key(|name| name.to_lowercase());
        names.dedup();
        self.font_families = names;
    }

    /// Applies the current font settings to every open editor. The buffer is
    /// UTF-8 and unaffected; only the view metrics change.
    fn apply_editor_font(&self, cx: &mut Context<Self>) {
        let family: gpui::SharedString = editor_font_family(&self.settings).into();
        let size = self.settings.font_size;
        let line_height = Some(px(size * self.settings.line_height));
        let weight = editor_font_weight(&self.settings);
        let ligatures = if self.settings.font_ligatures {
            FontLigatures::On
        } else {
            FontLigatures::Off
        };
        for tab in &self.tabs {
            let family = family.clone();
            let ligatures = ligatures.clone();
            if let Some(editor) = &tab.editor {
                editor.update(cx, |editor, cx| {
                    editor.update_options_with(
                        |options| {
                            options.font_family = family;
                            options.font_size = px(size);
                            options.line_height = line_height;
                            options.font_weight = weight;
                            options.font_ligatures = ligatures;
                        },
                        cx,
                    );
                });
            }
        }
    }

    fn font_setting_changed(&mut self, cx: &mut Context<Self>) {
        self.persist.settings(&self.settings);
        self.apply_editor_font(cx);
        cx.notify();
    }

    fn set_font_family(&mut self, family: &str, cx: &mut Context<Self>) {
        self.settings.font_family = family.to_string();
        self.show_font_picker = false;
        self.font_setting_changed(cx);
    }

    fn change_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        let next = (self.settings.font_size + delta).clamp(10.0, 28.0).round();
        if next != self.settings.font_size {
            self.settings.font_size = next;
            self.font_setting_changed(cx);
        }
    }

    /// Ctrl + wheel zooms the editor font. Physical wheels step one point per
    /// notch; trackpads accumulate pixel deltas so a gesture does not jump
    /// through the whole range. Returns whether the event was consumed.
    fn zoom_font_wheel(&mut self, event: &ScrollWheelEvent, cx: &mut Context<Self>) -> bool {
        let modifiers = event.modifiers;
        if !modifiers.control || modifiers.alt || modifiers.shift {
            return false;
        }
        let step = match event.delta {
            ScrollDelta::Lines(delta) => {
                if delta.y == 0.0 {
                    return false;
                }
                delta.y.signum()
            }
            ScrollDelta::Pixels(delta) => {
                let now = Instant::now();
                let start_new = match self.font_wheel_last {
                    Some(last) => now.duration_since(last) > Duration::from_millis(160),
                    None => true,
                };
                if start_new {
                    self.font_wheel_accum = 0.0;
                }
                self.font_wheel_last = Some(now);
                self.font_wheel_accum += f32::from(delta.y);
                let steps = (self.font_wheel_accum / 120.0).trunc();
                if steps == 0.0 {
                    return true;
                }
                self.font_wheel_accum -= steps * 120.0;
                steps.signum()
            }
        };
        if step != 0.0 {
            self.change_font_size(step, cx);
        }
        true
    }

    fn change_line_height(&mut self, delta: f32, cx: &mut Context<Self>) {
        let next = ((self.settings.line_height + delta).clamp(1.2, 2.0) * 10.0).round() / 10.0;
        if next != self.settings.line_height {
            self.settings.line_height = next;
            self.font_setting_changed(cx);
        }
    }

    fn cycle_font_weight(&mut self, cx: &mut Context<Self>) {
        let current = FONT_WEIGHTS
            .iter()
            .position(|(id, _)| *id == self.settings.font_weight)
            .unwrap_or(0);
        let next = FONT_WEIGHTS[(current + 1) % FONT_WEIGHTS.len()].0;
        self.settings.font_weight = next.to_string();
        self.font_setting_changed(cx);
    }

    fn toggle_font_ligatures(&mut self, cx: &mut Context<Self>) {
        self.settings.font_ligatures = !self.settings.font_ligatures;
        self.font_setting_changed(cx);
    }

    fn font_key(&mut self, key: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        if !self.show_font_picker {
            return false;
        }
        if key.key == "escape" {
            self.show_font_picker = false;
            cx.notify();
            return true;
        }
        false
    }

    fn open_find(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.search_scope = SearchScope::CurrentFile;
        self.open_search_panel(cx);
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        if let Some(doc_index) = self.active_tab().map(|tab| tab.doc)
            && let Some(qem) = self
                .docs
                .get(doc_index)
                .and_then(DocumentState::qem)
                .cloned()
        {
            if let Err(err) = qem.borrow_mut().undo() {
                self.status = err;
            } else {
                self.docs[doc_index].line_count = qem.borrow().row_count();
            }
            cx.notify();
            return;
        }
        if self.active_doc().is_some_and(DocumentState::is_large) {
            self.status = "Large files are read-only".into();
            cx.notify();
            return;
        }
        if let Some(editor) = self.active_editor() {
            editor.update(cx, |editor, cx| editor.undo(cx));
        }
    }

    fn redo(&mut self, cx: &mut Context<Self>) {
        if let Some(doc_index) = self.active_tab().map(|tab| tab.doc)
            && let Some(qem) = self
                .docs
                .get(doc_index)
                .and_then(DocumentState::qem)
                .cloned()
        {
            if let Err(err) = qem.borrow_mut().redo() {
                self.status = err;
            } else {
                self.docs[doc_index].line_count = qem.borrow().row_count();
            }
            cx.notify();
            return;
        }
        if self.active_doc().is_some_and(DocumentState::is_large) {
            self.status = "Large files are read-only".into();
            cx.notify();
            return;
        }
        if let Some(editor) = self.active_editor() {
            editor.update(cx, |editor, cx| editor.redo(cx));
        }
    }

    fn open_recent(&mut self, cx: &mut Context<Self>) {
        self.compare_recent = false;
        let before = self.settings.recent_files.len() + self.settings.recent_dirs.len();
        self.settings
            .recent_files
            .retain(|path| Path::new(path).is_file());
        self.settings
            .recent_dirs
            .retain(|path| Path::new(path).is_dir());
        if self.settings.recent_files.len() + self.settings.recent_dirs.len() != before {
            self.persist.settings(&self.settings);
        }
        self.show_recent = true;
        self.show_app_menu = false;
        self.show_command_palette = false;
        self.search_open = false;
        self.context_menu = None;
        cx.notify();
    }

    fn clear_recent(&mut self, cx: &mut Context<Self>) {
        self.settings.recent_files.clear();
        self.settings.recent_dirs.clear();
        self.persist.settings(&self.settings);
        cx.notify();
    }

    fn open_recent_dir(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.show_recent = false;
        self.compare_recent = false;
        if path.is_dir() {
            self.open_workspace(path, cx);
            let _ = window;
            cx.notify();
        } else {
            self.status = format!("{} no longer exists", path.display());
            let path_text = path.display().to_string();
            self.settings.recent_dirs.retain(|item| item != &path_text);
            self.persist.settings(&self.settings);
            cx.notify();
        }
    }

    fn open_recent_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.show_recent = false;
        let compare = std::mem::take(&mut self.compare_recent);
        if path.is_file() {
            if compare && let Some(tab) = self.active_tab() {
                self.pending_compare = Some(PendingCompare {
                    base_doc: self.docs[tab.doc].id,
                    target: path.clone(),
                });
            }
            self.open_any(path, window, cx);
        } else {
            self.status = format!("{} no longer exists", path.display());
            let path_text = path.display().to_string();
            self.settings.recent_files.retain(|item| item != &path_text);
            self.persist.settings(&self.settings);
            cx.notify();
        }
    }

    fn open_command_palette(&mut self, cx: &mut Context<Self>) {
        self.show_command_palette = true;
        self.command_query.clear();
        self.command_sel = 0;
        self.show_app_menu = false;
        self.show_recent = false;
        self.quick_open = false;
        self.search_open = false;
        self.context_menu = None;
        self.show_tools = false;
        cx.notify();
    }

    fn open_quick_open(&mut self, cx: &mut Context<Self>) {
        self.quick_open = true;
        self.quick_query.clear();
        self.quick_sel = 0;
        self.show_command_palette = false;
        self.show_app_menu = false;
        self.show_recent = false;
        self.search_open = false;
        self.context_menu = None;
        self.show_tools = false;
        self.refresh_quick_results();
        let root = self.workspace.clone();
        let needs_scan =
            root.is_some() && (self.quick_scan_root != root || self.quick_files.is_empty());
        if needs_scan {
            self.start_quick_scan(cx);
        }
        cx.notify();
    }

    fn start_quick_scan(&mut self, cx: &mut Context<Self>) {
        self.quick_generation = self.quick_generation.wrapping_add(1);
        let generation = self.quick_generation;
        if let Some(cancel) = self.quick_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        let root = self.workspace.clone().or_else(|| {
            self.active_doc()
                .and_then(|doc| doc.path.as_ref())?
                .parent()
                .map(Path::to_path_buf)
        });
        let Some(root) = root else {
            self.quick_scanning = false;
            self.refresh_quick_results();
            return;
        };
        let show_hidden = self.settings.show_hidden;
        let cancel = Arc::new(AtomicBool::new(false));
        self.quick_cancel = Some(cancel.clone());
        self.quick_scanning = true;
        self.quick_scan_root = Some(root.clone());
        cx.spawn(async move |this, cx| {
            let task = cx.background_executor().spawn(async move {
                let mut files = Vec::new();
                collect_search_files(&root, show_hidden, &cancel, &mut files);
                files
            });
            let files = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.quick_generation != generation {
                    return;
                }
                this.quick_scanning = false;
                this.quick_cancel = None;
                this.quick_files = files;
                this.refresh_quick_results();
                cx.notify();
            });
        })
        .detach();
    }

    fn quick_candidates(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let push = |path: PathBuf, out: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>| {
            if seen.insert(path.clone()) {
                out.push(path);
            }
        };
        for tab in &self.tabs {
            if let Some(path) = self.docs[tab.doc].path.clone() {
                push(path, &mut out, &mut seen);
            }
        }
        for path in &self.settings.recent_files {
            let path = PathBuf::from(path);
            if path.is_file() {
                push(path, &mut out, &mut seen);
            }
        }
        for path in &self.quick_files {
            push(path.clone(), &mut out, &mut seen);
        }
        out
    }

    fn refresh_quick_results(&mut self) {
        const MAX_RESULTS: usize = 80;
        let candidates = self.quick_candidates();
        let query = self.quick_query.trim();
        if query.is_empty() {
            self.quick_results = candidates;
        } else {
            let mut scored: Vec<(i32, PathBuf)> = candidates
                .into_iter()
                .filter_map(|path| fuzzy_path_score(query, &path).map(|score| (score, path)))
                .collect();
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            self.quick_results = scored.into_iter().map(|(_, path)| path).collect();
        }
        self.quick_results.truncate(MAX_RESULTS);
        self.quick_sel = self
            .quick_sel
            .min(self.quick_results.len().saturating_sub(1));
    }

    fn close_quick_open(&mut self, cx: &mut Context<Self>) {
        self.quick_open = false;
        self.quick_query.clear();
        self.quick_sel = 0;
        cx.notify();
    }

    fn quick_open_key(
        &mut self,
        key: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.quick_open {
            return false;
        }
        match key.key.as_str() {
            "escape" => {
                self.close_quick_open(cx);
                return true;
            }
            "enter" => {
                if let Some(path) = self.quick_results.get(self.quick_sel).cloned() {
                    self.close_quick_open(cx);
                    self.open_path(path, window, cx);
                }
                return true;
            }
            "up" => {
                self.quick_sel = self.quick_sel.saturating_sub(1);
                cx.notify();
                return true;
            }
            "down" => {
                if self.quick_sel + 1 < self.quick_results.len() {
                    self.quick_sel += 1;
                }
                cx.notify();
                return true;
            }
            "backspace" => {
                self.quick_query.pop();
                self.quick_sel = 0;
                self.refresh_quick_results();
                cx.notify();
                return true;
            }
            _ => {}
        }
        if key.modifiers.control || key.modifiers.alt || key.modifiers.platform {
            return true;
        }
        if let Some(text) = &key.key_char
            && !text.chars().any(|ch| ch.is_control())
        {
            self.quick_query.push_str(text);
            self.quick_sel = 0;
            self.refresh_quick_results();
            cx.notify();
        }
        true
    }

    fn open_snippets(&mut self, cx: &mut Context<Self>) {
        self.show_snippets = true;
        self.snippet_query.clear();
        self.snippet_sel = 0;
        self.snippet_group_filter = None;
        self.snippet_group_form = None;
        self.show_command_palette = false;
        self.quick_open = false;
        self.show_app_menu = false;
        self.show_recent = false;
        self.search_open = false;
        self.context_menu = None;
        self.show_tools = false;
        cx.notify();
    }

    fn snippet_results(&self) -> Vec<(usize, usize, String, String, String, String, String)> {
        let query = self.snippet_query.trim();
        let matches = if query.is_empty() {
            self.snippet_store.flatten()
        } else {
            self.snippet_store.find(query)
        };
        matches
            .into_iter()
            .filter(|(group, _, _)| {
                self.snippet_group_filter
                    .is_none_or(|filter| filter == *group)
            })
            .take(80)
            .map(|(group, snippet_index, snippet)| {
                (
                    group,
                    snippet_index,
                    self.snippet_store.groups()[group].name.clone(),
                    snippet.name.clone(),
                    snippet.prefix.clone(),
                    snippet.description.clone(),
                    snippet.body.clone(),
                )
            })
            .collect()
    }

    fn close_snippets(&mut self, cx: &mut Context<Self>) {
        self.show_snippets = false;
        self.snippet_query.clear();
        self.snippet_sel = 0;
        self.snippet_group_form = None;
        cx.notify();
    }

    fn open_snippet_form_new(&mut self, cx: &mut Context<Self>) {
        if self.snippet_store.groups().is_empty() {
            self.snippet_store.insert_group(snippets::SnippetGroup {
                name: "Custom".into(),
                snippets: Vec::new(),
            });
        }
        let group = self
            .snippet_group_filter
            .filter(|index| *index < self.snippet_store.groups().len())
            .unwrap_or(0);
        self.show_snippets = false;
        self.snippet_form = Some(SnippetForm {
            group,
            original_group: group,
            snippet: None,
            name: String::new(),
            prefix: String::new(),
            description: String::new(),
            body: String::new(),
            field: SnippetField::Name,
            cursor: 0,
        });
        cx.notify();
    }

    fn open_snippet_form_edit(
        &mut self,
        group: usize,
        snippet_index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(snippet) = self
            .snippet_store
            .groups()
            .get(group)
            .and_then(|group| group.snippets.get(snippet_index))
            .cloned()
        else {
            return;
        };
        self.show_snippets = false;
        let cursor = snippet.name.chars().count();
        self.snippet_form = Some(SnippetForm {
            group,
            original_group: group,
            snippet: Some(snippet_index),
            name: snippet.name,
            prefix: snippet.prefix,
            description: snippet.description,
            body: snippet.body,
            field: SnippetField::Name,
            cursor,
        });
        cx.notify();
    }

    fn close_snippet_form(&mut self, cx: &mut Context<Self>) {
        self.snippet_form = None;
        self.show_snippets = true;
        cx.notify();
    }

    fn save_snippet_form(&mut self, cx: &mut Context<Self>) {
        let Some(form) = self.snippet_form.take() else {
            return;
        };
        let mut snippet = snippets::Snippet {
            name: form.name.trim().to_string(),
            prefix: form.prefix.trim().to_string(),
            body: form.body.clone(),
            description: form.description.trim().to_string(),
        };
        snippet.normalize();
        if !snippet.is_valid() {
            self.snippet_form = Some(SnippetForm {
                name: form.name,
                prefix: form.prefix,
                description: form.description,
                body: snippet.body,
                field: SnippetField::Name,
                cursor: 0,
                ..form
            });
            self.status = "A snippet needs a name and a body".into();
            cx.notify();
            return;
        }
        if let Some(index) = form.snippet {
            if form.group != form.original_group {
                self.snippet_store
                    .remove_snippet(form.original_group, index);
                self.snippet_store.insert_snippet(form.group, snippet);
                self.status = "Snippet moved".into();
            } else if let Some(group) = self.snippet_store.groups_mut().get_mut(form.group)
                && let Some(existing) = group.snippets.get_mut(index)
            {
                *existing = snippet;
                self.status = "Snippet updated".into();
            }
        } else {
            self.snippet_store.insert_snippet(form.group, snippet);
            self.status = "Snippet created".into();
        }
        if let Err(err) = self.snippet_store.save() {
            self.status = format!("Snippet save failed: {err}");
        }
        self.show_snippets = true;
        self.snippet_query.clear();
        cx.notify();
    }

    fn delete_snippet(&mut self, group: usize, snippet_index: usize, cx: &mut Context<Self>) {
        if self
            .snippet_store
            .remove_snippet(group, snippet_index)
            .is_some()
        {
            if let Err(err) = self.snippet_store.save() {
                self.status = format!("Snippet save failed: {err}");
            } else {
                self.status = "Snippet deleted".into();
            }
        }
        cx.notify();
    }

    fn set_snippet_group_filter(&mut self, group: Option<usize>, cx: &mut Context<Self>) {
        self.snippet_group_filter = group;
        self.snippet_sel = 0;
        cx.notify();
    }

    fn open_snippet_group_form_new(&mut self, cx: &mut Context<Self>) {
        if self.snippet_store.groups().len() >= snippets::MAX_GROUPS {
            self.status = format!("At most {} snippet groups", snippets::MAX_GROUPS);
            cx.notify();
            return;
        }
        self.snippet_group_form = Some(SnippetGroupForm::new(None, String::new()));
        cx.notify();
    }

    fn open_snippet_group_form_rename(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(group) = self.snippet_store.groups().get(index) else {
            return;
        };
        self.snippet_group_form = Some(SnippetGroupForm::new(Some(index), group.name.clone()));
        cx.notify();
    }

    fn close_snippet_group_form(&mut self, cx: &mut Context<Self>) {
        self.snippet_group_form = None;
        cx.notify();
    }

    fn save_snippet_group_form(&mut self, cx: &mut Context<Self>) {
        let Some(form) = self.snippet_group_form.take() else {
            return;
        };
        let name = form.name.trim();
        if name.is_empty() {
            self.snippet_group_form = Some(form);
            self.status = "A snippet group needs a name".into();
            cx.notify();
            return;
        }
        let name: String = name.chars().take(snippets::MAX_NAME_CHARS).collect();
        let duplicate = self
            .snippet_store
            .groups()
            .iter()
            .enumerate()
            .any(|(index, group)| {
                Some(index) != form.original && group.name.eq_ignore_ascii_case(&name)
            });
        if duplicate {
            self.snippet_group_form = Some(form);
            self.status = "A snippet group with that name already exists".into();
            cx.notify();
            return;
        }
        match form.original {
            Some(index) => {
                if let Some(group) = self.snippet_store.groups_mut().get_mut(index) {
                    group.name = name;
                }
                self.status = "Snippet group renamed".into();
            }
            None => match self.snippet_store.insert_group(snippets::SnippetGroup {
                name,
                snippets: Vec::new(),
            }) {
                Some(index) => {
                    self.snippet_group_filter = Some(index);
                    self.snippet_sel = 0;
                    self.status = "Snippet group created".into();
                }
                None => {
                    self.status = "Could not create the snippet group".into();
                }
            },
        }
        if let Err(err) = self.snippet_store.save() {
            self.status = format!("Snippet save failed: {err}");
        }
        cx.notify();
    }

    fn delete_snippet_group(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(group) = self.snippet_store.groups().get(index) else {
            return;
        };
        let name = group.name.clone();
        let count = group.snippets.len();
        let answer = rfd::MessageDialog::new()
            .set_title("Delete snippet group?")
            .set_description(format!(
                "“{name}” contains {count} snippet(s).\nDeleting the group deletes them too."
            ))
            .set_buttons(rfd::MessageButtons::YesNo)
            .set_level(rfd::MessageLevel::Warning)
            .show();
        if !matches!(answer, rfd::MessageDialogResult::Yes) {
            return;
        }
        if self.snippet_store.remove_group(index).is_none() {
            return;
        }
        self.snippet_group_filter = match self.snippet_group_filter {
            Some(filter) if filter == index => None,
            Some(filter) if filter > index => Some(filter - 1),
            filter => filter,
        };
        if let Some(form) = self.snippet_group_form.as_mut() {
            form.original = match form.original {
                Some(original) if original == index => None,
                Some(original) if original > index => Some(original - 1),
                original => original,
            };
        }
        if self.snippet_form.is_some() {
            // The form may point at the deleted group or at shifted indexes;
            // closing it is safer than remapping an unsaved snippet.
            self.snippet_form = None;
        }
        self.snippet_sel = 0;
        if let Err(err) = self.snippet_store.save() {
            self.status = format!("Snippet save failed: {err}");
        } else {
            self.status = "Snippet group deleted".into();
        }
        cx.notify();
    }

    fn snippet_group_form_key(&mut self, key: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        let Some(form) = self.snippet_group_form.as_mut() else {
            return false;
        };
        match key.key.as_str() {
            "escape" => {
                self.close_snippet_group_form(cx);
                return true;
            }
            "enter" => {
                self.save_snippet_group_form(cx);
                return true;
            }
            "left" => {
                form.move_cursor(false);
                cx.notify();
                return true;
            }
            "right" => {
                form.move_cursor(true);
                cx.notify();
                return true;
            }
            "home" => {
                form.cursor = 0;
                cx.notify();
                return true;
            }
            "end" => {
                form.cursor = form.name.len();
                cx.notify();
                return true;
            }
            "backspace" => {
                form.backspace();
                cx.notify();
                return true;
            }
            "delete" => {
                form.delete();
                cx.notify();
                return true;
            }
            _ => {}
        }
        if key.modifiers.control || key.modifiers.alt || key.modifiers.platform {
            return true;
        }
        if let Some(text) = &key.key_char
            && !text.chars().any(|ch| ch.is_control())
        {
            form.insert_text(text);
            cx.notify();
        }
        true
    }

    fn set_snippet_field(&mut self, field: SnippetField, cx: &mut Context<Self>) {
        if let Some(form) = self.snippet_form.as_mut() {
            form.set_field(field);
            cx.notify();
        }
    }

    fn set_snippet_form_group(&mut self, group: usize, cx: &mut Context<Self>) {
        if let Some(form) = self.snippet_form.as_mut()
            && group < self.snippet_store.groups().len()
        {
            form.group = group;
            cx.notify();
        }
    }

    fn snippet_form_key(&mut self, key: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        let Some(form) = self.snippet_form.as_mut() else {
            return false;
        };
        if key.key == "escape" {
            self.close_snippet_form(cx);
            return true;
        }
        let save = key.key == "enter"
            && (key.modifiers.control
                || key.modifiers.platform
                || form.field != SnippetField::Body);
        if save {
            self.save_snippet_form(cx);
            return true;
        }
        if key.key == "tab" {
            let next = match form.field {
                SnippetField::Name => SnippetField::Prefix,
                SnippetField::Prefix => SnippetField::Description,
                SnippetField::Description => SnippetField::Body,
                SnippetField::Body => SnippetField::Name,
            };
            form.set_field(next);
            cx.notify();
            return true;
        }
        match key.key.as_str() {
            "left" => {
                form.move_cursor(false);
                cx.notify();
                return true;
            }
            "right" => {
                form.move_cursor(true);
                cx.notify();
                return true;
            }
            "home" => {
                form.cursor = 0;
                cx.notify();
                return true;
            }
            "end" => {
                form.cursor = form.text().len();
                cx.notify();
                return true;
            }
            "backspace" => {
                form.backspace();
                cx.notify();
                return true;
            }
            "delete" => {
                form.delete();
                cx.notify();
                return true;
            }
            _ => {}
        }
        if key.modifiers.control || key.modifiers.alt || key.modifiers.platform {
            return true;
        }
        if let Some(text) = &key.key_char {
            let text = if key.key == "enter" {
                "\n"
            } else {
                text.as_str()
            };
            if !text.chars().any(|ch| ch.is_control())
                || (form.field == SnippetField::Body && text == "\n")
            {
                form.insert_text(text);
                cx.notify();
            }
        }
        true
    }

    fn insert_snippet_body(&mut self, body: &str, cx: &mut Context<Self>) {
        self.show_snippets = false;
        if self.active_doc().is_some_and(DocumentState::is_large) {
            self.status = "Large files are read-only".into();
            cx.notify();
            return;
        }
        let Some(editor) = self.active_editor() else {
            self.status = "Open an editable file first".into();
            cx.notify();
            return;
        };
        editor.update(cx, |editor, cx| {
            editor.insert_snippet(body, gpui_monaco::SnippetInsertOptions::default(), cx);
        });
        self.status = "Snippet inserted".into();
        cx.notify();
    }

    fn snippet_key(&mut self, key: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        if !self.show_snippets {
            return false;
        }
        let results = self.snippet_results();
        match key.key.as_str() {
            "escape" => {
                self.close_snippets(cx);
                return true;
            }
            "enter" => {
                if let Some((_, _, _, _, _, _, body)) = results.get(self.snippet_sel).cloned() {
                    self.insert_snippet_body(&body, cx);
                }
                return true;
            }
            "up" => {
                self.snippet_sel = self.snippet_sel.saturating_sub(1);
                cx.notify();
                return true;
            }
            "down" => {
                if self.snippet_sel + 1 < results.len() {
                    self.snippet_sel += 1;
                }
                cx.notify();
                return true;
            }
            "backspace" => {
                self.snippet_query.pop();
                self.snippet_sel = 0;
                cx.notify();
                return true;
            }
            _ => {}
        }
        if key.modifiers.control || key.modifiers.alt || key.modifiers.platform {
            return true;
        }
        if let Some(text) = &key.key_char
            && !text.chars().any(|ch| ch.is_control())
        {
            self.snippet_query.push_str(text);
            self.snippet_sel = 0;
            cx.notify();
        }
        true
    }
    fn settings_search_key(&mut self, key: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        if !self.show_settings {
            return false;
        }
        // Higher layers (font picker, prompts, other modals) own the keyboard
        // while they are visible.
        if self.show_font_picker
            || self.prompt.is_some()
            || self.show_snippets
            || self.show_command_palette
            || self.show_diff
            || self.search_open
        {
            return false;
        }
        if key.key == "escape"
            || key.modifiers.control
            || key.modifiers.alt
            || key.modifiers.platform
        {
            return false;
        }
        if key.key == "backspace" {
            self.settings_query.pop();
            cx.notify();
            return true;
        }
        if let Some(text) = &key.key_char
            && !text.chars().any(|ch| ch.is_control())
        {
            self.settings_query.push_str(text);
            cx.notify();
            return true;
        }
        false
    }

    fn clear_settings_query(&mut self, cx: &mut Context<Self>) {
        self.settings_query.clear();
        cx.notify();
    }

    fn effective_shortcut(&self, command: CommandId) -> Option<String> {
        effective_shortcut_for(&self.settings, command)
    }

    fn shortcut_conflict(
        &self,
        command: CommandId,
        candidate: &gpui::Keystroke,
    ) -> Option<CommandId> {
        for other in CommandId::ALL {
            if other == command {
                continue;
            }
            let Some(accelerator) = self.effective_shortcut(other) else {
                continue;
            };
            let Ok(parsed) = gpui::Keystroke::parse(&accelerator) else {
                continue;
            };
            if parsed.key == candidate.key.to_lowercase() && parsed.modifiers == candidate.modifiers
            {
                return Some(other);
            }
        }
        None
    }

    fn shortcut_accelerator(key: &gpui::Keystroke) -> String {
        let mut parts = Vec::new();
        if key.modifiers.platform {
            parts.push("secondary");
        } else if key.modifiers.control {
            parts.push("ctrl");
        }
        if key.modifiers.alt {
            parts.push("alt");
        }
        if key.modifiers.shift {
            parts.push("shift");
        }
        let key_name = key.key.to_lowercase();
        parts.push(&key_name);
        parts.join("-")
    }

    fn shortcut_record_key(&mut self, key: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        let Some(command) = self.recording_shortcut else {
            return false;
        };
        match key.key.as_str() {
            "escape" => {
                self.recording_shortcut = None;
                self.status = "Shortcut recording cancelled".into();
                cx.notify();
                return true;
            }
            "backspace" | "delete" => {
                self.settings
                    .shortcuts
                    .insert(command.id().to_string(), String::new());
                self.persist.settings(&self.settings);
                self.recording_shortcut = None;
                self.status = format!("{} disabled", command.label());
                cx.notify();
                return true;
            }
            _ => {}
        }
        if !key.modifiers.control && !key.modifiers.alt && !key.modifiers.platform {
            self.status = "Use Ctrl, Alt or Cmd in the shortcut".into();
            cx.notify();
            return true;
        }
        if let Some(other) = self.shortcut_conflict(command, key) {
            self.status = format!(
                "{} is already used by {}",
                accelerator_label(&Self::shortcut_accelerator(key)),
                other.label()
            );
            cx.notify();
            return true;
        }
        let accelerator = Self::shortcut_accelerator(key);
        self.settings
            .shortcuts
            .insert(command.id().to_string(), accelerator.clone());
        self.persist.settings(&self.settings);
        self.recording_shortcut = None;
        self.status = format!("{}: {}", command.label(), accelerator_label(&accelerator));
        cx.notify();
        true
    }

    fn shortcut_matches(&self, command: CommandId, key: &gpui::Keystroke) -> bool {
        self.effective_shortcut(command)
            .and_then(|accelerator| gpui::Keystroke::parse(&accelerator).ok())
            .is_some_and(|parsed| {
                parsed.key == key.key.to_lowercase() && parsed.modifiers == key.modifiers
            })
    }

    fn shortcut_key(
        &mut self,
        key: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.recording_shortcut.is_some()
            || self.prompt.is_some()
            || self.show_command_palette
            || self.search_open
            || self.large_find_open
            || self.show_recent
            || self.show_app_menu
            || self.replace_preview.is_some()
        {
            return false;
        }
        for command in CommandId::ALL {
            let Some(accelerator) = self.effective_shortcut(command) else {
                continue;
            };
            let Ok(parsed) = gpui::Keystroke::parse(&accelerator) else {
                continue;
            };
            if parsed.key == key.key.to_lowercase() && parsed.modifiers == key.modifiers {
                self.run_command(command, window, cx);
                return true;
            }
        }
        false
    }

    fn reset_shortcut(&mut self, command: CommandId, cx: &mut Context<Self>) {
        self.settings.shortcuts.remove(command.id());
        self.persist.settings(&self.settings);
        self.status = format!("{} reset to default", command.label());
        cx.notify();
    }

    /// Flattens the workspace tree into the sidebar's rows, reusing the last
    /// result while the listing, filter, expansion, selection and rename are
    /// unchanged. This is the largest per-frame allocation in the shell.
    fn cached_workspace_rows(&mut self, rename: Option<&(PathBuf, String)>) -> Rc<Vec<TreeRow>> {
        let Some(tree) = self.workspace_tree.as_mut() else {
            return Rc::new(Vec::new());
        };
        let revision = tree.revision();
        let rename_key = rename.map(|(path, value)| (path.clone(), value.clone()));
        let hit = self.workspace_row_cache.as_ref().is_some_and(|cache| {
            cache.tree_revision == revision
                && cache.filter == self.tree_filter
                && cache.open == self.open_folders
                && cache.selection == self.tree_selection
                && cache.rename == rename_key
        });
        if !hit {
            let root = tree.root().to_path_buf();
            let mut rows = Vec::new();
            collect_tree_rows(
                tree,
                &root,
                0,
                &self.open_folders,
                &self.tree_selection,
                rename.map(|(path, value)| (path.as_path(), value.as_str())),
                &mut rows,
            );
            if !self.tree_filter.is_empty() {
                let filter = self.tree_filter.to_lowercase();
                let matches = |name: &str| {
                    if filter.contains('*') || filter.contains('?') {
                        wildcard_match(&filter, name)
                    } else {
                        name.to_lowercase().contains(&filter)
                    }
                };
                let matching: Vec<PathBuf> = rows
                    .iter()
                    .filter(|row| !row.is_dir && matches(&row.name))
                    .map(|row| row.path.clone())
                    .collect();
                let mut keep_dirs = HashSet::new();
                for path in &matching {
                    let mut parent = path.parent();
                    while let Some(dir) = parent {
                        if !dir.starts_with(&root) {
                            break;
                        }
                        keep_dirs.insert(dir.to_path_buf());
                        parent = dir.parent();
                    }
                }
                let matching: HashSet<PathBuf> = matching.into_iter().collect();
                rows.retain(|row| {
                    if row.is_dir {
                        keep_dirs.contains(&row.path)
                    } else {
                        matching.contains(&row.path)
                    }
                });
            }
            self.workspace_row_cache = Some(WorkspaceRowCache {
                tree_revision: revision,
                filter: self.tree_filter.clone(),
                open: self.open_folders.clone(),
                selection: self.tree_selection.clone(),
                rename: rename_key,
                rows: Rc::new(rows),
            });
        }
        self.workspace_row_cache
            .as_ref()
            .map(|cache| cache.rows.clone())
            .unwrap_or_else(|| Rc::new(Vec::new()))
    }

    fn cached_commands(&mut self) -> Vec<CommandId> {
        let query = self.command_query.trim().to_lowercase();
        if let Some(cache) = self.command_cache.as_ref()
            && cache.query == query
        {
            return cache.commands.clone();
        }
        let commands: Vec<CommandId> = CommandId::ALL
            .iter()
            .copied()
            .filter(|command| {
                query.is_empty() || command.label().to_lowercase().contains(query.as_str())
            })
            .collect();
        self.command_cache = Some(CommandCache {
            query,
            commands: commands.clone(),
        });
        commands
    }

    fn command_palette_key(
        &mut self,
        key: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.show_command_palette {
            return false;
        }
        let commands = self.cached_commands();
        match key.key.as_str() {
            "escape" => self.show_command_palette = false,
            "backspace" => {
                self.command_query.pop();
                self.command_sel = 0;
            }
            "up" => {
                self.command_sel = self.command_sel.saturating_sub(1);
            }
            "down" => {
                if self.command_sel + 1 < commands.len() {
                    self.command_sel += 1;
                }
            }
            "enter" => {
                if let Some(command) = commands.get(self.command_sel).copied() {
                    self.run_command(command, window, cx);
                }
            }
            _ => {
                if key.modifiers.control || key.modifiers.alt || key.modifiers.platform {
                    return true;
                }
                if let Some(text) = &key.key_char
                    && !text.chars().any(|ch| ch.is_control())
                {
                    self.command_query.push_str(text);
                    self.command_sel = 0;
                }
            }
        }
        cx.notify();
        true
    }

    /// The editor that owns keyboard focus decides which pane subsequent
    /// commands act on. Tab clicks also set the pane explicitly.
    fn sync_focused_pane(&mut self, window: &Window, cx: &App) {
        let Some(focused) = window.focused(cx) else {
            return;
        };
        let matches = |this: &Self, index: usize| {
            let tab = &this.tabs[index];
            let handle = if let Some(editor) = &tab.editor {
                Some(editor.read(cx).focus_handle(cx))
            } else if let Some(large) = this.docs[tab.doc].large() {
                Some(large.focus.clone())
            } else {
                this.docs[tab.doc].hex().map(|hex| hex.focus.clone())
            };
            handle.as_ref() == Some(&focused)
        };
        // Prefer a tab in the pane that already had focus when focus handles
        // are shared (large/hex documents open in both panes).
        let mut found = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.pane == self.focused_pane)
            .find(|(index, _)| matches(self, *index))
            .map(|(index, tab)| (tab.pane, index));
        if found.is_none() {
            found = self
                .tabs
                .iter()
                .enumerate()
                .find(|(index, _)| matches(self, *index))
                .map(|(index, tab)| (tab.pane, index));
        }
        if let Some((pane, index)) = found
            && self.focused_pane != pane
        {
            self.focused_pane = pane;
            self.set_pane_active(pane, index);
        }
    }

    fn run_command(&mut self, command: CommandId, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_focused_pane(window, cx);
        self.show_command_palette = false;
        self.show_app_menu = false;
        self.show_recent = false;
        match command {
            CommandId::NewFile => self.new_file(window, cx),
            CommandId::OpenFile => self.open_file_dialog(window, cx),
            CommandId::OpenFolder => self.open_folder_dialog(window, cx),
            CommandId::SaveFile => self.save_active(window, cx),
            CommandId::SaveAs => self.save_active_as(window, cx),
            CommandId::SaveSessionAs => self.save_named_session(window, cx),
            CommandId::LoadSession => self.load_named_session(window, cx),
            CommandId::SaveAll => self.save_all(window, cx),
            CommandId::RecentFiles => self.open_recent(cx),
            CommandId::CloseTab => self.close_active(window, cx),
            CommandId::CloseAll => self.close_all(window, cx),
            CommandId::ReopenClosedTab => self.reopen_closed_tab(window, cx),
            CommandId::DuplicateTab => self.duplicate_tab(window, cx),
            CommandId::TogglePinTab => self.toggle_pin_tab(cx),
            CommandId::FilterWorkspace => {
                if self.workspace.is_none() {
                    self.status = "Open a folder first".into();
                } else {
                    self.begin_prompt(PromptKind::WorkspaceFilter, self.tree_filter.clone(), cx);
                }
            }
            CommandId::QuickOpen => self.open_quick_open(cx),
            CommandId::SplitRight => self.split_view(SplitAxis::Horizontal, window, cx),
            CommandId::SplitDown => self.split_view(SplitAxis::Vertical, window, cx),
            CommandId::CloseSplit => self.close_split(window, cx),
            CommandId::ToggleSplit => {
                if self.split.is_some() {
                    self.close_split(window, cx);
                } else {
                    self.split_view(SplitAxis::Horizontal, window, cx);
                }
            }
            CommandId::ToggleCodeOutline => self.toggle_code_outline(cx),
            CommandId::ToggleFunctionList => self.toggle_function_list(cx),
            CommandId::ToggleMinimap => self.toggle_minimap(cx),
            CommandId::ToggleStickyScroll => self.toggle_sticky_scroll(cx),
            CommandId::DocumentStatistics => self.open_document_statistics(cx),
            CommandId::CharacterPanel => self.open_character_panel(cx),
            CommandId::ToggleHex => self.toggle_hex_mode(window, cx),
            CommandId::ToggleIndentGuides => self.toggle_indent_guides(cx),
            CommandId::InsertSnippet => self.open_snippets(cx),
            CommandId::FindOpenFiles => {
                self.search_scope = SearchScope::CurrentFile;
                self.open_search_panel(cx);
            }
            CommandId::SearchWorkspace => {
                self.search_scope = SearchScope::Workspace;
                self.open_search_panel(cx);
            }
            CommandId::SearchReplace => {
                if self.search_query.is_empty() {
                    self.search_scope = SearchScope::CurrentFile;
                    self.open_search_panel(cx);
                    self.status = "Type a query, then choose Replace…".into();
                } else if matches!(
                    self.search_scope,
                    SearchScope::OpenFiles | SearchScope::Selection
                ) {
                    self.status = "Choose Current or Workspace scope before replacing".into();
                } else {
                    self.begin_prompt(PromptKind::SearchReplace, String::new(), cx);
                }
            }
            CommandId::SearchHistory => {
                self.search_query.clear();
                self.search_rows.clear();
                self.search_sel = 0;
                self.status.clear();
                self.open_search_panel(cx);
            }
            CommandId::GoToLine => {
                self.begin_prompt(PromptKind::GotoLine, String::new(), cx);
            }
            CommandId::ToggleSidebar => self.toggle_sidebar(cx),
            CommandId::Fullscreen => window.toggle_fullscreen(),
            CommandId::Settings => {
                self.show_settings = !self.show_settings;
                if self.show_settings {
                    self.settings_query.clear();
                }
            }
            CommandId::CommandPalette => self.open_command_palette(cx),
            CommandId::CompareOpenTabs => self.open_diff(window, cx),
            CommandId::CompareWithFile => self.compare_with_file(window, cx),
            CommandId::CompareWithRecent => {
                self.open_recent(cx);
                self.compare_recent = true;
            }
            CommandId::InsertSequence => self.begin_sequence(cx),
            CommandId::ToggleBookmark => self.toggle_bookmark(cx),
            CommandId::NextBookmark => self.goto_bookmark(true, window, cx),
            CommandId::PrevBookmark => self.goto_bookmark(false, window, cx),
            CommandId::ClearBookmarks => self.clear_bookmarks(cx),
            CommandId::CopyMarkedLines => self.copy_marked_lines(false, window, cx),
            CommandId::CutMarkedLines => self.copy_marked_lines(true, window, cx),
            CommandId::DeleteMarkedLines => self.delete_marked_lines(window, cx),
            CommandId::InvertMarks => self.invert_marks(cx),
            CommandId::CycleBookmarkColor => self.cycle_bookmark_color(cx),
            CommandId::MarkSearchResults => self.mark_search_results(cx),
            CommandId::NavigateBack => self.navigate_history(false, window, cx),
            CommandId::NavigateForward => self.navigate_history(true, window, cx),
            _ => {
                if let Some(action) = command.action_name() {
                    self.trigger_editor_action(action, window, cx);
                }
            }
        }
        cx.notify();
    }

    fn trigger_editor_action(&mut self, action: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_doc().is_some_and(DocumentState::is_hex) {
            self.status = "Use double-click or Enter to edit a byte".into();
            cx.notify();
            return;
        }
        if self.active_doc().is_some_and(DocumentState::is_large) {
            self.status = "Large files are read-only".into();
            cx.notify();
            return;
        }
        let Some(editor) = self.active_editor() else {
            self.status = "Open an editable file first".into();
            cx.notify();
            return;
        };
        let result = editor.update(cx, |editor, cx| editor.trigger(action, window, cx));
        match result {
            Ok(()) => self.status.clear(),
            Err(err) => self.status = err.to_string(),
        }
        cx.notify();
    }

    fn doc_index_by_id(&self, doc_id: u64) -> Option<usize> {
        self.docs.iter().position(|doc| doc.id == doc_id)
    }

    fn activate_doc_tab(&mut self, doc_index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.doc == doc_index && tab.pane == self.focused_pane)
            .or_else(|| self.tabs.iter().position(|tab| tab.doc == doc_index))
        else {
            return;
        };
        let pane = self.tabs[index].pane;
        self.focused_pane = pane;
        self.set_pane_active(pane, index);
        self.ensure_document_loaded(doc_index, window, cx);
        self.focus_tab(index, window, cx);
        cx.notify();
    }

    /// Handles one button of the in-app decision dialog. Button indices are
    /// the order in `DecisionDialog::buttons`; the last button is always the
    /// cancel/discard path.
    fn respond_dialog(&mut self, choice: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = self.dialog.take() else {
            return;
        };
        if choice >= dialog.buttons.len() {
            self.dialog = Some(dialog);
            return;
        }
        match dialog.kind {
            DialogKind::Unencodable {
                doc_id,
                path,
                encoding,
                verb,
                batch,
            } => match choice {
                0 => {
                    if let Some(index) = self.doc_index_by_id(doc_id) {
                        self.docs[index].encoding = Encoding::Utf8;
                        self.start_save(
                            index,
                            path,
                            Encoding::Utf8,
                            false,
                            verb,
                            batch,
                            window,
                            cx,
                        );
                    } else if batch {
                        self.complete_batch_save(false, cx);
                    }
                }
                1 => {
                    if let Some(index) = self.doc_index_by_id(doc_id) {
                        self.start_save(index, path, encoding, true, verb, batch, window, cx);
                    } else if batch {
                        self.complete_batch_save(false, cx);
                    }
                }
                _ => {
                    self.close_after_save = None;
                    if batch {
                        self.complete_batch_save(false, cx);
                    } else {
                        self.status = "Save cancelled: unmappable characters".into();
                    }
                }
            },
            DialogKind::SaveFailed { doc_id, error } => {
                if choice == 0
                    && let Some(index) = self.doc_index_by_id(doc_id)
                {
                    self.activate_doc_tab(index, window, cx);
                    self.save_active_as(window, cx);
                } else {
                    self.status = error;
                }
            }
            DialogKind::ReadOnlySave { doc_id } => {
                if choice == 0
                    && let Some(index) = self.doc_index_by_id(doc_id)
                {
                    self.activate_doc_tab(index, window, cx);
                    self.save_active_as(window, cx);
                }
            }
            DialogKind::ExternalChange {
                doc_id,
                path,
                size,
                modified,
            } => {
                if let Some(index) = self.doc_index_by_id(doc_id) {
                    if choice == 0 {
                        self.remove_draft(index, cx);
                        self.queue_external_reload(index, path, cx);
                    } else {
                        self.docs[index].size = size;
                        self.docs[index].modified = modified;
                    }
                }
            }
            DialogKind::CloseTab { tab_id } => {
                let index = self.tabs.iter().position(|tab| tab.id == tab_id);
                match (choice, index) {
                    (0, Some(index)) => self.close_tab_save(index, window, cx),
                    (1, Some(index)) => self.finish_close_tab(index, window, cx),
                    _ => {}
                }
            }
            DialogKind::ReplaceText {
                doc_id,
                version,
                count,
                sample,
                new_text,
            } => match choice {
                0 => {
                    if let Some(index) = self.doc_index_by_id(doc_id) {
                        let Some(model) = self.docs[index].model().cloned() else {
                            return;
                        };
                        if model.read(cx).version() != version {
                            self.status = "The document changed while preparing the replace".into();
                        } else {
                            let old_len = model.read(cx).buffer().len();
                            match model.update(cx, |model, cx| {
                                model.edit(vec![(0..old_len, new_text.clone())], cx)
                            }) {
                                Ok(_) => {
                                    self.docs[index].line_count = file::line_count(&new_text);
                                    if let Some(tab) = self.tabs.iter().find(|tab| tab.doc == index)
                                        && let Some(editor) = tab.editor.clone()
                                    {
                                        window.focus(&editor.focus_handle(cx), cx);
                                    }
                                    self.status = format!("Replaced {count} matches");
                                    self.run_search(cx);
                                }
                                Err(err) => self.status = err.to_string(),
                            }
                        }
                    }
                }
                _ => {
                    self.status = format!("Replace cancelled ({count} matches · first: {sample})");
                }
            },
        }
        cx.notify();
    }

    fn dialog_key(
        &mut self,
        key: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(dialog) = self.dialog.as_ref() else {
            return false;
        };
        let last = dialog.buttons.len().saturating_sub(1);
        let choice = match key.key.as_str() {
            "escape" => Some(last),
            "enter" => Some(0),
            "1" => Some(0),
            "2" => Some(1),
            "3" => Some(2),
            _ => None,
        };
        if let Some(choice) = choice {
            self.respond_dialog(choice.min(last), window, cx);
        }
        true
    }

    fn show_decision(
        &mut self,
        kind: DialogKind,
        title: impl Into<String>,
        message: impl Into<String>,
        buttons: Vec<&'static str>,
        cx: &mut Context<Self>,
    ) {
        self.dialog = Some(DecisionDialog {
            title: title.into(),
            message: message.into(),
            buttons,
            kind,
        });
        cx.notify();
    }

    /// Saves and closes a dirty tab. Text documents with a path wait for the
    /// asynchronous save in `finish_save`; other kinds save synchronously.
    fn close_tab_save(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        let doc_index = self.tabs[index].doc;
        let deferrable = self.docs[doc_index].path.is_some()
            && self.docs[doc_index].model().is_some()
            && !self.docs[doc_index].is_hex()
            && !self.docs[doc_index].is_qem()
            && !self.docs[doc_index].is_large();
        let pane = self.tabs[index].pane;
        self.focused_pane = pane;
        self.set_pane_active(pane, index);
        if deferrable {
            self.close_after_save = Some((self.docs[doc_index].id, self.tabs[index].id));
            self.save_active(window, cx);
            return;
        }
        self.save_active(window, cx);
        self.finish_close_tab(index, window, cx);
    }

    fn queue_external_reload(&mut self, index: usize, path: PathBuf, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.iter().find(|tab| tab.doc == index)
            && let Some(editor) = tab.editor.clone()
        {
            let scroll_y = f32::from(editor.read(cx).scroll_position().y);
            if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.doc == index) {
                tab.pending_scroll = Some(scroll_y);
            }
        }
        let doc_id = self.docs[index].id;
        self.pending_reloads.push((doc_id, path));
        self.status = "Reloading from disk…".into();
        cx.notify();
    }

    fn begin_prompt(&mut self, kind: PromptKind, value: String, cx: &mut Context<Self>) {
        self.prompt = Some(Prompt {
            kind,
            value,
            error: String::new(),
        });
        self.context_menu = None;
        cx.notify();
    }

    fn set_prompt_value(&mut self, value: String, cx: &mut Context<Self>) {
        if let Some(prompt) = self.prompt.as_mut() {
            prompt.value = value;
            prompt.error.clear();
            cx.notify();
        }
    }

    fn prompt_key(
        &mut self,
        key: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(prompt) = self.prompt.as_mut() else {
            return false;
        };
        match key.key.as_str() {
            "escape" => {
                self.prompt = None;
                cx.notify();
                return true;
            }
            "enter" => {
                self.apply_prompt(window, cx);
                return true;
            }
            "backspace" => {
                prompt.value.pop();
                cx.notify();
                return true;
            }
            _ => {}
        }
        if key.modifiers.control || key.modifiers.alt || key.modifiers.platform {
            return false;
        }
        if let Some(text) = &key.key_char
            && !text.chars().any(|ch| ch.is_control())
        {
            prompt.value.push_str(text);
            cx.notify();
        }
        true
    }

    fn apply_hex_byte(
        &mut self,
        doc_index: usize,
        offset: usize,
        value: &str,
    ) -> Result<(), String> {
        let value = value
            .trim()
            .trim_start_matches("0x")
            .trim_start_matches("0X");
        if value.is_empty() || value.len() > 2 || !value.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return Err("Enter one or two hex digits".into());
        }
        let byte =
            u8::from_str_radix(value, 16).map_err(|_| "Enter one or two hex digits".to_string())?;
        let Some(hex) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::hex_mut)
        else {
            return Err("The hex document is no longer open".into());
        };
        if offset >= hex.bytes.len() {
            return Err("The byte offset is out of range".into());
        }
        let before = hex.bytes[offset];
        Arc::make_mut(&mut hex.bytes)[offset] = byte;
        hex.undo.push(HexEdit::Set {
            offset,
            before,
            after: byte,
        });
        if hex.undo.len() > 2000 {
            hex.undo.remove(0);
        }
        hex.redo.clear();
        hex.dirty = true;
        hex.clear_selection();
        hex.invalidate_analysis();
        hex.cursor = offset;
        hex.pending_nibble = None;
        self.status = format!("Byte 0x{offset:X} = {byte:02X}");
        Ok(())
    }

    fn apply_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = self.prompt.take() else {
            return;
        };
        let name = prompt.value.trim().to_string();
        let is_size = matches!(
            prompt.kind,
            PromptKind::LargeFileViewMb | PromptKind::HugeFileMb
        );
        let is_line = matches!(prompt.kind, PromptKind::GotoLine);
        let is_replace = matches!(prompt.kind, PromptKind::SearchReplace);
        let is_hex = matches!(
            prompt.kind,
            PromptKind::HexByte { .. } | PromptKind::HexGoto
        );
        let is_sequence = matches!(prompt.kind, PromptKind::Sequence { .. });
        if !is_size
            && !is_line
            && !is_replace
            && !is_hex
            && !is_sequence
            && (name.is_empty()
                || name == "."
                || name == ".."
                || name.contains('/')
                || name.contains('\\'))
        {
            self.prompt = Some(Prompt {
                value: prompt.value,
                error: "Enter a file or folder name without a path separator".into(),
                ..prompt
            });
            cx.notify();
            return;
        }
        let result = match &prompt.kind {
            PromptKind::LargeFileViewMb => match name.parse::<u32>() {
                Ok(mb)
                    if (settings::MIN_LARGE_FILE_VIEW_MB..=settings::MAX_LARGE_FILE_VIEW_MB)
                        .contains(&mb) =>
                {
                    self.settings.large_file_view_mb = mb;
                    self.persist.settings(&self.settings);
                    self.status = format!("Large-file view threshold: {mb} MB");
                    Ok(())
                }
                _ => Err(format!(
                    "Enter a whole number from {} to {} MB",
                    settings::MIN_LARGE_FILE_VIEW_MB,
                    settings::MAX_LARGE_FILE_VIEW_MB
                )),
            },
            PromptKind::HugeFileMb => match name.parse::<u32>() {
                Ok(mb)
                    if (settings::MIN_HUGE_FILE_MB..=settings::MAX_HUGE_FILE_MB).contains(&mb) =>
                {
                    self.settings.huge_file_mb = mb;
                    self.persist.settings(&self.settings);
                    self.status = format!("Qem huge-file threshold: {mb} MB");
                    Ok(())
                }
                _ => Err(format!(
                    "Enter a whole number from {} to {} MB",
                    settings::MIN_HUGE_FILE_MB,
                    settings::MAX_HUGE_FILE_MB
                )),
            },
            PromptKind::SearchReplace => {
                if self.search_query.is_empty() {
                    Err("Search before replacing".into())
                } else if self.search_scope == SearchScope::CurrentFile {
                    self.settings.record_replace(&prompt.value);
                    self.persist.settings(&self.settings);
                    self.preview_current_replace(prompt.value.clone(), window, cx)
                } else if self.search_scope != SearchScope::Workspace {
                    Err("Switch the search scope to Current or Workspace first".into())
                } else {
                    self.settings.record_replace(&prompt.value);
                    self.persist.settings(&self.settings);
                    self.start_workspace_replace(prompt.value.clone(), cx);
                    Ok(())
                }
            }
            PromptKind::InsertCharacter => {
                let raw = prompt.value.trim();
                let prefixed = raw.starts_with("U+")
                    || raw.starts_with("u+")
                    || raw.starts_with("0x")
                    || raw.starts_with("0X");
                let value = raw
                    .trim_start_matches("U+")
                    .trim_start_matches("u+")
                    .trim_start_matches("0x")
                    .trim_start_matches("0X");
                let code = if prefixed {
                    u32::from_str_radix(value, 16).ok()
                } else {
                    value
                        .parse::<u32>()
                        .ok()
                        .or_else(|| u32::from_str_radix(value, 16).ok())
                };
                match code.and_then(char::from_u32) {
                    Some(ch) => {
                        self.insert_character(ch, cx);
                        Ok(())
                    }
                    None => Err("Enter a valid Unicode code point".into()),
                }
            }
            PromptKind::WorkspaceFilter => {
                self.tree_filter = prompt.value.trim().to_string();
                self.status = if self.tree_filter.is_empty() {
                    "Workspace filter cleared".into()
                } else {
                    format!("Workspace filter: {}", self.tree_filter)
                };
                cx.notify();
                Ok(())
            }
            PromptKind::SearchFilter { include } => {
                let value = prompt.value.trim().to_string();
                if *include {
                    self.search_include_filter = value;
                } else {
                    self.search_exclude_filter = value;
                }
                if self.search_scope == SearchScope::Workspace && !self.search_query.is_empty() {
                    self.run_search(cx);
                }
                Ok(())
            }
            PromptKind::HexByte { doc_index, offset } => {
                let result = self.apply_hex_byte(*doc_index, *offset, &name);
                if result.is_ok() {
                    self.schedule_hex_draft(*doc_index, cx);
                }
                result
            }
            PromptKind::HexGoto => {
                let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
                    return;
                };
                let trimmed = name.trim();
                let parsed = if let Some(hex) = trimmed.strip_prefix("0x") {
                    usize::from_str_radix(hex, 16)
                } else {
                    trimmed.parse::<usize>()
                };
                match parsed {
                    Ok(offset) => {
                        self.hex_goto(doc_index, offset, cx);
                        Ok(())
                    }
                    Err(_) => Err("Enter a decimal offset or 0x-prefixed hex".into()),
                }
            }
            PromptKind::Sequence { config, stage } => {
                self.apply_sequence_stage(config, *stage, &name, cx)
            }
            PromptKind::GotoLine => match name.parse::<usize>() {
                Ok(number) if number > 0 => {
                    let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
                        return;
                    };
                    self.record_navigation(cx);
                    let line = number - 1;
                    if let Some(shared) = self
                        .docs
                        .get(doc_index)
                        .and_then(DocumentState::qem)
                        .cloned()
                    {
                        let mut qem = shared.borrow_mut();
                        qem.set_cursor(qem_engine::QemPosition::new(line, 0), false);
                        qem.scroll_to_line(line);
                        drop(qem);
                        self.docs[doc_index].line_count = shared.borrow().row_count();
                        self.status = format!("Line {number}");
                        cx.notify();
                        return;
                    }
                    if self.docs[doc_index].is_large() {
                        if let Some(large) = self.docs[doc_index].large() {
                            large.scroll_to_line(line as u64);
                            self.status = format!("Line {number}");
                        }
                        Self::schedule_large_repaint(cx);
                        Ok(())
                    } else {
                        let Some(tab_index) = self.focused_index() else {
                            return;
                        };
                        let Some(editor) = self.tabs[tab_index].editor.clone() else {
                            return;
                        };
                        let Some(model) = self.docs[doc_index].model() else {
                            return;
                        };
                        let rope = model.read(cx).buffer().rope().clone();
                        let row = u32::try_from(line)
                            .unwrap_or(u32::MAX)
                            .min(rope.line_count().saturating_sub(1));
                        editor.update(cx, |editor, cx| {
                            editor.set_selections(
                                &[Selection::new(
                                    PointUtf16::new(row, 0),
                                    PointUtf16::new(row, 0),
                                )],
                                cx,
                            );
                            editor.reveal_position_in_center(PointUtf16::new(row, 0), cx);
                        });
                        window.focus(&editor.focus_handle(cx), cx);
                        self.status = format!("Line {}", row + 1);
                        Ok(())
                    }
                }
                _ => Err("Enter a line number greater than zero".into()),
            },
            PromptKind::NewFile(dir) => {
                let path = dir.join(&name);
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                {
                    Ok(_) => {
                        self.expand_folder(dir.clone(), cx);
                        self.refresh_workspace(cx);
                        self.open_path(path, window, cx);
                        Ok(())
                    }
                    Err(err) => Err(err.to_string()),
                }
            }
            PromptKind::NewFolder(dir) => {
                let path = dir.join(&name);
                match std::fs::create_dir(&path) {
                    Ok(()) => {
                        self.expand_folder(dir.clone(), cx);
                        self.refresh_workspace(cx);
                        Ok(())
                    }
                    Err(err) => Err(err.to_string()),
                }
            }
        };
        if let Err(err) = result {
            self.prompt = Some(Prompt {
                value: prompt.value,
                error: err,
                ..prompt
            });
        }
        cx.notify();
    }

    fn begin_sequence(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else {
            self.status = "Open an editable text file first".into();
            cx.notify();
            return;
        };
        if self.docs[tab.doc].is_large()
            || self.docs[tab.doc].is_qem()
            || self.docs[tab.doc].is_hex()
            || self.docs[tab.doc].read_only
        {
            self.status = "Column sequences need an editable text document".into();
            cx.notify();
            return;
        }
        self.begin_prompt(
            PromptKind::Sequence {
                config: SequenceConfig::default(),
                stage: 0,
            },
            String::new(),
            cx,
        );
    }

    fn apply_sequence_stage(
        &mut self,
        config: &SequenceConfig,
        stage: u8,
        value: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let mut config = config.clone();
        match stage {
            0 => {
                config.start = if value.is_empty() {
                    1
                } else {
                    value
                        .parse::<i128>()
                        .map_err(|_| "Enter an integer start value".to_string())?
                };
            }
            1 => {
                config.step = if value.is_empty() {
                    1
                } else {
                    value
                        .parse::<i128>()
                        .map_err(|_| "Enter an integer step".to_string())?
                };
            }
            2 => {
                config.base = if value.is_empty() {
                    10
                } else {
                    value
                        .parse::<u32>()
                        .map_err(|_| "Base must be 2, 8, 10 or 16".to_string())?
                };
                if !matches!(config.base, 2 | 8 | 10 | 16) {
                    return Err("Base must be 2, 8, 10 or 16".into());
                }
            }
            _ => {
                let (pad, prefix, suffix, repeat) = parse_sequence_format(value)?;
                config.pad = pad;
                config.prefix = prefix;
                config.suffix = suffix;
                config.repeat = repeat;
                self.insert_column_sequence(&config, cx)?;
                return Ok(());
            }
        }
        self.begin_prompt(
            PromptKind::Sequence {
                config,
                stage: stage.saturating_add(1),
            },
            String::new(),
            cx,
        );
        Ok(())
    }

    fn insert_column_sequence(
        &mut self,
        config: &SequenceConfig,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(tab) = self.active_tab() else {
            return Err("Open an editable text file first".into());
        };
        let doc_index = tab.doc;
        if self.docs[doc_index].is_large()
            || self.docs[doc_index].is_qem()
            || self.docs[doc_index].is_hex()
            || self.docs[doc_index].read_only
        {
            return Err("Column sequences need an editable text document".into());
        }
        let Some(editor) = tab.editor.clone() else {
            return Err("This tab has no text editor".into());
        };
        let Some(model) = self.docs[doc_index].model().cloned() else {
            return Err("This document has no text model".into());
        };
        let selections = editor.read(cx).selections();
        let (edits, count) = {
            let model = model.read(cx);
            sequence_edits(model, &selections, config)?
        };
        model
            .update(cx, |model, cx| model.edit(edits, cx))
            .map_err(|err| err.to_string())?;
        self.status = format!(
            "Inserted sequence into {count} line{}",
            if count == 1 { "" } else { "s" }
        );
        cx.notify();
        Ok(())
    }

    /// Captures the active tab's cursor/scroll for Alt+Left/Right navigation.
    fn capture_navigation(&self, cx: &Context<Self>) -> Option<NavEntry> {
        let tab = self.active_tab()?;
        let doc = self.docs.get(tab.doc)?;
        let position = if let Some(editor) = tab.editor.as_ref() {
            let editor = editor.read(cx);
            NavPosition::Text {
                selections: editor.selections(),
                scroll: editor.scroll_position(),
            }
        } else if let Some(large) = doc.large() {
            NavPosition::Large {
                line: large.top_line(self.large_row_height()),
            }
        } else if let Some(qem) = doc.qem() {
            let cursor = qem.borrow().cursor();
            NavPosition::Qem {
                line: cursor.line0(),
                column: cursor.col0(),
            }
        } else {
            NavPosition::Hex {
                offset: doc.hex()?.cursor,
            }
        };
        Some(NavEntry {
            doc_id: doc.id,
            position,
        })
    }

    fn record_navigation(&mut self, cx: &Context<Self>) {
        if self.nav_suppress {
            return;
        }
        let Some(entry) = self.capture_navigation(cx) else {
            return;
        };
        if let Some(last) = self.nav_back.last()
            && last.doc_id == entry.doc_id
            && let (
                NavPosition::Text {
                    selections: previous,
                    ..
                },
                NavPosition::Text { selections, .. },
            ) = (&last.position, &entry.position)
            && previous == selections
        {
            return;
        }
        self.nav_back.push(entry);
        if self.nav_back.len() > 50 {
            self.nav_back.remove(0);
        }
        self.nav_forward.clear();
    }

    fn navigate_history(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let entry = if forward {
            self.nav_forward.pop()
        } else {
            self.nav_back.pop()
        };
        let Some(entry) = entry else {
            self.status = if forward {
                "No forward navigation history".into()
            } else {
                "No back navigation history".into()
            };
            cx.notify();
            return;
        };
        if let Some(current) = self.capture_navigation(cx) {
            if forward {
                self.nav_back.push(current);
            } else {
                self.nav_forward.push(current);
            }
        }
        self.nav_suppress = true;
        self.apply_navigation(&entry, window, cx);
        self.nav_suppress = false;
        self.status.clear();
        cx.notify();
    }

    fn apply_navigation(&mut self, entry: &NavEntry, window: &mut Window, cx: &mut Context<Self>) {
        let Some(doc_index) = self.doc_index_by_id(entry.doc_id) else {
            return;
        };
        let Some(tab_index) = self
            .tabs
            .iter()
            .position(|tab| tab.doc == doc_index && tab.pane == self.focused_pane)
            .or_else(|| self.tabs.iter().position(|tab| tab.doc == doc_index))
        else {
            return;
        };
        self.activate_tab(tab_index, self.tabs[tab_index].pane, window, cx);
        match &entry.position {
            NavPosition::Text { selections, scroll } => {
                if let Some(editor) = self.tabs[tab_index].editor.clone() {
                    editor.update(cx, |editor, cx| {
                        editor.set_selections(selections, cx);
                        editor.set_scroll_position(*scroll, cx);
                    });
                    window.focus(&editor.focus_handle(cx), cx);
                }
            }
            NavPosition::Large { line } => {
                if let Some(large) = self.docs[doc_index].large() {
                    large.scroll_to_line(*line as u64);
                    Self::schedule_large_repaint(cx);
                }
            }
            NavPosition::Qem { line, column } => {
                if let Some(shared) = self.docs[doc_index].qem().cloned() {
                    let mut qem = shared.borrow_mut();
                    qem.set_cursor(qem_engine::QemPosition::new(*line, *column), false);
                    qem.scroll_to_line(*line);
                    drop(qem);
                    self.docs[doc_index].line_count = shared.borrow().row_count();
                }
            }
            NavPosition::Hex { offset } => {
                if let Some(hex) = self.docs[doc_index].hex_mut() {
                    hex.cursor = (*offset).min(hex.bytes.len().saturating_sub(1));
                    hex.clear_selection();
                    hex.scroll
                        .scroll_to_item(hex.cursor / 16, ScrollStrategy::Center);
                }
            }
        }
    }

    fn gutter_bookmark_subscription(
        &mut self,
        editor: &Entity<CodeEditor>,
        doc_id: u64,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(
            editor,
            move |this: &mut Self, editor: Entity<CodeEditor>, event: &CodeEditorEvent, cx| {
                if let CodeEditorEvent::GutterLineDecorationClicked(row) = event {
                    let row = *row as usize;
                    let editor_id = editor.entity_id();
                    // The editor emits this from its mouse-down handler;
                    // defer navigation so the editor is never updated
                    // reentrantly from its own event.
                    let _ = this;
                    cx.spawn(async move |this, cx| {
                        let _ = this.update(cx, |this, cx| {
                            this.gutter_bookmark_clicked(doc_id, row, editor_id, cx);
                        });
                    })
                    .detach();
                }
            },
        )
    }

    /// A click on the line-decoration strip jumps to a bookmark when that
    /// row has one; otherwise the click is left to the editor's own gutter
    /// behavior.
    fn gutter_bookmark_clicked(
        &mut self,
        doc_id: u64,
        row: usize,
        editor_id: gpui::EntityId,
        cx: &mut Context<Self>,
    ) {
        let Some(doc_index) = self.doc_index_by_id(doc_id) else {
            return;
        };
        let Some(model) = self.docs[doc_index].model().cloned() else {
            return;
        };
        if !self.bookmark_rows(doc_id, &model, cx).contains(&row) {
            return;
        }
        let Some(tab_index) = self
            .tabs
            .iter()
            .position(|tab| {
                tab.doc == doc_index
                    && tab
                        .editor
                        .as_ref()
                        .is_some_and(|editor| editor.entity_id() == editor_id)
            })
            .or_else(|| {
                self.tabs
                    .iter()
                    .position(|tab| tab.doc == doc_index && tab.editor.is_some())
            })
        else {
            return;
        };
        self.record_navigation(cx);
        let Some(editor) = self.tabs[tab_index].editor.clone() else {
            return;
        };
        editor.update(cx, |editor, cx| {
            editor.set_selections(&[Selection::collapsed(PointUtf16::new(row as u32, 0))], cx);
            editor.reveal_position_in_center(PointUtf16::new(row as u32, 0), cx);
        });
        self.status = format!("Line {}", row + 1);
        cx.notify();
    }

    fn toggle_bookmark(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else {
            self.status = "Open an editable text file first".into();
            cx.notify();
            return;
        };
        let doc_index = tab.doc;
        if self.docs[doc_index].is_large()
            || self.docs[doc_index].is_qem()
            || self.docs[doc_index].is_hex()
        {
            self.status = "Bookmarks are available in editable text documents".into();
            cx.notify();
            return;
        }
        let Some(editor) = tab.editor.clone() else {
            return;
        };
        let Some(model) = self.docs[doc_index].model().cloned() else {
            return;
        };
        let row = editor
            .read(cx)
            .selections()
            .first()
            .map(|selection| selection.head.row as usize)
            .unwrap_or(0);
        let doc_id = self.docs[doc_index].id;
        let existing = self.bookmarks.get(&doc_id).and_then(|marks| {
            marks
                .iter()
                .find(|mark| bookmark_row(&model, mark.decoration, cx) == Some(row))
                .copied()
        });
        if let Some(mark) = existing {
            model.update(cx, |model, cx| {
                model.delta_decorations(None, &[mark.decoration], Vec::new(), cx);
            });
            if let Some(marks) = self.bookmarks.get_mut(&doc_id) {
                marks.retain(|item| item.decoration != mark.decoration);
            }
            self.status = format!("Removed bookmark on line {}", row + 1);
        } else {
            let color = self.bookmark_color;
            match add_bookmark_rows(&model, &[row], color, cx) {
                Ok(ids) => {
                    self.bookmarks.entry(doc_id).or_default().extend(
                        ids.into_iter()
                            .map(|decoration| Bookmark { decoration, color }),
                    );
                    self.bookmark_color = (self.bookmark_color + 1) % BOOKMARK_COLORS;
                    self.status = format!("Bookmarked line {}", row + 1);
                }
                Err(err) => self.status = err,
            }
        }
        cx.notify();
    }

    fn goto_bookmark(&mut self, next: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let doc_index = tab.doc;
        let Some(model) = self.docs[doc_index].model().cloned() else {
            self.status = "Bookmarks are available in editable text documents".into();
            cx.notify();
            return;
        };
        let Some(editor) = tab.editor.clone() else {
            return;
        };
        let current = editor
            .read(cx)
            .selections()
            .first()
            .map(|selection| selection.head.row as usize)
            .unwrap_or(0);
        let doc_id = self.docs[doc_index].id;
        let mut rows = self.bookmark_rows(doc_id, &model, cx);
        rows.sort_unstable();
        rows.dedup();
        if rows.is_empty() {
            self.status = "No bookmarks in this document".into();
            cx.notify();
            return;
        }
        let row = if next {
            rows.iter()
                .copied()
                .find(|row| *row > current)
                .unwrap_or(rows[0])
        } else {
            rows.iter()
                .copied()
                .rev()
                .find(|row| *row < current)
                .unwrap_or(*rows.last().unwrap())
        };
        self.record_navigation(cx);
        editor.update(cx, |editor, cx| {
            editor.set_selections(&[Selection::collapsed(PointUtf16::new(row as u32, 0))], cx);
            editor.reveal_position_in_center(PointUtf16::new(row as u32, 0), cx);
        });
        window.focus(&editor.focus_handle(cx), cx);
        self.status = format!("Line {}", row + 1);
        cx.notify();
    }

    fn bookmark_rows(
        &self,
        doc_id: u64,
        model: &Entity<TextModel>,
        cx: &Context<Self>,
    ) -> Vec<usize> {
        self.bookmarks
            .get(&doc_id)
            .map(|marks| {
                marks
                    .iter()
                    .filter_map(|mark| bookmark_row(model, mark.decoration, cx))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn clear_bookmarks(&mut self, cx: &mut Context<Self>) {
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            return;
        };
        let doc_id = self.docs[doc_index].id;
        let Some(model) = self.docs[doc_index].model().cloned() else {
            self.status = "Bookmarks are available in editable text documents".into();
            cx.notify();
            return;
        };
        let ids: Vec<DecorationId> = self
            .bookmarks
            .remove(&doc_id)
            .unwrap_or_default()
            .into_iter()
            .map(|mark| mark.decoration)
            .collect();
        if !ids.is_empty() {
            model.update(cx, |model, cx| {
                model.delta_decorations(None, &ids, Vec::new(), cx);
            });
        }
        self.status = "Cleared bookmarks".into();
        cx.notify();
    }

    fn copy_marked_lines(&mut self, cut: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let doc_index = tab.doc;
        let Some(model) = self.docs[doc_index].model().cloned() else {
            self.status = "Bookmarks are available in editable text documents".into();
            cx.notify();
            return;
        };
        let doc_id = self.docs[doc_index].id;
        let mut rows = self.bookmark_rows(doc_id, &model, cx);
        rows.sort_unstable();
        rows.dedup();
        if rows.is_empty() {
            self.status = "No bookmarks in this document".into();
            cx.notify();
            return;
        }
        let text = {
            let model = model.read(cx);
            let rope = model.buffer().rope();
            rows.iter()
                .map(|row| rope.line(*row as u32))
                .collect::<Vec<_>>()
                .join("\n")
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        if cut {
            self.delete_marked_rows(&model, &rows, cx);
            self.status = format!("Cut {} marked lines", rows.len());
        } else {
            self.status = format!("Copied {} marked lines", rows.len());
        }
        let _ = window;
        cx.notify();
    }

    fn delete_marked_lines(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            return;
        };
        let Some(model) = self.docs[doc_index].model().cloned() else {
            return;
        };
        let doc_id = self.docs[doc_index].id;
        let mut rows = self.bookmark_rows(doc_id, &model, cx);
        rows.sort_unstable();
        rows.dedup();
        if rows.is_empty() {
            self.status = "No bookmarks in this document".into();
            cx.notify();
            return;
        }
        self.delete_marked_rows(&model, &rows, cx);
        self.status = format!("Deleted {} marked lines", rows.len());
        cx.notify();
    }

    fn delete_marked_rows(
        &mut self,
        model: &Entity<TextModel>,
        rows: &[usize],
        cx: &mut Context<Self>,
    ) {
        let mut edits = Vec::with_capacity(rows.len());
        {
            let model = model.read(cx);
            let line_count = model.line_count();
            for &row in rows {
                let row = row.min(line_count.saturating_sub(1) as usize);
                let start = model.offset_at(PointUtf16::new(row as u32, 0));
                let end = if (row as u32 + 1) < line_count {
                    model.offset_at(PointUtf16::new(row as u32 + 1, 0))
                } else {
                    model.offset_at(PointUtf16::new(
                        row as u32,
                        model.line_len_utf16(row as u32),
                    ))
                };
                if end > start {
                    edits.push((start..end, String::new()));
                }
            }
        }
        edits.sort_by_key(|(range, _)| range.start);
        let _ = model.update(cx, |model, cx| model.edit(edits, cx));
        self.clear_bookmarks(cx);
    }

    fn invert_marks(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let doc_index = tab.doc;
        let Some(model) = self.docs[doc_index].model().cloned() else {
            self.status = "Bookmarks are available in editable text documents".into();
            cx.notify();
            return;
        };
        let doc_id = self.docs[doc_index].id;
        let mut marked = self.bookmark_rows(doc_id, &model, cx);
        marked.sort_unstable();
        let line_count = model.read(cx).line_count() as usize;
        if line_count > MAX_INVERT_MARKS {
            self.status = format!("Invert is limited to {MAX_INVERT_MARKS} lines in this document");
            cx.notify();
            return;
        }
        let rows: Vec<usize> = (0..line_count)
            .filter(|row| marked.binary_search(row).is_err())
            .collect();
        self.clear_bookmarks(cx);
        match add_bookmark_rows(&model, &rows, self.bookmark_color, cx) {
            Ok(ids) => {
                self.bookmarks
                    .entry(doc_id)
                    .or_default()
                    .extend(ids.into_iter().map(|decoration| Bookmark {
                        decoration,
                        color: self.bookmark_color,
                    }));
                self.status = format!("Inverted marks ({} lines)", rows.len());
            }
            Err(err) => self.status = err,
        }
        cx.notify();
    }

    fn cycle_bookmark_color(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let doc_index = tab.doc;
        let Some(editor) = tab.editor.clone() else {
            return;
        };
        let Some(model) = self.docs[doc_index].model().cloned() else {
            return;
        };
        let row = editor
            .read(cx)
            .selections()
            .first()
            .map(|selection| selection.head.row as usize)
            .unwrap_or(0);
        let doc_id = self.docs[doc_index].id;
        let Some(index) = self.bookmarks.get(&doc_id).and_then(|marks| {
            marks
                .iter()
                .position(|mark| bookmark_row(&model, mark.decoration, cx) == Some(row))
        }) else {
            self.status = "No bookmark on this line".into();
            cx.notify();
            return;
        };
        let color = (self.bookmarks[&doc_id][index].color + 1) % BOOKMARK_COLORS;
        let id = self.bookmarks[&doc_id][index].decoration;
        model.update(cx, |model, cx| {
            model.change_decoration_options(id, bookmark_options(color), cx);
        });
        if let Some(marks) = self.bookmarks.get_mut(&doc_id) {
            marks[index].color = color;
        }
        self.status = "Changed bookmark color".into();
        cx.notify();
    }

    fn mark_search_results(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let doc_index = tab.doc;
        let Some(model) = self.docs[doc_index].model().cloned() else {
            self.status = "Mark All needs an editable text document".into();
            cx.notify();
            return;
        };
        let doc_id = self.docs[doc_index].id;
        let path = self.docs[doc_index].path.clone();
        let mut rows: Vec<usize> = self
            .search_rows
            .iter()
            .filter_map(|row| {
                let hit = row.hit.as_ref()?;
                let same = match &row.target {
                    SearchTarget::Doc(doc) => *doc == doc_index,
                    SearchTarget::Path(candidate) => path.as_ref() == Some(candidate),
                };
                same.then_some(hit.line)
            })
            .collect();
        rows.sort_unstable();
        rows.dedup();
        rows.truncate(MAX_MARK_RESULTS);
        if rows.is_empty() {
            self.status = "No search results in the current file".into();
            cx.notify();
            return;
        }
        let existing = self.bookmark_rows(doc_id, &model, cx);
        rows.retain(|row| !existing.contains(row));
        let count = rows.len();
        match add_bookmark_rows(&model, &rows, self.bookmark_color, cx) {
            Ok(ids) => {
                self.bookmarks
                    .entry(doc_id)
                    .or_default()
                    .extend(ids.into_iter().map(|decoration| Bookmark {
                        decoration,
                        color: self.bookmark_color,
                    }));
                self.bookmark_color = (self.bookmark_color + 1) % BOOKMARK_COLORS;
                self.status = format!("Marked {count} search result lines");
            }
            Err(err) => self.status = err,
        }
        cx.notify();
    }

    fn apply_pending_goto(
        &mut self,
        doc_index: usize,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((target, line, column)) = self.cli_goto.clone() else {
            return;
        };
        if !same_path(path, &target) {
            return;
        }
        self.cli_goto = None;
        let row = line.saturating_sub(1);
        if let Some(shared) = self.docs[doc_index].qem().cloned() {
            let mut qem = shared.borrow_mut();
            qem.set_cursor(
                qem_engine::QemPosition::new(row as usize, column as usize),
                false,
            );
            qem.scroll_to_line(row as usize);
            drop(qem);
            self.docs[doc_index].line_count = shared.borrow().row_count();
            cx.notify();
            return;
        }
        if let Some(large) = self.docs[doc_index].large() {
            large.scroll_to_line(row as u64);
            Self::schedule_large_repaint(cx);
            cx.notify();
            return;
        }
        let Some(editor) = self
            .tabs
            .iter()
            .find(|tab| tab.doc == doc_index)
            .and_then(|tab| tab.editor.clone())
        else {
            self.cli_goto = Some((target, line, column));
            return;
        };
        let Some(model) = self.docs[doc_index].model() else {
            return;
        };
        let (row, column) = {
            let model = model.read(cx);
            let row = row.min(model.line_count().saturating_sub(1));
            (row, column.min(model.line_len_utf16(row)))
        };
        editor.update(cx, |editor, cx| {
            editor.set_selections(&[Selection::collapsed(PointUtf16::new(row, column))], cx);
            editor.reveal_position_in_center(PointUtf16::new(row, column), cx);
        });
        window.focus(&editor.focus_handle(cx), cx);
        self.status = format!("Line {}, Col {}", row + 1, column + 1);
        cx.notify();
    }

    fn expand_folder(&mut self, dir: PathBuf, _cx: &mut Context<Self>) {
        self.open_folders.insert(dir);
    }

    fn refresh_workspace(&mut self, cx: &mut Context<Self>) {
        if let Some(tree) = self.workspace_tree.as_mut() {
            tree.refresh();
        }
        cx.notify();
    }

    fn watch_workspace(&mut self, cx: &mut Context<Self>) {
        self.workspace_watcher = None;
        let Some(root) = self.workspace.clone() else {
            return;
        };
        let (tx, rx) = async_channel::bounded(8);
        let Ok(mut watcher) =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if event.is_ok() {
                    let _ = tx.try_send(());
                }
            })
        else {
            return;
        };
        if watcher.watch(&root, RecursiveMode::Recursive).is_err() {
            return;
        }
        self.workspace_watcher = Some(watcher);
        cx.spawn(async move |this, cx| {
            while rx.recv().await.is_ok() {
                cx.background_executor()
                    .timer(Duration::from_millis(180))
                    .await;
                while rx.try_recv().is_ok() {}
                let _ = this.update(cx, |this, cx| {
                    if let Some(tree) = this.workspace_tree.as_mut() {
                        tree.refresh();
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn close_workspace(&mut self, cx: &mut Context<Self>) {
        self.workspace = None;
        self.workspace_tree = None;
        self.workspace_watcher = None;
        self.open_folders.clear();
        self.sidebar_tab = SidebarTab::OpenFiles;
        self.status = "Workspace closed".into();
        self.save_session(cx);
        cx.notify();
    }

    fn reveal_active_in_workspace(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.workspace.clone() else {
            self.status = "Open a folder first".into();
            cx.notify();
            return;
        };
        let Some(path) = self.active_doc().and_then(|doc| doc.path.clone()) else {
            return;
        };
        if !path.starts_with(&root) {
            self.status = "The active file is outside the workspace".into();
            cx.notify();
            return;
        }
        let mut parent = path.parent();
        while let Some(dir) = parent {
            if dir == root {
                break;
            }
            self.open_folders.insert(dir.to_path_buf());
            parent = dir.parent();
        }
        self.sidebar_open = true;
        self.sidebar_tab = SidebarTab::Workspace;
        self.settings.sidebar_open = true;
        self.persist.settings(&self.settings);
        self.save_session(cx);
        cx.notify();
    }

    fn toggle_tree_selection(&mut self, path: &Path, cx: &mut Context<Self>) {
        if !self.tree_selection.remove(path) {
            self.tree_selection.insert(path.to_path_buf());
        }
        self.tree_anchor = Some(path.to_path_buf());
        cx.notify();
    }

    fn select_tree_range(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(anchor) = self.tree_anchor.clone() else {
            self.tree_selection.clear();
            self.tree_selection.insert(path.to_path_buf());
            return;
        };
        let Some(start) = self.tree_visible.iter().position(|item| item == &anchor) else {
            self.tree_selection.clear();
            self.tree_selection.insert(path.to_path_buf());
            return;
        };
        let Some(end) = self.tree_visible.iter().position(|item| item == path) else {
            return;
        };
        let (low, high) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        self.tree_selection = self.tree_visible[low..=high].iter().cloned().collect();
        cx.notify();
    }

    fn select_tree_path_for_menu(&mut self, path: &Path, cx: &mut Context<Self>) {
        if !self.tree_selection.contains(path) {
            self.tree_selection.clear();
            self.tree_selection.insert(path.to_path_buf());
            self.tree_anchor = Some(path.to_path_buf());
            cx.notify();
        }
    }

    fn tree_operation_paths(&self, target: &Path) -> Vec<PathBuf> {
        if self.tree_selection.contains(target) {
            self.tree_selection.iter().cloned().collect()
        } else {
            vec![target.to_path_buf()]
        }
    }

    fn move_paths(&mut self, paths: Vec<PathBuf>, to_dir: PathBuf, cx: &mut Context<Self>) {
        let selected: HashSet<PathBuf> = paths.iter().cloned().collect();
        let mut moved = 0usize;
        let mut failed = 0usize;
        for from in paths {
            // Moving a selected folder already moves everything below it.
            if selected
                .iter()
                .any(|other| other != &from && other.is_dir() && from.starts_with(other))
            {
                continue;
            }
            let Some(name) = from.file_name() else {
                failed += 1;
                continue;
            };
            if from == to_dir || from.parent() == Some(to_dir.as_path()) {
                continue;
            }
            if from.is_dir() && to_dir.starts_with(&from) {
                failed += 1;
                continue;
            }
            let target = to_dir.join(name);
            if target.exists() {
                failed += 1;
                continue;
            }
            match std::fs::rename(&from, &target) {
                Ok(()) => {
                    self.rebase_open_documents(&from, &target, cx);
                    moved += 1;
                }
                Err(_) => failed += 1,
            }
        }
        if let Some(tree) = self.workspace_tree.as_mut() {
            tree.refresh();
        }
        self.open_folders.insert(to_dir.clone());
        self.tree_selection.clear();
        self.tree_anchor = None;
        self.status = if failed == 0 {
            format!("Moved {moved} item{}", if moved == 1 { "" } else { "s" })
        } else {
            format!("Moved {moved}, {failed} failed")
        };
        self.save_session(cx);
        cx.notify();
    }

    fn delete_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        let description = if paths.len() == 1 {
            format!("{}\nMove this item to the trash?", paths[0].display())
        } else {
            format!("Move {} selected items to the trash?", paths.len())
        };
        let answer = rfd::MessageDialog::new()
            .set_title("Move to Trash?")
            .set_description(description)
            .set_buttons(rfd::MessageButtons::YesNo)
            .set_level(rfd::MessageLevel::Warning)
            .show();
        if !matches!(answer, rfd::MessageDialogResult::Yes) {
            return;
        }
        let mut deleted = Vec::new();
        let mut failed = 0usize;
        for path in paths {
            match trash::delete(&path) {
                Ok(()) => deleted.push(path),
                Err(_) => failed += 1,
            }
        }
        for path in &deleted {
            self.close_tabs_within(path, cx);
        }
        self.tree_selection.clear();
        self.tree_anchor = None;
        self.status = if failed == 0 {
            format!(
                "Moved {} item{} to trash",
                deleted.len(),
                if deleted.len() == 1 { "" } else { "s" }
            )
        } else {
            format!("Moved {} to trash, {failed} failed", deleted.len())
        };
        if let Some(tree) = self.workspace_tree.as_mut() {
            tree.refresh();
        }
        self.save_session(cx);
        cx.notify();
    }

    fn begin_inline_rename(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let Some(name) = path.file_name() else {
            return;
        };
        self.inline_rename = Some(InlineRename::new(
            path.clone(),
            name.to_string_lossy().into_owned(),
        ));
        self.tree_selection.clear();
        self.tree_selection.insert(path);
        self.context_menu = None;
        cx.notify();
    }

    fn commit_inline_rename(&mut self, cx: &mut Context<Self>) {
        let Some(form) = self.inline_rename.take() else {
            return;
        };
        let name = form.value.trim();
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
        {
            self.inline_rename = Some(form);
            self.status = "Enter a name without a path separator".into();
            cx.notify();
            return;
        }
        let new = form
            .path
            .parent()
            .map(|parent| parent.join(name))
            .unwrap_or_else(|| PathBuf::from(name));
        if new == form.path {
            cx.notify();
            return;
        }
        if new.exists() {
            self.inline_rename = Some(form);
            self.status = "A file or folder with that name already exists".into();
            cx.notify();
            return;
        }
        match std::fs::rename(&form.path, &new) {
            Ok(()) => {
                self.rebase_open_documents(&form.path, &new, cx);
                self.tree_selection.clear();
                self.tree_selection.insert(new.clone());
                self.tree_anchor = Some(new);
                self.status = "Renamed".into();
                if let Some(tree) = self.workspace_tree.as_mut() {
                    tree.refresh();
                }
                self.save_session(cx);
            }
            Err(err) => {
                self.status = err.to_string();
            }
        }
        cx.notify();
    }

    fn tree_rename_key(&mut self, key: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        let Some(form) = self.inline_rename.as_mut() else {
            return false;
        };
        match key.key.as_str() {
            "escape" => {
                self.inline_rename = None;
                cx.notify();
                return true;
            }
            "enter" => {
                self.commit_inline_rename(cx);
                return true;
            }
            "left" => {
                form.move_cursor(false);
                cx.notify();
                return true;
            }
            "right" => {
                form.move_cursor(true);
                cx.notify();
                return true;
            }
            "home" => {
                form.cursor = 0;
                cx.notify();
                return true;
            }
            "end" => {
                form.cursor = form.value.len();
                cx.notify();
                return true;
            }
            "backspace" => {
                form.backspace();
                cx.notify();
                return true;
            }
            "delete" => {
                form.delete();
                cx.notify();
                return true;
            }
            _ => {}
        }
        if key.modifiers.control || key.modifiers.alt || key.modifiers.platform {
            return true;
        }
        if let Some(text) = &key.key_char
            && !text.chars().any(|ch| ch.is_control())
        {
            form.insert(text);
            cx.notify();
        }
        true
    }

    fn reveal_path(&mut self, path: &Path, cx: &mut Context<Self>) {
        let dir = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        match open::that(dir) {
            Ok(()) => self.status = format!("Opened {}", dir.display()),
            Err(err) => self.status = err.to_string(),
        }
        cx.notify();
    }

    fn rebase_open_documents(&mut self, old: &Path, new: &Path, cx: &mut Context<Self>) {
        for doc in &mut self.docs {
            let Some(path) = doc.path.as_ref() else {
                continue;
            };
            let Ok(rel) = path.strip_prefix(old) else {
                continue;
            };
            doc.path = Some(new.join(rel));
        }
        self.save_session(cx);
    }

    fn close_tabs_within(&mut self, path: &Path, cx: &mut Context<Self>) {
        let mut indices = Vec::new();
        for (tab_index, tab) in self.tabs.iter().enumerate() {
            if let Some(doc_path) = &self.docs[tab.doc].path
                && (doc_path == path || doc_path.starts_with(path))
            {
                indices.push(tab_index);
            }
        }
        for index in indices.into_iter().rev() {
            self.remove_tab_at(index);
        }
        self.drop_unused_docs();
        self.secondary = None;
        self.clamp_secondary();
        self.save_session(cx);
    }

    fn open_preview_link(&mut self, link: &str, window: &mut Window, cx: &mut Context<Self>) {
        tracing::debug!(link, "preview link clicked");
        if let Some(fragment) = link.strip_prefix('#') {
            let fragment = urlencoding::decode(fragment)
                .map(|decoded| decoded.into_owned())
                .unwrap_or_else(|_| fragment.to_string());
            let fragment = fragment.to_ascii_lowercase();
            let anchor = self.focused_index().and_then(|index| {
                let tab = self.tabs.get(index)?;
                let outline = &tab.outline;
                let outline_index = outline_index(outline, &fragment)?;
                tab.outline_anchors.get(outline_index).cloned()
            });
            tracing::debug!(fragment, found = anchor.is_some(), "preview anchor");
            if let Some(anchor) = anchor {
                anchor.scroll_to(window, cx);
            }
            return;
        }
        if link.starts_with("http://")
            || link.starts_with("https://")
            || link.starts_with("mailto:")
        {
            if let Err(err) = open::that(link) {
                self.status = err.to_string();
                cx.notify();
            }
            return;
        }
        let decoded = urlencoding::decode(link)
            .map(|decoded| decoded.into_owned())
            .unwrap_or_else(|_| link.to_string());
        let decoded = decoded.strip_prefix("file://").unwrap_or(&decoded);
        let path = PathBuf::from(decoded);
        let path = if path.is_absolute() {
            path
        } else if let Some(doc) = self.active_doc() {
            doc.path
                .as_ref()
                .and_then(|path| path.parent().map(|parent| parent.join(path)))
                .unwrap_or(path)
        } else {
            path
        };
        if path.exists() {
            self.open_any(path, window, cx);
        }
    }

    /// Renders only the rows the viewport asks for. The text stays in the
    /// mmap; each visible row is decoded and clipped on the UI thread.
    fn large_file_view(
        &mut self,
        tab_index: usize,
        t: &zpad_theme::Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(tab) = self.tabs.get(tab_index) else {
            return div().into_any_element();
        };
        let doc_index = tab.doc;
        let Some(large) = self.docs[doc_index].large() else {
            return div().into_any_element();
        };
        let source = large.source.clone();
        let scroll = large.scroll.clone();
        let focus = large.focus.clone();
        let indexing = large.indexing;
        let index_error = large.index_error.clone();
        let highlight = tab.large_search_line;
        let selection = large.selection;
        let horizontal_offset = large.horizontal_offset;
        let find_open = self.large_find_open && self.pane_active(tab.pane) == Some(tab_index);
        let find_query = self.large_find_query.clone();
        let find_hits = self.large_find_hits.len();
        let find_sel = self.large_find_sel;
        let find_busy = self.large_find_busy;
        let find_case = self.large_find_case;
        let find_word = self.large_find_word;
        let find_regex = self.large_find_regex;
        let row_height = self.large_row_height();
        let top_line = large.top_line(row_height) + 1;
        let font_family = editor_font_family(&self.settings);
        let font_size = self.settings.font_size;
        let font_weight = editor_font_weight(&self.settings);
        let text_color = t.text;
        let muted = t.muted;
        let hover = t.surface_hover;
        let background = t.background;
        let border = t.border;
        let known_lines = source.known_line_count();
        let rows = source.row_count();
        let digits = known_lines.unwrap_or(rows as u64).to_string().len().max(3);
        let gutter_width = digits as f32 * font_size * 0.64 + 22.0;
        let header = format!(
            "Large file · read-only · {} · {} · Ln {}{}",
            format_bytes(source.size()),
            known_lines
                .map(|count| format!("{count} lines"))
                .unwrap_or_else(|| "indexing…".into()),
            top_line,
            if indexing {
                " · building line index"
            } else {
                ""
            }
        );
        let mut outer = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .bg(rgba(background))
            .child(
                div()
                    .h(px(24.))
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .bg(rgba(t.surface))
                    .border_b(px(1.))
                    .border_color(rgba(border))
                    .text_size(px(11.))
                    .text_color(rgba(muted))
                    .child(header),
            );
        if find_open {
            let count = if find_busy {
                "…".to_string()
            } else if find_hits == 0 {
                "0/0".to_string()
            } else {
                format!("{}/{}", (find_sel + 1).min(find_hits), find_hits)
            };
            outer = outer.child(
                div()
                    .h(px(30.))
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .bg(rgba(t.surface_hover))
                    .border_b(px(1.))
                    .border_color(rgba(border))
                    .text_size(px(11.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .h(px(22.))
                            .px(px(7.))
                            .flex()
                            .items_center()
                            .rounded(px(4.))
                            .bg(rgba(border))
                            .text_color(rgba(if find_query.is_empty() { muted } else { t.text }))
                            .child(if find_query.is_empty() {
                                "Find in file…".to_string()
                            } else {
                                find_query.clone()
                            }),
                    )
                    .child(div().text_color(rgba(muted)).child(count))
                    .child(
                        div()
                            .id("large-find-case")
                            .px(px(5.))
                            .py(px(2.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .text_size(px(10.))
                            .when(find_case, |el| {
                                el.bg(rgba(t.accent)).text_color(gpui::white())
                            })
                            .when(!find_case, |el| el.bg(rgba(border)))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.toggle_large_find_option(0, cx)),
                            )
                            .child("Aa"),
                    )
                    .child(
                        div()
                            .id("large-find-word")
                            .px(px(5.))
                            .py(px(2.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .text_size(px(10.))
                            .when(find_word, |el| {
                                el.bg(rgba(t.accent)).text_color(gpui::white())
                            })
                            .when(!find_word, |el| el.bg(rgba(border)))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.toggle_large_find_option(1, cx)),
                            )
                            .child("W"),
                    )
                    .child(
                        div()
                            .id("large-find-regex")
                            .px(px(5.))
                            .py(px(2.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .text_size(px(10.))
                            .when(find_regex, |el| {
                                el.bg(rgba(t.accent)).text_color(gpui::white())
                            })
                            .when(!find_regex, |el| el.bg(rgba(border)))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.toggle_large_find_option(2, cx)),
                            )
                            .child(".*"),
                    )
                    .child(
                        div()
                            .id("large-find-prev")
                            .px(px(7.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(move |style| style.bg(rgba(hover)))
                            .on_click(cx.listener(|this, _, _, cx| this.large_find_step(false, cx)))
                            .child("↑"),
                    )
                    .child(
                        div()
                            .id("large-find-next")
                            .px(px(7.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(move |style| style.bg(rgba(hover)))
                            .on_click(cx.listener(|this, _, _, cx| this.large_find_step(true, cx)))
                            .child("↓"),
                    )
                    .child(
                        div()
                            .id("large-find-close")
                            .px(px(7.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(move |style| style.bg(rgba(hover)))
                            .on_click(cx.listener(|this, _, _, cx| this.close_large_find(cx)))
                            .child("×"),
                    ),
            );
        }
        if let Some(error) = index_error {
            return outer
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .px(px(24.))
                        .text_size(px(12.))
                        .text_color(rgba(muted))
                        .child(error),
                )
                .into_any_element();
        }
        if rows == 0 {
            return outer
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.))
                        .text_color(rgba(muted))
                        .child("Empty file"),
                )
                .into_any_element();
        }
        let list = uniform_list(format!("large-lines-{doc_index}"), rows, {
            let source = source.clone();
            let font_family = font_family.clone();
            let view = cx.entity().downgrade();
            move |range, _window, _cx| {
                let lines = source.lines(range.start as u64, range.len());
                let mut items = Vec::with_capacity(lines.len());
                for (offset, clipped) in lines.into_iter().enumerate() {
                    let line = range.start + offset;
                    let selected = selection
                        .is_some_and(|(first, last)| line as u64 >= first && line as u64 <= last);
                    let view = view.clone();
                    let row = div()
                        .id(("large-row", line))
                        .h(px(row_height))
                        .flex()
                        .items_center()
                        .when(highlight == Some(line as u64) || selected, |row| {
                            row.bg(rgba(hover))
                        })
                        .on_click(move |event: &ClickEvent, _window, cx| {
                            let extend = event.modifiers().shift;
                            let _ = view.update(cx, |this, cx| {
                                this.large_select_line(doc_index, line as u64, extend, cx);
                            });
                        })
                        .child(
                            div()
                                .w(px(gutter_width))
                                .flex_shrink_0()
                                .pr(px(12.))
                                .text_right()
                                .font_family(font_family.clone())
                                .font_weight(font_weight)
                                .text_size(px(font_size))
                                .text_color(rgba(muted))
                                .child(format!("{}", line + 1)),
                        )
                        .child(
                            div().flex_1().min_w(px(0.)).overflow_hidden().child(
                                div()
                                    .ml(px(-horizontal_offset))
                                    .whitespace_nowrap()
                                    .font_family(font_family.clone())
                                    .font_weight(font_weight)
                                    .text_size(px(font_size))
                                    .text_color(rgba(text_color))
                                    .child(clipped),
                            ),
                        );
                    items.push(row);
                }
                items
            }
        })
        .flex_1()
        .min_h(px(0.))
        .track_scroll(&scroll)
        .track_focus(&focus)
        .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
            if this.large_file_key(event, cx) {
                cx.stop_propagation();
            }
        }));
        outer.child(list).into_any_element()
    }

    fn qem_view(
        &mut self,
        tab_index: usize,
        t: &zpad_theme::Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(tab) = self.tabs.get(tab_index) else {
            return div().into_any_element();
        };
        let doc_index = tab.doc;
        let Some(shared) = self.docs[doc_index].qem().cloned() else {
            return div().into_any_element();
        };
        let row_height = self.large_row_height();
        let font_family = editor_font_family(&self.settings);
        let font_size = self.settings.font_size;
        let font_weight = editor_font_weight(&self.settings);
        let text_color = t.text;
        let muted = t.muted;
        let hover = t.surface_hover;
        let background = t.background;
        let border = t.border;
        let accent = t.accent;
        let active_line = t.active_line;
        let (rows, cursor, anchor, horizontal, dirty, indexing, encoding, file_len, top_line) = {
            let qem = shared.borrow();
            (
                qem.row_count(),
                qem.cursor(),
                qem.anchor(),
                qem.horizontal_cols,
                qem.is_dirty(),
                qem.is_indexing(),
                qem.encoding_label(),
                qem.file_len(),
                qem.top_line(row_height),
            )
        };
        let scroll = shared.borrow().scroll.clone();
        let focus = shared.borrow().focus.clone();
        let digits = rows.to_string().len().max(3);
        let gutter_width = digits as f32 * font_size * 0.64 + 22.0;
        let selection_start = anchor.line0().min(cursor.line0());
        let selection_end = anchor.line0().max(cursor.line0());
        let header = format!(
            "Qem huge file · editable{} · {} · {} lines · {} · Ln {}{}",
            if dirty { " · unsaved" } else { "" },
            format_bytes(file_len as u64),
            rows,
            encoding,
            top_line + 1,
            if indexing { " · indexing…" } else { "" }
        );
        let mut outer = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .bg(rgba(background))
            .child(
                div()
                    .h(px(24.))
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .bg(rgba(t.surface))
                    .border_b(px(1.))
                    .border_color(rgba(border))
                    .text_size(px(11.))
                    .text_color(rgba(muted))
                    .child(header),
            );
        if rows == 0 {
            return outer
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.))
                        .text_color(rgba(muted))
                        .child("Empty file"),
                )
                .into_any_element();
        }
        let view = cx.entity().downgrade();
        let list = uniform_list(format!("qem-lines-{doc_index}"), rows, {
            let shared = shared.clone();
            let view = view.clone();
            let font_family = font_family.clone();
            move |range, _window, _cx| {
                let lines = {
                    let qem = shared.borrow();
                    qem.viewport_lines(range.start, range.len())
                };
                let mut items = Vec::with_capacity(lines.len());
                for (offset, text) in lines.into_iter().enumerate() {
                    let line = range.start + offset;
                    let selected = selection_start <= line
                        && line <= selection_end
                        && selection_start != selection_end;
                    let view_for_click = view.clone();
                    let mut text_row = div().flex().items_center().min_w(px(0.)).overflow_hidden();
                    if line == cursor.line0() && cursor.col0() >= horizontal {
                        let relative = cursor.col0() - horizontal;
                        let chars: Vec<char> = text.chars().collect();
                        let split = relative.min(chars.len());
                        let before: String = chars[..split].iter().collect();
                        let after: String = chars[split..].iter().collect();
                        text_row = text_row
                            .child(before)
                            .child(div().w(px(1.5)).h(px(row_height)).bg(rgba(accent)))
                            .child(after);
                    } else {
                        text_row = text_row.child(text);
                    }
                    let row = div()
                        .id(("qem-row", line))
                        .h(px(row_height))
                        .flex()
                        .items_center()
                        .when(selected, |row| row.bg(rgba(hover)))
                        .when(line == cursor.line0(), |row| row.bg(rgba(active_line)))
                        .on_click(move |event: &ClickEvent, window, cx| {
                            let extend = event.modifiers().shift;
                            let _ = view_for_click.update(cx, |this, cx| {
                                this.qem_click_line(doc_index, line, extend, window, cx);
                            });
                        })
                        .child(
                            div()
                                .w(px(gutter_width))
                                .flex_shrink_0()
                                .pr(px(12.))
                                .text_right()
                                .font_family(font_family.clone())
                                .font_weight(font_weight)
                                .text_size(px(font_size))
                                .text_color(rgba(muted))
                                .child(format!("{}", line + 1)),
                        )
                        .child(
                            div()
                                .w(px(2.))
                                .h_full()
                                .flex_shrink_0()
                                .when(line == cursor.line0(), |el| el.bg(rgba(accent))),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .font_family(font_family.clone())
                                .font_weight(font_weight)
                                .text_size(px(font_size))
                                .text_color(rgba(text_color))
                                .child(text_row),
                        );
                    items.push(row);
                }
                items
            }
        })
        .flex_1()
        .min_h(px(0.))
        .track_scroll(&scroll)
        .track_focus(&focus)
        .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
            if this.qem_key(doc_index, event, window, cx) {
                cx.stop_propagation();
            }
        }));
        outer = outer.child(list);
        outer.into_any_element()
    }

    fn qem_click_line(
        &mut self,
        doc_index: usize,
        line: usize,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(shared) = self
            .docs
            .get(doc_index)
            .and_then(DocumentState::qem)
            .cloned()
        else {
            return;
        };
        {
            let mut qem = shared.borrow_mut();
            qem.set_cursor(qem_engine::QemPosition::new(line, 0), extend);
        }
        window.focus(&shared.borrow().focus.clone(), cx);
        self.docs[doc_index].line_count = shared.borrow().row_count();
        cx.notify();
    }

    fn qem_key(
        &mut self,
        doc_index: usize,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(shared) = self
            .docs
            .get(doc_index)
            .and_then(DocumentState::qem)
            .cloned()
        else {
            return false;
        };
        let key = &event.keystroke;
        let modifiers = key.modifiers;
        let primary = if cfg!(target_os = "macos") {
            modifiers.platform
        } else {
            modifiers.control
        };
        if primary {
            match key.key.as_str() {
                "f" => {
                    self.search_scope = SearchScope::CurrentFile;
                    self.open_search_panel(cx);
                    return true;
                }
                "c" => {
                    if let Some(text) = shared.borrow().selected_text() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        self.status = "Copied from Qem huge file".into();
                    }
                    cx.notify();
                    return true;
                }
                "x" => {
                    let text = shared.borrow_mut().cut_selection().unwrap_or_default();
                    if let Some(text) = text {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        self.docs[doc_index].line_count = shared.borrow().row_count();
                        self.status = "Cut from Qem huge file".into();
                    }
                    cx.notify();
                    return true;
                }
                "v" => {
                    let text = cx
                        .read_from_clipboard()
                        .and_then(|item| {
                            item.entries.iter().find_map(|entry| match entry {
                                gpui::ClipboardEntry::String(text) => Some(text.text().to_string()),
                                _ => None,
                            })
                        })
                        .unwrap_or_default();
                    if !text.is_empty() {
                        if let Err(err) = shared.borrow_mut().insert(&text) {
                            self.status = err;
                        } else {
                            self.docs[doc_index].line_count = shared.borrow().row_count();
                            self.status = "Pasted into Qem huge file".into();
                        }
                    }
                    cx.notify();
                    return true;
                }
                "s" => {
                    self.save_qem_document(doc_index, None, window, cx);
                    return true;
                }
                "z" if modifiers.shift => {
                    if let Err(err) = shared.borrow_mut().redo() {
                        self.status = err;
                    } else {
                        self.docs[doc_index].line_count = shared.borrow().row_count();
                    }
                    cx.notify();
                    return true;
                }
                "z" => {
                    if let Err(err) = shared.borrow_mut().undo() {
                        self.status = err;
                    } else {
                        self.docs[doc_index].line_count = shared.borrow().row_count();
                    }
                    cx.notify();
                    return true;
                }
                "y" => {
                    if let Err(err) = shared.borrow_mut().redo() {
                        self.status = err;
                    } else {
                        self.docs[doc_index].line_count = shared.borrow().row_count();
                    }
                    cx.notify();
                    return true;
                }
                "a" => {
                    let mut qem = shared.borrow_mut();
                    qem.set_cursor(qem_engine::QemPosition::new(0, 0), false);
                    let last = qem.row_count().saturating_sub(1);
                    let last_col = qem.line_len(last);
                    qem.set_cursor(qem_engine::QemPosition::new(last, last_col), true);
                    drop(qem);
                    cx.notify();
                    return true;
                }
                _ => {}
            }
        }
        if key.key == "f3" {
            let query = shared.borrow().find_query.clone();
            let forward = !modifiers.shift;
            if shared.borrow_mut().find(&query, forward) {
                self.status = "Qem match".into();
            } else if query.is_empty() {
                self.status = "No Qem find query".into();
            } else {
                self.status = "No more matches".into();
            }
            cx.notify();
            return true;
        }
        let extend = modifiers.shift;
        let movement = match key.key.as_str() {
            "left" => Some(CursorMove::Left),
            "right" => Some(CursorMove::Right),
            "up" => Some(CursorMove::Up),
            "down" => Some(CursorMove::Down),
            "pageup" => Some(CursorMove::PageUp),
            "pagedown" => Some(CursorMove::PageDown),
            "home" => Some(CursorMove::Home),
            "end" => Some(CursorMove::End),
            _ => None,
        };
        if let Some(movement) = movement {
            shared.borrow_mut().move_cursor(movement, 30, extend);
            self.docs[doc_index].line_count = shared.borrow().row_count();
            cx.notify();
            return true;
        }
        let result = match key.key.as_str() {
            "backspace" => shared.borrow_mut().backspace(),
            "delete" => shared.borrow_mut().delete_forward(),
            "enter" => shared.borrow_mut().insert("\n"),
            "tab" => shared
                .borrow_mut()
                .insert(if self.settings.use_tabs { "\t" } else { "    " }),
            _ => {
                if modifiers.control || modifiers.alt || modifiers.platform {
                    return false;
                }
                if let Some(text) = &key.key_char
                    && !text.chars().any(|ch| ch.is_control())
                {
                    shared.borrow_mut().insert(text)
                } else {
                    return false;
                }
            }
        };
        if let Err(err) = result {
            self.status = err;
        } else {
            self.docs[doc_index].line_count = shared.borrow().row_count();
            self.status = "Qem huge file edited".into();
        }
        cx.notify();
        true
    }

    fn save_qem_document(
        &mut self,
        doc_index: usize,
        path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(shared) = self
            .docs
            .get(doc_index)
            .and_then(DocumentState::qem)
            .cloned()
        else {
            return;
        };
        let path = match path {
            Some(path) => path,
            None => match self.docs[doc_index].path.clone() {
                Some(path) => path,
                None => {
                    let Some(picked) = rfd::FileDialog::new().save_file() else {
                        return;
                    };
                    picked
                }
            },
        };
        let result = {
            let mut qem = shared.borrow_mut();
            if qem.path() == path {
                qem.save()
            } else {
                qem.save_as(path.clone())
            }
        };
        match result {
            Ok(()) => {
                let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
                let modified = std::fs::metadata(&path)
                    .and_then(|meta| meta.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                self.docs[doc_index].path = Some(path.clone());
                self.docs[doc_index].size = size;
                self.docs[doc_index].modified = modified;
                self.docs[doc_index].line_count = shared.borrow().row_count();
                self.settings.record_recent(&path);
                self.persist.settings(&self.settings);
                self.status = format!("Saved {}", path.display());
                self.save_session(cx);
            }
            Err(err) => self.status = err,
        }
        window.focus(&shared.borrow().focus.clone(), cx);
        cx.notify();
    }

    fn hex_view(
        &mut self,
        tab_index: usize,
        t: &zpad_theme::Theme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(tab) = self.tabs.get(tab_index) else {
            return div().into_any_element();
        };
        let doc_index = tab.doc;
        let Some(hex) = self.docs[doc_index].hex() else {
            return div().into_any_element();
        };
        let bytes = hex.bytes.clone();
        let cursor = hex.cursor;
        let pending_nibble = hex.pending_nibble;
        let search_hits = hex.search_hits.clone();
        let search_sel = hex.search_sel;
        let scroll = hex.scroll.clone();
        let focus = hex.focus.clone();
        let size = hex.size;
        let dirty = hex.dirty;
        let encoding = hex.encoding;
        let endian = hex.endian;
        let panel = hex.panel;
        let selection = hex.selection();
        let analysis = hex.analysis.clone();
        let analysis_busy = hex.analysis_busy;
        let font_family = editor_font_family(&self.settings);
        let font_size = self.settings.font_size.max(11.0);
        let row_height = (font_size * 1.45).max(16.0);
        let byte_width = font_size * 1.55;
        let ascii_width = (font_size * 0.95).max(10.0);
        let text_color = t.text;
        let muted = t.muted;
        let accent = t.accent;
        let hover = t.surface_hover;
        let border = t.border;
        let warning = t.warning;
        let selection_color = t.selection;
        let rows = bytes.len().div_ceil(16);
        let selection_label = selection
            .map(|(start, end)| format!(" · sel {:#X}–{:#X} ({} B)", start, end, end - start + 1))
            .unwrap_or_default();
        let header = format!(
            "Hex · {} bytes{}{} · {} · double-click a byte to edit{}",
            size,
            if dirty { " · unsaved" } else { "" },
            if search_hits.is_empty() {
                String::new()
            } else {
                format!(
                    " · match {}/{}",
                    (search_sel + 1).min(search_hits.len()),
                    search_hits.len()
                )
            },
            encoding.label(),
            selection_label
        );
        let mut controls = div()
            .h(px(26.))
            .px(px(8.))
            .flex()
            .items_center()
            .gap(px(4.))
            .bg(rgba(t.surface))
            .border_b(px(1.))
            .border_color(rgba(border))
            .child(
                hex_control_button(
                    "hex-inspector",
                    "Inspector",
                    panel == HexPanel::Inspector,
                    t.surface,
                    t.surface_hover,
                    t.border,
                    t.text,
                    t.accent,
                    t.selection,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_hex_panel(doc_index, HexPanel::Inspector, cx);
                })),
            )
            .child(
                hex_control_button(
                    "hex-analysis",
                    "Analyze",
                    panel == HexPanel::Analysis,
                    t.surface,
                    t.surface_hover,
                    t.border,
                    t.text,
                    t.accent,
                    t.selection,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_hex_panel(doc_index, HexPanel::Analysis, cx);
                })),
            );
        if selection.is_some() {
            controls = controls
                .child(
                    hex_control_button(
                        "hex-copy",
                        "Copy",
                        false,
                        t.surface,
                        t.surface_hover,
                        t.border,
                        t.text,
                        t.accent,
                        t.selection,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.hex_copy_selection(doc_index, false, cx);
                    })),
                )
                .child(
                    hex_control_button(
                        "hex-save-selection",
                        "Save sel.",
                        false,
                        t.surface,
                        t.surface_hover,
                        t.border,
                        t.text,
                        t.accent,
                        t.selection,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.hex_save_selection(doc_index, cx);
                    })),
                );
        }
        controls = controls
            .child(div().flex_1())
            .child(
                hex_control_button(
                    "hex-encoding",
                    format!("Encoding: {}", encoding.label()),
                    false,
                    t.surface,
                    t.surface_hover,
                    t.border,
                    t.text,
                    t.accent,
                    t.selection,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.show_encoding_menu = false;
                    this.show_hex_encoding_menu = !this.show_hex_encoding_menu;
                    cx.notify();
                })),
            )
            .child(
                hex_control_button(
                    "hex-endian",
                    format!("Endian: {}", endian.label()),
                    false,
                    t.surface,
                    t.surface_hover,
                    t.border,
                    t.text,
                    t.accent,
                    t.selection,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_hex_endian(doc_index, cx);
                })),
            );
        let outer = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .bg(rgba(t.background))
            .child(
                div()
                    .h(px(24.))
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .bg(rgba(t.surface))
                    .border_b(px(1.))
                    .border_color(rgba(border))
                    .text_size(px(11.))
                    .text_color(rgba(muted))
                    .child(header),
            )
            .child(controls);
        if rows == 0 {
            return outer
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.))
                        .text_color(rgba(muted))
                        .child("Empty file"),
                )
                .into_any_element();
        }
        let list = uniform_list(format!("hex-rows-{doc_index}"), rows, {
            let bytes = bytes.clone();
            let view = cx.entity().downgrade();
            let font_family = font_family.clone();
            move |range, _window, _cx| {
                let mut items = Vec::with_capacity(range.len());
                for row in range {
                    let start = row * 16;
                    let end = (start + 16).min(bytes.len());
                    let mut cells = div().flex().items_center().gap(px(2.));
                    for index in 0..16 {
                        let offset = start + index;
                        if offset < end {
                            let value = bytes[offset];
                            let label = if offset == cursor {
                                match pending_nibble {
                                    Some(high) => format!("{high:X}_"),
                                    None => format!("{value:02X}"),
                                }
                            } else {
                                format!("{value:02X}")
                            };
                            let selected = selection
                                .is_some_and(|(first, last)| offset >= first && offset <= last);
                            let view = view.clone();
                            let view_down = view.clone();
                            let view_drag = view.clone();
                            cells = cells.child(
                                div()
                                    .id(("hex-byte", offset))
                                    .w(px(byte_width))
                                    .h(px(row_height))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(2.))
                                    .cursor_pointer()
                                    .when(selected && offset != cursor, |el| {
                                        el.bg(rgba(selection_color))
                                    })
                                    .when(offset == cursor, |el| el.bg(rgba(accent)))
                                    .when(search_hits.binary_search(&offset).is_ok(), |el| {
                                        el.text_color(rgba(warning))
                                    })
                                    .hover(move |style| style.bg(rgba(hover)))
                                    .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                                        let extend = event.modifiers.shift;
                                        let _ = view_down.update(cx, |this, cx| {
                                            this.hex_select_start(
                                                doc_index, offset, extend, window, cx,
                                            );
                                        });
                                    })
                                    .on_mouse_move(move |event, _window, cx| {
                                        if event.dragging() {
                                            let _ = view_drag.update(cx, |this, cx| {
                                                this.hex_select_drag(doc_index, offset, cx);
                                            });
                                        }
                                    })
                                    .on_click(move |event: &ClickEvent, window, cx| {
                                        let double = matches!(
                                            event,
                                            ClickEvent::Mouse(click)
                                                if click.down.click_count >= 2
                                        );
                                        let _ = view.update(cx, |this, cx| {
                                            this.hex_byte_click(
                                                doc_index, offset, double, window, cx,
                                            );
                                        });
                                    })
                                    .child(label),
                            );
                        } else {
                            cells = cells.child(div().w(px(byte_width)).h(px(row_height)));
                        }
                    }
                    let decoded = decode_row(&bytes, start, end, encoding);
                    let mut ascii_cells = div().flex().items_center();
                    for (index, ch) in decoded.into_iter().enumerate() {
                        let offset = start + index;
                        let selected = selection
                            .is_some_and(|(first, last)| offset >= first && offset <= last);
                        let view = view.clone();
                        let view_down = view.clone();
                        let view_drag = view.clone();
                        ascii_cells = ascii_cells.child(
                            div()
                                .id(("hex-ascii", offset))
                                .w(px(ascii_width))
                                .h(px(row_height))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(2.))
                                .cursor_pointer()
                                .when(selected && offset != cursor, |el| {
                                    el.bg(rgba(selection_color))
                                })
                                .when(offset == cursor, |el| el.bg(rgba(hover)))
                                .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                                    let extend = event.modifiers.shift;
                                    let _ = view_down.update(cx, |this, cx| {
                                        this.hex_select_start(
                                            doc_index, offset, extend, window, cx,
                                        );
                                    });
                                })
                                .on_mouse_move(move |event, _window, cx| {
                                    if event.dragging() {
                                        let _ = view_drag.update(cx, |this, cx| {
                                            this.hex_select_drag(doc_index, offset, cx);
                                        });
                                    }
                                })
                                .on_click(move |event: &ClickEvent, window, cx| {
                                    let double = matches!(
                                        event,
                                        ClickEvent::Mouse(click)
                                            if click.down.click_count >= 2
                                    );
                                    let _ = view.update(cx, |this, cx| {
                                        this.hex_byte_click(doc_index, offset, double, window, cx);
                                    });
                                })
                                .child(ch.to_string()),
                        );
                    }
                    items.push(
                        div()
                            .h(px(row_height))
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .px(px(8.))
                            .font_family(font_family.clone())
                            .text_size(px(font_size))
                            .text_color(rgba(text_color))
                            .child(
                                div()
                                    .w(px(font_size * 5.2))
                                    .text_right()
                                    .text_color(rgba(muted))
                                    .child(format!("{start:08X}")),
                            )
                            .child(cells)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_color(rgba(muted))
                                    .child(ascii_cells),
                            ),
                    );
                }
                items
            }
        })
        .flex_1()
        .min_h(px(0.))
        .track_scroll(&scroll)
        .track_focus(&focus)
        .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            if this.hex_key(event, window, cx) {
                cx.stop_propagation();
            }
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| this.hex_end_drag(doc_index, cx)),
        );
        let mut body = div().flex().flex_1().min_h(px(0.)).child(list);
        if panel != HexPanel::None {
            body =
                body.child(self.hex_side_panel(doc_index, t, panel, analysis, analysis_busy, cx));
        }
        outer.child(body).into_any_element()
    }

    fn hex_byte_click(
        &mut self,
        doc_index: usize,
        offset: usize,
        edit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(hex) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::hex_mut)
        else {
            return;
        };
        if offset >= hex.bytes.len() {
            return;
        }
        hex.cursor = offset;
        hex.pending_nibble = None;
        let focus = hex.focus.clone();
        if edit {
            hex.clear_selection();
            let value = hex.bytes[offset];
            self.begin_prompt(
                PromptKind::HexByte { doc_index, offset },
                format!("{value:02X}"),
                cx,
            );
        }
        window.focus(&focus, cx);
        cx.notify();
    }

    fn hex_select_start(
        &mut self,
        doc_index: usize,
        offset: usize,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(hex) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::hex_mut)
        else {
            return;
        };
        if offset >= hex.bytes.len() {
            return;
        }
        if extend {
            if hex.selected_anchor.is_none() {
                hex.selected_anchor = Some(hex.cursor);
            }
        } else {
            hex.selected_anchor = Some(offset);
        }
        hex.cursor = offset;
        hex.dragging = true;
        hex.pending_nibble = None;
        let focus = hex.focus.clone();
        window.focus(&focus, cx);
        cx.notify();
    }

    fn hex_select_drag(&mut self, doc_index: usize, offset: usize, cx: &mut Context<Self>) {
        let Some(hex) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::hex_mut)
        else {
            return;
        };
        if !hex.dragging || offset >= hex.bytes.len() {
            return;
        }
        hex.cursor = offset;
        hex.pending_nibble = None;
        cx.notify();
    }

    fn hex_end_drag(&mut self, doc_index: usize, cx: &mut Context<Self>) {
        let Some(hex) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::hex_mut)
        else {
            return;
        };
        hex.dragging = false;
        cx.notify();
    }

    fn toggle_hex_panel(&mut self, doc_index: usize, panel: HexPanel, cx: &mut Context<Self>) {
        let Some(hex) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::hex_mut)
        else {
            return;
        };
        hex.panel = if hex.panel == panel {
            HexPanel::None
        } else {
            panel
        };
        self.status = match hex.panel {
            HexPanel::None => "Hex tools closed".into(),
            HexPanel::Inspector => "Hex data inspector".into(),
            HexPanel::Analysis => "Hex binary analysis".into(),
        };
        cx.notify();
    }

    fn toggle_hex_endian(&mut self, doc_index: usize, cx: &mut Context<Self>) {
        let Some(hex) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::hex_mut)
        else {
            return;
        };
        hex.endian = hex.endian.flip();
        self.status = format!("Inspector endianness: {}", hex.endian.label());
        cx.notify();
    }

    fn set_hex_display_encoding(
        &mut self,
        doc_index: usize,
        encoding: HexDisplayEncoding,
        cx: &mut Context<Self>,
    ) {
        let Some(hex) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::hex_mut)
        else {
            return;
        };
        hex.encoding = encoding;
        self.show_hex_encoding_menu = false;
        self.status = format!("Hex ASCII column: {}", encoding.label());
        cx.notify();
    }

    fn hex_copy_selection(&mut self, doc_index: usize, as_text: bool, cx: &mut Context<Self>) {
        let Some(hex) = self.docs.get(doc_index).and_then(DocumentState::hex) else {
            return;
        };
        let (start, end) = hex.selection().unwrap_or((hex.cursor, hex.cursor));
        let Some(bytes) = hex.bytes.get(start..=end) else {
            return;
        };
        if bytes.len() > 8 << 20 {
            self.status = "Selection is too large to copy (8 MB limit)".into();
            cx.notify();
            return;
        }
        let text = if as_text {
            decode_text(bytes, hex.encoding)
        } else {
            to_hex_string(bytes)
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.status = if start == end {
            if as_text {
                "Copied byte as text".into()
            } else {
                "Copied byte as hex".into()
            }
        } else if as_text {
            format!(
                "Copied {} bytes as {}",
                end - start + 1,
                hex.encoding.label()
            )
        } else {
            format!("Copied {} bytes as hex", end - start + 1)
        };
        cx.notify();
    }

    fn hex_save_selection(&mut self, doc_index: usize, cx: &mut Context<Self>) {
        let Some(hex) = self.docs.get(doc_index).and_then(DocumentState::hex) else {
            return;
        };
        let Some((start, end)) = hex.selection() else {
            self.status = "Select bytes in the hex view first".into();
            cx.notify();
            return;
        };
        let Some(bytes) = hex.bytes.get(start..=end) else {
            return;
        };
        let mut dialog = rfd::FileDialog::new().set_file_name(format!(
            "{}.selection.bin",
            hex.path
                .as_ref()
                .and_then(|path| path.file_stem())
                .and_then(|name| name.to_str())
                .unwrap_or("hex")
        ));
        if let Some(parent) = hex.path.as_ref().and_then(|path| path.parent()) {
            dialog = dialog.set_directory(parent);
        }
        let Some(path) = dialog.save_file() else {
            return;
        };
        match file::save_bytes(&path, bytes) {
            Ok(size) => {
                self.status = format!("Saved {} selection bytes to {}", size, path.display());
            }
            Err(err) => self.status = format!("Save selection failed: {err}"),
        }
        cx.notify();
    }

    fn start_hex_analysis(
        &mut self,
        doc_index: usize,
        use_selection: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(doc_id) = self.docs.get(doc_index).map(|doc| doc.id) else {
            return;
        };
        let Some(hex) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::hex_mut)
        else {
            return;
        };
        let range = if use_selection {
            match hex.selection() {
                Some((start, end)) => start..end + 1,
                None => {
                    self.status = "Select bytes to analyze".into();
                    cx.notify();
                    return;
                }
            }
        } else {
            0..hex.bytes.len()
        };
        if range.is_empty() {
            self.status = "Nothing to analyze".into();
            cx.notify();
            return;
        }
        let scope = if use_selection {
            format!(
                "Selection {:#X}–{:#X}",
                range.start,
                range.end.saturating_sub(1)
            )
        } else {
            format!("Entire file · {} bytes", range.len())
        };
        let bytes = hex.bytes.clone();
        hex.analysis_gen = hex.analysis_gen.wrapping_add(1);
        let generation = hex.analysis_gen;
        hex.analysis = None;
        hex.analysis_busy = true;
        hex.panel = HexPanel::Analysis;
        self.status = format!("Analyzing {} bytes…", range.len());
        let worker_range = range.clone();
        let task = cx
            .background_executor()
            .spawn(async move { zpad_binary::analyze(&bytes[worker_range]) });
        cx.spawn(async move |this, cx| {
            let report = task.await;
            let _ = this.update(cx, |this, cx| {
                let Some(index) = this.docs.iter().position(|doc| doc.id == doc_id) else {
                    return;
                };
                let Some(hex) = this.docs[index].hex_mut() else {
                    return;
                };
                if hex.analysis_gen != generation {
                    return;
                }
                hex.analysis_busy = false;
                hex.analysis = Some(HexAnalysis {
                    scope,
                    range,
                    report,
                });
                this.status = "Binary analysis ready".into();
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn hex_side_panel(
        &mut self,
        doc_index: usize,
        t: &Theme,
        panel: HexPanel,
        analysis: Option<HexAnalysis>,
        analysis_busy: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(hex) = self.docs.get(doc_index).and_then(DocumentState::hex) else {
            return div().into_any_element();
        };
        let cursor = hex.cursor;
        let endian = hex.endian;
        let selection = hex.selection();
        let values = InspectorValues::from_bytes(&hex.bytes, cursor, endian);
        let title = match panel {
            HexPanel::Inspector => "Data inspector",
            HexPanel::Analysis => "Binary analysis",
            HexPanel::None => return div().into_any_element(),
        };
        let panel_hover = t.surface_hover;
        let mut content: Vec<gpui::AnyElement> = Vec::new();
        if panel == HexPanel::Inspector {
            content.push(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(rgba(t.muted))
                            .child(format!("offset 0x{cursor:08X}")),
                    )
                    .child(
                        hex_control_button(
                            "hex-panel-endian",
                            format!("Endian: {}", endian.label()),
                            false,
                            t.surface,
                            t.surface_hover,
                            t.border,
                            t.text,
                            t.accent,
                            t.selection,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_hex_endian(doc_index, cx);
                        })),
                    )
                    .into_any_element(),
            );
            content.push(
                hex_info_row(
                    "Cursor",
                    format!(
                        "0x{cursor:08X}{}",
                        selection
                            .map(|(start, end)| {
                                format!(" · {} B selected from 0x{start:08X}", end - start + 1)
                            })
                            .unwrap_or_default()
                    ),
                    t.text,
                    t.muted,
                )
                .into_any_element(),
            );
            if let Some(values) = values {
                for (label, value) in [
                    ("i8", values.int8.to_string()),
                    ("u8", values.uint8.to_string()),
                    (
                        "i16",
                        values
                            .int16
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "—".into()),
                    ),
                    (
                        "u16",
                        values
                            .uint16
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "—".into()),
                    ),
                    (
                        "i32",
                        values
                            .int32
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "—".into()),
                    ),
                    (
                        "u32",
                        values
                            .uint32
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "—".into()),
                    ),
                    (
                        "i64",
                        values
                            .int64
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "—".into()),
                    ),
                    (
                        "u64",
                        values
                            .uint64
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "—".into()),
                    ),
                    (
                        "f32",
                        values
                            .float32
                            .map(format_float32)
                            .unwrap_or_else(|| "—".into()),
                    ),
                    (
                        "f64",
                        values
                            .float64
                            .map(format_float64)
                            .unwrap_or_else(|| "—".into()),
                    ),
                ] {
                    content.push(hex_info_row(label, value, t.text, t.muted).into_any_element());
                }
            } else {
                content.push(
                    div()
                        .p(px(8.))
                        .text_size(px(11.))
                        .text_color(rgba(t.muted))
                        .child("No bytes at this offset")
                        .into_any_element(),
                );
            }
        } else {
            let mut actions = div().flex().items_center().gap(px(4.)).child(
                hex_control_button(
                    "hex-analyze-file",
                    "Analyze file",
                    false,
                    t.surface,
                    t.surface_hover,
                    t.border,
                    t.text,
                    t.accent,
                    t.selection,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.start_hex_analysis(doc_index, false, cx);
                })),
            );
            if let Some((start, end)) = selection {
                actions = actions.child(
                    hex_control_button(
                        "hex-analyze-selection",
                        format!("Analyze selection ({} B)", end - start + 1),
                        false,
                        t.surface,
                        t.surface_hover,
                        t.border,
                        t.text,
                        t.accent,
                        t.selection,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.start_hex_analysis(doc_index, true, cx);
                    })),
                );
            }
            content.push(actions.into_any_element());
            if analysis_busy {
                content.push(
                    div()
                        .p(px(10.))
                        .text_size(px(11.))
                        .text_color(rgba(t.muted))
                        .child("Analyzing bytes…")
                        .into_any_element(),
                );
            } else if let Some(analysis) = analysis {
                let report = &analysis.report;
                content.push(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgba(t.text))
                                .child(analysis.scope.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(rgba(t.muted))
                                .child(format!(
                                    "{} bytes · {} unique byte values",
                                    analysis.range.len(),
                                    report.entropy.unique_bytes
                                )),
                        )
                        .into_any_element(),
                );
                content.push(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(rgba(t.muted))
                                .child("Entropy"),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(t.accent))
                                .child(format!("{:.4} bits/byte", report.entropy.entropy)),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(rgba(t.muted))
                                .child(report.entropy.data_class.label()),
                        )
                        .into_any_element(),
                );
                content.push(
                    hex_ratio_row(
                        "printable",
                        report.distribution.printable_ratio,
                        t.success,
                        t.text,
                        t.muted,
                        t.border,
                    )
                    .into_any_element(),
                );
                content.push(
                    hex_ratio_row(
                        "null",
                        report.distribution.null_ratio,
                        t.warning,
                        t.text,
                        t.muted,
                        t.border,
                    )
                    .into_any_element(),
                );
                content.push(
                    hex_ratio_row(
                        "high byte",
                        report.distribution.high_byte_ratio,
                        t.accent,
                        t.text,
                        t.muted,
                        t.border,
                    )
                    .into_any_element(),
                );
                let mut top: Vec<(u8, u64)> = report
                    .distribution
                    .histogram
                    .iter()
                    .enumerate()
                    .filter_map(|(byte, count)| (*count > 0).then_some((byte as u8, *count)))
                    .collect();
                top.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
                let top_text = top
                    .iter()
                    .take(6)
                    .map(|(byte, count)| {
                        format!(
                            "{byte:02X} {:.1}%",
                            *count as f64 / report.size.max(1) as f64 * 100.0
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("  ");
                if !top_text.is_empty() {
                    content.push(
                        div()
                            .text_size(px(10.))
                            .text_color(rgba(t.muted))
                            .child(format!("Top bytes: {top_text}"))
                            .into_any_element(),
                    );
                }
                content.push(
                    div()
                        .text_size(px(10.))
                        .text_color(rgba(t.muted))
                        .child("File signatures")
                        .into_any_element(),
                );
                if report.signatures.is_empty() {
                    content.push(
                        div()
                            .text_size(px(10.))
                            .text_color(rgba(t.muted))
                            .child("No known signature at a fixed offset")
                            .into_any_element(),
                    );
                } else {
                    for signature in &report.signatures {
                        content.push(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(1.))
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(rgba(t.success))
                                        .child(signature.name),
                                )
                                .child(div().text_size(px(10.)).text_color(rgba(t.muted)).child(
                                    format!(
                                        "+0x{:X} · {} · {}",
                                        signature.offset,
                                        signature.mime,
                                        signature.confidence.label()
                                    ),
                                ))
                                .into_any_element(),
                        );
                    }
                }
            } else {
                content.push(
                    div()
                        .p(px(8.))
                        .text_size(px(11.))
                        .text_color(rgba(t.muted))
                        .child("Analyze the whole file or a selection to see entropy, signatures and byte ratios.")
                        .into_any_element(),
                );
            }
        }
        let close = div()
            .id("hex-panel-close")
            .px(px(4.))
            .rounded(px(3.))
            .cursor_pointer()
            .text_size(px(13.))
            .text_color(rgba(t.muted))
            .hover(move |style| style.bg(rgba(panel_hover)))
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(hex) = this
                    .docs
                    .get_mut(doc_index)
                    .and_then(DocumentState::hex_mut)
                {
                    hex.panel = HexPanel::None;
                }
                cx.notify();
            }))
            .child("×");
        div()
            .w(px(300.))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .bg(rgba(t.surface))
            .border_l(px(1.))
            .border_color(rgba(t.border))
            .child(
                div()
                    .h(px(28.))
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b(px(1.))
                    .border_color(rgba(t.border))
                    .text_size(px(11.))
                    .text_color(rgba(t.text))
                    .child(title)
                    .child(close),
            )
            .child(
                div()
                    .id("hex-panel-scroll")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .p(px(10.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .children(content),
            )
            .into_any_element()
    }

    fn hex_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            return false;
        };
        let Some(hex) = self.docs.get(doc_index).and_then(DocumentState::hex) else {
            return false;
        };
        let len = hex.bytes.len();
        if len == 0 {
            return false;
        }
        let current = hex.cursor.min(len - 1);
        if !event.keystroke.modifiers.control
            && !event.keystroke.modifiers.alt
            && !event.keystroke.modifiers.platform
            && let Some(text) = &event.keystroke.key_char
            && let Some(ch) = text.chars().next()
            && text.chars().count() == 1
            && let Some(nibble) = ch.to_digit(16)
        {
            let Some(hex) = self.docs[doc_index].hex_mut() else {
                return false;
            };
            if let Some(high) = hex.pending_nibble.take() {
                let byte = (high << 4) | nibble as u8;
                let before = hex.bytes[current];
                Arc::make_mut(&mut hex.bytes)[current] = byte;
                hex.undo.push(HexEdit::Set {
                    offset: current,
                    before,
                    after: byte,
                });
                if hex.undo.len() > 2000 {
                    hex.undo.remove(0);
                }
                hex.redo.clear();
                hex.dirty = true;
                hex.clear_selection();
                hex.invalidate_analysis();
                hex.cursor = (current + 1).min(len - 1);
                self.status = format!("Byte 0x{current:X} = {byte:02X}");
                self.schedule_hex_draft(doc_index, cx);
            } else {
                hex.pending_nibble = Some(nibble as u8);
            }
            cx.notify();
            return true;
        }
        match event.keystroke.key.as_str() {
            "insert" => {
                self.hex_insert_byte(doc_index, cx);
                return true;
            }
            "delete" => {
                self.hex_delete_byte(doc_index, cx);
                return true;
            }
            "f3" => {
                self.hex_search_step(doc_index, !event.keystroke.modifiers.shift, cx);
                return true;
            }
            _ => {}
        }
        let next = match event.keystroke.key.as_str() {
            "left" => current.saturating_sub(1),
            "right" => (current + 1).min(len - 1),
            "up" => current.saturating_sub(16),
            "down" => (current + 16).min(len - 1),
            "home" => current.saturating_sub(current % 16),
            "end" => ((current / 16) * 16 + 15).min(len - 1),
            "enter" => {
                let value = hex.bytes[current];
                if let Some(hex) = self.docs[doc_index].hex_mut() {
                    hex.pending_nibble = None;
                    hex.clear_selection();
                }
                self.begin_prompt(
                    PromptKind::HexByte {
                        doc_index,
                        offset: current,
                    },
                    format!("{value:02X}"),
                    cx,
                );
                return true;
            }
            _ => return false,
        };
        let extend = event.keystroke.modifiers.shift;
        if let Some(hex) = self.docs[doc_index].hex_mut() {
            if extend {
                if hex.selected_anchor.is_none() {
                    hex.selected_anchor = Some(hex.cursor);
                }
            } else {
                hex.clear_selection();
            }
            hex.cursor = next;
            hex.pending_nibble = None;
        }
        let focus = self.docs[doc_index].hex().expect("hex").focus.clone();
        window.focus(&focus, cx);
        cx.notify();
        true
    }

    fn hex_undo(&mut self, doc_index: usize, cx: &mut Context<Self>) {
        let Some(hex) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::hex_mut)
        else {
            return;
        };
        let Some(edit) = hex.undo.pop() else {
            return;
        };
        let mut offset = hex.cursor;
        {
            let bytes = Arc::make_mut(&mut hex.bytes);
            match &edit {
                HexEdit::Set {
                    offset: at, before, ..
                } if *at < bytes.len() => {
                    bytes[*at] = *before;
                    offset = *at;
                }
                HexEdit::Insert {
                    offset: at,
                    bytes: data,
                } => {
                    let end = (*at + data.len()).min(bytes.len());
                    bytes.drain(*at..end);
                    offset = *at;
                }
                HexEdit::Delete {
                    offset: at,
                    bytes: data,
                } => {
                    bytes.splice(*at..*at, data.iter().copied());
                    offset = *at;
                }
                HexEdit::Replace {
                    offset: at,
                    before,
                    after,
                } if *at <= bytes.len() => {
                    let end = (*at + after.len()).min(bytes.len());
                    bytes.splice(*at..end, before.iter().copied());
                    offset = *at;
                }
                _ => {}
            }
        }
        hex.size = hex.bytes.len() as u64;
        hex.search_hits.clear();
        hex.search_sel = 0;
        hex.clear_selection();
        hex.invalidate_analysis();
        hex.cursor = offset.min(hex.bytes.len().saturating_sub(1));
        hex.pending_nibble = None;
        hex.redo.push(edit);
        hex.scroll
            .scroll_to_item(hex.cursor / 16, ScrollStrategy::Center);
        self.status = "Hex undo".into();
        self.schedule_hex_draft(doc_index, cx);
        cx.notify();
    }

    fn hex_redo(&mut self, doc_index: usize, cx: &mut Context<Self>) {
        let Some(hex) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::hex_mut)
        else {
            return;
        };
        let Some(edit) = hex.redo.pop() else {
            return;
        };
        let mut offset = hex.cursor;
        {
            let bytes = Arc::make_mut(&mut hex.bytes);
            match &edit {
                HexEdit::Set {
                    offset: at, after, ..
                } if *at < bytes.len() => {
                    bytes[*at] = *after;
                    offset = *at;
                }
                HexEdit::Insert {
                    offset: at,
                    bytes: data,
                } => {
                    let at = (*at).min(bytes.len());
                    bytes.splice(at..at, data.iter().copied());
                    offset = at;
                }
                HexEdit::Delete {
                    offset: at,
                    bytes: data,
                } => {
                    let end = (*at + data.len()).min(bytes.len());
                    bytes.drain(*at..end);
                    offset = *at;
                }
                HexEdit::Replace {
                    offset: at,
                    before,
                    after,
                } if *at <= bytes.len() => {
                    let end = (*at + before.len()).min(bytes.len());
                    bytes.splice(*at..end, after.iter().copied());
                    offset = *at;
                }
                _ => {}
            }
        }
        hex.size = hex.bytes.len() as u64;
        hex.search_hits.clear();
        hex.search_sel = 0;
        hex.clear_selection();
        hex.invalidate_analysis();
        hex.cursor = offset.min(hex.bytes.len().saturating_sub(1));
        hex.pending_nibble = None;
        hex.undo.push(edit);
        hex.scroll
            .scroll_to_item(hex.cursor / 16, ScrollStrategy::Center);
        self.status = "Hex redo".into();
        self.schedule_hex_draft(doc_index, cx);
        cx.notify();
    }

    fn hex_insert_byte(&mut self, doc_index: usize, cx: &mut Context<Self>) {
        let Some(hex) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::hex_mut)
        else {
            return;
        };
        let offset = hex.cursor.min(hex.bytes.len());
        Arc::make_mut(&mut hex.bytes).insert(offset, 0);
        hex.size = hex.bytes.len() as u64;
        hex.search_hits.clear();
        hex.search_sel = 0;
        hex.undo.push(HexEdit::Insert {
            offset,
            bytes: vec![0],
        });
        hex.redo.clear();
        hex.dirty = true;
        hex.clear_selection();
        hex.invalidate_analysis();
        hex.cursor = offset;
        hex.scroll
            .scroll_to_item(offset / 16, ScrollStrategy::Center);
        self.status = "Inserted 00 at cursor".into();
        self.schedule_hex_draft(doc_index, cx);
        cx.notify();
    }

    fn hex_delete_byte(&mut self, doc_index: usize, cx: &mut Context<Self>) {
        let Some(hex) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::hex_mut)
        else {
            return;
        };
        if hex.bytes.is_empty() {
            return;
        }
        let offset = hex.cursor.min(hex.bytes.len() - 1);
        let byte = Arc::make_mut(&mut hex.bytes).remove(offset);
        hex.size = hex.bytes.len() as u64;
        hex.search_hits.clear();
        hex.search_sel = 0;
        hex.undo.push(HexEdit::Delete {
            offset,
            bytes: vec![byte],
        });
        hex.redo.clear();
        hex.dirty = true;
        hex.clear_selection();
        hex.invalidate_analysis();
        hex.cursor = offset.min(hex.bytes.len().saturating_sub(1));
        hex.scroll
            .scroll_to_item(hex.cursor / 16, ScrollStrategy::Center);
        self.status = "Deleted byte".into();
        self.schedule_hex_draft(doc_index, cx);
        cx.notify();
    }

    #[allow(dead_code)]
    fn hex_apply_search(&mut self, doc_index: usize, query: &str, cx: &mut Context<Self>) {
        let query = query.trim();
        let hex_query: String = query
            .strip_prefix("0x")
            .unwrap_or(query)
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        let needle = if !hex_query.is_empty()
            && hex_query.len().is_multiple_of(2)
            && hex_query.chars().all(|ch| ch.is_ascii_hexdigit())
        {
            (0..hex_query.len())
                .step_by(2)
                .map(|index| u8::from_str_radix(&hex_query[index..index + 2], 16).unwrap())
                .collect::<Vec<u8>>()
        } else {
            query.as_bytes().to_vec()
        };
        if needle.is_empty() {
            self.status = "Enter bytes or text to find".into();
            cx.notify();
            return;
        }
        let Some(hex) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::hex_mut)
        else {
            return;
        };
        let mut hits = Vec::new();
        if hex.bytes.len() >= needle.len() {
            for (index, window) in hex.bytes.windows(needle.len()).enumerate() {
                if window == needle.as_slice() {
                    hits.push(index);
                    if hits.len() >= 5000 {
                        break;
                    }
                }
            }
        }
        hex.search_hits = hits;
        hex.search_sel = 0;
        hex.clear_selection();
        if let Some(first) = hex.search_hits.first().copied() {
            hex.cursor = first;
            hex.scroll
                .scroll_to_item(first / 16, ScrollStrategy::Center);
        }
        self.status = format!("{} hex matches", hex.search_hits.len());
        cx.notify();
    }

    fn hex_search_step(&mut self, doc_index: usize, forward: bool, cx: &mut Context<Self>) {
        let Some(hex) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::hex_mut)
        else {
            return;
        };
        if hex.search_hits.is_empty() {
            return;
        }
        let len = hex.search_hits.len();
        hex.search_sel = if forward {
            (hex.search_sel + 1) % len
        } else {
            (hex.search_sel + len - 1) % len
        };
        hex.cursor = hex.search_hits[hex.search_sel];
        hex.clear_selection();
        hex.scroll
            .scroll_to_item(hex.cursor / 16, ScrollStrategy::Center);
        cx.notify();
    }

    fn hex_goto(&mut self, doc_index: usize, offset: usize, cx: &mut Context<Self>) {
        let Some(hex) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::hex_mut)
        else {
            return;
        };
        let offset = offset.min(hex.bytes.len().saturating_sub(1));
        hex.cursor = offset;
        hex.pending_nibble = None;
        hex.clear_selection();
        hex.scroll
            .scroll_to_item(offset / 16, ScrollStrategy::Center);
        self.status = format!("Offset 0x{offset:X}");
        cx.notify();
    }

    fn hex_shortcut_key(&mut self, key: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            return false;
        };
        if !self.docs[doc_index].is_hex() {
            return false;
        }
        let primary = (key.modifiers.control || key.modifiers.platform) && !key.modifiers.alt;
        if !primary {
            return false;
        }
        match key.key.as_str() {
            "z" if key.modifiers.shift => self.hex_redo(doc_index, cx),
            "z" => self.hex_undo(doc_index, cx),
            "y" => self.hex_redo(doc_index, cx),
            "f" if !key.modifiers.shift => {
                self.search_scope = SearchScope::CurrentFile;
                self.open_search_panel(cx);
            }
            "g" if !key.modifiers.shift => {
                self.begin_prompt(PromptKind::HexGoto, String::new(), cx)
            }
            "i" if !key.modifiers.shift => {
                self.toggle_hex_panel(doc_index, HexPanel::Inspector, cx)
            }
            "e" if key.modifiers.shift => {
                self.show_encoding_menu = false;
                self.show_eol_menu = false;
                self.show_language_menu = false;
                self.show_hex_encoding_menu = true;
                cx.notify();
            }
            "e" if !key.modifiers.shift => self.toggle_hex_endian(doc_index, cx),
            "a" if key.modifiers.shift => {
                let use_selection = self.docs[doc_index]
                    .hex()
                    .is_some_and(|hex| hex.selection().is_some());
                self.start_hex_analysis(doc_index, use_selection, cx);
            }
            "a" if !key.modifiers.shift => self.hex_select_all(doc_index, cx),
            "c" if key.modifiers.shift => self.hex_copy_selection(doc_index, true, cx),
            "c" if !key.modifiers.shift => self.hex_copy_selection(doc_index, false, cx),
            "x" if key.modifiers.shift => self.hex_save_selection(doc_index, cx),
            _ => return false,
        }
        true
    }

    fn hex_select_all(&mut self, doc_index: usize, cx: &mut Context<Self>) {
        let Some(hex) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::hex_mut)
        else {
            return;
        };
        if hex.bytes.is_empty() {
            return;
        }
        hex.selected_anchor = Some(0);
        hex.cursor = hex.bytes.len() - 1;
        hex.dragging = false;
        hex.pending_nibble = None;
        hex.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.status = format!("Selected all {} bytes", hex.bytes.len());
        cx.notify();
    }

    #[allow(dead_code)]
    fn open_large_find(&mut self, cx: &mut Context<Self>) {
        if !self.active_doc().is_some_and(DocumentState::is_large) {
            return;
        }
        self.large_find_open = true;
        self.search_open = false;
        self.large_find_hits.clear();
        self.large_find_sel = 0;
        self.status.clear();
        if !self.large_find_query.is_empty() {
            self.schedule_large_find(cx);
        }
        cx.notify();
    }

    fn close_large_find(&mut self, cx: &mut Context<Self>) {
        self.large_find_generation = self.large_find_generation.wrapping_add(1);
        if let Some(cancel) = self.large_find_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.large_find_open = false;
        self.large_find_busy = false;
        self.large_find_hits.clear();
        self.large_find_sel = 0;
        cx.notify();
    }

    fn large_find_options(&self) -> search::SearchOptions {
        search::SearchOptions {
            case_sensitive: self.large_find_case,
            whole_word: self.large_find_word,
            regex: self.large_find_regex,
        }
    }

    fn toggle_large_find_option(&mut self, which: u8, cx: &mut Context<Self>) {
        match which {
            0 => self.large_find_case = !self.large_find_case,
            1 => self.large_find_word = !self.large_find_word,
            _ => self.large_find_regex = !self.large_find_regex,
        }
        self.schedule_large_find(cx);
        cx.notify();
    }

    fn schedule_large_find(&mut self, cx: &mut Context<Self>) {
        self.large_find_generation = self.large_find_generation.wrapping_add(1);
        let generation = self.large_find_generation;
        if let Some(cancel) = self.large_find_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.large_find_hits.clear();
        self.large_find_sel = 0;
        let query = self.large_find_query.clone();
        if query.is_empty() {
            self.large_find_busy = false;
            cx.notify();
            return;
        }
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            return;
        };
        let Some(large) = self.docs.get(doc_index).and_then(DocumentState::large) else {
            return;
        };
        let Some(index) = large.source.index().cloned() else {
            self.status = "Large file is still indexing".into();
            self.large_find_busy = false;
            cx.notify();
            return;
        };
        let snapshot = large.source.snapshot().clone();
        let options = self.large_find_options();
        let cancel = Arc::new(AtomicBool::new(false));
        self.large_find_cancel = Some(cancel.clone());
        self.large_find_busy = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(120))
                .await;
            let task = cx.background_executor().spawn(async move {
                search_large_lines(snapshot, index, &query, options, 5000, &cancel)
            });
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.large_find_generation != generation {
                    return;
                }
                this.large_find_busy = false;
                this.large_find_cancel = None;
                match result {
                    Ok(hits) => {
                        this.large_find_hits = hits;
                        this.large_find_sel = 0;
                        this.reveal_large_find_hit(cx);
                    }
                    Err(err) => this.status = err,
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn reveal_large_find_hit(&mut self, cx: &mut Context<Self>) {
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            return;
        };
        let Some(line) = self.large_find_hits.get(self.large_find_sel).copied() else {
            return;
        };
        if let Some(large) = self.docs.get(doc_index).and_then(DocumentState::large) {
            large.scroll_to_line(line);
        }
        if let Some(index) = self.focused_index()
            && let Some(tab) = self.tabs.get_mut(index)
        {
            tab.large_search_line = Some(line);
        }
        Self::schedule_large_repaint(cx);
        cx.notify();
    }

    fn large_find_step(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.large_find_hits.is_empty() {
            return;
        }
        let len = self.large_find_hits.len();
        self.large_find_sel = if forward {
            (self.large_find_sel + 1) % len
        } else {
            (self.large_find_sel + len - 1) % len
        };
        self.reveal_large_find_hit(cx);
    }

    fn large_find_key(&mut self, key: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        if !self.large_find_open {
            return false;
        }
        match key.key.as_str() {
            "escape" => {
                self.close_large_find(cx);
                return true;
            }
            "enter" => {
                self.large_find_step(!key.modifiers.shift, cx);
                return true;
            }
            "up" => {
                self.large_find_step(false, cx);
                return true;
            }
            "down" => {
                self.large_find_step(true, cx);
                return true;
            }
            "backspace" => {
                self.large_find_query.pop();
                self.schedule_large_find(cx);
                return true;
            }
            _ => {}
        }
        if key.modifiers.control || key.modifiers.alt || key.modifiers.platform {
            return false;
        }
        if let Some(text) = &key.key_char
            && !text.chars().any(|ch| ch.is_control())
        {
            self.large_find_query.push_str(text);
            self.schedule_large_find(cx);
        }
        true
    }

    fn large_select_line(
        &mut self,
        doc_index: usize,
        line: u64,
        extend: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(large) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::large_mut)
        {
            large.select_line(line, extend);
            cx.notify();
        }
    }

    fn copy_large_selection(&mut self, cx: &mut Context<Self>) {
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            return;
        };
        let Some(large) = self.docs.get(doc_index).and_then(DocumentState::large) else {
            return;
        };
        let Some(text) = large.selected_text(8 << 20) else {
            self.status = "Select one or more lines first".into();
            cx.notify();
            return;
        };
        if text.is_empty() {
            self.status = "The selected lines are empty".into();
            cx.notify();
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.status = "Copied selected lines".into();
        cx.notify();
    }

    fn large_h_scroll_wheel(&mut self, event: &ScrollWheelEvent, cx: &mut Context<Self>) -> bool {
        if !event.modifiers.shift
            || event.modifiers.control
            || event.modifiers.alt
            || event.modifiers.platform
        {
            return false;
        }
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            return false;
        };
        let Some(large) = self
            .docs
            .get_mut(doc_index)
            .and_then(DocumentState::large_mut)
        else {
            return false;
        };
        let delta = match event.delta {
            ScrollDelta::Lines(delta) => {
                if delta.x != 0.0 {
                    delta.x
                } else {
                    delta.y
                }
            }
            ScrollDelta::Pixels(delta) => {
                if f32::from(delta.x) != 0.0 {
                    f32::from(delta.x)
                } else {
                    f32::from(delta.y)
                }
            }
        };
        if delta == 0.0 {
            return false;
        }
        let max = 4096.0 * self.settings.font_size * 0.7;
        large.horizontal_offset = (large.horizontal_offset + delta * 36.0).clamp(0.0, max);
        cx.notify();
        true
    }

    fn large_file_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform || modifiers.shift {
            return false;
        }
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            return false;
        };
        let Some(large) = self.docs[doc_index].large() else {
            return false;
        };
        let rows = large.source.row_count();
        if rows == 0 {
            return false;
        }
        let top = large.top_line(self.large_row_height());
        let page = 30usize;
        let target = match event.keystroke.key.as_str() {
            "home" => 0,
            "end" => rows.saturating_sub(1),
            "pagedown" => top.saturating_add(page),
            "pageup" => top.saturating_sub(page),
            "down" => top.saturating_add(1),
            "up" => top.saturating_sub(1),
            _ => return false,
        }
        .min(rows.saturating_sub(1));
        large.scroll_to_line(target as u64);
        Self::schedule_large_repaint(cx);
        cx.notify();
        true
    }

    /// Starts at most one bounded download per remote image URL. The map
    /// also doubles as the render-side cache: pending and failed URLs render
    /// as their alt text, never through GPUI's unbounded HTTP path.
    fn ensure_remote_images(&mut self, text: &str, cx: &mut Context<Self>) {
        let urls = markdown_remote_image_urls(text);
        if urls.is_empty() {
            return;
        }
        let cache_dir = self.data_dir.join("images").join("cache");
        for url in urls {
            if self.remote_images.contains_key(&url) {
                continue;
            }
            if let Some(path) = image_cache::remote_cached(&url, &cache_dir) {
                self.remote_images.insert(url, RemoteImage::Ready(path));
                continue;
            }
            self.remote_images.insert(url.clone(), RemoteImage::Pending);
            tracing::debug!(%url, "fetching remote markdown image");
            let cache = cache_dir.clone();
            let key = url.clone();
            cx.spawn(async move |this, cx| {
                let (tx, rx) = async_channel::bounded(1);
                let thread_url = url.clone();
                let thread_cache = cache.clone();
                let spawned = std::thread::Builder::new()
                    .name("zpad-remote-image".into())
                    .spawn(move || {
                        let _ = tx.send_blocking(download_remote_image(&thread_url, &thread_cache));
                    });
                let path = match spawned {
                    Ok(_) => rx.recv().await.ok().flatten(),
                    Err(err) => {
                        tracing::warn!(%url, %err, "cannot start remote image thread");
                        None
                    }
                };
                let _ = this.update(cx, |this, cx| {
                    this.remote_images.insert(
                        key,
                        match path {
                            Some(path) => RemoteImage::Ready(path),
                            None => RemoteImage::Failed,
                        },
                    );
                    // The preview cache is keyed on this so a finished
                    // download replaces the alt text with the local image.
                    this.remote_image_revision = this.remote_image_revision.wrapping_add(1);
                    cx.notify();
                });
            })
            .detach();
        }
    }

    fn localize_remote_images(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for capture in markdown_image_regex().captures_iter(text) {
            let Some(whole) = capture.get(0) else {
                continue;
            };
            let Some(url) = capture.get(2) else {
                continue;
            };
            let raw = url.as_str();
            let lower = raw.to_ascii_lowercase();
            if !lower.starts_with("http://") && !lower.starts_with("https://") {
                continue;
            }
            out.push_str(&text[last..whole.start()]);
            last = whole.end();
            let alt = capture.get(1).map(|alt| alt.as_str()).unwrap_or("");
            let display = match self.remote_images.get(raw) {
                Some(RemoteImage::Ready(path)) => format!("![{alt}](<{}>)", path.display()),
                Some(RemoteImage::Pending) | Some(RemoteImage::Failed) | None => {
                    // A non-existent local path makes the renderer show the
                    // alt text placeholder instead of fetching the URL.
                    format!("![{alt}](zpad-remote-image)")
                }
            };
            out.push_str(&display);
        }
        out.push_str(&text[last..]);
        out
    }

    fn set_outline_hover(
        &mut self,
        tab_id: u64,
        button: bool,
        hovered: bool,
        cx: &mut Context<Self>,
    ) {
        if hovered && self.outline_hover_tab != Some(tab_id) {
            self.outline_hover_button = false;
            self.outline_hover_panel = false;
        }
        if hovered {
            self.outline_hover_tab = Some(tab_id);
            self.outline_hover_gen = self.outline_hover_gen.wrapping_add(1);
        }
        if button {
            self.outline_hover_button = hovered;
        } else {
            self.outline_hover_panel = hovered;
        }
        if !hovered && !self.outline_hover_button && !self.outline_hover_panel {
            self.schedule_outline_hover_close(cx);
        }
        cx.notify();
    }

    fn schedule_outline_hover_close(&mut self, cx: &mut Context<Self>) {
        let generation = self.outline_hover_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.outline_hover_gen == generation
                    && !this.outline_hover_button
                    && !this.outline_hover_panel
                {
                    this.outline_hover_tab = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn prune_mermaid_queue(&mut self, tab_id: u64, seen: &HashSet<u64>, cx: &mut Context<Self>) {
        let mut stale = Vec::new();
        self.mermaid_queue.retain(|job| {
            if job.tab_id == tab_id && !seen.contains(&job.key) {
                stale.push(job.key);
                false
            } else {
                true
            }
        });
        if !stale.is_empty() {
            for key in stale {
                self.mermaid_cache.borrow_mut().discard(key);
            }
            // A split preview may have been showing the discarded pending
            // entry; render once more so it can enqueue its own job.
            cx.notify();
        }
    }

    fn ensure_mermaid(&mut self, job: mermaid::MermaidJob, cx: &mut Context<Self>) {
        if self.mermaid_cache.borrow().contains(job.key) {
            return;
        }
        if self.mermaid_queue.len() >= mermaid::MAX_QUEUED_JOBS {
            self.mermaid_cache
                .borrow_mut()
                .insert_result(job.key, Err("Mermaid render queue is full".into()));
            return;
        }
        self.mermaid_cache.borrow_mut().insert_pending(job.key);
        self.mermaid_queue.push_back(job);
        self.pump_mermaid(cx);
    }

    fn pump_mermaid(&mut self, cx: &mut Context<Self>) {
        while self.mermaid_inflight < 2 {
            let Some(job) = self.mermaid_queue.pop_front() else {
                break;
            };
            self.mermaid_inflight += 1;
            let key = job.key;
            let svg_renderer = cx.svg_renderer();
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move { mermaid::render(&job, svg_renderer) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.mermaid_inflight = this.mermaid_inflight.saturating_sub(1);
                    this.mermaid_cache.borrow_mut().insert_result(key, result);
                    this.pump_mermaid(cx);
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// Localizes local images without decoding them on the UI thread. The
    /// first pass keeps the alt text and queues a background resize; the
    /// completion bumps the preview revision so the parsed source is rebuilt
    /// with the cached PNG path.
    fn preview_localize_images(
        &mut self,
        text: &str,
        base: Option<&Path>,
        cache_dir: &Path,
        cx: &mut Context<Self>,
    ) -> String {
        let mut pending = Vec::new();
        let prepared = &mut self.prepared_images;
        let out = localize_markdown_images_resolved(text, base, |path| match prepared.get(path) {
            Some(PreparedImage::Ready(cached)) => Some(cached.clone()),
            Some(PreparedImage::Pending) | Some(PreparedImage::Rejected) => None,
            None => {
                prepared.insert(path.to_path_buf(), PreparedImage::Pending);
                pending.push(path.to_path_buf());
                None
            }
        });
        for path in pending {
            let cache_dir = cache_dir.to_path_buf();
            let key = path.clone();
            let prepare_key = key.clone();
            cx.spawn(async move |this, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move { image_cache::prepare(&prepare_key, &cache_dir) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.prepared_images.insert(
                        key,
                        match result {
                            Some(cached) => PreparedImage::Ready(cached),
                            None => PreparedImage::Rejected,
                        },
                    );
                    this.remote_image_revision = this.remote_image_revision.wrapping_add(1);
                    cx.notify();
                });
            })
            .detach();
        }
        out
    }

    fn markdown_preview(
        &mut self,
        tab_index: usize,
        t: &zpad_theme::Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(tab_id) = self.tabs.get(tab_index).map(|tab| tab.id) else {
            return div().into_any_element();
        };
        let (doc_id, version, doc_dir, pinned_outline, scroll) = {
            let tab = &self.tabs[tab_index];
            let doc = &self.docs[tab.doc];
            let Some(model) = doc.model() else {
                return div()
                    .flex_1()
                    .p(px(24.))
                    .child("Markdown preview is unavailable for large files")
                    .into_any_element();
            };
            let version = model.read(cx).version();
            let doc_dir = doc
                .path
                .as_ref()
                .and_then(|path| path.parent().map(Path::to_path_buf))
                .or_else(|| self.workspace.clone());
            (
                doc.id,
                version,
                doc_dir,
                tab.show_outline,
                tab.preview_scroll.clone(),
            )
        };
        let theme_id = zpad_theme::resolve(&self.settings.theme, self.dark)
            .id
            .clone();
        let remote_revision = self.remote_image_revision;
        // Reuse the parsed preview while the document, theme and remote image
        // state are unchanged. This keeps scrolling from cloning the text,
        // re-statting every image and parsing the whole Markdown again.
        let cache = match self.preview_cache.take() {
            Some(cache)
                if cache.tab_id == tab_id
                    && cache.doc_id == doc_id
                    && cache.version == version
                    && cache.theme_id == theme_id
                    && cache.remote_revision == remote_revision =>
            {
                cache
            }
            _ => {
                let doc_index = self.tabs[tab_index].doc;
                let Some(model) = self
                    .docs
                    .get(doc_index)
                    .and_then(|doc| doc.model())
                    .cloned()
                else {
                    return div().into_any_element();
                };
                let raw = model.read(cx).text();
                let image_cache_dir = self.data_dir.join("images").join("cache");
                let mut text =
                    self.preview_localize_images(&raw, doc_dir.as_deref(), &image_cache_dir, cx);
                self.ensure_remote_images(&raw, cx);
                text = self.localize_remote_images(&text);
                let markdown = MarkdownString {
                    value: text.into(),
                    is_trusted: false,
                    support_theme_icons: false,
                    support_html: false,
                };
                let ast = parse_markdown(&markdown, cx);
                PreviewCache {
                    tab_id,
                    doc_id,
                    version,
                    theme_id: theme_id.clone(),
                    remote_revision,
                    markdown,
                    ast,
                }
            }
        };
        let show_outline = pinned_outline
            || (self.outline_hover_tab == Some(tab_id)
                && (self.outline_hover_button || self.outline_hover_panel));
        let style = MarkdownStyle {
            foreground: gpui::Hsla::from(rgba(t.text)),
            link: gpui::Hsla::from(rgba(t.accent)),
            code_background: gpui::Hsla::from(rgba(t.surface_hover)),
            code_corner_radius: px(3.),
            code_font: editor_font_family(&self.settings).into(),
            font_size: px(self.settings.font_size + 2.),
            line_height: 1.6,
            separator: gpui::Hsla::from(rgba(t.border)),
            quote_background: Some(gpui::Hsla::from(rgba(t.surface))),
            quote_border: gpui::Hsla::from(rgba(t.accent)),
            code_language: None,
        };
        let theme = gpui_monaco::theme::theme_named(cx, &theme_id).unwrap_or_else(|| {
            gpui_monaco::theme::theme_named(cx, "vs-dark").expect("vs-dark is built in")
        });
        let view = cx.entity();
        let on_link: gpui_monaco::markdown::LinkHandler =
            std::rc::Rc::new(move |url: &str, window: &mut Window, cx: &mut App| {
                let url = url.to_string();
                view.update(cx, |this, cx| {
                    this.open_preview_link(&url, window, cx);
                    cx.notify();
                });
                true
            });
        let mermaid_requests = Rc::new(RefCell::new(Vec::new()));
        let mermaid_seen = Rc::new(RefCell::new(HashSet::new()));
        let mermaid_renderer = mermaid_code_block_renderer(
            self.mermaid_cache.clone(),
            mermaid_requests.clone(),
            mermaid_seen.clone(),
            tab_id,
            self.dark,
            MermaidUiStyle {
                code_font: style.code_font.clone(),
                font_size: style.font_size,
                background: t.background,
                surface: t.surface,
                surface_hover: t.surface_hover,
                border: t.border,
                text: t.text,
                muted: t.muted,
                accent: t.accent,
            },
        );
        let (body, anchors, headings) = render_markdown_ast_with_outline_and_code(
            &cache.ast,
            &cache.markdown,
            &style,
            &theme,
            Some(on_link),
            Some(mermaid_renderer),
            scroll.clone(),
            cx,
        );
        self.preview_cache = Some(cache);
        let seen_mermaid = std::mem::take(&mut *mermaid_seen.borrow_mut());
        self.prune_mermaid_queue(tab_id, &seen_mermaid, cx);
        let pending_mermaid = std::mem::take(&mut *mermaid_requests.borrow_mut());
        for job in pending_mermaid {
            self.ensure_mermaid(job, cx);
        }
        if let Some(tab) = self.tabs.get_mut(tab_index) {
            tab.outline = headings.clone();
            tab.outline_anchors = anchors;
        }
        let mut outer = div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .bg(rgba(t.background));
        outer = outer.child(
            div()
                .id("markdown-preview")
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .track_scroll(&scroll)
                .child(
                    div()
                        .w_full()
                        .max_w(px(820.))
                        .mx_auto()
                        .px(px(32.))
                        .py(px(24.))
                        .child(body),
                ),
        );
        if let Some(ratio) = self
            .tabs
            .get_mut(tab_index)
            .and_then(|tab| tab.preview_sync.take())
        {
            let max = f32::from(scroll.max_offset().y);
            if max > 0. || ratio == 0. {
                scroll.set_offset(point(px(0.), px(-max * ratio)));
            } else {
                // The scroll extent is measured during prepaint; apply the
                // pending ratio once this frame has laid out.
                let pending = scroll.clone();
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(30))
                        .await;
                    let max = f32::from(pending.max_offset().y);
                    pending.set_offset(point(px(0.), px(-max * ratio)));
                    let _ = this.update(cx, |_, cx| cx.notify());
                })
                .detach();
            }
        }
        let outline_button = div()
            .id("markdown-outline-button")
            .absolute()
            .top(px(10.))
            .right(px(12.))
            .h(px(24.))
            .px(px(10.))
            .flex()
            .items_center()
            .rounded(px(6.))
            .bg(rgba(t.surface))
            .border(px(1.))
            .border_color(rgba(t.border))
            .text_size(px(11.))
            .text_color(rgba(t.text))
            .cursor_pointer()
            .on_hover(cx.listener(move |this, hovered, _, cx| {
                this.set_outline_hover(tab_id, true, *hovered, cx);
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(tab) = this.tabs.get_mut(tab_index) {
                    tab.show_outline = !tab.show_outline;
                }
                cx.notify();
            }))
            .child("Outline");
        outer = outer.child(outline_button);
        if show_outline {
            let mut panel = div()
                .id("markdown-outline-panel")
                .on_hover(cx.listener(move |this, hovered, _, cx| {
                    this.set_outline_hover(tab_id, false, *hovered, cx);
                }))
                .absolute()
                .top(px(40.))
                .right(px(12.))
                .w(px(280.))
                .max_h(px(420.))
                .overflow_y_scroll()
                .p(px(6.))
                .rounded(px(10.))
                .bg(rgba(t.surface))
                .border(px(1.))
                .border_color(rgba(t.border))
                .shadow_lg()
                .flex()
                .flex_col()
                .gap(px(1.));
            if headings.is_empty() {
                panel = panel.child(
                    div()
                        .p(px(8.))
                        .text_size(px(11.))
                        .text_color(rgba(t.muted))
                        .child("No headings"),
                );
            }
            for (index, (level, title)) in headings.iter().cloned().enumerate() {
                panel = panel.child(
                    div()
                        .id(("outline-row", index))
                        .h(px(24.))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .pl(px(6. + (level.saturating_sub(1)) as f32 * 10.))
                        .pr(px(6.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .text_size(px(11.))
                        .text_color(rgba(t.text))
                        .hover(move |style| style.bg(rgba(t.surface_hover)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let anchor = this
                                .tabs
                                .get(tab_index)
                                .and_then(|tab| tab.outline_anchors.get(index))
                                .cloned();
                            if let Some(anchor) = anchor {
                                anchor.scroll_to(window, cx);
                            }
                            if let Some(tab) = this.tabs.get_mut(tab_index) {
                                tab.show_outline = false;
                            }
                            cx.notify();
                        }))
                        .child(title),
                );
            }
            outer = outer.child(panel);
        }
        outer.into_any_element()
    }

    fn try_paste_image(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.settings.image_paste {
            return false;
        }
        let Some(index) = self.focused_index() else {
            return false;
        };
        let Some(tab) = self.tabs.get(index) else {
            return false;
        };
        if tab.preview || self.docs[tab.doc].read_only {
            return false;
        }
        let markdown = self.docs[tab.doc]
            .path
            .as_ref()
            .map(|path| {
                let ext = path
                    .extension()
                    .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_default();
                matches!(ext.as_str(), "md" | "markdown" | "mkd")
            })
            .unwrap_or(false);
        if !markdown {
            return false;
        }
        let Ok(mut clipboard) = arboard::Clipboard::new() else {
            return false;
        };
        if clipboard
            .get_text()
            .map(|text| !text.is_empty())
            .unwrap_or(false)
        {
            return false;
        }
        let Ok(image) = clipboard.get_image() else {
            return false;
        };
        if image.bytes.len() > 10 << 20 {
            self.status = "Image is over 10 MB".into();
            cx.notify();
            return true;
        }
        let dir = self.data_dir.join("images");
        let stamp = chrono::Local::now();
        let folder = dir.join(stamp.format("%Y/%m").to_string());
        if let Err(err) = std::fs::create_dir_all(&folder) {
            self.status = err.to_string();
            cx.notify();
            return true;
        }
        let name = format!(
            "{}-{}.png",
            stamp.format("%d-%H%M%S"),
            &zpad_core::draft::new_id()[..4]
        );
        let path = folder.join(name);
        let Some(buffer) = image::RgbaImage::from_raw(
            image.width as u32,
            image.height as u32,
            image.bytes.to_vec(),
        ) else {
            self.status = "Could not read the image".into();
            cx.notify();
            return true;
        };
        if let Err(err) = buffer.save_with_format(&path, image::ImageFormat::Png) {
            self.status = err.to_string();
            cx.notify();
            return true;
        }
        let link = format!("![]({})", urlencoding::encode(&path.display().to_string()));
        let Some(model) = self.docs[tab.doc].model.clone() else {
            return true;
        };
        let Some(editor) = tab.editor.clone() else {
            return true;
        };
        let selections = editor.read(cx).selections();
        let rope = model.read(cx).buffer().rope().clone();
        let mut edits = Vec::new();
        for selection in selections {
            let start = rope.point_utf16_to_offset(selection.start());
            let end = rope.point_utf16_to_offset(selection.end());
            edits.push((start.min(end)..start.max(end), link.clone()));
        }
        if edits.is_empty() {
            edits.push((0..0, link));
        }
        if let Err(err) = model.update(cx, |model, cx| model.edit(edits, cx)) {
            self.status = err.to_string();
        } else {
            self.status = format!("Saved image to {}", folder.display());
        }
        cx.notify();
        true
    }

    fn toggle_preview(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.focused_index() else {
            return;
        };
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        let doc = &self.docs[tab.doc];
        if doc.is_pending() || doc.is_deferred() {
            self.status = "The file is not loaded yet".into();
            cx.notify();
            return;
        }
        if doc.is_hex() {
            self.status = "Hex files do not have a Markdown preview".into();
            cx.notify();
            return;
        }
        if doc.is_large() {
            self.status = "File is too large to preview".into();
            cx.notify();
            return;
        }
        let markdown = doc
            .path
            .as_ref()
            .map(|path| {
                let ext = path
                    .extension()
                    .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_default();
                matches!(ext.as_str(), "md" | "markdown" | "mkd")
            })
            .unwrap_or_else(|| {
                doc.model().is_some_and(|model| {
                    model
                        .read(cx)
                        .language_id()
                        .is_some_and(|id| id.as_ref() == "markdown")
                })
            });
        if !markdown {
            self.status = "Markdown preview is only available for Markdown".into();
            cx.notify();
            return;
        }
        let Some(model) = doc.model() else {
            return;
        };
        let text_len = model.read(cx).buffer().len();
        let lines = model.read(cx).buffer().line_count();
        if !tab.preview && (text_len > 1 << 20 || lines > 10_000) {
            self.status = "File is too large to preview".into();
            cx.notify();
            return;
        }
        if tab.preview {
            // Leaving the preview: carry its scroll ratio back to the editor.
            let max = f32::from(tab.preview_scroll.max_offset().y);
            let ratio = if max > 0. {
                (-f32::from(tab.preview_scroll.offset().y) / max).clamp(0., 1.)
            } else {
                0.
            };
            if let Some(editor) = tab.editor.clone() {
                let height = editor.read(cx).scroll_height().unwrap_or(px(0.));
                let y = px(f32::from(height) * ratio);
                editor.update(cx, |editor, cx| {
                    editor.set_scroll_position(gpui::point(px(0.), y), cx);
                });
            }
            tab.preview_sync = None;
        } else {
            // Opening the preview: start at the editor's relative position.
            let ratio = tab
                .editor
                .as_ref()
                .and_then(|editor| {
                    let height = editor.read(cx).scroll_height()?;
                    let height = f32::from(height);
                    if height <= 1. {
                        None
                    } else {
                        Some(
                            (f32::from(editor.read(cx).scroll_position().y) / height).clamp(0., 1.),
                        )
                    }
                })
                .unwrap_or(0.);
            tab.preview_sync = Some(ratio);
        }
        tab.preview = !tab.preview;
        self.status.clear();
        cx.notify();
    }

    fn open_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.len() < 2 {
            self.status = "Open at least two tabs to compare".into();
            cx.notify();
            return;
        }
        let Some(active_index) = self.focused_index() else {
            self.status = "Open two different documents to compare".into();
            cx.notify();
            return;
        };
        let active_doc = self.tabs[active_index].doc;
        let other_doc = self
            .tabs
            .iter()
            .enumerate()
            .find(|(index, tab)| *index != active_index && tab.doc != active_doc)
            .map(|(_, tab)| tab.doc)
            .unwrap_or(active_doc);
        if other_doc == active_doc {
            self.status = "Open two different documents to compare".into();
            cx.notify();
            return;
        }
        self.open_diff_between(active_doc, other_doc, window, cx);
    }

    fn open_diff_between(
        &mut self,
        a: usize,
        b: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.diff_a = Some(a);
        self.diff_b = Some(b);
        self.show_diff = true;
        self.build_diff(window, cx);
    }

    fn compare_with_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else {
            self.status = "Open a text document first".into();
            cx.notify();
            return;
        };
        if self.docs[tab.doc].is_large()
            || self.docs[tab.doc].is_qem()
            || self.docs[tab.doc].is_hex()
        {
            self.status = "Compare needs an editable text document".into();
            cx.notify();
            return;
        }
        let Some(path) = rfd::FileDialog::new()
            .add_filter("All files", &["*"])
            .pick_file()
        else {
            return;
        };
        let base_doc = self.docs[tab.doc].id;
        if let Some(index) = self.focused_index() {
            // Keep the comparison base from being evicted as a preview tab
            // while the target opens.
            self.tabs[index].transient = false;
        }
        self.pending_compare = Some(PendingCompare {
            base_doc,
            target: path.clone(),
        });
        self.status = "Opening comparison file…".into();
        self.open_path(path, window, cx);
    }

    fn finish_pending_compare_for(
        &mut self,
        doc_index: usize,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_compare.clone() else {
            return;
        };
        if !same_path(path, &pending.target) {
            return;
        }
        if self
            .docs
            .get(doc_index)
            .is_none_or(DocumentState::is_pending)
        {
            // The open executor will call us again when this document lands.
            return;
        }
        self.pending_compare = None;
        let Some(base_index) = self.doc_index_by_id(pending.base_doc) else {
            self.status = "The original comparison document was closed".into();
            cx.notify();
            return;
        };
        if self.docs[doc_index].is_large()
            || self.docs[doc_index].is_qem()
            || self.docs[doc_index].is_hex()
        {
            self.status = "Large, Qem and hex documents cannot be compared".into();
            cx.notify();
            return;
        }
        self.open_diff_between(base_index, doc_index, window, cx);
    }

    fn build_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.diff = None;
        self.diff_identical = false;
        self.status.clear();
        let (Some(a), Some(b)) = (self.diff_a, self.diff_b) else {
            self.status = "Choose two documents".into();
            cx.notify();
            return;
        };
        if a == b {
            self.status = "Choose two different documents".into();
            cx.notify();
            return;
        }
        if self.docs[a].is_large() || self.docs[b].is_large() {
            self.status = "Large-file virtual views cannot be compared".into();
            cx.notify();
            return;
        }
        if self.docs[a].is_hex() || self.docs[b].is_hex() {
            self.status = "Hex views cannot be compared".into();
            cx.notify();
            return;
        }
        let (Some(old_model), Some(new_model)) = (self.docs[a].model(), self.docs[b].model())
        else {
            return;
        };
        let old_text = old_model.read(cx).text();
        let new_text = new_model.read(cx).text();
        for text in [&old_text, &new_text] {
            if text.len() > 1 << 20 || file::line_count(text) > 20_000 {
                self.status = "Each side is limited to 1 MB and 20,000 lines".into();
                cx.notify();
                return;
            }
            if text.is_empty() {
                self.status = "Each side needs some text".into();
                cx.notify();
                return;
            }
        }
        if old_text == new_text {
            self.diff_identical = true;
            self.status = "The two documents are identical".into();
            cx.notify();
            return;
        }
        let old = cx.new(|_| TextModel::new(&old_text));
        let new = cx.new(|_| TextModel::new(&new_text));
        let diff = cx.new(|cx| DiffEditor::new(old, new, window, cx));
        let ignore_whitespace = self.diff_ignore_whitespace;
        let ignore_case = self.diff_ignore_case;
        let ignore_blank_lines = self.diff_ignore_blank_lines;
        diff.update(cx, |diff, cx| {
            let mut options = diff.options().clone();
            options.ignore_trim_whitespace = ignore_whitespace;
            options.ignore_case = ignore_case;
            options.ignore_blank_lines = ignore_blank_lines;
            diff.update_options(options, cx);
        });
        self.diff = Some(diff);
        cx.notify();
    }

    fn update_diff_options(&mut self, cx: &mut Context<Self>) {
        let ignore_whitespace = self.diff_ignore_whitespace;
        let ignore_case = self.diff_ignore_case;
        let ignore_blank_lines = self.diff_ignore_blank_lines;
        if let Some(diff) = self.diff.clone() {
            diff.update(cx, |diff, cx| {
                let mut options = diff.options().clone();
                options.ignore_trim_whitespace = ignore_whitespace;
                options.ignore_case = ignore_case;
                options.ignore_blank_lines = ignore_blank_lines;
                diff.update_options(options, cx);
            });
        }
        cx.notify();
    }

    fn toggle_diff_option(&mut self, which: u8, cx: &mut Context<Self>) {
        match which {
            0 => self.diff_ignore_whitespace = !self.diff_ignore_whitespace,
            1 => self.diff_ignore_case = !self.diff_ignore_case,
            _ => self.diff_ignore_blank_lines = !self.diff_ignore_blank_lines,
        }
        self.update_diff_options(cx);
    }

    fn diff_patch(&self, cx: &App) -> Option<String> {
        let diff = self.diff.as_ref()?;
        let changes = diff.read(cx).line_changes()?;
        let a = self.diff_a?;
        let b = self.diff_b?;
        let old = self.docs.get(a)?.model()?.read(cx).text();
        let new = self.docs.get(b)?.model()?.read(cx).text();
        Some(unified_patch(
            &old,
            &new,
            &self.doc_name(&self.docs[a]),
            &self.doc_name(&self.docs[b]),
            &changes,
        ))
    }

    fn copy_diff_patch(&mut self, cx: &mut Context<Self>) {
        match self.diff_patch(cx) {
            Some(patch) => {
                cx.write_to_clipboard(ClipboardItem::new_string(patch));
                self.status = "Patch copied".into();
            }
            None => self.status = "There is no diff to export".into(),
        }
        cx.notify();
    }

    fn export_diff_patch(&mut self, cx: &mut Context<Self>) {
        let Some(patch) = self.diff_patch(cx) else {
            self.status = "There is no diff to export".into();
            cx.notify();
            return;
        };
        let Some(path) = rfd::FileDialog::new()
            .set_file_name("zpad-diff.patch")
            .add_filter("Patch", &["patch", "diff"])
            .save_file()
        else {
            return;
        };
        match std::fs::write(&path, patch) {
            Ok(()) => self.status = format!("Patch saved to {}", path.display()),
            Err(err) => self.status = err.to_string(),
        }
        cx.notify();
    }

    fn set_diff_side(&mut self, side: u8, doc: usize, window: &mut Window, cx: &mut Context<Self>) {
        if side == 0 {
            self.diff_a = Some(doc);
        } else {
            self.diff_b = Some(doc);
        }
        self.diff_picker = None;
        self.build_diff(window, cx);
    }

    fn diff_hunk(&mut self, next: bool, cx: &mut Context<Self>) {
        if let Some(diff) = self.diff.clone() {
            diff.update(cx, |diff, cx| diff.go_to_diff(next, cx));
        }
    }

    fn open_search_panel(&mut self, cx: &mut Context<Self>) {
        self.show_settings = false;
        self.show_tools = false;
        self.context_menu = None;
        self.close_large_find(cx);
        self.search_open = true;
        cx.notify();
    }

    fn close_search_panel(&mut self, cx: &mut Context<Self>) {
        self.search_open = false;
        cx.notify();
    }

    /// Open documents in tab order, one entry per document even when it is
    /// shown in several tabs.
    fn open_doc_indices(&self) -> Vec<usize> {
        let mut seen = HashSet::new();
        self.tabs
            .iter()
            .map(|tab| tab.doc)
            .filter(|doc| seen.insert(*doc))
            .collect()
    }

    fn search_options(&self) -> search::SearchOptions {
        search::SearchOptions {
            case_sensitive: self.search_case,
            whole_word: self.search_word,
            regex: self.search_regex,
        }
    }

    /// Drops the scan on its way: its generation is old, so results that
    /// still arrive are ignored. The worker polls the cancel flag between
    /// matches, so a large document stops promptly too.
    fn stop_search(&mut self) {
        self.search_generation = self.search_generation.wrapping_add(1);
        if let Some(cancel) = self.search_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Typing or changing a toggle invalidates the rows: they no longer
    /// stand for what the panel shows, and a scan on its way is dropped.
    fn search_input_changed(&mut self, cx: &mut Context<Self>) {
        self.stop_search();
        self.search_busy = false;
        self.search_rows.clear();
        self.search_sel = 0;
        self.search_error.clear();
        self.search_truncated = false;
        self.search_skipped = 0;
        self.search_collapsed.clear();
        self.search_file_filter = None;
        self.status.clear();
        cx.notify();
    }

    fn use_search_history(&mut self, query: String, cx: &mut Context<Self>) {
        self.search_query = query;
        self.search_input_changed(cx);
        self.run_search(cx);
    }

    fn remove_search_history(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.settings.search_history.len() {
            self.settings.search_history.remove(index);
            self.persist.settings(&self.settings);
            cx.notify();
        }
    }

    fn clear_search_history(&mut self, cx: &mut Context<Self>) {
        self.settings.search_history.clear();
        self.persist.settings(&self.settings);
        self.status = "Search history cleared".into();
        cx.notify();
    }

    fn cancel_search(&mut self, cx: &mut Context<Self>) {
        if !self.search_busy {
            return;
        }
        self.stop_search();
        self.search_busy = false;
        self.search_rows.clear();
        self.search_sel = 0;
        self.status = "Search cancelled".into();
        cx.notify();
    }

    fn current_search_hex_mode(&self, doc_index: usize) -> bool {
        self.docs
            .get(doc_index)
            .and_then(DocumentState::hex)
            .is_some()
            && (self.search_hex || looks_like_hex_query(&self.search_query))
    }

    /// Current-file search handles its four storage backends directly. Text
    /// and large documents reuse the normal scan worker; Qem and Hex return
    /// their results synchronously because their engines are single-owner.
    fn run_current_search(&mut self, cx: &mut Context<Self>) -> bool {
        if self.search_scope != SearchScope::CurrentFile {
            return false;
        }
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            self.search_busy = false;
            self.status = "Open a file to search".into();
            cx.notify();
            return true;
        };
        let query = self.search_query.clone();
        self.settings.record_search(&query);
        self.persist.settings(&self.settings);
        if self.search_hex && !self.docs[doc_index].is_hex() {
            self.search_busy = false;
            self.search_error = "Hex search is available for binary documents".into();
            self.status = self.search_error.clone();
            cx.notify();
            return true;
        }
        let target = SearchTarget::Doc(doc_index);
        if self.docs[doc_index].is_hex() {
            if self.search_regex {
                self.search_busy = false;
                self.search_error =
                    "Regex is not used in hex view; use ?? as a wildcard byte".into();
                self.status = self.search_error.clone();
                cx.notify();
                return true;
            }
            let Some(hex) = self.docs[doc_index].hex() else {
                return true;
            };
            let bytes = hex.bytes.clone();
            let hex_mode = self.current_search_hex_mode(doc_index);
            let pattern = if hex_mode {
                match parse_hex_pattern(&query) {
                    Some(pattern) => pattern,
                    None => {
                        self.search_busy = false;
                        self.search_error =
                            "Enter hex bytes separated by spaces, e.g. 48 8B ?? ?? 89".into();
                        self.status = self.search_error.clone();
                        cx.notify();
                        return true;
                    }
                }
            } else {
                query.as_bytes().iter().map(|byte| Some(*byte)).collect()
            };
            let hits = scan_hex_pattern(&bytes, &pattern, 2000);
            let hit_count = hits.len();
            let mut rows = Vec::with_capacity(hits.len() + 1);
            rows.push(SearchRow::header(target.clone(), hits.len()));
            for offset in hits {
                rows.push(SearchRow::hit(
                    target.clone(),
                    search::Hit {
                        start: offset,
                        end: offset + pattern.len(),
                        line: offset / 16,
                        column: offset % 16,
                    },
                    hex_search_preview(&bytes, offset, pattern.len()),
                ));
            }
            self.search_busy = false;
            self.search_cancel = None;
            self.search_rows = rows;
            self.search_sel = usize::from(self.search_rows.len() > 1);
            self.search_truncated = hit_count >= 2000;
            self.search_skipped = 0;
            self.status = format!(
                "{} matches in current file",
                self.search_rows.len().saturating_sub(1)
            );
            cx.notify();
            return true;
        }
        if self.docs[doc_index].is_qem() {
            let Some(shared) = self.docs[doc_index].qem().cloned() else {
                return true;
            };
            if self.search_regex || self.search_hex {
                self.search_busy = false;
                self.search_error = "Qem huge files support literal text search only".into();
                self.status = self.search_error.clone();
                cx.notify();
                return true;
            }
            let hits = shared.borrow().find_all(&query, 2000);
            let hit_count = hits.len();
            let mut rows = Vec::with_capacity(hits.len() + 1);
            rows.push(SearchRow::header(target.clone(), hits.len()));
            for (start, end) in hits {
                rows.push(SearchRow::hit(
                    target.clone(),
                    search::Hit {
                        start: 0,
                        end: start.col0(),
                        line: start.line0(),
                        column: start.col0(),
                    },
                    format!(
                        "Ln {}, Col {} → Ln {}, Col {}",
                        start.line0() + 1,
                        start.col0() + 1,
                        end.line0() + 1,
                        end.col0() + 1
                    ),
                ));
            }
            self.search_busy = false;
            self.search_cancel = None;
            self.search_rows = rows;
            self.search_sel = usize::from(self.search_rows.len() > 1);
            self.search_truncated = hit_count >= 2000;
            self.search_skipped = 0;
            self.status = format!(
                "{} matches in current file",
                self.search_rows.len().saturating_sub(1)
            );
            cx.notify();
            return true;
        }
        if self.docs[doc_index].is_large()
            && self.docs[doc_index]
                .large()
                .and_then(|large| large.source.index())
                .is_none()
        {
            self.search_busy = false;
            self.search_error = "Large file is still indexing".into();
            self.status = self.search_error.clone();
            cx.notify();
            return true;
        }
        let input = if let Some(model) = self.docs[doc_index].model() {
            SearchInput::Snapshot {
                target,
                snapshot: model.read(cx).buffer().snapshot(),
            }
        } else if let Some(large) = self.docs[doc_index].large() {
            let Some(index) = large.source.index() else {
                return true;
            };
            SearchInput::Mmap {
                target,
                snapshot: large.source.snapshot().clone(),
                index: index.clone(),
            }
        } else {
            self.search_busy = false;
            self.search_error = "This document cannot be searched".into();
            cx.notify();
            return true;
        };
        self.stop_search();
        let cancel = Arc::new(AtomicBool::new(false));
        let generation = self.search_generation;
        self.search_cancel = Some(cancel.clone());
        self.search_busy = true;
        self.status = "Searching…".into();
        let options = self.search_options();
        let query_for_worker = query.clone();
        cx.spawn(async move |this, cx| {
            let task = cx.background_executor().spawn(async move {
                scan_documents(vec![input], &query_for_worker, options, &cancel)
            });
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.search_generation != generation {
                    return;
                }
                this.search_busy = false;
                this.search_cancel = None;
                match result {
                    Ok(scan) if !scan.cancelled => {
                        let stale = scan.versions.iter().any(|(doc, version)| {
                            let Some(state) = this.docs.get(*doc) else {
                                return true;
                            };
                            if let Some(model) = state.model() {
                                model.read(cx).version() as u64 != *version
                            } else if let Some(large) = state.large() {
                                large.source.version() != *version
                            } else {
                                false
                            }
                        });
                        if stale {
                            this.search_rows.clear();
                            this.search_sel = 0;
                            this.search_busy = false;
                            this.status = "The document changed during the search".into();
                            cx.notify();
                            return;
                        }
                        this.search_rows = scan.rows;
                        this.search_truncated = scan.truncated;
                        this.search_skipped = scan.skipped;
                        this.search_error.clear();
                        this.search_sel = this
                            .search_rows
                            .iter()
                            .position(|row| row.hit.is_some())
                            .unwrap_or(0);
                        this.status = format!(
                            "{} matches in current file",
                            this.search_rows
                                .iter()
                                .filter(|row| row.hit.is_some())
                                .count()
                        );
                    }
                    Ok(_) => {
                        this.search_rows.clear();
                        this.search_sel = 0;
                    }
                    Err(err) => {
                        this.search_rows.clear();
                        this.search_sel = 0;
                        this.search_error = err;
                        this.status = this.search_error.clone();
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
        true
    }

    /// Searches inside the current editor selection. The text is bounded by
    /// the selection, so this can stay synchronous and reuse the same result
    /// rows as the other scopes.
    fn run_selection_search(&mut self, cx: &mut Context<Self>) -> bool {
        if self.search_scope != SearchScope::Selection {
            return false;
        }
        if self.search_hex {
            self.search_busy = false;
            self.search_error = "Hex search is not available in a selection".into();
            self.status = self.search_error.clone();
            cx.notify();
            return true;
        }
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            self.search_busy = false;
            self.status = "Open a file to search".into();
            cx.notify();
            return true;
        };
        if self.docs[doc_index].is_large()
            || self.docs[doc_index].is_qem()
            || self.docs[doc_index].is_hex()
        {
            self.search_busy = false;
            self.status = "Selection search needs an editable text document".into();
            cx.notify();
            return true;
        }
        let Some(editor) = self.active_tab().and_then(|tab| tab.editor.clone()) else {
            self.search_busy = false;
            self.status = "This tab has no text editor".into();
            cx.notify();
            return true;
        };
        let Some(model) = self.docs[doc_index].model().cloned() else {
            return true;
        };
        let selection = editor
            .read(cx)
            .selections()
            .into_iter()
            .find(|selection| selection.anchor != selection.head);
        let Some(selection) = selection else {
            self.search_busy = false;
            self.status = "Select the text to search first".into();
            cx.notify();
            return true;
        };
        let (start, end) = if (selection.anchor.row, selection.anchor.column)
            <= (selection.head.row, selection.head.column)
        {
            (selection.anchor, selection.head)
        } else {
            (selection.head, selection.anchor)
        };
        let query = self.search_query.clone();
        self.settings.record_search(&query);
        self.persist.settings(&self.settings);
        let searcher = match search::Searcher::new(&query, self.search_options()) {
            Ok(searcher) => searcher,
            Err(err) => {
                self.search_busy = false;
                self.search_error = err.to_string();
                self.status = self.search_error.clone();
                cx.notify();
                return true;
            }
        };
        let hit_rows = {
            let model = model.read(cx);
            // The model stores LF in its rope; searching the LF form keeps
            // byte offsets aligned with `offset_at` for CRLF documents.
            let text = model.value_in_range(start..end, EndOfLinePreference::Lf);
            if text.len() > 2 << 20 {
                self.search_busy = false;
                self.status = "Selection search is limited to 2 MB".into();
                cx.notify();
                return true;
            }
            let base_offset = model.offset_at(start);
            let rope = model.buffer().rope();
            let target = SearchTarget::Doc(doc_index);
            let mut rows = Vec::new();
            for hit in searcher.search(&text, 2000) {
                let doc_start = base_offset + hit.start;
                let doc_end = base_offset + hit.end;
                let start = model.position_at(doc_start);
                let line_text = rope.line(start.row);
                rows.push(SearchRow::hit(
                    target.clone(),
                    search::Hit {
                        start: doc_start,
                        end: doc_end,
                        line: start.row as usize,
                        column: start.column as usize,
                    },
                    clip_preview(&line_text, hit.column),
                ));
            }
            rows
        };
        let count = hit_rows.len();
        let mut rows = Vec::with_capacity(count + 1);
        rows.push(SearchRow::header(SearchTarget::Doc(doc_index), count));
        rows.extend(hit_rows);
        self.search_busy = false;
        self.search_cancel = None;
        self.search_rows = rows;
        self.search_sel = usize::from(self.search_rows.len() > 1);
        self.search_truncated = count >= 2000;
        self.search_skipped = 0;
        self.status = format!("{count} matches in selection");
        cx.notify();
        true
    }

    fn run_search(&mut self, cx: &mut Context<Self>) {
        self.stop_search();
        self.search_rows.clear();
        self.search_sel = 0;
        self.search_error.clear();
        self.search_truncated = false;
        self.search_skipped = 0;
        if self.search_query.is_empty() {
            self.search_busy = false;
            self.status.clear();
            cx.notify();
            return;
        }
        if self.run_selection_search(cx) {
            return;
        }
        if self.run_current_search(cx) {
            return;
        }
        if self.search_scope != SearchScope::CurrentFile && self.search_hex {
            self.search_busy = false;
            self.search_error = "Hex search is available for the current file only".into();
            self.status = self.search_error.clone();
            cx.notify();
            return;
        }
        let folder_root = if self.search_scope == SearchScope::Workspace {
            match self.workspace.clone() {
                Some(root) => Some(root),
                None => {
                    self.search_busy = false;
                    self.status = "Open a folder to search the workspace".into();
                    cx.notify();
                    return;
                }
            }
        } else {
            None
        };
        let mut inputs = Vec::new();
        let mut skipping_index = false;
        if folder_root.is_none() {
            for doc in self.open_doc_indices() {
                if let Some(model) = self.docs[doc].model() {
                    inputs.push(SearchInput::Snapshot {
                        target: SearchTarget::Doc(doc),
                        snapshot: model.read(cx).buffer().snapshot(),
                    });
                } else if let Some(large) = self.docs[doc].large() {
                    if let Some(index) = large.source.index() {
                        inputs.push(SearchInput::Mmap {
                            target: SearchTarget::Doc(doc),
                            snapshot: large.source.snapshot().clone(),
                            index: index.clone(),
                        });
                    } else {
                        skipping_index = true;
                    }
                }
            }
            if inputs.is_empty() {
                self.search_busy = false;
                self.status = if skipping_index {
                    "Large file is still indexing".into()
                } else {
                    "No open files to search".into()
                };
                cx.notify();
                return;
            }
        }
        let path_filter =
            SearchPathFilter::new(&self.search_include_filter, &self.search_exclude_filter);
        let query = self.search_query.clone();
        self.settings.record_search(&query);
        self.persist.settings(&self.settings);
        let options = self.search_options();
        let cancel = Arc::new(AtomicBool::new(false));
        let generation = self.search_generation;
        self.search_cancel = Some(cancel.clone());
        self.search_busy = true;
        self.status = "Searching…".into();
        cx.notify();
        let show_hidden = self.settings.show_hidden;
        cx.spawn(async move |this, cx| {
            let task = if let Some(root) = folder_root {
                let query = query.clone();
                let cancel = cancel.clone();
                let path_filter = path_filter.clone();
                cx.background_executor().spawn(async move {
                    scan_folder(root, &query, options, &cancel, show_hidden, path_filter)
                })
            } else {
                cx.background_executor()
                    .spawn(async move { scan_documents(inputs, &query, options, &cancel) })
            };
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.search_generation != generation {
                    return;
                }
                this.search_busy = false;
                this.search_cancel = None;
                match result {
                    Ok(scan) => {
                        if scan.cancelled {
                            this.search_rows.clear();
                            this.search_sel = 0;
                            return;
                        }
                        let stale = scan
                            .versions
                            .iter()
                            .filter(|(doc, version)| {
                                let Some(state) = this.docs.get(*doc) else {
                                    return true;
                                };
                                if let Some(large) = state.large() {
                                    large.source.version() != *version
                                } else if let Some(model) = state.model() {
                                    model.read(cx).version() as u64 != *version
                                } else {
                                    true
                                }
                            })
                            .map(|(doc, _)| *doc)
                            .collect::<HashSet<_>>();
                        let open = this.open_doc_indices().into_iter().collect::<HashSet<_>>();
                        let mut rows = Vec::with_capacity(scan.rows.len());
                        let mut keep = false;
                        for row in scan.rows {
                            match &row.target {
                                SearchTarget::Doc(doc) => {
                                    if row.hit.is_none() {
                                        keep = open.contains(doc);
                                    }
                                    if keep && !stale.contains(doc) {
                                        rows.push(row);
                                    }
                                }
                                SearchTarget::Path(_) => rows.push(row),
                            }
                        }
                        this.search_rows = rows;
                        this.search_truncated = scan.truncated || skipping_index;
                        this.search_skipped = scan.skipped;
                        this.search_sel = this
                            .search_rows
                            .iter()
                            .position(|row| row.hit.is_some())
                            .unwrap_or(0);
                        let matches = this.search_rows.iter().filter(|r| r.hit.is_some()).count();
                        let files = this.search_rows.iter().filter(|r| r.hit.is_none()).count();
                        this.status = if matches == 0 {
                            "No matches".into()
                        } else {
                            let mut status = format!("{matches} matches in {files} files");
                            if scan.truncated {
                                status.push_str(" · truncated");
                            }
                            if skipping_index {
                                status.push_str(" · large file still indexing");
                            }
                            if scan.skipped > 0 {
                                status.push_str(&format!(" · {} skipped", scan.skipped));
                            }
                            status
                        };
                    }
                    Err(err) => {
                        this.search_rows.clear();
                        this.search_sel = 0;
                        this.search_error = err;
                        this.status = this.search_error.clone();
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn preview_current_replace(
        &mut self,
        replacement: String,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(doc_index) = self.active_tab().map(|tab| tab.doc) else {
            return Err("Open a file first".into());
        };
        let query = self.search_query.clone();
        let options = self.search_options();
        if self.docs[doc_index].is_hex() {
            let Some(hex) = self.docs[doc_index].hex() else {
                return Err("The hex document is no longer open".into());
            };
            let hex_mode = self.search_hex || looks_like_hex_query(&query);
            let pattern = if hex_mode {
                parse_hex_pattern(&query)
                    .ok_or_else(|| "Enter a hex pattern, e.g. 48 8B ?? ?? 89".to_string())?
            } else {
                query.as_bytes().iter().map(|byte| Some(*byte)).collect()
            };
            let hits = scan_hex_pattern(&hex.bytes, &pattern, 20_000);
            if hits.is_empty() {
                return Err("No matches in the current file".into());
            }
            let sample = hex_search_preview(&hex.bytes, hits[0], pattern.len());
            let after = parse_hex_replacement(&replacement);
            let answer = rfd::MessageDialog::new()
                .set_title("Replace in current file")
                .set_description(format!(
                    "{} matches · pattern {} bytes → {} bytes\n\n{}\n\nApply all?",
                    hits.len(),
                    pattern.len(),
                    after.len(),
                    sample
                ))
                .set_buttons(rfd::MessageButtons::YesNo)
                .set_level(rfd::MessageLevel::Info)
                .show();
            if !matches!(answer, rfd::MessageDialogResult::Yes) {
                return Err("Replace cancelled".into());
            }
            let first = hits[0];
            let Some(hex) = self.docs[doc_index].hex_mut() else {
                return Err("The hex document is no longer open".into());
            };
            let bytes = Arc::make_mut(&mut hex.bytes);
            for offset in hits.iter().rev().copied() {
                let end = offset + pattern.len();
                if end > bytes.len() {
                    continue;
                }
                let before = bytes[offset..end].to_vec();
                bytes.splice(offset..end, after.iter().copied());
                hex.undo.push(HexEdit::Replace {
                    offset,
                    before,
                    after: after.clone(),
                });
            }
            hex.size = bytes.len() as u64;
            hex.dirty = true;
            hex.clear_selection();
            hex.invalidate_analysis();
            hex.search_hits.clear();
            hex.cursor = first.min(hex.bytes.len().saturating_sub(1));
            let count = hits.len();
            self.status = format!("Replaced {count} hex matches");
            self.schedule_hex_draft(doc_index, cx);
            cx.notify();
            self.run_search(cx);
            return Ok(());
        }
        if self.docs[doc_index].is_qem() {
            if options.regex || self.search_hex {
                return Err("Qem huge files support literal replacement only".into());
            }
            let Some(shared) = self.docs[doc_index].qem().cloned() else {
                return Err("The Qem document is no longer open".into());
            };
            let hits = shared.borrow().find_all(&query, 20_000);
            if hits.is_empty() {
                return Err("No matches in the current file".into());
            }
            let sample = format!(
                "First match at Ln {}, Col {}",
                hits[0].0.line0() + 1,
                hits[0].0.col0() + 1
            );
            let answer = rfd::MessageDialog::new()
                .set_title("Replace in current file")
                .set_description(format!(
                    "{} literal matches\n\n{sample}\n\nApply all?",
                    hits.len()
                ))
                .set_buttons(rfd::MessageButtons::YesNo)
                .set_level(rfd::MessageLevel::Info)
                .show();
            if !matches!(answer, rfd::MessageDialogResult::Yes) {
                return Err("Replace cancelled".into());
            }
            let count = shared
                .borrow_mut()
                .replace_all_literal(&query, &replacement, 20_000)?;
            self.docs[doc_index].line_count = shared.borrow().row_count();
            self.status = format!("Replaced {count} Qem matches");
            cx.notify();
            self.run_search(cx);
            return Ok(());
        }
        if self.docs[doc_index].is_large() || self.docs[doc_index].read_only {
            return Err("This view is read-only; use Qem for editable huge files".into());
        }
        let Some(model) = self.docs[doc_index].model().cloned() else {
            return Err("This document cannot be replaced".into());
        };
        let snapshot = model.read(cx).buffer().snapshot();
        let version = model.read(cx).version();
        let doc_id = self.docs[doc_index].id;
        let query_for_worker = query.clone();
        let replacement_for_worker = replacement.clone();
        self.status = "Preparing replace…".into();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let computed = cx
                .background_executor()
                .spawn(async move {
                    compute_text_replace(
                        snapshot,
                        &query_for_worker,
                        &replacement_for_worker,
                        options,
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match computed {
                    Ok(computed) => {
                        let still_same = this
                            .docs
                            .iter()
                            .position(|doc| doc.id == doc_id)
                            .and_then(|index| this.docs[index].model())
                            .map(|model| model.read(cx).version() == version)
                            .unwrap_or(false);
                        if !still_same {
                            this.status = "The document changed while preparing the replace".into();
                        } else {
                            let sample = computed.sample;
                            this.show_decision(
                                DialogKind::ReplaceText {
                                    doc_id,
                                    version,
                                    count: computed.count,
                                    sample: sample.clone(),
                                    new_text: computed.new_text,
                                },
                                "Replace in current file",
                                format!(
                                    "{} matches\n\nFirst: {sample}\n\nApply all?",
                                    computed.count
                                ),
                                vec!["Replace", "Cancel"],
                                cx,
                            );
                        }
                    }
                    Err(err) => this.status = err,
                }
                cx.notify();
            });
        })
        .detach();
        Ok(())
    }

    fn start_workspace_replace(&mut self, replacement: String, cx: &mut Context<Self>) {
        let Some(root) = self.workspace.clone() else {
            self.status = "Open a folder before replacing".into();
            cx.notify();
            return;
        };
        if self.search_scope != SearchScope::Workspace || self.search_query.is_empty() {
            self.status = "Search the workspace before replacing".into();
            cx.notify();
            return;
        }
        let query = self.search_query.clone();
        let options = self.search_options();
        let mut skip_paths = HashSet::new();
        for doc in &self.docs {
            if let Some(path) = &doc.path
                && self.doc_is_dirty(doc, cx)
            {
                skip_paths.insert(path.clone());
            }
        }
        let show_hidden = self.settings.show_hidden;
        let filter =
            SearchPathFilter::new(&self.search_include_filter, &self.search_exclude_filter);
        self.replace_generation = self.replace_generation.wrapping_add(1);
        let generation = self.replace_generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.replace_cancel = Some(cancel.clone());
        self.replace_preview = None;
        self.replace_checked.clear();
        self.replace_busy = true;
        self.status = "Preparing replace preview…".into();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let task = cx.background_executor().spawn(async move {
                build_replace_preview(
                    root,
                    &query,
                    &replacement,
                    options,
                    skip_paths,
                    show_hidden,
                    filter,
                    &cancel,
                )
            });
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.replace_generation != generation {
                    return;
                }
                this.replace_busy = false;
                this.replace_cancel = None;
                match result {
                    Ok(preview) => {
                        let matches = preview.total_matches;
                        let files = preview.files.len();
                        if matches == 0 {
                            this.status = if preview.skipped > 0 {
                                format!("No matches to replace · {} files skipped", preview.skipped)
                            } else {
                                "No matches to replace".into()
                            };
                            this.replace_preview = None;
                            this.replace_checked.clear();
                        } else {
                            this.status =
                                format!("{matches} matches in {files} files ready to replace");
                            this.replace_checked =
                                preview.files.iter().map(|file| file.path.clone()).collect();
                            this.replace_preview = Some(preview);
                        }
                    }
                    Err(err) => this.status = err,
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn replace_preview_key(&mut self, key: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        if self.replace_preview.is_none() {
            return false;
        }
        match key.key.as_str() {
            "escape" => self.cancel_workspace_replace(cx),
            "enter" => {
                if !self.replace_busy {
                    self.apply_workspace_replace(cx);
                }
            }
            _ => return false,
        }
        true
    }

    fn apply_workspace_replace(&mut self, cx: &mut Context<Self>) {
        let Some(mut preview) = self.replace_preview.take() else {
            return;
        };
        preview
            .files
            .retain(|file| self.replace_checked.contains(&file.path));
        preview.total_matches = preview.files.iter().map(|file| file.count).sum();
        if preview.files.is_empty() {
            self.replace_preview = Some(preview);
            self.status = "Select at least one file to replace".into();
            cx.notify();
            return;
        }
        self.replace_generation = self.replace_generation.wrapping_add(1);
        let generation = self.replace_generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.replace_cancel = Some(cancel.clone());
        self.replace_busy = true;
        self.status = "Replacing…".into();
        cx.notify();
        let restore = preview.clone();
        cx.spawn(async move |this, cx| {
            let task = cx
                .background_executor()
                .spawn(async move { apply_replace_preview(&restore, &cancel) });
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.replace_generation != generation {
                    return;
                }
                this.replace_busy = false;
                this.replace_cancel = None;
                match result {
                    Ok(report) => {
                        for path in report.replaced_paths {
                            if let Some(index) = this
                                .docs
                                .iter()
                                .position(|doc| doc.path.as_deref() == Some(path.as_path()))
                                && !this.doc_is_dirty(&this.docs[index], cx)
                            {
                                this.reload_external(index, cx);
                            }
                        }
                        this.search_rows.clear();
                        this.search_sel = 0;
                        this.search_open = false;
                        this.replace_checked.clear();
                        this.status = format!(
                            "Replaced {} matches in {} files{}{}",
                            report.matches,
                            report.files,
                            if report.skipped > 0 {
                                format!(" · {} skipped", report.skipped)
                            } else {
                                String::new()
                            },
                            if report.conflicts > 0 {
                                format!(" · {} changed during replace", report.conflicts)
                            } else {
                                String::new()
                            }
                        );
                    }
                    Err(err) => this.status = err,
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn cancel_workspace_replace(&mut self, cx: &mut Context<Self>) {
        self.replace_generation = self.replace_generation.wrapping_add(1);
        if let Some(cancel) = self.replace_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.replace_busy = false;
        self.replace_preview = None;
        self.replace_checked.clear();
        self.status = "Replace cancelled".into();
        cx.notify();
    }

    fn search_target_key(target: &SearchTarget) -> String {
        match target {
            SearchTarget::Doc(index) => format!("doc:{index}"),
            SearchTarget::Path(path) => format!("path:{}", path.display()),
        }
    }

    /// Indices into `search_rows` that the current collapse and file filter
    /// leave visible.
    fn visible_search_indices(&self) -> Vec<usize> {
        let mut visible = Vec::new();
        let mut collapsed = false;
        for (index, row) in self.search_rows.iter().enumerate() {
            let key = Self::search_target_key(&row.target);
            let shown = self
                .search_file_filter
                .as_deref()
                .is_none_or(|filter| filter == key);
            if row.hit.is_none() {
                collapsed = shown && self.search_collapsed.contains(&key);
                if shown {
                    visible.push(index);
                }
            } else if shown && !collapsed {
                visible.push(index);
            }
        }
        visible
    }

    fn search_step(&self, from: usize, forward: bool) -> Option<usize> {
        let visible = self.visible_search_indices();
        if forward {
            visible
                .into_iter()
                .find(|index| *index > from && self.search_rows[*index].hit.is_some())
        } else {
            visible
                .into_iter()
                .rev()
                .find(|index| *index < from && self.search_rows[*index].hit.is_some())
        }
    }

    fn toggle_search_collapse(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.search_collapsed.remove(&key) {
            self.search_collapsed.insert(key);
        }
        cx.notify();
    }

    fn collapse_all_search_files(&mut self, cx: &mut Context<Self>) {
        self.search_collapsed = self
            .search_rows
            .iter()
            .filter(|row| row.hit.is_none())
            .map(|row| Self::search_target_key(&row.target))
            .collect();
        cx.notify();
    }

    fn expand_all_search_files(&mut self, cx: &mut Context<Self>) {
        self.search_collapsed.clear();
        cx.notify();
    }

    fn filter_search_file(&mut self, key: Option<String>, cx: &mut Context<Self>) {
        self.search_file_filter = key;
        self.search_collapsed.clear();
        cx.notify();
    }

    fn toggle_replace_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !self.replace_checked.remove(&path) {
            self.replace_checked.insert(path);
        }
        cx.notify();
    }

    fn set_all_replace_files(&mut self, checked: bool, cx: &mut Context<Self>) {
        if checked {
            if let Some(preview) = &self.replace_preview {
                self.replace_checked = preview.files.iter().map(|file| file.path.clone()).collect();
            }
        } else {
            self.replace_checked.clear();
        }
        cx.notify();
    }

    fn remove_replace_history(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.settings.replace_history.len() {
            self.settings.replace_history.remove(index);
            self.persist.settings(&self.settings);
            cx.notify();
        }
    }

    fn clear_replace_history(&mut self, cx: &mut Context<Self>) {
        self.settings.replace_history.clear();
        self.persist.settings(&self.settings);
        self.status = "Replacement history cleared".into();
        cx.notify();
    }

    fn encoding_key(&mut self, key: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        if !self.show_encoding_menu
            && !self.show_hex_encoding_menu
            && !self.show_eol_menu
            && !self.show_language_menu
        {
            return false;
        }
        if key.key == "escape" {
            self.show_encoding_menu = false;
            self.show_hex_encoding_menu = false;
            self.show_eol_menu = false;
            self.show_language_menu = false;
            cx.notify();
            return true;
        }
        false
    }

    fn search_key(
        &mut self,
        key: &gpui::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.search_open {
            return false;
        }
        match key.key.as_str() {
            "escape" => {
                self.stop_search();
                self.search_busy = false;
                self.close_search_panel(cx);
                return true;
            }
            "enter" if key.modifiers.control || key.modifiers.platform => {
                self.search_query.push('\n');
                self.search_input_changed(cx);
                return true;
            }
            "v" if key.modifiers.control || key.modifiers.platform => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    let text = text.replace("\r\n", "\n").replace('\r', "\n");
                    self.search_query.push_str(&text);
                    self.search_input_changed(cx);
                }
                return true;
            }
            "enter" => {
                if self.search_busy {
                    return true;
                }
                if self.search_rows.is_empty() {
                    self.run_search(cx);
                    return true;
                }
                let selected = self.search_sel;
                let visible = self.visible_search_indices();
                let chosen = if visible.contains(&selected)
                    && self
                        .search_rows
                        .get(selected)
                        .is_some_and(|row| row.hit.is_some())
                {
                    Some(selected)
                } else {
                    visible
                        .into_iter()
                        .find(|index| self.search_rows[*index].hit.is_some())
                };
                if let Some(index) = chosen
                    && let Some(hit) = &self.search_rows[index].hit
                {
                    let target = self.search_rows[index].target.clone();
                    let start = hit.start;
                    let end = hit.end;
                    let line = hit.line;
                    self.reveal_search(target, start, end, line, window, cx);
                }
                return true;
            }
            "up" => {
                if let Some(index) = self.search_step(self.search_sel, false) {
                    self.search_sel = index;
                    cx.notify();
                }
                return true;
            }
            "down" => {
                if let Some(index) = self.search_step(self.search_sel, true) {
                    self.search_sel = index;
                    cx.notify();
                }
                return true;
            }
            "backspace" => {
                self.search_query.pop();
                self.search_input_changed(cx);
                return true;
            }
            _ => {}
        }
        if key.modifiers.control || key.modifiers.alt || key.modifiers.platform {
            return true;
        }
        if let Some(text) = &key.key_char
            && !text.chars().any(|ch| ch.is_control())
        {
            self.search_query.push_str(text);
            self.search_input_changed(cx);
        }
        true
    }

    fn reveal_search(
        &mut self,
        target: SearchTarget,
        start: usize,
        end: usize,
        line: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let doc_index = match target {
            SearchTarget::Doc(doc) => doc,
            SearchTarget::Path(path) => {
                self.open_path(path.clone(), window, cx);
                let Some(doc) = self.find_open_doc(&path) else {
                    return;
                };
                doc
            }
        };
        let Some(tab_index) = self
            .tabs
            .iter()
            .position(|tab| tab.doc == doc_index && tab.pane == self.focused_pane)
            .or_else(|| self.tabs.iter().position(|tab| tab.doc == doc_index))
        else {
            return;
        };
        let pane = self.tabs[tab_index].pane;
        if self.active_tab().is_some_and(|tab| tab.doc == doc_index) {
            self.record_navigation(cx);
        }
        self.activate_tab(tab_index, pane, window, cx);
        if let Some(shared) = self.docs[doc_index].qem().cloned() {
            let mut qem = shared.borrow_mut();
            qem.set_cursor(qem_engine::QemPosition::new(line, end), false);
            qem.scroll_to_line(line);
            drop(qem);
            self.docs[doc_index].line_count = shared.borrow().row_count();
            self.search_open = false;
            self.status = format!("Line {}, Col {}", line + 1, end + 1);
            cx.notify();
            return;
        }
        if let Some(hex) = self.docs[doc_index].hex_mut() {
            if !hex.bytes.is_empty() {
                hex.cursor = start.min(hex.bytes.len().saturating_sub(1));
                hex.selected_anchor = Some(end.saturating_sub(1).min(hex.bytes.len() - 1));
                hex.pending_nibble = None;
                hex.scroll
                    .scroll_to_item(hex.cursor / 16, ScrollStrategy::Center);
            }
            self.search_open = false;
            self.status = format!("Offset 0x{start:X}");
            cx.notify();
            return;
        }
        if let Some(large) = self.docs[doc_index].large() {
            let line = u64::try_from(line).unwrap_or(u64::MAX);
            large.scroll_to_line(line);
            self.tabs[tab_index].large_search_line = Some(line);
            self.search_open = false;
            Self::schedule_large_repaint(cx);
            cx.notify();
            return;
        }
        let Some(editor) = self.tabs[tab_index].editor.clone() else {
            return;
        };
        let Some(model) = self.docs[doc_index].model() else {
            return;
        };
        let rope = model.read(cx).buffer().rope().clone();
        let start = start.min(rope.len());
        let end = end.min(rope.len()).max(start);
        let start_point = rope.offset_to_point_utf16(start);
        let end_point = rope.offset_to_point_utf16(end);
        editor.update(cx, |editor, cx| {
            editor.set_selections(
                &[Selection::new(
                    PointUtf16::new(start_point.row, start_point.column),
                    PointUtf16::new(end_point.row, end_point.column),
                )],
                cx,
            );
        });
        self.search_open = false;
        cx.notify();
    }

    fn apply_text_tool(&mut self, tool: Tool, cx: &mut Context<Self>) {
        self.show_tools = false;
        let Some(tab) = self.active_tab() else {
            self.status = "Open a file first".into();
            cx.notify();
            return;
        };
        let doc_index = tab.doc;
        if self.docs[doc_index].is_large() {
            self.status = "Text tools need an editable document".into();
            cx.notify();
            return;
        }
        let Some(editor) = tab.editor.clone() else {
            return;
        };
        let Some(model) = self.docs[doc_index].model.clone() else {
            return;
        };
        let selections = editor.read(cx).selections();
        let rope = model.read(cx).buffer().rope().clone();
        let language_id = model
            .read(cx)
            .language_id()
            .map(|id| id.to_string())
            .unwrap_or_default();
        let extension = self.docs[doc_index]
            .path
            .as_ref()
            .and_then(|path| path.extension())
            .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let whole_doc = match tool {
            Tool::FormatJson | Tool::MinifyJson => language_id == "json" || extension == "json",
            Tool::FormatIni => language_id == "ini" || extension == "ini",
            Tool::FormatXml => language_id == "xml" || extension == "xml",
            Tool::FormatYaml => {
                language_id == "yaml" || matches!(extension.as_str(), "yaml" | "yml")
            }
            Tool::FormatToml => language_id == "toml" || extension == "toml",
            Tool::FormatHtml | Tool::MinifyHtml => {
                language_id == "html" || matches!(extension.as_str(), "html" | "htm")
            }
            _ => false,
        };
        let mut ranges: Vec<std::ops::Range<usize>> = selections
            .iter()
            .filter(|selection| !selection.is_empty())
            .map(|selection| {
                let start = rope.point_utf16_to_offset(selection.start());
                let end = rope.point_utf16_to_offset(selection.end());
                start.min(end)..start.max(end)
            })
            .collect();
        if ranges.is_empty() && whole_doc {
            ranges.push(0..rope.len());
        }
        if ranges.is_empty() {
            self.status = "Select the text to process first".into();
            cx.notify();
            return;
        }
        let total: usize = ranges.iter().map(|range| range.len()).sum();
        let limit = if whole_doc {
            8 << 20
        } else {
            texttools::MAX_INPUT
        };
        if total > limit {
            self.status = "The selection is too large".into();
            cx.notify();
            return;
        }
        let mut edits = Vec::new();
        let mut line_number = 1usize;
        for range in ranges {
            let text = rope.slice(range.clone()).to_string();
            let result = match tool {
                Tool::FormatJson => texttools::format_json(&text).map_err(|err| err.to_string()),
                Tool::MinifyJson => texttools::minify_json(&text).map_err(|err| err.to_string()),
                Tool::FormatIni => texttools::format_ini(&text).map_err(|err| err.to_string()),
                Tool::FormatXml => texttools::format_xml(&text).map_err(|err| err.to_string()),
                Tool::FormatYaml => texttools::format_yaml(&text).map_err(|err| err.to_string()),
                Tool::FormatToml => texttools::format_toml(&text).map_err(|err| err.to_string()),
                Tool::FormatHtml => texttools::format_html(&text).map_err(|err| err.to_string()),
                Tool::MinifyHtml => texttools::minify_html(&text).map_err(|err| err.to_string()),
                Tool::YamlToJson => texttools::yaml_to_json(&text).map_err(|err| err.to_string()),
                Tool::TomlToJson => texttools::toml_to_json(&text).map_err(|err| err.to_string()),
                Tool::JsonSortKeys => {
                    texttools::sort_json_keys(&text).map_err(|err| err.to_string())
                }
                Tool::UrlEncode => Ok(texttools::encode_url(&text)),
                Tool::UrlDecode => texttools::decode_url(&text).map_err(|err| err.to_string()),
                Tool::UnicodeEscape => Ok(texttools::unicode_escape(&text)),
                Tool::UnicodeUnescape => {
                    texttools::unicode_unescape(&text).map_err(|err| err.to_string())
                }
                Tool::Timestamp => {
                    texttools::convert_timestamp(&text).map_err(|err| err.to_string())
                }
                Tool::HexEncode => Ok(texttools::hex_encode(&text)),
                Tool::HexDecode => texttools::hex_decode(&text).map_err(|err| err.to_string()),
                Tool::Base64Encode => Ok(texttools::encode_base64(&text)),
                Tool::Base64Decode => {
                    texttools::decode_base64(&text).map_err(|err| err.to_string())
                }
                Tool::Md5Lower32 => Ok(texttools::md5(&text, texttools::Md5Mode::Hex32Lower)),
                Tool::Md5Lower16 => Ok(texttools::md5(&text, texttools::Md5Mode::Hex16Lower)),
                Tool::Md5Upper32 => Ok(texttools::md5(&text, texttools::Md5Mode::Hex32Upper)),
                Tool::Md5Upper16 => Ok(texttools::md5(&text, texttools::Md5Mode::Hex16Upper)),
                Tool::NumberLines => {
                    let lines = texttools::count_lines(&text);
                    let out = texttools::number_lines(&text, ". ", line_number, 2);
                    line_number += lines;
                    Ok(out)
                }
            };
            match result {
                Ok(out) => edits.push((range, out)),
                Err(err) => {
                    self.status = err;
                    cx.notify();
                    return;
                }
            }
        }
        let mut edit_map: Vec<(std::ops::Range<usize>, usize)> = edits
            .iter()
            .map(|(range, out)| (range.clone(), out.len()))
            .collect();
        edit_map.sort_by_key(|(range, _)| range.start);
        let model_for_edit = model.clone();
        match model_for_edit.update(cx, |model, cx| model.edit(edits, cx)) {
            Ok(_) => {
                // Put cursors and selections back on the transformed text.
                let new_rope = model.read(cx).buffer().rope().clone();
                let mapped = selections
                    .iter()
                    .map(|selection| {
                        let anchor = map_text_offset(
                            rope.point_utf16_to_offset(selection.anchor),
                            &edit_map,
                        )
                        .min(new_rope.len());
                        let head =
                            map_text_offset(rope.point_utf16_to_offset(selection.head), &edit_map)
                                .min(new_rope.len());
                        Selection::new(
                            new_rope.offset_to_point_utf16(anchor),
                            new_rope.offset_to_point_utf16(head),
                        )
                    })
                    .collect::<Vec<_>>();
                editor.update(cx, |editor, cx| editor.set_selections(&mapped, cx));
                self.status = "Text tool applied".into();
                self.save_session(cx);
            }
            Err(err) => self.status = err.to_string(),
        }
        cx.notify();
    }

    /// Watches the parent directories of every open document with inotify and
    /// falls back to the two-second polling loop for filesystems where file
    /// notifications are unavailable. Rebuilding is cheap and happens only
    /// when the open set changes.
    fn refresh_docs_watch(&mut self, cx: &mut Context<Self>) {
        let mut paths: Vec<PathBuf> = self
            .docs
            .iter()
            .filter_map(|doc| doc.path.clone())
            .collect();
        paths.sort();
        paths.dedup();
        if paths == self.docs_watch_paths && (self.docs_watcher.is_some() || paths.is_empty()) {
            return;
        }
        self.docs_watcher = None;
        self.docs_watch_paths = paths.clone();
        let mut dirs: Vec<PathBuf> = paths
            .iter()
            .filter_map(|path| path.parent().map(Path::to_path_buf))
            .collect();
        dirs.sort();
        dirs.dedup();
        if dirs.is_empty() {
            return;
        }
        let (tx, rx) = async_channel::bounded(8);
        let Ok(mut watcher) =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if event.is_ok() {
                    let _ = tx.try_send(());
                }
            })
        else {
            return;
        };
        for dir in dirs {
            if watcher.watch(&dir, RecursiveMode::NonRecursive).is_err() {
                tracing::debug!(dir = %dir.display(), "watch open document directory");
            }
        }
        self.docs_watcher = Some(watcher);
        cx.spawn(async move |this, cx| {
            while rx.recv().await.is_ok() {
                cx.background_executor()
                    .timer(Duration::from_millis(220))
                    .await;
                while rx.try_recv().is_ok() {}
                let _ = this.update(cx, |this, cx| {
                    this.check_external_changes(cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn start_external_watch(&mut self, cx: &mut Context<Self>) {
        self.refresh_docs_watch(cx);
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let docs = this.update(cx, |this, cx| {
                    this.refresh_docs_watch(cx);
                    this.watched_docs()
                });
                let Ok(docs) = docs else {
                    break;
                };
                let changed = cx
                    .background_executor()
                    .spawn(async move { stat_changed_docs(docs) })
                    .await;
                let updated = this.update(cx, |this, cx| {
                    this.apply_external_changes(changed, cx);
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Metadata for every document the external-change loop should stat.
    fn watched_docs(&self) -> Vec<(u64, PathBuf, u64, SystemTime)> {
        self.docs
            .iter()
            .filter(|doc| !doc.is_pending() && !doc.is_deferred())
            .filter_map(|doc| {
                doc.path
                    .clone()
                    .map(|path| (doc.id, path, doc.size, doc.modified))
            })
            .collect()
    }

    fn apply_external_changes(
        &mut self,
        changed: Vec<(u64, PathBuf, u64, SystemTime)>,
        cx: &mut Context<Self>,
    ) {
        for (doc_id, path, size, modified) in changed {
            let Some(index) = self.doc_index_by_id(doc_id) else {
                continue;
            };
            if self.docs[index].is_pending() || self.docs[index].is_deferred() {
                continue;
            }
            let dirty = self.doc_is_dirty(&self.docs[index], cx);
            if !dirty {
                self.reload_external(index, cx);
                continue;
            }
            self.show_decision(
                DialogKind::ExternalChange {
                    doc_id,
                    path: path.clone(),
                    size,
                    modified,
                },
                "File changed on disk",
                format!(
                    "{} was changed by another program.\nReload it and discard your changes?",
                    path.display()
                ),
                vec!["Reload", "Keep"],
                cx,
            );
        }
    }

    /// One-off check used when the window becomes active again.
    fn check_external_changes(&mut self, cx: &mut Context<Self>) {
        let docs = self.watched_docs();
        cx.spawn(async move |this, cx| {
            let changed = cx
                .background_executor()
                .spawn(async move { stat_changed_docs(docs) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.apply_external_changes(changed, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn reload_external(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(path) = self.docs[index].path.clone() else {
            return;
        };
        if self.docs[index].is_qem() {
            let doc_id = self.docs[index].id;
            let old = self.docs[index].qem().cloned();
            let (focus, scroll, scroll_y, cursor, anchor, horizontal) = match old {
                Some(qem) => {
                    let qem = qem.borrow();
                    (
                        qem.focus.clone(),
                        qem.scroll.clone(),
                        qem.scroll_y(),
                        qem.cursor,
                        qem.anchor,
                        qem.horizontal_cols,
                    )
                }
                None => return,
            };
            let encoding = self.docs[index].encoding;
            match QemState::open(path.clone(), encoding, focus, scroll) {
                Ok(mut qem) => {
                    // The file may be shorter after the external change.
                    qem.cursor = qem.session.clamp_position(cursor);
                    qem.anchor = qem.session.clamp_position(anchor);
                    qem.horizontal_cols = horizontal;
                    qem.restore_scroll_y(scroll_y, self.large_row_height());
                    let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
                    let modified = std::fs::metadata(&path)
                        .and_then(|meta| meta.modified())
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    self.docs[index].line_count = qem.row_count();
                    self.docs[index].qem = Some(Rc::new(RefCell::new(qem)));
                    self.docs[index].size = size;
                    self.docs[index].modified = modified;
                    self.status = "Reloaded Qem huge file".into();
                    self.spawn_qem_index_poll(doc_id, cx);
                }
                Err(err) => self.status = err,
            }
            cx.notify();
            return;
        }
        if self.docs[index].is_hex() {
            match file::open_binary(&path) {
                Ok(opened) => {
                    let size = opened.size;
                    let modified = opened.modified;
                    let doc = &mut self.docs[index];
                    doc.size = size;
                    doc.modified = modified;
                    if let Some(hex) = doc.hex_mut() {
                        hex.bytes = Arc::new(opened.bytes);
                        hex.size = size;
                        hex.modified = modified;
                        hex.dirty = false;
                        hex.clear_selection();
                        hex.invalidate_analysis();
                        hex.search_hits.clear();
                        hex.search_sel = 0;
                        hex.cursor = hex.cursor.min(hex.bytes.len().saturating_sub(1));
                    }
                    self.status = "Reloaded hex view".into();
                }
                Err(err) => self.status = err.to_string(),
            }
            cx.notify();
            return;
        }
        if self.docs[index].is_large() {
            if self.large_find_open {
                self.close_large_find(cx);
            }
            let encoding = self.docs[index].encoding;
            let meta = std::fs::metadata(&path).ok();
            let source_path = if matches!(encoding, Encoding::Utf8 | Encoding::Utf8Bom) {
                path.clone()
            } else {
                match Self::converted_large_path(&self.data_dir, &path, encoding, meta.as_ref()) {
                    Ok(converted) => converted,
                    Err(err) => {
                        self.status = format!("Cannot reload large file: {err}");
                        cx.notify();
                        return;
                    }
                }
            };
            let reloaded = {
                let Some(large) = self.docs[index].large.as_mut() else {
                    return;
                };
                let scroll_y = large.scroll_y();
                match large.reload(&source_path) {
                    Ok(()) => {
                        let snapshot = large.source.snapshot().clone();
                        large.set_pending_scroll_y(scroll_y);
                        Ok(snapshot)
                    }
                    Err(err) => Err(err),
                }
            };
            match reloaded {
                Ok(snapshot) => {
                    let id = self.docs[index].id;
                    self.docs[index].size = meta
                        .as_ref()
                        .map(|meta| meta.len())
                        .unwrap_or_else(|| snapshot.file_len());
                    self.docs[index].encoding = encoding;
                    self.docs[index].modified = meta
                        .as_ref()
                        .and_then(|meta| meta.modified().ok())
                        .unwrap_or_else(|| snapshot.modified().unwrap_or(SystemTime::UNIX_EPOCH));
                    self.docs[index].line_count = 0;
                    self.spawn_large_index(id, snapshot, cx);
                    self.status = "Reloaded read-only large file".into();
                }
                Err(err) => self.status = err.to_string(),
            }
            cx.notify();
            return;
        }
        // Read and decode on the open worker; the old model is replaced when
        // the result installs.
        self.queue_external_reload(index, path, cx);
    }

    fn start_instance_listener(&mut self, cx: &mut Context<Self>) {
        let Some(receiver) = self.instance_rx.take() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            while let Ok(mut paths) = receiver.recv().await {
                let updated = this.update(cx, |this, cx| {
                    this.pending_instance_paths.append(&mut paths);
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn pane_session_state(&self, pane: PaneKind, cx: &App) -> session::PaneState {
        let mut state = session::PaneState::default();
        for (index, tab) in self.tabs.iter().enumerate() {
            if tab.pane != pane {
                continue;
            }
            let doc = &self.docs[tab.doc];
            let Some(path) = doc.path.as_ref() else {
                continue;
            };
            let scroll_y = if let Some(editor) = &tab.editor {
                f32::from(editor.read(cx).scroll_position().y)
            } else if let Some(qem) = doc.qem() {
                qem.borrow().scroll_y()
            } else {
                doc.large().map(|large| large.scroll_y()).unwrap_or(0.0)
            };
            if self.pane_active(pane) == Some(index) {
                state.active = state.tabs.len() as isize;
            }
            state.tabs.push(session::TabState {
                path: Some(path.display().to_string()),
                scroll_y,
                encoding: Some(doc.encoding.id().to_string()),
                pinned: tab.pinned,
                ..Default::default()
            });
        }
        state
    }

    fn session_state(&self, cx: &App) -> session::Session {
        let left = self.pane_session_state(PaneKind::Primary, cx);
        let right = self.pane_session_state(PaneKind::Secondary, cx);
        let split = if self.split.is_some() && !right.tabs.is_empty() {
            self.split
        } else {
            None
        };
        session::Session {
            active_pane: if split.is_some() && self.focused_pane == PaneKind::Secondary {
                1
            } else {
                0
            },
            root: self
                .workspace
                .as_ref()
                .map(|path| path.display().to_string()),
            sidebar_open: self.sidebar_open,
            sidebar_width: self.sidebar_width,
            split: split.map(|axis| match axis {
                SplitAxis::Horizontal => "horizontal".to_string(),
                SplitAxis::Vertical => "vertical".to_string(),
            }),
            secondary: -1,
            split_ratio: self.split_ratio,
            left,
            right,
            ..Default::default()
        }
    }

    fn save_session(&self, cx: &App) {
        // `session_state` reads editor scroll positions on the UI thread;
        // serialization and the atomic write happen on the persistence
        // worker.
        self.persist.session(&self.session_state(cx));
    }

    fn save_named_session(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("ZPad session", &["zpad-session", "json"])
            .set_file_name("zpad-session.json")
            .save_file()
        else {
            return;
        };
        let mut state = self.session_state(cx);
        state.normalize();
        let mut data = match serde_json::to_vec_pretty(&state) {
            Ok(data) => data,
            Err(err) => {
                self.status = err.to_string();
                cx.notify();
                return;
            }
        };
        data.push(b'\n');
        match atomic::write_atomic(&path, &data, 0o600) {
            Ok(()) => self.status = format!("Session saved to {}", path.display()),
            Err(err) => self.status = err.to_string(),
        }
        cx.notify();
    }

    fn load_named_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("ZPad session", &["zpad-session", "json"])
            .pick_file()
        else {
            return;
        };
        let data = match std::fs::read(&path) {
            Ok(data) => data,
            Err(err) => {
                self.status = err.to_string();
                cx.notify();
                return;
            }
        };
        let mut restored = match serde_json::from_slice::<session::Session>(&data) {
            Ok(session) => session,
            Err(err) => {
                self.status = format!("Invalid session: {err}");
                cx.notify();
                return;
            }
        };
        restored.normalize();
        if !self.tabs.is_empty() {
            let answer = rfd::MessageDialog::new()
                .set_title("Load session?")
                .set_description("Close the current tabs and load the selected session?")
                .set_buttons(rfd::MessageButtons::YesNo)
                .set_level(rfd::MessageLevel::Warning)
                .show();
            if !matches!(answer, rfd::MessageDialogResult::Yes) {
                return;
            }
        }
        self.close_all(window, cx);
        if !self.tabs.is_empty() {
            self.status = "Session load cancelled".into();
            cx.notify();
            return;
        }
        self.apply_named_session(&restored, window, cx);
    }

    fn apply_named_session(
        &mut self,
        restored: &session::Session,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace = restored
            .root
            .as_ref()
            .map(PathBuf::from)
            .filter(|path| path.is_dir());
        self.workspace_tree = self
            .workspace
            .as_ref()
            .map(|root| files::Tree::new(root.clone(), self.settings.show_hidden));
        self.workspace_watcher = None;
        self.open_folders.clear();
        self.watch_workspace(cx);
        self.sidebar_open = restored.sidebar_open;
        self.sidebar_width = restored.sidebar_width.clamp(180.0, 360.0);
        self.sidebar_tab = if self.workspace.is_some() {
            SidebarTab::Workspace
        } else {
            SidebarTab::OpenFiles
        };
        self.split_ratio = restored.split_ratio.clamp(0.2, 0.8);
        self.split = None;
        self.secondary = None;
        self.focused_pane = PaneKind::Primary;
        self.closed_tabs.clear();
        self.tree_selection.clear();
        self.tree_anchor = None;
        self.inline_rename = None;
        self.function_list_loaded = None;
        self.show_diff = false;
        self.diff = None;
        self.diff_a = None;
        self.diff_b = None;
        self.search_open = false;
        self.show_statistics = false;
        self.show_characters = false;
        self.show_tools = false;
        let mut missing = 0usize;
        let mut left_indices = Vec::new();
        for tab in &restored.left.tabs {
            let Some(path) = tab.path.as_ref().map(PathBuf::from) else {
                continue;
            };
            if !path.is_file() {
                missing += 1;
                continue;
            }
            self.open_path(path, window, cx);
            if let Some(index) = self.focused_index() {
                self.restore_tab_scroll(index, tab.scroll_y, cx);
                left_indices.push(index);
            }
        }
        if let Some(&index) = restored
            .left
            .active
            .try_into()
            .ok()
            .and_then(|active: usize| left_indices.get(active))
        {
            self.active = index;
        }
        let axis = match restored.split.as_deref() {
            Some("vertical") => Some(SplitAxis::Vertical),
            Some("horizontal") => Some(SplitAxis::Horizontal),
            _ => None,
        };
        if !restored.right.tabs.is_empty() {
            self.split = axis.or(Some(SplitAxis::Horizontal));
            self.focused_pane = PaneKind::Secondary;
            let mut right_indices = Vec::new();
            for tab in &restored.right.tabs {
                let Some(path) = tab.path.as_ref().map(PathBuf::from) else {
                    continue;
                };
                if !path.is_file() {
                    missing += 1;
                    continue;
                }
                self.open_path(path, window, cx);
                if let Some(index) = self.focused_index() {
                    self.restore_tab_scroll(index, tab.scroll_y, cx);
                    right_indices.push(index);
                }
            }
            self.secondary = restored
                .right
                .active
                .try_into()
                .ok()
                .and_then(|active: usize| right_indices.get(active).copied())
                .or_else(|| self.pane_first(PaneKind::Secondary));
        }
        self.focused_pane = if restored.active_pane == 1 && self.split.is_some() {
            PaneKind::Secondary
        } else {
            PaneKind::Primary
        };
        self.pending_focus_tab = self.pane_active(self.focused_pane);
        self.clamp_secondary();
        self.status = if missing > 0 {
            format!(
                "Session loaded · {missing} file{} missing",
                if missing == 1 { "" } else { "s" }
            )
        } else {
            "Session loaded".into()
        };
        self.save_session(cx);
        cx.notify();
    }

    fn on_new_file(&mut self, _: &NewFileAction, window: &mut Window, cx: &mut Context<Self>) {
        self.new_file(window, cx);
    }

    fn on_open_file(&mut self, _: &OpenFileAction, window: &mut Window, cx: &mut Context<Self>) {
        self.open_file_dialog(window, cx);
    }

    fn on_save_file(&mut self, _: &SaveFileAction, window: &mut Window, cx: &mut Context<Self>) {
        self.save_active(window, cx);
    }

    fn on_save_as_file(
        &mut self,
        _: &SaveAsFileAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.save_active_as(window, cx);
    }

    fn on_close_tab(&mut self, _: &CloseTabAction, window: &mut Window, cx: &mut Context<Self>) {
        self.close_active(window, cx);
    }

    fn on_toggle_sidebar(
        &mut self,
        _: &ToggleSidebarAction,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_sidebar(cx);
    }

    fn tab_content(
        &mut self,
        tab_index: usize,
        t: &Theme,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(tab) = self.tabs.get(tab_index) else {
            return empty_state(t.accent, t.muted, t.surface_hover, cx).into_any_element();
        };
        if self.docs[tab.doc].is_deferred() {
            let name = self.doc_name(&self.docs[tab.doc]);
            return div()
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .bg(rgba(t.background))
                .text_color(rgba(t.muted))
                .child(format!("{name} · click the tab to load"))
                .into_any_element();
        }
        if self.docs[tab.doc].is_pending() {
            let name = self.doc_name(&self.docs[tab.doc]);
            return div()
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .bg(rgba(t.background))
                .text_color(rgba(t.muted))
                .child(format!("Opening {name}…"))
                .into_any_element();
        }
        if tab.preview {
            return self.markdown_preview(tab_index, t, cx).into_any_element();
        }
        if let Some(editor) = tab.editor.clone() {
            let show_outline = tab.show_code_outline;
            let outline = tab.code_outline.clone();
            let mut content = div()
                .relative()
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.))
                .child(editor);
            if show_outline {
                content = content.child(code_outline_overlay(
                    &outline,
                    tab_index,
                    t.surface,
                    t.surface_hover,
                    t.border,
                    t.text,
                    t.muted,
                    t.accent,
                    cx,
                ));
            }
            return content.into_any_element();
        }
        if self.docs[tab.doc].is_hex() {
            return self.hex_view(tab_index, t, cx).into_any_element();
        }
        if self.docs[tab.doc].is_qem() {
            return self.qem_view(tab_index, t, cx).into_any_element();
        }
        self.large_file_view(tab_index, t, cx).into_any_element()
    }
}

impl Render for ZPad {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let render_start = Instant::now();
        if !self.first_frame_logged {
            self.first_frame_logged = true;
            tracing::info!(
                elapsed_ms = START.elapsed().as_secs_f64() * 1000.0,
                rss_kb = process_rss_kb().unwrap_or(0),
                "first frame"
            );
            // `first frame` fires before the element tree is built, laid out
            // and painted. This one fires after the first presented frame and
            // is the metric users actually perceive.
            window.on_next_frame(|_, _| {
                tracing::info!(
                    elapsed_ms = START.elapsed().as_secs_f64() * 1000.0,
                    "first present"
                );
            });
        }
        if self.startup_gate {
            // Opens queued during construction (session restore and CLI
            // files) start after the first presented frame, so decoding does
            // not compete with GPUI/wgpu initialization.
            self.startup_gate = false;
            let queued = std::mem::take(&mut self.startup_queue);
            if !queued.is_empty() {
                let view = cx.entity();
                window.on_next_frame(move |window, cx| {
                    view.update(cx, |this, cx| this.start_queued_opens(queued, window, cx));
                });
            }
        }
        if self.startup_maintenance {
            self.startup_maintenance = false;
            let image_cache_dir = self.data_dir.join("images").join("cache");
            let large_cache_dir = self.data_dir.join("cache").join("large-utf8");
            cx.background_executor()
                .spawn(async move {
                    image_cache::prune(&image_cache_dir, image_cache::MAX_CACHE_BYTES);
                    image_cache::prune(&large_cache_dir, LARGE_UTF8_CACHE_BYTES);
                })
                .detach();
        }
        if self.snippet_needs_save {
            self.snippet_needs_save = false;
            if let Err(err) = self.snippet_store.save() {
                tracing::warn!(%err, "save starter snippets");
            }
        }
        if !self.pending_reloads.is_empty() {
            let reloads = std::mem::take(&mut self.pending_reloads);
            for (doc_id, path) in reloads {
                let Some(index) = self.docs.iter().position(|doc| doc.id == doc_id) else {
                    continue;
                };
                if self.docs[index].pending.is_some() {
                    continue;
                }
                let generation = self.next_open;
                self.next_open += 1;
                self.docs[index].pending = Some(PendingOpen {
                    generation,
                    cancel: Arc::new(AtomicBool::new(false)),
                });
                self.docs[index].deferred = false;
                self.start_open(index, path, false, true, window, cx);
            }
        }
        let forwarded = std::mem::take(&mut self.pending_instance_paths);
        let mut forwarded = forwarded.into_iter().peekable();
        while let Some(item) = forwarded.next() {
            if let Some(line) = item
                .strip_prefix('+')
                .and_then(|line| line.parse::<u32>().ok())
            {
                if let Some(path) = forwarded.next() {
                    self.cli_goto = Some((PathBuf::from(&path), line.max(1), 1));
                    self.open_any(PathBuf::from(path), window, cx);
                }
                continue;
            }
            let (path, goto) = parse_cli_args(vec![std::ffi::OsString::from(item)]);
            if let (Some(path), Some((line, column))) = (&path, goto) {
                self.cli_goto = Some((path.clone(), line, column));
            }
            if let Some(path) = path {
                self.open_any(path, window, cx);
            }
        }
        self.ensure_function_list(cx);
        let document_statistics = if self.show_statistics {
            self.document_statistics(cx)
        } else {
            None
        };
        let mut restored_focus = false;
        if let Some(index) = self.pending_focus_tab.take() {
            restored_focus = true;
            let view = cx.entity();
            window.defer(cx, move |window, cx| {
                view.update(cx, |this, cx| {
                    if index >= this.tabs.len() {
                        return;
                    }
                    let pane = this.tabs[index].pane;
                    this.focused_pane = pane;
                    this.set_pane_active(pane, index);
                    this.focus_tab(index, window, cx);
                    cx.notify();
                });
            });
        }
        if !restored_focus {
            self.sync_focused_pane(window, cx);
        }
        let viewport = window.viewport_size();
        let diff_width = (f32::from(viewport.width) - 60.0).clamp(320.0, 1100.0);
        let diff_height = (f32::from(viewport.height) - 100.0).clamp(240.0, 760.0);
        let settings_max_height = (f32::from(viewport.height) - 48.0).clamp(360.0, 760.0);
        if self.show_settings || self.show_font_picker {
            self.ensure_font_families(cx);
        }
        let t = self.palette();
        let title = self
            .active_doc()
            .map(|doc| self.doc_name(doc))
            .unwrap_or_else(|| "ZPad".into());
        window.set_window_title(&format!("{title} — ZPad"));

        let sidebar_open = self.sidebar_open;
        let sidebar_tab = self.sidebar_tab;
        let workspace = self.workspace.clone();
        let show_settings = self.show_settings;
        let show_app_menu = self.show_app_menu;
        let show_font_picker = self.show_font_picker;
        let font_families = if show_font_picker {
            self.font_families.clone()
        } else {
            Vec::new()
        };
        let active = self.active;
        let split = self.split;
        let secondary = self.secondary;
        let split_ratio = self.split_ratio;
        let palette_commands = self.cached_commands();
        let quick_results = if self.quick_open {
            self.quick_results.clone()
        } else {
            Vec::new()
        };
        let quick_scanning = self.quick_scanning;
        let snippet_results = if self.show_snippets {
            self.snippet_results()
        } else {
            Vec::new()
        };
        let snippet_form = self.snippet_form.as_ref().map(|form| SnippetForm {
            group: form.group,
            original_group: form.original_group,
            snippet: form.snippet,
            name: form.name.clone(),
            prefix: form.prefix.clone(),
            description: form.description.clone(),
            body: form.body.clone(),
            field: form.field,
            cursor: form.cursor,
        });
        let snippet_group_rows = if self.show_snippets || snippet_form.is_some() {
            self.snippet_store
                .groups()
                .iter()
                .map(|group| (group.name.clone(), group.snippets.len()))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let snippet_total = snippet_group_rows
            .iter()
            .map(|(_, count)| count)
            .sum::<usize>();
        let snippet_group_filter = self.snippet_group_filter;
        let snippet_group_form = self.snippet_group_form.as_ref().cloned();
        let snippet_groups = if snippet_form.is_some() {
            snippet_group_rows
                .iter()
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let tab_rows: Vec<(usize, String, bool, bool, bool, PaneKind)> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let doc = &self.docs[tab.doc];
                (
                    index,
                    self.doc_name(doc),
                    self.doc_is_dirty(doc, cx),
                    tab.transient,
                    tab.pinned,
                    tab.pane,
                )
            })
            .collect();
        let primary_tabs: Vec<(usize, String, bool, bool, bool)> = tab_rows
            .iter()
            .filter(|(_, _, _, _, _, pane)| *pane == PaneKind::Primary)
            .map(|(index, name, dirty, transient, pinned, _)| {
                (*index, name.clone(), *dirty, *transient, *pinned)
            })
            .collect();
        let secondary_tabs: Vec<(usize, String, bool, bool, bool)> = tab_rows
            .iter()
            .filter(|(_, _, _, _, _, pane)| *pane == PaneKind::Secondary)
            .map(|(index, name, dirty, transient, pinned, _)| {
                (*index, name.clone(), *dirty, *transient, *pinned)
            })
            .collect();
        // Pane-aware Open Files order: the focused pane's tabs come first
        // in tab order, then the other pane's, with a document shown once.
        let pane_order = if self.focused_pane == PaneKind::Primary {
            [PaneKind::Primary, PaneKind::Secondary]
        } else {
            [PaneKind::Secondary, PaneKind::Primary]
        };
        let mut open_docs = Vec::new();
        let mut open_doc_seen = HashSet::new();
        for pane in pane_order {
            for (tab_index, _, _, _, _, tab_pane) in &tab_rows {
                if *tab_pane != pane {
                    continue;
                }
                let doc_index = self.tabs[*tab_index].doc;
                if !open_doc_seen.insert(doc_index) {
                    continue;
                }
                let doc = &self.docs[doc_index];
                let dirty = self.doc_is_dirty(doc, cx);
                let is_active = self
                    .active_doc()
                    .is_some_and(|active_doc| active_doc.id == doc.id);
                open_docs.push((doc_index, self.doc_name(doc), dirty, is_active));
            }
        }
        let rename_info = self
            .inline_rename
            .as_ref()
            .map(|rename| (rename.path.clone(), rename.display()));
        let workspace_rows = if sidebar_open && sidebar_tab == SidebarTab::Workspace {
            self.cached_workspace_rows(rename_info.as_ref())
        } else {
            Rc::new(Vec::new())
        };
        self.tree_visible = workspace_rows.iter().map(|row| row.path.clone()).collect();
        let status = if !self.status.is_empty() {
            self.status.clone()
        } else {
            self.active_status(cx)
        };
        let startup_ms = self.startup_ms.round() as u64;
        let version = env!("CARGO_PKG_VERSION");
        let active_encoding = self
            .active_doc()
            .filter(|doc| !doc.is_hex())
            .map(|doc| doc.encoding);
        let active_has_path = self.active_doc().is_some_and(|doc| doc.path.is_some());
        let active_hex_encoding = self
            .active_doc()
            .and_then(DocumentState::hex)
            .map(|hex| hex.encoding);
        let active_line_ending = self
            .active_doc()
            .and_then(DocumentState::model)
            .map(|model| model.read(cx).line_ending());
        let active_language = self
            .active_doc()
            .and_then(DocumentState::model)
            .map(|model| {
                model
                    .read(cx)
                    .language_id()
                    .map(|id| {
                        gpui_monaco::language_registry(cx)
                            .language_for_id(id)
                            .map(|language| language.name.to_string())
                            .unwrap_or_else(|| id.to_string())
                    })
                    .unwrap_or_else(|| "Plain Text".into())
            });
        let show_encoding_menu = self.show_encoding_menu;
        let show_eol_menu = self.show_eol_menu;
        let show_language_menu = self.show_language_menu;
        let tooltip_colors = TooltipColors {
            background: t.surface,
            border: t.border,
            text: t.text,
        };
        let zoom_view = cx.entity();

        let root = div()
            .relative()
            .size_full()
            .child(
                canvas(
                    |_, _, _| (),
                    move |_, _, window, _cx| {
                        let view = zoom_view.clone();
                        window.on_mouse_event(
                            move |event: &ScrollWheelEvent, phase, _window, cx| {
                                if phase == DispatchPhase::Capture
                                    && view.update(cx, |this, cx| {
                                        this.zoom_font_wheel(event, cx)
                                            || this.large_h_scroll_wheel(event, cx)
                                    })
                                {
                                    cx.stop_propagation();
                                }
                            },
                        );
                    },
                )
                .absolute()
                .inset(px(0.)),
            )
            .flex()
            .flex_col()
            .on_action(cx.listener(Self::on_new_file))
            .on_action(cx.listener(Self::on_open_file))
            .on_action(cx.listener(Self::on_save_file))
            .on_action(cx.listener(Self::on_save_as_file))
            .on_action(cx.listener(Self::on_close_tab))
            .on_action(cx.listener(Self::on_toggle_sidebar))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.external_drop_hover = false;
                for path in &paths.0 {
                    this.open_any(path.clone(), window, cx);
                }
            }))
            .on_drag_move::<ExternalPaths>(cx.listener(
                |this, event: &gpui::DragMoveEvent<ExternalPaths>, _, cx| {
                    let hover = event.bounds.contains(&event.event.position);
                    if this.external_drop_hover != hover {
                        this.external_drop_hover = hover;
                        cx.notify();
                    }
                },
            ))
            .on_file_drop_exit(cx.listener(|this, _, _, cx| {
                if this.external_drop_hover {
                    this.external_drop_hover = false;
                    cx.notify();
                }
            }))
            .bg(rgba(if self.external_drop_hover {
                t.surface_hover
            } else {
                t.background
            }))
            .text_color(rgba(t.text))
            .font_family("Inter")
            .child(
                div()
                    .h(px(TOOLBAR_HEIGHT))
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .px(px(10.))
                    .bg(rgba(t.surface))
                    .border_b(px(1.))
                    .border_color(rgba(t.border))
                    .child(toolbar_button(
                        "sidebar",
                        self.sidebar_open,
                        cx.listener(|this, _, _window, cx| this.toggle_sidebar(cx)),
                        icons::SIDEBAR,
                        "Toggle sidebar",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(toolbar_button(
                        "new",
                        false,
                        cx.listener(|this, _, window, cx| this.new_file(window, cx)),
                        icons::NEW,
                        "New file (Ctrl+N)",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(toolbar_button(
                        "open",
                        false,
                        cx.listener(|this, _, window, cx| this.open_file_dialog(window, cx)),
                        icons::OPEN,
                        "Open file (Ctrl+O)",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(toolbar_button(
                        "folder",
                        false,
                        cx.listener(|this, _, window, cx| this.open_folder_dialog(window, cx)),
                        icons::FOLDER,
                        "Open folder",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(toolbar_button(
                        "save",
                        false,
                        cx.listener(|this, _, window, cx| this.save_active(window, cx)),
                        icons::SAVE,
                        "Save (Ctrl+S)",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(toolbar_button(
                        "save-as",
                        false,
                        cx.listener(|this, _, window, cx| this.save_active_as(window, cx)),
                        icons::SAVE_AS,
                        "Save As (Ctrl+Shift+S)",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(divider(t.border))
                    .child(toolbar_button(
                        "undo",
                        false,
                        cx.listener(|this, _, _window, cx| this.undo(cx)),
                        icons::UNDO,
                        "Undo",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(toolbar_button(
                        "redo",
                        false,
                        cx.listener(|this, _, _window, cx| this.redo(cx)),
                        icons::REDO,
                        "Redo",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(toolbar_button(
                        "find",
                        false,
                        cx.listener(|this, _, window, cx| this.open_find(window, cx)),
                        icons::FIND,
                        "Find (Ctrl+F)",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(toolbar_button(
                        "wrap",
                        self.settings.soft_wrap,
                        cx.listener(|this, _, _window, cx| this.toggle_soft_wrap(cx)),
                        icons::WRAP,
                        "Toggle word wrap",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(toolbar_button(
                        "indent",
                        self.settings.show_guides,
                        cx.listener(|this, _, _window, cx| this.toggle_indent_guides(cx)),
                        icons::INDENT,
                        "Toggle indent guides (Ctrl+Alt+I)",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(toolbar_button(
                        "preview",
                        self.focused_index()
                            .and_then(|index| self.tabs.get(index))
                            .is_some_and(|tab| tab.preview),
                        cx.listener(|this, _, _window, cx| this.toggle_preview(cx)),
                        icons::PREVIEW,
                        "Toggle Markdown preview (Ctrl+Shift+V)",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(toolbar_button(
                        "outline",
                        self.focused_index()
                            .and_then(|index| self.tabs.get(index))
                            .is_some_and(|tab| tab.show_code_outline),
                        cx.listener(|this, _, _window, cx| this.toggle_code_outline(cx)),
                        icons::OUTLINE,
                        "Toggle code outline (Ctrl+Alt+O)",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(toolbar_button(
                        "hex",
                        self.active_doc().is_some_and(DocumentState::is_hex),
                        cx.listener(|this, _, window, cx| this.toggle_hex_mode(window, cx)),
                        icons::HEX,
                        "Toggle hex mode (Ctrl+Shift+H)",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(toolbar_button(
                        "split",
                        self.split.is_some(),
                        cx.listener(|this, _, window, cx| {
                            if this.split.is_some() {
                                this.close_split(window, cx);
                            } else {
                                this.split_view(SplitAxis::Horizontal, window, cx);
                            }
                        }),
                        icons::SPLIT,
                        "Toggle split view",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(toolbar_button(
                        "tools",
                        self.show_tools,
                        cx.listener(|this, _, _window, cx| {
                            this.show_tools = !this.show_tools;
                            cx.notify();
                        }),
                        icons::TOOLS,
                        "Text tools (Ctrl+T)",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(toolbar_button(
                        "diff",
                        self.show_diff,
                        cx.listener(|this, _, window, cx| {
                            if this.show_diff {
                                this.show_diff = false;
                                this.diff = None;
                                cx.notify();
                            } else {
                                this.open_diff(window, cx);
                            }
                        }),
                        icons::DIFF,
                        "Compare files (Ctrl+Shift+D)",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(div().flex_1())
                    .child(toolbar_button(
                        "app-menu",
                        show_app_menu,
                        cx.listener(|this, _, _window, cx| {
                            this.show_app_menu = !this.show_app_menu;
                            this.show_command_palette = false;
                            this.show_recent = false;
                            this.search_open = false;
                            cx.notify();
                        }),
                        icons::MENU,
                        "Menu",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    ))
                    .child(toolbar_button(
                        "settings",
                        show_settings,
                        cx.listener(|this, _, _window, cx| {
                            this.show_settings = !this.show_settings;
                            if this.show_settings {
                                this.settings_query.clear();
                            }
                            cx.notify();
                        }),
                        icons::SETTINGS,
                        "Settings (Ctrl+,)",
                        tooltip_colors,
                        t.surface_hover,
                        t.text,
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h(px(0.))
                    .when(sidebar_open, |el| {
                        el.child(sidebar(
                            window,
                            t.border,
                            t.surface,
                            t.surface_hover,
                            t.muted,
                            t.text,
                            t.accent,
                            sidebar_tab,
                            workspace.as_ref(),
                            &open_docs,
                            workspace_rows.as_slice(),
                            &self.tree_selection,
                            self.focused_index()
                                .map(|index| (index, self.tabs[index].code_outline.as_slice())),
                            self.settings.show_hidden,
                            self.sidebar_width,
                            cx,
                        ))
                        .child(
                            div()
                                .id("sidebar-sash")
                                .w(px(5.))
                                .h_full()
                                .flex_shrink_0()
                                .cursor_col_resize()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.sidebar_resizing = true;
                                        cx.notify();
                                    }),
                                ),
                        )
                    })
                    .child({
                        let left_pane = div()
                            .flex()
                            .flex_col()
                            .when(split.is_none(), |el| el.flex_1())
                            .min_w(px(0.))
                            .child(tab_bar(
                                &primary_tabs,
                                active,
                                false,
                                &self.tab_scroll,
                                t.surface,
                                t.surface_hover,
                                t.border,
                                t.accent,
                                t.muted,
                                t.text,
                                cx,
                            ))
                            .child(
                                if self
                                    .tabs
                                    .get(active)
                                    .is_some_and(|tab| tab.pane == PaneKind::Primary)
                                {
                                    self.tab_content(active, t, window, cx)
                                } else {
                                    empty_state(t.accent, t.muted, t.surface_hover, cx)
                                        .into_any_element()
                                },
                            );
                        if let (Some(axis), Some(secondary)) = (split, secondary)
                            && self
                                .tabs
                                .get(secondary)
                                .is_some_and(|tab| tab.pane == PaneKind::Secondary)
                        {
                            let right_pane = div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w(px(0.))
                                .child(tab_bar(
                                    &secondary_tabs,
                                    secondary,
                                    true,
                                    &self.secondary_scroll,
                                    t.surface,
                                    t.surface_hover,
                                    t.border,
                                    t.accent,
                                    t.muted,
                                    t.text,
                                    cx,
                                ))
                                .child(self.tab_content(secondary, t, window, cx));
                            let container = match axis {
                                SplitAxis::Horizontal => div().flex(),
                                SplitAxis::Vertical => div().flex_col(),
                            };
                            let divider = match axis {
                                SplitAxis::Horizontal => div()
                                    .id("split-divider")
                                    .w(px(5.))
                                    .h_full()
                                    .cursor_col_resize(),
                                SplitAxis::Vertical => div()
                                    .id("split-divider")
                                    .h(px(5.))
                                    .w_full()
                                    .cursor_row_resize(),
                            }
                            .flex_shrink_0()
                            .bg(rgba(t.border))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.split_dragging = true;
                                    cx.notify();
                                }),
                            );
                            container
                                .flex_1()
                                .min_w(px(0.))
                                .min_h(px(0.))
                                .child(
                                    left_pane
                                        .flex_basis(gpui::relative(split_ratio))
                                        .flex_grow_0(),
                                )
                                .child(divider)
                                .child(right_pane)
                        } else {
                            left_pane
                        }
                    }),
            )
            .child(
                div()
                    .h(px(STATUS_BAR_HEIGHT))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(10.))
                    .bg(rgba(t.surface))
                    .border_t(px(1.))
                    .border_color(rgba(t.border))
                    .text_size(px(11.))
                    .text_color(rgba(t.muted))
                    .child(status)
                    .child(div().flex_1())
                    .when_some(active_language.clone(), |bar, language| {
                        bar.child(
                            div()
                                .id("status-language")
                                .h(px(18.))
                                .px(px(6.))
                                .flex()
                                .items_center()
                                .rounded(px(4.))
                                .cursor_pointer()
                                .text_color(rgba(t.text))
                                .hover(move |style| style.bg(rgba(t.surface_hover)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_language_menu = !this.show_language_menu;
                                    this.show_encoding_menu = false;
                                    this.show_eol_menu = false;
                                    cx.notify();
                                }))
                                .child(format!("{language} ▾")),
                        )
                    })
                    .when_some(active_encoding, |bar, encoding| {
                        bar.child(
                            div()
                                .id("status-encoding")
                                .h(px(18.))
                                .px(px(6.))
                                .flex()
                                .items_center()
                                .rounded(px(4.))
                                .cursor_pointer()
                                .text_color(rgba(t.text))
                                .hover(move |style| style.bg(rgba(t.surface_hover)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_encoding_menu = !this.show_encoding_menu;
                                    cx.notify();
                                }))
                                .child(encoding.label()),
                        )
                    })
                    .when_some(active_line_ending, |bar, ending| {
                        bar.child(
                            div()
                                .id("status-eol")
                                .h(px(18.))
                                .px(px(6.))
                                .flex()
                                .items_center()
                                .rounded(px(4.))
                                .cursor_pointer()
                                .text_color(rgba(t.text))
                                .hover(move |style| style.bg(rgba(t.surface_hover)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_eol_menu = !this.show_eol_menu;
                                    this.show_encoding_menu = false;
                                    cx.notify();
                                }))
                                .child(format!("{} ▾", line_ending_label(ending))),
                        )
                    })
                    .child(format!("v{version} · {startup_ms} ms")),
            )
            .when(self.split_dragging, |el| {
                el.child(
                    div()
                        .id("split-drag-overlay")
                        .absolute()
                        .inset(px(0.))
                        .when(split == Some(SplitAxis::Horizontal), |el| {
                            el.cursor_col_resize()
                        })
                        .when(split == Some(SplitAxis::Vertical), |el| {
                            el.cursor_row_resize()
                        })
                        .on_mouse_move(cx.listener(
                            |this, event: &gpui::MouseMoveEvent, window, cx| {
                                let Some(axis) = this.split else {
                                    return;
                                };
                                let viewport = window.viewport_size();
                                let ratio = match axis {
                                    SplitAxis::Horizontal => {
                                        let start = if this.sidebar_open {
                                            this.sidebar_width + 5.0
                                        } else {
                                            0.0
                                        };
                                        let total = (f32::from(viewport.width) - start).max(1.0);
                                        (f32::from(event.position.x) - start) / total
                                    }
                                    SplitAxis::Vertical => {
                                        let start = TOOLBAR_HEIGHT;
                                        let total = (f32::from(viewport.height)
                                            - TOOLBAR_HEIGHT
                                            - STATUS_BAR_HEIGHT)
                                            .max(1.0);
                                        (f32::from(event.position.y) - start) / total
                                    }
                                };
                                this.split_ratio = ratio.clamp(0.2, 0.8);
                                cx.notify();
                            },
                        ))
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.split_dragging = false;
                                this.save_session(cx);
                                cx.notify();
                            }),
                        ),
                )
            })
            .when(self.sidebar_resizing, |el| {
                el.child(
                    div()
                        .id("sidebar-resize-overlay")
                        .absolute()
                        .inset(px(0.))
                        .cursor_col_resize()
                        .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                            this.set_sidebar_width(f32::from(event.position.x), cx);
                        }))
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| this.finish_sidebar_resize(cx)),
                        ),
                )
            })
            .when(show_settings, |el| {
                el.child(settings_overlay(
                    &self.settings,
                    &self.settings_query,
                    self.recording_shortcut,
                    t.surface,
                    t.border,
                    t.muted,
                    t.accent,
                    t.text,
                    settings_max_height,
                    cx,
                ))
            })
            .when(show_font_picker, |el| {
                el.child(font_picker_overlay(
                    &font_families,
                    &self.settings.font_family,
                    t.surface,
                    t.surface_hover,
                    t.border,
                    t.text,
                    t.muted,
                    t.accent,
                    cx,
                ))
            })
            .when(show_encoding_menu, |el| {
                el.child(encoding_menu_overlay(
                    active_encoding.unwrap_or_default(),
                    active_has_path,
                    t.surface,
                    t.surface_hover,
                    t.border,
                    t.text,
                    t.muted,
                    t.accent,
                    cx,
                ))
            })
            .when(show_language_menu, |el| {
                el.child(language_menu_overlay(
                    active_language.as_deref(),
                    t.surface,
                    t.surface_hover,
                    t.border,
                    t.text,
                    t.muted,
                    t.accent,
                    cx,
                ))
            })
            .when(show_eol_menu, |el| {
                el.child(eol_menu_overlay(
                    active_line_ending.unwrap_or_default(),
                    t.surface,
                    t.surface_hover,
                    t.border,
                    t.text,
                    t.muted,
                    t.accent,
                    cx,
                ))
            })
            .when(self.show_hex_encoding_menu, |el| {
                el.child(hex_encoding_menu_overlay(
                    active_hex_encoding.unwrap_or_default(),
                    t.surface,
                    t.surface_hover,
                    t.border,
                    t.text,
                    t.muted,
                    t.accent,
                    cx,
                ))
            })
            .when(self.show_diff, |el| {
                if let Some(diff) = self.diff.clone() {
                    el.child(
                        div()
                            .absolute()
                            .inset(px(0.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(gpui::rgba(0x00000055))
                            .child(
                                div()
                                    .relative()
                                    .w(px(diff_width))
                                    .h(px(diff_height))
                                    .flex()
                                    .flex_col()
                                    .p(px(8.))
                                    .rounded(px(12.))
                                    .bg(rgba(t.surface))
                                    .border(px(1.))
                                    .border_color(rgba(t.border))
                                    .shadow_lg()
                                    .child({
                                        let a_name = self
                                            .diff_a
                                            .map(|doc| self.doc_name(&self.docs[doc]))
                                            .unwrap_or_else(|| "A".into());
                                        let b_name = self
                                            .diff_b
                                            .map(|doc| self.doc_name(&self.docs[doc]))
                                            .unwrap_or_else(|| "B".into());
                                        let changes = diff
                                            .read(cx)
                                            .diff()
                                            .map(|diff| diff.changes.len())
                                            .unwrap_or(0);
                                        div()
                                            .h(px(32.))
                                            .flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .px(px(8.))
                                            .child(div().text_size(px(14.)).child("Compare Text"))
                                            .child(diff_side_button(
                                                "diff-a",
                                                &format!("A: {a_name} ▾"),
                                                cx,
                                                |this, _window, cx| {
                                                    this.diff_picker =
                                                        (this.diff_picker != Some(0)).then_some(0);
                                                    cx.notify();
                                                },
                                            ))
                                            .child(diff_side_button(
                                                "diff-b",
                                                &format!("B: {b_name} ▾"),
                                                cx,
                                                |this, _window, cx| {
                                                    this.diff_picker =
                                                        (this.diff_picker != Some(1)).then_some(1);
                                                    cx.notify();
                                                },
                                            ))
                                            .child(diff_side_button(
                                                "diff-run",
                                                "Compare",
                                                cx,
                                                |this, window, cx| this.build_diff(window, cx),
                                            ))
                                            .child(div().flex_1())
                                            .child(
                                                div()
                                                    .text_size(px(11.))
                                                    .text_color(rgba(t.muted))
                                                    .child(format!("{changes} changes")),
                                            )
                                            .child(diff_side_button(
                                                "diff-prev",
                                                "↑",
                                                cx,
                                                |this, _window, cx| this.diff_hunk(false, cx),
                                            ))
                                            .child(diff_side_button(
                                                "diff-next",
                                                "↓",
                                                cx,
                                                |this, _window, cx| this.diff_hunk(true, cx),
                                            ))
                                            .child(
                                                div()
                                                    .id("diff-close")
                                                    .px(px(8.))
                                                    .text_size(px(12.))
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.show_diff = false;
                                                        this.diff = None;
                                                        this.diff_a = None;
                                                        this.diff_b = None;
                                                        this.diff_picker = None;
                                                        cx.notify();
                                                    }))
                                                    .child("Close"),
                                            )
                                    })
                                    .child(
                                        div()
                                            .h(px(26.))
                                            .flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .px(px(8.))
                                            .child(diff_toggle_button(
                                                "diff-ignore-ws",
                                                "Ignore WS",
                                                self.diff_ignore_whitespace,
                                                t.muted,
                                                t.accent,
                                                t.border,
                                                cx,
                                                |this, cx| this.toggle_diff_option(0, cx),
                                            ))
                                            .child(diff_toggle_button(
                                                "diff-ignore-case",
                                                "Ignore case",
                                                self.diff_ignore_case,
                                                t.muted,
                                                t.accent,
                                                t.border,
                                                cx,
                                                |this, cx| this.toggle_diff_option(1, cx),
                                            ))
                                            .child(diff_toggle_button(
                                                "diff-ignore-blank",
                                                "Ignore blank",
                                                self.diff_ignore_blank_lines,
                                                t.muted,
                                                t.accent,
                                                t.border,
                                                cx,
                                                |this, cx| this.toggle_diff_option(2, cx),
                                            ))
                                            .child(div().flex_1())
                                            .child(diff_side_button(
                                                "diff-copy-patch",
                                                "Copy patch",
                                                cx,
                                                |this, _window, cx| this.copy_diff_patch(cx),
                                            ))
                                            .child(diff_side_button(
                                                "diff-export-patch",
                                                "Export…",
                                                cx,
                                                |this, _window, cx| this.export_diff_patch(cx),
                                            )),
                                    )
                                    .child(div().flex_1().min_h(px(0.)).child(diff))
                                    .when_some(self.diff_picker, |panel, side| {
                                        let docs = self
                                            .open_doc_indices()
                                            .into_iter()
                                            .map(|doc| (doc, self.doc_name(&self.docs[doc])))
                                            .collect::<Vec<_>>();
                                        let current =
                                            if side == 0 { self.diff_a } else { self.diff_b };
                                        panel.child(diff_picker_overlay(
                                            side,
                                            &docs,
                                            current,
                                            t.surface,
                                            t.surface_hover,
                                            t.border,
                                            t.text,
                                            t.muted,
                                            t.accent,
                                            cx,
                                        ))
                                    }),
                            ),
                    )
                } else {
                    el
                }
            })
            .when(self.search_open, |el| {
                let mut rows = Vec::new();
                let mut collapsed_now = false;
                let mut filter_label = None;
                for (index, row) in self.search_rows.iter().enumerate() {
                    let key = ZPad::search_target_key(&row.target);
                    let shown = self
                        .search_file_filter
                        .as_deref()
                        .is_none_or(|filter| filter == key);
                    let name = self.search_target_name(&row.target);
                    match &row.hit {
                        Some(hit) => {
                            if shown && !collapsed_now {
                                rows.push(SearchListRow {
                                    target: row.target.clone(),
                                    key,
                                    index,
                                    name,
                                    line: hit.line,
                                    column: hit.column,
                                    preview: row.preview.clone(),
                                    start: hit.start,
                                    end: hit.end,
                                    count: 0,
                                    header: false,
                                    collapsed: false,
                                });
                            }
                        }
                        None => {
                            collapsed_now = shown && self.search_collapsed.contains(&key);
                            if shown {
                                if self.search_file_filter.as_deref() == Some(key.as_str()) {
                                    filter_label = Some((key.clone(), name.clone()));
                                }
                                rows.push(SearchListRow {
                                    target: row.target.clone(),
                                    key,
                                    index,
                                    name,
                                    line: 0,
                                    column: 0,
                                    preview: String::new(),
                                    start: 0,
                                    end: 0,
                                    count: row.count,
                                    header: true,
                                    collapsed: collapsed_now,
                                });
                            }
                        }
                    }
                }
                el.child(search_overlay(
                    &self.search_query,
                    &self.settings.search_history,
                    self.search_scope,
                    &rows,
                    self.search_sel,
                    filter_label.as_ref().map(|(_, name)| name.as_str()),
                    &self.search_include_filter,
                    &self.search_exclude_filter,
                    self.search_case,
                    self.search_word,
                    self.search_regex,
                    self.search_hex,
                    self.search_busy,
                    &self.search_error,
                    self.search_truncated,
                    self.search_skipped,
                    t.surface,
                    t.surface_hover,
                    t.border,
                    t.text,
                    t.muted,
                    t.accent,
                    cx,
                ))
            })
            .when_some(document_statistics.as_ref(), |el, stats| {
                el.child(statistics_overlay(
                    stats, t.surface, t.border, t.text, t.muted, t.accent, cx,
                ))
            })
            .when(self.show_characters, |el| {
                el.child(character_panel_overlay(
                    t.surface,
                    t.surface_hover,
                    t.border,
                    t.text,
                    t.muted,
                    t.accent,
                    cx,
                ))
            })
            .when(self.show_tools, |el| {
                el.child(
                    div()
                        .absolute()
                        .left(px(300.))
                        .top(px(60.))
                        .size(px(40.))
                        .bg(rgba(0xff0000ff)),
                )
                .child(tools_overlay(
                    t.surface,
                    t.surface_hover,
                    t.border,
                    t.text,
                    t.muted,
                    cx,
                ))
            })
            .when_some(
                self.context_menu.as_ref().map(|menu| ContextMenu {
                    path: menu.path.clone(),
                    is_dir: menu.is_dir,
                    x: menu.x,
                    y: menu.y,
                }),
                |el, menu| {
                    el.child(context_menu_overlay(
                        menu,
                        t.surface,
                        t.surface_hover,
                        t.border,
                        t.text,
                        t.muted,
                        cx,
                    ))
                },
            )
            .when_some(self.dialog.as_ref(), |el, dialog| {
                el.child(decision_overlay(
                    dialog,
                    t.surface,
                    t.border,
                    t.text,
                    t.muted,
                    t.surface_hover,
                    t.accent,
                    cx,
                ))
            })
            .when_some(
                self.prompt.as_ref().map(|prompt| Prompt {
                    kind: match &prompt.kind {
                        PromptKind::NewFile(path) => PromptKind::NewFile(path.clone()),
                        PromptKind::NewFolder(path) => PromptKind::NewFolder(path.clone()),
                        PromptKind::LargeFileViewMb => PromptKind::LargeFileViewMb,
                        PromptKind::HugeFileMb => PromptKind::HugeFileMb,
                        PromptKind::GotoLine => PromptKind::GotoLine,
                        PromptKind::SearchReplace => PromptKind::SearchReplace,
                        PromptKind::WorkspaceFilter => PromptKind::WorkspaceFilter,
                        PromptKind::SearchFilter { include } => {
                            PromptKind::SearchFilter { include: *include }
                        }
                        PromptKind::InsertCharacter => PromptKind::InsertCharacter,
                        PromptKind::HexByte { doc_index, offset } => PromptKind::HexByte {
                            doc_index: *doc_index,
                            offset: *offset,
                        },
                        PromptKind::HexGoto => PromptKind::HexGoto,
                        PromptKind::Sequence { config, stage } => PromptKind::Sequence {
                            config: config.clone(),
                            stage: *stage,
                        },
                    },
                    value: prompt.value.clone(),
                    error: prompt.error.clone(),
                }),
                |el, prompt| {
                    el.child(prompt_overlay(
                        &prompt,
                        &self.settings.replace_history,
                        t.surface,
                        t.border,
                        t.text,
                        t.muted,
                        t.accent,
                        cx,
                    ))
                },
            )
            .when_some(self.replace_preview.clone(), |el, preview| {
                el.child(replace_preview_overlay(
                    &preview,
                    &self.replace_checked,
                    self.replace_busy,
                    t.surface,
                    t.surface_hover,
                    t.border,
                    t.text,
                    t.muted,
                    t.accent,
                    cx,
                ))
            })
            .when(self.show_recent, |el| {
                el.child(recent_overlay(
                    &self.settings.recent_files,
                    &self.settings.recent_dirs,
                    t.surface,
                    t.border,
                    t.text,
                    t.muted,
                    t.surface_hover,
                    t.accent,
                    cx,
                ))
            })
            .when(self.show_recovery, |el| {
                el.child(recovery_overlay(
                    &self.recovery_rows,
                    t.surface,
                    t.border,
                    t.text,
                    t.muted,
                    t.surface_hover,
                    t.accent,
                    cx,
                ))
            })
            .when(show_app_menu, |el| {
                el.child(app_menu_overlay(
                    &self.settings,
                    t.surface,
                    t.border,
                    t.text,
                    t.muted,
                    t.surface_hover,
                    t.accent,
                    cx,
                ))
            })
            .when_some(snippet_form.as_ref(), |el, form| {
                el.child(snippet_form_overlay(
                    form,
                    &snippet_groups,
                    t.surface,
                    t.border,
                    t.text,
                    t.muted,
                    t.surface_hover,
                    t.accent,
                    cx,
                ))
            })
            .when(self.show_snippets, |el| {
                el.child(snippet_overlay(
                    &snippet_results,
                    &snippet_group_rows,
                    snippet_total,
                    snippet_group_filter,
                    &self.snippet_query,
                    self.snippet_sel,
                    t.surface,
                    t.border,
                    t.text,
                    t.muted,
                    t.surface_hover,
                    t.accent,
                    cx,
                ))
            })
            .when_some(snippet_group_form.as_ref(), |el, form| {
                el.child(snippet_group_form_overlay(
                    form, t.surface, t.border, t.text, t.muted, t.accent, cx,
                ))
            })
            .when(self.quick_open, |el| {
                el.child(quick_open_overlay(
                    &quick_results,
                    self.workspace.as_deref(),
                    &self.quick_query,
                    self.quick_sel,
                    quick_scanning,
                    t.surface,
                    t.border,
                    t.text,
                    t.muted,
                    t.surface_hover,
                    t.accent,
                    cx,
                ))
            })
            .when(self.show_command_palette, |el| {
                el.child(command_palette_overlay(
                    &palette_commands,
                    &self.settings,
                    &self.command_query,
                    self.command_sel,
                    t.surface,
                    t.border,
                    t.text,
                    t.muted,
                    t.surface_hover,
                    t.accent,
                    cx,
                ))
            });
        self.note_frame(render_start.elapsed());
        root
    }
}

#[derive(Clone, Copy)]
struct TooltipColors {
    background: u32,
    border: u32,
    text: u32,
}

struct TooltipLabel {
    text: &'static str,
    colors: TooltipColors,
}

impl Render for TooltipLabel {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(8.))
            .py(px(4.))
            .rounded(px(6.))
            .bg(rgba(self.colors.background))
            .border(px(1.))
            .border_color(rgba(self.colors.border))
            .shadow_lg()
            .text_size(px(11.))
            .text_color(rgba(self.colors.text))
            .child(self.text)
    }
}

fn toolbar_tooltip(
    text: &'static str,
    colors: TooltipColors,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    move |_window, cx| cx.new(|_| TooltipLabel { text, colors }).into()
}

#[allow(clippy::too_many_arguments)]
fn toolbar_button(
    id: &'static str,
    active: bool,
    listener: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    icon: &'static [u8],
    label: &'static str,
    colors: TooltipColors,
    hover: u32,
    text: u32,
) -> impl IntoElement {
    div()
        .id(id)
        .size(px(28.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.))
        .cursor_pointer()
        .when(active, |el| el.bg(rgba(hover)))
        .hover(move |style| style.bg(rgba(hover)))
        .tooltip(toolbar_tooltip(label, colors))
        .tooltip_show_delay(Duration::from_millis(350))
        .child(gpui::svg().data(icon).size(px(16.)).text_color(rgba(text)))
        .on_click(listener)
}

fn divider(border: u32) -> impl IntoElement {
    div().w(px(1.)).h(px(18.)).mx(px(4.)).bg(rgba(border))
}

#[allow(clippy::too_many_arguments)]
fn tab_bar(
    tabs: &[(usize, String, bool, bool, bool)],
    active: usize,
    secondary_pane: bool,
    scroll: &gpui::ScrollHandle,
    surface: u32,
    hover: u32,
    border: u32,
    accent: u32,
    muted: u32,
    text: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let pane = if secondary_pane {
        PaneKind::Secondary
    } else {
        PaneKind::Primary
    };
    let mut bar = div()
        .h(px(TAB_BAR_HEIGHT))
        .flex()
        .items_center()
        .bg(rgba(surface))
        .border_b(px(1.))
        .border_color(rgba(border));
    let mut strip = div()
        .id(if secondary_pane {
            "tab-strip-secondary"
        } else {
            "tab-strip"
        })
        .flex()
        .items_center()
        .h_full()
        .flex_1()
        .min_w(px(0.))
        .overflow_x_scroll()
        .track_scroll(scroll)
        .on_drop(cx.listener(move |this, drag: &TabDrag, _, cx| {
            this.reorder_tab(drag.from, usize::MAX, pane, cx);
        }));
    if tabs.is_empty() {
        strip = strip.child(
            div()
                .px(px(12.))
                .text_size(px(12.))
                .text_color(rgba(muted))
                .child("No open files"),
        );
    }
    for (index, name, dirty, transient, pinned) in tabs.iter().cloned() {
        let is_active = index == active;
        let id_index = index + if secondary_pane { 100_000 } else { 0 };
        strip = strip.child(
            div()
                .id(("tab", id_index))
                .h(px(32.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(6.))
                .px(px(10.))
                .cursor_pointer()
                .text_size(px(12.))
                .text_color(rgba(if is_active { text } else { muted }))
                .when(is_active, |el| {
                    el.border_b(px(2.))
                        .border_color(rgba(accent))
                        .text_color(rgba(text))
                })
                .when(transient, |el| el.italic())
                .hover(move |style| style.bg(rgba(hover)))
                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    if transient
                        && matches!(event, ClickEvent::Mouse(click) if click.down.click_count >= 2)
                        && let Some(tab) = this.tabs.get_mut(index)
                    {
                        tab.transient = false;
                    }
                    this.activate_tab(index, pane, window, cx);
                }))
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, _, window, cx| {
                        this.close_tab_at(index, window, cx);
                    }),
                )
                .on_drag(
                    TabDrag {
                        from: index,
                        name: name.clone(),
                    },
                    |drag, _, _, cx| cx.new(|_| drag.clone()),
                )
                .on_drop(cx.listener(move |this, drag: &TabDrag, _, cx| {
                    this.reorder_tab(drag.from, index, pane, cx);
                }))
                .child(if pinned {
                    "📌 "
                } else if dirty {
                    "● "
                } else {
                    ""
                })
                .child(name)
                .child(
                    div()
                        .id(("close", id_index))
                        .size(px(14.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.))
                        .text_size(px(10.))
                        .hover(move |style| style.bg(rgba(border)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.close_tab_at(index, window, cx);
                        }))
                        .child("×"),
                ),
        );
    }
    bar = bar.child(strip);
    if secondary_pane {
        bar = bar.child(
            div()
                .id("split-close")
                .h_full()
                .px(px(8.))
                .flex()
                .items_center()
                .cursor_pointer()
                .text_size(px(11.))
                .text_color(rgba(muted))
                .hover(move |style| style.bg(rgba(hover)))
                .on_click(cx.listener(|this, _, window, cx| this.close_split(window, cx)))
                .child("⊟"),
        );
    }
    bar
}

#[allow(clippy::too_many_arguments)]
fn sidebar(
    _window: &mut Window,
    border: u32,
    surface: u32,
    hover: u32,
    muted: u32,
    text: u32,
    accent: u32,
    tab: SidebarTab,
    workspace: Option<&PathBuf>,
    open_docs: &[(usize, String, bool, bool)],
    workspace_rows: &[TreeRow],
    tree_selection: &HashSet<PathBuf>,
    function_list: Option<(usize, &[gpui_monaco::providers::DocumentSymbol])>,
    show_hidden: bool,
    width: f32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut column = div()
        .relative()
        .w(px(width))
        .flex()
        .flex_col()
        .bg(rgba(surface))
        .border_r(px(1.))
        .border_color(rgba(border))
        .text_size(px(12.));
    column = column.child(
        div()
            .h(px(38.))
            .flex()
            .items_center()
            .gap(px(2.))
            .px(px(8.))
            .border_b(px(1.))
            .border_color(rgba(border))
            .child(sidebar_tab_button(
                "Files",
                SidebarTab::OpenFiles,
                tab,
                muted,
                text,
                accent,
                cx,
            ))
            .child(sidebar_tab_button(
                "Workspace",
                SidebarTab::Workspace,
                tab,
                muted,
                text,
                accent,
                cx,
            ))
            .child(sidebar_tab_button(
                "Funcs",
                SidebarTab::FunctionList,
                tab,
                muted,
                text,
                accent,
                cx,
            ))
            .child(sidebar_tab_button(
                "Home",
                SidebarTab::Home,
                tab,
                muted,
                text,
                accent,
                cx,
            )),
    );
    column = column.child(
        div()
            .flex()
            .flex_col()
            .flex_1()
            .p(px(4.))
            .children(sidebar_content(
                tab,
                workspace,
                open_docs,
                workspace_rows,
                tree_selection,
                function_list,
                hover,
                muted,
                text,
                show_hidden,
                cx,
            )),
    );
    column
}

#[allow(clippy::too_many_arguments)]
fn sidebar_content(
    tab: SidebarTab,
    workspace: Option<&PathBuf>,
    open_docs: &[(usize, String, bool, bool)],
    workspace_rows: &[TreeRow],
    tree_selection: &HashSet<PathBuf>,
    function_list: Option<(usize, &[gpui_monaco::providers::DocumentSymbol])>,
    hover: u32,
    muted: u32,
    text: u32,
    show_hidden: bool,
    cx: &mut Context<ZPad>,
) -> Vec<gpui::AnyElement> {
    match tab {
        SidebarTab::OpenFiles => open_docs
            .iter()
            .map(|(doc, name, dirty, active)| {
                let doc = *doc;
                let name = name.clone();
                let dirty = *dirty;
                let active = *active;
                div()
                    .id(("doc-row", doc))
                    .h(px(26.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .px(px(8.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .text_color(rgba(if active { text } else { muted }))
                    .when(active, |el| el.bg(rgba(hover)))
                    .hover(move |style| style.bg(rgba(hover)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(index) = this
                            .tabs
                            .iter()
                            .position(|t| t.doc == doc && t.pane == this.focused_pane)
                            .or_else(|| this.tabs.iter().position(|t| t.doc == doc))
                        {
                            let pane = this.tabs[index].pane;
                            this.activate_tab(index, pane, window, cx);
                        }
                    }))
                    .child(if dirty { "●" } else { " " })
                    .child(name)
                    .into_any_element()
            })
            .collect(),
        SidebarTab::Workspace => {
            let Some(root) = workspace else {
                return vec![
                    div()
                        .p(px(10.))
                        .text_size(px(11.))
                        .text_color(rgba(muted))
                        .child("No folder open")
                        .into_any_element(),
                ];
            };
            let root_name = root
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| root.display().to_string());
            let mut items = vec![
                div()
                    .h(px(26.))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .px(px(4.))
                    .text_size(px(11.))
                    .text_color(rgba(text))
                    .child("▾")
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(root_name),
                    )
                    .child(
                        div()
                            .id("workspace-refresh")
                            .px(px(4.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .hover(move |style| style.bg(rgba(hover)))
                            .on_click(cx.listener(|this, _, _, cx| this.refresh_workspace(cx)))
                            .child("⟳"),
                    )
                    .child(
                        div()
                            .id("workspace-hidden")
                            .px(px(4.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .text_color(rgba(if show_hidden { text } else { muted }))
                            .hover(move |style| style.bg(rgba(hover)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_show_hidden(!this.settings.show_hidden, cx);
                            }))
                            .child("👁"),
                    )
                    .child(
                        div()
                            .id("workspace-reveal")
                            .px(px(4.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .hover(move |style| style.bg(rgba(hover)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.reveal_active_in_workspace(cx);
                            }))
                            .child("◎"),
                    )
                    .child(
                        div()
                            .id("workspace-close")
                            .px(px(4.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .hover(move |style| style.bg(rgba(hover)))
                            .on_click(cx.listener(|this, _, _, cx| this.close_workspace(cx)))
                            .child("×"),
                    )
                    .into_any_element(),
            ];
            items.extend(workspace_rows.iter().map(|row| {
                let path = row.path.clone();
                let path_for_menu = path.clone();
                let path_for_drop = path.clone();
                let drag_paths = if row.selected && tree_selection.len() > 1 {
                    tree_selection.iter().cloned().collect::<Vec<_>>()
                } else {
                    vec![path.clone()]
                };
                let is_dir = row.is_dir;
                let open = row.open;
                let selected = row.selected;
                let renaming = row.renaming.clone();
                let id = path.to_string_lossy().into_owned();
                div()
                    .id(id)
                    .h(px(24.))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .pl(px(8. + row.depth as f32 * 12.))
                    .pr(px(6.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .text_size(px(11.))
                    .text_color(rgba(if selected { text } else { muted }))
                    .when(selected, |el| el.bg(rgba(hover)))
                    .hover(move |style| style.bg(rgba(hover)))
                    .on_drag(FileDrag { paths: drag_paths }, |drag, _, _, cx| {
                        cx.new(|_| drag.clone())
                    })
                    .on_drop(cx.listener(move |this, drag: &FileDrag, _, cx| {
                        if is_dir {
                            this.move_paths(drag.paths.clone(), path_for_drop.clone(), cx);
                        }
                    }))
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        let modifiers = event.modifiers();
                        let double = matches!(
                            event,
                            ClickEvent::Mouse(click) if click.down.click_count >= 2
                        );
                        if modifiers.control || modifiers.platform {
                            this.toggle_tree_selection(&path, cx);
                            return;
                        }
                        if modifiers.shift {
                            this.select_tree_range(&path, cx);
                            return;
                        }
                        this.tree_selection.clear();
                        this.tree_selection.insert(path.clone());
                        this.tree_anchor = Some(path.clone());
                        if is_dir {
                            // The first click of a double-click already
                            // toggled it; don't toggle straight back.
                            if !double {
                                if !this.open_folders.remove(&path) {
                                    this.open_folders.insert(path.clone());
                                }
                                cx.notify();
                            }
                        } else {
                            if double {
                                this.open_path(path.clone(), window, cx);
                            } else {
                                this.open_preview_path(path.clone(), window, cx);
                            }
                        }
                    }))
                    .on_aux_click(cx.listener({
                        let path = path_for_menu;
                        move |this, event: &gpui::ClickEvent, _window, cx| {
                            this.select_tree_path_for_menu(&path, cx);
                            let position = event.position();
                            this.context_menu = Some(ContextMenu {
                                path: path.clone(),
                                is_dir,
                                x: f32::from(position.x),
                                y: f32::from(position.y),
                            });
                            cx.notify();
                        }
                    }))
                    .child(if is_dir {
                        if open { "▾" } else { "▸" }
                    } else {
                        " "
                    })
                    .child(if is_dir { "▣" } else { "▤" })
                    .child(if let Some(value) = renaming {
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .px(px(3.))
                            .rounded(px(3.))
                            .bg(rgba(hover))
                            .whitespace_nowrap()
                            .child(value)
                            .into_any_element()
                    } else {
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(row.name.clone())
                            .into_any_element()
                    })
                    .into_any_element()
            }));
            items
        }
        SidebarTab::FunctionList => {
            let Some((tab_index, symbols)) = function_list else {
                return vec![
                    div()
                        .p(px(10.))
                        .text_size(px(11.))
                        .text_color(rgba(muted))
                        .child("Open an editable file to see symbols")
                        .into_any_element(),
                ];
            };
            let flat = gpui_monaco::outline::flatten_symbols(symbols);
            if flat.is_empty() {
                return vec![
                    div()
                        .p(px(10.))
                        .text_size(px(11.))
                        .text_color(rgba(muted))
                        .child("No symbols yet")
                        .into_any_element(),
                ];
            }
            let mut list = div()
                .id("function-list")
                .flex()
                .flex_col()
                .gap(px(1.))
                .overflow_y_scroll()
                .p(px(2.));
            for (index, (depth, _container, symbol)) in flat.into_iter().enumerate() {
                let point = symbol.selection_range.start;
                let glyph = match symbol.kind {
                    gpui_monaco::providers::SymbolKind::Class => "C",
                    gpui_monaco::providers::SymbolKind::Struct => "S",
                    gpui_monaco::providers::SymbolKind::Enum => "E",
                    gpui_monaco::providers::SymbolKind::Interface => "I",
                    gpui_monaco::providers::SymbolKind::Method => "m",
                    gpui_monaco::providers::SymbolKind::Function => "ƒ",
                    gpui_monaco::providers::SymbolKind::Module => "M",
                    gpui_monaco::providers::SymbolKind::Constant => "k",
                    gpui_monaco::providers::SymbolKind::Field
                    | gpui_monaco::providers::SymbolKind::Property => "p",
                    _ => "·",
                };
                list = list.child(
                    div()
                        .id(("function-row", index))
                        .min_h(px(22.))
                        .px(px(5.))
                        .pl(px(5. + depth as f32 * 10.))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .rounded(px(3.))
                        .cursor_pointer()
                        .text_size(px(11.))
                        .text_color(rgba(text))
                        .hover(move |style| style.bg(rgba(hover)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.reveal_code_symbol(tab_index, point, window, cx);
                        }))
                        .child(div().w(px(10.)).text_color(rgba(muted)).child(glyph))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(symbol.name.clone()),
                        ),
                );
            }
            vec![list.into_any_element()]
        }
        SidebarTab::Home => vec![
            div()
                .p(px(10.))
                .text_size(px(11.))
                .text_color(rgba(muted))
                .child(std::env::var("HOME").unwrap_or_else(|_| "Home".into()))
                .into_any_element(),
        ],
    }
}

fn sidebar_tab_button(
    label: &'static str,
    value: SidebarTab,
    current: SidebarTab,
    muted: u32,
    text: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let active = value == current;
    div()
        .id(label)
        .h(px(30.))
        .px(px(4.))
        .flex()
        .items_center()
        .cursor_pointer()
        .text_size(px(10.))
        .text_color(rgba(if active { text } else { muted }))
        .when(active, |el| el.border_b(px(2.)).border_color(rgba(accent)))
        .on_click(cx.listener(move |this, _, _window, cx| {
            this.sidebar_tab = value;
            cx.notify();
        }))
        .child(label)
}

fn empty_state(accent: u32, muted: u32, hover: u32, cx: &mut Context<ZPad>) -> impl IntoElement {
    div()
        .flex_1()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(12.))
        .child(div().text_size(px(30.)).child("ZPad"))
        .child(
            div()
                .text_size(px(13.))
                .text_color(rgba(muted))
                .child("Open a file or folder to start editing"),
        )
        .child(
            div()
                .flex()
                .gap(px(8.))
                .child(
                    div()
                        .id("empty-open-file")
                        .px(px(14.))
                        .py(px(7.))
                        .rounded(px(6.))
                        .bg(rgba(accent))
                        .text_size(px(12.))
                        .cursor_pointer()
                        .on_click(
                            cx.listener(|this, _, window, cx| this.open_file_dialog(window, cx)),
                        )
                        .child("Open File"),
                )
                .child(
                    div()
                        .id("empty-open-folder")
                        .px(px(14.))
                        .py(px(7.))
                        .rounded(px(6.))
                        .bg(rgba(hover))
                        .text_size(px(12.))
                        .cursor_pointer()
                        .on_click(
                            cx.listener(|this, _, window, cx| this.open_folder_dialog(window, cx)),
                        )
                        .child("Open Folder"),
                )
                .child(
                    div()
                        .id("empty-new-file")
                        .px(px(14.))
                        .py(px(7.))
                        .rounded(px(6.))
                        .bg(rgba(hover))
                        .text_size(px(12.))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, window, cx| this.new_file(window, cx)))
                        .child("New File"),
                ),
        )
}

fn theme_picker(
    settings: &Settings,
    surface: u32,
    border: u32,
    muted: u32,
    accent: u32,
    text: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut rows: Vec<(String, String, bool)> = vec![(
        "system".into(),
        "Follow System".into(),
        settings.theme == "system",
    )];
    rows.extend(zpad_theme::all().iter().map(|theme| {
        (
            theme.id.clone(),
            theme.name.clone(),
            settings.theme == theme.id,
        )
    }));
    let mut list = div()
        .id("theme-picker")
        .flex()
        .flex_col()
        .gap(px(1.))
        .max_h(px(260.))
        .overflow_y_scroll()
        .p(px(4.))
        .rounded(px(6.))
        .bg(rgba(surface))
        .border(px(1.))
        .border_color(rgba(border));
    for (id, name, active) in rows {
        let click_id = id.clone();
        list = list.child(
            div()
                .id(name.clone())
                .h(px(24.))
                .flex()
                .items_center()
                .justify_between()
                .px(px(8.))
                .rounded(px(4.))
                .cursor_pointer()
                .text_size(px(11.))
                .text_color(rgba(if active { text } else { muted }))
                .when(active, |el| {
                    el.bg(rgba(accent)).text_color(rgba(0xFFFFFFFF))
                })
                .hover(move |style| style.bg(rgba(border)))
                .on_click(cx.listener(move |this, _, _window, cx| this.apply_theme(&click_id, cx)))
                .child(name),
        );
    }
    list
}

/// GitHub's heading fragments: lowercase words joined by single hyphens,
/// punctuation dropped. Duplicate headings get `-1`, `-2`, … suffixes in
/// document order, so every outline entry and `#fragment` link is unique.
fn heading_slugs(headings: &[(u8, String)]) -> Vec<String> {
    let mut used = HashSet::new();
    let mut slugs = Vec::with_capacity(headings.len());
    for (_, title) in headings {
        let base = heading_slug(title);
        let mut slug = base.clone();
        let mut suffix = 1usize;
        while !used.insert(slug.clone()) {
            slug = format!("{base}-{suffix}");
            suffix += 1;
        }
        slugs.push(slug);
    }
    slugs
}

fn outline_index(headings: &[(u8, String)], fragment: &str) -> Option<usize> {
    heading_slugs(headings)
        .iter()
        .position(|slug| slug == fragment)
}

fn heading_slug(title: &str) -> String {
    let mut slug = String::with_capacity(title.len());
    let mut pending_dash = false;
    for ch in title.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            if pending_dash && !slug.is_empty() {
                slug.push('-');
            }
            pending_dash = false;
            for lower in ch.to_lowercase() {
                slug.push(lower);
            }
        } else if ch.is_whitespace() || ch == '-' {
            pending_dash = true;
        }
    }
    slug
}

fn markdown_image_regex() -> &'static regex::Regex {
    static IMAGE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    IMAGE.get_or_init(|| {
        regex::Regex::new(r"!\[([^\]]*)\]\(([^)\s]+)\)").expect("valid markdown image regex")
    })
}

fn markdown_remote_image_urls(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut urls = Vec::new();
    for capture in markdown_image_regex().captures_iter(text) {
        let Some(url) = capture.get(2) else {
            continue;
        };
        let lower = url.as_str().to_ascii_lowercase();
        if (lower.starts_with("http://") || lower.starts_with("https://"))
            && seen.insert(url.as_str().to_string())
        {
            urls.push(url.as_str().to_string());
        }
    }
    urls
}

/// Downloads one remote image with a deadline, a redirect cap, an
/// image-content-type check, and a hard body limit. Runs on a dedicated
/// thread because the GPUI snapshot ships no HTTP client and a blocking
/// request must never run on the UI thread.
fn download_remote_image(url: &str, cache_dir: &Path) -> Option<PathBuf> {
    use std::io::Read as _;

    if let Some(cached) = image_cache::remote_cached(url, cache_dir) {
        return Some(cached);
    }
    let agent = ureq::AgentBuilder::new()
        .timeout(image_cache::REMOTE_TIMEOUT)
        .timeout_connect(Duration::from_secs(5))
        .redirects(5)
        .build();
    let response = match agent.get(url).set("Accept", "image/*").call() {
        Ok(response) => response,
        Err(err) => {
            tracing::warn!(%url, %err, "remote image request failed");
            return None;
        }
    };
    if let Some(kind) = response.header("Content-Type")
        && !kind.to_ascii_lowercase().starts_with("image/")
    {
        tracing::warn!(%url, %kind, "remote image has a non-image content type");
        return None;
    }
    if let Some(length) = response
        .header("Content-Length")
        .and_then(|value| value.parse::<u64>().ok())
        && length > image_cache::MAX_REMOTE_BYTES
    {
        tracing::warn!(%url, length, "remote image body is too large");
        return None;
    }

    let mut bytes = Vec::new();
    let mut reader = response
        .into_reader()
        .take(image_cache::MAX_REMOTE_BYTES + 1);
    if reader.read_to_end(&mut bytes).is_err() {
        return None;
    }
    if bytes.len() as u64 > image_cache::MAX_REMOTE_BYTES {
        tracing::warn!(%url, "remote image body exceeded the limit");
        return None;
    }
    image_cache::store_remote(&bytes, url, cache_dir)
}

/// Turns Markdown image links to local files into absolute, angle-bracketed
/// paths so the preview can load them with GPUI's image cache. Angle brackets
/// keep spaces and parentheses in the path. Missing files, files over
/// 10 MB and images over 24 MP keep their original link, so the renderer
/// shows the alt text.
#[cfg(test)]
fn localize_markdown_images(text: &str, base: Option<&Path>, cache_dir: Option<&Path>) -> String {
    localize_markdown_images_resolved(text, base, |path| {
        Some(
            cache_dir
                .and_then(|dir| image_cache::prepare(path, dir))
                .unwrap_or_else(|| path.to_path_buf()),
        )
    })
}

/// Shared image localization. `display` decides what the renderer should load:
/// a prepared/cached path, the original path, or `None` to keep the alt text
/// while a background preparation runs.
fn localize_markdown_images_resolved(
    text: &str,
    base: Option<&Path>,
    mut display: impl FnMut(&Path) -> Option<PathBuf>,
) -> String {
    let regex = markdown_image_regex();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for capture in regex.captures_iter(text) {
        let Some(whole) = capture.get(0) else {
            continue;
        };
        let Some(url) = capture.get(2) else { continue };
        out.push_str(&text[last..whole.start()]);
        last = whole.end();
        let raw = url.as_str();
        if raw.starts_with("http://") || raw.starts_with("https://") || raw.starts_with('#') {
            out.push_str(whole.as_str());
            continue;
        }
        let alt = capture.get(1).map(|alt| alt.as_str()).unwrap_or("");
        if raw.starts_with("data:") {
            if raw.len() as u64 > image_cache::MAX_REMOTE_BYTES {
                out.push_str(&format!("![{alt}](zpad-remote-image)"));
            } else {
                out.push_str(whole.as_str());
            }
            continue;
        }
        let decoded = urlencoding::decode(raw)
            .map(|decoded| decoded.into_owned())
            .unwrap_or_else(|_| raw.to_string());
        let decoded = decoded.trim_start_matches('<').trim_end_matches('>');
        let decoded = decoded.strip_prefix("file://").unwrap_or(decoded);
        let path = Path::new(decoded);
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else if let Some(base) = base {
            base.join(path)
        } else {
            out.push_str(whole.as_str());
            continue;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            out.push_str(whole.as_str());
            continue;
        };
        if !meta.is_file() || meta.len() > image_cache::MAX_LOCAL_BYTES {
            out.push_str(whole.as_str());
            continue;
        }
        if let Ok((width, height)) = image::image_dimensions(&path)
            && u64::from(width) * u64::from(height) > image_cache::MAX_DECODE_PX
        {
            out.push_str(whole.as_str());
            continue;
        }
        match display(&path) {
            Some(display_path) => out.push_str(&format!("![{alt}](<{}>)", display_path.display())),
            None => out.push_str(&format!("![{alt}](zpad-remote-image)")),
        }
    }
    out.push_str(&text[last..]);
    out
}

struct SearchScan {
    rows: Vec<SearchRow>,
    truncated: bool,
    cancelled: bool,
    /// Large-document snapshot versions the rows were produced from.
    versions: Vec<(usize, u64)>,
    /// Folder-search files skipped because they are binary, oversized or
    /// not valid UTF-8 for the mmap path.
    skipped: usize,
}

/// Scans snapshots off the UI thread. Matches are grouped by document, with
/// the same 200-per-file and 2000-total caps as the Go version. The query is
/// compiled once for the whole scan.
/// Reads and prepares one file off the UI thread. The branch mirrors the old
/// synchronous open path: huge files only decide whether Qem may try, large
/// files run encoding detection (and the UTF-8 transcode cache), and normal
/// files are fully decoded here, including line counting.
fn open_worker(job: OpenJob) -> OpenOutcome {
    let path = std::fs::canonicalize(&job.path).unwrap_or_else(|_| job.path.clone());
    let meta = match std::fs::metadata(&path) {
        Ok(meta) => meta,
        Err(err) => return OpenOutcome::Failed(err.to_string()),
    };
    if meta.is_dir() {
        return OpenOutcome::Failed("the path is a folder".into());
    }
    let file_len = meta.len();
    if job.cancel.load(Ordering::Relaxed) {
        return OpenOutcome::Failed("Open cancelled".into());
    }
    if !job.force_large && file_len >= job.huge_bytes {
        // Qem needs the source encoding before it can open; decide it here
        // so the UI thread never reads the file. UTF-32 has no Qem codec and
        // goes straight to the read-only virtual view.
        return match ZPad::large_file_encoding(&path, file_len) {
            Ok(encoding) if !matches!(encoding, Encoding::Utf32Le | Encoding::Utf32Be) => {
                OpenOutcome::Qem {
                    path,
                    size: file_len,
                    encoding,
                }
            }
            Ok(_) => prepare_large_open(&job, path, file_len, &meta),
            Err(err) => {
                if file_len <= file::HARD_MAX_BYTES {
                    open_legacy(&job, path)
                } else {
                    OpenOutcome::Failed(err)
                }
            }
        };
    }
    if file_len >= job.large_view_bytes {
        return prepare_large_open(&job, path, file_len, &meta);
    }
    open_legacy(&job, path)
}

/// The normal decoder path, shared by files below the large-view threshold
/// and by large files whose encoding could not be sampled (the old code fell
/// back to the whole-file decoder for those).
fn open_legacy(job: &OpenJob, path: PathBuf) -> OpenOutcome {
    match file::open(&path, job.large_file_mb) {
        Ok(mut opened) => {
            let mut draft = DraftUse::None;
            if let (Some(dir), Some(entry)) = (&job.drafts_dir, find_draft(job, &path, false))
                && let Ok(text) = std::fs::read_to_string(dir.join(&entry.id))
            {
                if text != opened.text {
                    opened.text = text;
                    draft = DraftUse::Applied(entry.id);
                } else {
                    draft = DraftUse::Retire(entry.id);
                }
            }
            // Build the rope here rather than on the UI thread; the model
            // wraps this buffer when the document is installed.
            let (line_count, mixed_eol) = if matches!(draft, DraftUse::Applied(_)) {
                let stats = file::line_stats(&opened.text);
                (stats.lines, stats.mixed())
            } else {
                (opened.line_count, opened.mixed_eol)
            };
            let buffer = gpui_monaco::text::Buffer::new(&opened.text);
            OpenOutcome::Text {
                prepared: PreparedText {
                    path: opened.path,
                    buffer,
                    encoding: opened.encoding,
                    size: opened.size,
                    modified: opened.modified,
                    read_only: opened.read_only,
                    line_count,
                    mixed_eol,
                    draft,
                },
            }
        }
        Err(file::OpenError::Binary) => match file::open_binary(&path) {
            Ok(opened) => {
                let mut draft = None;
                if let (Some(dir), Some(entry)) = (&job.drafts_dir, find_draft(job, &path, true))
                    && let Ok(bytes) = std::fs::read(dir.join(&entry.id))
                {
                    draft = Some(HexDraft {
                        retire: bytes == opened.bytes,
                        id: entry.id,
                        bytes,
                    });
                }
                OpenOutcome::Hex { opened, draft }
            }
            Err(err) => OpenOutcome::Failed(err.to_string()),
        },
        Err(err) => OpenOutcome::Failed(err.to_string()),
    }
}

fn find_draft(job: &OpenJob, path: &Path, binary: bool) -> Option<draft::Entry> {
    let key = path.display().to_string();
    job.draft_entries
        .iter()
        .rev()
        .find(|entry| entry.binary == binary && entry.path.as_deref() == Some(key.as_str()))
        .cloned()
}

fn prepare_large_open(
    job: &OpenJob,
    path: PathBuf,
    file_len: u64,
    meta: &std::fs::Metadata,
) -> OpenOutcome {
    let encoding = match ZPad::large_file_encoding(&path, file_len) {
        Ok(encoding) => encoding,
        Err(err) => {
            // A file whose samples cannot be classified may still decode
            // through the whole-file path (the old behavior fell back).
            if file_len <= file::HARD_MAX_BYTES {
                return open_legacy(job, path);
            }
            return OpenOutcome::Failed(err);
        }
    };
    let source_path = if matches!(encoding, Encoding::Utf8 | Encoding::Utf8Bom) {
        path.clone()
    } else {
        if file_len > LARGE_ENCODED_MAX_BYTES {
            return OpenOutcome::Failed(format!(
                "{} files larger than {} MB cannot be converted",
                encoding.label(),
                LARGE_ENCODED_MAX_BYTES >> 20
            ));
        }
        match ZPad::converted_large_path(&job.data_dir, &path, encoding, Some(meta)) {
            Ok(converted) => converted,
            Err(err) => return OpenOutcome::Failed(format!("Cannot convert large file: {err}")),
        }
    };
    OpenOutcome::Large {
        path,
        source_path,
        encoding,
        size: meta.len(),
        modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
    }
}

/// Bytes of rope text searched per regex call. Large enough that per-window
/// regex overhead is negligible, small enough to keep the extra copy bounded.
const SNAPSHOT_SEARCH_WINDOW: usize = 512 * 1024;

/// Searches an editable model snapshot without exporting it to a `String`
/// for literal queries. Regex and whole-word queries still need a contiguous
/// buffer, but it is built here on the worker thread rather than on the UI
/// thread.
fn search_snapshot_hits(
    searcher: &search::Searcher,
    query: &str,
    options: search::SearchOptions,
    snapshot: &gpui_monaco::text::BufferSnapshot,
    max: usize,
    cancel: &AtomicBool,
) -> (Vec<search::Hit>, bool) {
    if options.regex || options.whole_word {
        let text = snapshot.to_string();
        return searcher.search_cancellable(&text, max, Some(cancel));
    }
    if max == 0 {
        return (Vec::new(), false);
    }
    let rope = snapshot.rope();
    let overlap = (query.chars().count().saturating_mul(4) + 64).min(1 << 20);
    let mut hits = Vec::new();
    let mut emitted = 0usize;
    let mut carry = String::new();
    let mut window = String::new();
    let mut window_start = 0usize;
    let mut chunk_offset = 0usize;
    let mut chunks = rope.chunks();
    let mut exhausted = false;
    loop {
        while window.len() < SNAPSHOT_SEARCH_WINDOW && !exhausted {
            match chunks.next() {
                Some(chunk) => {
                    if window.is_empty() {
                        window_start = chunk_offset.saturating_sub(carry.len());
                        window.push_str(&carry);
                    }
                    window.push_str(chunk);
                    chunk_offset += chunk.len();
                }
                None => exhausted = true,
            }
        }
        if window.is_empty() {
            break;
        }
        if cancel.load(Ordering::Relaxed) {
            return (Vec::new(), true);
        }
        let remaining = max.saturating_sub(hits.len());
        if remaining == 0 {
            break;
        }
        let (found, cancelled) = searcher.search_cancellable(&window, remaining, Some(cancel));
        if cancelled {
            return (Vec::new(), true);
        }
        for hit in found {
            let start = window_start + hit.start;
            let end = window_start + hit.end;
            if start < emitted {
                continue;
            }
            let point = rope.offset_to_point(start.min(rope.len()));
            hits.push(search::Hit {
                start,
                end,
                line: point.row as usize,
                column: point.column as usize,
            });
            emitted = end;
        }
        if exhausted {
            break;
        }
        let mut keep_from = window.len().saturating_sub(overlap);
        while keep_from > 0 && !window.is_char_boundary(keep_from) {
            keep_from -= 1;
        }
        window_start += keep_from;
        carry.clear();
        carry.push_str(&window[keep_from..]);
        window.clear();
        window.push_str(&carry);
    }
    (hits, false)
}

fn scan_documents(
    inputs: Vec<SearchInput>,
    query: &str,
    options: search::SearchOptions,
    cancel: &AtomicBool,
) -> Result<SearchScan, String> {
    const MAX_PER_FILE: usize = 200;
    const MAX_TOTAL: usize = 2000;
    let searcher = search::Searcher::new(query, options).map_err(|err| err.to_string())?;
    let mmap_query = if options.regex {
        zpad_search::SearchQuery::Regex(query.to_string())
    } else {
        zpad_search::SearchQuery::Literal(query.to_string())
    };
    let mmap_options = zpad_search::SearchOptions {
        case_sensitive: options.case_sensitive,
        whole_word: options.whole_word,
    };
    let mut rows = Vec::new();
    let mut versions = Vec::new();
    let mut total = 0usize;
    let mut truncated = false;
    let count = inputs.len();
    for (position, input) in inputs.into_iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Ok(SearchScan {
                rows: Vec::new(),
                truncated: false,
                cancelled: true,
                versions,
                skipped: 0,
            });
        }
        let remaining = MAX_TOTAL.saturating_sub(total);
        if remaining == 0 {
            truncated = true;
            break;
        }
        let per_file = remaining.min(MAX_PER_FILE);
        let target = match &input {
            SearchInput::Snapshot { target, .. } | SearchInput::Mmap { target, .. } => {
                target.clone()
            }
        };
        match input {
            SearchInput::Snapshot { snapshot, .. } => {
                let (mut hits, cancelled) = search_snapshot_hits(
                    &searcher,
                    query,
                    options,
                    &snapshot,
                    per_file + 1,
                    cancel,
                );
                if cancelled {
                    return Ok(SearchScan {
                        rows: Vec::new(),
                        truncated: false,
                        cancelled: true,
                        versions,
                        skipped: 0,
                    });
                }
                if hits.is_empty() {
                    continue;
                }
                if hits.len() > per_file {
                    hits.truncate(per_file);
                    truncated = true;
                }
                total += hits.len();
                rows.push(SearchRow::header(target.clone(), hits.len()));
                let rope = snapshot.rope();
                for hit in hits {
                    let line_start =
                        rope.point_to_offset(gpui_monaco::text::Point::new(hit.line as u32, 0));
                    let line_len = rope.line_len(hit.line as u32) as usize;
                    let line_text = rope.slice(line_start..line_start + line_len).to_string();
                    let preview = clip_preview(&line_text, hit.column);
                    rows.push(SearchRow::hit(target.clone(), hit, preview));
                }
                if let SearchTarget::Doc(doc) = target {
                    versions.push((doc, snapshot.version() as u64));
                }
            }
            SearchInput::Mmap {
                snapshot, index, ..
            } => {
                let outcome =
                    zpad_search::search(&snapshot, &mmap_query, mmap_options, per_file + 1, cancel)
                        .map_err(|err| err.to_string())?;
                if outcome.cancelled {
                    return Ok(SearchScan {
                        rows: Vec::new(),
                        truncated: false,
                        cancelled: true,
                        versions,
                        skipped: 0,
                    });
                }
                if !outcome.is_current(&snapshot) {
                    continue;
                }
                let mut hits = outcome.hits;
                if hits.is_empty() {
                    continue;
                }
                if hits.len() > per_file {
                    hits.truncate(per_file);
                    truncated = true;
                }
                if outcome.truncated {
                    truncated = true;
                }
                total += hits.len();
                rows.push(SearchRow::header(target.clone(), hits.len()));
                for hit in hits {
                    let line = snapshot.line_of_offset(&index, hit.start).unwrap_or(0);
                    let line_start = snapshot.line_start(&index, line).unwrap_or(0);
                    let line_text = snapshot.line_text(&index, line).unwrap_or("");
                    let column =
                        usize::try_from(hit.start.saturating_sub(line_start)).unwrap_or(usize::MAX);
                    let preview = clip_preview(line_text, column);
                    rows.push(SearchRow::hit(
                        target.clone(),
                        search::Hit {
                            start: usize::try_from(hit.start).unwrap_or(usize::MAX),
                            end: usize::try_from(hit.end).unwrap_or(usize::MAX),
                            line: usize::try_from(line).unwrap_or(usize::MAX),
                            column,
                        },
                        preview,
                    ));
                }
                if let SearchTarget::Doc(doc) = target {
                    versions.push((doc, outcome.version));
                }
            }
        }
        if total >= MAX_TOTAL && (position + 1 < count || truncated) {
            truncated = true;
            break;
        }
    }
    Ok(SearchScan {
        rows,
        truncated,
        cancelled: false,
        versions,
        skipped: 0,
    })
}

const MAX_REPLACE_FILE_BYTES: u64 = 64 << 20;
/// Files above this size are decoded one at a time even in a parallel scan,
/// so a batch of large encoded files cannot multiply peak memory by the
/// rayon thread count. Larger mmap-backed files are cheap and stay parallel.
const PARALLEL_SCAN_MAX_BYTES: u64 = 4 << 20;

fn replace_regex(
    query: &str,
    options: search::SearchOptions,
) -> Result<(regex::Regex, bool), String> {
    let literal = !options.regex;
    let mut pattern = if literal {
        regex::escape(query)
    } else {
        query.to_string()
    };
    if options.whole_word {
        pattern = format!(r"\b(?:{pattern})\b");
    }
    let regex = regex::RegexBuilder::new(&pattern)
        .case_insensitive(!options.case_sensitive)
        .multi_line(true)
        .dot_matches_new_line(query.contains('\n'))
        .build()
        .map_err(|err| format!("invalid regular expression: {err}"))?;
    Ok((regex, literal))
}

fn replace_text(regex: &regex::Regex, text: &str, replacement: &str, literal: bool) -> String {
    if literal {
        regex
            .replace_all(text, |_: &regex::Captures<'_>| replacement.to_string())
            .into_owned()
    } else {
        regex.replace_all(text, replacement).into_owned()
    }
}

struct ReplaceComputation {
    count: usize,
    sample: String,
    new_text: String,
}

/// Counts matches and builds the replaced text on the worker. The UI keeps a
/// model snapshot only; the final `model.edit` is the one unavoidable UI step.
fn compute_text_replace(
    snapshot: gpui_monaco::text::BufferSnapshot,
    query: &str,
    replacement: &str,
    options: search::SearchOptions,
) -> Result<ReplaceComputation, String> {
    let text = snapshot.to_string();
    let (regex, literal) = replace_regex(query, options)?;
    let count = regex.find_iter(&text).count();
    if count == 0 {
        return Err("No matches in the current file".into());
    }
    let sample = regex
        .find(&text)
        .map(|found| clip_preview(&text[found.start()..found.end()], 0))
        .unwrap_or_default();
    let new_text = replace_text(&regex, &text, replacement, literal);
    if new_text == text {
        return Err("Replacement made no changes".into());
    }
    Ok(ReplaceComputation {
        count,
        sample,
        new_text,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_replace_preview(
    root: PathBuf,
    query: &str,
    replacement: &str,
    options: search::SearchOptions,
    skip_paths: HashSet<PathBuf>,
    show_hidden: bool,
    filter: SearchPathFilter,
    cancel: &AtomicBool,
) -> Result<ReplacePreview, String> {
    let (regex, _) = replace_regex(query, options)?;
    let mut paths = Vec::new();
    collect_search_files(&root, show_hidden, cancel, &mut paths);
    paths.retain(|path| filter.allows(path, &root));
    paths.sort();
    if cancel.load(Ordering::Relaxed) {
        return Err("Replace cancelled".into());
    }
    let mut files = Vec::new();
    let mut total_matches = 0usize;
    let mut skipped = 0usize;
    use rayon::prelude::*;
    const FOLDER_BATCH: usize = 64;
    for batch in paths.chunks(FOLDER_BATCH) {
        if cancel.load(Ordering::Relaxed) {
            return Err("Replace cancelled".into());
        }
        let results: Vec<ReplaceFileScan> = batch
            .par_iter()
            .map(|path| replace_file_plan(path, &regex, &skip_paths, cancel, false))
            .collect();
        for (path, result) in batch.iter().zip(results) {
            let result = if matches!(&result, ReplaceFileScan::Serial) {
                replace_file_plan(path, &regex, &skip_paths, cancel, true)
            } else {
                result
            };
            match result {
                ReplaceFileScan::Cancelled => return Err("Replace cancelled".into()),
                ReplaceFileScan::Skipped => skipped += 1,
                ReplaceFileScan::Empty => {}
                ReplaceFileScan::Serial => {}
                ReplaceFileScan::Plan(plan) => {
                    total_matches = total_matches.saturating_add(plan.count);
                    files.push(plan);
                }
            }
        }
    }
    Ok(ReplacePreview {
        query: query.to_string(),
        replacement: replacement.to_string(),
        options,
        files,
        total_matches,
        skipped,
    })
}

enum ReplaceFileScan {
    Plan(ReplaceFilePlan),
    Empty,
    Skipped,
    Cancelled,
    /// Too large to decode inside a parallel worker.
    Serial,
}

fn replace_file_plan(
    path: &Path,
    regex: &regex::Regex,
    skip_paths: &HashSet<PathBuf>,
    cancel: &AtomicBool,
    serial: bool,
) -> ReplaceFileScan {
    if cancel.load(Ordering::Relaxed) {
        return ReplaceFileScan::Cancelled;
    }
    if skip_paths.contains(path) {
        return ReplaceFileScan::Skipped;
    }
    let Ok(meta) = std::fs::metadata(path) else {
        return ReplaceFileScan::Skipped;
    };
    if meta.len() > MAX_REPLACE_FILE_BYTES {
        return ReplaceFileScan::Skipped;
    }
    if !serial && meta.len() > PARALLEL_SCAN_MAX_BYTES {
        return ReplaceFileScan::Serial;
    }
    let Ok(opened) = file::open(path, 20) else {
        return ReplaceFileScan::Skipped;
    };
    let count = regex.find_iter(&opened.text).count();
    if count == 0 {
        return ReplaceFileScan::Empty;
    }
    let sample = regex
        .find(&opened.text)
        .map(|found| {
            let line = opened.text[..found.start()]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count();
            clip_preview(opened.text.lines().nth(line).unwrap_or(""), 0)
        })
        .unwrap_or_default();
    ReplaceFileScan::Plan(ReplaceFilePlan {
        path: path.to_path_buf(),
        count,
        sample,
        size: opened.size,
        modified: opened.modified,
        encoding: opened.encoding,
    })
}

fn apply_replace_preview(
    preview: &ReplacePreview,
    cancel: &AtomicBool,
) -> Result<ReplaceReport, String> {
    let (regex, literal) = replace_regex(&preview.query, preview.options)?;
    let mut report = ReplaceReport {
        matches: 0,
        files: 0,
        skipped: 0,
        conflicts: 0,
        replaced_paths: Vec::new(),
    };
    for plan in &preview.files {
        if cancel.load(Ordering::Relaxed) {
            return Err("Replace cancelled".into());
        }
        let Ok(meta) = std::fs::metadata(&plan.path) else {
            report.skipped += 1;
            continue;
        };
        if meta.len() != plan.size
            || meta.modified().unwrap_or(SystemTime::UNIX_EPOCH) != plan.modified
        {
            report.conflicts += 1;
            continue;
        }
        let Ok(opened) = file::open_with(&plan.path, plan.encoding, 20) else {
            report.skipped += 1;
            continue;
        };
        let count = regex.find_iter(&opened.text).count();
        if count == 0 {
            report.conflicts += 1;
            continue;
        }
        let new_text = replace_text(&regex, &opened.text, &preview.replacement, literal);
        if new_text == opened.text {
            continue;
        }
        match file::save(&plan.path, &new_text, plan.encoding) {
            Ok(_) => {
                report.matches = report.matches.saturating_add(count);
                report.files += 1;
                report.replaced_paths.push(plan.path.clone());
            }
            Err(_) => report.skipped += 1,
        }
    }
    Ok(report)
}

/// Recursively searches a workspace. Small and encoded files go through the
/// normal decoder; files above the old 200 MB reader cap use the UTF-8 mmap
/// path and build a line index only for the file being searched.
fn search_large_lines(
    snapshot: DocumentSnapshot,
    index: Arc<LineIndex>,
    query: &str,
    options: search::SearchOptions,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<Vec<u64>, String> {
    let query = if options.regex {
        zpad_search::SearchQuery::Regex(query.to_string())
    } else {
        zpad_search::SearchQuery::Literal(query.to_string())
    };
    let options = zpad_search::SearchOptions {
        case_sensitive: options.case_sensitive,
        whole_word: options.whole_word,
    };
    let outcome = zpad_search::search(&snapshot, &query, options, limit, cancel)
        .map_err(|err| err.to_string())?;
    if outcome.cancelled {
        return Ok(Vec::new());
    }
    let mut seen = HashSet::new();
    let mut lines = Vec::new();
    for hit in outcome.hits {
        if let Some(line) = snapshot.line_of_offset(&index, hit.start)
            && seen.insert(line)
        {
            lines.push(line);
        }
    }
    Ok(lines)
}

#[derive(Clone, Debug, Default)]
struct SearchPathFilter {
    include: Vec<String>,
    exclude: Vec<String>,
}

impl SearchPathFilter {
    fn new(include: &str, exclude: &str) -> Self {
        let split = |value: &str| -> Vec<String> {
            value
                .split(|ch: char| ch.is_whitespace() || ch == ',' || ch == ';')
                .map(str::trim)
                .filter(|pattern| !pattern.is_empty())
                .map(str::to_string)
                .collect()
        };
        Self {
            include: split(include),
            exclude: split(exclude),
        }
    }

    fn allows(&self, path: &Path, root: &Path) -> bool {
        let relative = path.strip_prefix(root).unwrap_or(path);
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let relative = relative.to_string_lossy().replace('\\', "/");
        let matches = |patterns: &[String]| {
            patterns.iter().any(|pattern| {
                if pattern.contains('/') {
                    wildcard_match(pattern, &relative)
                } else {
                    wildcard_match(pattern, &name)
                }
            })
        };
        (self.include.is_empty() || matches(&self.include)) && !matches(&self.exclude)
    }
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.to_lowercase().chars().collect();
    let text: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star = None;
    let mut star_text = 0usize;
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some(pi);
            star_text = ti;
            pi += 1;
        } else if let Some(star_pos) = star {
            pi = star_pos + 1;
            star_text += 1;
            ti = star_text;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

fn looks_like_hex_query(query: &str) -> bool {
    let query = query.trim();
    if query.is_empty() {
        return false;
    }
    query.contains("??")
        || query.starts_with("0x")
        || (query.split_whitespace().count() > 1 && parse_hex_pattern(query).is_some())
}

/// Parses `48 8B ?? ?? 89`, `488B??89`, and `0x48 0x8B ...`. `None` means
/// this is ordinary text rather than a byte pattern.
fn parse_hex_pattern(query: &str) -> Option<Vec<Option<u8>>> {
    let mut pattern = Vec::new();
    for token in query.split_whitespace() {
        let token = token.strip_prefix("0x").unwrap_or(token);
        if token == "?" || token == "??" {
            pattern.push(None);
            continue;
        }
        if token.is_empty() || !token.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '?') {
            return None;
        }
        if token.len().is_multiple_of(2) {
            let bytes = token.as_bytes();
            for pair in bytes.as_chunks::<2>().0 {
                if pair == b"??" {
                    pattern.push(None);
                } else if pair.iter().all(|byte| byte.is_ascii_hexdigit()) {
                    pattern.push(Some(
                        u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?,
                    ));
                } else {
                    return None;
                }
            }
        } else {
            return None;
        }
    }
    (!pattern.is_empty()).then_some(pattern)
}

fn parse_hex_replacement(text: &str) -> Vec<u8> {
    if let Some(pattern) = parse_hex_pattern(text)
        && pattern.iter().all(Option::is_some)
    {
        return pattern.into_iter().flatten().collect();
    }
    text.as_bytes().to_vec()
}

fn scan_hex_pattern(bytes: &[u8], pattern: &[Option<u8>], limit: usize) -> Vec<usize> {
    if pattern.is_empty() || pattern.len() > bytes.len() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for offset in 0..=bytes.len() - pattern.len() {
        if hits.len() >= limit {
            break;
        }
        if pattern
            .iter()
            .enumerate()
            .all(|(index, expected)| expected.is_none_or(|byte| bytes[offset + index] == byte))
        {
            hits.push(offset);
        }
    }
    hits
}

fn hex_search_preview(bytes: &[u8], offset: usize, length: usize) -> String {
    let start = offset.saturating_sub(4) / 16 * 16;
    let end = (offset + length + 4).min(bytes.len()).min(start + 16);
    let hex = bytes[start..end]
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(" ");
    let ascii = bytes[start..end]
        .iter()
        .map(|byte| {
            if byte.is_ascii_graphic() || *byte == b' ' {
                *byte as char
            } else {
                '.'
            }
        })
        .collect::<String>();
    format!("{hex}  |{ascii}|")
}

fn scan_folder(
    root: PathBuf,
    query: &str,
    options: search::SearchOptions,
    cancel: &AtomicBool,
    show_hidden: bool,
    filter: SearchPathFilter,
) -> Result<SearchScan, String> {
    const MAX_TOTAL: usize = 2000;
    let searcher = search::Searcher::new(query, options).map_err(|err| err.to_string())?;
    let mmap_query = if options.regex {
        zpad_search::SearchQuery::Regex(query.to_string())
    } else {
        zpad_search::SearchQuery::Literal(query.to_string())
    };
    let mmap_options = zpad_search::SearchOptions {
        case_sensitive: options.case_sensitive,
        whole_word: options.whole_word,
    };
    let mut files = Vec::new();
    collect_search_files(&root, show_hidden, cancel, &mut files);
    files.retain(|path| filter.allows(path, &root));
    files.sort();
    if cancel.load(Ordering::Relaxed) {
        return Ok(SearchScan {
            rows: Vec::new(),
            truncated: false,
            cancelled: true,
            versions: Vec::new(),
            skipped: 0,
        });
    }
    let mut rows = Vec::new();
    let mut total = 0usize;
    let mut truncated = false;
    let mut skipped = 0usize;
    use rayon::prelude::*;
    // Scan files in bounded batches: rayon parallelizes the IO/decode work,
    // then the merge stays deterministic (sorted path order) and applies the
    // 200/file and 2000 total caps on the UI-facing row list.
    const FOLDER_BATCH: usize = 64;
    for batch in files.chunks(FOLDER_BATCH) {
        if cancel.load(Ordering::Relaxed) {
            return Ok(SearchScan {
                rows: Vec::new(),
                truncated: false,
                cancelled: true,
                versions: Vec::new(),
                skipped,
            });
        }
        let results: Vec<FolderFileScan> = batch
            .par_iter()
            .map(|path| scan_folder_file(path, &searcher, &mmap_query, mmap_options, cancel, false))
            .collect();
        for (path, result) in batch.iter().zip(results) {
            // Large decoded files are deferred out of the parallel batch and
            // scanned one at a time below, keeping peak memory bounded.
            let result = if matches!(&result, FolderFileScan::Serial) {
                scan_folder_file(path, &searcher, &mmap_query, mmap_options, cancel, true)
            } else {
                result
            };
            match result {
                FolderFileScan::Cancelled => {
                    return Ok(SearchScan {
                        rows: Vec::new(),
                        truncated: false,
                        cancelled: true,
                        versions: Vec::new(),
                        skipped,
                    });
                }
                FolderFileScan::Skipped => skipped += 1,
                FolderFileScan::Empty => {}
                FolderFileScan::Serial => {}
                FolderFileScan::Hits {
                    path,
                    hits,
                    file_truncated,
                } => {
                    let remaining = MAX_TOTAL.saturating_sub(total);
                    if remaining == 0 {
                        truncated = true;
                        break;
                    }
                    let take = hits.len().min(remaining);
                    if take < hits.len() || file_truncated {
                        truncated = true;
                    }
                    total += take;
                    rows.push(SearchRow::header(SearchTarget::Path(path.clone()), take));
                    for (hit, preview) in hits.into_iter().take(take) {
                        rows.push(SearchRow::hit(
                            SearchTarget::Path(path.clone()),
                            hit,
                            preview,
                        ));
                    }
                }
            }
        }
        if total >= MAX_TOTAL {
            truncated = true;
            break;
        }
    }
    Ok(SearchScan {
        rows,
        truncated,
        cancelled: false,
        versions: Vec::new(),
        skipped,
    })
}

enum FolderFileScan {
    Hits {
        path: PathBuf,
        hits: Vec<(search::Hit, String)>,
        file_truncated: bool,
    },
    Empty,
    Skipped,
    Cancelled,
    /// Too large to decode inside a parallel worker.
    Serial,
}

fn scan_folder_file(
    path: &Path,
    searcher: &search::Searcher,
    mmap_query: &zpad_search::SearchQuery,
    mmap_options: zpad_search::SearchOptions,
    cancel: &AtomicBool,
    serial: bool,
) -> FolderFileScan {
    const MAX_PER_FILE: usize = 200;
    if cancel.load(Ordering::Relaxed) {
        return FolderFileScan::Cancelled;
    }
    let Ok(meta) = std::fs::metadata(path) else {
        return FolderFileScan::Skipped;
    };
    if !meta.is_file() || meta.len() == 0 {
        return FolderFileScan::Empty;
    }
    if !serial && meta.len() <= file::HARD_MAX_BYTES && meta.len() > PARALLEL_SCAN_MAX_BYTES {
        return FolderFileScan::Serial;
    }
    let result = if meta.len() > file::HARD_MAX_BYTES {
        search_large_path(path, mmap_query, mmap_options, MAX_PER_FILE + 1, cancel)
    } else {
        search_decoded_path(path, searcher, MAX_PER_FILE + 1, cancel)
    };
    let Some((mut hits, file_truncated)) = result else {
        return if cancel.load(Ordering::Relaxed) {
            FolderFileScan::Cancelled
        } else {
            FolderFileScan::Skipped
        };
    };
    if hits.is_empty() {
        return FolderFileScan::Empty;
    }
    let file_truncated = file_truncated || hits.len() > MAX_PER_FILE;
    hits.truncate(MAX_PER_FILE);
    FolderFileScan::Hits {
        path: path.to_path_buf(),
        hits,
        file_truncated,
    }
}

fn collect_search_files(
    root: &Path,
    show_hidden: bool,
    cancel: &AtomicBool,
    out: &mut Vec<PathBuf>,
) {
    // `ignore` supplies the same hidden/symlink safety as the old manual
    // walk, plus `.gitignore` and `.ignore` support. Requiring a `.git`
    // directory would silently disable ignore files in plain workspaces, so
    // the walker honors them regardless of repository status.
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(!show_hidden)
        .parents(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(false)
        .require_git(false)
        .follow_links(false)
        .max_depth(Some(32))
        .filter_entry(move |entry| {
            let name = entry.file_name().to_string_lossy();
            !should_skip_search_entry(&name, !show_hidden)
        });
    for entry in builder.build() {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let Ok(entry) = entry else {
            continue;
        };
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() || !file_type.is_file() {
            continue;
        }
        if is_searchable_file(entry.path()) {
            out.push(entry.into_path());
        }
    }
}

fn should_skip_search_entry(name: &str, skip_hidden: bool) -> bool {
    name == ".DS_Store"
        || name == ".git"
        || name == ".mygo"
        || name == "node_modules"
        || (skip_hidden && name.starts_with('.'))
}

fn is_searchable_file(path: &Path) -> bool {
    let ext = path
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    !matches!(
        ext.as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "bmp"
            | "ico"
            | "pdf"
            | "zip"
            | "gz"
            | "xz"
            | "bz2"
            | "7z"
            | "tar"
            | "rar"
            | "exe"
            | "dll"
            | "so"
            | "o"
            | "a"
            | "class"
            | "woff"
            | "woff2"
            | "ttf"
            | "otf"
            | "mp3"
            | "mp4"
            | "mkv"
            | "mov"
            | "avi"
            | "db"
            | "sqlite"
            | "sqlite3"
    )
}

fn search_decoded_path(
    path: &Path,
    searcher: &search::Searcher,
    limit: usize,
    cancel: &AtomicBool,
) -> Option<(Vec<(search::Hit, String)>, bool)> {
    let opened = file::open(path, 20).ok()?;
    let (hits, cancelled) = searcher.search_cancellable(&opened.text, limit, Some(cancel));
    if cancelled {
        return None;
    }
    let truncated = hits.len() >= limit;
    let mut lines = opened.text.lines();
    let mut line_index = 0usize;
    let mut line_text = lines.next().unwrap_or("");
    let mut out = Vec::with_capacity(hits.len());
    for hit in hits {
        while line_index < hit.line {
            line_text = lines.next().unwrap_or("");
            line_index += 1;
        }
        out.push((hit.clone(), clip_preview(line_text, hit.column)));
    }
    Some((out, truncated))
}

fn search_large_path(
    path: &Path,
    query: &zpad_search::SearchQuery,
    options: zpad_search::SearchOptions,
    limit: usize,
    cancel: &AtomicBool,
) -> Option<(Vec<(search::Hit, String)>, bool)> {
    let snapshot = Arc::new(MmapDocument::open(path).ok()?);
    let index = build_large_index(&snapshot).ok()?;
    let outcome = zpad_search::search(&snapshot, query, options, limit, cancel).ok()?;
    if outcome.cancelled {
        return None;
    }
    let mut out = Vec::with_capacity(outcome.hits.len());
    for hit in outcome.hits {
        let line = snapshot.line_of_offset(&index, hit.start)?;
        let line_start = snapshot.line_start(&index, line)?;
        let line_text = snapshot.line_text(&index, line).ok()?;
        let column = usize::try_from(hit.start.saturating_sub(line_start)).unwrap_or(usize::MAX);
        out.push((
            search::Hit {
                start: usize::try_from(hit.start).unwrap_or(usize::MAX),
                end: usize::try_from(hit.end).unwrap_or(usize::MAX),
                line: usize::try_from(line).unwrap_or(usize::MAX),
                column,
            },
            clip_preview(line_text, column),
        ));
    }
    Some((out, outcome.truncated))
}

fn fuzzy_path_score(query: &str, path: &Path) -> Option<i32> {
    let haystack = path.to_string_lossy().to_lowercase();
    let needle = query.to_lowercase();
    if needle.is_empty() {
        return Some(0);
    }
    let mut score = 0i32;
    let mut cursor = 0usize;
    let mut previous: Option<usize> = None;
    for ch in needle.chars() {
        let found = haystack[cursor..].find(ch)? + cursor;
        if let Some(previous) = previous {
            if found == previous + 1 {
                score += 8;
            } else {
                score -= ((found - previous - 1) as i32).min(12);
            }
        }
        let boundary = found == 0
            || matches!(
                haystack[..found].chars().next_back(),
                Some('/' | '\\' | '_' | '-' | '.' | ' ')
            );
        if boundary {
            score += 12;
        }
        previous = Some(found);
        cursor = found + ch.len_utf8();
    }
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if name.starts_with(&needle) {
        score += 40;
    } else if name.contains(&needle) {
        score += 20;
    }
    score -= (haystack.len() / 8) as i32;
    Some(score)
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
    } else if bytes >= 1 << 20 {
        format!("{:.1} MiB", bytes as f64 / (1u64 << 20) as f64)
    } else if bytes >= 1 << 10 {
        format!("{:.1} KiB", bytes as f64 / (1u64 << 10) as f64)
    } else {
        format!("{bytes} B")
    }
}

fn clip_preview(line: &str, column: usize) -> String {
    let line = line.replace('\t', "    ");
    let column = column.min(line.len());
    let mut start = column.saturating_sub(60);
    while start > 0 && !line.is_char_boundary(start) {
        start -= 1;
    }
    let end = (start + 240).min(line.len());
    let mut end = end;
    while end < line.len() && !line.is_char_boundary(end) {
        end += 1;
    }
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(&line[start..end]);
    if end < line.len() {
        out.push('…');
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn search_overlay(
    query: &str,
    history: &[String],
    scope: SearchScope,
    rows: &[SearchListRow],
    selected: usize,
    filter_label: Option<&str>,
    include_filter: &str,
    exclude_filter: &str,
    case: bool,
    word: bool,
    regex: bool,
    hex: bool,
    busy: bool,
    error: &str,
    truncated: bool,
    skipped: usize,
    surface: u32,
    hover: u32,
    border: u32,
    text: u32,
    muted: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut list = div()
        .id("search-results")
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.))
        .p(px(4.));
    if rows.is_empty() {
        list = list.overflow_y_scroll();
    }
    if query.is_empty() && !history.is_empty() {
        list = list.child(
            div()
                .h(px(22.))
                .px(px(8.))
                .flex()
                .items_center()
                .justify_between()
                .text_size(px(10.))
                .text_color(rgba(muted))
                .child("Recent searches")
                .child(
                    div()
                        .id("search-history-clear")
                        .px(px(5.))
                        .rounded(px(3.))
                        .cursor_pointer()
                        .hover(move |style| style.bg(rgba(hover)))
                        .on_click(cx.listener(|this, _, _, cx| this.clear_search_history(cx)))
                        .child("Clear"),
                ),
        );
        for (index, item) in history.iter().cloned().enumerate() {
            let query = item.clone();
            list = list.child(
                div()
                    .id(("search-history-row", index))
                    .h(px(24.))
                    .px(px(18.))
                    .flex()
                    .items_center()
                    .rounded(px(4.))
                    .cursor_pointer()
                    .text_size(px(11.))
                    .text_color(rgba(text))
                    .hover(move |style| style.bg(rgba(hover)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.use_search_history(query.clone(), cx);
                    }))
                    .child(clip_text(&item, 100))
                    .child(div().flex_1())
                    .child(
                        div()
                            .id(("search-history-remove", index))
                            .px(px(4.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .hover(move |style| style.bg(rgba(hover)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.remove_search_history(index, cx);
                            }))
                            .child("×"),
                    ),
            );
        }
    } else if rows.is_empty() {
        let message = if busy {
            "Searching…"
        } else if !error.is_empty() {
            error
        } else if query.is_empty() {
            "Type a query and press Enter"
        } else {
            "No matches"
        };
        list = list.child(
            div()
                .p(px(12.))
                .text_size(px(11.))
                .text_color(rgba(if error.is_empty() { muted } else { accent }))
                .child(message.to_string()),
        );
    }
    if !rows.is_empty() {
        // Only the visible window is built. The old code created one element
        // per row (up to 2001) on every frame while the panel was open.
        let rows = Rc::new(rows.to_vec());
        let view = cx.entity().downgrade();
        let list_rows = uniform_list("search-results-list", rows.len(), {
            let rows = rows.clone();
            let view = view.clone();
            move |range, _window, _cx| {
                let mut items = Vec::with_capacity(range.len());
                for index in range {
                    let Some(row) = rows.get(index).cloned() else {
                        continue;
                    };
                    if row.header {
                        let key = row.key.clone();
                        let only_key = row.key.clone();
                        let toggle_view = view.clone();
                        let only_view = view.clone();
                        items.push(
                            div()
                                .id(("search-header", index))
                                .h(px(24.))
                                .px(px(8.))
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .rounded(px(4.))
                                .cursor_pointer()
                                .text_size(px(10.))
                                .text_color(rgba(muted))
                                .hover(move |style| style.bg(rgba(hover)))
                                .on_click(move |_, _, cx| {
                                    let _ = toggle_view.update(cx, |this, cx| {
                                        this.toggle_search_collapse(key.clone(), cx);
                                    });
                                })
                                .child(if row.collapsed { "▸" } else { "▾" })
                                .child(row.name)
                                .child(format!("· {} matches", row.count))
                                .child(div().flex_1())
                                .child(
                                    div()
                                        .id(("search-only", index))
                                        .px(px(5.))
                                        .rounded(px(3.))
                                        .hover(move |style| style.bg(rgba(hover)))
                                        .on_click(move |_, _, cx| {
                                            let _ = only_view.update(cx, |this, cx| {
                                                cx.stop_propagation();
                                                this.filter_search_file(Some(only_key.clone()), cx);
                                            });
                                        })
                                        .child("Only"),
                                ),
                        );
                        continue;
                    }
                    let active = row.index == selected;
                    let label = format!("{}:{}:{}", row.name, row.line + 1, row.column + 1);
                    let target = row.target.clone();
                    let (start, end, line) = (row.start, row.end, row.line);
                    let reveal_view = view.clone();
                    items.push(
                        div()
                            .id(("search-hit", index))
                            .h(px(24.))
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .pl(px(18.))
                            .pr(px(8.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .text_size(px(11.))
                            .text_color(rgba(if active { text } else { muted }))
                            .when(active, |el| el.bg(rgba(accent)))
                            .hover(move |style| style.bg(rgba(hover)))
                            .on_click(move |_, _window, cx| {
                                let _ = reveal_view.update_in(cx, |this, window, cx| {
                                    this.reveal_search(
                                        target.clone(),
                                        start,
                                        end,
                                        line,
                                        window,
                                        cx,
                                    );
                                });
                            })
                            .child(label)
                            .child(row.preview),
                    );
                }
                items
            }
        })
        .flex_1()
        .min_h(px(0.));
        list = list.child(list_rows);
    }
    let toggle =
        |id: &'static str, label: &'static str, on: bool, cx: &mut Context<ZPad>, which: u8| {
            div()
                .id(id)
                .h(px(22.))
                .px(px(8.))
                .flex()
                .items_center()
                .rounded(px(4.))
                .cursor_pointer()
                .text_size(px(11.))
                .when(on, |el| el.bg(rgba(accent)))
                .when(!on, |el| el.bg(rgba(border)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    match which {
                        0 => this.search_case = !this.search_case,
                        1 => this.search_word = !this.search_word,
                        2 => this.search_regex = !this.search_regex,
                        3 => this.search_scope = SearchScope::CurrentFile,
                        4 => this.search_scope = SearchScope::OpenFiles,
                        5 => this.search_scope = SearchScope::Workspace,
                        7 => this.search_scope = SearchScope::Selection,
                        _ => this.search_hex = !this.search_hex,
                    }
                    this.search_input_changed(cx);
                }))
                .child(label)
        };
    let matches = rows.iter().filter(|row| !row.header).count();
    let files = rows.iter().filter(|row| row.header).count();
    let status = if !error.is_empty() {
        error.to_string()
    } else if busy {
        "Searching…".into()
    } else if matches == 0 {
        String::new()
    } else {
        let mut status = format!("{matches} matches · {files} files");
        if truncated {
            status.push_str(" · truncated");
        }
        if skipped > 0 {
            status.push_str(&format!(" · {skipped} skipped"));
        }
        status
    };
    div()
        .absolute()
        .inset(px(0.))
        .flex()
        .items_center()
        .justify_center()
        .bg(gpui::rgba(0x00000055))
        .child(
            div()
                .w(px(680.))
                .h(px(520.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .p(px(16.))
                .rounded(px(12.))
                .bg(rgba(surface))
                .border(px(1.))
                .border_color(rgba(border))
                .shadow_lg()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(15.)).child(match scope {
                            SearchScope::CurrentFile => "Search Current File",
                            SearchScope::Selection => "Search Selection",
                            SearchScope::OpenFiles => "Search Open Files",
                            SearchScope::Workspace => "Search Workspace",
                        }))
                        .child(
                            div()
                                .id("search-close")
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(px(5.))
                                .cursor_pointer()
                                .text_size(px(11.))
                                .text_color(rgba(muted))
                                .hover(move |style| style.bg(rgba(hover)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.stop_search();
                                    this.search_busy = false;
                                    this.close_search_panel(cx);
                                }))
                                .child("Close"),
                        ),
                )
                .child(
                    div()
                        .h(px(32.))
                        .px(px(10.))
                        .flex()
                        .items_center()
                        .rounded(px(6.))
                        .bg(rgba(border))
                        .text_size(px(12.))
                        .text_color(rgba(if query.is_empty() { muted } else { text }))
                        .child(if query.is_empty() {
                            "Search…".to_string()
                        } else {
                            query.replace('\n', "↵")
                        }),
                )
                .when_some(filter_label, |el, label| {
                    el.child(
                        div()
                            .h(px(22.))
                            .px(px(8.))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .rounded(px(4.))
                            .bg(rgba(border))
                            .text_size(px(10.))
                            .text_color(rgba(muted))
                            .child(format!("File: {label}"))
                            .child(div().flex_1())
                            .child(
                                div()
                                    .id("search-filter-clear")
                                    .px(px(4.))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.filter_search_file(None, cx);
                                    }))
                                    .child("×"),
                            ),
                    )
                })
                .child(
                    div()
                        .flex()
                        .gap(px(4.))
                        .child(toggle(
                            "search-scope-current",
                            "Current",
                            scope == SearchScope::CurrentFile,
                            cx,
                            3,
                        ))
                        .child(toggle(
                            "search-scope-selection",
                            "Selection",
                            scope == SearchScope::Selection,
                            cx,
                            7,
                        ))
                        .child(toggle(
                            "search-scope-open",
                            "Open Files",
                            scope == SearchScope::OpenFiles,
                            cx,
                            4,
                        ))
                        .child(toggle(
                            "search-scope-workspace",
                            "Workspace",
                            scope == SearchScope::Workspace,
                            cx,
                            5,
                        ))
                        .child(div().w(px(6.)))
                        .child(toggle("search-case", "Aa", case, cx, 0))
                        .child(toggle("search-word", "ab", word, cx, 1))
                        .child(toggle("search-regex", ".*", regex, cx, 2))
                        .child(toggle("search-hex", "0x", hex, cx, 6))
                        .when(scope == SearchScope::Workspace && !rows.is_empty(), |el| {
                            el.child(
                                div()
                                    .id("search-collapse-all")
                                    .h(px(22.))
                                    .px(px(6.))
                                    .flex()
                                    .items_center()
                                    .rounded(px(4.))
                                    .cursor_pointer()
                                    .text_size(px(10.))
                                    .text_color(rgba(muted))
                                    .hover(move |style| style.bg(rgba(hover)))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.collapse_all_search_files(cx);
                                    }))
                                    .child("Collapse"),
                            )
                            .child(
                                div()
                                    .id("search-expand-all")
                                    .h(px(22.))
                                    .px(px(6.))
                                    .flex()
                                    .items_center()
                                    .rounded(px(4.))
                                    .cursor_pointer()
                                    .text_size(px(10.))
                                    .text_color(rgba(muted))
                                    .hover(move |style| style.bg(rgba(hover)))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.expand_all_search_files(cx);
                                    }))
                                    .child("Expand"),
                            )
                        })
                        .when(
                            !matches!(scope, SearchScope::OpenFiles | SearchScope::Selection)
                                && !query.is_empty(),
                            |el| {
                                el.child(
                                    div()
                                        .id("search-replace-button")
                                        .h(px(22.))
                                        .px(px(8.))
                                        .flex()
                                        .items_center()
                                        .rounded(px(4.))
                                        .cursor_pointer()
                                        .text_size(px(11.))
                                        .bg(rgba(border))
                                        .hover(move |style| style.bg(rgba(hover)))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.begin_prompt(
                                                PromptKind::SearchReplace,
                                                String::new(),
                                                cx,
                                            );
                                        }))
                                        .child("Replace…"),
                                )
                            },
                        )
                        .when(!rows.is_empty(), |el| {
                            el.child(
                                div()
                                    .id("search-mark-all")
                                    .h(px(22.))
                                    .px(px(8.))
                                    .flex()
                                    .items_center()
                                    .rounded(px(4.))
                                    .cursor_pointer()
                                    .text_size(px(11.))
                                    .bg(rgba(border))
                                    .hover(move |style| style.bg(rgba(hover)))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.mark_search_results(cx);
                                    }))
                                    .child("Mark All"),
                            )
                        })
                        .child(div().flex_1())
                        .when(!status.is_empty(), |el| {
                            el.child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(rgba(muted))
                                    .child(status),
                            )
                        })
                        .when(busy, |el| {
                            el.child(
                                div()
                                    .id("search-cancel")
                                    .h(px(22.))
                                    .px(px(8.))
                                    .flex()
                                    .items_center()
                                    .rounded(px(4.))
                                    .cursor_pointer()
                                    .text_size(px(11.))
                                    .bg(rgba(border))
                                    .hover(move |style| style.bg(rgba(hover)))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_search(cx);
                                    }))
                                    .child("Cancel"),
                            )
                        })
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(rgba(muted))
                                .child("Enter search/open · ↑↓ select · Esc close"),
                        ),
                )
                .when(scope == SearchScope::Workspace, |el| {
                    let chip = |id: &'static str,
                                label: &'static str,
                                value: &str,
                                include: bool,
                                cx: &mut Context<ZPad>| {
                        let clear_id = if include {
                            "search-include-clear"
                        } else {
                            "search-exclude-clear"
                        };
                        let shown = if value.is_empty() {
                            "all".to_string()
                        } else {
                            clip_text(value, 40)
                        };
                        div()
                            .id(id)
                            .h(px(22.))
                            .px(px(7.))
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .rounded(px(4.))
                            .bg(rgba(border))
                            .text_size(px(10.))
                            .text_color(rgba(if value.is_empty() { muted } else { text }))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let current = if include {
                                    this.search_include_filter.clone()
                                } else {
                                    this.search_exclude_filter.clone()
                                };
                                this.begin_prompt(
                                    PromptKind::SearchFilter { include },
                                    current,
                                    cx,
                                );
                            }))
                            .child(format!("{label}: {shown}"))
                            .when(!value.is_empty(), |el| {
                                el.child(
                                    div()
                                        .id(clear_id)
                                        .px(px(3.))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            if include {
                                                this.search_include_filter.clear();
                                            } else {
                                                this.search_exclude_filter.clear();
                                            }
                                            if !this.search_query.is_empty() {
                                                this.run_search(cx);
                                            } else {
                                                cx.notify();
                                            }
                                        }))
                                        .child("×"),
                                )
                            })
                    };
                    el.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .child(chip(
                                "search-include-chip",
                                "Include",
                                include_filter,
                                true,
                                cx,
                            ))
                            .child(chip(
                                "search-exclude-chip",
                                "Exclude",
                                exclude_filter,
                                false,
                                cx,
                            )),
                    )
                })
                .child(list),
        )
}

#[allow(clippy::too_many_arguments)]
fn replace_preview_overlay(
    preview: &ReplacePreview,
    checked: &HashSet<PathBuf>,
    busy: bool,
    surface: u32,
    hover: u32,
    border: u32,
    text: u32,
    muted: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut list = div()
        .id("replace-preview-list")
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.))
        .overflow_y_scroll();
    for (index, file) in preview.files.iter().cloned().enumerate() {
        let on = checked.contains(&file.path);
        let toggle_path = file.path.clone();
        list = list.child(
            div()
                .id(("replace-file", index))
                .min_h(px(34.))
                .px(px(8.))
                .py(px(3.))
                .flex()
                .flex_col()
                .justify_center()
                .rounded(px(4.))
                .cursor_pointer()
                .hover(move |style| style.bg(rgba(hover)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.toggle_replace_file(toggle_path.clone(), cx);
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .text_size(px(11.))
                        .text_color(rgba(text))
                        .child(if on { "☑" } else { "☐" })
                        .child(file.path.display().to_string())
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(rgba(muted))
                                .child(format!("{} matches", file.count)),
                        ),
                )
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(rgba(muted))
                        .child(file.sample),
                ),
        );
    }
    div()
        .id("replace-preview-backdrop")
        .absolute()
        .inset(px(0.))
        .flex()
        .items_center()
        .justify_center()
        .bg(gpui::rgba(0x00000066))
        .child(
            div()
                .id("replace-preview")
                .w(px(720.))
                .h(px(540.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .p(px(16.))
                .rounded(px(12.))
                .bg(rgba(surface))
                .border(px(1.))
                .border_color(rgba(border))
                .shadow_lg()
                .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .child(div().text_size(px(15.)).child("Replace in Workspace"))
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(rgba(muted))
                        .child(format!(
                            "{} matches in {} files · {} skipped",
                            preview.total_matches,
                            preview.files.len(),
                            preview.skipped
                        )),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(rgba(text))
                        .child(format!(
                            "{}  →  {}",
                            clip_text(&preview.query, 70),
                            clip_text(&preview.replacement, 70)
                        )),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .text_size(px(10.))
                        .text_color(rgba(muted))
                        .child(format!(
                            "{} of {} files selected",
                            preview
                                .files
                                .iter()
                                .filter(|file| checked.contains(&file.path))
                                .count(),
                            preview.files.len()
                        ))
                        .child(div().flex_1())
                        .child(
                            div()
                                .id("replace-select-all")
                                .px(px(6.))
                                .rounded(px(3.))
                                .cursor_pointer()
                                .hover(move |style| style.bg(rgba(hover)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_all_replace_files(true, cx);
                                }))
                                .child("Select all"),
                        )
                        .child(
                            div()
                                .id("replace-select-none")
                                .px(px(6.))
                                .rounded(px(3.))
                                .cursor_pointer()
                                .hover(move |style| style.bg(rgba(hover)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_all_replace_files(false, cx);
                                }))
                                .child("Clear"),
                        ),
                )
                .child(list)
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("replace-cancel")
                                .px(px(12.))
                                .py(px(6.))
                                .rounded(px(5.))
                                .text_size(px(11.))
                                .text_color(rgba(muted))
                                .cursor_pointer()
                                .hover(move |style| style.bg(rgba(hover)))
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.cancel_workspace_replace(cx)),
                                )
                                .child("Cancel"),
                        )
                        .child(
                            div()
                                .id("replace-apply")
                                .px(px(12.))
                                .py(px(6.))
                                .rounded(px(5.))
                                .bg(rgba(accent))
                                .text_size(px(11.))
                                .text_color(rgba(0xFFFFFFFF))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !busy {
                                        this.apply_workspace_replace(cx);
                                    }
                                }))
                                .child(if busy {
                                    "Replacing…".to_string()
                                } else {
                                    format!(
                                        "Replace Selected ({})",
                                        preview
                                            .files
                                            .iter()
                                            .filter(|file| checked.contains(&file.path))
                                            .map(|file| file.count)
                                            .sum::<usize>()
                                    )
                                }),
                        ),
                ),
        )
}

fn tools_overlay(
    surface: u32,
    hover: u32,
    border: u32,
    text: u32,
    _muted: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut panel = div()
        .w(px(320.))
        .flex()
        .flex_col()
        .gap(px(2.))
        .p(px(12.))
        .rounded(px(12.))
        .bg(rgba(surface))
        .border(px(1.))
        .border_color(rgba(border))
        .shadow_lg()
        .child(div().text_size(px(14.)).pb(px(4.)).child("Tools"));
    panel = panel
        .child(menu_row(
            "tool-statistics",
            "Document Statistics",
            text,
            hover,
            cx,
            |this, cx| this.open_document_statistics(cx),
        ))
        .child(menu_row(
            "tool-characters",
            "Character Panel",
            text,
            hover,
            cx,
            |this, cx| this.open_character_panel(cx),
        ))
        .child(div().my(px(3.)).h(px(1.)).bg(rgba(border)));
    type ToolSection<'a> = (&'a str, &'a [(&'a str, &'a str, Tool)]);
    let sections: &[ToolSection<'_>] = &[
        (
            "Format",
            &[
                ("tool-json-format", "Format JSON", Tool::FormatJson),
                ("tool-json-minify", "Minify JSON", Tool::MinifyJson),
                ("tool-yaml-format", "Format YAML", Tool::FormatYaml),
                ("tool-toml-format", "Format TOML", Tool::FormatToml),
                ("tool-ini-format", "Format INI", Tool::FormatIni),
                ("tool-xml-format", "Format XML", Tool::FormatXml),
                ("tool-html-format", "Format HTML", Tool::FormatHtml),
                ("tool-html-minify", "Minify HTML", Tool::MinifyHtml),
            ],
        ),
        (
            "Convert",
            &[
                ("tool-yaml-json", "YAML to JSON", Tool::YamlToJson),
                ("tool-toml-json", "TOML to JSON", Tool::TomlToJson),
                ("tool-json-sort", "Sort JSON Keys", Tool::JsonSortKeys),
                ("tool-url-encode", "URL Encode", Tool::UrlEncode),
                ("tool-url-decode", "URL Decode", Tool::UrlDecode),
                ("tool-unicode-escape", "Unicode Escape", Tool::UnicodeEscape),
                (
                    "tool-unicode-unescape",
                    "Unicode Unescape",
                    Tool::UnicodeUnescape,
                ),
                ("tool-timestamp", "Timestamp", Tool::Timestamp),
                ("tool-hex-encode", "Hex Encode", Tool::HexEncode),
                ("tool-hex-decode", "Hex Decode", Tool::HexDecode),
            ],
        ),
        (
            "Text",
            &[
                ("tool-base64-encode", "Base64 Encode", Tool::Base64Encode),
                ("tool-base64-decode", "Base64 Decode", Tool::Base64Decode),
                ("tool-md5-32", "MD5 (32 lower)", Tool::Md5Lower32),
                ("tool-md5-16", "MD5 (16 lower)", Tool::Md5Lower16),
                ("tool-md5-32-upper", "MD5 (32 upper)", Tool::Md5Upper32),
                ("tool-md5-16-upper", "MD5 (16 upper)", Tool::Md5Upper16),
                ("tool-number-lines", "Number Lines", Tool::NumberLines),
            ],
        ),
    ];
    for (title, items) in sections {
        panel = panel.child(
            div()
                .px(px(6.))
                .pt(px(4.))
                .text_size(px(9.))
                .text_color(rgba(_muted))
                .child(title.to_string()),
        );
        for &(id, label, tool) in *items {
            panel = panel.child(menu_row(id, label, text, hover, cx, move |this, cx| {
                this.apply_text_tool(tool, cx);
            }));
        }
    }
    div()
        .id("tools-backdrop")
        .absolute()
        .inset(px(0.))
        .bg(gpui::rgba(0x00000044))
        .on_click(cx.listener(|this, _, _, cx| {
            this.show_tools = false;
            cx.notify();
        }))
        .child(
            panel
                .id("tools-panel")
                .absolute()
                .left(px(300.))
                .top(px(60.))
                .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation())),
        )
}

fn statistics_overlay(
    stats: &DocumentStats,
    surface: u32,
    border: u32,
    text: u32,
    muted: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let row = |label: &str, value: String| {
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .text_size(px(11.))
            .child(div().text_color(rgba(muted)).child(label.to_string()))
            .child(
                div()
                    .text_color(rgba(text))
                    .whitespace_nowrap()
                    .child(value),
            )
    };
    let unknown = "—".to_string();
    div()
        .id("statistics-backdrop")
        .absolute()
        .inset(px(0.))
        .flex()
        .items_center()
        .justify_center()
        .bg(gpui::rgba(0x00000055))
        .on_click(cx.listener(|this, _, _, cx| {
            this.show_statistics = false;
            cx.notify();
        }))
        .child(
            div()
                .id("statistics-panel")
                .w(px(460.))
                .flex()
                .flex_col()
                .gap(px(7.))
                .p(px(18.))
                .rounded(px(12.))
                .bg(rgba(surface))
                .border(px(1.))
                .border_color(rgba(border))
                .shadow_lg()
                .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(16.)).child("Document Statistics"))
                        .child(
                            div()
                                .id("statistics-close")
                                .px(px(7.))
                                .rounded(px(4.))
                                .cursor_pointer()
                                .text_size(px(11.))
                                .text_color(rgba(muted))
                                .hover(move |style| style.bg(rgba(border)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_statistics = false;
                                    cx.notify();
                                }))
                                .child("Close"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(row("Name", stats.name.clone()))
                        .child(row("Path", clip_text(&stats.path, 80)))
                        .child(row("Encoding", stats.encoding.clone()))
                        .child(row("Lines", stats.lines.to_string()))
                        .child(row(
                            "Words",
                            stats
                                .words
                                .map_or(unknown.clone(), |value| value.to_string()),
                        ))
                        .child(row(
                            "Characters",
                            stats
                                .chars
                                .map_or(unknown.clone(), |value| value.to_string()),
                        ))
                        .child(row(
                            "Non-whitespace",
                            stats
                                .non_whitespace
                                .map_or(unknown.clone(), |value| value.to_string()),
                        ))
                        .child(row("Bytes", format_bytes(stats.bytes)))
                        .when_some(stats.selection.clone(), |el, selection| {
                            el.child(
                                div()
                                    .mt(px(4.))
                                    .text_size(px(10.))
                                    .text_color(rgba(accent))
                                    .child(format!("Selection: {selection}")),
                            )
                        }),
                ),
        )
}

const CHARACTER_GROUPS: [(&str, &str); 8] = [
    ("Arrows", "←↑→↓↔↕⇐⇑⇒⇓⇔⇕↩↪"),
    ("Math", "±×÷≠≈≤≥∞∑∏√∫∂∆∇∈∉∩∪⊂⊃"),
    ("Punctuation", "…—–“”‘’«»‹›•·†‡§¶"),
    ("Currency", "€£¥¢₹₽₩₺₴"),
    ("Greek", "αβγδεζηθικλμνξοπρστυφχψω"),
    ("Box drawing", "─│┌┐└┘├┤┬┴┼═║╔╗╚╝"),
    ("Symbols", "©®™°µ☀☁☂☃✓✔✗✘★☆♦♠♣♥"),
    ("CJK punctuation", "，。、；：？！「」『』（）【】《》〈〉…"),
];

fn character_panel_overlay(
    surface: u32,
    hover: u32,
    border: u32,
    text: u32,
    muted: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut panel = div()
        .id("character-panel")
        .w(px(440.))
        .max_h(px(460.))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(7.))
        .p(px(16.))
        .rounded(px(12.))
        .bg(rgba(surface))
        .border(px(1.))
        .border_color(rgba(border))
        .shadow_lg()
        .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(div().text_size(px(16.)).child("Character Panel"))
                .child(
                    div()
                        .flex()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("character-unicode")
                                .px(px(7.))
                                .py(px(3.))
                                .rounded(px(4.))
                                .bg(rgba(border))
                                .cursor_pointer()
                                .text_size(px(10.))
                                .text_color(rgba(text))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.begin_prompt(
                                        PromptKind::InsertCharacter,
                                        String::new(),
                                        cx,
                                    );
                                }))
                                .child("Insert U+…"),
                        )
                        .child(
                            div()
                                .id("character-close")
                                .px(px(7.))
                                .py(px(3.))
                                .rounded(px(4.))
                                .cursor_pointer()
                                .text_size(px(10.))
                                .text_color(rgba(muted))
                                .hover(move |style| style.bg(rgba(hover)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_characters = false;
                                    cx.notify();
                                }))
                                .child("Close"),
                        ),
                ),
        );
    let mut index = 0usize;
    for (group, characters) in CHARACTER_GROUPS {
        panel = panel.child(
            div()
                .text_size(px(10.))
                .text_color(rgba(muted))
                .child(group),
        );
        panel = panel.child(
            div()
                .flex()
                .flex_wrap()
                .gap(px(3.))
                .children(characters.chars().map(|ch| {
                    let id = index;
                    index += 1;
                    div()
                        .id(("character", id))
                        .size(px(28.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.))
                        .bg(rgba(border))
                        .cursor_pointer()
                        .text_size(px(14.))
                        .text_color(rgba(text))
                        .hover(move |style| style.bg(rgba(accent)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.insert_character(ch, cx);
                        }))
                        .child(ch.to_string())
                })),
        );
    }
    div()
        .id("character-backdrop")
        .absolute()
        .inset(px(0.))
        .flex()
        .items_center()
        .justify_center()
        .bg(gpui::rgba(0x00000055))
        .on_click(cx.listener(|this, _, _, cx| {
            this.show_characters = false;
            cx.notify();
        }))
        .child(panel)
}

fn diff_side_button(
    id: &'static str,
    label: &str,
    cx: &mut Context<ZPad>,
    action: impl Fn(&mut ZPad, &mut Window, &mut Context<ZPad>) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .h(px(24.))
        .px(px(8.))
        .flex()
        .items_center()
        .rounded(px(4.))
        .bg(gpui::rgba(0x00000000))
        .border(px(1.))
        .border_color(gpui::rgba(0x88888855))
        .text_size(px(11.))
        .cursor_pointer()
        .on_click(cx.listener(move |this, _, window, cx| action(this, window, cx)))
        .child(label.to_string())
}

#[allow(clippy::too_many_arguments)]
fn diff_toggle_button(
    id: &'static str,
    label: &str,
    active: bool,
    muted: u32,
    accent: u32,
    border: u32,
    cx: &mut Context<ZPad>,
    action: impl Fn(&mut ZPad, &mut Context<ZPad>) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .h(px(22.))
        .px(px(7.))
        .flex()
        .items_center()
        .rounded(px(4.))
        .border(px(1.))
        .border_color(rgba(if active { accent } else { border }))
        .text_size(px(11.))
        .text_color(rgba(if active { accent } else { muted }))
        .cursor_pointer()
        .child(format!("{} {label}", if active { "✓" } else { "·" }))
        .on_click(cx.listener(move |this, _, _window, cx| action(this, cx)))
}

#[allow(clippy::too_many_arguments)]
fn diff_picker_overlay(
    side: u8,
    docs: &[(usize, String)],
    current: Option<usize>,
    surface: u32,
    hover: u32,
    border: u32,
    text: u32,
    muted: u32,
    _accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut panel = div()
        .id("diff-picker")
        .absolute()
        .top(px(40.))
        .right(px(8.))
        .w(px(280.))
        .max_h(px(360.))
        .overflow_y_scroll()
        .p(px(5.))
        .rounded(px(8.))
        .bg(rgba(surface))
        .border(px(1.))
        .border_color(rgba(border))
        .shadow_lg()
        .flex()
        .flex_col()
        .gap(px(1.))
        .child(
            div()
                .px(px(6.))
                .py(px(4.))
                .text_size(px(10.))
                .text_color(rgba(muted))
                .child(if side == 0 {
                    "Compare side A"
                } else {
                    "Compare side B"
                }),
        );
    let prefix = if side == 0 {
        "diff-pick-a"
    } else {
        "diff-pick-b"
    };
    for (index, (doc, name)) in docs.iter().cloned().enumerate() {
        let id = (prefix, index);
        panel = panel.child(
            div()
                .id(id)
                .h(px(24.))
                .px(px(6.))
                .flex()
                .items_center()
                .gap(px(6.))
                .rounded(px(4.))
                .cursor_pointer()
                .text_size(px(11.))
                .text_color(rgba(text))
                .hover(move |style| style.bg(rgba(hover)))
                .child(
                    div()
                        .w(px(12.))
                        .child(if current == Some(doc) { "✓" } else { "" }),
                )
                .child(name)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_diff_side(side, doc, window, cx);
                })),
        );
    }
    panel
}

fn context_menu_overlay(
    menu: ContextMenu,
    surface: u32,
    hover: u32,
    border: u32,
    text: u32,
    _muted: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let dir = if menu.is_dir {
        menu.path.clone()
    } else {
        menu.path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| menu.path.clone())
    };
    let target = menu.path.clone();
    let rename_target = target.clone();
    let delete_target = target.clone();
    let copy_target = target.clone();
    let reveal_target = target.clone();
    let target_dir = dir.clone();
    div()
        .absolute()
        .inset(px(0.))
        .on_mouse_down(
            gpui::MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.context_menu = None;
                cx.notify();
            }),
        )
        .child(
            div()
                .absolute()
                .left(px(menu.x))
                .top(px(menu.y))
                .w(px(190.))
                .flex()
                .flex_col()
                .gap(px(1.))
                .p(px(4.))
                .rounded(px(8.))
                .bg(rgba(surface))
                .border(px(1.))
                .border_color(rgba(border))
                .shadow_lg()
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|_, _, _, cx| cx.stop_propagation()),
                )
                .child(menu_row(
                    "menu-new-file",
                    "New File",
                    text,
                    hover,
                    cx,
                    move |this, cx| {
                        this.begin_prompt(
                            PromptKind::NewFile(target_dir.clone()),
                            String::new(),
                            cx,
                        );
                    },
                ))
                .child(menu_row(
                    "menu-new-folder",
                    "New Folder",
                    text,
                    hover,
                    cx,
                    move |this, cx| {
                        this.begin_prompt(PromptKind::NewFolder(dir.clone()), String::new(), cx);
                    },
                ))
                .child(menu_separator(border))
                .child(menu_row(
                    "menu-copy-path",
                    "Copy Path",
                    text,
                    hover,
                    cx,
                    move |this, cx| {
                        let paths = this.tree_operation_paths(&copy_target);
                        let text = paths
                            .iter()
                            .map(|path| path.display().to_string())
                            .collect::<Vec<_>>()
                            .join("\n");
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        this.status = format!(
                            "Copied {} path{}",
                            paths.len(),
                            if paths.len() == 1 { "" } else { "s" }
                        );
                        this.context_menu = None;
                        cx.notify();
                    },
                ))
                .child(menu_row(
                    "menu-reveal",
                    "Reveal in File Manager",
                    text,
                    hover,
                    cx,
                    move |this, cx| {
                        this.reveal_path(&reveal_target, cx);
                        this.context_menu = None;
                    },
                ))
                .child(menu_separator(border))
                .child(menu_row(
                    "menu-rename",
                    "Rename",
                    text,
                    hover,
                    cx,
                    move |this, cx| {
                        this.begin_inline_rename(rename_target.clone(), cx);
                    },
                ))
                .child(menu_row(
                    "menu-delete",
                    "Move to Trash",
                    text,
                    hover,
                    cx,
                    move |this, cx| {
                        let paths = this.tree_operation_paths(&delete_target);
                        this.delete_paths(paths, cx);
                    },
                )),
        )
}

fn menu_separator(border: u32) -> impl IntoElement {
    div().h(px(1.)).mx(px(4.)).my(px(2.)).bg(rgba(border))
}

#[allow(clippy::too_many_arguments)]
fn command_menu_item(
    prefix: &'static str,
    index: usize,
    command: CommandId,
    shortcut: &str,
    selected: bool,
    text: u32,
    muted: u32,
    hover: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    div()
        .id((prefix, index))
        .h(px(26.))
        .px(px(8.))
        .flex()
        .items_center()
        .gap(px(8.))
        .rounded(px(4.))
        .cursor_pointer()
        .text_size(px(12.))
        .text_color(rgba(text))
        .when(selected, |el| el.bg(rgba(accent)).text_color(rgba(text)))
        .hover(move |style| style.bg(rgba(hover)))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.run_command(command, window, cx);
        }))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .whitespace_nowrap()
                .child(clip_text(command.label(), 48)),
        )
        .child(
            div()
                .text_size(px(10.))
                .text_color(rgba(muted))
                .child(shortcut.to_string()),
        )
}

#[allow(clippy::too_many_arguments)]
fn code_outline_overlay(
    symbols: &[gpui_monaco::providers::DocumentSymbol],
    tab_index: usize,
    surface: u32,
    hover: u32,
    border: u32,
    text: u32,
    muted: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut panel = div()
        .id("code-outline-panel")
        .absolute()
        .top(px(10.))
        .right(px(12.))
        .w(px(280.))
        .max_h(px(420.))
        .overflow_y_scroll()
        .p(px(6.))
        .rounded(px(10.))
        .bg(rgba(surface))
        .border(px(1.))
        .border_color(rgba(border))
        .shadow_lg()
        .flex()
        .flex_col()
        .gap(px(1.))
        .child(
            div()
                .h(px(22.))
                .px(px(6.))
                .flex()
                .items_center()
                .justify_between()
                .text_size(px(10.))
                .text_color(rgba(muted))
                .child("Code outline")
                .child(
                    div()
                        .id("code-outline-close")
                        .px(px(4.))
                        .rounded(px(3.))
                        .cursor_pointer()
                        .hover(move |style| style.bg(rgba(hover)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(tab) = this.tabs.get_mut(tab_index) {
                                tab.show_code_outline = false;
                                tab.code_outline.clear();
                            }
                            cx.notify();
                        }))
                        .child("×"),
                ),
        );
    let flat = gpui_monaco::outline::flatten_symbols(symbols);
    if flat.is_empty() {
        panel = panel.child(
            div()
                .p(px(8.))
                .text_size(px(11.))
                .text_color(rgba(muted))
                .child("No symbols yet"),
        );
    }
    for (index, (depth, _container, symbol)) in flat.into_iter().enumerate() {
        let point = symbol.selection_range.start;
        let glyph = match symbol.kind {
            gpui_monaco::providers::SymbolKind::Class => "C",
            gpui_monaco::providers::SymbolKind::Struct => "S",
            gpui_monaco::providers::SymbolKind::Enum => "E",
            gpui_monaco::providers::SymbolKind::Interface => "I",
            gpui_monaco::providers::SymbolKind::Method => "m",
            gpui_monaco::providers::SymbolKind::Function => "ƒ",
            gpui_monaco::providers::SymbolKind::Module => "M",
            gpui_monaco::providers::SymbolKind::Constant => "k",
            gpui_monaco::providers::SymbolKind::Field
            | gpui_monaco::providers::SymbolKind::Property => "p",
            _ => "·",
        };
        panel = panel.child(
            div()
                .id(("code-outline-row", index))
                .min_h(px(23.))
                .px(px(6.))
                .pl(px(6. + depth as f32 * 10.))
                .flex()
                .items_center()
                .gap(px(5.))
                .rounded(px(4.))
                .cursor_pointer()
                .text_size(px(11.))
                .text_color(rgba(text))
                .hover(move |style| style.bg(rgba(hover)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.reveal_code_symbol(tab_index, point, window, cx);
                }))
                .child(
                    div()
                        .text_size(px(9.))
                        .text_color(rgba(accent))
                        .child(glyph),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(symbol.name.clone()),
                ),
        );
    }
    panel
}

#[allow(clippy::too_many_arguments)]
fn snippet_form_overlay(
    form: &SnippetForm,
    groups: &[String],
    surface: u32,
    border: u32,
    text: u32,
    muted: u32,
    hover: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let name_value = if form.field == SnippetField::Name {
        form.display_text()
    } else {
        form.name.clone()
    };
    let prefix_value = if form.field == SnippetField::Prefix {
        form.display_text()
    } else {
        form.prefix.clone()
    };
    let description_value = if form.field == SnippetField::Description {
        form.display_text()
    } else {
        form.description.clone()
    };
    let body_value = if form.field == SnippetField::Body {
        form.display_text()
    } else {
        form.body.clone()
    };
    let field_row = |id: &'static str,
                     label: &'static str,
                     value: &str,
                     field: SnippetField,
                     active: bool,
                     multiline: bool| {
        let field_value = value.to_string();
        div()
            .id(id)
            .flex()
            .flex_col()
            .gap(px(3.))
            .p(px(7.))
            .rounded(px(6.))
            .border(px(1.))
            .border_color(rgba(if active { accent } else { border }))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_snippet_field(field, cx);
            }))
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(rgba(muted))
                    .child(label),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(rgba(text))
                    .when(multiline, |el| el.min_h(px(120.)).max_h(px(150.)))
                    .when(!multiline, |el| el.h(px(20.)).whitespace_nowrap())
                    .overflow_hidden()
                    .child(if field_value.is_empty() {
                        "…".to_string()
                    } else {
                        field_value
                    }),
            )
    };
    div()
        .id("snippet-form-backdrop")
        .absolute()
        .inset(px(0.))
        .flex()
        .justify_center()
        .bg(gpui::rgba(0x00000066))
        .on_click(cx.listener(|this, _, _, cx| this.close_snippet_form(cx)))
        .child(
            div()
                .id("snippet-form")
                .absolute()
                .top(px(60.))
                .w(px(560.))
                .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .flex()
                .flex_col()
                .gap(px(6.))
                .p(px(12.))
                .rounded(px(12.))
                .bg(rgba(surface))
                .border(px(1.))
                .border_color(rgba(border))
                .shadow_lg()
                .child(div().text_size(px(15.)).child(if form.snippet.is_some() {
                    "Edit snippet"
                } else {
                    "New snippet"
                }))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(4.))
                        .text_size(px(10.))
                        .text_color(rgba(muted))
                        .child("Group:")
                        .children(groups.iter().enumerate().map(|(index, group)| {
                            let selected = form.group == index;
                            div()
                                .id(("snippet-form-group", index))
                                .px(px(7.))
                                .py(px(3.))
                                .rounded(px(4.))
                                .cursor_pointer()
                                .when(selected, |el| el.bg(rgba(accent)))
                                .when(!selected, |el| el.bg(rgba(border)))
                                .text_color(rgba(if selected { 0xffffffff } else { text }))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_snippet_form_group(index, cx);
                                }))
                                .child(group.clone())
                        })),
                )
                .child(field_row(
                    "snippet-name",
                    "Name",
                    &name_value,
                    SnippetField::Name,
                    form.field == SnippetField::Name,
                    false,
                ))
                .child(field_row(
                    "snippet-prefix",
                    "Prefix",
                    &prefix_value,
                    SnippetField::Prefix,
                    form.field == SnippetField::Prefix,
                    false,
                ))
                .child(field_row(
                    "snippet-description",
                    "Description",
                    &description_value,
                    SnippetField::Description,
                    form.field == SnippetField::Description,
                    false,
                ))
                .child(field_row(
                    "snippet-body",
                    "Body (Enter inserts a newline)",
                    &body_value,
                    SnippetField::Body,
                    form.field == SnippetField::Body,
                    true,
                ))
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .items_center()
                        .text_size(px(10.))
                        .text_color(rgba(muted))
                        .child("Tab next field · Enter/Ctrl+Enter save · Esc cancel")
                        .child(
                            div()
                                .flex()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .id("snippet-form-cancel")
                                        .px(px(10.))
                                        .py(px(4.))
                                        .rounded(px(5.))
                                        .bg(rgba(border))
                                        .cursor_pointer()
                                        .hover(move |style| style.bg(rgba(hover)))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.close_snippet_form(cx);
                                        }))
                                        .child("Cancel"),
                                )
                                .child(
                                    div()
                                        .id("snippet-form-save")
                                        .px(px(10.))
                                        .py(px(4.))
                                        .rounded(px(5.))
                                        .bg(rgba(accent))
                                        .text_color(gpui::white())
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.save_snippet_form(cx);
                                        }))
                                        .child("Save"),
                                ),
                        ),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn snippet_group_form_overlay(
    form: &SnippetGroupForm,
    surface: u32,
    border: u32,
    text: u32,
    muted: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let value = form.display_text();
    div()
        .id("snippet-group-form-backdrop")
        .absolute()
        .inset(px(0.))
        .flex()
        .justify_center()
        .bg(gpui::rgba(0x00000066))
        .on_click(cx.listener(|this, _, _, cx| this.close_snippet_group_form(cx)))
        .child(
            div()
                .id("snippet-group-form")
                .absolute()
                .top(px(180.))
                .w(px(380.))
                .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .flex()
                .flex_col()
                .gap(px(8.))
                .p(px(14.))
                .rounded(px(12.))
                .bg(rgba(surface))
                .border(px(1.))
                .border_color(rgba(border))
                .shadow_lg()
                .child(div().text_size(px(14.)).child(if form.original.is_some() {
                    "Rename snippet group"
                } else {
                    "New snippet group"
                }))
                .child(
                    div()
                        .h(px(32.))
                        .px(px(9.))
                        .flex()
                        .items_center()
                        .rounded(px(6.))
                        .bg(rgba(border))
                        .text_size(px(12.))
                        .text_color(rgba(if value.is_empty() { muted } else { text }))
                        .child(if value.is_empty() {
                            "Group name|".to_string()
                        } else {
                            value
                        }),
                )
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .items_center()
                        .text_size(px(10.))
                        .text_color(rgba(muted))
                        .child("Enter save · Esc cancel")
                        .child(
                            div()
                                .flex()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .id("snippet-group-form-cancel")
                                        .px(px(10.))
                                        .py(px(4.))
                                        .rounded(px(5.))
                                        .bg(rgba(border))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.close_snippet_group_form(cx);
                                        }))
                                        .child("Cancel"),
                                )
                                .child(
                                    div()
                                        .id("snippet-group-form-save")
                                        .px(px(10.))
                                        .py(px(4.))
                                        .rounded(px(5.))
                                        .bg(rgba(accent))
                                        .text_color(gpui::white())
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.save_snippet_group_form(cx);
                                        }))
                                        .child("Save"),
                                ),
                        ),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn snippet_overlay(
    results: &[(usize, usize, String, String, String, String, String)],
    groups: &[(String, usize)],
    total: usize,
    group_filter: Option<usize>,
    query: &str,
    selected: usize,
    surface: u32,
    border: u32,
    text: u32,
    muted: u32,
    hover: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut group_list = div()
        .id("snippet-group-list")
        .flex()
        .flex_col()
        .gap(px(1.))
        .w(px(152.))
        .flex_shrink_0()
        .max_h(px(388.))
        .overflow_y_scroll()
        .child(
            div()
                .id("snippet-group-all")
                .h(px(28.))
                .px(px(8.))
                .flex()
                .items_center()
                .justify_between()
                .rounded(px(5.))
                .cursor_pointer()
                .text_size(px(11.))
                .when(group_filter.is_none(), |el| el.bg(rgba(accent)))
                .when(group_filter.is_some(), |el| {
                    el.hover(move |style| style.bg(rgba(hover)))
                })
                .on_click(cx.listener(|this, _, _, cx| this.set_snippet_group_filter(None, cx)))
                .child(
                    div()
                        .text_color(rgba(if group_filter.is_none() {
                            0xffffffff
                        } else {
                            text
                        }))
                        .child("All snippets"),
                )
                .child(
                    div()
                        .text_size(px(9.))
                        .text_color(rgba(muted))
                        .child(total.to_string()),
                ),
        );
    for (index, (name, count)) in groups.iter().enumerate() {
        let selected = group_filter == Some(index);
        group_list =
            group_list.child(
                div()
                    .id(("snippet-group-row", index))
                    .h(px(28.))
                    .px(px(6.))
                    .flex()
                    .items_center()
                    .gap(px(3.))
                    .rounded(px(5.))
                    .cursor_pointer()
                    .text_size(px(11.))
                    .when(selected, |el| el.bg(rgba(accent)))
                    .when(!selected, |el| el.hover(move |style| style.bg(rgba(hover))))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_snippet_group_filter(Some(index), cx)
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_color(rgba(if selected { 0xffffffff } else { text }))
                            .child(name.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(9.))
                            .text_color(rgba(muted))
                            .child(count.to_string()),
                    )
                    .child(
                        div()
                            .id(("snippet-group-edit", index))
                            .px(px(2.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .text_color(rgba(muted))
                            .hover(move |style| style.bg(rgba(hover)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.open_snippet_group_form_rename(index, cx);
                            }))
                            .child("✎"),
                    )
                    .child(
                        div()
                            .id(("snippet-group-delete", index))
                            .px(px(2.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .text_color(rgba(muted))
                            .hover(move |style| style.bg(rgba(hover)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.delete_snippet_group(index, cx);
                            }))
                            .child("×"),
                    ),
            );
    }
    group_list = group_list.child(
        div()
            .id("snippet-group-new")
            .mt(px(4.))
            .h(px(26.))
            .px(px(8.))
            .flex()
            .items_center()
            .rounded(px(5.))
            .border(px(1.))
            .border_color(rgba(border))
            .cursor_pointer()
            .text_size(px(10.))
            .text_color(rgba(muted))
            .hover(move |style| style.bg(rgba(hover)))
            .on_click(cx.listener(|this, _, _, cx| {
                this.open_snippet_group_form_new(cx);
            }))
            .child("＋ New group"),
    );
    let mut list = div()
        .id("snippet-list")
        .flex()
        .flex_col()
        .gap(px(1.))
        .flex_1()
        .min_w(px(0.))
        .max_h(px(388.))
        .overflow_y_scroll();
    if results.is_empty() {
        list = list.child(
            div()
                .p(px(12.))
                .text_size(px(11.))
                .text_color(rgba(muted))
                .child(if group_filter.is_some() {
                    "No snippets in this group"
                } else {
                    "No matching snippets"
                }),
        );
    }
    for (index, (group, snippet_index, group_name, name, prefix, description, body)) in
        results.iter().enumerate()
    {
        let group = *group;
        let snippet_index = *snippet_index;
        let body = body.clone();
        let subtitle = if description.is_empty() {
            prefix.clone()
        } else {
            format!("{prefix} · {description}")
        };
        list = list.child(
            div()
                .id(("snippet-row", index))
                .min_h(px(38.))
                .px(px(9.))
                .flex()
                .items_center()
                .gap(px(10.))
                .rounded(px(5.))
                .cursor_pointer()
                .when(index == selected, |el| el.bg(rgba(accent)))
                .hover(move |style| style.bg(rgba(hover)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.insert_snippet_body(&body, cx);
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(text))
                                .child(name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(9.))
                                .text_color(rgba(muted))
                                .child(subtitle),
                        ),
                )
                .child(
                    div()
                        .id(("snippet-edit", index))
                        .px(px(4.))
                        .rounded(px(3.))
                        .cursor_pointer()
                        .text_size(px(10.))
                        .text_color(rgba(muted))
                        .hover(move |style| style.bg(rgba(hover)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.open_snippet_form_edit(group, snippet_index, cx);
                        }))
                        .child("✎"),
                )
                .child(
                    div()
                        .id(("snippet-delete", index))
                        .px(px(4.))
                        .rounded(px(3.))
                        .cursor_pointer()
                        .text_size(px(10.))
                        .text_color(rgba(muted))
                        .hover(move |style| style.bg(rgba(hover)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.delete_snippet(group, snippet_index, cx);
                        }))
                        .child("×"),
                )
                .child(
                    div()
                        .text_size(px(9.))
                        .text_color(rgba(muted))
                        .child(group_name.clone()),
                ),
        );
    }
    div()
        .id("snippet-backdrop")
        .absolute()
        .inset(px(0.))
        .flex()
        .justify_center()
        .bg(gpui::rgba(0x00000055))
        .on_click(cx.listener(|this, _, _, cx| this.close_snippets(cx)))
        .child(
            div()
                .id("snippet-panel")
                .absolute()
                .top(px(78.))
                .w(px(620.))
                .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .flex()
                .flex_col()
                .gap(px(6.))
                .p(px(8.))
                .rounded(px(12.))
                .bg(rgba(surface))
                .border(px(1.))
                .border_color(rgba(border))
                .shadow_lg()
                .child(
                    div()
                        .h(px(34.))
                        .px(px(10.))
                        .flex()
                        .items_center()
                        .rounded(px(7.))
                        .bg(rgba(border))
                        .text_size(px(13.))
                        .text_color(rgba(if query.is_empty() { muted } else { text }))
                        .child(if query.is_empty() {
                            "Search snippets…".to_string()
                        } else {
                            query.to_string()
                        }),
                )
                .child(div().flex().gap(px(8.)).child(group_list).child(list))
                .child(
                    div()
                        .px(px(6.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(10.))
                        .text_color(rgba(muted))
                        .child("Enter insert · ↑↓ select · Esc close")
                        .child(
                            div()
                                .id("snippet-new")
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(px(4.))
                                .bg(rgba(accent))
                                .text_size(px(10.))
                                .text_color(gpui::white())
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.open_snippet_form_new(cx);
                                }))
                                .child("＋ New"),
                        ),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn quick_open_overlay(
    paths: &[PathBuf],
    workspace: Option<&Path>,
    query: &str,
    selected: usize,
    scanning: bool,
    surface: u32,
    border: u32,
    text: u32,
    muted: u32,
    hover: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut list = div()
        .id("quick-open-list")
        .flex()
        .flex_col()
        .gap(px(1.))
        .flex_1()
        .min_h(px(0.))
        .max_h(px(420.))
        .overflow_y_scroll();
    if paths.is_empty() {
        list = list.child(
            div()
                .p(px(12.))
                .text_size(px(11.))
                .text_color(rgba(muted))
                .child(if scanning {
                    "Scanning workspace…"
                } else {
                    "No matching files"
                }),
        );
    } else {
        for (index, path) in paths.iter().enumerate() {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let relative = workspace
                .and_then(|root| path.strip_prefix(root).ok())
                .unwrap_or(path.as_path());
            let parent = relative
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(|parent| parent.display().to_string())
                .unwrap_or_else(|| "Workspace".into());
            let path = path.clone();
            list = list.child(
                div()
                    .id(("quick-open-row", index))
                    .h(px(34.))
                    .px(px(9.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .rounded(px(5.))
                    .cursor_pointer()
                    .when(index == selected, |el| el.bg(rgba(accent)))
                    .hover(move |style| style.bg(rgba(hover)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.close_quick_open(cx);
                        this.open_path(path.clone(), window, cx);
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(rgba(text))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(name),
                            )
                            .child(
                                div()
                                    .text_size(px(9.))
                                    .text_color(rgba(muted))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(parent),
                            ),
                    )
                    .child(div().text_size(px(9.)).text_color(rgba(muted)).child("↵")),
            );
        }
    }
    div()
        .id("quick-open-backdrop")
        .absolute()
        .inset(px(0.))
        .flex()
        .justify_center()
        .bg(gpui::rgba(0x00000055))
        .on_click(cx.listener(|this, _, _, cx| this.close_quick_open(cx)))
        .child(
            div()
                .id("quick-open")
                .absolute()
                .top(px(78.))
                .w(px(640.))
                .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .flex()
                .flex_col()
                .gap(px(6.))
                .p(px(8.))
                .rounded(px(12.))
                .bg(rgba(surface))
                .border(px(1.))
                .border_color(rgba(border))
                .shadow_lg()
                .child(
                    div()
                        .h(px(34.))
                        .px(px(10.))
                        .flex()
                        .items_center()
                        .rounded(px(7.))
                        .bg(rgba(border))
                        .text_size(px(13.))
                        .text_color(rgba(if query.is_empty() { muted } else { text }))
                        .child(if query.is_empty() {
                            "Type a file name…".to_string()
                        } else {
                            query.to_string()
                        }),
                )
                .child(list)
                .child(
                    div()
                        .px(px(6.))
                        .flex()
                        .justify_between()
                        .text_size(px(10.))
                        .text_color(rgba(muted))
                        .child(format!(
                            "{} file{}{}",
                            paths.len(),
                            if paths.len() == 1 { "" } else { "s" },
                            if scanning { " · scanning…" } else { "" }
                        ))
                        .child("Enter open · ↑↓ select · Esc close"),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn command_palette_overlay(
    commands: &[CommandId],
    settings: &Settings,
    query: &str,
    selected: usize,
    surface: u32,
    border: u32,
    text: u32,
    muted: u32,
    hover: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut list = div()
        .id("command-palette-list")
        .flex()
        .flex_col()
        .gap(px(1.))
        .flex_1()
        .min_h(px(0.))
        .max_h(px(380.))
        .overflow_y_scroll();
    if commands.is_empty() {
        list = list.child(
            div()
                .p(px(12.))
                .text_size(px(11.))
                .text_color(rgba(muted))
                .child("No matching commands"),
        );
    } else {
        for (index, command) in commands.iter().copied().enumerate() {
            let shortcut = command_shortcut_label(settings, command);
            list = list.child(command_menu_item(
                "command-palette-row",
                index,
                command,
                &shortcut,
                index == selected,
                text,
                muted,
                hover,
                accent,
                cx,
            ));
        }
    }
    div()
        .id("command-palette-backdrop")
        .absolute()
        .inset(px(0.))
        .flex()
        .justify_center()
        .bg(gpui::rgba(0x00000055))
        .on_click(cx.listener(|this, _, _, cx| {
            this.show_command_palette = false;
            cx.notify();
        }))
        .child(
            div()
                .id("command-palette")
                .absolute()
                .top(px(78.))
                .w(px(600.))
                .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .flex()
                .flex_col()
                .gap(px(6.))
                .p(px(8.))
                .rounded(px(12.))
                .bg(rgba(surface))
                .border(px(1.))
                .border_color(rgba(border))
                .shadow_lg()
                .child(
                    div()
                        .h(px(34.))
                        .px(px(10.))
                        .flex()
                        .items_center()
                        .rounded(px(7.))
                        .bg(rgba(border))
                        .text_size(px(13.))
                        .text_color(rgba(if query.is_empty() { muted } else { text }))
                        .child(if query.is_empty() {
                            "Type a command…".to_string()
                        } else {
                            query.to_string()
                        }),
                )
                .child(list)
                .child(
                    div()
                        .px(px(6.))
                        .text_size(px(10.))
                        .text_color(rgba(muted))
                        .child("Enter run · ↑↓ select · Esc close"),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn recovery_overlay(
    rows: &[RecoveryRow],
    surface: u32,
    border: u32,
    text: u32,
    muted: u32,
    hover: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut list = div()
        .id("recovery-list")
        .flex()
        .flex_col()
        .gap(px(2.))
        .flex_1()
        .min_h(px(0.))
        .max_h(px(360.))
        .overflow_y_scroll();
    for (index, row) in rows.iter().enumerate() {
        let label = row.label.clone();
        let detail = row.detail.clone();
        let entry = row.entry.clone();
        let discard_id = row.entry.id.clone();
        list = list.child(
            div()
                .id(("recovery-row", index))
                .min_h(px(42.))
                .px(px(8.))
                .py(px(4.))
                .flex()
                .items_center()
                .gap(px(8.))
                .rounded(px(5.))
                .hover(move |style| style.bg(rgba(hover)))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.))
                        .child(div().text_size(px(12.)).text_color(rgba(text)).child(label))
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(rgba(muted))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(clip_text(&detail, 90)),
                        ),
                )
                .child(
                    div()
                        .id(("recovery-open", index))
                        .px(px(8.))
                        .py(px(3.))
                        .rounded(px(4.))
                        .bg(rgba(accent))
                        .text_size(px(10.))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.recover_entry(entry.clone(), window, cx);
                        }))
                        .child("Recover"),
                )
                .child(
                    div()
                        .id(("recovery-discard", index))
                        .px(px(8.))
                        .py(px(3.))
                        .rounded(px(4.))
                        .text_size(px(10.))
                        .text_color(rgba(muted))
                        .cursor_pointer()
                        .hover(move |style| style.bg(rgba(hover)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.discard_recovery(&discard_id, cx);
                        }))
                        .child("Discard"),
                ),
        );
    }
    div()
        .id("recovery-backdrop")
        .absolute()
        .inset(px(0.))
        .flex()
        .items_center()
        .justify_center()
        .bg(gpui::rgba(0x00000055))
        .on_click(cx.listener(|this, _, _, cx| {
            this.show_recovery = false;
            cx.notify();
        }))
        .child(
            div()
                .id("recovery-panel")
                .w(px(620.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .p(px(12.))
                .rounded(px(12.))
                .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .bg(rgba(surface))
                .border(px(1.))
                .border_color(rgba(border))
                .shadow_lg()
                .child(
                    div()
                        .px(px(6.))
                        .text_size(px(15.))
                        .text_color(rgba(text))
                        .child("Recover Unsaved Work"),
                )
                .child(
                    div()
                        .px(px(6.))
                        .text_size(px(10.))
                        .text_color(rgba(muted))
                        .child("Recovery copies were left by a previous session or crash."),
                )
                .child(list)
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("recovery-discard-all")
                                .px(px(10.))
                                .py(px(5.))
                                .rounded(px(5.))
                                .text_size(px(11.))
                                .text_color(rgba(muted))
                                .cursor_pointer()
                                .hover(move |style| style.bg(rgba(hover)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.discard_all_recovery(cx);
                                }))
                                .child("Discard All"),
                        )
                        .child(
                            div()
                                .id("recovery-later")
                                .px(px(10.))
                                .py(px(5.))
                                .rounded(px(5.))
                                .text_size(px(11.))
                                .text_color(rgba(muted))
                                .cursor_pointer()
                                .hover(move |style| style.bg(rgba(hover)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_recovery = false;
                                    cx.notify();
                                }))
                                .child("Later"),
                        )
                        .child(
                            div()
                                .id("recovery-all")
                                .px(px(10.))
                                .py(px(5.))
                                .rounded(px(5.))
                                .bg(rgba(accent))
                                .text_size(px(11.))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.recover_all_drafts(window, cx);
                                }))
                                .child("Recover All"),
                        ),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn recent_overlay(
    files: &[String],
    dirs: &[String],
    surface: u32,
    border: u32,
    text: u32,
    muted: u32,
    hover: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut list = div()
        .id("recent-files-list")
        .flex()
        .flex_col()
        .gap(px(1.))
        .flex_1()
        .min_h(px(0.))
        .max_h(px(360.))
        .overflow_y_scroll();
    if files.is_empty() && dirs.is_empty() {
        list = list.child(
            div()
                .p(px(12.))
                .text_size(px(11.))
                .text_color(rgba(muted))
                .child("No recent files or folders"),
        );
    }
    if !dirs.is_empty() {
        list = list.child(
            div()
                .px(px(8.))
                .pt(px(2.))
                .text_size(px(9.))
                .text_color(rgba(muted))
                .child("Folders"),
        );
        for (index, path) in dirs.iter().cloned().enumerate() {
            let target = PathBuf::from(&path);
            list = list.child(
                div()
                    .id(("recent-dir", index))
                    .min_h(px(32.))
                    .px(px(8.))
                    .py(px(3.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .rounded(px(5.))
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgba(hover)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_recent_dir(target.clone(), window, cx);
                    }))
                    .child("▣")
                    .child(
                        div()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(px(12.))
                            .text_color(rgba(text))
                            .child(clip_text(&path, 90)),
                    ),
            );
        }
    }
    if !files.is_empty() {
        list = list.child(
            div()
                .px(px(8.))
                .pt(px(2.))
                .text_size(px(9.))
                .text_color(rgba(muted))
                .child("Files"),
        );
        for (index, path) in files.iter().cloned().enumerate() {
            let target = PathBuf::from(&path);
            list = list.child(
                div()
                    .id(("recent-file", index))
                    .min_h(px(34.))
                    .px(px(8.))
                    .py(px(4.))
                    .flex()
                    .flex_col()
                    .justify_center()
                    .rounded(px(5.))
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgba(hover)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_recent_path(target.clone(), window, cx);
                    }))
                    .child(
                        div().text_size(px(12.)).text_color(rgba(text)).child(
                            Path::new(&path)
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_else(|| path.clone()),
                        ),
                    )
                    .child(
                        div()
                            .text_size(px(10.))
                            .text_color(rgba(muted))
                            .child(clip_text(&path, 90)),
                    ),
            );
        }
    }
    div()
        .id("recent-backdrop")
        .absolute()
        .inset(px(0.))
        .flex()
        .items_center()
        .justify_center()
        .bg(gpui::rgba(0x00000055))
        .on_click(cx.listener(|this, _, _, cx| {
            this.show_recent = false;
            this.compare_recent = false;
            cx.notify();
        }))
        .child(
            div()
                .id("recent-panel")
                .w(px(560.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .p(px(12.))
                .rounded(px(12.))
                .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .bg(rgba(surface))
                .border(px(1.))
                .border_color(rgba(border))
                .shadow_lg()
                .child(
                    div()
                        .px(px(6.))
                        .text_size(px(15.))
                        .child("Recent Files & Folders"),
                )
                .child(list)
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("recent-clear")
                                .px(px(10.))
                                .py(px(5.))
                                .rounded(px(5.))
                                .text_size(px(11.))
                                .text_color(rgba(muted))
                                .cursor_pointer()
                                .hover(move |style| style.bg(rgba(hover)))
                                .on_click(cx.listener(|this, _, _, cx| this.clear_recent(cx)))
                                .child("Clear"),
                        )
                        .child(
                            div()
                                .id("recent-close")
                                .px(px(10.))
                                .py(px(5.))
                                .rounded(px(5.))
                                .bg(rgba(accent))
                                .text_size(px(11.))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_recent = false;
                                    this.compare_recent = false;
                                    cx.notify();
                                }))
                                .child("Close"),
                        ),
                ),
        )
}

#[allow(clippy::too_many_arguments)]
fn app_menu_overlay(
    settings: &Settings,
    surface: u32,
    border: u32,
    text: u32,
    muted: u32,
    hover: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let groups = [
        (
            "File",
            &[
                CommandId::NewFile,
                CommandId::OpenFile,
                CommandId::OpenFolder,
                CommandId::QuickOpen,
                CommandId::SaveFile,
                CommandId::SaveAs,
                CommandId::SaveSessionAs,
                CommandId::LoadSession,
                CommandId::SaveAll,
                CommandId::RecentFiles,
                CommandId::CloseTab,
                CommandId::CloseAll,
                CommandId::ReopenClosedTab,
                CommandId::DuplicateTab,
                CommandId::ToggleHex,
            ][..],
        ),
        (
            "Search",
            &[
                CommandId::FindOpenFiles,
                CommandId::SearchWorkspace,
                CommandId::SearchReplace,
                CommandId::SearchHistory,
                CommandId::MarkSearchResults,
            ][..],
        ),
        (
            "Edit",
            &[
                CommandId::InsertSnippet,
                CommandId::GoToLine,
                CommandId::InsertSequence,
                CommandId::ToggleBookmark,
                CommandId::NextBookmark,
                CommandId::PrevBookmark,
                CommandId::ClearBookmarks,
                CommandId::CopyMarkedLines,
                CommandId::CutMarkedLines,
                CommandId::DeleteMarkedLines,
                CommandId::InvertMarks,
                CommandId::CycleBookmarkColor,
                CommandId::SortLinesAscending,
                CommandId::SortLinesDescending,
                CommandId::DeleteDuplicateLines,
                CommandId::JoinLines,
                CommandId::TrimTrailingWhitespace,
                CommandId::DeleteLine,
                CommandId::CopyLineUp,
                CommandId::CopyLineDown,
                CommandId::MoveLineUp,
                CommandId::MoveLineDown,
                CommandId::UpperCase,
                CommandId::LowerCase,
                CommandId::TitleCase,
            ][..],
        ),
        (
            "View",
            &[
                CommandId::CommandPalette,
                CommandId::ToggleSidebar,
                CommandId::SplitRight,
                CommandId::SplitDown,
                CommandId::ToggleSplit,
                CommandId::CloseSplit,
                CommandId::ToggleHex,
                CommandId::ToggleFunctionList,
                CommandId::ToggleMinimap,
                CommandId::ToggleIndentGuides,
                CommandId::CompareOpenTabs,
                CommandId::CompareWithFile,
                CommandId::CompareWithRecent,
                CommandId::NavigateBack,
                CommandId::NavigateForward,
                CommandId::Fullscreen,
                CommandId::Settings,
            ][..],
        ),
        (
            "Tools",
            &[CommandId::DocumentStatistics, CommandId::CharacterPanel][..],
        ),
    ];
    let mut panel = div()
        .id("app-menu")
        .absolute()
        .top(px(48.))
        .right(px(10.))
        .w(px(300.))
        .max_h(px(520.))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(1.))
        .p(px(6.))
        .rounded(px(10.))
        .bg(rgba(surface))
        .border(px(1.))
        .border_color(rgba(border))
        .shadow_lg();
    let mut index = 0usize;
    for (group, commands) in groups {
        panel = panel.child(
            div()
                .px(px(8.))
                .pt(px(5.))
                .pb(px(2.))
                .text_size(px(10.))
                .text_color(rgba(muted))
                .child(group),
        );
        for command in commands {
            let shortcut = command_shortcut_label(settings, *command);
            panel = panel.child(command_menu_item(
                "app-menu-row",
                index,
                *command,
                &shortcut,
                false,
                text,
                muted,
                hover,
                accent,
                cx,
            ));
            index += 1;
        }
    }
    div()
        .absolute()
        .inset(px(0.))
        .child(
            div()
                .id("app-menu-backdrop")
                .absolute()
                .inset(px(0.))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.show_app_menu = false;
                    cx.notify();
                })),
        )
        .child(panel)
}

fn menu_row(
    id: &'static str,
    label: &'static str,
    text: u32,
    hover: u32,
    cx: &mut Context<ZPad>,
    action: impl Fn(&mut ZPad, &mut Context<ZPad>) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .h(px(26.))
        .px(px(8.))
        .flex()
        .items_center()
        .rounded(px(4.))
        .cursor_pointer()
        .text_size(px(12.))
        .text_color(rgba(text))
        .hover(move |style| style.bg(rgba(hover)))
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            action(this, cx);
        }))
        .child(label)
}

#[allow(clippy::too_many_arguments)]
fn decision_overlay(
    dialog: &DecisionDialog,
    surface: u32,
    border: u32,
    text: u32,
    muted: u32,
    hover: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut actions = div().flex().justify_end().gap(px(6.));
    for (index, label) in dialog.buttons.iter().enumerate() {
        let primary = index == 0;
        let hover_bg = if primary { accent } else { border };
        actions = actions.child(
            div()
                .id(("decision-button", index))
                .h(px(26.))
                .px(px(12.))
                .flex()
                .items_center()
                .rounded(px(5.))
                .cursor_pointer()
                .text_size(px(11.))
                .when(primary, |el| el.bg(rgba(accent)).text_color(gpui::white()))
                .when(!primary, |el| el.bg(rgba(hover)).text_color(rgba(text)))
                .hover(move |style| style.bg(rgba(hover_bg)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.respond_dialog(index, window, cx);
                }))
                .child(*label),
        );
    }
    div()
        .absolute()
        .inset(px(0.))
        .flex()
        .items_center()
        .justify_center()
        .bg(gpui::rgba(0x00000055))
        .child(
            div()
                .w(px(460.))
                .max_h(px(420.))
                .flex()
                .flex_col()
                .gap(px(12.))
                .p(px(16.))
                .rounded(px(10.))
                .bg(rgba(surface))
                .border(px(1.))
                .border_color(rgba(border))
                .shadow_lg()
                .child(
                    div()
                        .text_size(px(14.))
                        .text_color(rgba(text))
                        .child(dialog.title.clone()),
                )
                .child(
                    div()
                        .id("decision-message")
                        .flex_1()
                        .min_h(px(0.))
                        .overflow_y_scroll()
                        .text_size(px(12.))
                        .text_color(rgba(muted))
                        .child(dialog.message.clone()),
                )
                .child(actions),
        )
}

#[allow(clippy::too_many_arguments)]
fn prompt_overlay(
    prompt: &Prompt,
    replace_history: &[String],
    surface: u32,
    border: u32,
    text: u32,
    muted: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let title = match &prompt.kind {
        PromptKind::NewFile(_) => "New File",
        PromptKind::NewFolder(_) => "New Folder",
        PromptKind::LargeFileViewMb => "Large-file view threshold",
        PromptKind::HugeFileMb => "Qem huge-file threshold",
        PromptKind::GotoLine => "Go to Line",
        PromptKind::SearchReplace => "Replace in Current File / Workspace",
        PromptKind::WorkspaceFilter => "Workspace File Filter",
        PromptKind::SearchFilter { include: true } => "Search Include Filter",
        PromptKind::SearchFilter { include: false } => "Search Exclude Filter",
        PromptKind::InsertCharacter => "Insert Character",
        PromptKind::HexByte { .. } => "Edit byte",
        PromptKind::HexGoto => "Go to hex offset",
        PromptKind::Sequence { stage, .. } => match stage {
            0 => "Column sequence · start",
            1 => "Column sequence · step",
            2 => "Column sequence · base",
            _ => "Column sequence · format",
        },
    };
    let placeholder = match &prompt.kind {
        PromptKind::LargeFileViewMb => format!(
            "Type MB ({}–{})",
            settings::MIN_LARGE_FILE_VIEW_MB,
            settings::MAX_LARGE_FILE_VIEW_MB
        ),
        PromptKind::HugeFileMb => format!(
            "Type MB ({}–{})",
            settings::MIN_HUGE_FILE_MB,
            settings::MAX_HUGE_FILE_MB
        ),
        PromptKind::GotoLine => "Type a line number".to_string(),
        PromptKind::SearchReplace => "Type the replacement".to_string(),
        PromptKind::WorkspaceFilter => "Substring or glob; empty clears".to_string(),
        PromptKind::SearchFilter { .. } => {
            "Glob patterns, e.g. *.rs *.toml (empty = all files)".to_string()
        }
        PromptKind::InsertCharacter => "U+00A9, 0x00A9 or 169".to_string(),
        PromptKind::HexByte { offset, .. } => {
            format!("Hex value at 0x{offset:X} (1–2 digits)")
        }
        PromptKind::HexGoto => "Decimal offset or 0x…".to_string(),
        PromptKind::Sequence { stage, .. } => match stage {
            0 => "Start value (empty = 1)".to_string(),
            1 => "Step (empty = 1)".to_string(),
            2 => "Base: 2, 8, 10 or 16 (empty = 10)".to_string(),
            _ => "pad|prefix|suffix|repeat (empty = 0|||1)".to_string(),
        },
        _ => "Type a name".to_string(),
    };
    let mut panel = div()
        .w(px(420.))
        .flex()
        .flex_col()
        .gap(px(10.))
        .p(px(20.))
        .rounded(px(12.))
        .bg(rgba(surface))
        .border(px(1.))
        .border_color(rgba(border))
        .shadow_lg()
        .child(div().text_size(px(16.)).child(title))
        .child(
            div()
                .h(px(32.))
                .px(px(10.))
                .flex()
                .items_center()
                .rounded(px(6.))
                .bg(rgba(border))
                .text_size(px(13.))
                .text_color(rgba(if prompt.value.is_empty() { muted } else { text }))
                .child(if prompt.value.is_empty() {
                    placeholder
                } else {
                    prompt.value.clone()
                }),
        )
        .child(
            div()
                .text_size(px(11.))
                .text_color(rgba(if prompt.error.is_empty() {
                    muted
                } else {
                    accent
                }))
                .child(if prompt.error.is_empty() {
                    "Enter to confirm · Esc to cancel".to_string()
                } else {
                    prompt.error.clone()
                }),
        );
    if matches!(prompt.kind, PromptKind::SearchReplace) && !replace_history.is_empty() {
        let mut history = div()
            .id("replace-history-list")
            .flex()
            .flex_col()
            .gap(px(1.))
            .max_h(px(180.))
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(px(10.))
                    .text_color(rgba(muted))
                    .child("Recent replacements")
                    .child(
                        div()
                            .id("replace-history-clear")
                            .px(px(4.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| this.clear_replace_history(cx)))
                            .child("Clear"),
                    ),
            );
        for (index, item) in replace_history.iter().take(6).cloned().enumerate() {
            let value = item.clone();
            history = history.child(
                div()
                    .id(("replace-history", index))
                    .h(px(22.))
                    .px(px(6.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .rounded(px(3.))
                    .cursor_pointer()
                    .text_size(px(11.))
                    .text_color(rgba(text))
                    .hover(move |style| style.bg(rgba(border)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_prompt_value(value.clone(), cx);
                    }))
                    .child(clip_text(&item, 60))
                    .child(div().flex_1())
                    .child(
                        div()
                            .id(("replace-history-remove", index))
                            .px(px(4.))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.remove_replace_history(index, cx);
                            }))
                            .child("×"),
                    ),
            );
        }
        panel = panel.child(history);
    }
    panel = panel.child(
        div().flex().justify_end().gap(px(8.)).child(
            div()
                .px(px(14.))
                .py(px(6.))
                .rounded(px(6.))
                .text_size(px(12.))
                .text_color(rgba(muted))
                .child("Esc"),
        ),
    );
    div()
        .absolute()
        .inset(px(0.))
        .flex()
        .items_center()
        .justify_center()
        .bg(gpui::rgba(0x00000055))
        .child(panel)
}

fn line_ending_label(ending: gpui_monaco::text::LineEnding) -> &'static str {
    match ending {
        gpui_monaco::text::LineEnding::Lf => "LF",
        gpui_monaco::text::LineEnding::Crlf => "CRLF",
        gpui_monaco::text::LineEnding::Cr => "CR",
    }
}

#[allow(clippy::too_many_arguments)]
fn language_menu_overlay(
    active: Option<&str>,
    surface: u32,
    hover: u32,
    border: u32,
    text: u32,
    _muted: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut languages = gpui_monaco::language_registry(cx).languages();
    languages.retain(|language| !language.hidden);
    languages.sort_by_key(|a| a.name.to_lowercase());
    let mut list = div()
        .id("language-menu-list")
        .flex()
        .flex_col()
        .gap(px(1.))
        .max_h(px(380.))
        .overflow_y_scroll();
    list = list.child(
        div()
            .id("language-choice-plain")
            .h(px(24.))
            .px(px(6.))
            .flex()
            .items_center()
            .gap(px(6.))
            .rounded(px(4.))
            .cursor_pointer()
            .text_size(px(11.))
            .text_color(rgba(text))
            .hover(move |style| style.bg(rgba(hover)))
            .on_click(cx.listener(|this, _, _, cx| this.set_active_language(None, cx)))
            .child(
                div()
                    .w(px(12.))
                    .text_color(rgba(accent))
                    .child(if active.is_none() { "✓" } else { "" }),
            )
            .child("Plain Text"),
    );
    for (index, language) in languages.iter().enumerate() {
        let checked = active == Some(language.id.as_ref());
        let id = language.id.to_string();
        list = list.child(
            div()
                .id(("language-choice", index))
                .h(px(24.))
                .px(px(6.))
                .flex()
                .items_center()
                .gap(px(6.))
                .rounded(px(4.))
                .cursor_pointer()
                .text_size(px(11.))
                .text_color(rgba(text))
                .hover(move |style| style.bg(rgba(hover)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_active_language(Some(&id), cx);
                }))
                .child(div().w(px(12.)).text_color(rgba(accent)).child(if checked {
                    "✓"
                } else {
                    ""
                }))
                .child(language.name.to_string()),
        );
    }
    div()
        .absolute()
        .inset(px(0.))
        .child(
            div()
                .id("language-backdrop")
                .absolute()
                .inset(px(0.))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.show_language_menu = false;
                    cx.notify();
                })),
        )
        .child(
            div()
                .id("language-menu")
                .absolute()
                .right(px(220.))
                .bottom(px(32.))
                .w(px(260.))
                .p(px(5.))
                .rounded(px(10.))
                .bg(rgba(surface))
                .border(px(1.))
                .border_color(rgba(border))
                .shadow_lg()
                .child(list),
        )
}

#[allow(clippy::too_many_arguments)]
fn eol_menu_overlay(
    active: gpui_monaco::text::LineEnding,
    surface: u32,
    hover: u32,
    border: u32,
    text: u32,
    muted: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut panel = div()
        .id("eol-menu")
        .absolute()
        .right(px(120.))
        .bottom(px(32.))
        .w(px(170.))
        .flex()
        .flex_col()
        .gap(px(1.))
        .p(px(5.))
        .rounded(px(10.))
        .bg(rgba(surface))
        .border(px(1.))
        .border_color(rgba(border))
        .shadow_lg()
        .child(
            div()
                .px(px(6.))
                .py(px(4.))
                .text_size(px(10.))
                .text_color(rgba(muted))
                .child("Line ending"),
        );
    for (index, ending) in [
        gpui_monaco::text::LineEnding::Lf,
        gpui_monaco::text::LineEnding::Crlf,
        gpui_monaco::text::LineEnding::Cr,
    ]
    .into_iter()
    .enumerate()
    {
        let checked = ending == active;
        panel = panel.child(
            div()
                .id(("eol-choice", index))
                .h(px(24.))
                .px(px(6.))
                .flex()
                .items_center()
                .gap(px(6.))
                .rounded(px(4.))
                .cursor_pointer()
                .text_size(px(11.))
                .text_color(rgba(text))
                .hover(move |style| style.bg(rgba(hover)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_active_eol(ending, cx);
                }))
                .child(div().w(px(12.)).text_color(rgba(accent)).child(if checked {
                    "✓"
                } else {
                    ""
                }))
                .child(line_ending_label(ending)),
        );
    }
    div()
        .absolute()
        .inset(px(0.))
        .child(
            div()
                .id("eol-backdrop")
                .absolute()
                .inset(px(0.))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.show_eol_menu = false;
                    cx.notify();
                })),
        )
        .child(panel)
}

#[allow(clippy::too_many_arguments)]
fn encoding_menu_overlay(
    active: Encoding,
    has_path: bool,
    surface: u32,
    hover: u32,
    border: u32,
    text: u32,
    muted: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let row = |id: (&'static str, usize),
               kind: Encoding,
               checked: bool,
               action: fn(&mut ZPad, Encoding, &mut Window, &mut Context<ZPad>)| {
        div()
            .id(id)
            .h(px(24.))
            .px(px(6.))
            .flex()
            .items_center()
            .gap(px(6.))
            .rounded(px(4.))
            .cursor_pointer()
            .text_size(px(11.))
            .text_color(rgba(text))
            .hover(move |style| style.bg(rgba(hover)))
            .child(div().w(px(12.)).text_color(rgba(accent)).child(if checked {
                "✓"
            } else {
                ""
            }))
            .child(kind.label())
            .on_click(cx.listener(move |this, _, window, cx| {
                action(this, kind, window, cx);
            }))
    };
    let mut panel = div()
        .id("encoding-menu")
        .absolute()
        .right(px(12.))
        .bottom(px(32.))
        .w(px(240.))
        .max_h(px(520.))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(1.))
        .p(px(5.))
        .rounded(px(10.))
        .bg(rgba(surface))
        .border(px(1.))
        .border_color(rgba(border))
        .shadow_lg()
        .child(
            div()
                .px(px(6.))
                .py(px(4.))
                .text_size(px(10.))
                .text_color(rgba(muted))
                .child("BOM"),
        )
        .child(
            div()
                .id("encoding-bom-add")
                .h(px(24.))
                .px(px(6.))
                .flex()
                .items_center()
                .rounded(px(4.))
                .cursor_pointer()
                .text_size(px(11.))
                .text_color(rgba(text))
                .hover(move |style| style.bg(rgba(hover)))
                .on_click(cx.listener(|this, _, window, cx| this.change_bom(true, window, cx)))
                .child("Add UTF-8 BOM"),
        )
        .child(
            div()
                .id("encoding-bom-remove")
                .h(px(24.))
                .px(px(6.))
                .flex()
                .items_center()
                .rounded(px(4.))
                .cursor_pointer()
                .text_size(px(11.))
                .text_color(rgba(text))
                .hover(move |style| style.bg(rgba(hover)))
                .on_click(cx.listener(|this, _, window, cx| this.change_bom(false, window, cx)))
                .child("Remove BOM"),
        )
        .child(div().my(px(4.)).h(px(1.)).bg(rgba(border)))
        .child(
            div()
                .px(px(6.))
                .py(px(4.))
                .text_size(px(10.))
                .text_color(rgba(muted))
                .child("Save current file as"),
        );
    for (index, kind) in Encoding::ALL.iter().copied().enumerate() {
        panel = panel.child(row(
            ("encoding-save", index),
            kind,
            kind == active,
            |this, kind, window, cx| this.save_with_encoding(kind, window, cx),
        ));
    }
    if has_path {
        panel = panel
            .child(div().my(px(4.)).h(px(1.)).bg(rgba(border)))
            .child(
                div()
                    .px(px(6.))
                    .py(px(4.))
                    .text_size(px(10.))
                    .text_color(rgba(muted))
                    .child("Reopen file as"),
            );
        for (index, kind) in Encoding::ALL.iter().copied().enumerate() {
            panel = panel.child(row(
                ("encoding-reopen", index),
                kind,
                kind == active,
                |this, kind, window, cx| this.reopen_with_encoding(kind, window, cx),
            ));
        }
    }
    div()
        .absolute()
        .inset(px(0.))
        .child(
            div()
                .id("encoding-backdrop")
                .absolute()
                .inset(px(0.))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.show_encoding_menu = false;
                    cx.notify();
                })),
        )
        .child(panel)
}

#[allow(clippy::too_many_arguments)]
fn hex_control_button(
    id: &'static str,
    label: impl Into<String>,
    active: bool,
    surface: u32,
    hover: u32,
    border: u32,
    text: u32,
    accent: u32,
    selection: u32,
) -> gpui::Stateful<gpui::Div> {
    let label = label.into();
    div()
        .id(id)
        .h(px(20.))
        .px(px(7.))
        .flex()
        .items_center()
        .rounded(px(4.))
        .cursor_pointer()
        .border(px(1.))
        .border_color(rgba(if active { accent } else { border }))
        .bg(rgba(if active { selection } else { surface }))
        .text_size(px(10.))
        .text_color(rgba(text))
        .hover(move |style| style.bg(rgba(hover)))
        .child(label)
}

fn hex_info_row(label: &str, value: String, text: u32, muted: u32) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .text_size(px(10.))
        .child(
            div()
                .w(px(38.))
                .flex_shrink_0()
                .text_color(rgba(muted))
                .child(label.to_string()),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_color(rgba(text))
                .child(value),
        )
}

fn hex_ratio_row(
    label: &str,
    ratio: f64,
    color: u32,
    text: u32,
    muted: u32,
    border: u32,
) -> gpui::Div {
    let width = (ratio.clamp(0.0, 1.0) * 240.0) as f32;
    div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .flex()
                .justify_between()
                .text_size(px(10.))
                .text_color(rgba(text))
                .child(div().text_color(rgba(muted)).child(label.to_string()))
                .child(format!("{:.1}%", ratio * 100.0)),
        )
        .child(
            div()
                .h(px(4.))
                .w_full()
                .rounded(px(2.))
                .bg(rgba(border))
                .child(div().h_full().w(px(width)).rounded(px(2.)).bg(rgba(color))),
        )
}

fn format_float32(value: f32) -> String {
    format_float64(f64::from(value))
}

fn format_float64(value: f64) -> String {
    if !value.is_finite() {
        value.to_string()
    } else if value != 0.0 && (value.abs() >= 1.0e12 || value.abs() < 1.0e-6) {
        format!("{value:.6e}")
    } else {
        format!("{value:.6}")
    }
}

#[allow(clippy::too_many_arguments)]
fn hex_encoding_menu_overlay(
    active: HexDisplayEncoding,
    surface: u32,
    hover: u32,
    border: u32,
    text: u32,
    muted: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut panel = div()
        .id("hex-encoding-menu")
        .absolute()
        .right(px(12.))
        .bottom(px(32.))
        .w(px(230.))
        .flex()
        .flex_col()
        .gap(px(1.))
        .p(px(5.))
        .rounded(px(10.))
        .bg(rgba(surface))
        .border(px(1.))
        .border_color(rgba(border))
        .shadow_lg()
        .child(
            div()
                .px(px(6.))
                .py(px(4.))
                .text_size(px(10.))
                .text_color(rgba(muted))
                .child("ASCII column encoding"),
        );
    for (index, kind) in HexDisplayEncoding::ALL.iter().copied().enumerate() {
        let checked = kind == active;
        panel = panel.child(
            div()
                .id(("hex-encoding-choice", index))
                .h(px(24.))
                .px(px(6.))
                .flex()
                .items_center()
                .gap(px(6.))
                .rounded(px(4.))
                .cursor_pointer()
                .text_size(px(11.))
                .text_color(rgba(text))
                .hover(move |style| style.bg(rgba(hover)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let Some(doc_index) = this.active_tab().map(|tab| tab.doc) else {
                        return;
                    };
                    this.set_hex_display_encoding(doc_index, kind, cx);
                }))
                .child(div().w(px(12.)).text_color(rgba(accent)).child(if checked {
                    "✓"
                } else {
                    ""
                }))
                .child(kind.label()),
        );
    }
    div()
        .absolute()
        .inset(px(0.))
        .child(
            div()
                .id("hex-encoding-backdrop")
                .absolute()
                .inset(px(0.))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.show_hex_encoding_menu = false;
                    cx.notify();
                })),
        )
        .child(panel)
}

/// Stats the watched documents off the UI thread and returns only those
/// whose size or modification time changed.
fn stat_changed_docs(
    docs: Vec<(u64, PathBuf, u64, SystemTime)>,
) -> Vec<(u64, PathBuf, u64, SystemTime)> {
    let mut changed = Vec::new();
    for (doc_id, path, size, modified) in docs {
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let new_size = meta.len();
        let new_modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if new_size != size || new_modified != modified {
            changed.push((doc_id, path, new_size, new_modified));
        }
    }
    changed
}

/// Copies a large view's UTF-8 snapshot to `dest` through the atomic writer.
fn copy_file_atomic(source: &Path, dest: &Path) -> Result<u64, String> {
    let mut input = std::fs::File::open(source).map_err(|err| err.to_string())?;
    let mut total = 0u64;
    atomic::write_atomic_with(dest, 0o644, |out| {
        total = std::io::copy(&mut input, out)?;
        Ok(())
    })
    .map_err(|err| err.to_string())?;
    Ok(total)
}

fn clip_text(text: &str, max_chars: usize) -> String {
    let mut clipped: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        clipped.push('…');
    }
    clipped
}

#[derive(Clone)]
struct MermaidUiStyle {
    code_font: gpui::SharedString,
    font_size: gpui::Pixels,
    background: u32,
    surface: u32,
    surface_hover: u32,
    border: u32,
    text: u32,
    muted: u32,
    accent: u32,
}

fn mermaid_code_block_renderer(
    cache: Rc<RefCell<mermaid::MermaidCache>>,
    requests: Rc<RefCell<Vec<mermaid::MermaidJob>>>,
    seen: Rc<RefCell<HashSet<u64>>>,
    tab_id: u64,
    dark: bool,
    style: MermaidUiStyle,
) -> CodeBlockRenderer {
    let block_count = Rc::new(std::cell::Cell::new(0usize));
    Rc::new(move |language: Option<&str>, source: &str| {
        let language = language?;
        if !language.eq_ignore_ascii_case("mermaid") && !language.eq_ignore_ascii_case("mmd") {
            return None;
        }
        let key = mermaid::cache_key(source, dark, style.background);
        seen.borrow_mut().insert(key);
        let count = block_count.get();
        block_count.set(count + 1);
        if count >= mermaid::MAX_DIAGRAMS_PER_PREVIEW {
            return Some(mermaid_block_element(
                mermaid::MermaidEntry::Error("too many Mermaid diagrams in this preview".into()),
                source,
                &style,
            ));
        }
        let entry = cache.borrow_mut().get(key);
        if entry.is_none() {
            if source.len() > mermaid::MAX_SOURCE_BYTES {
                return Some(mermaid_block_element(
                    mermaid::MermaidEntry::Error(format!(
                        "source is too large ({} bytes, limit {})",
                        source.len(),
                        mermaid::MAX_SOURCE_BYTES
                    )),
                    source,
                    &style,
                ));
            }
            requests.borrow_mut().push(mermaid::MermaidJob {
                key,
                tab_id,
                source: source.to_string(),
                dark,
                background: style.background,
            });
        }
        Some(mermaid_block_element(
            entry.unwrap_or(mermaid::MermaidEntry::Pending),
            source,
            &style,
        ))
    })
}

fn mermaid_block_element(
    entry: mermaid::MermaidEntry,
    source: &str,
    style: &MermaidUiStyle,
) -> gpui::AnyElement {
    match entry {
        mermaid::MermaidEntry::Ready(image) => div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .p(px(8.))
            .rounded(px(6.))
            .border(px(1.))
            .border_color(rgba(style.border))
            .bg(rgba(style.surface))
            .child(gpui::img(image).max_w_full())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(px(10.))
                    .text_color(rgba(style.muted))
                    .child("Mermaid")
                    .child(mermaid_copy_button(source, style)),
            )
            .into_any_element(),
        mermaid::MermaidEntry::Pending => div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(8.))
            .rounded(px(6.))
            .border(px(1.))
            .border_color(rgba(style.border))
            .bg(rgba(style.surface))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(rgba(style.muted))
                    .child("Rendering Mermaid…"),
            )
            .child(mermaid_source_pre(source, style))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .child(mermaid_copy_button(source, style)),
            )
            .into_any_element(),
        mermaid::MermaidEntry::Error(error) => div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(8.))
            .rounded(px(6.))
            .border(px(1.))
            .border_color(rgba(style.accent))
            .bg(rgba(style.surface))
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(rgba(style.accent))
                    .child(format!("Mermaid: {error}")),
            )
            .child(mermaid_source_pre(source, style))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .child(mermaid_copy_button(source, style)),
            )
            .into_any_element(),
    }
}

fn mermaid_source_pre(source: &str, style: &MermaidUiStyle) -> impl IntoElement {
    div()
        .w_full()
        .max_h(px(140.))
        .overflow_hidden()
        .p(px(6.))
        .rounded(px(4.))
        .bg(rgba(style.surface_hover))
        .font_family(style.code_font.clone())
        .text_size(style.font_size)
        .text_color(rgba(style.text))
        .child(clip_text(source, 600))
}

fn mermaid_copy_button(source: &str, style: &MermaidUiStyle) -> impl IntoElement {
    let source = source.to_string();
    let hover = style.surface_hover;
    div()
        .id(("mermaid-copy", mermaid::next_element_id()))
        .px(px(5.))
        .py(px(2.))
        .rounded(px(3.))
        .cursor_pointer()
        .text_size(px(10.))
        .text_color(rgba(style.muted))
        .hover(move |this| this.bg(rgba(hover)))
        .on_click(move |_, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(source.clone()));
        })
        .child("Copy source")
}

#[allow(clippy::too_many_arguments)]
fn font_option_button(
    id: &'static str,
    label: &'static str,
    active: bool,
    border: u32,
    accent: u32,
    text: u32,
    cx: &mut Context<ZPad>,
    action: impl Fn(&mut ZPad, &mut Context<ZPad>) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .h(px(24.))
        .px(px(8.))
        .flex()
        .items_center()
        .rounded(px(5.))
        .text_size(px(11.))
        .text_color(rgba(if active { 0xffffffff } else { text }))
        .bg(rgba(if active { accent } else { border }))
        .cursor_pointer()
        .on_click(cx.listener(move |this, _, _, cx| {
            action(this, cx);
            cx.notify();
        }))
        .child(label)
}

type FontAction = Box<dyn Fn(&mut ZPad, &mut Context<ZPad>)>;

fn font_stepper_row(
    label: &'static str,
    value: String,
    id: &'static str,
    muted: u32,
    cx: &mut Context<ZPad>,
    minus: impl Fn(&mut ZPad, &mut Context<ZPad>) + 'static,
    plus: impl Fn(&mut ZPad, &mut Context<ZPad>) + 'static,
) -> impl IntoElement {
    let step_button = |index: usize, glyph: &'static str, action: FontAction| {
        div()
            .id((id, index))
            .size(px(22.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.))
            .bg(rgba(0x00000000))
            .border(px(1.))
            .border_color(rgba(0x88888855))
            .cursor_pointer()
            .text_size(px(12.))
            .on_click(cx.listener(move |this, _, _, cx| {
                action(this, cx);
                cx.notify();
            }))
            .child(glyph)
    };
    div()
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .text_size(px(12.))
                .text_color(rgba(muted))
                .child(label),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(step_button(0, "−", Box::new(minus)))
                .child(
                    div()
                        .min_w(px(36.))
                        .text_center()
                        .text_size(px(11.))
                        .child(value),
                )
                .child(step_button(1, "+", Box::new(plus))),
        )
}

#[allow(clippy::too_many_arguments)]
fn font_picker_overlay(
    families: &[String],
    current: &str,
    surface: u32,
    hover: u32,
    border: u32,
    text: u32,
    muted: u32,
    accent: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let mut list = div()
        .id("font-picker-list")
        .flex()
        .flex_col()
        .gap(px(1.))
        .max_h(px(460.))
        .overflow_y_scroll()
        .p(px(4.))
        .rounded(px(6.))
        .bg(rgba(surface))
        .border(px(1.))
        .border_color(rgba(border));
    let choices = std::iter::once(None)
        .chain(families.iter().map(Some))
        .enumerate();
    for (index, family) in choices {
        let selected = match family {
            Some(name) => current == name,
            None => current.is_empty(),
        };
        let label = family
            .map(|name| clip_text(name, 48))
            .unwrap_or_else(|| "System Monospace".to_string());
        let value = family.cloned().unwrap_or_default();
        list = list.child(
            div()
                .id(("font-family-choice", index))
                .h(px(24.))
                .px(px(7.))
                .flex()
                .items_center()
                .gap(px(6.))
                .rounded(px(4.))
                .cursor_pointer()
                .text_size(px(11.))
                .text_color(rgba(if selected { text } else { muted }))
                .when(selected, |el| {
                    el.bg(rgba(accent)).text_color(rgba(0xffffffff))
                })
                .hover(move |style| style.bg(rgba(hover)))
                .child(div().w(px(12.)).child(if selected { "✓" } else { "" }))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_font_family(&value, cx);
                })),
        );
    }
    div()
        .id("font-picker-backdrop")
        .absolute()
        .inset(px(0.))
        .flex()
        .items_center()
        .justify_center()
        .bg(gpui::rgba(0x00000066))
        .on_click(cx.listener(|this, _, _, cx| {
            this.show_font_picker = false;
            cx.notify();
        }))
        .child(
            div()
                .id("font-picker-panel")
                .w(px(420.))
                .max_h(px(560.))
                .flex()
                .flex_col()
                .gap(px(10.))
                .p(px(16.))
                .rounded(px(12.))
                .bg(rgba(surface))
                .border(px(1.))
                .border_color(rgba(border))
                .shadow_lg()
                .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                .child(div().text_size(px(16.)).child("Font family"))
                .child(list),
        )
}

/// Parses `[+line] [file[:line[:column]]]`. An existing path always wins over
/// the `:line` shorthand, so a Unix file name containing a colon still opens.
fn parse_cli_args(args: Vec<std::ffi::OsString>) -> (Option<PathBuf>, Option<(u32, u32)>) {
    let Some(first) = args.first() else {
        return (None, None);
    };
    let first = first.to_string_lossy();
    if let Some(line) = first
        .strip_prefix('+')
        .and_then(|line| line.parse::<u32>().ok())
    {
        let path = args.get(1).map(PathBuf::from);
        return (path, Some((line.max(1), 1)));
    }
    let path = PathBuf::from(first.as_ref());
    if path.exists() {
        return (Some(path), None);
    }
    if let Some((path, line, column)) = parse_path_line(&first) {
        return (Some(path), Some((line, column)));
    }
    (Some(path), None)
}

fn parse_path_line(raw: &str) -> Option<(PathBuf, u32, u32)> {
    let (rest, last) = raw.rsplit_once(':')?;
    if last.is_empty() || !last.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let last = last.parse::<u32>().ok()?;
    if let Some((path, line)) = rest.rsplit_once(':')
        && !path.is_empty()
        && !line.is_empty()
        && line.chars().all(|ch| ch.is_ascii_digit())
    {
        let line = line.parse::<u32>().ok()?;
        return Some((PathBuf::from(path), line.max(1), last.max(1)));
    }
    Some((PathBuf::from(rest), last.max(1), 1))
}

fn bookmark_color_hsla(index: u8) -> gpui::Hsla {
    let color = match index % BOOKMARK_COLORS {
        0 => 0x4fc1ff,
        1 => 0xf14c4c,
        2 => 0x89d185,
        3 => 0xe8a33d,
        _ => 0xc586fc,
    };
    gpui::rgb(color).into()
}

fn bookmark_options(index: u8) -> DecorationOptions {
    let color = bookmark_color_hsla(index);
    DecorationOptions {
        gutter_bar: Some(color),
        lines_decoration_text: Some((SharedString::from("●"), color)),
        line_number_color: Some(color),
        is_whole_line: true,
        show_if_collapsed: true,
        ..DecorationOptions::default()
    }
}

fn bookmark_row(model: &Entity<TextModel>, id: DecorationId, cx: &Context<ZPad>) -> Option<usize> {
    let model = model.read(cx);
    let decoration = model.decoration(id)?;
    Some(model.position_at(decoration.range.start).row as usize)
}

fn add_bookmark_rows(
    model: &Entity<TextModel>,
    rows: &[usize],
    color: u8,
    cx: &mut Context<ZPad>,
) -> Result<Vec<DecorationId>, String> {
    let mut rows = rows.to_vec();
    rows.sort_unstable();
    rows.dedup();
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let options = bookmark_options(color);
    let decorations: Vec<(std::ops::Range<usize>, DecorationOptions)> = {
        let model = model.read(cx);
        let line_count = model.line_count();
        if line_count == 0 {
            return Err("The document has no lines".into());
        }
        let total = model.buffer().rope().len();
        rows.iter()
            .map(|row| {
                let row = (*row).min(line_count.saturating_sub(1) as usize) as u32;
                let start = model.offset_at(PointUtf16::new(row, 0));
                let line_end = model.offset_at(PointUtf16::new(row, model.line_len_utf16(row)));
                let end = if line_end > start {
                    line_end
                } else {
                    (start + 1).min(total)
                };
                (start..end, options.clone())
            })
            .collect()
    };
    Ok(model.update(cx, |model, cx| {
        model.delta_decorations(None, &[], decorations, cx)
    }))
}

/// Formats one sequence value. Negative values keep a leading `-` outside the
/// zero padding; base 16 is uppercase like notepad--'s column fill.
fn format_sequence_value(value: i128, base: u32, pad: usize) -> String {
    let digits = match base {
        2 => format!("{:b}", value.unsigned_abs()),
        8 => format!("{:o}", value.unsigned_abs()),
        16 => format!("{:X}", value.unsigned_abs()),
        _ => value.unsigned_abs().to_string(),
    };
    let digits = if digits.len() < pad {
        format!("{digits:0>pad$}")
    } else {
        digits
    };
    if value < 0 {
        format!("-{digits}")
    } else {
        digits
    }
}

/// Parses `pad|prefix|suffix|repeat`; empty fields keep their defaults.
fn parse_sequence_format(value: &str) -> Result<(usize, String, String, usize), String> {
    if value.is_empty() {
        return Ok((0, String::new(), String::new(), 1));
    }
    let fields: Vec<&str> = value.splitn(4, '|').collect();
    if fields.len() < 4 {
        return Err("Use pad|prefix|suffix|repeat, e.g. 3|item-||1".into());
    }
    let pad = if fields[0].is_empty() {
        0
    } else {
        fields[0]
            .parse::<usize>()
            .map_err(|_| "Pad must be a non-negative integer".to_string())?
    };
    if pad > 64 {
        return Err("Pad must be at most 64".into());
    }
    let repeat = if fields[3].is_empty() {
        1
    } else {
        fields[3]
            .parse::<usize>()
            .map_err(|_| "Repeat must be a positive integer".to_string())?
    };
    if !(1..=1000).contains(&repeat) {
        return Err("Repeat must be between 1 and 1000".into());
    }
    Ok((pad, fields[1].to_string(), fields[2].to_string(), repeat))
}

/// Builds the insertion edits for a sequence fill. Kept separate from the
/// command so the row/column mapping and formatting are unit-testable.
type SequenceEdits = Vec<(std::ops::Range<usize>, String)>;

fn sequence_edits(
    model: &TextModel,
    selections: &[Selection],
    config: &SequenceConfig,
) -> Result<(SequenceEdits, usize), String> {
    let targets = sequence_targets(selections);
    if targets.is_empty() {
        return Err("Place the cursor or select the target lines first".into());
    }
    if targets.len() > MAX_SEQUENCE_LINES {
        return Err(format!(
            "Sequence insertion is limited to {MAX_SEQUENCE_LINES} lines"
        ));
    }
    let estimated_bytes = targets
        .len()
        .saturating_mul(config.prefix.len() + config.suffix.len() + config.pad + 32)
        .saturating_mul(config.repeat.max(1));
    if estimated_bytes > 16 << 20 {
        return Err("The generated sequence would exceed 16 MB".into());
    }
    let mut edits = Vec::with_capacity(targets.len());
    let mut value = config.start;
    for &(row, column) in &targets {
        let row = row.min(model.line_count().saturating_sub(1));
        let column = column.min(model.line_len_utf16(row));
        let offset = model.offset_at(PointUtf16::new(row, column));
        let item = format_sequence_value(value, config.base, config.pad);
        let text =
            format!("{}{}{}", config.prefix, item, config.suffix).repeat(config.repeat.max(1));
        edits.push((offset..offset, text));
        value = value.saturating_add(config.step);
    }
    Ok((edits, targets.len()))
}

/// Target `(row, column)` pairs for a sequence insertion. Multiple cursors
/// use their own rows/columns; one range selection covers all its lines.
fn sequence_targets(selections: &[Selection]) -> Vec<(u32, u32)> {
    let mut targets = Vec::new();
    if selections.len() > 1 {
        for selection in selections {
            targets.push((selection.head.row, selection.head.column));
        }
    } else if let Some(selection) = selections.first() {
        let first = selection.anchor.row.min(selection.head.row);
        let last = selection.anchor.row.max(selection.head.row);
        let column = selection.anchor.column.min(selection.head.column);
        for row in first..=last {
            targets.push((row, column));
        }
    }
    targets.sort_unstable();
    targets.dedup();
    targets
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let absolute = |path: &Path| std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if absolute(a) == absolute(b) {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn effective_shortcut_for(settings: &Settings, command: CommandId) -> Option<String> {
    if let Some(value) = settings.shortcuts.get(command.id()) {
        if value.is_empty() {
            None
        } else {
            Some(value.clone())
        }
    } else if command.default_accelerator().is_empty() {
        None
    } else {
        Some(command.default_accelerator().to_string())
    }
}

/// Formats a persisted accelerator for display. Recording stores canonical
/// lowercase keys (`ctrl-alt-r`); the UI should read like the built-in labels.
fn accelerator_label(accelerator: &str) -> String {
    let Ok(parsed) = gpui::Keystroke::parse(accelerator) else {
        return accelerator.to_string();
    };
    let mut parts = Vec::new();
    if parsed.modifiers.platform {
        parts.push("Cmd".to_string());
    }
    if parsed.modifiers.control {
        parts.push("Ctrl".to_string());
    }
    if parsed.modifiers.shift {
        parts.push("Shift".to_string());
    }
    if parsed.modifiers.alt {
        parts.push("Alt".to_string());
    }
    let key = match parsed.key.as_str() {
        "up" => "↑".to_string(),
        "down" => "↓".to_string(),
        "left" => "←".to_string(),
        "right" => "→".to_string(),
        "escape" => "Esc".to_string(),
        "enter" => "Enter".to_string(),
        "backspace" => "Backspace".to_string(),
        "delete" => "Delete".to_string(),
        "space" => "Space".to_string(),
        "tab" => "Tab".to_string(),
        other if other.chars().count() == 1 => other.to_uppercase(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        }
    };
    parts.push(key);
    parts.join("+")
}

fn command_shortcut_label(settings: &Settings, command: CommandId) -> String {
    effective_shortcut_for(settings, command)
        .map(|accelerator| accelerator_label(&accelerator))
        .unwrap_or_default()
}

fn shortcut_setting_label(settings: &Settings, command: CommandId) -> String {
    match settings.shortcuts.get(command.id()) {
        Some(value) if value.is_empty() => "Disabled".into(),
        Some(value) => accelerator_label(value),
        None if command.shortcut().is_empty() => "Unassigned".into(),
        None => command.shortcut().into(),
    }
}

/// Maps an offset through a set of non-overlapping replacements sorted by
/// their old start. Offsets inside a replacement keep their relative
/// position, clamped to the replacement's new length.
fn map_text_offset(offset: usize, edits: &[(std::ops::Range<usize>, usize)]) -> usize {
    let mut delta: isize = 0;
    for (range, new_len) in edits {
        if offset < range.start {
            break;
        }
        let new_start = (range.start as isize + delta).max(0) as usize;
        if offset == range.end {
            return new_start + *new_len;
        }
        if offset < range.end {
            let within = (offset - range.start).min(*new_len);
            return new_start + within;
        }
        delta += *new_len as isize - range.len() as isize;
    }
    (offset as isize + delta).max(0) as usize
}

/// Builds a unified diff from the engine's line changes. Three context
/// lines surround each hunk, and hunks closer than six lines merge.
fn unified_patch(
    old: &str,
    new: &str,
    old_name: &str,
    new_name: &str,
    changes: &[gpui_monaco::LineChange],
) -> String {
    let old_lines: Vec<&str> = old.split('\n').collect();
    let new_lines: Vec<&str> = new.split('\n').collect();
    let mut out = format!("--- a/{old_name}\n+++ b/{new_name}\n");
    if changes.is_empty() {
        return out;
    }
    // Engine line numbers are 1-based; an empty range has end 0 and its
    // start names the line before the insertion/deletion.
    let ranges: Vec<(usize, usize, usize, usize)> = changes
        .iter()
        .map(|change| {
            let o = if change.original_end_line_number == 0 {
                (
                    change.original_start_line_number,
                    change.original_start_line_number,
                )
            } else {
                (
                    change.original_start_line_number.saturating_sub(1),
                    change.original_end_line_number,
                )
            };
            let m = if change.modified_end_line_number == 0 {
                (
                    change.modified_start_line_number,
                    change.modified_start_line_number,
                )
            } else {
                (
                    change.modified_start_line_number.saturating_sub(1),
                    change.modified_end_line_number,
                )
            };
            (o.0, o.1, m.0, m.1)
        })
        .collect();
    let context = 3usize;
    let mut i = 0usize;
    while i < ranges.len() {
        let (first_o_start, _, first_m_start, _) = ranges[i];
        let o_hunk_start = first_o_start.saturating_sub(context);
        let m_hunk_start = first_m_start.saturating_sub(first_o_start - o_hunk_start);
        let mut j = i;
        let mut o_hunk_end = (ranges[i].1 + context).min(old_lines.len());
        while j + 1 < ranges.len() && ranges[j + 1].0 <= o_hunk_end + context {
            j += 1;
            o_hunk_end = (ranges[j].1 + context).min(old_lines.len());
        }
        let (_, last_o_end, _, last_m_end) = ranges[j];
        let m_hunk_end = (last_m_end + o_hunk_end.saturating_sub(last_o_end)).min(new_lines.len());
        let old_count = o_hunk_end.saturating_sub(o_hunk_start);
        let new_count = m_hunk_end.saturating_sub(m_hunk_start);
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            o_hunk_start + 1,
            old_count,
            m_hunk_start + 1,
            new_count
        ));
        let mut o_pos = o_hunk_start;
        let mut m_pos = m_hunk_start;
        for &(o_start, o_end, _m_start, m_end) in &ranges[i..=j] {
            while o_pos < o_start {
                out.push(' ');
                out.push_str(old_lines.get(o_pos).copied().unwrap_or(""));
                out.push('\n');
                o_pos += 1;
                m_pos += 1;
            }
            while o_pos < o_end {
                out.push('-');
                out.push_str(old_lines.get(o_pos).copied().unwrap_or(""));
                out.push('\n');
                o_pos += 1;
            }
            while m_pos < m_end {
                out.push('+');
                out.push_str(new_lines.get(m_pos).copied().unwrap_or(""));
                out.push('\n');
                m_pos += 1;
            }
        }
        while o_pos < o_hunk_end {
            out.push(' ');
            out.push_str(old_lines.get(o_pos).copied().unwrap_or(""));
            out.push('\n');
            o_pos += 1;
        }
        i = j + 1;
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn settings_overlay(
    settings: &Settings,
    query: &str,
    recording: Option<CommandId>,
    surface: u32,
    border: u32,
    muted: u32,
    accent: u32,
    text: u32,
    max_height: f32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let large_file_view_mb = settings.large_file_view_mb;
    let line_numbers_label = match settings.line_numbers.as_str() {
        "relative" => "Relative",
        "off" => "Off",
        _ => "Absolute",
    };
    let whitespace_label = match settings.whitespace.as_str() {
        "none" => "None",
        "all" => "All",
        "trailing" => "Trailing",
        _ => "Selection",
    };
    let query_lower = query.trim().to_lowercase();
    let m = |keywords: &str| settings_matches(&query_lower, keywords);
    let filtering = !query_lower.is_empty();
    let font_family_visible = m("font family typeface monospace");
    let font_size_visible = m("font size text zoom wheel");
    let line_height_visible = m("line height spacing leading");
    let weight_visible = m("font weight bold");
    let ligatures_visible = m("ligatures");
    let font_section = font_family_visible
        || font_size_visible
        || line_height_visible
        || weight_visible
        || ligatures_visible;
    let theme_visible = m("theme color colours dark light appearance");
    let soft_wrap_visible = m("soft wrap wrapping");
    let auto_save_visible = m("auto save autosave idle interval");
    let line_numbers_visible = m("line numbers relative absolute gutter");
    let tab_size_visible = m("tab size width");
    let indent_with_visible = m("indent tabs spaces");
    let indent_detect_visible = m("indent detection detect auto");
    let indent_guides_visible = m("indent guides rainbow");
    let sticky_scroll_visible = m("sticky scroll headers outline");
    let word_completion_visible = m("word autocomplete completion suggest");
    let tab_completion_visible = m("tab completion accept suggestion");
    let multi_cursor_visible = m("ctrl click multi cursor alt");
    let column_selection_visible = m("column selection box rectangular");
    let minimap_visible = m("minimap document map overview");
    let whitespace_visible = m("whitespace trailing render characters");
    let auto_close_visible = m("auto close brackets parentheses quotes");
    let line_ending_visible = m("default line ending eol lf crlf cr");
    let hidden_files_visible = m("show hidden files dotfiles");
    let preview_tabs_visible = m("preview tabs");
    let restore_session_visible = m("restore session");
    let keep_drafts_visible = m("keep unsaved drafts recovery");
    let confirm_close_visible = m("confirm close prompt");
    let behavior_section = line_numbers_visible
        || tab_size_visible
        || indent_with_visible
        || indent_detect_visible
        || indent_guides_visible
        || sticky_scroll_visible
        || word_completion_visible
        || tab_completion_visible
        || multi_cursor_visible
        || column_selection_visible
        || minimap_visible
        || whitespace_visible
        || auto_close_visible
        || line_ending_visible
        || hidden_files_visible
        || preview_tabs_visible
        || restore_session_visible
        || keep_drafts_visible
        || confirm_close_visible;
    let large_file_visible = m("large file threshold size mb read-only mmap view");
    let huge_file_visible = m("qem huge file threshold engine editable");
    let encoding_visible = m("default encoding utf-8 utf8 gbk gb18030 big5 utf-16");
    let shortcut_rows: Vec<bool> = CommandId::ALL
        .iter()
        .map(|command| {
            m(&format!(
                "{} {}",
                command.label(),
                shortcut_setting_label(settings, *command)
            ))
        })
        .collect();
    let shortcuts_visible = shortcut_rows.iter().any(|visible| *visible);
    let no_results = filtering
        && !(font_section
            || theme_visible
            || soft_wrap_visible
            || auto_save_visible
            || behavior_section
            || large_file_visible
            || huge_file_visible
            || encoding_visible
            || shortcuts_visible);
    div()
        .absolute()
        .inset(px(0.))
        .flex()
        .items_center()
        .justify_center()
        .bg(gpui::rgba(0x00000066))
        .child(
            div()
                .id("settings-panel")
                .w(px(440.))
                .max_h(px(max_height))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(12.))
                .p(px(20.))
                .rounded(px(12.))
                .bg(rgba(surface))
                .border(px(1.))
                .border_color(rgba(border))
                .shadow_lg()
                .child(div().text_size(px(16.)).child("Settings"))
                .child(
                    div()
                        .id("settings-search")
                        .h(px(32.))
                        .px(px(9.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .rounded(px(6.))
                        .bg(rgba(border))
                        .text_size(px(12.))
                        .text_color(rgba(if filtering { text } else { muted }))
                        .child(if filtering {
                            format!("{}|", query.trim())
                        } else {
                            "Search settings…".to_string()
                        })
                        .when(filtering, |el| {
                            el.child(
                                div()
                                    .id("settings-search-clear")
                                    .px(px(6.))
                                    .rounded(px(3.))
                                    .cursor_pointer()
                                    .text_color(rgba(muted))
                                    .hover(move |style| style.bg(rgba(surface)))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.clear_settings_query(cx);
                                    }))
                                    .child("×"),
                            )
                        }),
                )
                .when(no_results, |el| {
                    el.child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgba(muted))
                            .child(format!("No settings match “{}”", query.trim())),
                    )
                })
                .child(
                    div()
                        .when(!font_section, |el| el.hidden())
                        .text_size(px(12.))
                        .text_color(rgba(muted))
                        .child("Editor font"),
                )
                .child(
                    div()
                                                .flex()
                        .when(!font_family_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Font family"),
                        )
                        .child(
                            div()
                                .id("font-family-button")
                                .h(px(24.))
                                .px(px(8.))
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .rounded(px(5.))
                                .bg(rgba(border))
                                .text_size(px(11.))
                                .text_color(rgba(text))
                                .cursor_pointer()
                                .hover(move |style| style.bg(rgba(surface)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.ensure_font_families(cx);
                                    this.show_font_picker = true;
                                    cx.notify();
                                }))
                                .child(clip_text(
                                    if settings.font_family.is_empty() {
                                        "System Monospace"
                                    } else {
                                        &settings.font_family
                                    },
                                    30,
                                ))
                                .child("▾"),
                        ),
                )
                .child(
                    div()
                        .when(!font_size_visible, |el| el.hidden())
                        .child(font_stepper_row(
                            "Font size",
                            format!("{:.0}", settings.font_size),
                            "font-size",
                            muted,
                            cx,
                            |this, cx| this.change_font_size(-1.0, cx),
                            |this, cx| this.change_font_size(1.0, cx),
                        )),
                )
                .child(
                    div()
                        .when(!line_height_visible, |el| el.hidden())
                        .child(font_stepper_row(
                            "Line height",
                            format!("{:.1}", settings.line_height),
                            "line-height",
                            muted,
                            cx,
                            |this, cx| this.change_line_height(-0.1, cx),
                            |this, cx| this.change_line_height(0.1, cx),
                        )),
                )
                .child(
                    div()
                                                .flex()
                        .when(!weight_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Font weight"),
                        )
                        .child(font_option_button(
                            "font-weight",
                            font_weight_label(&settings.font_weight),
                            false,
                            border,
                            accent,
                            text,
                            cx,
                            |this, cx| this.cycle_font_weight(cx),
                        )),
                )
                .child(
                    div()
                                                .flex()
                        .when(!ligatures_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Ligatures"),
                        )
                        .child(font_option_button(
                            "font-ligatures",
                            if settings.font_ligatures { "On" } else { "Off" },
                            settings.font_ligatures,
                            border,
                            accent,
                            text,
                            cx,
                            |this, cx| this.toggle_font_ligatures(cx),
                        )),
                )
                .child(div().when(filtering, |el| el.hidden()).h(px(1.)).bg(rgba(border)))
                .child(
                    div()
                                                .flex()
                        .when(!theme_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Theme"),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgba(text))
                                .child(zpad_theme::resolve(&settings.theme, true).name.clone()),
                        ),
                )
                .child(
                    div().when(!theme_visible, |el| el.hidden()).child(theme_picker(
                        settings, surface, border, muted, accent, text, cx,
                    )),
                )
                .child(
                    div()
                                                .flex()
                        .when(!soft_wrap_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Soft wrap"),
                        )
                        .child(settings_choice(
                            if settings.soft_wrap { "On" } else { "Off" },
                            settings.soft_wrap,
                            accent,
                            border,
                            cx,
                            |this, cx| this.toggle_soft_wrap(cx),
                        )),
                )
                .child(
                    div()
                                                .flex()
                        .when(!auto_save_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Auto save"),
                        )
                        .child(settings_choice(
                            if settings.auto_save { "On" } else { "Off" },
                            settings.auto_save,
                            accent,
                            border,
                            cx,
                            |this, cx| this.toggle_auto_save(cx),
                        )),
                )
                .child(
                    div()
                        .when(!auto_save_visible, |el| el.hidden())
                        .text_size(px(10.))
                        .text_color(rgba(muted))
                        .child("Saves after 1.2 s idle. Read-only, large and untitled files are skipped."),
                )
                .child(div().when(filtering, |el| el.hidden()).h(px(1.)).bg(rgba(border)))
                .child(
                    div()
                        .when(!behavior_section, |el| el.hidden())
                        .text_size(px(12.))
                        .text_color(rgba(muted))
                        .child("Editor behavior"),
                )
                .child(
                    div()
                                                .flex()
                        .when(!line_numbers_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Line numbers"),
                        )
                        .child(settings_choice(
                            line_numbers_label,
                            true,
                            accent,
                            border,
                            cx,
                            |this, cx| this.cycle_line_numbers(cx),
                        )),
                )
                .child(
                    div()
                                                .flex()
                        .when(!tab_size_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Tab size"),
                        )
                        .child(settings_choice(
                            match settings.tab_size {
                                2 => "2",
                                8 => "8",
                                _ => "4",
                            },
                            true,
                            accent,
                            border,
                            cx,
                            |this, cx| this.cycle_tab_size(cx),
                        )),
                )
                .child(
                    div()
                                                .flex()
                        .when(!indent_with_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Indent with"),
                        )
                        .child(settings_choice(
                            if settings.use_tabs { "Tabs" } else { "Spaces" },
                            settings.use_tabs,
                            accent,
                            border,
                            cx,
                            |this, cx| {
                                this.settings.use_tabs = !this.settings.use_tabs;
                                this.editor_preferences_changed(cx);
                            },
                        )),
                )
                .child(
                    div()
                                                .flex()
                        .when(!indent_detect_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Indent detection"),
                        )
                        .child(settings_choice(
                            if settings.indent_detect { "On" } else { "Off" },
                            settings.indent_detect,
                            accent,
                            border,
                            cx,
                            |this, cx| {
                                this.settings.indent_detect = !this.settings.indent_detect;
                                this.editor_preferences_changed(cx);
                            },
                        )),
                )
                .child(
                    div()
                                                .flex()
                        .when(!indent_guides_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Indent guides"),
                        )
                        .child(settings_choice(
                            if settings.show_guides { "On" } else { "Off" },
                            settings.show_guides,
                            accent,
                            border,
                            cx,
                            |this, cx| {
                                this.settings.show_guides = !this.settings.show_guides;
                                this.editor_preferences_changed(cx);
                            },
                        )),
                )
                .child(
                    div()
                        .flex()
                        .when(!sticky_scroll_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Sticky scroll"),
                        )
                        .child(settings_choice(
                            if settings.sticky_scroll { "On" } else { "Off" },
                            settings.sticky_scroll,
                            accent,
                            border,
                            cx,
                            |this, cx| this.toggle_sticky_scroll(cx),
                        )),
                )
                .child(
                    div()
                        .flex()
                        .when(!word_completion_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Word autocomplete"),
                        )
                        .child(settings_choice(
                            if settings.word_completion { "On" } else { "Off" },
                            settings.word_completion,
                            accent,
                            border,
                            cx,
                            |this, cx| {
                                this.settings.word_completion = !this.settings.word_completion;
                                this.editor_preferences_changed(cx);
                            },
                        )),
                )
                .child(
                    div()
                        .flex()
                        .when(!tab_completion_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Tab completion"),
                        )
                        .child(settings_choice(
                            if settings.tab_completion { "On" } else { "Off" },
                            settings.tab_completion,
                            accent,
                            border,
                            cx,
                            |this, cx| {
                                this.settings.tab_completion = !this.settings.tab_completion;
                                this.editor_preferences_changed(cx);
                            },
                        )),
                )
                .child(
                    div()
                        .flex()
                        .when(!multi_cursor_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Ctrl/Cmd-click multi-cursor"),
                        )
                        .child(settings_choice(
                            if settings.ctrl_click_multi_cursor {
                                "On"
                            } else {
                                "Alt-click"
                            },
                            settings.ctrl_click_multi_cursor,
                            accent,
                            border,
                            cx,
                            |this, cx| {
                                this.settings.ctrl_click_multi_cursor =
                                    !this.settings.ctrl_click_multi_cursor;
                                this.editor_preferences_changed(cx);
                            },
                        )),
                )
                .child(
                    div()
                        .flex()
                        .when(!column_selection_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Column selection mode"),
                        )
                        .child(settings_choice(
                            if settings.column_selection { "On" } else { "Off" },
                            settings.column_selection,
                            accent,
                            border,
                            cx,
                            |this, cx| {
                                this.settings.column_selection = !this.settings.column_selection;
                                this.editor_preferences_changed(cx);
                            },
                        )),
                )
                .child(
                    div()
                        .flex()
                        .when(!minimap_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Minimap"),
                        )
                        .child(settings_choice(
                            if settings.show_minimap { "On" } else { "Off" },
                            settings.show_minimap,
                            accent,
                            border,
                            cx,
                            |this, cx| {
                                this.settings.show_minimap = !this.settings.show_minimap;
                                this.editor_preferences_changed(cx);
                            },
                        )),
                )
                .child(
                    div()
                                                .flex()
                        .when(!whitespace_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Whitespace"),
                        )
                        .child(settings_choice(
                            whitespace_label,
                            settings.whitespace != "selection",
                            accent,
                            border,
                            cx,
                            |this, cx| this.cycle_whitespace(cx),
                        )),
                )
                .child(
                    div()
                                                .flex()
                        .when(!auto_close_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Auto close brackets"),
                        )
                        .child(settings_choice(
                            if settings.auto_close { "On" } else { "Off" },
                            settings.auto_close,
                            accent,
                            border,
                            cx,
                            |this, cx| {
                                this.settings.auto_close = !this.settings.auto_close;
                                this.editor_preferences_changed(cx);
                            },
                        )),
                )
                .child(
                    div()
                                                .flex()
                        .when(!line_ending_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Default line ending"),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(4.))
                                .child(settings_choice(
                                    "LF",
                                    settings.default_line_ending != "\r\n",
                                    accent,
                                    border,
                                    cx,
                                    |this, cx| this.set_default_line_ending("\n", cx),
                                ))
                                .child(settings_choice(
                                    "CRLF",
                                    settings.default_line_ending == "\r\n",
                                    accent,
                                    border,
                                    cx,
                                    |this, cx| this.set_default_line_ending("\r\n", cx),
                                ))
                                .child(settings_choice(
                                    "CR",
                                    settings.default_line_ending == "\r",
                                    accent,
                                    border,
                                    cx,
                                    |this, cx| this.set_default_line_ending("\r", cx),
                                )),
                        ),
                )
                .child(
                    div()
                                                .flex()
                        .when(!hidden_files_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Show hidden files"),
                        )
                        .child(settings_choice(
                            if settings.show_hidden { "On" } else { "Off" },
                            settings.show_hidden,
                            accent,
                            border,
                            cx,
                            |this, cx| this.set_show_hidden(!this.settings.show_hidden, cx),
                        )),
                )
                .child(
                    div()
                                                .flex()
                        .when(!preview_tabs_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Preview tabs"),
                        )
                        .child(settings_choice(
                            if settings.preview_tabs { "On" } else { "Off" },
                            settings.preview_tabs,
                            accent,
                            border,
                            cx,
                            |this, cx| {
                                this.settings.preview_tabs = !this.settings.preview_tabs;
                                this.persist.settings(&this.settings);
                                cx.notify();
                            },
                        )),
                )
                .child(
                    div()
                                                .flex()
                        .when(!restore_session_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Restore session"),
                        )
                        .child(settings_choice(
                            if settings.restore_session { "On" } else { "Off" },
                            settings.restore_session,
                            accent,
                            border,
                            cx,
                            |this, cx| {
                                this.settings.restore_session = !this.settings.restore_session;
                                this.persist.settings(&this.settings);
                                cx.notify();
                            },
                        )),
                )
                .child(
                    div()
                                                .flex()
                        .when(!keep_drafts_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Keep unsaved drafts"),
                        )
                        .child(settings_choice(
                            if settings.keep_unsaved { "On" } else { "Off" },
                            settings.keep_unsaved,
                            accent,
                            border,
                            cx,
                            |this, cx| {
                                this.settings.keep_unsaved = !this.settings.keep_unsaved;
                                this.persist.settings(&this.settings);
                                cx.notify();
                            },
                        )),
                )
                .child(
                    div()
                                                .flex()
                        .when(!confirm_close_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Confirm on close"),
                        )
                        .child(settings_choice(
                            if settings.confirm_close { "On" } else { "Off" },
                            settings.confirm_close,
                            accent,
                            border,
                            cx,
                            |this, cx| {
                                this.settings.confirm_close = !this.settings.confirm_close;
                                this.persist.settings(&this.settings);
                                cx.notify();
                            },
                        )),
                )
                .child(div().when(filtering, |el| el.hidden()).h(px(1.)).bg(rgba(border)))
                .child(
                    div()
                                                .flex()
                        .when(!large_file_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Large-file view threshold"),
                        )
                        .child(
                            div()
                                .id("large-file-view-button")
                                .h(px(24.))
                                .px(px(8.))
                                .flex()
                                .items_center()
                                .rounded(px(5.))
                                .bg(rgba(border))
                                .text_size(px(11.))
                                .text_color(rgba(text))
                                .cursor_pointer()
                                .hover(move |style| style.bg(rgba(surface)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.begin_prompt(
                                        PromptKind::LargeFileViewMb,
                                        String::new(),
                                        cx,
                                    );
                                }))
                                .child(format!("{large_file_view_mb} MB")),
                        ),
                )
                .child(
                    div()
                        .when(!large_file_visible, |el| el.hidden())
                        .text_size(px(10.))
                        .text_color(rgba(muted))
                        .child(format!(
                            "Files at or above this size open read-only in the mmap view ({}–{} MB). Applies to newly opened files.",
                            settings::MIN_LARGE_FILE_VIEW_MB,
                            settings::MAX_LARGE_FILE_VIEW_MB
                        )),
                )
                .child(
                    div()
                        .when(!huge_file_visible, |el| el.hidden())
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(rgba(muted))
                                .child("Qem huge-file threshold"),
                        )
                        .child(
                            div()
                                .id("huge-file-button")
                                .h(px(24.))
                                .px(px(8.))
                                .flex()
                                .items_center()
                                .rounded(px(5.))
                                .bg(rgba(border))
                                .text_size(px(11.))
                                .text_color(rgba(text))
                                .cursor_pointer()
                                .hover(move |style| style.bg(rgba(surface)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.begin_prompt(PromptKind::HugeFileMb, String::new(), cx);
                                }))
                                .child(format!("{} MB", settings.huge_file_mb)),
                        ),
                )
                .child(
                    div()
                        .when(!huge_file_visible, |el| el.hidden())
                        .text_size(px(10.))
                        .text_color(rgba(muted))
                        .child(format!(
                            "Files at or above this size use Qem's editable huge-file engine ({}–{} MB). Falls back to the mmap read-only view when Qem cannot open the file.",
                            settings::MIN_HUGE_FILE_MB,
                            settings::MAX_HUGE_FILE_MB
                        )),
                )
                .child(
                    div()
                        .when(!encoding_visible, |el| el.hidden())
                        .text_size(px(12.))
                        .text_color(rgba(muted))
                        .child("Default encoding for new files"),
                )
                .child(
                    div().when(!encoding_visible, |el| el.hidden()).child(
                        default_encoding_picker(settings, border, accent, text, cx),
                    ),
                )
                .child(div().when(filtering, |el| el.hidden()).h(px(1.)).bg(rgba(border)))
                .child(
                    div()
                        .when(!shortcuts_visible, |el| el.hidden())
                        .text_size(px(12.))
                        .text_color(rgba(muted))
                        .child("Keyboard shortcuts"),
                )
                .child(
                    div()
                        .when(!shortcuts_visible, |el| el.hidden())
                        .text_size(px(10.))
                        .text_color(rgba(muted))
                        .child("Set, then press Ctrl/Alt/Cmd + key. Backspace disables; Esc cancels."),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .children(CommandId::ALL.iter().copied().enumerate().map(|(command_index, command)| {
                            let label = clip_text(command.label(), 32);
                            let shortcut = shortcut_setting_label(settings, command);
                            let recording_here = recording == Some(command);
                            div()
                                .id(("shortcut-row", command_index))
                                                                .min_h(px(26.))
                                .flex()
                                .when(!shortcut_rows[command_index], |el| el.hidden())
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_size(px(11.))
                                        .text_color(rgba(text))
                                        .child(label),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.))
                                        .text_color(rgba(muted))
                                        .child(if recording_here {
                                            "Press keys…".to_string()
                                        } else {
                                            shortcut
                                        }),
                                )
                                .child(
                                    div()
                                        .id(("shortcut-set", command_index))
                                        .px(px(6.))
                                        .py(px(2.))
                                        .rounded(px(4.))
                                        .cursor_pointer()
                                        .text_size(px(10.))
                                        .bg(rgba(border))
                                        .hover(move |style| style.bg(rgba(surface)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.recording_shortcut = Some(command);
                                            this.status = format!(
                                                "Press a shortcut for {}",
                                                command.label()
                                            );
                                            cx.notify();
                                        }))
                                        .child("Set"),
                                )
                                .child(
                                    div()
                                        .id(("shortcut-reset", command_index))
                                        .px(px(6.))
                                        .py(px(2.))
                                        .rounded(px(4.))
                                        .cursor_pointer()
                                        .text_size(px(10.))
                                        .text_color(rgba(muted))
                                        .hover(move |style| style.bg(rgba(surface)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.reset_shortcut(command, cx)
                                        }))
                                        .child("Reset"),
                                )
                        })),
                )
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .child(
                            div()
                                .id("settings-reset-all")
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(6.))
                                .text_size(px(11.))
                                .text_color(rgba(accent))
                                .cursor_pointer()
                                .hover(move |style| style.bg(rgba(border)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.reset_all_settings(cx);
                                }))
                                .child("Reset defaults"),
                        )
                        .child(
                            div()
                                .id("settings-done")
                                .px(px(14.))
                                .py(px(6.))
                                .rounded(px(6.))
                                .bg(rgba(accent))
                                .text_size(px(12.))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _window, cx| {
                                    this.show_settings = false;
                                    cx.notify();
                                }))
                                .child("Done"),
                        ),
                ),
        )
}

fn settings_matches(query: &str, keywords: &str) -> bool {
    query.is_empty() || keywords.to_lowercase().contains(query)
}

fn default_encoding_picker(
    settings: &Settings,
    border: u32,
    accent: u32,
    text: u32,
    cx: &mut Context<ZPad>,
) -> impl IntoElement {
    let current = Encoding::parse(&settings.default_encoding);
    let mut picker = div().flex().flex_wrap().gap(px(4.));
    for (index, kind) in Encoding::ALL.iter().copied().enumerate() {
        let selected = kind == current;
        picker = picker.child(
            div()
                .id(("default-encoding", index))
                .h(px(22.))
                .px(px(7.))
                .flex()
                .items_center()
                .rounded(px(4.))
                .cursor_pointer()
                .text_size(px(11.))
                .when(selected, |el| {
                    el.bg(rgba(accent)).text_color(rgba(0xffffffff))
                })
                .when(!selected, |el| el.bg(rgba(border)).text_color(rgba(text)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings.default_encoding = kind.id().to_string();
                    this.persist.settings(&this.settings);
                    this.status = format!("Default encoding: {}", kind.label());
                    cx.notify();
                }))
                .child(kind.label()),
        );
    }
    picker
}

fn settings_choice(
    label: &'static str,
    active: bool,
    accent: u32,
    border: u32,
    cx: &mut Context<ZPad>,
    action: impl Fn(&mut ZPad, &mut Context<ZPad>) + 'static,
) -> impl IntoElement {
    div()
        .id(label)
        .px(px(10.))
        .py(px(4.))
        .rounded(px(5.))
        .text_size(px(11.))
        .cursor_pointer()
        .when(active, |el| el.bg(rgba(accent)))
        .when(!active, |el| el.bg(rgba(border)))
        .on_click(cx.listener(move |this, _, _window, cx| {
            action(this, cx);
            cx.notify();
        }))
        .child(label)
}

fn define_monaco_theme(cx: &mut App, theme: &zpad_theme::Theme) {
    let started = Instant::now();
    let json = theme.vscode_json();
    match gpui_monaco::theme::Theme::from_vscode_json(&json) {
        Ok(monaco) => {
            if let Err(err) = gpui_monaco::theme::define_theme(cx, monaco) {
                tracing::warn!(theme = %theme.id, %err, "cannot define theme");
            }
        }
        Err(err) => tracing::warn!(theme = %theme.id, %err, "invalid theme"),
    }
    tracing::info!(theme = %theme.id, ms = started.elapsed().as_secs_f64() * 1000., "theme defined");
}

/// Restricts the graphics drivers loaded at startup to the GPU driving a
/// connected display. wgpu enumerates every Vulkan ICD and EGL vendor by
/// default, which maps the software rasterizer, every other GPU driver and
/// their shader compilers into the process: on a hybrid laptop that was over
/// 100 MB of RSS. Returns the ICD path it selected.
fn restrict_gpu_drivers() -> Option<String> {
    #[cfg(not(target_os = "linux"))]
    {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        use std::path::Path;

        if std::env::var_os("ZPAD_NO_GPU_RESTRICT").is_some()
            || std::env::var_os("VK_ICD_FILENAMES").is_some()
            || std::env::var_os("VK_DRIVER_FILES").is_some()
        {
            return None;
        }
        let mut connected = Vec::new();
        let drm = Path::new("/sys/class/drm");
        for entry in std::fs::read_dir(drm).ok()?.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("card") || !name.contains('-') {
                continue;
            }
            let status = std::fs::read_to_string(entry.path().join("status")).unwrap_or_default();
            if status.trim() != "connected" {
                continue;
            }
            let card = name.split('-').next().unwrap_or("");
            let vendor_path = drm.join(card).join("device/vendor");
            let Ok(vendor) = std::fs::read_to_string(vendor_path) else {
                continue;
            };
            let vendor = vendor.trim().to_ascii_lowercase();
            if !connected.contains(&vendor) {
                connected.push(vendor);
            }
        }
        let icd_names = |vendor: &str| -> &'static [&'static str] {
            match vendor {
                "0x1002" => &["radeon_icd.x86_64.json", "radeon_icd.json"],
                "0x8086" => &["intel_icd.x86_64.json", "intel_icd.json"],
                "0x10de" => &["nvidia_icd.json"],
                "0x1af4" => &["virtio_icd.x86_64.json", "virtio_icd.json"],
                _ => &[],
            }
        };
        let mut selected = None;
        for vendor in &connected {
            for name in icd_names(vendor) {
                for dir in ["/usr/share/vulkan/icd.d", "/etc/vulkan/icd.d"] {
                    let path = Path::new(dir).join(name);
                    if path.is_file() {
                        selected = Some(path);
                        break;
                    }
                }
                if selected.is_some() {
                    break;
                }
            }
            if selected.is_some() {
                break;
            }
        }
        let selected = selected?;
        let selected = selected.to_string_lossy().into_owned();
        // Safety: this runs before the application starts any thread or reads
        // the environment again. Users can opt out with ZPAD_NO_GPU_RESTRICT.
        unsafe {
            std::env::set_var("VK_ICD_FILENAMES", &selected);
            // The selected ICD drives Vulkan; skip EGL/GL enumeration, which
            // would otherwise load the Mesa and NVIDIA GL stacks too.
            std::env::set_var("__EGL_VENDOR_LIBRARY_FILENAMES", "/nonexistent");
        }
        Some(selected)
    }
}

fn main() {
    let _ = *START;
    let gpu_icd = restrict_gpu_drivers();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "zpad=info,gpui=warn".into()),
        )
        .init();
    if let Some(icd) = &gpu_icd {
        tracing::info!(icd = %icd, "restricted Vulkan drivers to the display GPU");
    }

    let data_dir = match data_dir::resolve() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("cannot resolve data dir: {err}");
            std::process::exit(1);
        }
    };
    let settings = settings::load(&data_dir);
    let _ = settings::ensure(&data_dir, &settings);
    let restored = if settings.restore_session && session::exists(&data_dir) {
        session::load(&data_dir)
    } else {
        session::Session::default()
    };

    let (initial, initial_goto) = parse_cli_args(std::env::args_os().skip(1).collect());
    let forwarded = single_instance::forwarded_args(std::env::args().skip(1));
    let mut instance_rx = single_instance::acquire(&data_dir, &forwarded);
    let dark = zpad_theme::resolve(&settings.theme, true).dark;
    // All settings/session/draft/autosave writes run on this worker so the
    // UI thread never waits for a `fsync`. `persist` stays alive in `main`
    // so the final flush can run after the event loop returns.
    let persist = Arc::new(persist::Persist::spawn(data_dir.clone()));
    let persist_for_ui = persist.clone();
    tracing::info!(
        elapsed_ms = START.elapsed().as_secs_f64() * 1000.0,
        "settings and session loaded"
    );

    gpui_platform::application().run(move |cx: &mut App| {
        tracing::info!(
            elapsed_ms = START.elapsed().as_secs_f64() * 1000.0,
            "application run"
        );
        gpui_monaco::init(cx);
        tracing::info!(
            elapsed_ms = START.elapsed().as_secs_f64() * 1000.0,
            "monaco initialized"
        );
        gpui_monaco::set_language_registry(cx, languages::startup_registry());
        tracing::info!(
            elapsed_ms = START.elapsed().as_secs_f64() * 1000.0,
            "startup language registry ready"
        );
        let active = zpad_theme::resolve(&settings.theme, dark);
        define_monaco_theme(cx, active);
        gpui_monaco::set_theme(cx, &active.id);

        let options = WindowOptions {
            titlebar: Some(gpui::TitlebarOptions {
                title: Some("ZPad".into()),
                ..Default::default()
            }),
            window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::centered(
                None,
                gpui::size(px(1200.), px(800.)),
                cx,
            ))),
            ..Default::default()
        };
        cx.open_window(options, move |window, cx| {
            let view = cx.new(|cx| {
                ZPad::new(
                    settings.clone(),
                    data_dir.clone(),
                    persist_for_ui.clone(),
                    restored.clone(),
                    initial.clone(),
                    initial_goto,
                    instance_rx.take(),
                    window,
                    cx,
                )
            });
            view.update(cx, |this, cx| {
                this.start_instance_listener(cx);
                this.start_external_watch(cx);
                // Coming back to the window is the cheapest moment to notice
                // edits made while another application had focus.
                let activation = cx.observe_window_activation(window, |this, window, cx| {
                    if window.is_window_active() {
                        this.check_external_changes(cx);
                    }
                });
                this.activation_subscription = Some(activation);
            });
            let close_view = view.clone();
            window.on_window_should_close(cx, move |window, cx| {
                close_view.update(cx, |this, cx| this.confirm_close(window, cx))
            });
            tracing::info!(
                elapsed_ms = START.elapsed().as_secs_f64() * 1000.0,
                "view created"
            );
            let keys = view.clone();
            cx.intercept_keystrokes(move |event, window, cx| {
                if keys.update(cx, |this, cx| this.dialog_key(&event.keystroke, window, cx)) {
                    cx.stop_propagation();
                    return;
                }
                if keys.update(cx, |this, cx| {
                    this.shortcut_record_key(&event.keystroke, cx)
                }) {
                    cx.stop_propagation();
                    return;
                }
                if keys.update(cx, |this, cx| {
                    this.replace_preview_key(&event.keystroke, cx)
                }) {
                    cx.stop_propagation();
                    return;
                }
                if keys.update(cx, |this, cx| {
                    this.quick_open_key(&event.keystroke, window, cx)
                }) {
                    cx.stop_propagation();
                    return;
                }
                if keys.update(cx, |this, cx| this.snippet_form_key(&event.keystroke, cx)) {
                    cx.stop_propagation();
                    return;
                }
                if keys.update(cx, |this, cx| {
                    this.snippet_group_form_key(&event.keystroke, cx)
                }) {
                    cx.stop_propagation();
                    return;
                }
                if keys.update(cx, |this, cx| this.snippet_key(&event.keystroke, cx)) {
                    cx.stop_propagation();
                    return;
                }
                if keys.update(cx, |this, cx| {
                    this.command_palette_key(&event.keystroke, window, cx)
                }) {
                    cx.stop_propagation();
                    return;
                }
                if keys.update(cx, |this, cx| this.prompt_key(&event.keystroke, window, cx)) {
                    cx.stop_propagation();
                    return;
                }
                if keys.update(cx, |this, cx| this.font_key(&event.keystroke, cx)) {
                    cx.stop_propagation();
                    return;
                }
                if keys.update(cx, |this, cx| this.encoding_key(&event.keystroke, cx)) {
                    cx.stop_propagation();
                    return;
                }
                if keys.update(cx, |this, cx| this.hex_shortcut_key(&event.keystroke, cx)) {
                    cx.stop_propagation();
                    return;
                }
                if keys.update(cx, |this, cx| {
                    this.settings_search_key(&event.keystroke, cx)
                }) {
                    cx.stop_propagation();
                    return;
                }
                if keys.update(cx, |this, cx| this.modal_escape_key(&event.keystroke, cx)) {
                    cx.stop_propagation();
                    return;
                }
                if keys.update(cx, |this, cx| this.tree_rename_key(&event.keystroke, cx)) {
                    cx.stop_propagation();
                    return;
                }
                let mods = event.keystroke.modifiers;
                let primary = if cfg!(target_os = "macos") {
                    mods.platform
                } else {
                    mods.control
                };
                if primary
                    && mods.shift
                    && !mods.alt
                    && event.keystroke.key == "p"
                    && keys.update(cx, |this, cx| {
                        if this.shortcut_matches(CommandId::CommandPalette, &event.keystroke) {
                            this.open_command_palette(cx);
                            true
                        } else {
                            false
                        }
                    })
                {
                    cx.stop_propagation();
                    return;
                }
                if primary
                    && !mods.shift
                    && !mods.alt
                    && event.keystroke.key == "g"
                    && keys.update(cx, |this, cx| {
                        if this.shortcut_matches(CommandId::GoToLine, &event.keystroke) {
                            this.begin_prompt(PromptKind::GotoLine, String::new(), cx);
                            true
                        } else {
                            false
                        }
                    })
                {
                    cx.stop_propagation();
                    return;
                }
                if primary
                    && !mods.shift
                    && !mods.alt
                    && event.keystroke.key == "f"
                    && keys.update(cx, |this, cx| {
                        // One panel serves text, large, Qem and hex documents.
                        this.search_scope = SearchScope::CurrentFile;
                        this.open_search_panel(cx);
                        true
                    })
                {
                    cx.stop_propagation();
                    return;
                }
                if primary
                    && !mods.shift
                    && !mods.alt
                    && event.keystroke.key == "h"
                    && keys.update(cx, |this, cx| {
                        this.search_scope = SearchScope::CurrentFile;
                        if this.search_query.is_empty() {
                            this.open_search_panel(cx);
                        } else {
                            this.begin_prompt(PromptKind::SearchReplace, String::new(), cx);
                        }
                        true
                    })
                {
                    cx.stop_propagation();
                    return;
                }
                if keys.update(cx, |this, cx| this.large_find_key(&event.keystroke, cx)) {
                    cx.stop_propagation();
                    return;
                }
                if keys.update(cx, |this, cx| this.search_key(&event.keystroke, window, cx)) {
                    cx.stop_propagation();
                    return;
                }
                if keys.update(cx, |this, cx| {
                    this.shortcut_key(&event.keystroke, window, cx)
                }) {
                    cx.stop_propagation();
                    return;
                }
                if primary
                    && !mods.alt
                    && !mods.shift
                    && event.keystroke.key == "v"
                    && keys.update(cx, |this, cx| this.try_paste_image(cx))
                {
                    cx.stop_propagation();
                    return;
                }
                if primary
                    && !mods.alt
                    && !mods.shift
                    && event.keystroke.key == "c"
                    && keys.update(cx, |this, cx| {
                        if this.active_doc().is_some_and(DocumentState::is_large) {
                            this.copy_large_selection(cx);
                            true
                        } else {
                            false
                        }
                    })
                {
                    cx.stop_propagation();
                    return;
                }
                if mods.control
                    && mods.shift
                    && !mods.alt
                    && event.keystroke.key == "f"
                    && keys.update(cx, |this, cx| {
                        if this.shortcut_matches(CommandId::FindOpenFiles, &event.keystroke) {
                            this.search_scope = SearchScope::OpenFiles;
                            this.open_search_panel(cx);
                            true
                        } else {
                            false
                        }
                    })
                {
                    cx.stop_propagation();
                    return;
                }
                if mods.control && mods.shift && !mods.alt && event.keystroke.key == "d" {
                    cx.stop_propagation();
                    keys.update(cx, |this, cx| this.open_diff(window, cx));
                    return;
                }
                if mods.control && mods.shift && !mods.alt && event.keystroke.key == "v" {
                    cx.stop_propagation();
                    keys.update(cx, |this, cx| this.toggle_preview(cx));
                    return;
                }
                let primary = if cfg!(target_os = "macos") {
                    mods.platform
                } else {
                    mods.control
                };
                if event.keystroke.key == "escape"
                    && !mods.control
                    && !mods.alt
                    && !mods.shift
                    && !mods.platform
                {
                    cx.stop_propagation();
                    keys.update(cx, |this, cx| {
                        if this.tabs.get(this.active).is_some_and(|tab| tab.preview) {
                            this.tabs[this.active].preview = false;
                        }
                        this.show_settings = false;
                        this.recording_shortcut = None;
                        this.show_recent = false;
                        this.show_recovery = false;
                        this.show_app_menu = false;
                        this.show_command_palette = false;
                        this.show_tools = false;
                        this.show_snippets = false;
                        this.context_menu = None;
                        this.show_diff = false;
                        this.diff = None;
                        this.diff_a = None;
                        this.diff_b = None;
                        cx.notify();
                    });
                    return;
                }
                if !primary || mods.alt || mods.shift {
                    return;
                }
                let action = match event.keystroke.key.as_str() {
                    "t" => Some(Keys::Tools),
                    "=" | "+" => Some(Keys::FontIncrease),
                    "-" => Some(Keys::FontDecrease),
                    "0" => Some(Keys::FontReset),
                    _ => None,
                };
                let Some(action) = action else {
                    return;
                };
                cx.stop_propagation();
                keys.update(cx, |this, cx| match action {
                    Keys::Tools => {
                        this.show_tools = !this.show_tools;
                        cx.notify();
                    }
                    Keys::FontIncrease => this.change_font_size(1.0, cx),
                    Keys::FontDecrease => this.change_font_size(-1.0, cx),
                    Keys::FontReset => {
                        if this.settings.font_size != 13.0 {
                            this.settings.font_size = 13.0;
                            this.font_setting_changed(cx);
                        }
                    }
                });
            })
            .detach();
            tracing::info!(
                elapsed_ms = START.elapsed().as_secs_f64() * 1000.0,
                "window opened"
            );
            view
        })
        .expect("open ZPad window");
        cx.activate(true);
    });
    // The event loop returned (last window closed): make sure every queued
    // settings/session/draft write reached the disk before exiting.
    persist.shutdown();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_search_parses_wildcards_spacing_and_replacements() {
        assert_eq!(
            parse_hex_pattern("48 8B ?? ?? 89"),
            Some(vec![Some(0x48), Some(0x8B), None, None, Some(0x89)])
        );
        assert_eq!(
            parse_hex_pattern("0x48 0x8B"),
            Some(vec![Some(0x48), Some(0x8B)])
        );
        assert_eq!(
            parse_hex_pattern("488B??89"),
            Some(vec![Some(0x48), Some(0x8B), None, Some(0x89)])
        );
        assert_eq!(parse_hex_pattern("hello"), None);
        assert!(looks_like_hex_query("48 8B ?? ?? 89"));
        assert!(!looks_like_hex_query("hello world"));
        assert_eq!(parse_hex_replacement("90 90"), vec![0x90, 0x90]);
        assert_eq!(parse_hex_replacement("NOP"), b"NOP".to_vec());
    }

    #[test]
    fn hex_search_finds_overlapping_wildcard_matches() {
        let bytes = [0x48, 0x8B, 0x01, 0x02, 0x89, 0x48, 0x8B, 0x03, 0x04, 0x89];
        let pattern = parse_hex_pattern("48 8B ?? ?? 89").unwrap();
        assert_eq!(scan_hex_pattern(&bytes, &pattern, 10), vec![0, 5]);
        let all = parse_hex_pattern("48 8B").unwrap();
        assert_eq!(scan_hex_pattern(&bytes, &all, 10), vec![0, 5]);
        assert_eq!(scan_hex_pattern(&bytes, &pattern, 1), vec![0]);
    }

    #[test]
    fn search_filters_match_names_paths_and_excludes() {
        let root = Path::new("/workspace");
        let filter = SearchPathFilter::new("*.rs src/*.toml", "target/*,*.bak");
        assert!(filter.allows(Path::new("/workspace/src/main.rs"), root));
        assert!(filter.allows(Path::new("/workspace/src/Cargo.toml"), root));
        assert!(!filter.allows(Path::new("/workspace/src/main.txt"), root));
        assert!(!filter.allows(Path::new("/workspace/target/debug/out.rs"), root));
        assert!(!filter.allows(Path::new("/workspace/src/main.rs.bak"), root));
        let all = SearchPathFilter::default();
        assert!(all.allows(Path::new("/workspace/anything.log"), root));
        assert!(wildcard_match("*.RS", "main.rs"));
        assert!(wildcard_match("src/?ain.rs", "src/main.rs"));
        assert!(!wildcard_match("src/*.rs", "src/main.toml"));
    }

    #[test]
    fn workspace_search_honors_gitignore() {
        let root = std::env::temp_dir().join(format!(
            "zpad-gitignore-search-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(root.join("keep.txt"), "needle\n").unwrap();
        std::fs::write(root.join("ignored.txt"), "needle\n").unwrap();
        let cancel = AtomicBool::new(false);
        let scan = scan_folder(
            root.clone(),
            "needle",
            search::SearchOptions::default(),
            &cancel,
            false,
            SearchPathFilter::default(),
        )
        .unwrap();
        assert!(scan.rows.iter().all(|row| {
            !matches!(&row.target, SearchTarget::Path(path) if path.ends_with("ignored.txt"))
        }));
        assert!(scan.rows.iter().any(|row| {
            matches!(&row.target, SearchTarget::Path(path) if path.ends_with("keep.txt"))
        }));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn workspace_search_respects_include_and_exclude_filters() {
        let root = std::env::temp_dir().join(format!(
            "zpad-filter-search-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("keep.rs"), "needle\n").unwrap();
        std::fs::write(root.join("skip.txt"), "needle\n").unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("target/hidden.rs"), "needle\n").unwrap();
        let cancel = AtomicBool::new(false);
        let scan = scan_folder(
            root.clone(),
            "needle",
            search::SearchOptions::default(),
            &cancel,
            false,
            SearchPathFilter::new("*.rs", "target/*"),
        )
        .unwrap();
        let paths: Vec<_> = scan
            .rows
            .iter()
            .filter(|row| row.hit.is_none())
            .filter_map(|row| match &row.target {
                SearchTarget::Path(path) => Some(path.clone()),
                SearchTarget::Doc(_) => None,
            })
            .collect();
        assert_eq!(paths, vec![root.join("keep.rs")]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn editor_options_follow_completion_and_selection_settings() {
        let mut settings = Settings {
            word_completion: true,
            tab_completion: true,
            ctrl_click_multi_cursor: true,
            column_selection: true,
            show_minimap: true,
            ..Default::default()
        };
        let options = editor_options_for(&settings, false, false);
        assert!(matches!(
            options.word_based_suggestions,
            WordBasedSuggestions::CurrentDocument
        ));
        assert!(matches!(options.tab_completion, TabCompletion::On));
        assert!(options.quick_suggestions.is_all_on());
        assert!(matches!(
            options.multi_cursor_modifier,
            MultiCursorModifier::CtrlCmd
        ));
        assert!(options.column_selection);
        assert!(options.minimap.enabled);

        settings.word_completion = false;
        settings.tab_completion = false;
        settings.show_minimap = false;
        let options = editor_options_for(&settings, false, true);
        assert!(matches!(
            options.word_based_suggestions,
            WordBasedSuggestions::Off
        ));
        assert!(matches!(options.tab_completion, TabCompletion::Off));
        assert!(options.quick_suggestions.is_all_off());
        assert!(!options.minimap.enabled);
    }

    #[test]
    fn mermaid_code_blocks_queue_a_render() {
        let cache = Rc::new(RefCell::new(mermaid::MermaidCache::default()));
        let requests = Rc::new(RefCell::new(Vec::new()));
        let seen = Rc::new(RefCell::new(HashSet::new()));
        let style = MermaidUiStyle {
            code_font: "monospace".into(),
            font_size: px(13.),
            background: 0xF7F8FAFF,
            surface: 0xFFFFFFFF,
            surface_hover: 0xEEEEEEFF,
            border: 0xCCCCCCFF,
            text: 0x222222FF,
            muted: 0x666666FF,
            accent: 0x3366CCFF,
        };
        let renderer = mermaid_code_block_renderer(
            cache.clone(),
            requests.clone(),
            seen.clone(),
            7,
            false,
            style,
        );
        assert!(renderer(Some("rust"), "fn main() {}").is_none());
        let source = "flowchart LR\n  A --> B";
        assert!(renderer(Some("mermaid"), source).is_some());
        assert_eq!(requests.borrow().len(), 1);
        assert_eq!(requests.borrow()[0].tab_id, 7);
        assert!(
            seen.borrow()
                .contains(&mermaid::cache_key(source, false, 0xF7F8FAFF))
        );
    }

    #[test]
    fn text_offsets_follow_replacements() {
        let edits = vec![(2..4, 3usize), (10..12, 1)];
        assert_eq!(map_text_offset(0, &edits), 0);
        assert_eq!(map_text_offset(2, &edits), 2);
        assert_eq!(map_text_offset(3, &edits), 3);
        assert_eq!(map_text_offset(4, &edits), 5);
        assert_eq!(map_text_offset(5, &edits), 6);
        assert_eq!(map_text_offset(11, &edits), 12);
        assert_eq!(map_text_offset(12, &edits), 12);
    }

    #[test]
    fn unified_patch_reports_a_replacement_hunk() {
        let changes = [gpui_monaco::LineChange {
            original_start_line_number: 3,
            original_end_line_number: 3,
            modified_start_line_number: 3,
            modified_end_line_number: 3,
            char_changes: None,
        }];
        let patch = unified_patch(
            "a\nb\nc\nd\ne\nf\n",
            "a\nb\nC\nd\ne\nf\n",
            "old.txt",
            "new.txt",
            &changes,
        );
        assert!(patch.starts_with("--- a/old.txt\n+++ b/new.txt\n@@ -"));
        assert!(patch.contains("-c\n+C\n"));
    }

    #[test]
    fn guide_toggle_keeps_detected_indent_width() {
        let model = TextModel::new("root {\n  one {\n    two {\n      three\n    }\n  }\n}\n")
            .with_options(ModelOptions {
                tab_size: 4,
                indent_size: 4,
                insert_spaces: true,
                detect_indentation: true,
                ..Default::default()
            });
        assert_eq!(model.options().indent_size, 2);
        let mut options = model.options().clone();
        apply_model_settings(&mut options, &Settings::default());
        assert_eq!(options.validated().indent_size, 2);
    }

    #[test]
    fn heading_slugs_follow_github() {
        assert_eq!(heading_slug("Local image"), "local-image");
        assert_eq!(heading_slug("Two *bold* words"), "two-bold-words");
        assert_eq!(heading_slug("  Mixed_Case  "), "mixed_case");
        assert_eq!(heading_slug("中文 标题"), "中文-标题");
        let headings = vec![(1u8, "One".to_string()), (2, "Two bold".to_string())];
        assert_eq!(outline_index(&headings, "two-bold"), Some(1));
        assert_eq!(outline_index(&headings, "missing"), None);

        // GitHub's duplicate suffixes are per document order.
        let duplicate = vec![
            (1u8, "Intro".to_string()),
            (2, "Intro".to_string()),
            (3, "Intro".to_string()),
            (3, "Intro 1".to_string()),
        ];
        assert_eq!(
            heading_slugs(&duplicate),
            vec!["intro", "intro-1", "intro-2", "intro-1-1"]
        );
        assert_eq!(outline_index(&duplicate, "intro"), Some(0));
        assert_eq!(outline_index(&duplicate, "intro-1"), Some(1));
        assert_eq!(outline_index(&duplicate, "intro-2"), Some(2));
        assert_eq!(outline_index(&duplicate, "intro-1-1"), Some(3));
    }

    #[test]
    fn fuzzy_path_matching_prefers_file_names() {
        let exact = fuzzy_path_score("main", Path::new("/work/src/main.rs")).unwrap();
        let scattered = fuzzy_path_score("main", Path::new("/work/docs/domain.txt")).unwrap();
        assert!(exact > scattered);
        assert!(fuzzy_path_score("mrs", Path::new("/work/src/main.rs")).is_some());
        assert!(fuzzy_path_score("xyz", Path::new("/work/src/main.rs")).is_none());
        assert_eq!(
            fuzzy_path_score("", Path::new("/work/src/main.rs")),
            Some(0)
        );
    }

    #[test]
    fn shortcut_labels_round_trip_through_canonical_form() {
        let key = gpui::Keystroke::parse("ctrl-alt-r").unwrap();
        assert_eq!(ZPad::shortcut_accelerator(&key), "ctrl-alt-r");
        assert_eq!(accelerator_label("ctrl-alt-r"), "Ctrl+Alt+R");
        assert_eq!(accelerator_label("ctrl-shift-s"), "Ctrl+Shift+S");
        assert_eq!(accelerator_label("shift-alt-up"), "Shift+Alt+↑");
        assert_eq!(accelerator_label("f11"), "F11");
    }

    #[test]
    fn local_image_links_become_absolute_paths() {
        let dir = std::env::temp_dir().join(format!("zpad-image-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a b.png"), b"not really a png").unwrap();
        let text = "# Hi\n\n![icon](a b.png)\n\n![missing](none.png)\n";
        // The space in the path is what the angle brackets preserve; the input
        // uses percent encoding, as Markdown requires.
        let text = text.replace("a b.png", "a%20b.png");
        let out = localize_markdown_images(&text, Some(&dir), None);
        assert!(out.contains(&format!("![icon](<{}>)", dir.join("a b.png").display())));
        assert!(out.contains("![missing](none.png)"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_groups_by_document_and_cancels() {
        let cancel = AtomicBool::new(false);
        let scan = scan_documents(
            vec![
                snapshot_input(SearchTarget::Doc(0), "a foo\nb foo\n"),
                snapshot_input(SearchTarget::Doc(1), "none\n"),
            ],
            "foo",
            search::SearchOptions::default(),
            &cancel,
        )
        .unwrap();
        assert!(!scan.cancelled);
        assert_eq!(scan.rows.len(), 3);
        assert!(scan.rows[0].hit.is_none());
        assert_eq!(scan.rows[0].count, 2);
        assert!(scan.rows[1].hit.is_some());
        assert!(scan.rows[1].preview.contains("foo"));

        let cancel = AtomicBool::new(true);
        let scan = scan_documents(
            vec![snapshot_input(SearchTarget::Doc(0), "foo\n")],
            "foo",
            search::SearchOptions::default(),
            &cancel,
        )
        .unwrap();
        assert!(scan.cancelled);
        assert!(scan.rows.is_empty());
    }

    #[test]
    fn snapshot_search_crosses_window_boundaries() {
        let mut text = "x".repeat(SNAPSHOT_SEARCH_WINDOW - 3);
        text.push_str("needle\ntail\n");
        let cancel = AtomicBool::new(false);
        let scan = scan_documents(
            vec![snapshot_input(SearchTarget::Doc(0), &text)],
            "needle",
            search::SearchOptions::default(),
            &cancel,
        )
        .unwrap();
        assert!(!scan.cancelled);
        assert_eq!(scan.rows.len(), 2);
        let hit = scan.rows[1].hit.as_ref().unwrap();
        assert_eq!(hit.line, 0);
        assert_eq!(hit.start, SNAPSHOT_SEARCH_WINDOW - 3);
    }

    fn snapshot_input(target: SearchTarget, text: &str) -> SearchInput {
        SearchInput::Snapshot {
            target,
            snapshot: gpui_monaco::text::Buffer::new(text).snapshot(),
        }
    }

    #[test]
    fn folder_search_parallel_scan_is_deterministic_and_capped() {
        let dir = std::env::temp_dir().join(format!(
            "zpad-folder-search-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut matching = Vec::new();
        for index in 0..100 {
            let path = dir.join(format!("file-{index:03}.txt"));
            let body = if index % 3 == 0 {
                matching.push(path.clone());
                "needle\nsecond needle\n"
            } else {
                "nothing here\n"
            };
            std::fs::write(&path, body).unwrap();
        }

        let cancel = AtomicBool::new(false);
        let scan = scan_folder(
            dir.clone(),
            "needle",
            search::SearchOptions::default(),
            &cancel,
            false,
            SearchPathFilter::default(),
        )
        .unwrap();
        assert!(!scan.cancelled);
        assert!(!scan.truncated);
        assert_eq!(scan.rows.len(), matching.len() * 3);
        for (group, path) in matching.iter().enumerate() {
            let header = &scan.rows[group * 3];
            assert!(header.hit.is_none());
            assert_eq!(header.count, 2);
            assert_eq!(&header.target, &SearchTarget::Path(path.clone()));
        }

        let cancel = AtomicBool::new(true);
        let scan = scan_folder(
            dir.clone(),
            "needle",
            search::SearchOptions::default(),
            &cancel,
            false,
            SearchPathFilter::default(),
        )
        .unwrap();
        assert!(scan.cancelled);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_search_caps_each_file_at_two_hundred_hits() {
        let dir = std::env::temp_dir().join(format!(
            "zpad-folder-cap-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut body = String::new();
        for _ in 0..250 {
            body.push_str("needle\n");
        }
        std::fs::write(dir.join("many.txt"), body).unwrap();
        let cancel = AtomicBool::new(false);
        let scan = scan_folder(
            dir.clone(),
            "needle",
            search::SearchOptions::default(),
            &cancel,
            false,
            SearchPathFilter::default(),
        )
        .unwrap();
        assert_eq!(scan.rows[0].count, 200);
        assert_eq!(scan.rows.len(), 201);
        assert!(scan.truncated);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_reads_an_mmap_snapshot_and_reports_its_version() {
        let path = std::env::temp_dir().join(format!(
            "zpad-mmap-search-{}-{:?}.txt",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::write(&path, "alpha\nfoo bar\nlast\n").unwrap();
        let snapshot = Arc::new(MmapDocument::open(&path).unwrap());
        let index = Arc::new(LineIndex::build(snapshot.bytes(), 4));
        let cancel = AtomicBool::new(false);
        let scan = scan_documents(
            vec![SearchInput::Mmap {
                target: SearchTarget::Doc(7),
                snapshot: snapshot.clone(),
                index,
            }],
            "foo",
            search::SearchOptions::default(),
            &cancel,
        )
        .unwrap();
        assert!(!scan.cancelled);
        assert_eq!(scan.rows.len(), 2);
        assert_eq!(scan.rows[0].count, 1);
        assert_eq!(scan.rows[1].hit.as_ref().unwrap().line, 1);
        assert!(scan.rows[1].preview.contains("foo bar"));
        assert_eq!(scan.versions, vec![(7, snapshot.version())]);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn open_worker_decodes_text_and_uses_drafts() {
        let dir = scratch_dir("open-text");
        let path = dir.join("note.txt");
        std::fs::write(&path, "on disk\n").unwrap();
        let drafts = dir.join("drafts");
        std::fs::create_dir_all(&drafts).unwrap();
        let id = "draft1".to_string();
        std::fs::write(drafts.join(&id), "unsaved\n").unwrap();
        let canonical = std::fs::canonicalize(&path).unwrap();
        let entry = draft::Entry {
            id: id.clone(),
            path: Some(canonical.display().to_string()),
            untitled: 0,
            encoding: "utf-8".into(),
            saved_at: 1,
            binary: false,
        };
        let job = || OpenJob {
            path: path.clone(),
            large_file_mb: 20,
            huge_bytes: 1 << 40,
            large_view_bytes: 1 << 40,
            data_dir: dir.clone(),
            drafts_dir: Some(drafts.clone()),
            draft_entries: vec![entry.clone()],
            cancel: Arc::new(AtomicBool::new(false)),
            force_large: false,
        };
        match open_worker(job()) {
            OpenOutcome::Text {
                prepared:
                    PreparedText {
                        buffer,
                        draft: DraftUse::Applied(applied),
                        ..
                    },
            } => {
                assert_eq!(buffer.text(), "unsaved\n");
                assert_eq!(applied, id);
            }
            _ => panic!("expected the draft to be applied"),
        }
        // A draft identical to the file is retired instead of restored.
        std::fs::write(drafts.join(&id), "on disk\n").unwrap();
        match open_worker(job()) {
            OpenOutcome::Text {
                prepared:
                    PreparedText {
                        buffer,
                        draft: DraftUse::Retire(retired),
                        ..
                    },
            } => {
                assert_eq!(buffer.text(), "on disk\n");
                assert_eq!(retired, id);
            }
            _ => panic!("expected the identical draft to be retired"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_worker_routes_binary_and_thresholds() {
        let dir = scratch_dir("open-route");
        let make_job = |path: PathBuf, huge: u64, large: u64, force: bool| OpenJob {
            path,
            large_file_mb: 20,
            huge_bytes: huge,
            large_view_bytes: large,
            data_dir: dir.clone(),
            drafts_dir: None,
            draft_entries: Vec::new(),
            cancel: Arc::new(AtomicBool::new(false)),
            force_large: force,
        };
        let blob = dir.join("blob.bin");
        std::fs::write(&blob, [0u8, 1, 2, 3]).unwrap();
        match open_worker(make_job(blob, 1 << 40, 1 << 40, false)) {
            OpenOutcome::Hex {
                opened,
                draft: None,
            } => {
                assert_eq!(opened.bytes, vec![0, 1, 2, 3]);
            }
            _ => panic!("expected a hex document"),
        }

        let text = dir.join("plain.txt");
        std::fs::write(&text, "alpha\n").unwrap();
        let canonical = std::fs::canonicalize(&text).unwrap();
        match open_worker(make_job(text.clone(), 1 << 40, 0, false)) {
            OpenOutcome::Large { source_path, .. } => assert_eq!(source_path, canonical),
            _ => panic!("expected the large-view path"),
        }
        match open_worker(make_job(text.clone(), 0, 0, false)) {
            OpenOutcome::Qem { .. } => {}
            _ => panic!("expected the Qem decision"),
        }
        // Qem declining the file re-runs the worker with `force_large`.
        match open_worker(make_job(text, 0, 0, true)) {
            OpenOutcome::Large { .. } => {}
            _ => panic!("expected force_large to skip Qem"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persistence_worker_autosaves_and_detects_conflicts() {
        let dir = scratch_dir("persist-autosave");
        let path = dir.join("doc.txt");
        std::fs::write(&path, "old\n").unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let persist = persist::Persist::spawn(dir.clone());

        let buffer = gpui_monaco::text::Buffer::new("new text\n");
        let (tx, rx) = async_channel::bounded(1);
        persist.autosave(
            path.clone(),
            Encoding::Utf8,
            buffer.snapshot(),
            meta.len(),
            meta.modified().unwrap(),
            tx,
        );
        match rx.recv_blocking().unwrap() {
            persist::AutosaveOutcome::Written { written, .. } => assert_eq!(written, 9),
            _ => panic!("expected the auto-save to write"),
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new text\n");

        // A file changed after the UI's metadata check must not be
        // overwritten by the queued auto-save.
        let meta = std::fs::metadata(&path).unwrap();
        std::fs::write(&path, "external change\n").unwrap();
        let buffer = gpui_monaco::text::Buffer::new("mine\n");
        let (tx, rx) = async_channel::bounded(1);
        persist.autosave(
            path.clone(),
            Encoding::Utf8,
            buffer.snapshot(),
            meta.len(),
            meta.modified().unwrap(),
            tx,
        );
        match rx.recv_blocking().unwrap() {
            persist::AutosaveOutcome::Conflict => {}
            _ => panic!("expected the queued auto-save to detect the conflict"),
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external change\n");

        persist.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persistence_worker_saves_and_reports_unencodable() {
        let dir = scratch_dir("persist-save");
        let path = dir.join("doc.txt");
        let persist = persist::Persist::spawn(dir.clone());

        let buffer = gpui_monaco::text::Buffer::new("hello\n");
        let (tx, rx) = async_channel::bounded(1);
        persist.save(path.clone(), Encoding::Utf8, buffer.snapshot(), false, tx);
        match rx.recv_blocking().unwrap() {
            persist::SaveOutcome::Saved { written, .. } => assert_eq!(written, 6),
            _ => panic!("expected a save"),
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello\n");

        let buffer = gpui_monaco::text::Buffer::new("a\u{1F642}\n");
        let (tx, rx) = async_channel::bounded(1);
        persist.save(path.clone(), Encoding::Gbk, buffer.snapshot(), false, tx);
        match rx.recv_blocking().unwrap() {
            persist::SaveOutcome::Unencodable { count, .. } => assert_eq!(count, 1),
            _ => panic!("expected the unencodable report"),
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello\n");

        let buffer = gpui_monaco::text::Buffer::new("a\u{1F642}\n");
        let (tx, rx) = async_channel::bounded(1);
        persist.save(path.clone(), Encoding::Gbk, buffer.snapshot(), true, tx);
        match rx.recv_blocking().unwrap() {
            persist::SaveOutcome::Saved { substituted, .. } => assert_eq!(substituted, 1),
            _ => panic!("expected a substituted save"),
        }
        let bytes = std::fs::read(&path).unwrap();
        let (text, _) = zpad_core::encoding::detect_and_decode(&bytes).unwrap();
        assert_eq!(text, "a?\n");

        persist.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_counts_match_whole_text_counts() {
        let text = "one two\n three\tfour \n\nlast";
        let buffer = gpui_monaco::text::Buffer::new(text);
        let (lines, words, chars, non_whitespace, bytes) = snapshot_counts(buffer.snapshot());
        assert_eq!(lines, text.split('\n').count().max(1));
        assert_eq!(words, text.split_whitespace().count());
        assert_eq!(chars, text.chars().count());
        assert_eq!(
            non_whitespace,
            text.chars().filter(|ch| !ch.is_whitespace()).count()
        );
        assert_eq!(bytes, text.len() as u64);
    }

    #[test]
    fn text_replace_computation_matches_expected_output() {
        let buffer = gpui_monaco::text::Buffer::new("a foo b foo");
        let computed = compute_text_replace(
            buffer.snapshot(),
            "foo",
            "x",
            search::SearchOptions::default(),
        )
        .unwrap();
        assert_eq!(computed.count, 2);
        assert_eq!(computed.new_text, "a x b x");
        assert!(computed.sample.contains("foo"));
    }

    #[test]
    fn external_stat_reports_only_changed_documents() {
        let dir = scratch_dir("stat-docs");
        let path = dir.join("watched.txt");
        std::fs::write(&path, "one").unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let docs = vec![(7u64, path.clone(), meta.len(), meta.modified().unwrap())];
        assert!(stat_changed_docs(docs.clone()).is_empty());
        std::fs::write(&path, "two longer").unwrap();
        let changed = stat_changed_docs(docs);
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].0, 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn large_copy_is_complete_and_atomic() {
        let dir = scratch_dir("large-copy");
        let source = dir.join("source.txt");
        let dest = dir.join("copy.txt");
        std::fs::write(&source, "payload\n").unwrap();
        let bytes = copy_file_atomic(&source, &dest).unwrap();
        assert_eq!(bytes, 8);
        assert_eq!(std::fs::read(&dest).unwrap(), b"payload\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "zpad-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn workspace_search_groups_files_and_skips_hidden() {
        let root = std::env::temp_dir().join(format!(
            "zpad-folder-search-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(root.join("a.txt"), "needle one\n").unwrap();
        std::fs::write(sub.join("b.log"), "none\nneedle two\n").unwrap();
        std::fs::write(root.join(".hidden.txt"), "needle hidden\n").unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/secret.txt"), "needle git\n").unwrap();
        let cancel = AtomicBool::new(false);
        let scan = scan_folder(
            root.clone(),
            "needle",
            search::SearchOptions::default(),
            &cancel,
            false,
            SearchPathFilter::default(),
        )
        .unwrap();
        assert!(!scan.cancelled);
        assert_eq!(scan.rows.iter().filter(|row| row.hit.is_none()).count(), 2);
        assert_eq!(scan.rows.iter().filter(|row| row.hit.is_some()).count(), 2);
        assert!(scan.rows.iter().all(|row| {
            !matches!(&row.target, SearchTarget::Path(path) if path.to_string_lossy().contains("hidden"))
        }));
        assert!(scan.rows.iter().any(|row| {
            matches!(&row.target, SearchTarget::Path(path) if path.ends_with("sub/b.log"))
        }));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn workspace_replace_previews_then_writes_atomic_changes() {
        let root = std::env::temp_dir().join(format!(
            "zpad-replace-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("a.txt");
        std::fs::write(&path, "foo one\nfoo two\n").unwrap();
        let cancel = AtomicBool::new(false);
        let preview = build_replace_preview(
            root.clone(),
            "foo",
            "bar",
            search::SearchOptions {
                case_sensitive: true,
                whole_word: false,
                regex: false,
            },
            HashSet::new(),
            false,
            SearchPathFilter::default(),
            &cancel,
        )
        .unwrap();
        assert_eq!(preview.total_matches, 2);
        assert_eq!(preview.files.len(), 1);
        let report = apply_replace_preview(&preview, &cancel).unwrap();
        assert_eq!(report.matches, 2);
        assert_eq!(report.files, 1);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "bar one\nbar two\n"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn parallel_replace_preview_counts_every_file_in_order() {
        let root = std::env::temp_dir().join(format!(
            "zpad-replace-many-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut skipped_path = None;
        for index in 0..80 {
            let path = root.join(format!("file-{index:03}.txt"));
            let body = if index % 3 == 0 {
                if skipped_path.is_none() {
                    skipped_path = Some(path.clone());
                }
                "foo one\nfoo two\n"
            } else {
                "nothing\n"
            };
            std::fs::write(&path, body).unwrap();
        }
        let skip = HashSet::from([skipped_path.expect("one matching file")]);
        let cancel = AtomicBool::new(false);
        let preview = build_replace_preview(
            root.clone(),
            "foo",
            "bar",
            search::SearchOptions::default(),
            skip,
            false,
            SearchPathFilter::default(),
            &cancel,
        )
        .unwrap();
        assert_eq!(preview.files.len(), 26);
        assert_eq!(preview.total_matches, 52);
        assert_eq!(preview.skipped, 1);
        let names: Vec<_> = preview
            .files
            .iter()
            .map(|plan| plan.path.file_name().unwrap().to_owned())
            .collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "parallel results keep path order");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    #[ignore]
    fn workspace_search_parallel_bench() {
        let root =
            std::env::temp_dir().join(format!("zpad-workspace-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let body = "the quick brown fox jumps over the lazy dog\n".repeat(20);
        for index in 0..3_000 {
            let mut text = body.clone();
            if index % 5 == 0 {
                text.push_str("needle one\nneedle two\n");
            }
            std::fs::write(root.join(format!("file-{index:04}.txt")), text).unwrap();
        }
        let cancel = AtomicBool::new(false);
        let options = search::SearchOptions::default();
        let started = Instant::now();
        let scan = scan_folder(
            root.clone(),
            "needle",
            options,
            &cancel,
            false,
            SearchPathFilter::default(),
        )
        .unwrap();
        let parallel = started.elapsed();
        println!(
            "parallel: {:.1} ms, {} hits",
            parallel.as_secs_f64() * 1000.0,
            scan.rows.iter().filter(|row| row.hit.is_some()).count()
        );

        let searcher = search::Searcher::new("needle", options).unwrap();
        let mut files = Vec::new();
        collect_search_files(&root, false, &cancel, &mut files);
        files.sort();
        let started = Instant::now();
        let mut hits = 0;
        for path in files {
            if let Some((found, _)) = search_decoded_path(&path, &searcher, 201, &cancel) {
                hits += found.len();
            }
        }
        let sequential = started.elapsed();
        println!(
            "sequential: {:.1} ms, {hits} hits",
            sequential.as_secs_f64() * 1000.0
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn column_sequence_targets_follow_ranges_and_cursors() {
        let range =
            sequence_targets(&[Selection::new(PointUtf16::new(1, 3), PointUtf16::new(3, 5))]);
        assert_eq!(range, vec![(1, 3), (2, 3), (3, 3)]);

        let cursors = sequence_targets(&[
            Selection::collapsed(PointUtf16::new(0, 2)),
            Selection::collapsed(PointUtf16::new(2, 4)),
        ]);
        assert_eq!(cursors, vec![(0, 2), (2, 4)]);

        assert!(sequence_targets(&[]).is_empty());
    }

    #[test]
    fn sequence_edits_follow_line_columns() {
        let model = TextModel::new("a\nbb\nccc");
        let config = SequenceConfig {
            start: 1,
            step: 1,
            base: 10,
            pad: 2,
            prefix: String::new(),
            suffix: String::new(),
            repeat: 1,
        };
        let selections = [Selection::new(PointUtf16::new(0, 1), PointUtf16::new(2, 1))];
        let (edits, count) = sequence_edits(&model, &selections, &config).unwrap();
        assert_eq!(count, 3);
        assert_eq!(
            edits
                .iter()
                .map(|(_, text)| text.as_str())
                .collect::<Vec<_>>(),
            vec!["01", "02", "03"]
        );
        assert_eq!(
            edits
                .iter()
                .map(|(range, _)| range.start)
                .collect::<Vec<_>>(),
            vec![1, 3, 6]
        );
    }

    #[test]
    fn sequence_values_format_bases_and_padding() {
        assert_eq!(format_sequence_value(7, 2, 0), "111");
        assert_eq!(format_sequence_value(8, 8, 3), "010");
        assert_eq!(format_sequence_value(255, 16, 4), "00FF");
        assert_eq!(format_sequence_value(-42, 10, 4), "-0042");
        assert_eq!(format_sequence_value(12, 10, 0), "12");
    }

    #[test]
    fn sequence_format_parses_affixes_and_repeat() {
        assert_eq!(
            parse_sequence_format("3|item-|!|2").unwrap(),
            (3, "item-".into(), "!".into(), 2)
        );
        assert_eq!(
            parse_sequence_format("").unwrap(),
            (0, String::new(), String::new(), 1)
        );
        assert!(parse_sequence_format("1|only-two").is_err());
        assert!(parse_sequence_format("0|||0").is_err());
    }

    #[test]
    fn command_metadata_and_default_shortcuts_are_valid() {
        let mut ids = HashSet::new();
        for command in CommandId::ALL {
            assert!(!command.label().is_empty());
            assert!(ids.insert(command.id()), "duplicate id {}", command.id());
            let accelerator = command.default_accelerator();
            if !accelerator.is_empty() {
                assert!(
                    gpui::Keystroke::parse(accelerator).is_ok(),
                    "invalid accelerator {accelerator}"
                );
            }
        }
    }

    #[test]
    fn diff_ignore_blank_lines_keeps_original_rows() {
        use gpui_monaco::diff::{DiffOptions, compute_diff};
        let options = DiffOptions {
            ignore_blank_lines: true,
            ..DiffOptions::default()
        };
        let diff = compute_diff(&["a", "", "b", "", "c"], &["a", "b", "x", "c"], &options);
        assert_eq!(diff.changes.len(), 1);
        assert_eq!(diff.changes[0].original.to_string(), "[5,5)");
        assert_eq!(diff.changes[0].modified.to_string(), "[3,4)");

        let blank_only = compute_diff(&["", "  "], &["a"], &options);
        assert_eq!(blank_only.changes.len(), 1);
        assert_eq!(blank_only.changes[0].original.to_string(), "[1,1)");
        assert_eq!(blank_only.changes[0].modified.to_string(), "[1,2)");
    }

    #[test]
    fn cli_paths_accept_line_and_column() {
        assert_eq!(
            parse_path_line("/tmp/a.txt:12:3").unwrap(),
            (PathBuf::from("/tmp/a.txt"), 12, 3)
        );
        assert_eq!(
            parse_path_line("/tmp/a.txt:12").unwrap(),
            (PathBuf::from("/tmp/a.txt"), 12, 1)
        );
        assert!(parse_path_line("/tmp/a.txt").is_none());

        let (path, goto) = parse_cli_args(vec!["+9".into(), "/tmp/a.txt".into()]);
        assert_eq!(path, Some(PathBuf::from("/tmp/a.txt")));
        assert_eq!(goto, Some((9, 1)));
    }
}
