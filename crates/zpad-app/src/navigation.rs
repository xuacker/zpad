//! Go to Definition / Find References as gpui-monaco providers.
//!
//! The provider wraps ZPad's existing tree-sitter symbol search and text
//! search so Ctrl/Cmd-hover links, Ctrl/Cmd-click, F12, Alt+F12 peek,
//! Shift+F12 references and the editor context menu all share one path.
//! The lightweight tree-sitter search stays on the interactive worker pool;
//! dropping the returned task cancels a workspace scan.

use std::cell::RefCell;
use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use gpui::{App, AppContext as _, Entity, SharedString, Task};
use gpui_monaco::TextModel;
use gpui_monaco::providers::{
    DefinitionProvider, LanguageSelector, Location, ProviderContext, ReferenceContext,
    ReferenceProvider,
};
use gpui_monaco::syntax::LanguageRegistry;
use gpui_monaco::text::{PointUtf16, Rope};
use zpad_core::search::{SearchOptions, Searcher};

/// Largest active/open document searched by a provider request.
const MAX_SEARCH_TEXT_BYTES: usize = 2 << 20;
/// Total text of other open documents per request; Ctrl/Cmd-hover can ask
/// often, so a large stack of open files stays cheap to inspect.
const MAX_OPEN_DOC_TOTAL_BYTES: usize = 4 << 20;
/// Most definitions returned per request, matching the old lookup limit.
const MAX_DEFINITIONS: usize = 8;
/// Most references returned per request. The old workspace search had a
/// larger display limit, but a peek list this size is already impractical.
const MAX_REFERENCES: usize = 1_000;
/// Open documents searched in addition to the active document.
const MAX_OPEN_DOCS: usize = 16;

fn perf_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("ZPAD_PERF").is_some())
}

/// State shared between ZPad and the global providers.
#[derive(Clone, Default)]
pub struct NavigationContext {
    inner: Rc<RefCell<NavigationState>>,
}

#[derive(Default)]
struct NavigationState {
    workspace_root: Option<PathBuf>,
    show_hidden: bool,
    lsp: Option<crate::lsp::LspHandle>,
}

impl NavigationContext {
    pub fn set_workspace_root(&self, root: Option<PathBuf>) {
        self.inner.borrow_mut().workspace_root = root;
    }

    pub fn set_show_hidden(&self, show_hidden: bool) {
        self.inner.borrow_mut().show_hidden = show_hidden;
    }

    pub fn set_lsp_handle(&self, lsp: crate::lsp::LspHandle) {
        self.inner.borrow_mut().lsp = Some(lsp);
    }

    fn lsp_serves(&self, resource: &str, feature: fn(&zpad_lsp::Capabilities) -> bool) -> bool {
        let lsp = self.inner.borrow().lsp.clone();
        lsp.is_some_and(|lsp| lsp.serves_with(resource, feature))
    }

    fn snapshot(&self) -> (Option<PathBuf>, bool) {
        let state = self.inner.borrow();
        (state.workspace_root.clone(), state.show_hidden)
    }
}

/// The `file://` URI ZPad uses for a path. Reserved characters are encoded
/// before the engine normalizes it, so a `#` or `?` in a file name stays part
/// of the path instead of becoming a fragment or query.
pub fn file_uri(path: &Path) -> SharedString {
    let path = path.to_string_lossy();
    let mut raw = String::with_capacity(path.len() + 8);
    raw.push_str("file://");
    for byte in path.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            raw.push(*byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(raw, "%{byte:02X}");
        }
    }
    gpui_monaco::normalize_uri(&raw).into()
}

/// Decodes a `file://` URI into a local path; other schemes return `None`.
pub fn path_from_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = |byte: u8| -> Option<u8> {
                match byte {
                    b'0'..=b'9' => Some(byte - b'0'),
                    b'a'..=b'f' => Some(byte - b'a' + 10),
                    b'A'..=b'F' => Some(byte - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                decoded.push(high << 4 | low);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(decoded).ok().map(PathBuf::from)
}

/// Reads an unopened file for the peek view. Only small UTF-8 text files are
/// resolved; open models are found directly by the engine's registry.
pub fn resolve_model_for_uri(uri: &str, cx: &mut App) -> Option<Entity<TextModel>> {
    let path = path_from_uri(uri)?;
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SEARCH_TEXT_BYTES as u64 {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    Some(cx.new(|_| TextModel::new(&text).with_uri(uri)))
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn utf16_column_to_byte(line: &str, column: u32) -> usize {
    let mut units = 0u32;
    for (index, ch) in line.char_indices() {
        if units >= column {
            return index;
        }
        units += ch.len_utf16() as u32;
    }
    line.len()
}

/// The identifier at a UTF-16 column, including the identifier ending just
/// before the cursor (where F12 placed the cursor in the old path).
fn identifier_at_column(line: &str, column: u32) -> Option<(String, u32, u32)> {
    let previous_char = |offset: usize| line[..offset].char_indices().next_back();
    let offset = utf16_column_to_byte(line, column).min(line.len());
    let at_word = line[offset..].chars().next().is_some_and(is_word_char);
    // If the cursor is at the end of a word or on its boundary, step back.
    let offset = if at_word {
        offset
    } else {
        let (previous_start, ch) = previous_char(offset)?;
        if !is_word_char(ch) {
            return None;
        }
        previous_start
    };
    let mut start = offset;
    while let Some((previous_start, ch)) = previous_char(start) {
        if is_word_char(ch) {
            start = previous_start;
        } else {
            break;
        }
    }
    let mut end = offset;
    while let Some(ch) = line[end..].chars().next() {
        if is_word_char(ch) {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    if start == end {
        return None;
    }
    let word = &line[start..end];
    let start_column = line[..start].encode_utf16().count() as u32;
    let end_column = line[..end].encode_utf16().count() as u32;
    Some((word.to_string(), start_column, end_column))
}

#[derive(Clone)]
struct QueryInputs {
    active_path: Option<PathBuf>,
    language_id: Option<String>,
    active_rope: Rope,
    word: String,
    word_utf16_len: u32,
    cursor_row: u32,
    origin: Range<PointUtf16>,
    open_docs: Vec<(PathBuf, Rope)>,
    workspace_root: Option<PathBuf>,
    show_hidden: bool,
    registry: Arc<LanguageRegistry>,
}

/// Copies a rope's text for searching, refusing documents above the search
/// cap. Extraction happens on the worker thread, never the UI thread.
fn text_for_rope(rope: &Rope) -> Option<String> {
    (rope.len() <= MAX_SEARCH_TEXT_BYTES).then(|| rope.text_for_range(0..rope.len()))
}

fn collect_query_inputs(
    context: &ProviderContext,
    position: PointUtf16,
    state: &NavigationContext,
    cx: &App,
) -> Option<QueryInputs> {
    let rope = context.snapshot.rope();
    if position.row >= rope.line_count() {
        return None;
    }
    let line = rope.line(position.row);
    let (word, start_column, end_column) = identifier_at_column(&line, position.column)?;
    let word_utf16_len = word.encode_utf16().count() as u32;
    let origin =
        PointUtf16::new(position.row, start_column)..PointUtf16::new(position.row, end_column);
    let active_path = context
        .uri
        .as_deref()
        .or(Some(context.resource.as_ref()))
        .and_then(path_from_uri);
    let active_rope = rope.clone();

    let mut open_docs = Vec::new();
    let mut open_doc_bytes = 0usize;
    let mut seen_paths = HashSet::new();
    if let Some(path) = &active_path {
        seen_paths.insert(path.clone());
    }
    for model in gpui_monaco::models(cx) {
        if open_docs.len() >= MAX_OPEN_DOCS {
            break;
        }
        let model = model.read(cx);
        if model.resource() == &context.resource {
            continue;
        }
        let Some(uri) = model.uri() else {
            continue;
        };
        let Some(path) = path_from_uri(uri) else {
            continue;
        };
        if !seen_paths.insert(path.clone()) {
            continue;
        }
        let rope = model.buffer().rope();
        let len = rope.len();
        if len > MAX_SEARCH_TEXT_BYTES || open_doc_bytes + len > MAX_OPEN_DOC_TOTAL_BYTES {
            continue;
        }
        open_doc_bytes += len;
        // Ropes are Arc-backed: cloning a snapshot is O(1); the worker copies
        // text only for the documents it actually reaches.
        open_docs.push((path, rope.clone()));
    }

    let (workspace_root, show_hidden) = state.snapshot();
    let workspace_root = workspace_root.or_else(|| {
        active_path
            .as_ref()
            .and_then(|path| path.parent())
            .map(Path::to_path_buf)
    });
    Some(QueryInputs {
        active_path,
        language_id: context.language_id.as_ref().map(|id| id.to_string()),
        active_rope,
        word,
        word_utf16_len,
        cursor_row: position.row,
        origin,
        open_docs,
        workspace_root,
        show_hidden,
        registry: gpui_monaco::language_registry(cx),
    })
}

fn definition_location(candidate: &crate::DefinitionCandidate, inputs: &QueryInputs) -> Location {
    let same_model = candidate.path.as_os_str().is_empty()
        || inputs
            .active_path
            .as_ref()
            .is_some_and(|path| path == &candidate.path)
        || (inputs.active_path.is_none() && candidate.path.as_os_str().is_empty());
    let uri = if same_model {
        None
    } else {
        Some(file_uri(&candidate.path))
    };
    let start = PointUtf16::new(candidate.line, candidate.column);
    let end = PointUtf16::new(
        candidate.line,
        candidate.column.saturating_add(inputs.word_utf16_len),
    );
    Location {
        uri,
        range: start..end,
        origin_selection_range: Some(inputs.origin.clone()),
        target_selection_range: Some(start..end),
    }
}

fn dedup_locations(locations: &mut Vec<Location>) {
    let mut seen = HashSet::new();
    locations.retain(|location| {
        seen.insert((
            location.uri.clone(),
            location.range.start.row,
            location.range.start.column,
        ))
    });
}

fn resolve_definitions_sync(inputs: &QueryInputs, cancel: &AtomicBool) -> Vec<Location> {
    if cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let active_text = text_for_rope(&inputs.active_rope);
    let local = match (inputs.active_path.as_ref(), active_text.as_deref()) {
        (Some(path), Some(text)) => crate::find_definition_in_text(
            path,
            text,
            &inputs.word,
            Some(inputs.cursor_row),
            &inputs.registry,
            MAX_DEFINITIONS,
        ),
        (None, Some(text)) => crate::find_definition_in_language(
            text,
            &inputs.word,
            inputs.language_id.as_deref(),
            &inputs.registry,
            MAX_DEFINITIONS,
        ),
        _ => Vec::new(),
    };
    if !local.is_empty() {
        let mut locations: Vec<Location> = local
            .iter()
            .map(|candidate| definition_location(candidate, inputs))
            .collect();
        dedup_locations(&mut locations);
        return locations;
    }
    if active_text.is_none() && inputs.active_path.is_some() {
        return Vec::new();
    }

    let mut searched_paths = HashSet::new();
    if let Some(path) = &inputs.active_path {
        searched_paths.insert(path.clone());
    }
    for (path, rope) in &inputs.open_docs {
        if cancel.load(Ordering::Relaxed) {
            return Vec::new();
        }
        if !searched_paths.insert(path.clone()) {
            continue;
        }
        let Some(text) = text_for_rope(rope) else {
            continue;
        };
        let found = crate::find_definition_in_text(
            path,
            &text,
            &inputs.word,
            None,
            &inputs.registry,
            MAX_DEFINITIONS,
        );
        if !found.is_empty() {
            let mut locations: Vec<Location> = found
                .iter()
                .map(|candidate| definition_location(candidate, inputs))
                .collect();
            dedup_locations(&mut locations);
            return locations;
        }
    }

    let Some(root) = inputs.workspace_root.as_ref() else {
        return Vec::new();
    };
    let mut files = Vec::new();
    crate::collect_search_files_limited(
        root,
        inputs.show_hidden,
        cancel,
        crate::WORKSPACE_SYMBOL_FILE_LIMIT,
        &mut files,
    );
    let mut found_locations = Vec::new();
    for file in files {
        if cancel.load(Ordering::Relaxed) || found_locations.len() >= MAX_DEFINITIONS {
            break;
        }
        if !searched_paths.insert(file.clone()) {
            continue;
        }
        if !crate::languages::path_has_workspace_symbols(&file, &inputs.registry) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&file) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_SEARCH_TEXT_BYTES as u64 {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let remaining = MAX_DEFINITIONS - found_locations.len();
        let found = crate::find_definition_in_text(
            &file,
            &text,
            &inputs.word,
            None,
            &inputs.registry,
            remaining,
        );
        for candidate in found {
            found_locations.push(definition_location(&candidate, inputs));
        }
    }
    dedup_locations(&mut found_locations);
    found_locations
}

fn append_reference_locations(
    text: &str,
    uri: Option<SharedString>,
    word_utf16_len: u32,
    searcher: &Searcher,
    cancel: &AtomicBool,
    out: &mut Vec<Location>,
) -> bool {
    if out.len() >= MAX_REFERENCES || cancel.load(Ordering::Relaxed) {
        return true;
    }
    let (hits, cancelled) =
        searcher.search_cancellable(text, MAX_REFERENCES - out.len(), Some(cancel));
    for hit in hits {
        let line_start = text[..hit.start]
            .rfind('\n')
            .map(|index| index + 1)
            .unwrap_or(0);
        let column = text[line_start..hit.start].encode_utf16().count() as u32;
        let start = PointUtf16::new(hit.line as u32, column);
        let end = PointUtf16::new(hit.line as u32, column.saturating_add(word_utf16_len));
        out.push(Location {
            uri: uri.clone(),
            range: start..end,
            ..Default::default()
        });
    }
    cancelled || out.len() >= MAX_REFERENCES
}

fn resolve_references_sync(
    inputs: &QueryInputs,
    include_declaration: bool,
    cancel: &AtomicBool,
) -> Vec<Location> {
    if cancel.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let Ok(searcher) = Searcher::new(
        &inputs.word,
        SearchOptions {
            case_sensitive: true,
            whole_word: true,
            regex: false,
        },
    ) else {
        return Vec::new();
    };
    let mut locations = Vec::new();
    let mut searched_paths = HashSet::new();
    if let Some(path) = &inputs.active_path {
        searched_paths.insert(path.clone());
    }
    let active_text = text_for_rope(&inputs.active_rope).unwrap_or_default();
    let mut stopped = append_reference_locations(
        &active_text,
        None,
        inputs.word_utf16_len,
        &searcher,
        cancel,
        &mut locations,
    );
    if !stopped {
        for (path, rope) in &inputs.open_docs {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if !searched_paths.insert(path.clone()) {
                continue;
            }
            let Some(text) = text_for_rope(rope) else {
                continue;
            };
            stopped = append_reference_locations(
                &text,
                Some(file_uri(path)),
                inputs.word_utf16_len,
                &searcher,
                cancel,
                &mut locations,
            );
            if stopped {
                break;
            }
        }
    }
    if !stopped && let Some(root) = inputs.workspace_root.as_ref() {
        let mut files = Vec::new();
        crate::collect_search_files_limited(
            root,
            inputs.show_hidden,
            cancel,
            crate::WORKSPACE_SYMBOL_FILE_LIMIT,
            &mut files,
        );
        for file in files {
            if cancel.load(Ordering::Relaxed) || locations.len() >= MAX_REFERENCES {
                break;
            }
            if !searched_paths.insert(file.clone()) {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&file) else {
                continue;
            };
            if !meta.is_file() || meta.len() > MAX_SEARCH_TEXT_BYTES as u64 {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            append_reference_locations(
                &text,
                Some(file_uri(&file)),
                inputs.word_utf16_len,
                &searcher,
                cancel,
                &mut locations,
            );
        }
    }
    if !include_declaration && !cancel.load(Ordering::Relaxed) {
        let definitions = resolve_definitions_sync(inputs, cancel);
        let declaration_keys: HashSet<_> = definitions
            .into_iter()
            .map(|location| {
                (
                    location.uri,
                    location.range.start.row,
                    location.range.start.column,
                )
            })
            .collect();
        locations.retain(|location| {
            !declaration_keys.contains(&(
                location.uri.clone(),
                location.range.start.row,
                location.range.start.column,
            ))
        });
    }
    dedup_locations(&mut locations);
    locations
}

fn spawn_locations_task(
    kind: &'static str,
    job: impl FnOnce(Arc<AtomicBool>) -> Vec<Location> + Send + 'static,
    cx: &mut App,
) -> Task<anyhow::Result<Vec<Location>>> {
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let rx = crate::tasks::submit(crate::tasks::TaskLane::Interactive, move || {
        let started = perf_enabled().then(Instant::now);
        let locations = job(worker_cancel);
        if let Some(started) = started {
            tracing::info!(
                target: "zpad_perf",
                phase = "navigation",
                kind,
                ms = started.elapsed().as_secs_f64() * 1000.0,
                found = locations.len(),
            );
        }
        locations
    });
    cx.spawn(async move |_| -> anyhow::Result<Vec<Location>> {
        struct CancelGuard(Arc<AtomicBool>);
        impl Drop for CancelGuard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let _guard = CancelGuard(cancel);
        match rx.recv().await {
            Ok(locations) => Ok(locations),
            Err(_) => Ok(Vec::new()),
        }
    })
}

struct ZPadDefinitionProvider {
    state: NavigationContext,
}

impl DefinitionProvider for ZPadDefinitionProvider {
    fn provide_definition(
        &self,
        context: &ProviderContext,
        position: PointUtf16,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<Location>>> {
        if self
            .state
            .lsp_serves(context.resource.as_ref(), |caps| caps.definition)
        {
            return Task::ready(Ok(Vec::new()));
        }
        let started = perf_enabled().then(Instant::now);
        let Some(inputs) = collect_query_inputs(context, position, &self.state, cx) else {
            return Task::ready(Ok(Vec::new()));
        };
        if let Some(started) = started {
            tracing::info!(
                target: "zpad_perf",
                phase = "navigation input",
                kind = "definition",
                ms = started.elapsed().as_secs_f64() * 1000.0,
            );
        }
        spawn_locations_task(
            "definition",
            move |cancel| resolve_definitions_sync(&inputs, &cancel),
            cx,
        )
    }
}

struct ZPadReferenceProvider {
    state: NavigationContext,
}

impl ReferenceProvider for ZPadReferenceProvider {
    fn provide_references(
        &self,
        context: &ProviderContext,
        position: PointUtf16,
        reference_context: ReferenceContext,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<Location>>> {
        if self
            .state
            .lsp_serves(context.resource.as_ref(), |caps| caps.references)
        {
            return Task::ready(Ok(Vec::new()));
        }
        let started = perf_enabled().then(Instant::now);
        let Some(inputs) = collect_query_inputs(context, position, &self.state, cx) else {
            return Task::ready(Ok(Vec::new()));
        };
        if let Some(started) = started {
            tracing::info!(
                target: "zpad_perf",
                phase = "navigation input",
                kind = "references",
                ms = started.elapsed().as_secs_f64() * 1000.0,
            );
        }
        spawn_locations_task(
            "references",
            move |cancel| {
                resolve_references_sync(&inputs, reference_context.include_declaration, &cancel)
            },
            cx,
        )
    }
}

/// Registers the definition and reference providers for every model.
pub fn register_providers(cx: &mut App, state: NavigationContext) {
    let _ = gpui_monaco::providers::register_definition_provider(
        cx,
        LanguageSelector::All,
        ZPadDefinitionProvider {
            state: state.clone(),
        },
    );
    let _ = gpui_monaco::providers::register_reference_provider(
        cx,
        LanguageSelector::All,
        ZPadReferenceProvider { state },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uris_round_trip_and_percent_decode() {
        let path = Path::new("/tmp/a b/c#d.rs");
        let uri = file_uri(path);
        assert_eq!(uri, "file:///tmp/a%20b/c%23d.rs");
        assert_eq!(path_from_uri(&uri), Some(path.to_path_buf()));
        assert_eq!(
            path_from_uri("file:///tmp/%E4%B8%AD%E6%96%87.go"),
            Some(PathBuf::from("/tmp/中文.go"))
        );
        assert_eq!(path_from_uri("history://tmp/a.rs"), None);
        assert_eq!(path_from_uri("inmemory://model/1"), None);
    }

    #[test]
    fn identifier_extraction_matches_utf16_positions() {
        assert_eq!(
            identifier_at_column("let value = compute();", 8),
            Some(("value".into(), 4, 9))
        );
        assert_eq!(
            identifier_at_column("let value = compute();", 9),
            Some(("value".into(), 4, 9))
        );
        assert_eq!(
            identifier_at_column("fn 中文_name()", 7),
            Some(("中文_name".into(), 3, 10))
        );
        assert_eq!(identifier_at_column("  +  ", 2), None);
    }

    #[test]
    fn reference_search_converts_columns_to_utf16() {
        let searcher = Searcher::new(
            "word",
            SearchOptions {
                case_sensitive: true,
                whole_word: true,
                regex: false,
            },
        )
        .unwrap();
        let cancel = AtomicBool::new(false);
        let mut locations = Vec::new();
        append_reference_locations(
            "// 中文 word\nlet word_value = word;\n",
            None,
            4,
            &searcher,
            &cancel,
            &mut locations,
        );
        assert_eq!(locations.len(), 2);
        assert_eq!(locations[0].range.start, PointUtf16::new(0, 6));
        assert_eq!(locations[1].range.start, PointUtf16::new(1, 17));
    }
}
