//! [`TextModel`]: the document shared by any number of [`CodeEditor`]s.
//!
//! [`CodeEditor`]: crate::CodeEditor

use std::ops::{Range, RangeInclusive};
use std::sync::Arc;

use gpui::{App, Context, EntityId, EventEmitter, Global, SharedString, Task};

use crate::decorations::{Decoration, DecorationId, DecorationOptions, DecorationSet};
use crate::events::{
    ContentChange, DecorationsChange, ModelOptionsChange, content_changes, eol_change,
};
use syntax::{HighlightState, Highlighter, Language, LanguageRegistry, TreeSitterHighlighter};
use text::{
    Buffer, BufferSnapshot, EditError, LineEnding, Patch, Rope, TransactionMetadata, UndoOutcome,
    Version,
};

/// The process-wide language registry used to resolve [`TextModel`] language
/// ids. Set it with [`set_language_registry`] (e.g. to
/// `gpui_monaco_languages::registry()`).
#[derive(Default)]
struct Languages(Arc<LanguageRegistry>);

impl Global for Languages {}

/// Sets the process-wide language registry that [`TextModel`] language ids are
/// resolved against (e.g. `gpui_monaco_languages::registry()`).
///
/// Models that already resolved their language resolve it again against the
/// new registry, as they do after
/// [`register_language`](crate::register_language).
pub fn set_language_registry(cx: &mut App, registry: Arc<LanguageRegistry>) {
    cx.set_global(Languages(registry));
    crate::languages::languages_changed(cx);
}

/// The registry set with [`set_language_registry`], or an empty one.
pub fn language_registry(cx: &App) -> Arc<LanguageRegistry> {
    cx.try_global::<Languages>()
        .map(|languages| languages.0.clone())
        .unwrap_or_default()
}

/// The registry set with [`set_language_registry`], setting an empty one
/// first if there's none, so what's registered in it stays.
pub(crate) fn language_registry_mut(cx: &mut App) -> Arc<LanguageRegistry> {
    cx.default_global::<Languages>().0.clone()
}

/// Monaco's `plaintext` language: the registry's if it has one (with any
/// configuration layered over it), else [`Language::plain_text`].
fn plain_text_language(registry: &LanguageRegistry) -> Arc<Language> {
    static PLAIN_TEXT: std::sync::OnceLock<Arc<Language>> = std::sync::OnceLock::new();
    registry
        .language_for_id(Language::PLAIN_TEXT_ID)
        .unwrap_or_else(|| {
            PLAIN_TEXT
                .get_or_init(|| Arc::new(Language::plain_text()))
                .clone()
        })
}

/// What the language id `id` resolves to (Monaco
/// `_createAndGetLanguageIdentifier`), with the id the model then has: the
/// registered language with that id; the one with that name, alias,
/// extension or MIME type, giving its id (Monaco takes a MIME type, and
/// gives `plaintext` for the rest); plain text, keeping the id, for an
/// unregistered one; and `plaintext` for no language.
fn resolve_language(
    registry: &LanguageRegistry,
    id: Option<&SharedString>,
) -> (SharedString, Arc<Language>) {
    let Some(id) = id else {
        return (
            SharedString::new_static(Language::PLAIN_TEXT_ID),
            plain_text_language(registry),
        );
    };
    if let Some(language) = registry.language_for_id(id) {
        return (id.clone(), language);
    }
    // Monaco `createModel` and `setModelLanguage` also take a MIME type
    // (`getLanguageIdByMimeType`): the model gets that language's id, as
    // it does for a language's name, alias or extension, so its providers,
    // `editorLangId` and configuration apply.
    match registry
        .language_for_mime_type(id)
        .or_else(|| registry.language_for_name(id))
    {
        Some(language) => (SharedString::from(language.id.to_string()), language),
        None => (id.clone(), plain_text_language(registry)),
    }
}

/// `highlighter` with `max_length` as its line length limit, if it's a
/// Monarch highlighter (Monaco's `MonarchTokenizer` reads
/// `editor.maxTokenizationLineLength`).
fn with_line_length_limit(
    highlighter: Arc<dyn Highlighter>,
    max_length: u32,
) -> Arc<dyn Highlighter> {
    match syntax::MonarchHighlighter::downcast(&*highlighter) {
        Some(monarch) => Arc::new(
            syntax::MonarchHighlighter::new(
                monarch.tokenizer().clone(),
                monarch.registry().cloned(),
            )
            .with_max_tokenization_line_length(max_length as usize),
        ),
        None => highlighter,
    }
}

/// Monaco's standard token type of a token or capture name
/// (`toStandardTokenType`): the first whole word, between dots or other
/// non-word characters, that is `comment`, `string`, `regex` or `regexp`,
/// so `string.regexp` is a string and `meta.comment` a comment. A
/// tree-sitter `character` capture (a character literal) counts as a
/// string.
pub(crate) fn standard_token_type(name: &str) -> crate::cursor::StandardTokenType {
    use crate::cursor::StandardTokenType;
    if name == "character" || name.starts_with("character.") {
        return StandardTokenType::String;
    }
    name.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .find_map(|word| match word {
            "comment" => Some(StandardTokenType::Comment),
            "string" => Some(StandardTokenType::String),
            "regex" | "regexp" => Some(StandardTokenType::RegEx),
            _ => None,
        })
        .unwrap_or(StandardTokenType::Other)
}

/// A run of a line's characters in one language (see
/// [`TextModel::line_language_runs`]).
#[derive(Clone, Debug)]
pub(crate) struct LanguageRun {
    /// Byte columns in the line.
    pub columns: Range<usize>,
    /// `None` before the model's language is resolved.
    pub language: Option<Arc<Language>>,
}

/// Groups `line`'s characters (starting at byte `line_start` of the text)
/// by `language_of`, which takes a character's offset in the text. An
/// empty line is one empty run, in the language at its start.
fn language_runs(
    line: &str,
    line_start: usize,
    language_of: impl Fn(usize) -> Option<Arc<Language>>,
) -> Vec<LanguageRun> {
    let id = |language: &Option<Arc<Language>>| language.as_ref().map(|l| l.id.clone());
    let mut runs: Vec<LanguageRun> = Vec::new();
    for (ix, ch) in line.char_indices() {
        let language = language_of(line_start + ix);
        match runs.last_mut() {
            Some(run) if id(&run.language) == id(&language) => run.columns.end = ix + ch.len_utf8(),
            _ => runs.push(LanguageRun {
                columns: ix..ix + ch.len_utf8(),
                language,
            }),
        }
    }
    if runs.is_empty() {
        runs.push(LanguageRun {
            columns: 0..0,
            language: language_of(line_start),
        });
    }
    runs
}

/// Monaco `TextModel`'s `MODEL_ID`, counting every model made.
static MODEL_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A new model's id (Monaco `'$model' + MODEL_ID`) and its uri without one
/// (Monaco `inmemory://model/${MODEL_ID}`).
fn next_model_id() -> (SharedString, SharedString) {
    let id = MODEL_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    (
        format!("$model{id}").into(),
        format!("inmemory://model/{id}").into(),
    )
}

/// Monaco `guessLanguageIdByFilepathOrFirstLine` for a model with this uri
/// and first line.
fn guess_language_id(
    registry: &LanguageRegistry,
    uri: Option<&str>,
    first_line: &str,
) -> Option<SharedString> {
    let path = uri.and_then(crate::languages::uri_path);
    registry
        .language_for_path_or_first_line(
            path.as_deref().map(std::path::Path::new),
            Some(first_line),
        )
        .map(|language| SharedString::from(language.id.to_string()))
}

/// Models by uri (Monaco `editor.getModel(uri)`), held weakly, plus the
/// host's resolver for documents that aren't open.
#[derive(Default)]
struct Models {
    by_uri: std::collections::HashMap<SharedString, gpui::WeakEntity<TextModel>>,
    resolver: Option<std::rc::Rc<ModelResolver>>,
}

type ModelResolver = dyn Fn(&str, &mut App) -> Option<gpui::Entity<TextModel>>;

impl Global for Models {}

/// Makes `model` findable by its uri with [`model_for_uri`] while it's
/// alive. Editors register their models; register others (e.g. files a
/// language server talks about) yourself. It also adds `model` to
/// [`models`](crate::models) if it was created before [`crate::init`].
pub fn register_model(cx: &mut App, model: &gpui::Entity<TextModel>) {
    if model.read(cx).is_internal() {
        return;
    }
    // A model made before `init` gets the markers set on its uri, and its
    // language (Monaco resolves it in the `TextModel` constructor).
    if crate::registry::track_model(model, cx) {
        model.update(cx, |model, cx| model.update_marker_decorations(cx));
    }
    model.update(cx, |model, cx| model.resolve_language(cx));
    if model.read(cx).uri().is_some() {
        let resource = model.read(cx).resource().clone();
        let models = cx.default_global::<Models>();
        models.by_uri.retain(|_, model| model.upgrade().is_some());
        models.by_uri.insert(resource, model.downgrade());
    }
}

/// Supplies models for uris that aren't registered, e.g. by reading files,
/// so peek views can show other documents (Monaco's text model resolver).
pub fn set_model_resolver(
    cx: &mut App,
    resolver: impl Fn(&str, &mut App) -> Option<gpui::Entity<TextModel>> + 'static,
) {
    cx.default_global::<Models>().resolver = Some(std::rc::Rc::new(resolver));
}

/// Every live model registered with [`register_model`].
pub(crate) fn registered_models(cx: &App) -> Vec<gpui::Entity<TextModel>> {
    cx.try_global::<Models>()
        .map(|models| models.by_uri.values().filter_map(|m| m.upgrade()).collect())
        .unwrap_or_default()
}

/// The live model with `uri`, or one from the resolver (Monaco
/// `getModel`, then `createModelReference`). Uris are compared in
/// [`normalize_uri`](crate::normalize_uri)'s form, as Monaco compares
/// `URI.toString()`s: `file:///a b` finds the model of `file:///a%20b`.
pub fn model_for_uri(cx: &mut App, uri: &str) -> Option<gpui::Entity<TextModel>> {
    if let Some(model) = live_model_for_uri(cx, uri) {
        return Some(model);
    }
    let models = cx.default_global::<Models>();
    let resolver = models.resolver.clone()?;
    let model = resolver(uri, cx)?;
    register_model(cx, &model);
    Some(model)
}

/// The live model with `uri`, not asking the resolver.
fn live_model_for_uri(cx: &mut App, uri: &str) -> Option<gpui::Entity<TextModel>> {
    let uri = crate::normalize_uri(uri);
    let models = cx.default_global::<Models>();
    if let Some(model) = models
        .by_uri
        .get(uri.as_str())
        .and_then(|model| model.upgrade())
    {
        return Some(model);
    }
    crate::registry::models(cx)
        .into_iter()
        .find(|model| model.read(cx).resource().as_ref() == uri)
}

/// Creates a model holding `value`, in `language` (a language id or a MIME
/// type) and with `uri`, and registers it (Monaco `editor.createModel`).
/// Its language is resolved right away, guessed from `uri` and the first
/// line without `language`, so [`TextModel::language_id`] is set (`plaintext`
/// for none) and [`on_language`](crate::on_language) callbacks run.
/// As in Monaco, it fails when a live model already has `uri`; then
/// [`model_for_uri`] finds that one. The builder methods
/// ([`TextModel::new`], [`TextModel::with_language`],
/// [`TextModel::with_uri`]) don't check.
pub fn create_model(
    cx: &mut App,
    value: &str,
    language: Option<&str>,
    uri: Option<&str>,
) -> anyhow::Result<gpui::Entity<TextModel>> {
    if let Some(uri) = uri
        && live_model_for_uri(cx, uri).is_some()
    {
        anyhow::bail!("Cannot add model because it already exists!");
    }
    let model = gpui::AppContext::new(cx, |_| {
        let mut model = TextModel::new(value);
        if let Some(language) = language {
            model = model.with_language(language.to_string());
        }
        if let Some(uri) = uri {
            model = model.with_uri(uri.to_string());
        } else if language.is_none() {
            // Monaco `createTextModel`: guessed from the first line alone.
            model.guess_language = true;
            model.language_guessed = true;
        }
        model
    });
    register_model(cx, &model);
    Ok(model)
}

/// Every row of `rope`, for [`TextModelEvent::SyntaxUpdated`] after a
/// full parse.
fn whole_text_rows(rope: &Rope) -> Arc<[RangeInclusive<u32>]> {
    std::iter::once(0..=rope.max_point().row).collect()
}

/// The rows whose highlights may have changed from `previous` to `state`
/// (Monaco `IModelTokensChangedEvent.ranges`): the edited rows, with what
/// the highlighter changed around them, or everything from the first edit
/// on when it can't tell; every row after a full parse.
fn changed_token_rows(
    highlighter: &dyn Highlighter,
    previous: Option<(&HighlightState, &Rope, &Patch)>,
    state: &HighlightState,
    text: &BufferSnapshot,
) -> Arc<[RangeInclusive<u32>]> {
    let rope = text.rope();
    let Some(previous) = previous else {
        return whole_text_rows(rope);
    };
    let patch = previous.2;
    let last_row = rope.max_point().row;
    let edited = patch.edits().iter().map(|edit| {
        rope.offset_to_point(edit.new.start.min(rope.len())).row
            ..rope.offset_to_point(edit.new.end.min(rope.len())).row + 1
    });
    let mut rows: Vec<Range<u32>> = match highlighter.changed_rows(previous, state, rope) {
        Some(changed) => changed.into_iter().chain(edited).collect(),
        None => edited
            .map(|rows| rows.start)
            .min()
            .map(|first| std::iter::once(first..last_row + 1).collect())
            .unwrap_or_default(),
    };
    rows.sort_by_key(|rows| rows.start);
    let mut merged: Vec<RangeInclusive<u32>> = Vec::with_capacity(rows.len());
    for range in rows {
        if range.is_empty() {
            continue;
        }
        let range = range.start.min(last_row)..=(range.end - 1).min(last_row);
        match merged.last_mut() {
            Some(last) if *range.start() <= last.end() + 1 => {
                *last = *last.start()..=(*last.end()).max(*range.end());
            }
            _ => merged.push(range),
        }
    }
    merged.into()
}

/// The highlighter and the latest highlight state with the text it describes.
#[derive(Clone)]
pub struct SyntaxSnapshot {
    /// Computes highlights from `state`.
    pub highlighter: Arc<dyn Highlighter>,
    /// The parse state for `text`.
    pub state: HighlightState,
    /// The text `state` was computed from; may be older than the model.
    pub text: BufferSnapshot,
}

struct Syntax {
    highlighter: Arc<dyn Highlighter>,
    /// The registry the language was resolved in, to look injected
    /// languages up again by id (Monaco reads a language's configuration
    /// at each use).
    registry: Arc<LanguageRegistry>,
    latest: Option<(HighlightState, BufferSnapshot)>,
    /// How `latest` differs from the parse before it.
    change: Option<Arc<ParseChange>>,
    task: Option<Task<()>>,
    dirty: bool,
}

/// What a parse changed from the parse before it, so what was read from
/// the earlier one can be reused where nothing changed.
pub(crate) struct ParseChange {
    /// The earlier parse.
    pub from: syntax::HighlightStateId,
    /// The parse this describes.
    pub to: syntax::HighlightStateId,
    /// The edits from the earlier parse's text to this one's.
    pub patch: Patch,
    /// The rows of this parse's text whose highlights may have changed
    /// (the [`TextModelEvent::SyntaxUpdated`] ranges).
    pub rows: Arc<[RangeInclusive<u32>]>,
}

/// Per-model options (Monaco `ITextModelUpdateOptions`).
///
/// [`TextModel`] keeps them [validated](Self::validated), as Monaco's
/// `TextModelResolvedOptions` does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelOptions {
    /// Monaco `tabSize`: columns per tab character (default 4, at least 1).
    pub tab_size: u32,
    /// Monaco `indentSize`: columns per indentation level (default 4, at
    /// least 1). With [`indent_size_is_tab_size`](Self::indent_size_is_tab_size)
    /// it's `tab_size`.
    pub indent_size: u32,
    /// Monaco `indentSize: 'tabSize'`: the indentation size follows
    /// `tab_size`, so changing the tab size changes it too (default
    /// `false`). A model created with `detect_indentation` starts with it on,
    /// as in Monaco.
    pub indent_size_is_tab_size: bool,
    /// Monaco `insertSpaces`: indent with spaces instead of tabs (default `true`).
    pub insert_spaces: bool,
    /// Monaco `maxTokenizationLineLength`: longer lines aren't highlighted,
    /// and count as plain text for brackets and indentation (default
    /// 20 000 UTF-16 units).
    pub max_tokenization_line_length: u32,
    /// Monaco `detectIndentation`: when the model is created, `tab_size`,
    /// `indent_size` and `insert_spaces` are guessed from its text, with the
    /// values here as the defaults (default `true`).
    pub detect_indentation: bool,
    /// Monaco `trimAutoWhitespace`: indentation that Enter or Tab inserted
    /// is removed by the next edit if it is still all that's on its line
    /// and that edit is near the cursors (default `true`).
    pub trim_auto_whitespace: bool,
    /// Monaco `largeFileOptimizations`: a model created with more than 20M
    /// characters or 300K lines is never tokenized, and folding, sticky
    /// scroll, code lenses, occurrence highlights, selection highlights
    /// and wrapping are off for it (default `true`). Only the creation
    /// options count (see [`TextModel::is_too_large_for_tokenization`]).
    pub large_file_optimizations: bool,
    /// Monaco `defaultEOL`: the line ending of text without line breaks,
    /// when the model is created or its value set (default CRLF on Windows
    /// and LF elsewhere, as Monaco's model service creates models).
    pub default_eol: LineEnding,
}

impl ModelOptions {
    /// The options as Monaco's `TextModelResolvedOptions` resolves them:
    /// `tab_size` and `indent_size` are at least 1, and
    /// `indent_size_is_tab_size` makes `indent_size` the tab size.
    pub fn validated(&self) -> Self {
        let tab_size = self.tab_size.max(1);
        Self {
            tab_size,
            indent_size: if self.indent_size_is_tab_size {
                tab_size
            } else {
                self.indent_size.max(1)
            },
            ..self.clone()
        }
    }
}

impl Default for ModelOptions {
    fn default() -> Self {
        Self {
            tab_size: 4,
            indent_size: 4,
            indent_size_is_tab_size: false,
            insert_spaces: true,
            max_tokenization_line_length: 20_000,
            detect_indentation: true,
            trim_auto_whitespace: true,
            large_file_optimizations: true,
            // Monaco `DEFAULT_EOL` in `modelService.ts`.
            default_eol: if cfg!(windows) {
                LineEnding::Crlf
            } else {
                LineEnding::Lf
            },
        }
    }
}

/// Why the text changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditKind {
    /// An edit through [`TextModel::edit`] or [`TextModel::edit_from`], including
    /// editing commands.
    Edit,
    /// [`TextModel::undo`].
    Undo,
    /// [`TextModel::redo`].
    Redo,
    /// [`TextModel::set_value`]; undo history was cleared.
    SetValue,
}

/// Events emitted by a [`TextModel`].
#[derive(Clone, Debug)]
pub enum TextModelEvent {
    /// The text or its line ending changed (Monaco `onDidChangeContent`),
    /// from an older version to `version`. `patch` is in byte offsets of the
    /// previous snapshot; it's empty for a line ending change.
    Edited {
        /// The changes, in byte offsets of the previous text.
        patch: Patch,
        /// The changes with positions and inserted text (Monaco
        /// `IModelContentChangedEvent.changes`).
        changes: Arc<[ContentChange]>,
        /// The model's version after the change.
        version: Version,
        /// What caused the change.
        kind: EditKind,
        /// The editor that made the edit, which has already updated its own
        /// cursors. Other editors should transform theirs through `patch`.
        source: Option<EntityId>,
        /// Cursor state to restore for undo/redo (from the editor that made the
        /// original edit).
        restore: Option<TransactionMetadata>,
        /// The model's line ending after the change (Monaco `eol`).
        eol: LineEnding,
        /// Only the line ending changed (Monaco `isEolChange`):
        /// [`TextModel::set_line_ending`], [`TextModel::push_line_ending`],
        /// or undoing or redoing such a step. `changes` then replaces the
        /// whole text with itself, as Monaco's does, and `patch` is empty.
        is_eol_change: bool,
        /// The old ranges (byte offsets of the previous text) of the edits
        /// made with `forceMoveMarkers`: other editors' cursors in or at
        /// the edges of one move past its new text.
        force_move_markers: Arc<[Range<usize>]>,
    },
    /// [`TextModel::update_options`] changed the options (Monaco
    /// `onDidChangeOptions`), and which.
    OptionsChanged(ModelOptionsChange),
    /// [`TextModel::set_language`] changed the language id (Monaco
    /// `onDidChangeLanguage`).
    LanguageChanged {
        /// The previous language id (Monaco `oldLanguage`).
        old_language: Option<SharedString>,
        /// The new language id (Monaco `newLanguage`).
        new_language: Option<SharedString>,
        /// What changed it (Monaco `source`): the one given to
        /// [`TextModel::set_language_from`], else `"api"`, as Monaco's
        /// default.
        source: SharedString,
    },
    /// The language's configuration changed at runtime (Monaco
    /// `onDidChangeLanguageConfiguration`).
    LanguageConfigurationChanged,
    /// The line ending changed: [`TextModel::set_line_ending`],
    /// [`TextModel::push_line_ending`], [`TextModel::set_value`], or undoing
    /// or redoing a step that changed it. Follows the
    /// [`TextModelEvent::Edited`] that reports it.
    LineEndingChanged,
    /// The model got its first editor or lost its last one (Monaco
    /// `onDidChangeAttached`); see [`TextModel::is_attached_to_editor`].
    AttachedChanged,
    /// [`TextModel::set_markers`] changed the markers; setting none where
    /// there were none isn't a change.
    MarkersChanged,
    /// New highlights are available (a background parse finished; Monaco
    /// `onDidChangeTokens`).
    SyntaxUpdated {
        /// The rows whose highlights may have changed (0-based, inclusive),
        /// sorted and apart (Monaco `IModelTokensChangedEvent.ranges`): the
        /// whole text after a first parse, else the edited rows and what
        /// the highlighter says it changed around them (tree-sitter's
        /// changed ranges, the lines a Monarch grammar tokenized again).
        ranges: Arc<[RangeInclusive<u32>]>,
    },
    /// Decorations were added, removed or changed (Monaco
    /// `onDidChangeDecorations`), and what they affect. As in Monaco, an
    /// edit fires it too while the model has decorations, since they move
    /// with the text (affecting the minimap, overview ruler and glyph
    /// margin); a [`TextModel::delta_decorations`] that removes and adds
    /// nothing doesn't.
    DecorationsChanged(DecorationsChange),
    /// Decorations with a [`line_height`](crate::DecorationOptions::line_height)
    /// were added, removed or changed (Monaco `onDidChangeLineHeight`),
    /// before the [`TextModelEvent::DecorationsChanged`] that reports them.
    LineHeightChanged(Arc<[crate::events::LineHeightChange]>),
    /// Decorations with a font were added, removed or changed (Monaco
    /// `onDidChangeFont`), before the
    /// [`TextModelEvent::DecorationsChanged`] that reports them.
    FontChanged(Arc<[crate::events::FontChange]>),
}

/// A text document: buffer, undo history, language and options.
pub struct TextModel {
    /// `$modelN` (Monaco `id`).
    id: SharedString,
    buffer: Buffer,
    options: ModelOptions,
    language_id: Option<SharedString>,
    /// What `language_id` resolved to: its registered language, grammar
    /// or not, else plain text. `None` until first resolved.
    language: Option<Arc<Language>>,
    uri: Option<SharedString>,
    /// `uri`, or `inmemory://model/N` without one (Monaco's
    /// `_associatedResource`).
    resource: SharedString,
    /// Highlighting, for a language with a grammar or highlighter.
    syntax: Option<Syntax>,
    decorations: DecorationSet,
    /// The user chose to keep this model's unusual line terminators
    /// (Monaco's `ignoreUnusualLineTerminators` model property).
    pub(crate) ignore_unusual_line_terminators: bool,
    /// The decorated markers of `resource`.
    pub(crate) markers: Vec<crate::markers::DecoratedMarker>,
    /// Whether `markers` are all of `resource`'s (Monaco
    /// `MarkerDecorations.markerLimit`).
    pub(crate) marker_limit: crate::markers::MarkerLimit,
    /// Set when `language_id` hasn't been resolved against the registry yet.
    language_pending: bool,
    /// Parse the text: set once [`TextModel::ensure_syntax`] runs, when an
    /// editor first shows the model.
    parse_requested: bool,
    /// No language was given: guess one from the uri and first line when
    /// resolved (Monaco `createByFilepathOrFirstLine`).
    guess_language: bool,
    /// The language is guessed, so registering languages guesses again,
    /// until one is set explicitly.
    language_guessed: bool,
    auto_whitespace: AutoWhitespaceLines,
    /// Decided from the creation options and text, then kept (Monaco
    /// `_isTooLargeForTokenization`).
    too_large_for_tokenization: bool,
    /// How many editors show it (Monaco `_attachedEditorCount`).
    attached_editors: usize,
    /// Made for the editor's own use; not in the global registry.
    internal: bool,
    /// Byte ranges whose edges the next edit moves decorations past
    /// (Monaco `forceMoveMarkers`).
    force_move_markers: Vec<Range<usize>>,
    /// Bumped whenever the syntax state changes, to tell when
    /// `skip_spans` is stale.
    syntax_generation: u64,
    /// Strings and comments of the syntax text for bracket matching (see
    /// [`TextModel::bracket_skip_ranges`]).
    skip_spans: std::cell::RefCell<SkipSpans>,
}

/// Rows per block of [`SkipSpans`]. A parse in a small file follows each
/// keystroke, and the bracket highlight then queries the block it dropped
/// again: smaller blocks make that query cheaper, while the scans that
/// visit many blocks (Page Down, a far enclosing pair) cost about the same
/// at 16 rows as at 64 (8 gains nothing more).
pub(crate) const SKIP_BLOCK_ROWS: u32 = 16;
/// More blocks than this (65,536 rows' worth) and [`SkipSpans`] starts over.
const MAX_SKIP_BLOCKS: usize = (65_536 / SKIP_BLOCK_ROWS) as usize;

/// The strings, comments and regexes of a syntax state's text, by block of
/// [`SKIP_BLOCK_ROWS`] rows of that text: bracket matching asks for the
/// same rows on every cursor move, and while typing the syntax text lags
/// the model's, so the blocks outlive edits, and a parse keeps the ones
/// it leaves alone ([`SkipSpans::carry_over`]).
#[derive(Default)]
struct SkipSpans {
    /// The syntax generation and tokenized line length the blocks are for.
    key: (u64, u32),
    blocks: std::collections::HashMap<u32, Vec<Range<usize>>>,
    /// Ranges of the syntax text that aren't one block, by start and end:
    /// a model block after an inserted or removed line break while the
    /// syntax lags. Dropped at each parse.
    shifted: std::collections::HashMap<(usize, usize), Vec<Range<usize>>>,
}

impl SkipSpans {
    /// Moves the blocks of syntax generation `generation`, for the text
    /// `old`, over to the parse `key` of `new` (`patch` being the edits
    /// from `old` to `new`), where they stay exactly what a query of the
    /// new syntax would give: a block and its spans that no edit touches,
    /// that is the same block of rows of `new`, on rows whose tokens the
    /// parse didn't change (`changed_rows`, rows of `new`). Typing in a
    /// small file reparses after every keystroke, and bracket matching
    /// would otherwise query every block it visits again each time.
    fn carry_over(
        &mut self,
        generation: u64,
        key: (u64, u32),
        old: &Rope,
        new: &Rope,
        patch: &Patch,
        changed_rows: &[RangeInclusive<u32>],
    ) {
        self.shifted.clear();
        if self.key != (generation, key.1) {
            self.key = key;
            self.blocks.clear();
            return;
        }
        self.key = key;
        let edits = patch.edits();
        self.blocks.retain(|&block, spans| {
            let Some(range) = block_range(old, block) else {
                return false;
            };
            // The block and its spans, which may reach past it.
            let hull = spans.iter().fold(range.clone(), |hull, span| {
                hull.start.min(span.start)..hull.end.max(span.end)
            });
            if edits
                .iter()
                .any(|edit| edit.old.start <= hull.end && edit.old.end >= hull.start)
            {
                return false;
            }
            let delta: isize = edits
                .iter()
                .take_while(|edit| edit.old.end < hull.start)
                .map(|edit| edit.new.len() as isize - edit.old.len() as isize)
                .sum();
            let shift = |offset: usize| offset.saturating_add_signed(delta);
            if skip_block(new, &(shift(range.start)..shift(range.end))) != Some(block) {
                return false;
            }
            let rows = new.offset_to_point(shift(hull.start)).row
                ..=new.offset_to_point(shift(hull.end).min(new.len())).row;
            if changed_rows
                .iter()
                .any(|changed| changed.start() <= rows.end() && rows.start() <= changed.end())
            {
                return false;
            }
            for span in spans.iter_mut() {
                *span = shift(span.start)..shift(span.end);
            }
            true
        });
    }
}

/// The line heights and fonts a decorations change changes (Monaco's
/// `recordLineAffectedByLineHeightChange` and
/// `recordLineAffectedByFontChange`), reported before its
/// [`TextModelEvent::DecorationsChanged`].
#[derive(Default)]
struct LayoutChanges {
    heights: Vec<crate::events::LineHeightChange>,
    fonts: Vec<crate::events::FontChange>,
}

impl LayoutChanges {
    /// Whether a decoration with `options` changes line heights or fonts.
    fn affects(options: &DecorationOptions) -> bool {
        options.line_height.is_some() || options.has_font()
    }

    /// Notes decoration `id` at `range`, with `options`, added (`now`) or
    /// removed, on behalf of `owner` (Monaco records the change's owner).
    fn note(
        &mut self,
        model: &TextModel,
        owner: Option<EntityId>,
        id: DecorationId,
        range: &Range<usize>,
        options: &DecorationOptions,
        now: bool,
    ) {
        if !Self::affects(options) {
            return;
        }
        let row = model.buffer.rope().offset_to_point(range.start).row;
        if let Some(height) = options.line_height {
            self.heights.push(crate::events::LineHeightChange {
                owner,
                decoration_id: id,
                row,
                line_height: now.then_some(height),
            });
        }
        if options.has_font() {
            let change = crate::events::FontChange { owner, row };
            // Monaco keeps a set.
            if !self.fonts.contains(&change) {
                self.fonts.push(change);
            }
        }
    }

    fn emit(self, cx: &mut Context<TextModel>) {
        if !self.heights.is_empty() {
            cx.emit(TextModelEvent::LineHeightChanged(self.heights.into()));
        }
        if !self.fonts.is_empty() {
            cx.emit(TextModelEvent::FontChanged(self.fonts.into()));
        }
    }
}

/// Monaco `TextModel.LARGE_FILE_SIZE_THRESHOLD`, in characters.
const LARGE_FILE_SIZE_THRESHOLD: usize = 20 * 1024 * 1024;
/// Monaco `TextModel.LARGE_FILE_LINE_COUNT_THRESHOLD`.
const LARGE_FILE_LINE_COUNT_THRESHOLD: u32 = 300 * 1000;

impl EventEmitter<TextModelEvent> for TextModel {}

impl TextModel {
    /// A model holding `text`, with default options and no language or uri. Line
    /// breaks are normalized to `\n` and the original line ending is detected
    /// (LF when there are none); a leading byte order mark is stripped.
    pub fn new(text: &str) -> Self {
        let (id, resource) = next_model_id();
        Self {
            id,
            buffer: Buffer::new(text),
            options: ModelOptions::default(),
            language_id: None,
            language: None,
            uri: None,
            resource,
            syntax: None,
            decorations: DecorationSet::default(),
            ignore_unusual_line_terminators: false,
            markers: Vec::new(),
            marker_limit: Default::default(),
            // Plain text, resolved when created (once `init` has run).
            language_pending: true,
            parse_requested: false,
            guess_language: false,
            language_guessed: false,
            auto_whitespace: AutoWhitespaceLines::default(),
            too_large_for_tokenization: false,
            attached_editors: 0,
            internal: false,
            force_move_markers: Vec::new(),
            syntax_generation: 0,
            skip_spans: Default::default(),
        }
        .with_options(ModelOptions::default())
    }

    /// A model holding an already built [`Buffer`]. Building the rope is the
    /// expensive part of opening a document, so callers can do it off the UI
    /// thread and hand the result to the main thread.
    pub fn from_buffer(buffer: Buffer) -> Self {
        let (id, resource) = next_model_id();
        Self {
            id,
            buffer,
            options: ModelOptions::default(),
            language_id: None,
            language: None,
            uri: None,
            resource,
            syntax: None,
            decorations: DecorationSet::default(),
            ignore_unusual_line_terminators: false,
            markers: Vec::new(),
            marker_limit: Default::default(),
            language_pending: true,
            parse_requested: false,
            guess_language: false,
            language_guessed: false,
            auto_whitespace: AutoWhitespaceLines::default(),
            too_large_for_tokenization: false,
            attached_editors: 0,
            internal: false,
            force_move_markers: Vec::new(),
            syntax_generation: 0,
            skip_spans: Default::default(),
        }
        .with_options(ModelOptions::default())
    }

    /// A model for the editor's own use (a widget's input, a placeholder):
    /// left out of [`crate::models`] and [`crate::on_did_create_model`], as
    /// Monaco's widget inputs aren't models at all.
    pub(crate) fn new_internal(text: &str) -> Self {
        Self {
            internal: true,
            ..Self::new(text)
        }
    }

    /// Whether the editor made this model for its own use.
    pub(crate) fn is_internal(&self) -> bool {
        self.internal
    }

    /// The model's unique id, `$model1`, `$model2`, … in creation order
    /// (Monaco `ITextModel.id`). The number is the one in the
    /// `inmemory://model/N` uri of a model without one.
    pub fn id(&self) -> &SharedString {
        &self.id
    }

    /// Sets the creation options (Monaco `createModel`'s options): with
    /// `detect_indentation`, the indentation is guessed from the text, with
    /// `options` as the defaults.
    ///
    /// Like Monaco's creation options, `large_file_optimizations` decides
    /// here, once, whether the model is too large to tokenize, and
    /// `default_eol` is the line ending when the text has no line breaks.
    pub fn with_options(mut self, options: ModelOptions) -> Self {
        self.options = options.validated();
        let rope = self.buffer.rope();
        self.too_large_for_tokenization = self.options.large_file_optimizations
            && (rope.len_utf16().0 > LARGE_FILE_SIZE_THRESHOLD
                || rope.line_count() > LARGE_FILE_LINE_COUNT_THRESHOLD);
        if rope.line_count() == 1 {
            self.buffer.set_line_ending(self.options.default_eol);
        }
        if self.options.detect_indentation {
            let guessed = text::guess_indentation(
                self.buffer.rope(),
                self.options.tab_size,
                self.options.insert_spaces,
            );
            self.options.insert_spaces = guessed.insert_spaces;
            self.options.tab_size = guessed.tab_size;
            // Monaco: `indentSize: 'tabSize'`.
            self.options.indent_size_is_tab_size = true;
            self.options = self.options.validated();
        }
        self
    }

    /// Guesses the indentation from the text and applies it (Monaco
    /// `ITextModel.detectIndentation`), falling back to the given defaults.
    pub fn detect_indentation(
        &mut self,
        default_insert_spaces: bool,
        default_tab_size: u32,
        cx: &mut Context<Self>,
    ) {
        let guessed =
            text::guess_indentation(self.buffer.rope(), default_tab_size, default_insert_spaces);
        let options = ModelOptions {
            insert_spaces: guessed.insert_spaces,
            tab_size: guessed.tab_size,
            // Monaco: "guess indentSize independent of tabSize" is a TODO.
            indent_size: guessed.tab_size,
            indent_size_is_tab_size: false,
            ..self.options.clone()
        };
        self.update_options(options, cx);
    }

    /// Sets the language id, resolved against the registry when the model is
    /// created (see [`TextModel::resolve_language`]). A MIME type works
    /// too, as in Monaco's `createModel`: the model then gets its
    /// language's id, as it does for a language's name, alias or extension. An id that isn't registered yet gives plain text
    /// until it is (see [`register_language`](crate::register_language)).
    pub fn with_language(mut self, language_id: impl Into<SharedString>) -> Self {
        self.language_id = Some(language_id.into());
        self.language_pending = true;
        self.guess_language = false;
        self.language_guessed = false;
        self
    }

    /// Identifies the document for providers (Monaco model uris).
    ///
    /// Without a language, the model's language is then guessed from the
    /// uri's file name and the first line when it's resolved, as Monaco's
    /// `createModel` does (see
    /// [`LanguageRegistry::language_for_path_or_first_line`]), and guessed
    /// again when languages are registered, until one is set.
    pub fn with_uri(mut self, uri: impl Into<SharedString>) -> Self {
        let uri = uri.into();
        self.resource = crate::normalize_uri(&uri).into();
        self.uri = Some(uri);
        if self.language_id.is_none() {
            self.language_pending = true;
            self.guess_language = true;
            self.language_guessed = true;
        }
        self
    }

    /// The uri set with [`TextModel::with_uri`].
    pub fn uri(&self) -> Option<&SharedString> {
        self.uri.as_ref()
    }

    /// The model's uri as Monaco has it (`ITextModel.uri.toString()`): the
    /// one set with [`TextModel::with_uri`] in
    /// [`normalize_uri`](crate::normalize_uri)'s form (`file:///a b` is
    /// `file:///a%20b`), else `inmemory://model/N`, unique to the model. Markers are kept by it, so a model without a uri has its
    /// markers reported by [`on_did_change_markers`](crate::on_did_change_markers)
    /// and found by [`model_markers`](crate::model_markers), and
    /// [`model_for_uri`] finds the model by it.
    pub fn resource(&self) -> &SharedString {
        &self.resource
    }

    /// Whether `uri` names this model: a location without a uri does, and
    /// one whose normalized uri is the [`TextModel::resource`] (Monaco
    /// compares `URI.toString()`s).
    pub(crate) fn is_at(&self, uri: Option<&str>) -> bool {
        uri.is_none_or(|uri| {
            uri == self.resource.as_ref() || crate::normalize_uri(uri) == self.resource
        })
    }

    /// What language feature providers see about this model.
    pub fn provider_context(&self) -> crate::providers::ProviderContext {
        crate::providers::ProviderContext {
            uri: self.uri.clone(),
            resource: self.resource.clone(),
            language_id: self.language_id.clone(),
            snapshot: self.buffer.snapshot(),
        }
    }

    /// The underlying text buffer.
    pub fn buffer(&self) -> &Buffer {
        &self.buffer
    }

    /// An immutable snapshot of the current text.
    pub fn snapshot(&self) -> BufferSnapshot {
        self.buffer.snapshot()
    }

    /// The current version; it changes with every edit, undo and redo.
    pub fn version(&self) -> Version {
        self.buffer.version()
    }

    /// The text with the model's line ending (Monaco `getValue()`).
    pub fn text(&self) -> String {
        self.buffer.text()
    }

    /// The line ending [`TextModel::text`] joins lines with.
    pub fn line_ending(&self) -> LineEnding {
        self.buffer.line_ending()
    }

    /// Sets the line ending [`TextModel::text`] joins lines with (Monaco
    /// `setEOL`). If it differs, that's a new version, reported as Monaco
    /// does: [`TextModelEvent::Edited`] with `is_eol_change` (an empty patch,
    /// and a change replacing the whole text with itself), then
    /// [`TextModelEvent::LineEndingChanged`]. The stored text is unchanged,
    /// and this isn't an undo step: see [`TextModel::push_line_ending`].
    pub fn set_line_ending(&mut self, line_ending: LineEnding, cx: &mut Context<Self>) {
        let old = self.buffer.line_ending();
        if self.buffer.set_eol(line_ending) {
            self.emit_eol_change(old, EditKind::Edit, None, cx);
        }
    }

    /// Sets the line ending as an undo step (Monaco `pushEOL`), reported as
    /// [`TextModel::set_line_ending`] reports it. Like an edit, it joins the
    /// open undo step (one not ended by [`TextModel::push_stack_element`],
    /// or a transaction), else it's its own; undoing it restores the
    /// previous line ending.
    pub fn push_line_ending(&mut self, line_ending: LineEnding, cx: &mut Context<Self>) {
        let old = self.buffer.line_ending();
        if self.buffer.push_line_ending(line_ending) {
            self.emit_eol_change(old, EditKind::Edit, None, cx);
        }
    }

    /// Reports a line ending change from `old` (Monaco `setEOL`'s event: the
    /// whole text replaced with itself, `isEolChange`).
    fn emit_eol_change(
        &mut self,
        old: LineEnding,
        kind: EditKind,
        restore: Option<TransactionMetadata>,
        cx: &mut Context<Self>,
    ) {
        cx.emit(TextModelEvent::Edited {
            patch: Patch::default(),
            changes: vec![eol_change(self.buffer.rope(), old)].into(),
            version: self.buffer.version(),
            kind,
            source: None,
            restore,
            eol: self.buffer.line_ending(),
            is_eol_change: true,
            force_move_markers: Arc::default(),
        });
        cx.emit(TextModelEvent::LineEndingChanged);
        cx.notify();
    }

    /// Whether an editor shows the model (Monaco `isAttachedToEditor`).
    pub fn is_attached_to_editor(&self) -> bool {
        self.attached_editors > 0
    }

    /// How many editors show the model (Monaco `getAttachedEditorCount`).
    pub fn attached_editor_count(&self) -> usize {
        self.attached_editors
    }

    /// An editor started showing the model (Monaco `onBeforeAttached`).
    pub(crate) fn attach_editor(&mut self, cx: &mut Context<Self>) {
        self.attached_editors += 1;
        if self.attached_editors == 1 {
            cx.emit(TextModelEvent::AttachedChanged);
        }
    }

    /// An editor stopped showing the model (Monaco `onBeforeDetached`).
    pub(crate) fn detach_editor(&mut self, cx: &mut Context<Self>) {
        self.attached_editors = self.attached_editors.saturating_sub(1);
        if self.attached_editors == 0 {
            cx.emit(TextModelEvent::AttachedChanged);
        }
    }

    /// Whether the model was too large to tokenize when created, with
    /// [`ModelOptions::large_file_optimizations`] (Monaco
    /// `isTooLargeForTokenization`). Such a model has no syntax
    /// highlighting, folding, sticky scroll, code lenses, occurrence or
    /// selection highlights, or wrapping.
    pub fn is_too_large_for_tokenization(&self) -> bool {
        self.too_large_for_tokenization
    }

    /// Whether lines of 10 000 UTF-16 units or more hold most of the text
    /// (Monaco `isDominatedByLongLines`). Never for a model too large to
    /// tokenize. Optimized for screen readers, such a model wraps.
    pub fn is_dominated_by_long_lines(&self) -> bool {
        /// Monaco `LONG_LINE_BOUNDARY`.
        const LONG_LINE_BOUNDARY: u32 = 10_000;
        if self.too_large_for_tokenization {
            return false;
        }
        let rope = self.buffer.rope();
        // A char is at most two UTF-16 units.
        if rope.summary().longest_row_chars.saturating_mul(2) < LONG_LINE_BOUNDARY {
            return false;
        }
        let (mut short, mut long) = (0u64, 0u64);
        for row in 0..rope.line_count() {
            let len = rope.line_len_utf16(row);
            if len >= LONG_LINE_BOUNDARY {
                long += len as u64;
            } else {
                short += len as u64;
            }
        }
        long > short
    }

    /// The model options.
    pub fn options(&self) -> &ModelOptions {
        &self.options
    }

    /// The line length (UTF-16 units) from which lines are untokenized:
    /// [`ModelOptions::max_tokenization_line_length`], or none (`u32::MAX`)
    /// with a highlighter that has no limit, as Monaco's `setTokensProvider`
    /// and `registerTokensProviderFactory` tokenizers.
    pub(crate) fn tokenization_line_limit(&self) -> u32 {
        match &self.syntax {
            Some(syntax) if !syntax.highlighter.limits_line_length() => u32::MAX,
            _ => self.options.max_tokenization_line_length,
        }
    }

    /// Replaces the options, [validated](ModelOptions::validated), emitting
    /// [`TextModelEvent::OptionsChanged`] if they differ.
    pub fn update_options(&mut self, options: ModelOptions, cx: &mut Context<Self>) {
        let options = options.validated();
        if self.options != options {
            let old = &self.options;
            let change = ModelOptionsChange {
                tab_size: old.tab_size != options.tab_size,
                indent_size: old.indent_size != options.indent_size
                    || old.indent_size_is_tab_size != options.indent_size_is_tab_size,
                insert_spaces: old.insert_spaces != options.insert_spaces,
                trim_auto_whitespace: old.trim_auto_whitespace != options.trim_auto_whitespace,
            };
            let retokenize = old.max_tokenization_line_length
                != options.max_tokenization_line_length
                && self.syntax.as_ref().is_some_and(|syntax| {
                    syntax::MonarchHighlighter::downcast(&*syntax.highlighter).is_some()
                });
            self.options = options;
            // Monaco's Monarch tokenizer reads `maxTokenizationLineLength`;
            // here the model's highlighter takes it, so it's made again.
            if retokenize {
                self.refresh_highlighter(cx);
            }
            cx.emit(TextModelEvent::OptionsChanged(change));
            cx.notify();
        }
    }

    /// The model's language id (Monaco `getLanguageId`): the one set with
    /// [`TextModel::with_language`] or [`TextModel::set_language`], or
    /// guessed from the uri, once resolved (see
    /// [`TextModel::resolve_language`]). A MIME type, or a language's name,
    /// alias or extension, gives that language's id, and a model without a
    /// language is `plaintext`. An id that isn't registered is kept (Monaco
    /// reports `plaintext`), so the model takes the language when it's
    /// registered. `None` before the model is resolved.
    pub fn language_id(&self) -> Option<&SharedString> {
        self.language_id.as_ref()
    }

    /// The resolved language: the registered language of
    /// [`language_id`](Self::language_id), with or without a grammar, else
    /// plain text (Monaco's `plaintext`, see [`Language::plain_text`]), as
    /// for a model without a language. `None` until the model is resolved
    /// (see [`TextModel::resolve_language`]).
    pub fn language(&self) -> Option<&Arc<Language>> {
        self.language.as_ref()
    }

    /// Changes the language id (Monaco `setModelLanguage`), resolving it right away
    /// and emitting [`TextModelEvent::LanguageChanged`] (and the global
    /// [`on_did_change_model_language`](crate::on_did_change_model_language))
    /// if it differs. A MIME type gives its language's id, as in Monaco.
    pub fn set_language(&mut self, language_id: Option<SharedString>, cx: &mut Context<Self>) {
        self.set_language_from("api", language_id, cx);
    }

    /// [`TextModel::set_language`] on behalf of `source` (Monaco
    /// `setLanguage(languageId, source)`), which the
    /// [`TextModelEvent::LanguageChanged`] reports.
    pub fn set_language_from(
        &mut self,
        source: impl Into<SharedString>,
        language_id: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.language_guessed = false;
        if self.language_id != language_id {
            let old_language = std::mem::replace(&mut self.language_id, language_id);
            self.language_pending = true;
            self.ensure_syntax(cx);
            // A MIME type of the language it had.
            if self.language_id == old_language {
                return;
            }
            cx.emit(TextModelEvent::LanguageChanged {
                old_language: old_language.clone(),
                new_language: self.language_id.clone(),
                source: source.into(),
            });
            crate::registry::model_language_changed(cx.weak_entity(), old_language, cx);
            cx.notify();
        }
    }

    /// Resolves a pending language id (see
    /// [`TextModel::resolve_language`]) and starts parsing, if the model
    /// hasn't been parsed yet. Editors call this when they start showing
    /// the model.
    pub fn ensure_syntax(&mut self, cx: &mut Context<Self>) {
        self.parse_requested = true;
        self.resolve_language(cx);
        if self
            .syntax
            .as_ref()
            .is_some_and(|syntax| syntax.latest.is_none() && syntax.task.is_none())
        {
            self.reparse(cx);
        }
    }

    /// Resolves a pending language id against the global registry, as
    /// Monaco's `TextModel` does when it's created: guesses it from the uri
    /// and first line when none was given, takes the registered language
    /// (`plaintext` without one), and requests its features, running its
    /// [`on_language`](crate::on_language) callbacks. Models resolve when
    /// they're created once [`crate::init`] has run, and in
    /// [`create_model`] and [`register_model`]; parsing waits until an
    /// editor shows them (see [`TextModel::ensure_syntax`]).
    pub fn resolve_language(&mut self, cx: &mut Context<Self>) {
        if !self.language_pending {
            return;
        }
        self.language_pending = false;
        let registry = language_registry(cx);
        if std::mem::take(&mut self.guess_language) && self.language_id.is_none() {
            self.language_id = self.guessed_language_id(&registry);
        }
        // The editor's own inputs stand in for Monaco's HTML inputs, which
        // don't auto-close or match brackets: no plain text for them.
        if self.internal && self.language_id.is_none() {
            self.syntax = None;
            self.language = None;
            return;
        }
        let (language_id, language) = resolve_language(&registry, self.language_id.as_ref());
        crate::languages::language_requested(&language_id, cx);
        self.language_id = Some(language_id);
        // The configuration applies with or without a grammar (Monaco's
        // `LanguageConfigurationRegistry` doesn't need a tokenizer).
        self.syntax = language.has_highlighter().then(|| Syntax {
            highlighter: match &language.highlighter {
                Some(factory) => with_line_length_limit(
                    factory(&language, &registry),
                    self.options.max_tokenization_line_length,
                ),
                None => Arc::new(TreeSitterHighlighter::new(
                    language.clone(),
                    registry.clone(),
                )),
            },
            registry,
            latest: None,
            change: None,
            task: None,
            dirty: false,
        });
        self.syntax_generation += 1;
        self.language = Some(language);
        self.reparse(cx);
    }

    /// The language guessed from the uri and first line.
    fn guessed_language_id(&self, registry: &LanguageRegistry) -> Option<SharedString> {
        guess_language_id(registry, self.uri.as_deref(), &self.buffer.rope().line(0))
    }

    /// Resolves the language again after languages were registered (Monaco's
    /// `LanguageSelection`, re-evaluated when registrations change): a model
    /// whose id wasn't registered, or whose guessed language changes, gets
    /// the new language, emitting [`TextModelEvent::LanguageChanged`] if its
    /// id changes and [`TextModelEvent::LanguageConfigurationChanged`]
    /// otherwise. Models that haven't resolved their language yet, and
    /// those whose language is unchanged, are left alone.
    pub(crate) fn languages_changed(&mut self, cx: &mut Context<Self>) {
        if self.language_pending {
            return;
        }
        let registry = language_registry(cx);
        let id = if self.language_guessed {
            self.guessed_language_id(&registry)
        } else {
            self.language_id.clone()
        };
        let (id, language) = resolve_language(&registry, id.as_ref());
        if self.language_id.as_ref() == Some(&id)
            && self
                .language
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &language))
        {
            return;
        }
        let old_language = self.language_id.replace(id);
        self.language_pending = true;
        self.resolve_language(cx);
        if self.language_id == old_language {
            cx.emit(TextModelEvent::LanguageConfigurationChanged);
        } else {
            // Monaco's `LanguageSelection.onDidChange` sets it with no
            // source: `'api'`.
            cx.emit(TextModelEvent::LanguageChanged {
                old_language: old_language.clone(),
                new_language: self.language_id.clone(),
                source: "api".into(),
            });
            crate::registry::model_language_changed(cx.weak_entity(), old_language, cx);
        }
        cx.notify();
    }

    /// Resolves the language again after its configuration changed (see
    /// [`set_language_configuration`](crate::set_language_configuration)),
    /// emitting [`TextModelEvent::LanguageConfigurationChanged`].
    pub(crate) fn refresh_language(&mut self, cx: &mut Context<Self>) {
        self.language_pending = true;
        self.resolve_language(cx);
        cx.emit(TextModelEvent::LanguageConfigurationChanged);
        cx.notify();
    }

    /// Resolves the highlighter again after the language's changed (see
    /// [`set_monarch_tokens_provider`](crate::set_monarch_tokens_provider)),
    /// re-tokenizing from scratch. Models that haven't resolved their
    /// language yet pick it up when they do.
    pub(crate) fn refresh_highlighter(&mut self, cx: &mut Context<Self>) {
        if self.language_pending {
            return;
        }
        self.language_pending = true;
        self.resolve_language(cx);
        cx.notify();
    }

    /// What the latest parse changed from the one before it, if it was
    /// parsed from it.
    pub(crate) fn parse_change(&self) -> Option<Arc<ParseChange>> {
        self.syntax.as_ref()?.change.clone()
    }

    /// The latest highlight state, if the model has a grammar and a parse has
    /// finished. Its text may lag behind the model while a reparse runs.
    pub fn syntax_snapshot(&self) -> Option<SyntaxSnapshot> {
        let syntax = self.syntax.as_ref()?;
        let (state, text) = syntax.latest.clone()?;
        Some(SyntaxSnapshot {
            highlighter: syntax.highlighter.clone(),
            state,
            text,
        })
    }

    /// The innermost highlight capture name at byte `offset` of the current
    /// text (e.g. `string`, `comment.documentation`), using the latest syntax
    /// state mapped through any pending edits.
    pub fn highlight_name_at(&self, offset: usize) -> Option<Arc<str>> {
        let syntax = self.syntax_snapshot()?;
        // Monaco leaves long lines untokenized.
        let row = self
            .buffer
            .rope()
            .offset_to_point(offset.min(self.buffer.len()))
            .row;
        if self.buffer.rope().line_len_utf16(row) >= self.tokenization_line_limit() {
            return None;
        }
        let offset = if syntax.text.version() == self.buffer.version() {
            offset
        } else {
            self.buffer
                .edits_since(syntax.text.version())
                .invert()
                .transform_offset(offset, text::Bias::Left)
        };
        let end = (offset + 1).min(syntax.text.len());
        syntax
            .highlighter
            .highlights(&syntax.state, syntax.text.rope(), offset..end)
            .into_iter()
            .find(|span| span.range.start <= offset && offset < span.range.end)
            .map(|span| span.highlight.name())
    }

    /// Byte ranges of strings, comments and regexes intersecting `range`
    /// (Monaco's tokens that bracket matching skips, `ignoreBracketsInToken`),
    /// from one highlights query.
    pub fn string_and_comment_ranges(&self, range: Range<usize>) -> Vec<Range<usize>> {
        self.standard_token_spans(range)
            .into_iter()
            .map(|(range, _)| range)
            .collect()
    }

    /// [`TextModel::string_and_comment_ranges`] for bracket matching, the
    /// same in every state: a range that is (or, while the syntax lags
    /// the text, maps back to exactly) one block of [`SKIP_BLOCK_ROWS`]
    /// rows of the syntax text takes that block's strings and comments,
    /// kept while a parse leaves them alone (see [`SkipSpans::carry_over`]).
    /// Typing within a block leaves every block mapping back to one;
    /// inserted or removed line breaks shift the later ones until the next
    /// parse, which are kept by the range they map back to until then.
    pub(crate) fn bracket_skip_ranges(&self, range: Range<usize>) -> Vec<Range<usize>> {
        let Some(syntax) = self.syntax_snapshot() else {
            return Vec::new();
        };
        let limit = self.tokenization_line_limit();
        let patch = (syntax.text.version() != self.buffer.version())
            .then(|| self.buffer.edits_since(syntax.text.version()));
        let old_range = match &patch {
            Some(patch) => {
                let inverse = patch.invert();
                inverse.transform_offset(range.start, text::Bias::Left)
                    ..inverse.transform_offset(range.end, text::Bias::Right)
            }
            None => range,
        };
        // Spans of the syntax text to the model's, as `standard_token_spans`.
        let map = |spans: &mut dyn Iterator<Item = Range<usize>>| -> Vec<Range<usize>> {
            match &patch {
                Some(patch) => spans
                    .filter_map(|range| {
                        let start = patch.transform_offset(range.start, text::Bias::Right);
                        let end = patch.transform_offset(range.end, text::Bias::Left);
                        (start < end).then_some(start..end)
                    })
                    .collect(),
                None => spans.collect(),
            }
        };
        let rope = syntax.text.rope();
        let mut cache = self.skip_spans.borrow_mut();
        let key = (self.syntax_generation, limit);
        if cache.key != key || cache.blocks.len() + cache.shifted.len() > MAX_SKIP_BLOCKS {
            cache.key = key;
            cache.blocks.clear();
            cache.shifted.clear();
        }
        let query = || {
            old_token_spans(&syntax, old_range.clone(), limit)
                .map(|(range, _)| range)
                .collect()
        };
        let spans = match skip_block(rope, &old_range) {
            Some(block) => cache.blocks.entry(block).or_insert_with(query),
            None => cache
                .shifted
                .entry((old_range.start, old_range.end))
                .or_insert_with(query),
        };
        map(&mut spans.iter().cloned())
    }

    /// Byte ranges of strings, comments and regexes intersecting `range`
    /// with their standard token types, from one highlights query. Text
    /// between them is [`StandardTokenType::Other`](crate::cursor::StandardTokenType::Other).
    pub(crate) fn standard_token_spans(
        &self,
        range: Range<usize>,
    ) -> Vec<(Range<usize>, crate::cursor::StandardTokenType)> {
        let Some(syntax) = self.syntax_snapshot() else {
            return Vec::new();
        };
        let patch = (syntax.text.version() != self.buffer.version())
            .then(|| self.buffer.edits_since(syntax.text.version()));
        let old_range = match &patch {
            Some(patch) => {
                let inverse = patch.invert();
                inverse.transform_offset(range.start, text::Bias::Left)
                    ..inverse.transform_offset(range.end, text::Bias::Right)
            }
            None => range,
        };
        old_token_spans(&syntax, old_range, self.tokenization_line_limit())
            .filter_map(|(range, kind)| match &patch {
                Some(patch) => {
                    let start = patch.transform_offset(range.start, text::Bias::Right);
                    let end = patch.transform_offset(range.end, text::Bias::Left);
                    (start < end).then_some((start..end, kind))
                }
                None => Some((range, kind)),
            })
            .collect()
    }

    /// Monaco `isModelDecorationVisible`: a decoration with
    /// `hide_in_comment_tokens` (`hide_in_string_tokens`) whose range lies
    /// in comment (string) tokens isn't drawn.
    pub fn is_decoration_visible(&self, decoration: &Decoration) -> bool {
        use crate::cursor::StandardTokenType;
        let options = &decoration.options;
        if !options.hide_in_comment_tokens && !options.hide_in_string_tokens {
            return true;
        }
        let range = decoration.range.clone();
        // The tokens of the range's whole lines.
        let rope = self.buffer.rope();
        let lines = {
            let (start, end) = (
                rope.offset_to_point(range.start.min(rope.len())),
                rope.offset_to_point(range.end.min(rope.len())),
            );
            rope.point_to_offset(text::Point::new(start.row, 0))
                ..rope.point_to_offset(text::Point::new(end.row, rope.line_len(end.row)))
        };
        let spans = self.standard_token_spans(lines);
        let in_tokens = |kind: StandardTokenType| {
            tokens_in_range_are(self.buffer.rope(), &spans, range.clone(), kind)
        };
        !(options.hide_in_comment_tokens && in_tokens(StandardTokenType::Comment)
            || options.hide_in_string_tokens && in_tokens(StandardTokenType::String))
    }

    /// The language at byte `offset` (as Monaco's `getLanguageIdAtPosition`,
    /// which is [`TextModel::language_id_at_position`]): the innermost
    /// injected language there (e.g. Rust in a Markdown code fence,
    /// JavaScript in an HTML `<script>`), or the model's language. Hidden
    /// helper languages such as `markdown_inline` are skipped.
    pub fn language_at(&self, offset: usize) -> Option<Arc<Language>> {
        let model_language = self.language().cloned();
        let Some(syntax) = self.syntax_snapshot() else {
            return model_language;
        };
        let offset = if syntax.text.version() == self.buffer.version() {
            offset
        } else {
            self.buffer
                .edits_since(syntax.text.version())
                .invert()
                .transform_offset(offset, text::Bias::Left)
        };
        if let Some(monarch) = syntax.state.downcast_ref::<syntax::MonarchHighlightState>() {
            // A Monarch grammar's embedded language (`nextEmbedded`).
            let point = syntax.text.rope().offset_to_point(offset);
            return monarch
                .language_at(point.row as usize, point.column as usize)
                .and_then(|id| {
                    syntax::MonarchHighlighter::downcast(&*syntax.highlighter)?
                        .registry()?
                        .language_for_id(&id)
                })
                .or(model_language);
        }
        let Some(tree) = syntax.state.syntax() else {
            return model_language;
        };
        tree.layers()
            .iter()
            .filter(|layer| {
                !layer.language.hidden
                    && layer
                        .ranges
                        .iter()
                        .any(|r| r.start <= offset && offset <= r.end)
            })
            .max_by_key(|layer| layer.depth)
            .map(|layer| self.current_language(&layer.language))
            .or(model_language)
    }

    /// `language` as registered now: an injection layer keeps the
    /// [`Language`] it was parsed with, while Monaco looks a language's
    /// configuration up by id at each use, so a
    /// [`set_language_configuration`](crate::set_language_configuration)
    /// or re-registration applies to embedded regions at once.
    fn current_language(&self, language: &Arc<Language>) -> Arc<Language> {
        self.syntax
            .as_ref()
            .and_then(|syntax| syntax.registry.language_for_id(&language.id))
            .unwrap_or_else(|| language.clone())
    }

    /// The languages of `row`'s characters, as runs of byte columns with
    /// their language (Monaco's line tokens grouped by `getLanguageId`):
    /// embedded languages where [`TextModel::language_at`] finds them, the
    /// model's elsewhere. A character belongs to the innermost layer that
    /// contains it, a layer's end being outside it. An empty line, or one
    /// too long to tokenize, is one run.
    pub(crate) fn line_language_runs(&self, row: u32) -> Vec<LanguageRun> {
        let model_language = self.language().cloned();
        let rope = self.buffer.rope();
        let line_len = rope.line_len(row) as usize;
        let single = |language: Option<Arc<Language>>| {
            vec![LanguageRun {
                columns: 0..line_len,
                language,
            }]
        };
        let Some(syntax) = self.syntax_snapshot() else {
            return single(model_language);
        };
        if rope.line_len_utf16(row) >= self.tokenization_line_limit() {
            return single(model_language);
        }
        // Without embedded languages anywhere, the line is the model's
        // language: skip mapping offsets back to the syntax state's text
        // (an inverted patch, built on every keystroke otherwise).
        let monarch = syntax.state.downcast_ref::<syntax::MonarchHighlightState>();
        let highlighter = syntax::MonarchHighlighter::downcast(&*syntax.highlighter);
        if monarch.is_some()
            && let Some(highlighter) = highlighter
            && !highlighter.tokenizer().uses_embedded_languages()
            && model_language
                .as_ref()
                .is_some_and(|l| *l.id == *highlighter.tokenizer().language_id())
        {
            return single(model_language);
        }
        // Likewise when every embedded layer is the model's own language
        // (Rust in Rust macros).
        if monarch.is_none()
            && syntax.state.syntax().is_none_or(|tree| {
                tree.injected_languages()
                    .iter()
                    .all(|language| model_language.as_ref().is_some_and(|l| l.id == language.id))
            })
        {
            return single(model_language);
        }
        let line_start = rope.point_to_offset(text::Point::new(row, 0));
        // Offsets in the text the syntax state was computed for.
        let inverse = (syntax.text.version() != self.buffer.version())
            .then(|| self.buffer.edits_since(syntax.text.version()).invert());
        let old = |offset: usize| match &inverse {
            Some(patch) => patch.transform_offset(offset, text::Bias::Left),
            None => offset,
        };
        if let Some(monarch) = monarch {
            // A Monarch grammar's embedded languages (`nextEmbedded`).
            let registry = highlighter.and_then(|highlighter| highlighter.registry());
            let old_rope = syntax.text.rope();
            return language_runs(&rope.line(row), line_start, |offset| {
                let point = old_rope.offset_to_point(old(offset));
                monarch
                    .language_at(point.row as usize, point.column as usize)
                    .and_then(|id| registry?.language_for_id(&id))
                    .or_else(|| model_language.clone())
            });
        }
        let Some(tree) = syntax.state.syntax() else {
            return single(model_language);
        };
        let (old_start, old_end) = (old(line_start), old(line_start + line_len));
        let layers: Vec<_> = tree
            .layers()
            .iter()
            .filter(|layer| {
                layer.depth > 0
                    && !layer.language.hidden
                    && layer
                        .ranges
                        .iter()
                        .any(|r| r.start <= old_end && old_start < r.end)
            })
            .collect();
        if layers.is_empty() {
            return single(model_language);
        }
        // Each layer's language as registered now (see `current_language`).
        let languages: Vec<Arc<Language>> = layers
            .iter()
            .map(|layer| self.current_language(&layer.language))
            .collect();
        language_runs(&rope.line(row), line_start, |offset| {
            let offset = old(offset);
            layers
                .iter()
                .zip(&languages)
                .filter(|(layer, _)| {
                    layer
                        .ranges
                        .iter()
                        .any(|r| r.start <= offset && offset < r.end)
                })
                .max_by_key(|(layer, _)| layer.depth)
                .map(|(_, language)| language.clone())
                .or_else(|| model_language.clone())
        })
    }

    /// [`TextModel::line_language_runs`] for the cursor logic
    /// ([`crate::cursor::LanguageContext::language_runs`]): UTF-16 columns,
    /// and `None` for the model's language.
    pub(crate) fn language_scopes(&self, row: u32) -> Vec<crate::cursor::LanguageScope> {
        let model_id = self.language().map(|language| language.id.clone());
        let runs = self.line_language_runs(row);
        if let [run] = runs.as_slice()
            && run.language.as_ref().map(|l| &l.id) == model_id.as_ref()
        {
            // The common case: the line is in the model's language.
            return vec![crate::cursor::LanguageScope {
                columns: 0..self.buffer.rope().line_len_utf16(row),
                language: None,
            }];
        }
        let line = self.buffer.rope().line(row);
        let mut utf16 = 0;
        let mut byte = 0;
        runs.into_iter()
            .map(|run| {
                let start = utf16;
                utf16 += crate::cursor::strings::utf16_len(&line[byte..run.columns.end]);
                byte = run.columns.end;
                crate::cursor::LanguageScope {
                    columns: start..utf16,
                    language: run
                        .language
                        .filter(|language| Some(&language.id) != model_id.as_ref()),
                }
            })
            .collect()
    }

    /// Monaco's standard token type of the character at byte `offset`.
    pub fn token_type_at(&self, offset: usize) -> crate::cursor::StandardTokenType {
        self.highlight_name_at(offset)
            .map_or(crate::cursor::StandardTokenType::Other, |name| {
                standard_token_type(&name)
            })
    }

    /// Throws away the syntax state and parses the whole text again, right
    /// away (Monaco's `resetTokenization` then `forceTokenization` for every
    /// line, as `editor.action.forceRetokenize` does), cancelling any
    /// background parse. Returns how long it took, or `None` without a
    /// grammar (or for a model too large to tokenize).
    pub fn force_retokenize(&mut self, cx: &mut Context<Self>) -> Option<std::time::Duration> {
        if self.too_large_for_tokenization {
            return None;
        }
        let syntax = self.syntax.as_mut()?;
        syntax.task = None;
        syntax.dirty = false;
        syntax.latest = None;
        syntax.change = None;
        let snapshot = self.buffer.snapshot();
        let start = web_time::Instant::now();
        let state = syntax.highlighter.update(None, &snapshot);
        let elapsed = start.elapsed();
        let ranges = whole_text_rows(snapshot.rope());
        syntax.latest = Some((state, snapshot));
        self.syntax_generation += 1;
        cx.emit(TextModelEvent::SyntaxUpdated { ranges });
        cx.notify();
        Some(elapsed)
    }

    /// Whether a background parse is in flight.
    pub fn is_parsing(&self) -> bool {
        self.syntax
            .as_ref()
            .is_some_and(|syntax| syntax.task.is_some())
    }

    /// Starts (or queues) a background parse of the current text.
    fn reparse(&mut self, cx: &mut Context<Self>) {
        // Monaco never tokenizes models too large at creation, and leaves
        // the rest until an editor shows them.
        if self.too_large_for_tokenization || !self.parse_requested {
            return;
        }
        let Some(syntax) = self.syntax.as_mut() else {
            return;
        };
        if syntax.task.is_some() {
            syntax.dirty = true;
            return;
        }
        let snapshot = self.buffer.snapshot();
        let highlighter = syntax.highlighter.clone();
        let previous = syntax.latest.clone().map(|(state, text)| {
            let patch = self.buffer.edits_since(text.version());
            (state, text, patch)
        });
        // To carry the bracket matching blocks the parse leaves alone over.
        let carry = previous
            .as_ref()
            .map(|(_, text, patch)| (self.syntax_generation, text.rope().clone(), patch.clone()));
        let previous_id = previous.as_ref().map(|(state, _, _)| state.id());
        syntax.task = Some(cx.spawn(async move |this, cx| {
            let parse_snapshot = snapshot.clone();
            let (state, ranges) = cx
                .background_executor()
                .spawn(async move {
                    let previous = previous
                        .as_ref()
                        .map(|(state, text, patch)| (state, text.rope(), patch));
                    let state = highlighter.update(previous, &parse_snapshot);
                    let ranges =
                        changed_token_rows(&*highlighter, previous, &state, &parse_snapshot);
                    (state, ranges)
                })
                .await;
            this.update(cx, |this, cx| {
                let Some(syntax) = this.syntax.as_mut() else {
                    return;
                };
                let rope = snapshot.rope().clone();
                syntax.change = previous_id
                    .zip(carry.as_ref())
                    .map(|(from, (_, _, patch))| {
                        Arc::new(ParseChange {
                            from,
                            to: state.id(),
                            patch: patch.clone(),
                            rows: ranges.clone(),
                        })
                    });
                syntax.latest = Some((state, snapshot));
                syntax.task = None;
                let dirty = std::mem::take(&mut syntax.dirty);
                this.syntax_generation += 1;
                if let Some((generation, old, patch)) = &carry {
                    let key = (this.syntax_generation, this.tokenization_line_limit());
                    this.skip_spans.get_mut().carry_over(
                        *generation,
                        key,
                        old,
                        &rope,
                        patch,
                        &ranges,
                    );
                }
                cx.emit(TextModelEvent::SyntaxUpdated { ranges });
                cx.notify();
                // Embedded languages the tokenizer met (Monaco's lexer
                // requests their basic features).
                crate::languages::embedded_languages_encountered(cx);
                if dirty {
                    this.reparse(cx);
                }
            })
            .ok();
        }));
    }

    /// Replaces the whole text and clears undo history (Monaco `setValue`),
    /// detecting the line ending from `text` (see
    /// [`ModelOptions::default_eol`]) and whether it starts with a BOM
    /// (stripped, and kept for [`TextModel::value`]). It's a whole-text
    /// edit, so versions keep increasing and anchors and syntax update
    /// normally. As in Monaco, every decoration is removed; editors add
    /// their own back as they recompute them.
    pub fn set_value(&mut self, text: &str, cx: &mut Context<Self>) {
        let has_bom = text.starts_with('\u{feff}');
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        self.buffer.set_has_bom(has_bom);
        // Monaco builds a new text buffer, detecting its line ending with
        // `defaultEOL` for text without line breaks.
        let line_ending = LineEnding::detect(text, self.options.default_eol);
        let old_line_ending = self.buffer.line_ending();
        let line_ending_changed = line_ending != old_line_ending;
        self.buffer.set_line_ending(line_ending);
        let len = self.buffer.len();
        let old = self.buffer.rope().clone();
        let Ok(patch) = self.buffer.edit([(0..len, text)]) else {
            return;
        };
        self.auto_whitespace.clear();
        self.buffer.clear_history();
        // Monaco `_setValueFromTextBuffer`: "Destroy all my decorations".
        let decorations = self.decorations.clear();
        self.reparse(cx);
        cx.emit(TextModelEvent::Edited {
            changes: content_changes(&old, self.buffer.rope(), &patch, old_line_ending).into(),
            patch,
            version: self.buffer.version(),
            kind: EditKind::SetValue,
            source: None,
            restore: None,
            eol: line_ending,
            is_eol_change: false,
            force_move_markers: Arc::default(),
        });
        if line_ending_changed {
            cx.emit(TextModelEvent::LineEndingChanged);
        }
        if let Some(change) = decorations {
            cx.emit(TextModelEvent::DecorationsChanged(change));
        }
        cx.notify();
    }

    /// Applies `edits` (byte ranges in the current text) as one undo step.
    pub fn edit<S: AsRef<str>>(
        &mut self,
        edits: impl IntoIterator<Item = (Range<usize>, S)>,
        cx: &mut Context<Self>,
    ) -> Result<Patch, EditError> {
        self.edit_from(edits, None, None, cx)
    }

    /// Applies `edits` on behalf of `source`. With a `group`, consecutive
    /// edits with the same group merge into one undo step until
    /// [`TextModel::push_stack_element`]. Like Monaco's `applyEdits`, this
    /// doesn't trim auto-inserted whitespace (see
    /// [`ModelOptions::trim_auto_whitespace`]); editing commands do.
    pub fn edit_from<S: AsRef<str>>(
        &mut self,
        edits: impl IntoIterator<Item = (Range<usize>, S)>,
        group: Option<u64>,
        source: Option<EntityId>,
        cx: &mut Context<Self>,
    ) -> Result<Patch, EditError> {
        let old = self.buffer.rope().clone();
        self.auto_whitespace.clear();
        let patch = match group {
            Some(group) => self.buffer.edit_grouped(edits, group)?,
            None => self.buffer.edit(edits)?,
        };
        self.emit_edit(&old, &patch, source, cx);
        Ok(patch)
    }

    /// Monaco `pushEditOperations`: like [`TextModel::edit_from`], but with
    /// [`ModelOptions::trim_auto_whitespace`] it also removes the whitespace
    /// the previous edit auto-inserted (see [`AutoWhitespaceLines::edit`]).
    /// `edits` are flagged when they insert auto whitespace, and
    /// `cursor_rows` are the rows each cursor's selection spans.
    pub(crate) fn push_cursor_edit_operations(
        &mut self,
        cursor_rows: Option<&[RangeInclusive<u32>]>,
        edits: Vec<(Range<usize>, String, bool)>,
        group: Option<u64>,
        source: Option<EntityId>,
        cx: &mut Context<Self>,
    ) -> Result<AppliedEdits, EditError> {
        let old = self.buffer.rope().clone();
        let applied = self.auto_whitespace.edit(
            &mut self.buffer,
            self.options.trim_auto_whitespace,
            cursor_rows,
            edits,
            group,
        )?;
        self.emit_edit(&old, &applied.patch, source, cx);
        Ok(applied)
    }

    fn emit_edit(
        &mut self,
        old: &Rope,
        patch: &Patch,
        source: Option<EntityId>,
        cx: &mut Context<Self>,
    ) {
        if !patch.is_empty() {
            let force = std::mem::take(&mut self.force_move_markers);
            self.decorations
                .apply_patch_forcing(patch, old, self.buffer.rope(), &force);
            let force_move_markers = force.into();
            self.reparse(cx);
            let eol = self.buffer.line_ending();
            cx.emit(TextModelEvent::Edited {
                changes: content_changes(old, self.buffer.rope(), patch, eol).into(),
                patch: patch.clone(),
                version: self.buffer.version(),
                kind: EditKind::Edit,
                source,
                restore: None,
                eol,
                is_eol_change: false,
                force_move_markers,
            });
            self.emit_decorations_moved(cx);
            cx.notify();
        }
    }

    /// Monaco `_doApplyEdits`' `_onDidChangeDecorations.fire()`: an edit
    /// moves the decorations, so it's a decorations change affecting the
    /// minimap, the overview ruler and the glyph margin. Monaco fires it
    /// whatever the decorations; with none there's nothing to tell, and
    /// typing in an undecorated model stays free of it.
    fn emit_decorations_moved(&self, cx: &mut Context<Self>) {
        if !self.decorations.is_empty() {
            cx.emit(TextModelEvent::DecorationsChanged(DecorationsChange {
                affects_minimap: true,
                affects_overview_ruler: true,
                affects_glyph_margin: true,
                affects_line_number: false,
            }));
        }
    }

    /// Replaces decorations `old` with `new` (byte ranges), returning the new
    /// ids (Monaco `deltaDecorations`). `owner` restricts them to one editor.
    pub fn delta_decorations(
        &mut self,
        owner: Option<EntityId>,
        old: &[DecorationId],
        new: Vec<(Range<usize>, DecorationOptions)>,
        cx: &mut Context<Self>,
    ) -> Vec<DecorationId> {
        let len = self.buffer.len();
        let new = new.into_iter().map(|(range, options)| {
            let start = self
                .buffer
                .clip_offset(range.start.min(len), text::Bias::Left);
            let end = self
                .buffer
                .clip_offset(range.end.min(len), text::Bias::Right);
            (start..end, options)
        });
        let mut change = DecorationsChange::default();
        let mut layout = LayoutChanges::default();
        let mut removed = false;
        for decoration in old.iter().filter_map(|id| self.decorations.get(*id)) {
            removed = true;
            change = change.with(&decoration.options);
            layout.note(
                self,
                owner,
                decoration.id,
                &decoration.range,
                &decoration.options,
                false,
            );
        }
        let new: Vec<_> = new
            .inspect(|(_, options)| change = change.with(options))
            .collect();
        // Monaco `deltaDecorations([], [])` returns early, and otherwise
        // fires only when a decoration was removed or added.
        if !removed && new.is_empty() {
            return Vec::new();
        }
        // The added decorations that change line heights or fonts: their
        // index, start and options.
        let new_layout: Vec<(usize, usize, Arc<DecorationOptions>)> = new
            .iter()
            .enumerate()
            .filter(|(_, (_, options))| LayoutChanges::affects(options))
            .map(|(ix, (range, options))| {
                (ix, range.start.min(range.end), Arc::new(options.clone()))
            })
            .collect();
        let ids = self.decorations.delta(owner, old, new);
        for (ix, start, options) in new_layout {
            layout.note(self, owner, ids[ix], &(start..start), &options, true);
        }
        layout.emit(cx);
        cx.emit(TextModelEvent::DecorationsChanged(change));
        cx.notify();
        ids
    }

    /// Makes the next edit move the decorations in or at the edges of
    /// `ranges` (byte ranges of the current text, each an edit's) past the
    /// edit's new text, whatever their stickiness (Monaco
    /// `forceMoveMarkers`).
    pub(crate) fn force_move_markers_on_next_edit(&mut self, ranges: Vec<Range<usize>>) {
        self.force_move_markers = ranges;
    }

    /// Removes every decoration `owner` owns (Monaco
    /// `removeAllDecorationsWithOwnerId`), as an editor does with its own
    /// when it stops showing the model.
    pub fn remove_all_decorations_with_owner(&mut self, owner: EntityId, cx: &mut Context<Self>) {
        let mut layout = LayoutChanges::default();
        for decoration in self.decorations.iter() {
            if decoration.owner == Some(owner) {
                layout.note(
                    self,
                    Some(owner),
                    decoration.id,
                    &decoration.range,
                    &decoration.options,
                    false,
                );
            }
        }
        if let Some(change) = self.decorations.remove_owned_by(owner) {
            layout.emit(cx);
            cx.emit(TextModelEvent::DecorationsChanged(change));
            cx.notify();
        }
    }

    /// Starts an explicit transaction: every edit until the matching
    /// [`TextModel::end_transaction`] becomes one undo step. Nests.
    pub fn start_transaction(&mut self) {
        self.buffer.start_transaction(None);
    }

    /// Ends the transaction [`TextModel::start_transaction`] started.
    pub fn end_transaction(&mut self) -> Option<text::TransactionId> {
        self.buffer.end_transaction(None)
    }

    /// The id of the undo step being recorded or the most recent one (ids
    /// increase), e.g. to tell whether an edit was undone.
    pub fn last_transaction_id(&self) -> Option<text::TransactionId> {
        self.buffer.current_transaction_id()
    }

    /// Replaces the options of decoration `id`, keeping its range and id
    /// (Monaco `changeDecorationOptions`), e.g. to change its stickiness.
    pub fn change_decoration_options(
        &mut self,
        id: DecorationId,
        options: DecorationOptions,
        cx: &mut Context<Self>,
    ) {
        let Some(old) = self.decorations.get(id) else {
            return;
        };
        let change = DecorationsChange::default()
            .with(&old.options)
            .with(&options);
        // Monaco records the line once, with the new height.
        let mut layout = LayoutChanges::default();
        if LayoutChanges::affects(&old.options) || LayoutChanges::affects(&options) {
            let row = self.buffer.rope().offset_to_point(old.range.start).row;
            if old.options.line_height.is_some() || options.line_height.is_some() {
                layout.heights.push(crate::events::LineHeightChange {
                    owner: old.owner,
                    decoration_id: id,
                    row,
                    line_height: options.line_height,
                });
            }
            if old.options.has_font() || options.has_font() {
                layout.fonts.push(crate::events::FontChange {
                    owner: old.owner,
                    row,
                });
            }
        }
        if self.decorations.change_options(id, options) {
            layout.emit(cx);
            cx.emit(TextModelEvent::DecorationsChanged(change));
            cx.notify();
        }
    }

    /// Decorations intersecting byte `range`, as seen by `editor`.
    pub fn decorations_in_range(
        &mut self,
        range: Range<usize>,
        editor: Option<EntityId>,
    ) -> Vec<Decoration> {
        self.decorations.in_range(range, editor)
    }

    /// The decorations' line heights (Monaco `lineHeight`), as seen by
    /// `editor`.
    pub fn decoration_line_heights(&self, editor: Option<EntityId>) -> Vec<(Range<usize>, f32)> {
        self.decorations.line_heights(editor)
    }

    /// All decorations visible to `editor`.
    pub fn all_decorations(&mut self, editor: Option<EntityId>) -> Vec<Decoration> {
        self.decorations.all(editor)
    }

    /// A number that changes whenever the decorations change (added,
    /// removed, changed or moved by an edit).
    pub fn decorations_version(&self) -> u64 {
        self.decorations.version()
    }

    /// The decoration with `id`, if it still exists.
    pub fn decoration(&self, id: DecorationId) -> Option<&Decoration> {
        self.decorations.get(id)
    }

    /// Every decoration, unsorted.
    pub(crate) fn decoration_set(&self) -> &DecorationSet {
        &self.decorations
    }

    /// Records cursor state with the most recent undo step.
    pub fn set_undo_metadata(
        &mut self,
        before: Option<TransactionMetadata>,
        after: Option<TransactionMetadata>,
    ) {
        self.buffer.set_last_transaction_metadata(before, after);
    }

    /// Ends the current undo step, so the next grouped edit starts a new one (Monaco
    /// `pushStackElement`).
    pub fn push_stack_element(&mut self) {
        self.buffer.push_stack_element();
    }

    /// Reopens the last undo step, so the next edits join it until
    /// [`TextModel::push_stack_element`] (Monaco `popStackElement`).
    pub fn pop_stack_element(&mut self) {
        self.buffer.pop_stack_element();
    }

    /// Whether the last undo step is closed, so the next edit starts a new
    /// one (an undo stop follows it).
    pub(crate) fn is_last_undo_step_sealed(&self) -> bool {
        self.buffer.is_last_step_sealed()
    }

    /// Whether there's an undo step to undo.
    pub fn can_undo(&self) -> bool {
        self.buffer.can_undo()
    }

    /// Whether there's an undone step to redo.
    pub fn can_redo(&self) -> bool {
        self.buffer.can_redo()
    }

    /// Undoes the last undo step on behalf of `source`, emitting
    /// [`TextModelEvent::Edited`] with [`EditKind::Undo`]. Returns whether anything
    /// was undone.
    pub fn undo(&mut self, source: Option<EntityId>, cx: &mut Context<Self>) -> bool {
        let old = self.buffer.rope().clone();
        let line_ending = self.buffer.line_ending();
        let outcome = self.buffer.undo();
        self.emit_undo(&old, line_ending, outcome, EditKind::Undo, source, cx)
    }

    /// Redoes the last undone step on behalf of `source`, emitting
    /// [`TextModelEvent::Edited`] with [`EditKind::Redo`]. Returns whether anything
    /// was redone.
    pub fn redo(&mut self, source: Option<EntityId>, cx: &mut Context<Self>) -> bool {
        let old = self.buffer.rope().clone();
        let line_ending = self.buffer.line_ending();
        let outcome = self.buffer.redo();
        self.emit_undo(&old, line_ending, outcome, EditKind::Redo, source, cx)
    }

    fn emit_undo(
        &mut self,
        old: &Rope,
        old_line_ending: LineEnding,
        outcome: Option<UndoOutcome>,
        kind: EditKind,
        source: Option<EntityId>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(outcome) = outcome else {
            return false;
        };
        self.auto_whitespace.clear();
        let eol = self.buffer.line_ending();
        // A step that only changed the line ending (Monaco `pushEOL`).
        if outcome.patch.is_empty() && eol != old_line_ending {
            self.emit_eol_change(old_line_ending, kind, outcome.metadata, cx);
            return true;
        }
        self.decorations
            .apply_patch(&outcome.patch, old, self.buffer.rope());
        let moved = !outcome.patch.is_empty();
        self.reparse(cx);
        cx.emit(TextModelEvent::Edited {
            changes: content_changes(old, self.buffer.rope(), &outcome.patch, old_line_ending)
                .into(),
            patch: outcome.patch,
            version: self.buffer.version(),
            kind,
            source,
            restore: outcome.metadata,
            eol,
            is_eol_change: false,
            force_move_markers: Arc::default(),
        });
        if moved {
            self.emit_decorations_moved(cx);
        }
        // Monaco `_applyUndoRedoEdits` sets the step's line ending.
        if eol != old_line_ending {
            cx.emit(TextModelEvent::LineEndingChanged);
        }
        cx.notify();
        true
    }
}

/// Monaco `TextModel._trimAutoWhitespaceLines`: the rows whose content is
/// whitespace that the last edit auto-inserted, in descending order.
#[derive(Clone, Debug, Default)]
pub(crate) struct AutoWhitespaceLines(Option<Vec<u32>>);

impl AutoWhitespaceLines {
    /// Forgets the recorded rows, as any edit that doesn't record new ones
    /// does.
    pub(crate) fn clear(&mut self) {
        self.0 = None;
    }

    /// Applies `edits` (byte ranges in the current text, each flagged when it
    /// inserts auto whitespace) to `buffer` as one batch, like Monaco's
    /// `TextModel._pushEditOperations` followed by
    /// `PieceTreeTextBuffer.applyEdits`. With `trim`, it first adds
    /// deletions of the recorded rows that don't conflict with `edits`
    /// (unless some cursor in `cursor_rows` has no edit on its rows), then
    /// records the rows the flagged edits left holding only auto-inserted
    /// whitespace.
    pub(crate) fn edit(
        &mut self,
        buffer: &mut Buffer,
        trim: bool,
        cursor_rows: Option<&[RangeInclusive<u32>]>,
        edits: Vec<(Range<usize>, String, bool)>,
        group: Option<u64>,
    ) -> Result<AppliedEdits, EditError> {
        let old = buffer.rope().clone();
        let mut edits: Vec<(Range<usize>, String, bool)> = edits
            .into_iter()
            .map(|(range, text, auto)| {
                let text = text::normalize_line_endings(&text).into_owned();
                (
                    range.start.min(range.end)..range.end.max(range.start),
                    text,
                    auto,
                )
            })
            .collect();
        let incoming = edits.len();
        if let Some(rows) = self.0.take()
            && trim
        {
            for row in trim_rows(&old, &rows, cursor_rows, &edits) {
                edits.push((old.line_range(row), String::new(), false));
            }
        }
        let batch = edits.iter().map(|(range, text, _)| (range.clone(), text));
        let patch = match group {
            Some(group) => buffer.edit_grouped(batch, group)?,
            None => buffer.edit(batch)?,
        };
        let new = buffer.rope();

        // Monaco `_getInverseEditRanges`: where each edit's text ended up.
        let mut order: Vec<usize> = (0..edits.len()).collect();
        order.sort_by_key(|&i| (edits[i].0.start, edits[i].0.end));
        let mut inverse = vec![0..0; edits.len()];
        let mut delta = 0isize;
        for i in order {
            let (range, text, _) = &edits[i];
            let start = range.start.saturating_add_signed(delta);
            inverse[i] = start..start + text.len();
            delta += text.len() as isize - range.len() as isize;
        }

        let trimmed = (incoming..edits.len())
            .map(|i| {
                let row = new.offset_to_point(inverse[i].start).row;
                let len = old
                    .text_for_range(edits[i].0.clone())
                    .encode_utf16()
                    .count();
                (row, len as u32)
            })
            .collect();

        if trim {
            let mut candidates: Vec<(u32, String)> = Vec::new();
            for (i, (range, _, auto)) in edits.iter().enumerate() {
                if !*auto || !range.is_empty() {
                    continue;
                }
                let first = new.offset_to_point(inverse[i].start).row;
                let last = new.offset_to_point(inverse[i].end).row;
                for row in first..=last {
                    let mut old_content = String::new();
                    if row == first {
                        old_content = old.line(old.offset_to_point(range.start).row);
                        if !is_blank(&old_content) {
                            continue;
                        }
                    }
                    candidates.push((row, old_content));
                }
            }
            candidates.sort_by_key(|(row, _)| std::cmp::Reverse(*row));
            candidates.dedup_by_key(|(row, _)| *row);
            let rows: Vec<u32> = candidates
                .into_iter()
                .filter(|(row, old_content)| {
                    let content = new.line(*row);
                    !content.is_empty() && content != *old_content && is_blank(&content)
                })
                .map(|(row, _)| row)
                .collect();
            self.0 = (!rows.is_empty()).then_some(rows);
        }
        inverse.truncate(incoming);
        Ok(AppliedEdits {
            patch,
            ranges: inverse,
            trimmed,
        })
    }
}

/// What [`AutoWhitespaceLines::edit`] did.
pub(crate) struct AppliedEdits {
    pub patch: Patch,
    /// Where the text of each given edit ended up, in byte offsets of the new
    /// text (Monaco's inverse edit ranges).
    pub ranges: Vec<Range<usize>>,
    /// Each trimmed row, in the new text, with the UTF-16 length of the
    /// whitespace removed from its start.
    pub trimmed: Vec<(u32, u32)>,
}

/// The recorded `rows` that Monaco's `_pushEditOperations` trims before
/// applying `edits`: none unless every cursor has an edit on its rows, and
/// only rows that no edit touches except by inserting a line break right
/// after or before them.
fn trim_rows(
    rope: &Rope,
    rows: &[u32],
    cursor_rows: Option<&[RangeInclusive<u32>]>,
    edits: &[(Range<usize>, String, bool)],
) -> Vec<u32> {
    let incoming: Vec<(text::Point, text::Point, &str)> = edits
        .iter()
        .map(|(range, text, _)| {
            (
                rope.offset_to_point(range.start),
                rope.offset_to_point(range.end),
                text.as_str(),
            )
        })
        .collect();
    // Auto-formatters can edit away from the cursors, which shouldn't trim.
    let near_cursors = cursor_rows.unwrap_or_default().iter().all(|rows| {
        incoming
            .iter()
            .any(|(start, end, _)| start.row <= *rows.end() && *rows.start() <= end.row)
    });
    if !near_cursors {
        return Vec::new();
    }
    rows.iter()
        .copied()
        .filter(|&row| row < rope.line_count())
        .filter(|&row| {
            let max_column = rope.line_len(row);
            incoming.iter().all(|&(start, end, text)| {
                if row < start.row || row > end.row {
                    return true;
                }
                start == end
                    && start.row == row
                    && ((start.column == max_column && text.starts_with('\n'))
                        || (start.column == 0 && text.ends_with('\n')))
            })
        })
        .collect()
}

/// Monaco `firstNonWhitespaceIndex(line) === -1`.
fn is_blank(line: &str) -> bool {
    line.chars().all(|c| c == ' ' || c == '\t')
}

/// Moves `selections` (in the text after an edit) left past the whitespace
/// [`AutoWhitespaceLines::edit`] trimmed from the start of their rows, as
/// Monaco's cursor state computation sees the trimming.
pub(crate) fn shift_past_trimmed(
    selections: &mut [crate::cursor::Selection],
    trimmed: &[(u32, u32)],
) {
    for &(row, len) in trimmed {
        for selection in selections.iter_mut() {
            for p in [&mut selection.anchor, &mut selection.head] {
                if p.row == row {
                    p.column = p.column.saturating_sub(len);
                }
            }
        }
    }
}

/// Wraps a value as undo metadata.
pub(crate) fn metadata<T: std::any::Any + Send + Sync>(value: T) -> TransactionMetadata {
    Arc::new(value)
}

/// Monaco `testTokensInRange`: whether every token of the lines `range`
/// covers that intersects it is of type `kind`, `spans` giving the typed
/// tokens (text between them is [`StandardTokenType::Other`]). As in
/// Monaco, a token starting right at the range's end counts, and an empty
/// line is one `Other` token.
///
/// [`StandardTokenType::Other`]: crate::cursor::StandardTokenType::Other
pub(crate) fn tokens_in_range_are(
    rope: &Rope,
    spans: &[(Range<usize>, crate::cursor::StandardTokenType)],
    range: Range<usize>,
    kind: crate::cursor::StandardTokenType,
) -> bool {
    use crate::cursor::StandardTokenType;
    let range = range.start.min(rope.len())..range.end.min(rope.len());
    let (first, last) = (
        rope.offset_to_point(range.start).row,
        rope.offset_to_point(range.end).row,
    );
    let mut spans: Vec<_> = spans.to_vec();
    spans.sort_by_key(|(range, _)| range.start);
    for row in first..=last {
        let line_start = rope.point_to_offset(text::Point::new(row, 0));
        let line_end = line_start + rope.line_len(row) as usize;
        // The line's tokens: the typed spans, `Other` between them.
        let mut tokens: Vec<(usize, usize, StandardTokenType)> = Vec::new();
        let mut at = line_start;
        for (span, span_kind) in &spans {
            let (start, end) = (span.start.max(at), span.end.min(line_end));
            if start >= end {
                continue;
            }
            if at < start {
                tokens.push((at, start, StandardTokenType::Other));
            }
            tokens.push((start, end, *span_kind));
            at = end;
        }
        if at < line_end || tokens.is_empty() {
            tokens.push((at, line_end, StandardTokenType::Other));
        }
        // Monaco `findTokenIndexAtOffset`: the token the start is in, else
        // the last.
        let first_token = if row == first {
            tokens
                .iter()
                .position(|(_, end, _)| range.start < *end)
                .unwrap_or(tokens.len() - 1)
        } else {
            0
        };
        for &(start, _, token_kind) in &tokens[first_token..] {
            if row == last && start > range.end {
                break;
            }
            if token_kind != kind {
                return false;
            }
        }
    }
    true
}

/// The block of [`SKIP_BLOCK_ROWS`] rows of `rope` that `range` is
/// exactly, if any.
fn skip_block(rope: &Rope, range: &Range<usize>) -> Option<u32> {
    if range.is_empty() || range.end > rope.len() {
        return None;
    }
    let start = rope.offset_to_point(range.start);
    if start.column != 0 || !start.row.is_multiple_of(SKIP_BLOCK_ROWS) {
        return None;
    }
    let block = start.row / SKIP_BLOCK_ROWS;
    (block_range(rope, block)? == *range).then_some(block)
}

/// The byte range of `block` of [`SKIP_BLOCK_ROWS`] rows of `rope`, if
/// it has any rows.
fn block_range(rope: &Rope, block: u32) -> Option<Range<usize>> {
    let first = block.checked_mul(SKIP_BLOCK_ROWS)?;
    let max_row = rope.max_point().row;
    if first > max_row {
        return None;
    }
    let start = rope.point_to_offset(text::Point::new(first, 0));
    let end_row = first + SKIP_BLOCK_ROWS;
    let end = if end_row > max_row {
        rope.len()
    } else {
        rope.point_to_offset(text::Point::new(end_row, 0))
    };
    Some(start..end)
}

/// The strings, comments and regexes of `syntax`'s text in `range` (of
/// that text), with their standard token types.
fn old_token_spans(
    syntax: &SyntaxSnapshot,
    range: Range<usize>,
    max_line_length: u32,
) -> impl Iterator<Item = (Range<usize>, crate::cursor::StandardTokenType)> + '_ {
    // Long lines are untokenized (Monaco `maxTokenizationLineLength`).
    tokenized_ranges(syntax.text.rope(), range, max_line_length)
        .into_iter()
        .flat_map(|range| {
            syntax
                .highlighter
                .highlights(&syntax.state, syntax.text.rope(), range)
        })
        .filter_map(|span| {
            let kind = standard_token_type(&span.highlight.name());
            (kind != crate::cursor::StandardTokenType::Other).then_some((span.range, kind))
        })
}

/// The parts of `range` on lines shorter than `max_line_length`.
///
/// One pass over the rows' text: a rope seek per row (two, plus one for
/// its length) made this most of a bracket or token query's cost.
pub(crate) fn tokenized_ranges(
    rope: &Rope,
    range: Range<usize>,
    max_line_length: u32,
) -> Vec<Range<usize>> {
    let range = range.start.min(rope.len())..range.end.min(rope.len());
    if max_line_length == u32::MAX {
        return vec![range];
    }
    let (first, last) = (
        rope.offset_to_point(range.start).row,
        rope.offset_to_point(range.end).row,
    );
    let limit = max_line_length as usize;
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut push = |line_start: usize, len: usize| {
        let start = line_start.max(range.start);
        let end = (line_start + len + 1).min(rope.len()).min(range.end);
        match ranges.last_mut() {
            Some(last) if last.end == start => last.end = end,
            _ => ranges.push(start..end),
        }
    };
    // Whole rows, so each row's length is its full length.
    let rows_end = rope.point_to_offset(text::Point::new(last, u32::MAX));
    let mut row = first;
    let mut line_start = rope.point_to_offset(text::Point::new(first, 0));
    // Short rows are measured in one pass over their text; a row reaching
    // the limit in bytes (its UTF-16 length is at most that) is measured
    // with a seek and skipped, not read through.
    'rows: loop {
        let mut len = 0;
        for chunk in rope.chunks_in_range(line_start..rows_end) {
            let mut rest = chunk;
            while let Some(newline) = rest.find('\n') {
                len += newline;
                if len >= limit {
                    break;
                }
                push(line_start, len);
                line_start += len + 1;
                row += 1;
                len = 0;
                rest = &rest[newline + 1..];
            }
            len += rest.len();
            if len >= limit {
                if rope.line_len_utf16(row) < max_line_length {
                    push(line_start, rope.line_len(row) as usize);
                }
                if row == last {
                    break 'rows;
                }
                row += 1;
                line_start = rope.point_to_offset(text::Point::new(row, 0));
                continue 'rows;
            }
        }
        if len < limit {
            push(line_start, len);
        }
        break;
    }
    ranges
}

/// [`tokenized_ranges`] a row at a time, the reference it's tested against.
#[cfg(test)]
fn tokenized_ranges_by_row(
    rope: &Rope,
    range: Range<usize>,
    max_line_length: u32,
) -> Vec<Range<usize>> {
    let range = range.start.min(rope.len())..range.end.min(rope.len());
    if max_line_length == u32::MAX {
        return vec![range];
    }
    let (first, last) = (
        rope.offset_to_point(range.start).row,
        rope.offset_to_point(range.end).row,
    );
    let mut ranges: Vec<Range<usize>> = Vec::new();
    for row in first..=last {
        if rope.line_len_utf16(row) >= max_line_length {
            continue;
        }
        let start = rope
            .point_to_offset(text::Point::new(row, 0))
            .max(range.start);
        let end = if row + 1 < rope.line_count() {
            rope.point_to_offset(text::Point::new(row + 1, 0))
        } else {
            rope.len()
        }
        .min(range.end);
        match ranges.last_mut() {
            Some(last) if last.end == start => last.end = end,
            _ => ranges.push(start..end),
        }
    }
    ranges
}

#[cfg(test)]
mod token_range_tests {
    use text::Rope;

    use super::tokens_in_range_are;
    use crate::cursor::StandardTokenType::{Comment, String};

    /// Monaco `testTokensInRange`, as `isModelDecorationInComment` uses it.
    #[test]
    fn ranges_in_comment_tokens() {
        // `a /* bc */ d` then `/* e */`.
        let rope = Rope::from("a /* bc */ d\n/* e */");
        let spans = [(2..10, Comment), (13..20, Comment)];
        let all = |range| tokens_in_range_are(&rope, &spans, range, Comment);
        // Inside the comment.
        assert!(all(5..7));
        // Starting before it, in code.
        assert!(!all(0..7));
        // A token starting right at the end counts (Monaco's `>` check).
        assert!(!all(5..10));
        assert!(all(5..9));
        // On a line entirely a comment, up to its end.
        assert!(all(16..20));
        // Across lines, the first line's code after the comment counts.
        assert!(!all(5..16));
        // Not a string.
        assert!(!tokens_in_range_are(&rope, &spans, 5..7, String));
    }

    /// The one-pass [`tokenized_ranges`](super::tokenized_ranges) matches
    /// the row-at-a-time one for every range, with long, short, empty and
    /// non-BMP rows.
    #[test]
    fn tokenized_ranges_match_row_by_row() {
        use super::{tokenized_ranges, tokenized_ranges_by_row};
        let texts = [
            "",
            "\n",
            "ab\n\ncdefgh\nij",
            "abcdefgh\nab\nabcdefgh\n",
            "\u{1F600}\u{1F600}\u{1F600}\nab\n\u{1F600}\u{1F600}x\nabc\u{e9}d\n",
            "a\nabcdefghijkl\nb\nc\nabcdefghijkl",
        ];
        for text in texts {
            let rope = Rope::from(text);
            for max in [0, 1, 3, 4, 5, 6, 7, 100, u32::MAX] {
                for start in 0..=text.len() + 1 {
                    for end in start..=text.len() + 1 {
                        if !text.is_char_boundary(start.min(text.len()))
                            || !text.is_char_boundary(end.min(text.len()))
                        {
                            continue;
                        }
                        assert_eq!(
                            tokenized_ranges(&rope, start..end, max),
                            tokenized_ranges_by_row(&rope, start..end, max),
                            "{text:?} {start}..{end} max {max}"
                        );
                    }
                }
            }
        }
        // Rows across many chunks, some past the limit, some with
        // multi-byte characters before or after it.
        let text = format!(
            "{}\nab\n{}\n\n{}\n{}x\n{}",
            "a".repeat(5000),
            "é".repeat(3000),
            "😀".repeat(1500),
            "b".repeat(2999),
            "c".repeat(4000)
        );
        let rope = Rope::from(text.as_str());
        let offsets: Vec<usize> = (0..=text.len())
            .step_by(997)
            .chain([0, 5000, 5001, 5004, text.len()])
            .filter(|&offset| text.is_char_boundary(offset))
            .collect();
        for max in [0, 2, 2999, 3000, 3001, 4000, 6000, u32::MAX] {
            for &start in &offsets {
                for &end in offsets.iter().filter(|&&end| end >= start) {
                    assert_eq!(
                        tokenized_ranges(&rope, start..end, max),
                        tokenized_ranges_by_row(&rope, start..end, max),
                        "{start}..{end} max {max}"
                    );
                }
            }
        }
    }

    /// Monaco: an empty line is one `Other` token.
    #[test]
    fn empty_lines_are_other_tokens() {
        let rope = Rope::from("// a\n\n// b");
        let spans = [(0..4, Comment), (6..10, Comment)];
        assert!(!tokens_in_range_are(&rope, &spans, 2..8, Comment));
        assert!(tokens_in_range_are(&rope, &spans, 7..8, Comment));
    }
}

#[cfg(test)]
mod bracket_skip_tests {
    use std::ops::Range;

    use gpui::{AppContext as _, Entity, TestAppContext};

    use super::TextModel;

    /// Rows per block.
    const B: u32 = super::SKIP_BLOCK_ROWS;

    /// Rust with strings and comments, block comments across the blocks,
    /// more than four blocks' worth of rows.
    fn text() -> String {
        let mut text = String::new();
        for i in 0..60.max(B) {
            text.push_str(&format!("fn f{i}() {{ let s = \"({i}\"; }} // ) {i}\n"));
            if i % 7 == 3 {
                text.push_str("/* (\n  [\n*/ let r = b\"{\";\n");
            }
            text.push_str("    call(a, [b], '}');\n");
            text.push_str("    /* { */ x(\"\\\"(\");\n");
            text.push('\n');
        }
        text
    }

    fn rust_model(cx: &mut TestAppContext, text: &str) -> Entity<TextModel> {
        cx.update(|cx| crate::set_language_registry(cx, gpui_monaco_languages::registry()));
        let model = cx.new(|_| TextModel::new(text).with_language("rust"));
        model.update(cx, |model, cx| model.ensure_syntax(cx));
        cx.run_until_parked();
        model
    }

    /// The model's blocks of [`B`] rows, as bracket matching asks for them.
    fn blocks(model: &TextModel) -> Vec<Range<usize>> {
        let rope = model.buffer().rope();
        let max_row = rope.max_point().row;
        (0..=max_row / B)
            .map(|block| {
                let start = rope.point_to_offset(text::Point::new(block * B, 0));
                let end = if (block + 1) * B > max_row {
                    rope.len()
                } else {
                    rope.point_to_offset(text::Point::new((block + 1) * B, 0))
                };
                start..end
            })
            .collect()
    }

    /// Each block's strings and comments, cached or not, are exactly what
    /// one uncached query for the block (`string_and_comment_ranges`)
    /// returns, while the syntax is current and while it lags the text:
    /// edits at block boundaries, inside a string across one, inserted
    /// and removed line breaks.
    #[gpui::test]
    fn cached_blocks_match_one_query_per_block(cx: &mut TestAppContext) {
        let mut lines: Vec<String> = text().lines().map(str::to_string).collect();
        assert!(lines.len() > 4 * B as usize);
        // A string across the boundary between blocks 0 and 1.
        let first = B as usize - 2;
        lines.splice(
            first..first + 5,
            ["let m = \"", "(a", "[b", "{c", "\";"].map(str::to_string),
        );
        let model = rust_model(cx, &(lines.join("\n") + "\n"));
        let check = |model: &TextModel| {
            for block in blocks(model) {
                let expected = model.string_and_comment_ranges(block.clone());
                // Cold or cached, then cached.
                assert_eq!(
                    model.bracket_skip_ranges(block.clone()),
                    expected,
                    "{block:?}"
                );
                assert_eq!(
                    model.bracket_skip_ranges(block.clone()),
                    expected,
                    "{block:?}"
                );
            }
        };
        model.read_with(cx, |model, _| {
            assert!(
                blocks(model)
                    .iter()
                    .all(|block| { !model.string_and_comment_ranges(block.clone()).is_empty() })
            );
            check(model);
        });
        type Edit = fn(&TextModel) -> Vec<(Range<usize>, &'static str)>;
        /// The offset of `row`, `column`, the column clipped to the row.
        fn at(model: &TextModel, row: u32, column: u32) -> usize {
            let rope = model.buffer().rope();
            rope.point_to_offset(text::Point::new(row, column.min(rope.line_len(row))))
        }
        // Edits the parse hasn't caught up with, checked after each.
        let edits: [Edit; 7] = [
            // Typing within a block.
            |m| vec![(at(m, B + B / 2 + 4, 4)..at(m, B + B / 2 + 4, 4), "x(")],
            // At block boundaries: in the string across one, and at the
            // start and end of others.
            |m| vec![(at(m, B, 0)..at(m, B, 0), "(")],
            |m| vec![(at(m, 2 * B, 0)..at(m, 2 * B, 0), "\"{")],
            |m| vec![(at(m, 3 * B, 0) - 1..at(m, 3 * B, 0) - 1, "/*")],
            // Line breaks inserted and removed, so later blocks shift.
            |m| vec![(at(m, B / 4, 4)..at(m, B / 4, 4), "\n\n(\n")],
            |m| vec![(at(m, B - 1, 2)..at(m, B + 1, 1), "")],
            // Text removed across a boundary.
            |m| vec![(at(m, 2 * B - 1, 3)..at(m, 2 * B + 1, 2), "]")],
        ];
        for edit in edits {
            model.update(cx, |model, cx| {
                let edit = edit(model);
                model.edit(edit, cx).unwrap();
            });
            model.read_with(cx, |model, _| {
                let syntax = model.syntax_snapshot().unwrap();
                assert_ne!(syntax.text.version(), model.version());
                check(model);
            });
        }
        // And once the parse catches up.
        cx.run_until_parked();
        model.read_with(cx, |model, _| check(model));
    }

    /// The blocks a parse leaves alone are carried over to it, and every
    /// block stays exactly what one uncached query gives after each of
    /// many edits and parses: typing, brackets, quotes and comment markers
    /// that change the strings and comments of later blocks, line breaks
    /// inserted and removed, edits at block boundaries.
    #[gpui::test]
    fn cached_blocks_carry_over_parses(cx: &mut TestAppContext) {
        let model = rust_model(cx, &text());
        let check = |model: &TextModel| {
            for block in blocks(model) {
                let expected = model.string_and_comment_ranges(block.clone());
                assert_eq!(
                    model.bracket_skip_ranges(block.clone()),
                    expected,
                    "{block:?}"
                );
            }
        };
        let cached = |model: &TextModel| {
            let mut blocks: Vec<u32> = model.skip_spans.borrow().blocks.keys().copied().collect();
            blocks.sort();
            blocks
        };
        // Typing in the last block leaves the others cached.
        model.read_with(cx, |model, _| check(model));
        model.update(cx, |model, cx| {
            let end = model.buffer().len();
            model.edit([(end - 3..end - 3, "x")], cx).unwrap();
        });
        cx.run_until_parked();
        model.read_with(cx, |model, _| {
            let last = model.buffer().rope().max_point().row / B;
            assert_eq!(cached(model), (0..last).collect::<Vec<_>>());
            check(model);
        });
        // A line break shifts the later blocks, kept by the range of the
        // parsed text they map to until the parse.
        model.update(cx, |model, cx| model.edit([(3..3, "\n")], cx).unwrap());
        model.read_with(cx, |model, _| {
            check(model);
            assert!(!model.skip_spans.borrow().shifted.is_empty());
            check(model);
        });
        cx.run_until_parked();
        model.read_with(cx, |model, _| {
            assert!(model.skip_spans.borrow().shifted.is_empty());
            check(model);
        });
        // A small deterministic generator for the edits.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let insertions = [
            "x", "(", ")", "{", "}", "[", "]", "\"", "'", "/*", "*/", "//", "\n", "\n\n", "r#\"",
            "\"#", "\\", " ",
        ];
        for step in 0..120 {
            model.update(cx, |model, cx| {
                let rope = model.buffer().rope();
                let len = rope.len();
                // Near block boundaries often.
                let at = if next(3) == 0 {
                    let row = next((rope.max_point().row / B) as usize + 1) as u32 * B;
                    rope.point_to_offset(text::Point::new(row.min(rope.max_point().row), 0))
                } else {
                    next(len + 1)
                };
                let at = rope.clip_offset(at, text::Bias::Left);
                let end = if next(4) == 0 {
                    rope.clip_offset((at + next(40)).min(len), text::Bias::Right)
                } else {
                    at
                };
                let text = insertions[next(insertions.len())];
                model.edit([(at..end, text)], cx).unwrap();
            });
            // While the parse lags, then once it has caught up.
            model.read_with(cx, |model, _| check(model));
            if step % 3 != 2 {
                cx.run_until_parked();
                model.read_with(cx, |model, _| check(model));
            }
        }
    }

    /// A parse starts the cache over.
    #[gpui::test]
    fn cached_blocks_follow_the_parse(cx: &mut TestAppContext) {
        let model = rust_model(cx, "a();\n// (\nb();\n");
        let skip = |model: &Entity<TextModel>, cx: &mut TestAppContext| {
            model.read_with(cx, |model, _| {
                model.bracket_skip_ranges(0..model.buffer().len())
            })
        };
        assert_eq!(skip(&model, cx), vec![5..9]);
        // The comment becomes code.
        model.update(cx, |model, cx| model.edit([(5..7, "  ")], cx).unwrap());
        cx.run_until_parked();
        assert_eq!(skip(&model, cx), Vec::<Range<usize>>::new());
        // And a comment again, after a forced retokenize too.
        model.update(cx, |model, cx| model.edit([(0..0, "//")], cx).unwrap());
        cx.run_until_parked();
        assert_eq!(skip(&model, cx), vec![0..6]);
        model.update(cx, |model, cx| model.force_retokenize(cx));
        assert_eq!(skip(&model, cx), vec![0..6]);
    }
}
