//! Qem-backed huge-file editing view.
//!
//! Normal documents stay on `TextModel`/gpui-monaco; files above the
//! configured huge-file threshold use Qem as a second, isolated engine. Qem
//! owns its mmap/piece-table and background indexing; this module keeps the
//! GPUI view state separate from the `DocumentSession`, leases the session to
//! background workers for heavy operations, and records an operation journal
//! for stable ZPad diff files.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui::{FocusHandle, ScrollStrategy, UniformListScrollHandle};
pub use qem::TextPosition as QemPosition;
use qem::{
    Document, DocumentEncoding, DocumentOpenOptions, DocumentSession, MaintenanceAction,
    RegexSearchQuery, SearchMatch, TextPosition, TextRange, TextSelection, ViewportRequest,
};
use zpad_core::encoding::Encoding;
use zpad_core::qem_diff::{self, DiffBase, QemEditOp};
use zpad_core::transaction::{FileIdentity, TransactionLog, TransactionPhase, TransactionRecord};

const VIEWPORT_MAX_COLS: usize = 4096;
const FLUSH_IDLE: Duration = Duration::from_millis(300);
const MAINTENANCE_CHECK_INTERVAL: Duration = Duration::from_secs(30);
const MAINTENANCE_IDLE: Duration = Duration::from_secs(30);
const MAX_REPLACE_APPLY_HITS: usize = 1_000_000;
const REPLACE_PREVIEW_SAMPLES: usize = 12;

#[derive(Clone, Debug)]
pub struct QemHit {
    pub start: TextPosition,
    pub end: TextPosition,
}

#[derive(Clone, Debug)]
pub struct QemSearchResult {
    pub request_id: u64,
    pub hits: Vec<QemHit>,
    pub total_matches: u64,
    pub truncated: bool,
    pub cancelled: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct QemReplacePreviewResult {
    pub request_id: u64,
    pub revision: u64,
    pub total_matches: u64,
    pub affected_lines: u64,
    pub samples: Vec<String>,
    pub cancelled: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct QemReplaceApplied {
    pub replaced: u64,
    pub error: Option<String>,
    pub cancelled: bool,
}

/// Save failure reported asynchronously by the Qem save worker. The
/// conflict check and journal write used to run on the UI thread, but both
/// touch disk and now happen on the worker before the save starts.
#[derive(Clone, Debug)]
pub enum QemSaveError {
    Conflict { path: PathBuf, reason: String },
    Other(String),
}

impl std::fmt::Display for QemSaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Conflict { path, reason } => {
                write!(f, "{} changed on disk ({reason})", path.display())
            }
            Self::Other(message) => f.write_str(message),
        }
    }
}

#[derive(Clone, Debug)]
pub struct QemSaveFinished {
    pub path: PathBuf,
    pub batch: bool,
    pub result: Result<(), QemSaveError>,
    pub size: u64,
    pub modified: SystemTime,
}

#[derive(Clone, Debug)]
pub struct QemLoadFinished {
    pub result: Result<(), String>,
    pub recovered: bool,
    pub stale_sidecar: bool,
    pub size: u64,
    pub modified: SystemTime,
}

#[derive(Clone, Debug)]
pub struct QemMaintenanceFinished {
    pub result: Result<String, String>,
}

#[derive(Clone, Debug)]
pub struct QemDiffExportOutcome {
    pub path: PathBuf,
    pub ops: usize,
    pub result: Result<(), String>,
}

#[derive(Clone, Debug)]
pub struct QemDiffApplyOutcome {
    pub target: PathBuf,
    pub result: Result<(), String>,
}

#[derive(Clone, Debug)]
pub enum QemEvent {
    LoadFinished(QemLoadFinished),
    SaveProgress { written: u64, total: u64 },
    SaveFinished(QemSaveFinished),
    SearchFinished(QemSearchResult),
    ReplacePreviewReady(QemReplacePreviewResult),
    ReplaceApplied(QemReplaceApplied),
    MaintenanceFinished(QemMaintenanceFinished),
    FlushFailed { error: String },
}

#[derive(Clone, Debug)]
pub enum QemSaveStartError {
    Busy(String),
    Other(String),
}

#[derive(Clone, Debug)]
pub struct QemSaveProgress {
    pub written: u64,
    pub total: u64,
}

#[derive(Clone, Debug)]
pub struct QemDiffSnapshot {
    pub base_path: PathBuf,
    pub base_identity: FileIdentity,
    pub encoding: String,
    pub line_ending: String,
    pub ops: Vec<QemEditOp>,
}

#[derive(Clone, Debug)]
struct JournalOp {
    line0: usize,
    col0: usize,
    len_chars: usize,
    old: String,
    new: String,
    /// Position immediately after this operation's `new` text.
    end_line: usize,
    end_col: usize,
}

#[derive(Clone, Debug)]
struct RedoEdit {
    op: JournalOp,
    /// Position immediately after `op.old` in the document after undo.
    end_before: TextPosition,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ViewportCache {
    first: usize,
    lines: Vec<String>,
}

struct SearchJob {
    cancel: Arc<AtomicBool>,
    rx: async_channel::Receiver<JobMessage>,
}

struct PendingSearch {
    request_id: u64,
    query: String,
    regex: bool,
    max_hits: usize,
    cancel: Arc<AtomicBool>,
}

struct ReplacePreviewJob {
    cancel: Arc<AtomicBool>,
    rx: async_channel::Receiver<JobMessage>,
}

struct ReplaceApplyJob {
    cancel: Arc<AtomicBool>,
    rx: async_channel::Receiver<JobMessage>,
}

struct SaveJob {
    rx: async_channel::Receiver<JobMessage>,
}

struct MaintenanceJob {
    rx: async_channel::Receiver<JobMessage>,
}

enum BackgroundJob {
    Save(SaveJob),
    Search(SearchJob),
    ReplacePreview(ReplacePreviewJob),
    ReplaceApply(ReplaceApplyJob),
    Maintenance(MaintenanceJob),
}

impl BackgroundJob {
    fn label(&self) -> &'static str {
        match self {
            Self::Save(_) => "saving",
            Self::Search(_) => "searching",
            Self::ReplacePreview(_) => "preparing replace",
            Self::ReplaceApply(_) => "replacing",
            Self::Maintenance(_) => "compacting",
        }
    }

    fn receiver(&self) -> &async_channel::Receiver<JobMessage> {
        match self {
            Self::Save(job) => &job.rx,
            Self::Search(job) => &job.rx,
            Self::ReplacePreview(job) => &job.rx,
            Self::ReplaceApply(job) => &job.rx,
            Self::Maintenance(job) => &job.rx,
        }
    }

    fn cancel_flag(&self) -> Option<Arc<AtomicBool>> {
        match self {
            Self::Search(job) => Some(job.cancel.clone()),
            Self::ReplacePreview(job) => Some(job.cancel.clone()),
            Self::ReplaceApply(job) => Some(job.cancel.clone()),
            Self::Save(_) | Self::Maintenance(_) => None,
        }
    }
}

/// Result of the background open-info probe (sidecar presence, file
/// identity sample and metadata) started alongside `open_async`.
struct QemOpenInfo {
    had_sidecar: bool,
    identity: Option<FileIdentity>,
    size: u64,
    modified: SystemTime,
}

impl Default for QemOpenInfo {
    fn default() -> Self {
        Self {
            had_sidecar: false,
            identity: None,
            size: 0,
            modified: UNIX_EPOCH,
        }
    }
}

fn spawn_open_info(path: PathBuf) -> Result<async_channel::Receiver<QemOpenInfo>, std::io::Error> {
    let (tx, rx) = async_channel::bounded(1);
    std::thread::Builder::new()
        .name("zpad-qem-open-info".into())
        .spawn(move || {
            let started = Instant::now();
            let had_sidecar = qem_editlog_path(&path).is_file();
            let identity_started = Instant::now();
            let identity = FileIdentity::capture(&path, false).ok();
            crate::perf_log::log_sync_io(
                "qem.identity.capture",
                identity_started.elapsed(),
                path.display(),
            );
            let meta = std::fs::metadata(&path).ok();
            let info = QemOpenInfo {
                had_sidecar,
                identity,
                size: meta.as_ref().map(|meta| meta.len()).unwrap_or(0),
                modified: meta
                    .and_then(|meta| meta.modified().ok())
                    .unwrap_or(UNIX_EPOCH),
            };
            crate::perf_log::log_sync_io("qem.open.info", started.elapsed(), path.display());
            let _ = tx.send_blocking(info);
        })?;
    Ok(rx)
}

enum JobMessage {
    Progress {
        written: u64,
        total: u64,
    },
    SaveDone {
        path: PathBuf,
        batch: bool,
        session: Option<DocumentSession>,
        result: Result<(), QemSaveError>,
        new_identity: Option<FileIdentity>,
        size: u64,
        modified: SystemTime,
    },
    SearchDone {
        session: Option<DocumentSession>,
        result: QemSearchResult,
    },
    ReplacePreviewDone {
        session: Option<DocumentSession>,
        result: QemReplacePreviewResult,
    },
    ReplaceApplyDone {
        session: Option<DocumentSession>,
        result: QemReplaceApplied,
        journal: Vec<JournalOp>,
        cursor: Option<TextPosition>,
    },
    MaintenanceDone {
        session: Option<DocumentSession>,
        result: Result<String, String>,
    },
}

pub struct QemState {
    session: Option<DocumentSession>,
    path: PathBuf,
    pub cursor: TextPosition,
    pub anchor: TextPosition,
    pub scroll: UniformListScrollHandle,
    pub focus: FocusHandle,
    pub horizontal_cols: usize,
    pub find_query: String,
    loading: bool,
    had_sidecar_before_load: bool,
    /// Background open-info result: identity sampling, metadata and sidecar
    /// stat all run on a helper thread so the UI never reads the file.
    open_info_rx: Option<async_channel::Receiver<QemOpenInfo>>,
    open_info_ready: Option<QemOpenInfo>,
    pending_load_result: Option<Result<(), String>>,
    data_dir: Option<PathBuf>,
    encoding_label_cached: String,
    file_len_cached: usize,
    line_count_cached: usize,
    dirty_cached: bool,
    indexing_cached: bool,
    line_ending_cached: String,
    last_viewport: Option<ViewportCache>,
    job: Option<BackgroundJob>,
    pending_search: Option<PendingSearch>,
    events: VecDeque<QemEvent>,
    edit_revision: u64,
    base_identity: Option<FileIdentity>,
    journal: Vec<JournalOp>,
    undo_stack: Vec<JournalOp>,
    redo_stack: Vec<RedoEdit>,
    op_history_active: bool,
    diff_recording: bool,
    diff_unavailable_reason: Option<String>,
    pending_flush: bool,
    last_edit_at: Option<Instant>,
    last_flush_at: Option<Instant>,
    last_maintenance_check: Instant,
    last_maintenance_at: Option<Instant>,
    last_save_progress: Option<QemSaveProgress>,
}

impl QemState {
    #[cfg(test)]
    pub fn open_with_data_dir(
        path: PathBuf,
        encoding: Encoding,
        focus: FocusHandle,
        scroll: UniformListScrollHandle,
        data_dir: Option<PathBuf>,
    ) -> Result<Self, String> {
        let mut session = DocumentSession::new();
        let fallback = qem_encoding(encoding);
        session
            .open_file_with_options(
                path.clone(),
                DocumentOpenOptions::new().with_auto_encoding_detection_and_fallback(fallback),
            )
            .map_err(|error| error.to_string())?;
        session.after_document_frame();
        let recovered = session.is_dirty();
        let mut state = Self::shell(path, focus, scroll, data_dir);
        state.session = Some(session);
        state.refresh_metadata();
        state.capture_base_identity();
        if recovered {
            state.diff_recording = false;
            state.diff_unavailable_reason = Some(
                "Qem recovered an unsaved session; save once to start a new diff baseline".into(),
            );
        }
        Ok(state)
    }

    pub fn open_async(
        path: PathBuf,
        encoding: Encoding,
        focus: FocusHandle,
        scroll: UniformListScrollHandle,
        data_dir: Option<PathBuf>,
    ) -> Result<Self, String> {
        let mut session = DocumentSession::new();
        let fallback = qem_encoding(encoding);
        session
            .open_file_async_with_auto_encoding_detection_and_fallback(path.clone(), fallback)
            .map_err(|error| error.to_string())?;
        let mut state = Self::shell(path.clone(), focus, scroll, data_dir);
        state.session = Some(session);
        state.loading = true;
        state.indexing_cached = true;
        match spawn_open_info(path.clone()) {
            Ok(rx) => state.open_info_rx = Some(rx),
            Err(_) => {
                // Thread creation failed: fall back to an in-place probe so
                // the document can still open. Practically unreachable on
                // supported systems, and not on the hot path.
                let had_sidecar = qem_editlog_path(&path).is_file();
                let identity = FileIdentity::capture(&path, false).ok();
                let meta = std::fs::metadata(&path).ok();
                state.open_info_ready = Some(QemOpenInfo {
                    had_sidecar,
                    identity,
                    size: meta.as_ref().map(|meta| meta.len()).unwrap_or(0),
                    modified: meta
                        .and_then(|meta| meta.modified().ok())
                        .unwrap_or(UNIX_EPOCH),
                });
            }
        }
        Ok(state)
    }

    fn shell(
        path: PathBuf,
        focus: FocusHandle,
        scroll: UniformListScrollHandle,
        data_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            session: None,
            path,
            cursor: TextPosition::new(0, 0),
            anchor: TextPosition::new(0, 0),
            scroll,
            focus,
            horizontal_cols: 0,
            find_query: String::new(),
            loading: false,
            had_sidecar_before_load: false,
            open_info_rx: None,
            open_info_ready: None,
            pending_load_result: None,
            data_dir,
            encoding_label_cached: "UTF-8".into(),
            file_len_cached: 0,
            line_count_cached: 0,
            dirty_cached: false,
            indexing_cached: false,
            line_ending_cached: "LF".into(),
            last_viewport: None,
            job: None,
            pending_search: None,
            events: VecDeque::new(),
            edit_revision: 0,
            base_identity: None,
            journal: Vec::new(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            op_history_active: false,
            diff_recording: true,
            diff_unavailable_reason: None,
            pending_flush: false,
            last_edit_at: None,
            last_flush_at: None,
            last_maintenance_check: Instant::now(),
            last_maintenance_at: None,
            last_save_progress: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn cursor(&self) -> TextPosition {
        self.cursor
    }

    pub fn anchor(&self) -> TextPosition {
        self.anchor
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn is_busy(&self) -> bool {
        self.job.is_some() || self.loading
    }

    pub fn is_saving(&self) -> bool {
        matches!(self.job, Some(BackgroundJob::Save(_)))
    }

    pub fn needs_fast_poll(&self) -> bool {
        self.loading || self.job.is_some() || self.pending_flush
    }

    pub fn job_label(&self) -> Option<&'static str> {
        if self.loading {
            return Some("opening");
        }
        self.job.as_ref().map(BackgroundJob::label)
    }

    pub fn is_dirty(&self) -> bool {
        match self.session.as_ref() {
            Some(session) if !self.loading => session.is_dirty(),
            _ => self.dirty_cached,
        }
    }

    pub fn is_indexing(&self) -> bool {
        match self.session.as_ref() {
            Some(session) if !self.loading => session.is_indexing(),
            _ => self.indexing_cached,
        }
    }

    pub fn encoding_label(&self) -> String {
        match self.session.as_ref() {
            Some(session) if !self.loading => session.document().encoding().name().to_string(),
            _ => self.encoding_label_cached.clone(),
        }
    }

    pub fn file_len(&self) -> usize {
        match self.session.as_ref() {
            Some(session) if !self.loading => session.file_len(),
            _ => self.file_len_cached,
        }
    }

    pub fn line_count(&self) -> usize {
        match self.session.as_ref() {
            Some(session) if !self.loading => session.display_line_count().max(1),
            _ => self.line_count_cached.max(1),
        }
    }

    pub fn row_count(&self) -> usize {
        self.line_count()
    }

    pub fn loading_progress(&self) -> Option<(u64, u64)> {
        self.session
            .as_ref()
            .filter(|_| self.loading)
            .and_then(|session| session.loading_state())
            .map(|progress| (progress.completed_bytes(), progress.total_bytes()))
    }

    pub fn save_progress(&self) -> Option<QemSaveProgress> {
        self.last_save_progress.clone()
    }

    #[cfg(test)]
    pub fn edit_revision(&self) -> u64 {
        self.edit_revision
    }

    #[cfg(test)]
    pub fn diff_recording_available(&self) -> bool {
        self.diff_recording && self.base_identity.is_some()
    }

    #[cfg(test)]
    pub fn diff_op_count(&self) -> usize {
        self.journal.len()
    }

    pub fn take_events(&mut self) -> Vec<QemEvent> {
        self.events.drain(..).collect()
    }

    fn push_event(&mut self, event: QemEvent) {
        self.events.push_back(event);
    }

    fn refresh_metadata(&mut self) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        if self.loading {
            self.indexing_cached = true;
            return;
        }
        self.encoding_label_cached = session.document().encoding().name().to_string();
        self.file_len_cached = session.file_len();
        self.line_count_cached = session.display_line_count().max(1);
        self.dirty_cached = session.is_dirty();
        self.indexing_cached = session.is_indexing();
        self.line_ending_cached = match session.document().status().line_ending() {
            qem::LineEnding::Lf => "LF".into(),
            qem::LineEnding::Crlf => "CRLF".into(),
            qem::LineEnding::Cr => "CR".into(),
        };
    }

    #[cfg(test)]
    fn capture_base_identity(&mut self) {
        self.base_identity = FileIdentity::capture(&self.path, false).ok();
    }

    fn ensure_ready(&self) -> Result<(), String> {
        if self.loading {
            return Err("The huge file is still opening".into());
        }
        if let Some(job) = &self.job {
            return Err(format!("Qem is busy {}", job.label()));
        }
        if self.session.is_none() {
            return Err("The huge file is busy".into());
        }
        Ok(())
    }

    fn session_ref(&self) -> Result<&DocumentSession, String> {
        self.ensure_ready()?;
        self.session
            .as_ref()
            .ok_or_else(|| "The huge file is busy".into())
    }

    fn session_mut(&mut self) -> Result<&mut DocumentSession, String> {
        self.ensure_ready()?;
        self.session
            .as_mut()
            .ok_or_else(|| "The huge file is busy".into())
    }

    fn mark_edited(&mut self) {
        self.pending_flush = true;
        self.last_edit_at = Some(Instant::now());
        self.refresh_metadata();
    }

    fn record_journal_op(&mut self, op: JournalOp) {
        if !self.diff_recording {
            return;
        }
        self.journal.push(op.clone());
        self.undo_stack.push(op);
        self.redo_stack.clear();
        self.op_history_active = true;
    }

    pub fn clamp_position(&self, position: TextPosition) -> TextPosition {
        match self.session.as_ref() {
            Some(session) if !self.loading => session.document().clamp_position(position),
            _ => position,
        }
    }

    pub fn selection(&self) -> TextSelection {
        TextSelection::new(self.anchor, self.cursor)
    }

    pub fn is_caret(&self) -> bool {
        self.cursor == self.anchor
    }

    pub fn line_len(&self, line0: usize) -> usize {
        match self.session.as_ref() {
            Some(session) if !self.loading => session.document().line_len_chars(line0),
            _ => self
                .last_viewport
                .as_ref()
                .and_then(|cache| {
                    line0
                        .checked_sub(cache.first)
                        .and_then(|offset| cache.lines.get(offset))
                })
                .map(|line| line.chars().count())
                .unwrap_or(0),
        }
    }

    pub fn set_cursor(&mut self, position: TextPosition, extend: bool) {
        let position = self.clamp_position(position);
        self.cursor = position;
        if !extend {
            self.anchor = position;
        }
        self.reveal_cursor();
    }

    pub fn move_cursor(&mut self, movement: CursorMove, page: usize, extend: bool) {
        let mut line = self.cursor.line0();
        let mut col = self.cursor.col0();
        let rows = self.line_count();
        match movement {
            CursorMove::Left => {
                if col > 0 {
                    col -= 1;
                } else if line > 0 {
                    line -= 1;
                    col = self.line_len(line);
                }
            }
            CursorMove::Right => {
                let len = self.line_len(line);
                if col < len {
                    col += 1;
                } else if line + 1 < rows {
                    line += 1;
                    col = 0;
                }
            }
            CursorMove::Up => line = line.saturating_sub(1),
            CursorMove::Down => line = (line + 1).min(rows.saturating_sub(1)),
            CursorMove::PageUp => line = line.saturating_sub(page.max(1)),
            CursorMove::PageDown => line = (line + page.max(1)).min(rows.saturating_sub(1)),
            CursorMove::Home => col = 0,
            CursorMove::End => col = self.line_len(line),
        }
        let col = col.min(self.line_len(line));
        self.set_cursor(TextPosition::new(line, col), extend);
    }

    pub fn viewport_lines(&mut self, first: usize, count: usize) -> Vec<String> {
        if let Some(session) = self.session.as_ref().filter(|_| !self.loading) {
            let request = ViewportRequest::new(first, count)
                .with_columns(self.horizontal_cols, VIEWPORT_MAX_COLS);
            let lines: Vec<String> = session
                .document()
                .read_viewport(request)
                .rows()
                .iter()
                .map(|row| row.text().to_string())
                .collect();
            self.last_viewport = Some(ViewportCache {
                first,
                lines: lines.clone(),
            });
            return lines;
        }
        if self.loading {
            return vec![String::new(); count];
        }
        let mut out = Vec::with_capacity(count);
        if let Some(cache) = self.last_viewport.as_ref() {
            for line in first..first.saturating_add(count) {
                if let Some(offset) = line.checked_sub(cache.first) {
                    out.push(cache.lines.get(offset).cloned().unwrap_or_default());
                } else {
                    out.push(String::new());
                }
            }
        } else {
            out.resize(count, String::new());
        }
        out
    }

    pub fn scroll_to_line(&self, line: usize) {
        let line = line.min(self.line_count().saturating_sub(1));
        self.scroll.scroll_to_item(line, ScrollStrategy::Top);
    }

    pub fn top_line(&self, fallback_row_height: f32) -> usize {
        let state = self.scroll.0.borrow();
        let distance = (-f32::from(state.base_handle.offset().y)).max(0.0);
        let rows = self.line_count();
        let measured = state
            .last_item_size
            .filter(|_| rows > 0)
            .map(|size| f32::from(size.contents.height) / rows as f32)
            .filter(|height| *height >= 1.0);
        let row_height = measured.unwrap_or(fallback_row_height).max(1.0);
        (distance / row_height).floor() as usize
    }

    pub fn scroll_y(&self) -> f32 {
        let offset = self.scroll.0.borrow().base_handle.offset().y;
        (-f32::from(offset)).max(0.0)
    }

    pub fn restore_scroll_y(&self, y: f32, row_height: f32) {
        if y > 0.0 {
            let line = (y / row_height.max(1.0)).floor() as usize;
            self.scroll_to_line(line);
        }
    }

    fn reveal_cursor(&mut self) {
        let line = self.cursor.line0();
        self.scroll.scroll_to_item(line, ScrollStrategy::Nearest);
        let col = self.cursor.col0();
        if col < self.horizontal_cols {
            self.horizontal_cols = col.saturating_sub(8);
        } else if col > self.horizontal_cols + 160 {
            self.horizontal_cols = col.saturating_sub(32);
        }
    }

    pub fn find(&mut self, needle: &str, forward: bool) -> bool {
        if needle.is_empty() || self.ensure_ready().is_err() {
            return false;
        }
        let found = {
            let Some(session) = self.session.as_ref() else {
                return false;
            };
            let document = session.document();
            if forward {
                document.find_next(needle, self.cursor)
            } else {
                document.find_prev(needle, self.cursor)
            }
        };
        let Some(found) = found else {
            return false;
        };
        self.cursor = found.start();
        self.anchor = found.end();
        self.reveal_cursor();
        true
    }

    fn selection_range_and_old(&self) -> Result<(TextPosition, usize, String), String> {
        let session = self.session_ref()?;
        let selection = self.selection();
        let range = session.document().text_range_for_selection(selection);
        let old = session
            .document()
            .read_selection(selection)
            .text()
            .to_string();
        Ok((range.start(), range.len_chars(), old))
    }

    pub fn insert(&mut self, text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Ok(());
        }
        let (start, len_chars, old) = if self.is_caret() {
            (self.cursor, 0, String::new())
        } else {
            self.selection_range_and_old()?
        };
        let cursor = self.cursor;
        let selection = self.selection();
        let new_cursor = {
            let session = self.session_mut()?;
            if selection.is_caret() {
                session
                    .try_insert(cursor, text)
                    .map_err(|error| error.to_string())?
            } else {
                session
                    .try_replace_selection(selection, text)
                    .map_err(|error| error.to_string())?
            }
        };
        let changed = old != text;
        self.cursor = new_cursor;
        self.anchor = new_cursor;
        if changed {
            let op = JournalOp {
                line0: start.line0(),
                col0: start.col0(),
                len_chars,
                old,
                new: text.to_string(),
                end_line: new_cursor.line0(),
                end_col: new_cursor.col0(),
            };
            self.edit_revision = self.edit_revision.wrapping_add(1);
            self.record_journal_op(op);
            self.mark_edited();
        }
        self.reveal_cursor();
        Ok(())
    }

    pub fn backspace(&mut self) -> Result<(), String> {
        let op = if self.is_caret() {
            let session = self.session_ref()?;
            let char_index = session.document().char_index_for_position(self.cursor);
            if char_index == 0 {
                return Ok(());
            }
            let start = session
                .document()
                .position_for_char_index(char_index.saturating_sub(1));
            let old = session
                .document()
                .read_text(TextRange::new(start, 1))
                .text()
                .to_string();
            if old.is_empty() {
                return Ok(());
            }
            JournalOp {
                line0: start.line0(),
                col0: start.col0(),
                len_chars: 1,
                old,
                new: String::new(),
                end_line: start.line0(),
                end_col: start.col0(),
            }
        } else {
            let (start, len_chars, old) = self.selection_range_and_old()?;
            JournalOp {
                line0: start.line0(),
                col0: start.col0(),
                len_chars,
                old,
                new: String::new(),
                end_line: start.line0(),
                end_col: start.col0(),
            }
        };
        let cursor = self.cursor;
        let selection = self.selection();
        let result = {
            let session = self.session_mut()?;
            if selection.is_caret() {
                session
                    .try_backspace(cursor)
                    .map_err(|error| error.to_string())?
            } else {
                session
                    .try_backspace_selection(selection)
                    .map_err(|error| error.to_string())?
            }
        };
        if result.changed() {
            self.cursor = result.cursor();
            self.anchor = self.cursor;
            self.edit_revision = self.edit_revision.wrapping_add(1);
            self.record_journal_op(op);
            self.reveal_cursor();
            self.mark_edited();
        }
        Ok(())
    }

    pub fn delete_forward(&mut self) -> Result<(), String> {
        let op = if self.is_caret() {
            let session = self.session_ref()?;
            let char_index = session.document().char_index_for_position(self.cursor);
            let start = session.document().position_for_char_index(char_index);
            let old = session
                .document()
                .read_text(TextRange::new(start, 1))
                .text()
                .to_string();
            if old.is_empty() {
                return Ok(());
            }
            JournalOp {
                line0: start.line0(),
                col0: start.col0(),
                len_chars: 1,
                old,
                new: String::new(),
                end_line: start.line0(),
                end_col: start.col0(),
            }
        } else {
            let (start, len_chars, old) = self.selection_range_and_old()?;
            JournalOp {
                line0: start.line0(),
                col0: start.col0(),
                len_chars,
                old,
                new: String::new(),
                end_line: start.line0(),
                end_col: start.col0(),
            }
        };
        let cursor = self.cursor;
        let selection = self.selection();
        let result = {
            let session = self.session_mut()?;
            if selection.is_caret() {
                session
                    .try_delete_forward(cursor)
                    .map_err(|error| error.to_string())?
            } else {
                session
                    .try_delete_forward_selection(selection)
                    .map_err(|error| error.to_string())?
            }
        };
        if result.changed() {
            self.cursor = result.cursor();
            self.anchor = self.cursor;
            self.edit_revision = self.edit_revision.wrapping_add(1);
            self.record_journal_op(op);
            self.reveal_cursor();
            self.mark_edited();
        }
        Ok(())
    }

    pub fn undo(&mut self) -> Result<(), String> {
        if let Some(op) = self.undo_stack.last().cloned() {
            let selection = TextSelection::new(
                TextPosition::new(op.line0, op.col0),
                TextPosition::new(op.end_line, op.end_col),
            );
            let (len_chars, result_pos) = {
                let session = self.session_mut()?;
                let range = session.document().text_range_for_selection(selection);
                let position = session
                    .try_replace_selection(selection, &op.old)
                    .map_err(|error| error.to_string())?;
                (range.len_chars(), position)
            };
            self.undo_stack.pop();
            if self.diff_recording {
                let forward_still_journaled = self.journal.last().is_some_and(|last| {
                    last.line0 == op.line0
                        && last.col0 == op.col0
                        && last.len_chars == op.len_chars
                        && last.old == op.old
                        && last.new == op.new
                        && last.end_line == op.end_line
                        && last.end_col == op.end_col
                });
                if forward_still_journaled {
                    self.journal.pop();
                } else {
                    self.journal.push(JournalOp {
                        line0: op.line0,
                        col0: op.col0,
                        len_chars,
                        old: op.new.clone(),
                        new: op.old.clone(),
                        end_line: result_pos.line0(),
                        end_col: result_pos.col0(),
                    });
                }
            }
            self.redo_stack.push(RedoEdit {
                op,
                end_before: result_pos,
            });
            self.cursor = result_pos;
            self.anchor = result_pos;
            self.reveal_cursor();
            self.edit_revision = self.edit_revision.wrapping_add(1);
            self.mark_edited();
            return Ok(());
        }
        if self.op_history_active {
            return Ok(());
        }
        let result = self
            .session_mut()?
            .try_undo()
            .map_err(|error| error.to_string())?;
        if !result.changed() {
            return Ok(());
        }
        if self.diff_recording {
            self.diff_recording = false;
            self.diff_unavailable_reason = Some(
                "Undo touched history from before this session; save once to reset the diff baseline"
                    .into(),
            );
            self.journal.clear();
        }
        if let Some(cursor) = result.cursor() {
            self.cursor = cursor;
            self.anchor = cursor;
            self.reveal_cursor();
        }
        self.edit_revision = self.edit_revision.wrapping_add(1);
        self.mark_edited();
        Ok(())
    }

    pub fn redo(&mut self) -> Result<(), String> {
        if let Some(entry) = self.redo_stack.last().cloned() {
            let mut op = entry.op;
            let selection =
                TextSelection::new(TextPosition::new(op.line0, op.col0), entry.end_before);
            let result_pos = self
                .session_mut()?
                .try_replace_selection(selection, &op.new)
                .map_err(|error| error.to_string())?;
            self.redo_stack.pop();
            op.end_line = result_pos.line0();
            op.end_col = result_pos.col0();
            if self.diff_recording {
                let inverse_still_journaled = self.journal.last().is_some_and(|last| {
                    last.line0 == op.line0
                        && last.col0 == op.col0
                        && last.old == op.new
                        && last.new == op.old
                        && last.end_line == entry.end_before.line0()
                        && last.end_col == entry.end_before.col0()
                });
                if inverse_still_journaled {
                    self.journal.pop();
                } else {
                    self.journal.push(op.clone());
                }
            }
            self.undo_stack.push(op);
            self.op_history_active = true;
            self.cursor = result_pos;
            self.anchor = result_pos;
            self.reveal_cursor();
            self.edit_revision = self.edit_revision.wrapping_add(1);
            self.mark_edited();
            return Ok(());
        }
        if self.op_history_active {
            return Ok(());
        }
        let result = self
            .session_mut()?
            .try_redo()
            .map_err(|error| error.to_string())?;
        if !result.changed() {
            return Ok(());
        }
        if self.diff_recording {
            self.diff_recording = false;
            self.diff_unavailable_reason = Some(
                "Redo touched history from before this session; save once to reset the diff baseline"
                    .into(),
            );
            self.journal.clear();
        }
        if let Some(cursor) = result.cursor() {
            self.cursor = cursor;
            self.anchor = cursor;
            self.reveal_cursor();
        }
        self.edit_revision = self.edit_revision.wrapping_add(1);
        self.mark_edited();
        Ok(())
    }

    pub fn selected_text(&self) -> Option<String> {
        if self.is_caret() {
            return None;
        }
        let session = self.session_ref().ok()?;
        Some(session.read_selection(self.selection()).text().to_string())
    }

    pub fn cut_selection(&mut self) -> Result<Option<String>, String> {
        if self.is_caret() {
            return Ok(None);
        }
        let (start, len_chars, old) = self.selection_range_and_old()?;
        let cut = {
            let selection = self.selection();
            self.session_mut()?
                .try_cut_selection(selection)
                .map_err(|error| error.to_string())?
        };
        if cut.changed() {
            self.record_journal_op(JournalOp {
                line0: start.line0(),
                col0: start.col0(),
                len_chars,
                old,
                new: String::new(),
                end_line: start.line0(),
                end_col: start.col0(),
            });
            self.cursor = cut.cursor();
            self.anchor = self.cursor;
            self.edit_revision = self.edit_revision.wrapping_add(1);
            self.reveal_cursor();
            self.mark_edited();
        }
        Ok(Some(cut.text().to_string()))
    }

    /// Serializes the current operation journal into a stable diff snapshot.
    pub fn diff_snapshot(&self) -> Result<QemDiffSnapshot, String> {
        if !self.diff_recording {
            return Err(self
                .diff_unavailable_reason
                .clone()
                .unwrap_or_else(|| "Diff recording is unavailable for this session".into()));
        }
        let base_identity = self
            .base_identity
            .clone()
            .ok_or_else(|| "The base file identity is unavailable".to_string())?;
        if self.journal.is_empty() {
            return Err("There are no changes to export".into());
        }
        Ok(QemDiffSnapshot {
            base_path: self.path.clone(),
            base_identity,
            encoding: self.encoding_label_cached.clone(),
            line_ending: self.line_ending_cached.clone(),
            ops: self
                .journal
                .iter()
                .map(|op| QemEditOp {
                    line0: op.line0,
                    col0: op.col0,
                    len_chars: op.len_chars,
                    payload: op.new.clone(),
                })
                .collect(),
        })
    }

    pub fn start_save(
        &mut self,
        request_id: u64,
        path: PathBuf,
        saved_as: bool,
        batch: bool,
        overwrite: bool,
    ) -> Result<(), QemSaveStartError> {
        if self.loading {
            return Err(QemSaveStartError::Busy(
                "The huge file is still opening".into(),
            ));
        }
        if let Some(job) = &self.job {
            return Err(QemSaveStartError::Busy(format!(
                "Qem is busy {}",
                job.label()
            )));
        }
        let Some(session) = self.session.take() else {
            return Err(QemSaveStartError::Busy("The huge file is busy".into()));
        };
        let verify_identity = !saved_as && path == self.path && !overwrite;
        let transaction_id = if saved_as {
            None
        } else {
            Some(format!(
                "qem-{}-{}-{}",
                std::process::id(),
                request_id,
                self.edit_revision
            ))
        };
        let data_dir = self.data_dir.clone();
        let base_identity = self.base_identity.clone();
        let edit_revision = self.edit_revision;
        let worker_path = path;
        let rx = match spawn_session_worker(session, "zpad-qem-save", move |mut session, tx| {
            // The conflict check samples the target file and the journal
            // write fsyncs a record; both used to run on the UI thread and
            // now happen here before the save starts.
            if verify_identity && let Some(identity) = base_identity.as_ref() {
                let started = Instant::now();
                let status = identity.verify_fast(&worker_path);
                crate::perf_log::log_sync_io(
                    "qem.verify_fast",
                    started.elapsed(),
                    worker_path.display(),
                );
                let conflict = match status {
                    Ok(Ok(())) => None,
                    Ok(Err(reason)) => Some(QemSaveError::Conflict {
                        path: worker_path.clone(),
                        reason,
                    }),
                    Err(err) => Some(QemSaveError::Other(format!(
                        "Cannot verify the target file: {err}"
                    ))),
                };
                if let Some(error) = conflict {
                    let _ = tx.send_blocking(JobMessage::SaveDone {
                        path: worker_path,
                        batch,
                        session: Some(session),
                        result: Err(error),
                        new_identity: None,
                        size: 0,
                        modified: UNIX_EPOCH,
                    });
                    return;
                }
            }
            if let (Some(data_dir), Some(id)) = (&data_dir, transaction_id.as_deref()) {
                let started = Instant::now();
                qem_begin_transaction(
                    data_dir,
                    id,
                    &worker_path,
                    edit_revision,
                    base_identity.clone(),
                );
                crate::perf_log::log_sync_io(
                    "qem.transaction.write",
                    started.elapsed(),
                    worker_path.display(),
                );
            }
            let result = run_save_worker(&mut session, &worker_path, saved_as, &tx)
                .map_err(QemSaveError::Other);
            let (new_identity, size, modified) = if result.is_ok() {
                let identity_started = Instant::now();
                let identity = FileIdentity::capture(&worker_path, false).ok();
                crate::perf_log::log_sync_io(
                    "qem.identity.capture",
                    identity_started.elapsed(),
                    worker_path.display(),
                );
                let meta = std::fs::metadata(&worker_path).ok();
                let size = meta.as_ref().map(|meta| meta.len()).unwrap_or(0);
                let modified = meta
                    .and_then(|meta| meta.modified().ok())
                    .unwrap_or(UNIX_EPOCH);
                if let (Some(data_dir), Some(id)) = (&data_dir, transaction_id.as_deref()) {
                    let started = Instant::now();
                    qem_finish_transaction(
                        data_dir,
                        id,
                        TransactionPhase::Committed,
                        identity.clone(),
                        None,
                    );
                    crate::perf_log::log_sync_io(
                        "qem.transaction.finish",
                        started.elapsed(),
                        worker_path.display(),
                    );
                }
                (identity, size, modified)
            } else {
                if let (Some(data_dir), Some(id)) = (&data_dir, transaction_id.as_deref()) {
                    let started = Instant::now();
                    qem_finish_transaction(
                        data_dir,
                        id,
                        TransactionPhase::Aborted,
                        None,
                        result.as_ref().err().map(|err| err.to_string()),
                    );
                    crate::perf_log::log_sync_io(
                        "qem.transaction.finish",
                        started.elapsed(),
                        worker_path.display(),
                    );
                }
                (None, 0, UNIX_EPOCH)
            };
            let _ = tx.send_blocking(JobMessage::SaveDone {
                path: worker_path,
                batch,
                session: Some(session),
                result,
                new_identity,
                size,
                modified,
            });
        }) {
            Ok(rx) => rx,
            Err(err) => {
                let (session, err) = *err;
                self.session = Some(session);
                return Err(QemSaveStartError::Other(format!(
                    "Could not start QEM save worker: {err}"
                )));
            }
        };
        self.job = Some(BackgroundJob::Save(SaveJob { rx }));
        Ok(())
    }

    pub fn start_search(
        &mut self,
        request_id: u64,
        query: String,
        regex: bool,
        max_hits: usize,
        cancel: Arc<AtomicBool>,
    ) -> Result<(), String> {
        if self.loading {
            return Err("The huge file is still opening".into());
        }
        if self.job.is_some() {
            // The session is currently leased to another worker. Supersede
            // an older search immediately, or wait for the active job to
            // return the session and start this search right after it.
            if let Some(BackgroundJob::Search(job)) = self.job.as_ref() {
                job.cancel.store(true, Ordering::Relaxed);
            }
            self.pending_search = Some(PendingSearch {
                request_id,
                query,
                regex,
                max_hits,
                cancel,
            });
            return Ok(());
        }
        if self.session.is_none() {
            return Err("The huge file is busy".into());
        }
        self.start_search_job(request_id, query, regex, max_hits, cancel)
    }

    fn start_search_job(
        &mut self,
        request_id: u64,
        query: String,
        regex: bool,
        max_hits: usize,
        cancel: Arc<AtomicBool>,
    ) -> Result<(), String> {
        let session = self
            .session
            .take()
            .ok_or_else(|| "The huge file is busy".to_string())?;
        let worker_query = query;
        let worker_cancel = cancel.clone();
        let rx = match spawn_session_worker(session, "zpad-qem-search", move |session, tx| {
            let result = run_search_job(
                &session,
                request_id,
                &worker_query,
                regex,
                max_hits,
                worker_cancel,
            );
            let _ = tx.send_blocking(JobMessage::SearchDone {
                session: Some(session),
                result,
            });
        }) {
            Ok(rx) => rx,
            Err(err) => {
                let (session, err) = *err;
                self.session = Some(session);
                return Err(format!("Could not start QEM search worker: {err}"));
            }
        };
        self.job = Some(BackgroundJob::Search(SearchJob { cancel, rx }));
        Ok(())
    }

    fn maybe_start_pending_search(&mut self) {
        if self.loading || self.job.is_some() || self.session.is_none() {
            return;
        }
        let Some(pending) = self.pending_search.take() else {
            return;
        };
        if let Err(err) = self.start_search_job(
            pending.request_id,
            pending.query,
            pending.regex,
            pending.max_hits,
            pending.cancel.clone(),
        ) {
            self.push_event(QemEvent::SearchFinished(QemSearchResult {
                request_id: pending.request_id,
                hits: Vec::new(),
                total_matches: 0,
                truncated: false,
                cancelled: false,
                error: Some(err),
            }));
        }
    }

    pub fn start_replace_preview(
        &mut self,
        request_id: u64,
        query: String,
        replacement: String,
        regex: bool,
        cancel: Arc<AtomicBool>,
    ) -> Result<(), String> {
        self.ensure_ready()?;
        if regex && replacement.contains('$') {
            return Err(
                "Regex capture references in replacements are not supported for Qem documents; use a literal replacement"
                    .into(),
            );
        }
        let session = self
            .session
            .take()
            .ok_or_else(|| "The huge file is busy".to_string())?;
        let revision = self.edit_revision;
        let worker_query = query.clone();
        let worker_replacement = replacement.clone();
        let worker_cancel = cancel.clone();
        let rx =
            match spawn_session_worker(session, "zpad-qem-replace-preview", move |session, tx| {
                let result = run_replace_preview_job(
                    &session,
                    request_id,
                    revision,
                    &worker_query,
                    &worker_replacement,
                    regex,
                    worker_cancel,
                );
                let _ = tx.send_blocking(JobMessage::ReplacePreviewDone {
                    session: Some(session),
                    result,
                });
            }) {
                Ok(rx) => rx,
                Err(err) => {
                    let (session, err) = *err;
                    self.session = Some(session);
                    return Err(format!("Could not start QEM replace worker: {err}"));
                }
            };
        self.job = Some(BackgroundJob::ReplacePreview(ReplacePreviewJob {
            cancel,
            rx,
        }));
        Ok(())
    }

    pub fn start_replace_apply(
        &mut self,
        _request_id: u64,
        query: String,
        replacement: String,
        regex: bool,
        expected_revision: u64,
        cancel: Arc<AtomicBool>,
    ) -> Result<(), String> {
        self.ensure_ready()?;
        if expected_revision != self.edit_revision {
            return Err("The document changed while preparing the replace".into());
        }
        let session = self
            .session
            .take()
            .ok_or_else(|| "The huge file is busy".to_string())?;
        let worker_query = query;
        let worker_replacement = replacement;
        let worker_cancel = cancel.clone();
        let rx =
            match spawn_session_worker(session, "zpad-qem-replace-apply", move |mut session, tx| {
                let (result, journal, cursor) = run_replace_apply_job(
                    &mut session,
                    &worker_query,
                    &worker_replacement,
                    regex,
                    worker_cancel,
                );
                let _ = tx.send_blocking(JobMessage::ReplaceApplyDone {
                    session: Some(session),
                    result,
                    journal,
                    cursor,
                });
            }) {
                Ok(rx) => rx,
                Err(err) => {
                    let (session, err) = *err;
                    self.session = Some(session);
                    return Err(format!("Could not start QEM replace worker: {err}"));
                }
            };
        self.job = Some(BackgroundJob::ReplaceApply(ReplaceApplyJob { cancel, rx }));
        Ok(())
    }

    pub fn cancel_background_job(&mut self) {
        if let Some(flag) = self.job.as_ref().and_then(BackgroundJob::cancel_flag) {
            flag.store(true, Ordering::Relaxed);
        }
    }

    fn start_maintenance_job(&mut self, now: Instant) {
        if self.is_busy() {
            return;
        }
        let Some(session) = self.session.as_ref() else {
            return;
        };
        if session.maintenance_action() != MaintenanceAction::IdleCompaction {
            return;
        }
        if self
            .last_edit_at
            .is_some_and(|at| now.duration_since(at) < MAINTENANCE_IDLE)
        {
            return;
        }
        let Some(session) = self.session.take() else {
            return;
        };
        let rx =
            match spawn_session_worker(session, "zpad-qem-maintenance", move |mut session, tx| {
                let result = session
                    .run_idle_compaction()
                    .map(|outcome| format!("{outcome:?}"))
                    .map_err(|err| err.to_string());
                let _ = tx.send_blocking(JobMessage::MaintenanceDone {
                    session: Some(session),
                    result,
                });
            }) {
                Ok(rx) => rx,
                Err(err) => {
                    let (session, _err) = *err;
                    self.session = Some(session);
                    return;
                }
            };
        self.last_maintenance_at = Some(now);
        self.job = Some(BackgroundJob::Maintenance(MaintenanceJob { rx }));
    }

    /// Drives Qem async open/save/search/replace/maintenance and idle
    /// maintenance/flush. Call periodically from the GPUI event loop.
    pub fn poll(&mut self, now: Instant) {
        self.poll_load();
        self.poll_job();
        self.poll_idle_flush();
        if now.duration_since(self.last_maintenance_check) >= MAINTENANCE_CHECK_INTERVAL {
            self.last_maintenance_check = now;
            if self.is_dirty()
                && self
                    .last_maintenance_at
                    .is_none_or(|at| now.duration_since(at) >= MAINTENANCE_IDLE)
            {
                self.start_maintenance_job(now);
            }
        }
    }

    fn poll_load(&mut self) {
        if !self.loading {
            return;
        }
        if self.pending_load_result.is_none() {
            let Some(session) = self.session.as_mut() else {
                self.loading = false;
                return;
            };
            let Some(result) = session.poll_load_job() else {
                return;
            };
            let result = match result {
                Ok(()) => {
                    session.after_document_frame();
                    Ok(())
                }
                Err(err) => Err(err.to_string()),
            };
            self.pending_load_result = Some(result);
        }
        let info = if let Some(info) = self.open_info_ready.take() {
            Some(info)
        } else if let Some(rx) = self.open_info_rx.as_ref() {
            match rx.try_recv() {
                Ok(info) => {
                    self.open_info_rx = None;
                    Some(info)
                }
                Err(async_channel::TryRecvError::Closed) => {
                    self.open_info_rx = None;
                    Some(QemOpenInfo::default())
                }
                Err(async_channel::TryRecvError::Empty) => None,
            }
        } else {
            Some(QemOpenInfo::default())
        };
        let load_failed = self
            .pending_load_result
            .as_ref()
            .is_some_and(|result| result.is_err());
        let info = match info {
            Some(info) => info,
            None if load_failed => {
                self.open_info_rx = None;
                QemOpenInfo::default()
            }
            // Keep `loading` true until the background identity/metadata
            // probe finishes, so callers see a fully prepared document.
            None => return,
        };
        let result = self
            .pending_load_result
            .take()
            .expect("load result present");
        self.loading = false;
        self.had_sidecar_before_load = info.had_sidecar;
        match result {
            Ok(()) => {
                self.refresh_metadata();
                self.cursor = self.clamp_position(self.cursor);
                self.anchor = self.clamp_position(self.anchor);
                self.base_identity = info.identity;
                let recovered = self.is_dirty();
                let stale_sidecar = self.had_sidecar_before_load && !recovered;
                if recovered {
                    self.diff_recording = false;
                    self.diff_unavailable_reason = Some(
                        "Qem recovered an unsaved session; save once to start a new diff baseline"
                            .into(),
                    );
                } else {
                    self.diff_recording = true;
                    self.diff_unavailable_reason = None;
                }
                self.edit_revision = 0;
                self.journal.clear();
                self.undo_stack.clear();
                self.redo_stack.clear();
                let file_len = self.file_len();
                self.push_event(QemEvent::LoadFinished(QemLoadFinished {
                    result: Ok(()),
                    recovered,
                    stale_sidecar,
                    size: info.size,
                    modified: info.modified,
                }));
                tracing::info!(
                    path = %self.path.display(),
                    bytes = file_len,
                    recovered,
                    stale_sidecar,
                    "opened qem document"
                );
            }
            Err(err) => {
                let message = err.to_string();
                self.push_event(QemEvent::LoadFinished(QemLoadFinished {
                    result: Err(message),
                    recovered: false,
                    stale_sidecar: false,
                    size: 0,
                    modified: UNIX_EPOCH,
                }));
            }
        }
    }

    fn poll_job(&mut self) {
        let Some(job) = self.job.as_ref() else {
            self.last_save_progress = None;
            return;
        };
        let rx = job.receiver().clone();
        let mut messages = Vec::new();
        while let Ok(message) = rx.try_recv() {
            messages.push(message);
        }
        if messages.is_empty() {
            return;
        }
        for message in messages {
            match message {
                JobMessage::Progress { written, total } => {
                    self.last_save_progress = Some(QemSaveProgress { written, total });
                    self.push_event(QemEvent::SaveProgress { written, total });
                }
                JobMessage::SaveDone {
                    path,
                    batch,
                    session,
                    result,
                    new_identity,
                    size,
                    modified,
                } => {
                    if matches!(self.job, Some(BackgroundJob::Save(_))) {
                        self.job = None;
                    }
                    if let Some(session) = session {
                        self.session = Some(session);
                    }
                    if result.is_ok() {
                        if path != self.path {
                            self.path = path.clone();
                        }
                        self.edit_revision = self.edit_revision.wrapping_add(1);
                        // The operation stacks survive a save: Qem reloads
                        // piece-table documents cleanly after saving and drops
                        // its internal history, while ZPad's journal replay
                        // still supports undo/redo across the save boundary.
                        self.journal.clear();
                        self.diff_recording = true;
                        self.diff_unavailable_reason = None;
                        self.pending_flush = false;
                        // The identity sample was captured by the save worker.
                        self.base_identity = new_identity;
                    }
                    self.refresh_metadata();
                    self.last_save_progress = None;
                    self.push_event(QemEvent::SaveFinished(QemSaveFinished {
                        path,
                        batch,
                        result,
                        size,
                        modified,
                    }));
                }
                JobMessage::SearchDone { session, result } => {
                    if matches!(self.job, Some(BackgroundJob::Search(_))) {
                        self.job = None;
                    }
                    if let Some(session) = session {
                        self.session = Some(session);
                    }
                    self.push_event(QemEvent::SearchFinished(result));
                }
                JobMessage::ReplacePreviewDone { session, result } => {
                    if matches!(self.job, Some(BackgroundJob::ReplacePreview(_))) {
                        self.job = None;
                    }
                    if let Some(session) = session {
                        self.session = Some(session);
                    }
                    self.push_event(QemEvent::ReplacePreviewReady(result));
                }
                JobMessage::ReplaceApplyDone {
                    session,
                    result,
                    journal,
                    cursor,
                } => {
                    if matches!(self.job, Some(BackgroundJob::ReplaceApply(_))) {
                        self.job = None;
                    }
                    if let Some(session) = session {
                        self.session = Some(session);
                    }
                    if result.error.is_none() && result.replaced > 0 {
                        if self.diff_recording {
                            for op in journal {
                                self.journal.push(op.clone());
                                self.undo_stack.push(op);
                            }
                            self.redo_stack.clear();
                            self.op_history_active = true;
                        }
                        self.edit_revision = self.edit_revision.wrapping_add(1);
                        if let Some(cursor) = cursor {
                            self.cursor = cursor;
                            self.anchor = cursor;
                            self.reveal_cursor();
                        }
                        self.mark_edited();
                    } else {
                        self.refresh_metadata();
                    }
                    self.push_event(QemEvent::ReplaceApplied(QemReplaceApplied {
                        replaced: result.replaced,
                        error: result.error,
                        cancelled: result.cancelled,
                    }));
                }
                JobMessage::MaintenanceDone { session, result } => {
                    if matches!(self.job, Some(BackgroundJob::Maintenance(_))) {
                        self.job = None;
                    }
                    if let Some(session) = session {
                        self.session = Some(session);
                    }
                    self.refresh_metadata();
                    self.push_event(QemEvent::MaintenanceFinished(QemMaintenanceFinished {
                        result,
                    }));
                }
            }
        }
        self.maybe_start_pending_search();
    }

    fn poll_idle_flush(&mut self) {
        if !self.pending_flush || self.is_busy() {
            return;
        }
        let Some(last_edit) = self.last_edit_at else {
            return;
        };
        if last_edit.elapsed() < FLUSH_IDLE {
            return;
        }
        if self
            .last_flush_at
            .is_some_and(|at| at.elapsed() < FLUSH_IDLE)
        {
            return;
        }
        self.flush_session_now();
    }

    pub fn flush_session_now(&mut self) {
        if self.is_busy() || self.loading {
            return;
        }
        let Some(session) = self.session.as_mut() else {
            return;
        };
        match session.document_mut().flush_session() {
            Ok(()) => {
                self.pending_flush = false;
                self.last_flush_at = Some(Instant::now());
            }
            Err(err) => {
                self.pending_flush = false;
                self.last_flush_at = Some(Instant::now());
                self.push_event(QemEvent::FlushFailed {
                    error: err.to_string(),
                });
            }
        }
    }

    pub fn start_manual_maintenance(&mut self, _request_id: u64) -> Result<(), String> {
        self.ensure_ready()?;
        let session = self
            .session
            .take()
            .ok_or_else(|| "The huge file is busy".to_string())?;
        let rx = match spawn_session_worker(session, "zpad-qem-compact", move |mut session, tx| {
            let result = session
                .compact_piece_table()
                .map(|changed| {
                    if changed {
                        "Compacted Qem piece table".to_string()
                    } else {
                        "Qem piece table is already compact".to_string()
                    }
                })
                .map_err(|err| err.to_string());
            let _ = tx.send_blocking(JobMessage::MaintenanceDone {
                session: Some(session),
                result,
            });
        }) {
            Ok(rx) => rx,
            Err(err) => {
                let (session, err) = *err;
                self.session = Some(session);
                return Err(format!("Could not start QEM compaction worker: {err}"));
            }
        };
        self.last_maintenance_at = Some(Instant::now());
        self.job = Some(BackgroundJob::Maintenance(MaintenanceJob { rx }));
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub enum CursorMove {
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

pub type SharedQem = Rc<RefCell<QemState>>;

fn spawn_session_worker<F>(
    session: DocumentSession,
    name: &'static str,
    work: F,
) -> Result<async_channel::Receiver<JobMessage>, Box<(DocumentSession, String)>>
where
    F: FnOnce(DocumentSession, async_channel::Sender<JobMessage>) + Send + 'static,
{
    let holder = Arc::new(Mutex::new(Some(session)));
    let worker_holder = holder.clone();
    let (tx, rx) = async_channel::unbounded();
    match std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let Some(session) = worker_holder.lock().ok().and_then(|mut slot| slot.take()) else {
                return;
            };
            work(session, tx);
        }) {
        Ok(_) => Ok(rx),
        Err(err) => {
            let session = holder
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
                .unwrap_or_default();
            Err(Box::new((session, err.to_string())))
        }
    }
}

fn qem_encoding(encoding: Encoding) -> DocumentEncoding {
    let label = match encoding {
        Encoding::Utf8 | Encoding::Utf8Bom => "utf-8",
        Encoding::Utf16Le => "utf-16le",
        Encoding::Utf16Be => "utf-16be",
        Encoding::Utf32Le | Encoding::Utf32Be => "utf-8",
        Encoding::Gbk => "gbk",
        Encoding::Gb18030 => "gb18030",
        Encoding::Big5 => "big5",
        Encoding::ShiftJis => "shift-jis",
        Encoding::EucJp => "euc-jp",
        Encoding::EucKr => "euc-kr",
        Encoding::Iso88591 => "windows-1252",
        Encoding::Windows1251 => "windows-1251",
        Encoding::Windows1252 => "windows-1252",
    };
    DocumentEncoding::from_label(label).unwrap_or_else(DocumentEncoding::utf8)
}

fn qem_sidecar_path(path: &Path, sidecar: &str) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("qem");
    parent.join(format!(".{file_name}.{sidecar}"))
}

pub fn qem_editlog_path(path: &Path) -> PathBuf {
    qem_sidecar_path(path, "qem.editlog")
}

fn qem_lineidx_path(path: &Path) -> PathBuf {
    qem_sidecar_path(path, "qem.lineidx")
}

pub fn archive_qem_editlog(path: &Path, data_dir: &Path) -> Result<Option<PathBuf>, String> {
    let sidecar = qem_editlog_path(path);
    if !sidecar.is_file() {
        return Ok(None);
    }
    let dir = data_dir.join("recovery").join("qem");
    std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("document");
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let destination = dir.join(format!("{file_name}.{stamp}.qem.editlog"));
    if std::fs::rename(&sidecar, &destination).is_err() {
        // Cross-device archives (documents on another mount) fall back to a
        // copy followed by source removal.
        std::fs::copy(&sidecar, &destination).map_err(|err| err.to_string())?;
        std::fs::remove_file(&sidecar).map_err(|err| err.to_string())?;
    }
    let manifest = serde_json::json!({
        "source": path.display().to_string(),
        "archived_sidecar": destination.display().to_string(),
        "archived_at_ms": stamp,
        "kind": "qem-editlog",
    });
    let manifest_path = destination.with_extension("json");
    let _ = std::fs::write(
        manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap_or_default(),
    );
    Ok(Some(destination))
}

/// Writes the `Preparing` journal record on the save worker thread.
fn qem_begin_transaction(
    data_dir: &Path,
    id: &str,
    path: &Path,
    generation: u64,
    old_identity: Option<FileIdentity>,
) {
    let log = TransactionLog::new(data_dir);
    let mut record = TransactionRecord::new(id.to_string(), path.to_path_buf(), generation);
    record.old_identity = old_identity;
    record.phase = TransactionPhase::Preparing;
    if let Err(err) = log.write(&record) {
        tracing::warn!(%err, id, "write qem save transaction");
    }
}

/// Rewrites the journal record with its terminal phase and removes it. Runs
/// on the save worker thread; the old UI-thread version fsynced here.
fn qem_finish_transaction(
    data_dir: &Path,
    id: &str,
    phase: TransactionPhase,
    new_identity: Option<FileIdentity>,
    note: Option<String>,
) {
    let log = TransactionLog::new(data_dir);
    if let Ok(Some(mut record)) = log.load(id) {
        record.phase = phase;
        record.new_identity = new_identity;
        record.note = note;
        let _ = log.write(&record);
    }
    let _ = log.remove(id);
}

fn run_save_worker(
    session: &mut DocumentSession,
    path: &Path,
    saved_as: bool,
    tx: &async_channel::Sender<JobMessage>,
) -> Result<(), String> {
    let started = if saved_as {
        session
            .save_as_async(path.to_path_buf())
            .map_err(|err| err.to_string())
    } else {
        session.save_async().map_err(|err| err.to_string())
    }?;
    if !started {
        return Ok(());
    }
    loop {
        if let Some(progress) = session.save_state() {
            let _ = tx.try_send(JobMessage::Progress {
                written: progress.completed_bytes(),
                total: progress.total_bytes(),
            });
        }
        if let Some(result) = session.poll_save_job() {
            return result.map_err(|err| err.to_string());
        }
        std::thread::sleep(Duration::from_millis(8));
    }
}

struct CollectedHits {
    hits: Vec<QemHit>,
    total_matches: u64,
    affected_lines: u64,
    truncated: bool,
    cancelled: bool,
    samples: Vec<String>,
}

struct HitAccumulator {
    hits: Vec<QemHit>,
    total_matches: u64,
    affected_lines: u64,
    last_covered_line: Option<usize>,
    truncated: bool,
    samples: Vec<String>,
    sample_budget: usize,
    max_hits: Option<usize>,
    count_only: bool,
}

impl HitAccumulator {
    fn new(max_hits: Option<usize>, count_only: bool, collect_samples: bool) -> Self {
        Self {
            hits: Vec::new(),
            total_matches: 0,
            affected_lines: 0,
            last_covered_line: None,
            truncated: false,
            samples: Vec::new(),
            sample_budget: if collect_samples {
                REPLACE_PREVIEW_SAMPLES
            } else {
                0
            },
            max_hits,
            count_only,
        }
    }

    fn visit(&mut self, document: &Document, matched: SearchMatch) -> bool {
        let start = matched.start();
        let end = matched.end();
        self.total_matches = self.total_matches.saturating_add(1);
        let start_line = start.line0();
        let end_line = end.line0().max(start_line);
        let added = match self.last_covered_line {
            Some(last) if start_line <= last => end_line.saturating_sub(last) as u64,
            _ => (end_line - start_line + 1) as u64,
        };
        self.affected_lines = self.affected_lines.saturating_add(added);
        self.last_covered_line = Some(
            self.last_covered_line
                .map_or(end_line, |last| last.max(end_line)),
        );
        if !self.count_only {
            if let Some(limit) = self.max_hits
                && self.hits.len() >= limit
            {
                self.truncated = true;
                return false;
            }
            self.hits.push(QemHit { start, end });
        }
        if self.sample_budget > 0 {
            self.sample_budget -= 1;
            let row_text = document
                .read_viewport(ViewportRequest::new(start.line0(), 1))
                .rows()
                .first()
                .map(|row| row.text().to_string())
                .unwrap_or_default();
            self.samples.push(format!(
                "Ln {}, Col {}: {}",
                start.line0() + 1,
                start.col0() + 1,
                clip_preview(&row_text, start.col0(), 160)
            ));
        }
        true
    }
}

fn collect_hits(
    session: &DocumentSession,
    query: &str,
    regex: bool,
    max_hits: Option<usize>,
    cancel: &AtomicBool,
    count_only: bool,
    collect_samples: bool,
) -> Result<CollectedHits, String> {
    if query.is_empty() {
        return Ok(CollectedHits {
            hits: Vec::new(),
            total_matches: 0,
            affected_lines: 0,
            truncated: false,
            cancelled: false,
            samples: Vec::new(),
        });
    }
    let document = session.document();
    let mut acc = HitAccumulator::new(max_hits, count_only, collect_samples);
    let mut cancelled = false;
    if regex {
        let query = RegexSearchQuery::new(query).map_err(|err| err.to_string())?;
        for (index, matched) in document.find_all_regex_query(&query).enumerate() {
            if index % 256 == 0 && cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }
            if !acc.visit(document, matched) {
                break;
            }
        }
    } else {
        for (index, matched) in document.find_all(query.to_string()).enumerate() {
            if index % 256 == 0 && cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }
            if !acc.visit(document, matched) {
                break;
            }
        }
    }
    Ok(CollectedHits {
        hits: acc.hits,
        total_matches: acc.total_matches,
        affected_lines: acc.affected_lines,
        truncated: acc.truncated,
        cancelled,
        samples: acc.samples,
    })
}

fn clip_preview(line: &str, col0: usize, max_chars: usize) -> String {
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let start = col0.min(chars.len().saturating_sub(1));
    let window_start = start.saturating_sub(24);
    let window_end = (window_start + max_chars).min(chars.len());
    let mut text: String = chars[window_start..window_end].iter().collect();
    if window_start > 0 {
        text.insert(0, '…');
    }
    if window_end < chars.len() {
        text.push('…');
    }
    text
}

fn run_search_job(
    session: &DocumentSession,
    request_id: u64,
    query: &str,
    regex: bool,
    max_hits: usize,
    cancel: Arc<AtomicBool>,
) -> QemSearchResult {
    match collect_hits(session, query, regex, Some(max_hits), &cancel, false, false) {
        Ok(collected) => QemSearchResult {
            request_id,
            hits: collected.hits,
            total_matches: collected.total_matches,
            truncated: collected.truncated,
            cancelled: collected.cancelled,
            error: None,
        },
        Err(err) => QemSearchResult {
            request_id,
            hits: Vec::new(),
            total_matches: 0,
            truncated: false,
            cancelled: false,
            error: Some(err),
        },
    }
}

fn run_replace_preview_job(
    session: &DocumentSession,
    request_id: u64,
    revision: u64,
    query: &str,
    _replacement: &str,
    regex: bool,
    cancel: Arc<AtomicBool>,
) -> QemReplacePreviewResult {
    match collect_hits(session, query, regex, None, &cancel, true, true) {
        Ok(collected) => QemReplacePreviewResult {
            request_id,
            revision,
            total_matches: collected.total_matches,
            affected_lines: collected.affected_lines,
            samples: collected.samples,
            cancelled: collected.cancelled,
            error: None,
        },
        Err(err) => QemReplacePreviewResult {
            request_id,
            revision,
            total_matches: 0,
            affected_lines: 0,
            samples: Vec::new(),
            cancelled: false,
            error: Some(err),
        },
    }
}

fn run_replace_apply_job(
    session: &mut DocumentSession,
    query: &str,
    replacement: &str,
    regex: bool,
    cancel: Arc<AtomicBool>,
) -> (QemReplaceApplied, Vec<JournalOp>, Option<TextPosition>) {
    let collected = match collect_hits(
        session,
        query,
        regex,
        Some(MAX_REPLACE_APPLY_HITS),
        &cancel,
        false,
        false,
    ) {
        Ok(collected) => collected,
        Err(err) => {
            return (
                QemReplaceApplied {
                    replaced: 0,
                    error: Some(err),
                    cancelled: false,
                },
                Vec::new(),
                None,
            );
        }
    };
    if collected.cancelled {
        return (
            QemReplaceApplied {
                replaced: 0,
                error: None,
                cancelled: true,
            },
            Vec::new(),
            None,
        );
    }
    if collected.truncated {
        return (
            QemReplaceApplied {
                replaced: 0,
                error: Some(format!(
                    "Too many matches to apply in memory (limit {MAX_REPLACE_APPLY_HITS}); narrow the search"
                )),
                cancelled: false,
            },
            Vec::new(),
            None,
        );
    }
    let hits = collected.hits;
    if hits.is_empty() {
        return (
            QemReplaceApplied {
                replaced: 0,
                error: None,
                cancelled: false,
            },
            Vec::new(),
            None,
        );
    }
    let first_cursor = hits.first().map(|hit| hit.start);
    let mut journal = Vec::with_capacity(hits.len());
    // (start, end-after-replacement, original text) in application order.
    // Application runs from the end of the document backwards, so inverting
    // these entries in reverse restores every position without relying on
    // Qem's undo-history granularity.
    let mut rollback_ops: Vec<(TextPosition, TextPosition, String)> =
        Vec::with_capacity(hits.len());
    let mut applied = 0usize;
    let mut error: Option<String> = None;
    let mut cancelled = false;
    for hit in hits.iter().rev() {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        let selection = TextSelection::new(hit.start, hit.end);
        let (range, old) = {
            let document = session.document();
            (
                document.text_range_for_selection(selection),
                document.read_selection(selection).text().to_string(),
            )
        };
        if old == replacement {
            continue;
        }
        match session.try_replace_selection(selection, replacement) {
            Ok(end_pos) => {
                applied += 1;
                rollback_ops.push((range.start(), end_pos, old.clone()));
                journal.push(JournalOp {
                    line0: range.start().line0(),
                    col0: range.start().col0(),
                    len_chars: range.len_chars(),
                    old,
                    new: replacement.to_string(),
                    end_line: end_pos.line0(),
                    end_col: end_pos.col0(),
                });
            }
            Err(err) => {
                error = Some(err.to_string());
                break;
            }
        }
    }
    if (cancelled || error.is_some()) && applied > 0 {
        let mut rolled_back = 0usize;
        for (start, end, old) in rollback_ops.into_iter().rev() {
            if session
                .try_replace_selection(TextSelection::new(start, end), &old)
                .is_ok()
            {
                rolled_back += 1;
            } else {
                break;
            }
        }
        if let Some(original) = error.as_mut() {
            if rolled_back == applied {
                original.push_str("; all applied replacements were rolled back");
            } else {
                original.push_str(&format!(
                    "; rollback restored {rolled_back} of {applied} replacements"
                ));
            }
        } else {
            error = Some(format!(
                "Replace cancelled; restored {rolled_back} of {applied} replacements"
            ));
        }
        journal.clear();
        applied = 0;
    }
    (
        QemReplaceApplied {
            replaced: applied as u64,
            error,
            cancelled,
        },
        journal,
        if applied > 0 { first_cursor } else { None },
    )
}

/// Runs a full SHA-256 base verification and writes a diff file off the UI
/// thread. No live Qem session is touched.
pub fn spawn_export_diff_job(
    snapshot: QemDiffSnapshot,
    target: PathBuf,
    _request_id: u64,
) -> async_channel::Receiver<QemDiffExportOutcome> {
    let (tx, rx) = async_channel::bounded(1);
    let _ = std::thread::Builder::new()
        .name("zpad-qem-diff-export".into())
        .spawn(move || {
            let ops = snapshot.ops.len();
            let result = (|| -> Result<(), String> {
                snapshot
                    .base_identity
                    .verify_fast(&snapshot.base_path)
                    .map_err(|err| err.to_string())?
                    .map_err(|reason| format!("Base file changed since open: {reason}"))?;
                let strong = snapshot
                    .base_identity
                    .with_strong_hash(&snapshot.base_path)
                    .map_err(|err| format!("Cannot hash base file: {err}"))?;
                snapshot
                    .base_identity
                    .verify_fast(&snapshot.base_path)
                    .map_err(|err| err.to_string())?
                    .map_err(|reason| format!("Base file changed while hashing: {reason}"))?;
                let base = DiffBase::from_identity(
                    &strong,
                    Some(snapshot.base_path.clone()),
                    snapshot.encoding.clone(),
                    snapshot.line_ending.clone(),
                )
                .map_err(|err| err.to_string())?;
                qem_diff::write_diff(
                    &target,
                    base,
                    (snapshot.encoding, snapshot.line_ending),
                    &snapshot.ops,
                )
                .map_err(|err| err.to_string())
            })();
            let _ = tx.send_blocking(QemDiffExportOutcome {
                path: target,
                ops,
                result,
            });
        });
    rx
}

/// Applies a ZPad diff to a private copy of its base file in a fresh Qem
/// session and saves the result atomically to `target`. Working on a
/// temporary copy keeps any live document's recovery sidecar untouched.
pub fn spawn_apply_diff_job(
    diff_path: PathBuf,
    target: PathBuf,
    request_id: u64,
) -> async_channel::Receiver<QemDiffApplyOutcome> {
    let (tx, rx) = async_channel::bounded(1);
    let _ = std::thread::Builder::new()
        .name("zpad-qem-diff-apply".into())
        .spawn(move || {
            let result = (|| -> Result<(), String> {
                let diff = qem_diff::read_diff(&diff_path)
                    .map_err(|err| format!("Cannot read diff: {err}"))?;
                let base_path = diff
                    .manifest
                    .base
                    .path
                    .clone()
                    .ok_or_else(|| "Diff file does not record a base path".to_string())?;
                qem_diff::verify_base(&diff.manifest.base, &base_path)
                    .map_err(|err| err.to_string())?;
                let ops = diff
                    .decode_operations()
                    .map_err(|err| format!("Invalid diff operations: {err}"))?;
                let fallback = DocumentEncoding::from_label(&diff.manifest.base.encoding)
                    .unwrap_or_else(DocumentEncoding::utf8);
                let parent = target
                    .parent()
                    .filter(|path| !path.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let target_name = target
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("document");
                let stamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos();
                let temp_path = parent.join(format!(
                    ".{target_name}.zpad-apply-{}-{request_id}-{stamp}.tmp",
                    std::process::id()
                ));
                let applied = (|| -> Result<(), String> {
                    std::fs::copy(&base_path, &temp_path).map_err(|err| {
                        format!("Cannot stage base copy {}: {err}", temp_path.display())
                    })?;
                    let copied_sha = zpad_core::transaction::sha256_file(&temp_path)
                        .map_err(|err| format!("Cannot hash staged base copy: {err}"))?;
                    if copied_sha != diff.manifest.base.sha256 {
                        return Err(
                            "Base file changed while staging the diff apply copy".to_string()
                        );
                    }
                    let mut session = DocumentSession::new();
                    session
                        .open_file_with_options(
                            temp_path.clone(),
                            DocumentOpenOptions::new()
                                .with_auto_encoding_detection_and_fallback(fallback),
                        )
                        .map_err(|err| err.to_string())?;
                    session.after_document_frame();
                    for op in ops {
                        let range =
                            TextRange::new(TextPosition::new(op.line0, op.col0), op.len_chars);
                        session
                            .try_replace(range, &op.payload)
                            .map_err(|err| format!("Apply diff operation failed: {err}"))?;
                    }
                    let target_sidecar = qem_editlog_path(&target);
                    let preserved_sidecar = std::fs::read(&target_sidecar).ok();
                    let save_result = session
                        .save_as(target.clone())
                        .map_err(|err| err.to_string());
                    // Qem clears the editlog of the save destination; keep
                    // any live/recovery sidecar already stored there intact.
                    if let Some(bytes) = preserved_sidecar {
                        let _ = std::fs::write(&target_sidecar, bytes);
                    }
                    save_result
                })();
                let _ = std::fs::remove_file(&temp_path);
                let _ = std::fs::remove_file(qem_editlog_path(&temp_path));
                let _ = std::fs::remove_file(qem_lineidx_path(&temp_path));
                applied
            })();
            let _ = tx.send_blocking(QemDiffApplyOutcome { target, result });
        });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str, bytes: &str) -> (PathBuf, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        (path, dir)
    }

    fn test_focus() -> FocusHandle {
        let cx = gpui::TestAppContext::single();
        cx.update(|cx| cx.focus_handle())
    }

    fn test_state(path: PathBuf, dir: &tempfile::TempDir) -> QemState {
        QemState::open_with_data_dir(
            path,
            Encoding::Utf8,
            test_focus(),
            UniformListScrollHandle::new(),
            Some(dir.path().to_path_buf()),
        )
        .unwrap()
    }

    fn wait_idle(state: &mut QemState) -> Vec<QemEvent> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            state.poll(Instant::now());
            if !state.is_busy() {
                break;
            }
            assert!(Instant::now() < deadline, "Qem job timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut events = state.take_events();
        state.poll(Instant::now());
        events.extend(state.take_events());
        events
    }

    #[test]
    fn qem_restores_unsaved_edits_from_sidecar() {
        let dir = std::env::temp_dir().join(format!(
            "zpad-qem-recovery-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("huge.txt");
        let chunk = "recovery line\n".repeat(4096);
        let mut body = String::new();
        while body.len() < 2 * 1024 * 1024 {
            body.push_str(&chunk);
        }
        std::fs::write(&path, &body).unwrap();
        {
            let mut session = DocumentSession::new();
            session
                .open_file_with_options(
                    path.clone(),
                    DocumentOpenOptions::new()
                        .with_auto_encoding_detection_and_fallback(DocumentEncoding::utf8()),
                )
                .unwrap();
            session
                .try_insert(TextPosition::new(0, 0), "RECOVERED ")
                .unwrap();
            assert!(session.is_dirty());
            session.document_mut().flush_session().unwrap();
        }
        {
            let mut session = DocumentSession::new();
            session
                .open_file_with_options(
                    path.clone(),
                    DocumentOpenOptions::new()
                        .with_auto_encoding_detection_and_fallback(DocumentEncoding::utf8()),
                )
                .unwrap();
            assert!(session.is_dirty(), "Qem should restore its editlog sidecar");
            assert!(session.text().starts_with("RECOVERED "));
            session.save().unwrap();
        }
        let mut session = DocumentSession::new();
        session
            .open_file_with_options(
                path.clone(),
                DocumentOpenOptions::new()
                    .with_auto_encoding_detection_and_fallback(DocumentEncoding::utf8()),
            )
            .unwrap();
        assert!(session.text().starts_with("RECOVERED "));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn qem_edits_saves_and_undoes() {
        let dir = std::env::temp_dir().join(format!(
            "zpad-qem-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("huge.txt");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        {
            let mut session = DocumentSession::new();
            session
                .open_file_with_options(
                    path.clone(),
                    DocumentOpenOptions::new()
                        .with_auto_encoding_detection_and_fallback(DocumentEncoding::utf8()),
                )
                .unwrap();
            assert_eq!(session.text(), "one\ntwo\nthree\n");
            let cursor = session.try_insert(TextPosition::new(1, 0), "new ").unwrap();
            assert_eq!(cursor.line0(), 1);
            assert_eq!(cursor.col0(), 4);
            assert!(session.is_dirty());
            session.save().unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "one\nnew two\nthree\n"
            );
            assert!(!session.is_dirty());
            assert!(session.try_undo().unwrap().changed());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn qem_state_async_open_edit_undo_save_and_conflict() {
        let (path, dir) = temp_path("qem.txt", "one\ntwo\nthree\n");
        let mut state = QemState::open_async(
            path.clone(),
            Encoding::Utf8,
            test_focus(),
            UniformListScrollHandle::new(),
            Some(dir.path().to_path_buf()),
        )
        .unwrap();
        assert!(state.is_loading());
        let events = wait_idle(&mut state);
        assert!(!state.is_loading(), "async open did not finish");
        assert!(
            events.iter().any(
                |event| matches!(event, QemEvent::LoadFinished(result) if result.result.is_ok())
            )
        );
        assert!(state.diff_recording_available());
        state.set_cursor(TextPosition::new(1, 0), false);
        state.insert("new ").unwrap();
        assert_eq!(state.edit_revision(), 1);
        assert_eq!(state.diff_op_count(), 1);
        state.undo().unwrap();
        assert_eq!(state.diff_op_count(), 0);
        state.redo().unwrap();
        assert_eq!(state.diff_op_count(), 1);
        assert_eq!(
            state.viewport_lines(0, 4),
            vec!["one", "new two", "three", ""]
        );
        state
            .start_save(1, path.clone(), false, false, false)
            .unwrap();
        let events = wait_idle(&mut state);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QemEvent::SaveFinished(done) if done.result.is_ok())),
            "{events:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "one\nnew two\nthree\n"
        );
        assert!(state.diff_recording_available());
        assert_eq!(state.diff_op_count(), 0);

        state.insert("x").unwrap();
        std::fs::write(&path, "changed externally\n").unwrap();
        // The conflict check now runs on the save worker; the save starts
        // successfully and reports the conflict through SaveFinished without
        // overwriting the file.
        state
            .start_save(2, path.clone(), false, false, false)
            .unwrap();
        let events = wait_idle(&mut state);
        assert!(
            events.iter().any(|event| matches!(
                event,
                QemEvent::SaveFinished(done) if matches!(done.result, Err(QemSaveError::Conflict { .. }))
            )),
            "{events:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "changed externally\n"
        );
        assert!(state.session.is_some());
    }

    #[test]
    fn qem_async_save_cleans_up_transaction_record() {
        let (path, dir) = temp_path("tx.txt", "one\ntwo\n");
        let mut state = QemState::open_async(
            path.clone(),
            Encoding::Utf8,
            test_focus(),
            UniformListScrollHandle::new(),
            Some(dir.path().to_path_buf()),
        )
        .unwrap();
        let _ = wait_idle(&mut state);
        state.insert("X").unwrap();
        state
            .start_save(1, path.clone(), false, false, false)
            .unwrap();
        let events = wait_idle(&mut state);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QemEvent::SaveFinished(done) if done.result.is_ok())),
            "{events:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "Xone\ntwo\n");
        let log = TransactionLog::new(dir.path());
        assert!(log.list().unwrap().is_empty());
    }

    #[test]
    fn qem_diff_export_and_apply_round_trip() {
        let (path, dir) = temp_path("diff.txt", "one\ntwo\nthree\n");
        let mut state = test_state(path.clone(), &dir);
        state.set_cursor(TextPosition::new(1, 0), false);
        state.insert("X").unwrap();
        state.set_cursor(TextPosition::new(2, 0), false);
        state.delete_forward().unwrap();
        let snapshot = state.diff_snapshot().unwrap();
        assert_eq!(snapshot.ops.len(), 2);
        let diff_path = dir.path().join("diff.txt.zpad-diff");
        let rx = spawn_export_diff_job(snapshot, diff_path.clone(), 7);
        let outcome = rx.recv_blocking().unwrap();
        assert!(outcome.result.is_ok(), "{:?}", outcome.result);
        assert!(diff_path.is_file());

        let target = dir.path().join("patched.txt");
        let rx = spawn_apply_diff_job(diff_path, target.clone(), 8);
        let outcome = rx.recv_blocking().unwrap();
        assert!(outcome.result.is_ok(), "{:?}", outcome.result);
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "one\nXtwo\nhree\n"
        );
    }

    #[test]
    fn qem_async_search_preview_and_replace() {
        let (path, dir) = temp_path("search.txt", "foo bar\nfoo baz\nfoobar\n");
        let mut state = test_state(path, &dir);
        let cancel = Arc::new(AtomicBool::new(false));
        state
            .start_search(1, "foo".into(), false, 100, cancel)
            .unwrap();
        let events = wait_idle(&mut state);
        let result = events
            .iter()
            .find_map(|event| match event {
                QemEvent::SearchFinished(result) => Some(result),
                _ => None,
            })
            .unwrap();
        assert_eq!(result.total_matches, 3);
        assert_eq!(result.hits.len(), 3);

        let cancel = Arc::new(AtomicBool::new(false));
        state
            .start_search(2, "foo\\w*".into(), true, 100, cancel)
            .unwrap();
        let events = wait_idle(&mut state);
        let regex_result = events
            .iter()
            .find_map(|event| match event {
                QemEvent::SearchFinished(result) => Some(result),
                _ => None,
            })
            .unwrap();
        assert_eq!(regex_result.total_matches, 3, "{regex_result:?}");

        let cancel = Arc::new(AtomicBool::new(false));
        state
            .start_replace_preview(3, "foo".into(), "X".into(), false, cancel)
            .unwrap();
        let events = wait_idle(&mut state);
        let preview = events
            .iter()
            .find_map(|event| match event {
                QemEvent::ReplacePreviewReady(result) => Some(result),
                _ => None,
            })
            .unwrap();
        assert_eq!(preview.total_matches, 3);
        assert_eq!(preview.revision, state.edit_revision());

        let cancel = Arc::new(AtomicBool::new(false));
        let revision = state.edit_revision();
        state
            .start_replace_apply(4, "foo".into(), "X".into(), false, revision, cancel)
            .unwrap();
        let events = wait_idle(&mut state);
        let applied = events
            .iter()
            .find_map(|event| match event {
                QemEvent::ReplaceApplied(result) => Some(result),
                _ => None,
            })
            .unwrap();
        assert!(applied.error.is_none(), "{:?}", applied.error);
        assert_eq!(applied.replaced, 3);
        assert_eq!(state.session_ref().unwrap().text(), "X bar\nX baz\nXbar\n");
        // The applied replacements are replayable as a diff.
        let snapshot = state.diff_snapshot().unwrap();
        assert_eq!(snapshot.ops.len(), 3);

        // A superseding search queued while a previous search is still
        // finishing runs as soon as the session returns.
        let cancel1 = Arc::new(AtomicBool::new(false));
        state
            .start_search(5, "X".into(), false, 100, cancel1)
            .unwrap();
        let cancel2 = Arc::new(AtomicBool::new(false));
        state
            .start_search(6, "bar".into(), false, 100, cancel2)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut latest = None;
        while Instant::now() < deadline && latest.is_none() {
            state.poll(Instant::now());
            for event in state.take_events() {
                if let QemEvent::SearchFinished(result) = event
                    && result.request_id == 6
                {
                    latest = Some(result);
                }
            }
            if state.is_busy() {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        let latest = latest.expect("queued search did not finish");
        assert_eq!(latest.total_matches, 2, "{latest:?}");
    }

    #[test]
    fn qem_editlog_flush_persists_single_idle_edit() {
        let body = "base line\n".repeat(120_000);
        let (path, dir) = temp_path("flush.txt", &body);
        let mut state = test_state(path.clone(), &dir);
        state.insert("x").unwrap();
        std::thread::sleep(FLUSH_IDLE + Duration::from_millis(20));
        state.poll(Instant::now());
        // Opening a fresh session while the first still holds the handle
        // should restore the flushed edit from the sidecar.
        let mut reopened = DocumentSession::new();
        reopened
            .open_file_with_options(
                path.clone(),
                DocumentOpenOptions::new()
                    .with_auto_encoding_detection_and_fallback(DocumentEncoding::utf8()),
            )
            .unwrap();
        assert!(reopened.is_dirty());
        assert!(reopened.text().starts_with('x'));
    }

    #[test]
    fn qem_archive_editlog_preserves_recovery_data() {
        let (path, dir) = temp_path("archive.txt", "data\n");
        let sidecar = qem_editlog_path(&path);
        std::fs::write(&sidecar, b"sidecar-bytes").unwrap();
        let data_dir = dir.path().join("data");
        let archived = archive_qem_editlog(&path, &data_dir).unwrap().unwrap();
        assert!(archived.is_file());
        assert!(!sidecar.exists());
        let manifest = archived.with_extension("json");
        assert!(manifest.is_file());
    }

    #[test]
    fn qem_async_open_reports_recovered_session_and_disables_diff() {
        let body = "recovery line\n".repeat(120_000);
        let (path, dir) = temp_path("recovered.txt", &body);
        {
            let mut session = DocumentSession::new();
            session
                .open_file_with_options(
                    path.clone(),
                    DocumentOpenOptions::new()
                        .with_auto_encoding_detection_and_fallback(DocumentEncoding::utf8()),
                )
                .unwrap();
            session
                .try_insert(TextPosition::new(0, 0), "RECOVERED ")
                .unwrap();
            session.document_mut().flush_session().unwrap();
        }
        let mut state = QemState::open_async(
            path,
            Encoding::Utf8,
            test_focus(),
            UniformListScrollHandle::new(),
            Some(dir.path().to_path_buf()),
        )
        .unwrap();
        assert!(state.is_loading());
        let events = wait_idle(&mut state);
        let load = events
            .iter()
            .find_map(|event| match event {
                QemEvent::LoadFinished(load) => Some(load),
                _ => None,
            })
            .unwrap();
        assert!(load.result.is_ok(), "{load:?}");
        assert!(load.recovered);
        assert!(!load.stale_sidecar);
        assert!(!state.diff_recording_available());
        let err = state.diff_snapshot().unwrap_err();
        assert!(err.contains("recovered"), "{err}");
    }

    #[test]
    fn qem_diff_apply_uses_private_copy_and_preserves_live_sidecar() {
        let body = "alpha\nbeta\ngamma\n".repeat(80_000);
        let (path, dir) = temp_path("large-diff.txt", &body);
        let mut state = test_state(path.clone(), &dir);
        state.insert("TOP\n").unwrap();
        state.flush_session_now();
        let sidecar = qem_editlog_path(&path);
        assert!(sidecar.is_file());
        let sidecar_before = std::fs::read(&sidecar).unwrap();
        let snapshot = state.diff_snapshot().unwrap();
        let diff_path = dir.path().join("large-diff.txt.zpad-diff");
        let outcome = spawn_export_diff_job(snapshot, diff_path.clone(), 11)
            .recv_blocking()
            .unwrap();
        assert!(outcome.result.is_ok(), "{:?}", outcome.result);

        let target = dir.path().join("patched-large.txt");
        let outcome = spawn_apply_diff_job(diff_path.clone(), target.clone(), 12)
            .recv_blocking()
            .unwrap();
        assert!(outcome.result.is_ok(), "{:?}", outcome.result);
        let expected = format!("TOP\n{body}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), expected);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        assert_eq!(std::fs::read(&sidecar).unwrap(), sidecar_before);

        // Applying in place to the recorded base also works and leaves the
        // live session's recovery sidecar alone.
        let outcome = spawn_apply_diff_job(diff_path, path.clone(), 13)
            .recv_blocking()
            .unwrap();
        assert!(outcome.result.is_ok(), "{:?}", outcome.result);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        assert_eq!(std::fs::read(&sidecar).unwrap(), sidecar_before);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".zpad-apply-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn qem_diff_round_trip_preserves_crlf() {
        let (path, dir) = temp_path("crlf.txt", "one\r\ntwo\r\nthree\r\n");
        let mut state = test_state(path.clone(), &dir);
        state.set_cursor(TextPosition::new(1, 0), false);
        state.insert("X").unwrap();
        let snapshot = state.diff_snapshot().unwrap();
        let diff_path = dir.path().join("crlf.txt.zpad-diff");
        let outcome = spawn_export_diff_job(snapshot, diff_path.clone(), 21)
            .recv_blocking()
            .unwrap();
        assert!(outcome.result.is_ok(), "{:?}", outcome.result);
        let target = dir.path().join("crlf-patched.txt");
        let outcome = spawn_apply_diff_job(diff_path, target.clone(), 22)
            .recv_blocking()
            .unwrap();
        assert!(outcome.result.is_ok(), "{:?}", outcome.result);
        assert_eq!(std::fs::read(&target).unwrap(), b"one\r\nXtwo\r\nthree\r\n");
    }

    #[test]
    fn qem_diff_apply_rejects_changed_base() {
        let (path, dir) = temp_path("stale.txt", "one\ntwo\n");
        let mut state = test_state(path.clone(), &dir);
        state.insert("X").unwrap();
        let snapshot = state.diff_snapshot().unwrap();
        let diff_path = dir.path().join("stale.txt.zpad-diff");
        let outcome = spawn_export_diff_job(snapshot, diff_path.clone(), 31)
            .recv_blocking()
            .unwrap();
        assert!(outcome.result.is_ok(), "{:?}", outcome.result);
        std::fs::write(&path, "externally changed\n").unwrap();
        let target = dir.path().join("never-written.txt");
        let outcome = spawn_apply_diff_job(diff_path, target.clone(), 32)
            .recv_blocking()
            .unwrap();
        let err = outcome.result.unwrap_err();
        assert!(
            err.contains("does not match") || err.contains("changed"),
            "{err}"
        );
        assert!(!target.exists());
    }

    #[test]
    fn qem_manual_and_idle_maintenance_run_off_thread() {
        let body = "maintenance line\n".repeat(100_000);
        let (path, dir) = temp_path("maint.txt", &body);
        let mut state = test_state(path, &dir);
        state.insert("edit\n").unwrap();
        state.start_manual_maintenance(51).unwrap();
        let events = wait_idle(&mut state);
        assert!(
            events.iter().any(|event| matches!(
                event,
                QemEvent::MaintenanceFinished(result) if result.result.is_ok()
            )),
            "{events:?}"
        );
        assert!(state.session_ref().is_ok());

        // Build a fragmented piece table until Qem recommends idle
        // compaction, then verify the poll loop schedules it off-thread.
        let body = "0123456789\n".repeat(100_000);
        let (path, dir) = temp_path("idle-maint.txt", &body);
        let mut state = test_state(path, &dir);
        {
            let session = state.session.as_mut().unwrap();
            for index in 0..2_000 {
                let line = (index * 37) % 100_000;
                let _ = session.try_insert(TextPosition::new(line, 0), "ABCDEFGHIJ");
                if session.maintenance_action() == MaintenanceAction::IdleCompaction {
                    break;
                }
            }
            assert_eq!(
                session.maintenance_action(),
                MaintenanceAction::IdleCompaction,
                "fixture did not reach idle compaction state"
            );
        }
        let now = Instant::now();
        state.last_edit_at = Some(now - MAINTENANCE_IDLE - Duration::from_secs(1));
        state.last_maintenance_check = now - MAINTENANCE_CHECK_INTERVAL - Duration::from_secs(1);
        state.last_maintenance_at = None;
        state.poll(now);
        let events = wait_idle(&mut state);
        assert!(
            events.iter().any(|event| matches!(
                event,
                QemEvent::MaintenanceFinished(result) if result.result.is_ok()
            )),
            "{events:?}"
        );
    }

    #[test]
    fn qem_piece_table_undo_redo_after_async_save() {
        let body = "piece table line\n".repeat(80_000);
        let (path, dir) = temp_path("undo-piece.txt", &body);
        let mut state = test_state(path.clone(), &dir);
        state.set_cursor(TextPosition::new(0, 0), false);
        state.insert("SAVED").unwrap();
        state
            .start_save(7, path.clone(), false, false, false)
            .unwrap();
        wait_idle(&mut state);
        assert!(state.viewport_lines(0, 1)[0].starts_with("SAVED"));
        state.set_cursor(TextPosition::new(0, 0), false);
        for ch in "UNDO1".chars() {
            state.insert(&ch.to_string()).unwrap();
        }
        assert!(state.viewport_lines(0, 1)[0].starts_with("UNDO1SAVED"));
        state.undo().unwrap();
        let after_undo = state.viewport_lines(0, 1)[0].clone();
        assert_eq!(after_undo, "UNDOSAVEDpiece table line");
        state.redo().unwrap();
        assert!(state.viewport_lines(0, 1)[0].starts_with("UNDO1SAVED"));
        state
            .start_save(8, path.clone(), false, false, false)
            .unwrap();
        wait_idle(&mut state);
        assert!(state.viewport_lines(0, 1)[0].starts_with("UNDO1SAVED"));
        state.undo().unwrap();
        assert_eq!(state.viewport_lines(0, 1)[0], "UNDOSAVEDpiece table line");
        state.redo().unwrap();
        assert!(state.viewport_lines(0, 1)[0].starts_with("UNDO1SAVED"));
    }

    #[test]
    fn qem_operation_journal_replays_delete_backspace_and_cut_undo() {
        let (path, dir) = temp_path("journal-ops.txt", "0123456789\n");
        let mut state = test_state(path, &dir);
        state.set_cursor(TextPosition::new(0, 0), false);
        state.insert("abc").unwrap();
        assert_eq!(state.viewport_lines(0, 1)[0], "abc0123456789");
        state.undo().unwrap();
        assert_eq!(state.viewport_lines(0, 1)[0], "0123456789");
        state.redo().unwrap();
        assert_eq!(state.viewport_lines(0, 1)[0], "abc0123456789");

        state.set_cursor(TextPosition::new(0, 0), false);
        state.delete_forward().unwrap();
        assert_eq!(state.viewport_lines(0, 1)[0], "bc0123456789");
        state.undo().unwrap();
        assert_eq!(state.viewport_lines(0, 1)[0], "abc0123456789");
        state.redo().unwrap();
        assert_eq!(state.viewport_lines(0, 1)[0], "bc0123456789");
        state.undo().unwrap();
        assert_eq!(state.viewport_lines(0, 1)[0], "abc0123456789");

        state.set_cursor(TextPosition::new(0, 3), false);
        state.backspace().unwrap();
        assert_eq!(state.viewport_lines(0, 1)[0], "ab0123456789");
        state.undo().unwrap();
        assert_eq!(state.viewport_lines(0, 1)[0], "abc0123456789");

        state.set_cursor(TextPosition::new(0, 0), false);
        state.set_cursor(TextPosition::new(0, 3), true);
        let cut = state.cut_selection().unwrap().unwrap();
        assert_eq!(cut, "abc");
        assert_eq!(state.viewport_lines(0, 1)[0], "0123456789");
        state.undo().unwrap();
        assert_eq!(state.viewport_lines(0, 1)[0], "abc0123456789");
        state.redo().unwrap();
        assert_eq!(state.viewport_lines(0, 1)[0], "0123456789");
    }

    #[test]
    fn qem_undo_of_unsaved_edit_leaves_no_diff_changes() {
        let (path, dir) = temp_path("undo-diff.txt", "base line\n");
        let mut state = test_state(path.clone(), &dir);
        state.set_cursor(TextPosition::new(0, 0), false);
        state.insert("SAVED").unwrap();
        state
            .start_save(5, path.clone(), false, false, false)
            .unwrap();
        wait_idle(&mut state);
        state.set_cursor(TextPosition::new(0, 0), false);
        state.insert("TEMP").unwrap();
        assert_eq!(state.diff_snapshot().unwrap().ops.len(), 1);
        state.undo().unwrap();
        let err = state.diff_snapshot().unwrap_err();
        assert!(err.contains("no changes"), "{err}");
    }

    #[test]
    fn qem_regex_capture_replacement_is_rejected() {
        let (path, dir) = temp_path("capture.txt", "foo bar\n");
        let mut state = test_state(path, &dir);
        let err = state
            .start_replace_preview(
                41,
                "(foo) (bar)".into(),
                "$2 $1".into(),
                true,
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap_err();
        assert!(err.contains("capture"), "{err}");
    }
}
