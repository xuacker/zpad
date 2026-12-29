//! 远程文件的打开、保存、重载、目录操作、搜索与格式化。
//!
//! 所有网络和磁盘工作都在后台任务上执行；界面线程只读取状态与提交任务，
//! 结果通过 GPUI 的前台回调写回 `ZPad`。远程文档用 [`RemoteLoc`] 记录主机与路径。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use gpui::{Context, Focusable, SharedString, Window};
use gpui_monaco::cursor::Selection;
use gpui_monaco::text::PointUtf16;
use zpad_core::encoding::{self, Encoding};
use zpad_core::files;
use zpad_core::formatter;
use zpad_core::search;

use zpad_remote::types::{
    ExecRequest, Metadata, OutputSource, SearchHit, SearchRequest, file_name_remote_path,
};
use zpad_remote::{Connection, EntryKind};

use crate::remote_ui::{RemoteLoc, RemotePathPrompt, RemoteWorkspace};
use crate::{
    DialogKind, DraftUse, OpenOutcome, PendingOpen, PreparedText, QuickFileEntry, SearchBatch,
    SearchRow, SearchTarget, SidebarTab, ZPad, file, history, tasks,
};

/// 远程文本文件允许打开的最大字节数。
pub const REMOTE_MAX_OPEN_BYTES: u64 = 64 << 20;

struct RemoteDecoded {
    text: String,
    encoding: Encoding,
    line_count: usize,
    mixed_eol: Option<&'static str>,
    read_only: bool,
}

fn decode_remote_bytes(bytes: Vec<u8>, meta: &Metadata) -> Result<RemoteDecoded, String> {
    let head = &bytes[..bytes.len().min(8192)];
    if !encoding::is_utf16(head) && !encoding::is_utf32(head) && head.contains(&0) {
        return Err("Binary files cannot be edited over SSH yet".into());
    }
    let (text, encoding) = encoding::detect_and_decode_owned(bytes)
        .map_err(|_| "The remote file encoding could not be detected or decoded".to_string())?;
    let stats = file::line_stats(&text);
    Ok(RemoteDecoded {
        line_count: stats.lines,
        mixed_eol: stats.mixed(),
        encoding,
        read_only: meta.readonly,
        text,
    })
}

fn system_time_to_ns(time: SystemTime) -> i64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

enum RemoteSaveError {
    Unencodable { count: usize, sample: String },
    Conflict,
    Failed(String),
}

struct RemoteSaved {
    meta: Metadata,
    line_count: usize,
    substituted: usize,
}

type RemoteSaveOutcome = Result<RemoteSaved, RemoteSaveError>;

// ---- 工作区、目录树与监视 ----

pub fn open_remote_workspace(this: &mut ZPad, loc: RemoteLoc, cx: &mut Context<ZPad>) {
    if this.remote_conn(&loc.target).is_none() {
        this.status = format!("Connect to {} before opening a remote folder", loc.target);
        cx.notify();
        return;
    }
    this.remote.workspace = Some(RemoteWorkspace {
        target: loc.target.clone(),
    });
    this.workspace = Some(loc.uri_path());
    this.open_folders.clear();
    this.set_workspace_root(Some(loc.uri_path()), cx);
    this.watch_workspace(cx);
    this.sidebar_open = true;
    this.sidebar_tab = SidebarTab::Workspace;
    this.settings.sidebar_open = true;
    this.persist.settings(&this.settings);
    this.status = format!("Opened remote folder {}", loc.display());
    this.save_session(cx);
    cx.notify();
}

pub fn request_remote_tree_dir(
    this: &mut ZPad,
    dir: PathBuf,
    loc: RemoteLoc,
    ticket: u64,
    instance: u64,
    show_hidden: bool,
    cx: &mut Context<ZPad>,
) {
    let connection = this.remote_conn(&loc.target);
    let uri_dir = dir.clone();
    let rx = tasks::submit_with(
        tasks::TaskLane::Blocking,
        tasks::TaskOptions::new(tasks::Priority::Normal).label("remote-tree"),
        move || -> files::DirListing {
            let Some(connection) = connection else {
                return files::DirListing::default();
            };
            match connection.read_dir(&loc.path) {
                Ok(entries) => {
                    let raw: Vec<(String, bool)> = entries
                        .into_iter()
                        .map(|entry| (entry.name, entry.kind == EntryKind::Dir))
                        .collect();
                    files::remote_listing(&uri_dir, raw, show_hidden)
                }
                Err(_) => files::DirListing::default(),
            }
        },
    );
    cx.spawn(async move |this, cx| {
        let listing = rx.recv().await.unwrap_or_default();
        let _ = this.update(cx, |this, cx| {
            if this.tree_instance != instance || this.tree_tickets.get(&dir) != Some(&ticket) {
                return;
            }
            this.tree_tickets.remove(&dir);
            if let Some(tree) = this.workspace_tree.take() {
                this.workspace_tree = Some(tree.with_listing(dir, listing));
                this.workspace_row_cache = None;
            }
            cx.notify();
        });
    })
    .detach();
}

pub fn stop_remote_watch(this: &mut ZPad, cx: &mut Context<ZPad>) {
    if let Some((target, watch_id)) = this.remote.watch.take()
        && let Some(connection) = this.remote_conn(&target)
    {
        let _ = tasks::submit(
            tasks::TaskLane::Blocking,
            move || {
                let _ = connection.unwatch(watch_id);
            },
        );
    }
    let _ = cx;
}

pub fn watch_remote_workspace(this: &mut ZPad, loc: RemoteLoc, cx: &mut Context<ZPad>) {
    stop_remote_watch(this, cx);
    let Some(connection) = this.remote_conn(&loc.target) else {
        return;
    };
    let target = loc.target.clone();
    let path = loc.path.clone();
    let instance = this.tree_instance;
    let rx = tasks::submit_with(
        tasks::TaskLane::Blocking,
        tasks::TaskOptions::new(tasks::Priority::Background).label("remote-watch"),
        move || connection.watch(&path).map_err(|err| err.to_string()),
    );
    cx.spawn(async move |this, cx| {
        let Some(result) = rx.recv().await else {
            return;
        };
        let _ = this.update(cx, |this, _cx| {
            if this.tree_instance != instance {
                if let Ok(watch_id) = result
                    && let Some(connection) = this.remote_conn(&target)
                {
                    let _ = tasks::submit(tasks::TaskLane::Blocking, move || {
                        let _ = connection.unwatch(watch_id);
                    });
                }
                return;
            }
            match result {
                Ok(watch_id) => {
                    this.remote.watch = Some((target.clone(), watch_id));
                }
                Err(error) => {
                    tracing::debug!(%error, target = %target, "remote watch unavailable");
                }
            }
        });
    })
    .detach();
}

// ---- 快速打开扫描 ----

pub fn start_remote_quick_scan(
    this: &mut ZPad,
    loc: RemoteLoc,
    generation: u64,
    cancel: Arc<AtomicBool>,
    show_hidden: bool,
    cx: &mut Context<ZPad>,
) {
    let connection = this.remote_conn(&loc.target);
    let rx = tasks::submit_with(
        tasks::TaskLane::Blocking,
        tasks::TaskOptions::new(tasks::Priority::Background)
            .key("quick-scan")
            .cancel(cancel.clone())
            .label("remote-quick-scan"),
        move || -> Option<(Arc<Vec<QuickFileEntry>>, bool)> {
            let connection = connection?;
            let limit = crate::QUICK_FILE_SCAN_LIMIT as u32;
            match connection.list_files(&loc.path, show_hidden, limit, Some(&cancel)) {
                Ok((paths, truncated)) => {
                    let target = loc.target.clone();
                    let entries: Vec<QuickFileEntry> = paths
                        .into_iter()
                        .map(|path| {
                            QuickFileEntry::new(RemoteLoc::new(target.clone(), path).uri_path())
                        })
                        .collect();
                    Some((Arc::new(entries), truncated))
                }
                Err(_) => Some((Arc::new(Vec::new()), false)),
            }
        },
    );
    cx.spawn(async move |this, cx| {
        let Some(Some((files, truncated))) = rx.recv().await else {
            return;
        };
        let _ = this.update(cx, |this, cx| {
            if this.quick_generation != generation {
                return;
            }
            this.quick_scanning = false;
            this.quick_cancel = None;
            this.quick_files = files;
            this.quick_files_truncated = truncated;
            if this.quick_open {
                this.schedule_quick_filter(cx);
            }
            cx.notify();
        });
    })
    .detach();
}

// ---- 打开远程文件 ----

pub fn open_remote_uri(
    this: &mut ZPad,
    loc: RemoteLoc,
    transient: bool,
    window: &mut Window,
    cx: &mut Context<ZPad>,
) {
    let path = loc.uri_path();
    if crate::languages::needs_bundled_language(&path) {
        if this.startup_gate {
            this.pending_bundled_languages = true;
        } else {
            this.ensure_bundled_languages(cx);
        }
    }
    if let Some(doc) = this.find_open_doc(&path) {
        let pane = this.focused_pane;
        if let Some(index) = this
            .tabs
            .iter()
            .position(|tab| tab.doc == doc && tab.pane == pane)
        {
            if !transient {
                this.tabs[index].transient = false;
            }
            this.activate_tab(index, pane, window, cx);
        } else {
            if transient && this.settings.preview_tabs {
                this.evict_preview_tab(cx);
            }
            this.add_tab_for_doc(doc, pane, transient && this.settings.preview_tabs, window, cx);
            this.save_session(cx);
        }
        this.apply_pending_goto(doc, &path, window, cx);
        return;
    }
    if transient && this.settings.preview_tabs {
        this.evict_preview_tab(cx);
    }
    let preview = transient && this.settings.preview_tabs;
    let doc = this.push_document_shell(Some(path.clone()), preview, cx);
    this.docs[doc].remote = Some(loc.clone());
    let generation = this.next_open;
    this.next_open += 1;
    let cancel = Arc::new(AtomicBool::new(false));
    this.docs[doc].pending = Some(PendingOpen {
        generation,
        cancel: cancel.clone(),
    });
    let doc_id = this.docs[doc].id;
    let connection = this.remote_conn(&loc.target);
    let open_loc = loc.clone();
    let open_cancel = cancel.clone();
    let rx = tasks::submit_with(
        tasks::TaskLane::Blocking,
        tasks::TaskOptions::new(tasks::Priority::High)
            .key(format!("open:{doc_id}"))
            .cancel(open_cancel.clone())
            .label("remote-open"),
        move || -> OpenOutcome {
            if open_cancel.load(Ordering::Relaxed) {
                return OpenOutcome::Failed("Open cancelled".into());
            }
            let Some(connection) = connection else {
                return OpenOutcome::Failed(format!(
                    "Not connected to {}. Use Remote: Connect to Host first.",
                    open_loc.target
                ));
            };
            let (bytes, meta) = match connection.read_file(
                &open_loc.path,
                REMOTE_MAX_OPEN_BYTES,
                Some(&open_cancel),
            ) {
                Ok(pair) => pair,
                Err(err) => {
                    return OpenOutcome::Failed(format!("Remote open failed: {err}"));
                }
            };
            if open_cancel.load(Ordering::Relaxed) {
                return OpenOutcome::Failed("Open cancelled".into());
            }
            let head = &bytes[..bytes.len().min(8192)];
            let is_binary = !encoding::is_utf16(head)
                && !encoding::is_utf32(head)
                && head.contains(&0);
            if is_binary {
                if bytes.len() as u64 > file::HEX_MAX_BYTES {
                    return OpenOutcome::Failed(
                        "binary files larger than 64 MB cannot be opened over SSH in the hex editor"
                            .into(),
                    );
                }
                return OpenOutcome::Hex {
                    opened: file::OpenedBinary {
                        path: open_loc.uri_path(),
                        bytes,
                        size: meta.size,
                        modified: meta.modified(),
                    },
                    draft: None,
                };
            }
            match decode_remote_bytes(bytes, &meta) {
                Ok(decoded) => {
                    let buffer = gpui_monaco::text::Buffer::new(&decoded.text);
                    OpenOutcome::Text {
                        prepared: PreparedText {
                            path: open_loc.uri_path(),
                            buffer,
                            encoding: decoded.encoding,
                            size: meta.size,
                            modified: meta.modified(),
                            read_only: decoded.read_only,
                            line_count: decoded.line_count,
                            mixed_eol: decoded.mixed_eol,
                            draft: DraftUse::None,
                        },
                    }
                }
                Err(err) => OpenOutcome::Failed(err),
            }
        },
    );
    cx.spawn_in(window, async move |this, cx| {
        let Some(outcome) = rx.recv().await else {
            return;
        };
        let _ = this.update_in(cx, |this, window, cx| {
            let current = this
                .doc_index_by_id(doc_id)
                .and_then(|index| this.docs[index].pending.as_ref().map(|p| p.generation));
            if current != Some(generation) {
                return;
            }
            this.finish_open(doc_id, generation, outcome, window, cx);
        });
    })
    .detach();
    this.scroll_active_into_view();
    cx.notify();
}

/// 打开完成后，把搜索结果的选中范围应用到编辑器（搜索跳转在文档仍在打开时到达）。
pub fn apply_pending_reveal(this: &mut ZPad, doc_index: usize, cx: &mut Context<ZPad>) {
    if this.remote.pending_reveal.is_empty() {
        return;
    }
    let Some(path) = this.docs.get(doc_index).and_then(|doc| doc.path.clone()) else {
        return;
    };
    let Some((start, end, line)) = this.remote.pending_reveal.remove(&path) else {
        return;
    };
    let Some(model) = this.docs[doc_index].model().cloned() else {
        return;
    };
    let Some(editor) = this
        .tabs
        .iter()
        .find(|tab| tab.doc == doc_index)
        .and_then(|tab| tab.editor.clone())
    else {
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
        editor.reveal_position_in_center(
            PointUtf16::new(start_point.row, start_point.column),
            cx,
        );
    });
    this.status = format!("Line {}", line + 1);
}

// ---- 保存远程文件 ----

pub fn save_remote_doc(
    this: &mut ZPad,
    doc_index: usize,
    window: &mut Window,
    cx: &mut Context<ZPad>,
) {
    if this.docs[doc_index].is_pending() || this.docs[doc_index].is_deferred() {
        this.status = "The file is still opening".into();
        cx.notify();
        return;
    }
    let Some(loc) = this.docs[doc_index].remote.clone() else {
        return;
    };
    if this.docs[doc_index].is_hex() {
        save_remote_hex(this, doc_index, loc, window, cx);
        return;
    }
    if this.docs[doc_index].read_only {
        open_remote_save_as_prompt(this, doc_index, cx);
        return;
    }
    let encoding = this.docs[doc_index].encoding;
    let doc_id = this.docs[doc_index].id;
    if !this.format_busy && this.settings.format_enabled && this.settings.format_on_save {
        if let Some(model) = this.docs[doc_index].model().cloned() {
            let path = this.docs[doc_index].path.clone();
            let language = crate::document_language_id(cx, Some(&model), path.as_deref());
            match remote_formatter_argv(&this.settings, language.as_deref(), &loc) {
                Ok((_language, tool_name, program, rest)) => {
                    let text = {
                        let model = model.read(cx);
                        let rope = model.buffer().rope();
                        rope.text_for_range(0..rope.len())
                    };
                    if !text.trim().is_empty()
                        && let Some(connection) = this.remote_conn(&loc.target)
                    {
                        let version = model.read(cx).version();
                        let parent = loc
                            .parent()
                            .map(|parent| parent.path)
                            .unwrap_or_else(|| "/".into());
                        let request = ExecRequest {
                            program,
                            args: rest,
                            cwd: parent,
                            env: Vec::new(),
                            stdin: text.into_bytes(),
                        };
                        let save_loc = loc.clone();
                        this.format_busy = true;
                        this.status = format!("Formatting with {tool_name} before save…");
                        cx.notify();
                        cx.spawn_in(window, async move |this, cx| {
                            let result = tasks::run(tasks::TaskLane::Blocking, move || {
                                run_remote_formatter(&connection, &request)
                            })
                            .await;
                            let _ = this.update_in(cx, |this, window, cx| {
                                this.format_busy = false;
                                if let Some(index) = this.doc_index_by_id(doc_id) {
                                    match &result {
                                        Ok(formatted) => {
                                            let formatted = history::normalize_lf(formatted);
                                            if let Some(model) = this.docs[index].model().cloned() {
                                                if model.read(cx).version() == version {
                                                    let current = {
                                                        let model = model.read(cx);
                                                        let rope = model.buffer().rope();
                                                        rope.text_for_range(0..rope.len())
                                                    };
                                                    if formatted != current {
                                                        let old_len = current.len();
                                                        let _ = model.update(cx, |model, cx| {
                                                            model.edit(
                                                                vec![(0..old_len, formatted)],
                                                                cx,
                                                            )
                                                        });
                                                    }
                                                } else {
                                                    this.format_warning.insert(
                                                        doc_id,
                                                        "format skipped: document edited during formatting"
                                                            .into(),
                                                    );
                                                }
                                            }
                                        }
                                        Err(err) => {
                                            this.format_warning.insert(
                                                doc_id,
                                                format!("format failed ({tool_name}): {err}"),
                                            );
                                        }
                                    }
                                    start_remote_save(
                                        this,
                                        index,
                                        save_loc,
                                        false,
                                        false,
                                        encoding,
                                        "Saved".to_string(),
                                        false,
                                        window,
                                        cx,
                                    );
                                }
                            });
                        })
                        .detach();
                        return;
                    }
                }
                Err(formatter::Resolution::Missing { message, .. }) => {
                    this.format_warning
                        .insert(doc_id, format!("format skipped: {message}"));
                }
                Err(_) => {}
            }
        }
    }
    start_remote_save(
        this,
        doc_index,
        loc,
        false,
        false,
        encoding,
        "Saved".to_string(),
        false,
        window,
        cx,
    );
}

pub fn save_remote_doc_as(
    this: &mut ZPad,
    doc_index: usize,
    new_loc: RemoteLoc,
    window: &mut Window,
    cx: &mut Context<ZPad>,
) {
    if this.docs[doc_index].is_pending() || this.docs[doc_index].is_deferred() {
        this.status = "The file is still opening".into();
        cx.notify();
        return;
    }
    let encoding = this.docs[doc_index].encoding;
    start_remote_save(
        this,
        doc_index,
        new_loc,
        false,
        false,
        encoding,
        "Saved as".to_string(),
        false,
        window,
        cx,
    );
}

pub fn open_remote_save_as_prompt(this: &mut ZPad, doc_index: usize, cx: &mut Context<ZPad>) {
    let Some(loc) = this.docs[doc_index].remote.clone() else {
        return;
    };
    this.remote.path_prompt = Some(RemotePathPrompt {
        doc_id: this.docs[doc_index].id,
        value: loc.path,
        error: String::new(),
    });
    cx.notify();
}

#[allow(clippy::too_many_arguments)]
fn start_remote_save(
    this: &mut ZPad,
    doc_index: usize,
    loc: RemoteLoc,
    overwrite: bool,
    substitute: bool,
    encoding: Encoding,
    verb: String,
    batch: bool,
    window: &mut Window,
    cx: &mut Context<ZPad>,
) {
    let Some(model) = this.docs[doc_index].model().cloned() else {
        this.status = "This document cannot be saved".into();
        cx.notify();
        return;
    };
    let doc_id = this.docs[doc_index].id;
    let doc_loc = this.docs[doc_index].remote.clone();
    let same_path =
        doc_loc.as_ref().is_some_and(|current| current.target == loc.target && current.path == loc.path);
    let expected = if same_path && this.docs[doc_index].modified != SystemTime::UNIX_EPOCH {
        Some((
            system_time_to_ns(this.docs[doc_index].modified),
            this.docs[doc_index].size,
        ))
    } else {
        None
    };
    let connection = this.remote_conn(&loc.target);
    let snapshot = model.read(cx).buffer().snapshot();
    let version = model.read(cx).version();
    this.saves_in_flight += 1;
    this.format_warning.remove(&doc_id);
    this.status = format!("Saving {}…", loc.display());
    cx.notify();
    let worker_loc = loc.clone();
    cx.spawn_in(window, async move |this, cx| {
        let result = tasks::run_with(
            tasks::TaskLane::Blocking,
            tasks::TaskOptions::new(tasks::Priority::High).label("remote-save"),
            move || -> RemoteSaveOutcome {
                let loc = worker_loc;
                let Some(connection) = connection else {
                    return Err(RemoteSaveError::Failed(format!(
                        "Not connected to {}. Reconnect from the Remote menu and try again.",
                        loc.target
                    )));
                };
                let rope = snapshot.rope();
                let text = rope.text_for_range(0..rope.len());
                let mut substituted = 0usize;
                let encoded_text: std::borrow::Cow<'_, str> = if substitute {
                    let (count, _) = encoding::unencodable_chars(&text, encoding);
                    substituted = count;
                    if count > 0 {
                        std::borrow::Cow::Owned(
                            text.chars()
                                .map(|ch| {
                                    if encoding.can_encode_char(ch) {
                                        ch
                                    } else {
                                        '?'
                                    }
                                })
                                .collect(),
                        )
                    } else {
                        std::borrow::Cow::Borrowed(text.as_str())
                    }
                } else {
                    std::borrow::Cow::Borrowed(text.as_str())
                };
                let bytes = match encoding::encode(&encoded_text, encoding) {
                    Ok(bytes) => bytes,
                    Err(_) => {
                        let (count, chars) = encoding::unencodable_chars(&text, encoding);
                        let sample = chars
                            .iter()
                            .take(5)
                            .map(|ch| format!("{ch:?} (U+{:04X})", *ch as u32))
                            .collect::<Vec<_>>()
                            .join(", ");
                        return Err(RemoteSaveError::Unencodable { count, sample });
                    }
                };
                let line_count = file::line_stats(&encoded_text).lines;
                let mut expected = expected;
                if !same_path {
                    match connection.stat(&loc.path, true) {
                        Ok(meta) if meta.is_dir() => {
                            return Err(RemoteSaveError::Failed(
                                "Cannot save over a folder on the remote host".into(),
                            ));
                        }
                        Ok(_) if !overwrite => return Err(RemoteSaveError::Conflict),
                        Ok(_) => expected = None,
                        Err(err) if err.is_not_found() => expected = None,
                        Err(err) => return Err(RemoteSaveError::Failed(err.to_string())),
                    }
                }
                match connection.write_file(&loc.path, &bytes, expected, overwrite) {
                    Ok(meta) => Ok(RemoteSaved {
                        meta,
                        line_count,
                        substituted,
                    }),
                    Err(err) if err.is_conflict() => Err(RemoteSaveError::Conflict),
                    Err(err) => Err(RemoteSaveError::Failed(err.to_string())),
                }
            },
        )
        .await;
        let Some(result) = result else {
            return;
        };
        let _ = this.update_in(cx, |this, window, cx| {
            finish_remote_save(
                this, doc_id, loc, encoding, version, verb, batch, result, window, cx,
            );
        });
    })
    .detach();
}

#[allow(clippy::too_many_arguments)]
fn finish_remote_save(
    this: &mut ZPad,
    doc_id: u64,
    loc: RemoteLoc,
    encoding: Encoding,
    version: usize,
    verb: String,
    batch: bool,
    result: RemoteSaveOutcome,
    window: &mut Window,
    cx: &mut Context<ZPad>,
) {
    this.saves_in_flight = this.saves_in_flight.saturating_sub(1);
    let Some(doc_index) = this.doc_index_by_id(doc_id) else {
        if batch {
            this.complete_batch_save(false, cx);
        }
        return;
    };
    match result {
        Err(RemoteSaveError::Unencodable { count, sample }) => {
            this.show_decision(
                DialogKind::RemoteUnencodable {
                    doc_id,
                    loc,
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
        Err(RemoteSaveError::Conflict) => {
            this.show_decision(
                DialogKind::RemoteSaveConflict {
                    doc_id,
                    loc: loc.clone(),
                    encoding,
                    verb,
                    batch,
                },
                "File changed on the remote host",
                format!(
                    "{} was changed or created on the remote host since it was opened.\n\nOverwrite it, reload the remote copy, or cancel.",
                    loc.display()
                ),
                vec!["Overwrite", "Reload from Remote", "Cancel"],
                cx,
            );
        }
        Err(RemoteSaveError::Failed(err)) => {
            this.close_after_save = None;
            if this.pending_quit {
                this.pending_quit = false;
                this.status = format!("Quit cancelled: {err}");
                this.save_session(cx);
                cx.notify();
                return;
            }
            if batch {
                this.complete_batch_save(false, cx);
                return;
            }
            this.status = err.clone();
            this.show_decision(
                DialogKind::RemoteSaveFailed {
                    doc_id,
                    error: err.clone(),
                },
                "Save failed",
                format!("{err}\n\nRetry saving?"),
                vec!["Retry", "Cancel"],
                cx,
            );
        }
        Ok(saved) => {
            let Some(model) = this.docs[doc_index].model().cloned() else {
                if batch {
                    this.complete_batch_save(false, cx);
                }
                return;
            };
            let clean = model.read(cx).version() <= version;
            if saved.substituted > 0 {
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
                if replaced != current {
                    let old_len = current.len();
                    this.docs[doc_index].suppress_edit_events = true;
                    let _ =
                        model.update(cx, |model, cx| model.edit(vec![(0..old_len, replaced)], cx));
                    this.docs[doc_index].suppress_edit_events = false;
                }
            }
            let was_read_only = this.docs[doc_index].read_only;
            let new_uri = loc.uri_path();
            let old_path = this.docs[doc_index].path.clone();
            let old_loc = this.docs[doc_index].remote.clone();
            this.docs[doc_index].path = Some(new_uri.clone());
            this.docs[doc_index].remote = Some(loc.clone());
            if old_path.as_ref() != Some(&new_uri) || old_loc.as_ref() != Some(&loc) {
                let doc = &mut this.docs[doc_index];
                doc.display_name = None;
                doc.language_path = None;
                doc.history_entry_id = None;
            }
            let language = gpui_monaco::language_registry(cx)
                .language_for_path(&new_uri)
                .map(|language| SharedString::from(language.id.to_string()));
            model.update(cx, |model, cx| model.set_language(language, cx));
            let saved_version = if saved.substituted > 0 && clean {
                model.read(cx).version()
            } else {
                version
            };
            {
                let doc = &mut this.docs[doc_index];
                doc.size = saved.meta.size;
                doc.read_only = false;
                doc.line_count = saved.line_count;
                doc.saved_version = doc.saved_version.max(saved_version);
                doc.modified = saved.meta.modified();
                if clean {
                    doc.draft_dirty = false;
                }
                doc.autosave_conflict = false;
            }
            if clean {
                this.remove_draft(doc_index, cx);
            }
            if was_read_only {
                let settings = this.settings.clone();
                let degrade = this.docs[doc_index].line_count > crate::DEGRADE_LINES
                    || this.docs[doc_index].size > crate::DEGRADE_BYTES;
                let language = crate::document_language_id(cx, Some(&model), Some(&new_uri));
                for tab in this.tabs.iter().filter(|tab| tab.doc == doc_index) {
                    if let Some(editor) = tab.editor.clone() {
                        let options = crate::editor_options_for_language(
                            &settings,
                            language.as_deref(),
                            Some(&new_uri),
                            false,
                            degrade,
                        );
                        editor.update(cx, |editor, cx| {
                            editor.update_options(options, cx);
                        });
                    }
                }
            }
            let format_note = this.format_warning.remove(&doc_id);
            if batch {
                this.complete_batch_save(true, cx);
                this.save_session(cx);
                return;
            }
            let mut status = if saved.substituted > 0 {
                format!(
                    "{verb} {} · replaced {} unmappable characters",
                    loc.display(),
                    saved.substituted
                )
            } else if clean {
                format!("{verb} {}", loc.display())
            } else {
                format!("{verb} {} · newer edits pending", loc.display())
            };
            if let Some(note) = format_note {
                status.push_str(" · ");
                status.push_str(&note);
            }
            this.status = status;
            this.save_session(cx);
            if clean {
                this.flash_saved(cx);
            }
            let is_active = this.active_doc().is_some_and(|doc| doc.id == doc_id);
            if is_active {
                window.set_window_title(&format!(
                    "{} — ZPad",
                    new_uri
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "ZPad".into())
                ));
                if let Some(index) = this.focused_index()
                    && let Some(editor) = this.tabs[index].editor.clone()
                {
                    window.focus(&editor.focus_handle(cx), cx);
                }
            }
            if let Some(tab_id) = this.take_pending_close(doc_id)
                && let Some(index) = this.tabs.iter().position(|tab| tab.id == tab_id)
            {
                this.finish_close_tab(index, window, cx);
            }
            this.maybe_finish_pending_quit(cx);
        }
    }
    cx.notify();
}

fn save_remote_hex(
    this: &mut ZPad,
    doc_index: usize,
    loc: RemoteLoc,
    _window: &mut Window,
    cx: &mut Context<ZPad>,
) {
    let Some(bytes) = this.docs[doc_index].hex().map(|hex| hex.bytes.clone()) else {
        return;
    };
    let doc_id = this.docs[doc_index].id;
    let connection = this.remote_conn(&loc.target);
    let expected = if this.docs[doc_index].modified != SystemTime::UNIX_EPOCH {
        Some((
            system_time_to_ns(this.docs[doc_index].modified),
            this.docs[doc_index].size,
        ))
    } else {
        None
    };
    this.saves_in_flight += 1;
    this.status = format!("Saving {}…", loc.display());
    cx.notify();
    let worker_loc = loc.clone();
    cx.spawn(async move |this, cx| {
        let result = tasks::run_with(
            tasks::TaskLane::Blocking,
            tasks::TaskOptions::new(tasks::Priority::High).label("remote-save"),
            move || -> Result<Metadata, String> {
                let Some(connection) = connection else {
                    return Err(format!("Not connected to {}", worker_loc.target));
                };
                connection
                    .write_file(&worker_loc.path, &bytes, expected, false)
                    .map_err(|err| err.to_string())
            },
        )
        .await;
        let Some(result) = result else {
            return;
        };
        let _ = this.update(cx, |this, cx| {
            this.saves_in_flight = this.saves_in_flight.saturating_sub(1);
            let Some(index) = this.doc_index_by_id(doc_id) else {
                return;
            };
            match result {
                Ok(meta) => {
                    let doc = &mut this.docs[index];
                    doc.size = meta.size;
                    doc.modified = meta.modified();
                    if let Some(hex) = doc.hex_mut() {
                        hex.size = meta.size;
                        hex.modified = meta.modified();
                        hex.dirty = false;
                    }
                    this.status = format!("Saved {}", loc.display());
                    this.flash_saved(cx);
                }
                Err(err) => {
                    this.status = format!("Save failed: {err}");
                }
            }
            cx.notify();
        });
    })
    .detach();
}

pub fn remote_dialog_unencodable(
    this: &mut ZPad,
    doc_id: u64,
    loc: RemoteLoc,
    encoding: Encoding,
    verb: String,
    batch: bool,
    choice: usize,
    window: &mut Window,
    cx: &mut Context<ZPad>,
) {
    let Some(index) = this.doc_index_by_id(doc_id) else {
        if batch {
            this.complete_batch_save(false, cx);
        }
        return;
    };
    match choice {
        0 => {
            this.docs[index].encoding = Encoding::Utf8;
            start_remote_save(
                this,
                index,
                loc,
                false,
                false,
                Encoding::Utf8,
                verb,
                batch,
                window,
                cx,
            );
        }
        1 => {
            start_remote_save(this, index, loc, false, true, encoding, verb, batch, window, cx);
        }
        _ => {
            this.close_after_save = None;
            if this.pending_quit {
                this.pending_quit = false;
                this.status = "Quit cancelled: unsaved changes remain".into();
            }
            if batch {
                this.complete_batch_save(false, cx);
            } else if !this.status.contains("Quit cancelled") {
                this.status = "Save cancelled: unmappable characters".into();
            }
        }
    }
    cx.notify();
}

#[allow(clippy::too_many_arguments)]
pub fn remote_dialog_conflict(
    this: &mut ZPad,
    doc_id: u64,
    loc: RemoteLoc,
    encoding: Encoding,
    verb: String,
    batch: bool,
    choice: usize,
    window: &mut Window,
    cx: &mut Context<ZPad>,
) {
    let Some(index) = this.doc_index_by_id(doc_id) else {
        if batch {
            this.complete_batch_save(false, cx);
        }
        return;
    };
    match choice {
        0 => {
            start_remote_save(this, index, loc, true, false, encoding, verb, batch, window, cx);
        }
        1 => {
            this.clear_pending_close_for(doc_id);
            if batch {
                this.complete_batch_save(false, cx);
            }
            if this.pending_quit {
                this.pending_quit = false;
                this.status = "Quit cancelled: unsaved changes remain".into();
            }
            reload_remote_doc(this, index, cx);
        }
        _ => {
            this.clear_pending_close_for(doc_id);
            this.status = "Save cancelled: file changed on the remote host".into();
            if batch {
                this.complete_batch_save(false, cx);
            }
            if this.pending_quit {
                this.pending_quit = false;
                this.status = "Quit cancelled: unsaved changes remain".into();
            }
        }
    }
    cx.notify();
}

pub fn remote_dialog_save_failed(
    this: &mut ZPad,
    doc_id: u64,
    error: String,
    choice: usize,
    window: &mut Window,
    cx: &mut Context<ZPad>,
) {
    if choice == 0 {
        if let Some(index) = this.doc_index_by_id(doc_id) {
            save_remote_doc(this, index, window, cx);
            return;
        }
    }
    this.status = error;
    cx.notify();
}

// ---- 重载与外部变化 ----

pub fn reload_remote_doc(this: &mut ZPad, doc_index: usize, cx: &mut Context<ZPad>) {
    let Some(loc) = this.docs[doc_index].remote.clone() else {
        return;
    };
    let doc_id = this.docs[doc_index].id;
    let Some(connection) = this.remote_conn(&loc.target) else {
        this.status = format!("Not connected to {} — cannot reload", loc.target);
        cx.notify();
        return;
    };
    this.status = format!("Reloading {} from remote…", loc.display());
    cx.notify();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_loc = loc.clone();
    let rx = tasks::submit_with(
        tasks::TaskLane::Blocking,
        tasks::TaskOptions::new(tasks::Priority::High).label("remote-reload"),
        move || -> Result<(RemoteDecoded, Metadata), String> {
            let (bytes, meta) = connection
                .read_file(&worker_loc.path, REMOTE_MAX_OPEN_BYTES, Some(&cancel))
                .map_err(|err| err.to_string())?;
            let decoded = decode_remote_bytes(bytes, &meta)?;
            Ok((decoded, meta))
        },
    );
    cx.spawn(async move |this, cx| {
        let Some(result) = rx.recv().await else {
            return;
        };
        let _ = this.update(cx, |this, cx| {
            let Some(index) = this.doc_index_by_id(doc_id) else {
                return;
            };
            let Some(model) = this.docs[index].model().cloned() else {
                return;
            };
            match result {
                Ok((decoded, meta)) => {
                    let old_len = model.read(cx).buffer().len();
                    let old_version = model.read(cx).version();
                    this.docs[index].suppress_edit_events = true;
                    this.docs[index].reload_suppress_version = Some(old_version + 1);
                    let outcome = model.update(cx, |model, cx| {
                        model.edit(vec![(0..old_len, decoded.text.clone())], cx)
                    });
                    this.docs[index].suppress_edit_events = false;
                    let new_version = model.read(cx).version();
                    if new_version == old_version {
                        this.docs[index].reload_suppress_version = None;
                    }
                    if let Err(err) = outcome {
                        this.status = format!("Reload failed: {err}");
                        cx.notify();
                        return;
                    }
                    {
                        let doc = &mut this.docs[index];
                        doc.encoding = decoded.encoding;
                        doc.size = meta.size;
                        doc.modified = meta.modified();
                        doc.line_count = decoded.line_count;
                        doc.saved_version = new_version;
                        doc.draft_dirty = false;
                        doc.read_only = decoded.read_only;
                    }
                    this.remove_draft(index, cx);
                    tracing::debug!(
                        doc_id,
                        draft_dirty = this.docs[index].draft_dirty,
                        saved = this.docs[index].saved_version,
                        current = model.read(cx).version(),
                        "remote reload applied"
                    );
                    this.status = format!("Reloaded {}", loc.display());
                }
                Err(err) => {
                    this.status = format!("Reload failed: {err}");
                }
            }
            cx.notify();
        });
    })
    .detach();
}

/// 检查打开的远程文档在远端是否被其他程序修改（文件监视事件或窗口重新激活时调用）。
pub fn check_remote_external_changes(this: &mut ZPad, cx: &mut Context<ZPad>) {
    if this.dialog.is_some() || this.saves_in_flight > 0 {
        return;
    }
    let mut items = Vec::new();
    for doc in &this.docs {
        if doc.is_pending() || doc.is_deferred() {
            continue;
        }
        let Some(loc) = doc.remote.clone() else {
            continue;
        };
        if doc.model().is_none() {
            continue;
        }
        let Some(connection) = this.remote_conn(&loc.target) else {
            continue;
        };
        let Some(path) = doc.path.clone() else {
            continue;
        };
        items.push((
            doc.id,
            path,
            loc,
            connection,
            doc.size,
            system_time_to_ns(doc.modified),
        ));
    }
    if items.is_empty() {
        return;
    }
    let rx = tasks::submit_with(
        tasks::TaskLane::Blocking,
        tasks::TaskOptions::new(tasks::Priority::Background)
            .key("remote-external-check")
            .label("remote-external"),
        move || -> Vec<(u64, PathBuf, RemoteLoc, Metadata)> {
            let mut changed = Vec::new();
            for (doc_id, path, loc, connection, size, mtime_ns) in items {
                match connection.stat(&loc.path, true) {
                    Ok(meta)
                        if meta.is_file()
                            && (meta.size != size || meta.mtime_ns != mtime_ns) =>
                    {
                        changed.push((doc_id, path, loc, meta));
                    }
                    _ => {}
                }
            }
            changed
        },
    );
    cx.spawn(async move |this, cx| {
        let Some(changed) = rx.recv().await else {
            return;
        };
        if changed.is_empty() {
            return;
        }
        let _ = this.update(cx, |this, cx| {
            for (doc_id, path, loc, meta) in changed {
                let Some(index) = this.doc_index_by_id(doc_id) else {
                    continue;
                };
                if this.docs[index].is_pending()
                    || this.docs[index].is_deferred()
                    || this.dialog.is_some()
                {
                    continue;
                }
                if this.docs[index].size == meta.size
                    && system_time_to_ns(this.docs[index].modified) == meta.mtime_ns
                {
                    continue;
                }
                let dirty = this.doc_is_dirty(&this.docs[index], cx);
                if !dirty {
                    reload_remote_doc(this, index, cx);
                    continue;
                }
                this.show_decision(
                    DialogKind::ExternalChange {
                        doc_id,
                        path: path.clone(),
                        size: meta.size,
                        modified: meta.modified(),
                    },
                    "File changed on the remote host",
                    format!(
                        "{} was changed by another program or session on {}.\nReload it and discard your changes?",
                        loc.display(),
                        loc.target
                    ),
                    vec!["Reload", "Keep"],
                    cx,
                );
            }
            cx.notify();
        });
    })
    .detach();
}

// ---- 远程目录树操作 ----

fn parse_remote(path: &Path) -> Result<RemoteLoc, String> {
    RemoteLoc::parse_path(path).ok_or_else(|| "Not a remote path".to_string())
}

fn remote_top_level(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let all = paths.clone();
    paths
        .into_iter()
        .filter(|path| {
            !all.iter()
                .any(|other| other != path && path.starts_with(other))
        })
        .collect()
}

fn fold_affected(dirs: &mut Vec<PathBuf>, loc: &RemoteLoc) {
    if let Some(parent) = loc.parent() {
        let uri = parent.uri_path();
        if !dirs.contains(&uri) {
            dirs.push(uri);
        }
    }
}

pub fn create_remote_entry(
    this: &mut ZPad,
    dir: PathBuf,
    name: String,
    is_dir: bool,
    window: &mut Window,
    cx: &mut Context<ZPad>,
) {
    let name = name.trim().to_string();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
    {
        this.status = "Enter a name without a path separator".into();
        cx.notify();
        return;
    }
    let loc = match parse_remote(&dir) {
        Ok(loc) => loc,
        Err(err) => {
            this.status = err;
            cx.notify();
            return;
        }
    };
    let new_loc = loc.join(&name);
    let Some(connection) = this.remote_conn(&loc.target) else {
        this.status = format!("Not connected to {}", loc.target);
        cx.notify();
        return;
    };
    let target_path = new_loc.path.clone();
    let display = new_loc.display();
    let rx = tasks::submit_with(
        tasks::TaskLane::Blocking,
        tasks::TaskOptions::new(tasks::Priority::Normal).label("remote-create"),
        move || -> Result<(), String> {
            if is_dir {
                connection
                    .create_dir(&target_path, false)
                    .map_err(|err| err.to_string())
            } else {
                connection
                    .create_new(&target_path, b"")
                    .map(|_| ())
                    .map_err(|err| err.to_string())
            }
        },
    );
    cx.spawn_in(window, async move |this, cx| {
        let Some(result) = rx.recv().await else {
            return;
        };
        let _ = this.update_in(cx, |this, window, cx| {
            match result {
                Ok(()) => {
                    this.open_folders.insert(dir.clone());
                    this.refresh_tree_dirs(std::iter::once(dir.clone()), cx);
                    this.status = format!(
                        "Created {} {}",
                        if is_dir { "folder" } else { "file" },
                        display
                    );
                    if !is_dir {
                        this.open_remote_path_uri(new_loc, false, window, cx);
                    }
                }
                Err(error) => {
                    this.status = format!("Create failed: {error}");
                }
            }
            cx.notify();
        });
    })
    .detach();
}

fn remote_unique_destination(
    connection: &Connection,
    loc: &RemoteLoc,
) -> Result<RemoteLoc, String> {
    let parent = loc.parent().ok_or_else(|| "Cannot duplicate the root folder".to_string())?;
    let entries: HashSet<String> = connection
        .read_dir(&parent.path)
        .map_err(|err| err.to_string())?
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    let name = file_name_remote_path(&loc.path);
    let is_dir = connection
        .stat(&loc.path, false)
        .map(|meta| meta.is_dir())
        .unwrap_or(false);
    let candidate = |index: u32| -> String {
        let suffix = if index <= 1 {
            " copy".to_string()
        } else {
            format!(" copy {index}")
        };
        if is_dir {
            return format!("{name}{suffix}");
        }
        match (Path::new(&name).file_stem(), Path::new(&name).extension()) {
            (Some(stem), Some(ext)) => {
                format!("{}{suffix}.{}", stem.to_string_lossy(), ext.to_string_lossy())
            }
            _ => format!("{name}{suffix}"),
        }
    };
    for index in 1..10_000u32 {
        let candidate = candidate(index);
        if !entries.contains(&candidate) {
            return Ok(parent.join(&candidate));
        }
    }
    Err("Could not find a free name for the copy".into())
}

fn paste_destination_remote(
    connection: &Connection,
    dir: &RemoteLoc,
    from: &RemoteLoc,
) -> Result<RemoteLoc, String> {
    let name = file_name_remote_path(&from.path);
    let exists = |candidate: &str| -> Result<bool, String> {
        let path = dir.join(candidate).path;
        match connection.stat(&path, false) {
            Ok(_) => Ok(true),
            Err(err) if err.is_not_found() => Ok(false),
            Err(err) => Err(err.to_string()),
        }
    };
    if !exists(&name)? {
        return Ok(dir.join(&name));
    }
    let is_dir = connection
        .stat(&from.path, false)
        .map(|meta| meta.is_dir())
        .unwrap_or(false);
    for index in 1..10_000u32 {
        let suffix = if index <= 1 {
            " copy".to_string()
        } else {
            format!(" copy {index}")
        };
        let candidate = if is_dir {
            format!("{name}{suffix}")
        } else {
            match (Path::new(&name).file_stem(), Path::new(&name).extension()) {
                (Some(stem), Some(ext)) => {
                    format!("{}{suffix}.{}", stem.to_string_lossy(), ext.to_string_lossy())
                }
                _ => format!("{name}{suffix}"),
            }
        };
        if !exists(&candidate)? {
            return Ok(dir.join(&candidate));
        }
    }
    Err("Could not find a free name for the pasted item".into())
}

pub fn duplicate_remote_paths(this: &mut ZPad, paths: Vec<PathBuf>, cx: &mut Context<ZPad>) {
    let paths = remote_top_level(paths);
    let mut jobs: Vec<(RemoteLoc, Option<Arc<Connection>>)> = Vec::new();
    for path in &paths {
        match parse_remote(path) {
            Ok(loc) => jobs.push((loc.clone(), this.remote_conn(&loc.target))),
            Err(_) => {}
        }
    }
    if jobs.is_empty() {
        return;
    }
    let rx = tasks::submit_with(
        tasks::TaskLane::Blocking,
        tasks::TaskOptions::new(tasks::Priority::Normal).label("remote-duplicate"),
        move || -> (usize, usize, Vec<PathBuf>) {
            let mut duplicated = 0usize;
            let mut failed = 0usize;
            let mut affected = Vec::new();
            for (loc, connection) in jobs {
                let Some(connection) = connection else {
                    failed += 1;
                    continue;
                };
                let result = remote_unique_destination(&connection, &loc).and_then(|dest| {
                    connection
                        .copy(&loc.path, &dest.path)
                        .map(|_| dest)
                        .map_err(|err| err.to_string())
                });
                match result {
                    Ok(dest) => {
                        duplicated += 1;
                        fold_affected(&mut affected, &loc);
                        let _ = dest;
                    }
                    Err(_) => failed += 1,
                }
            }
            (duplicated, failed, affected)
        },
    );
    cx.spawn(async move |this, cx| {
        let Some((duplicated, failed, affected)) = rx.recv().await else {
            return;
        };
        let _ = this.update(cx, |this, cx| {
            this.refresh_tree_dirs(affected, cx);
            this.status = if failed == 0 {
                format!(
                    "Duplicated {duplicated} item{}",
                    if duplicated == 1 { "" } else { "s" }
                )
            } else {
                format!("Duplicated {duplicated}, {failed} failed")
            };
            cx.notify();
        });
    })
    .detach();
}

struct RemotePasteResult {
    completed: usize,
    failed: usize,
    remaining: Vec<PathBuf>,
    affected: Vec<PathBuf>,
    rebased: Vec<(PathBuf, PathBuf)>,
}

pub fn paste_remote_clipboard(this: &mut ZPad, dir: PathBuf, cx: &mut Context<ZPad>) {
    let loc = match parse_remote(&dir) {
        Ok(loc) => loc,
        Err(err) => {
            this.status = err;
            cx.notify();
            return;
        }
    };
    let Some(clip) = this.file_clipboard.clone() else {
        this.status = "The file clipboard is empty".into();
        cx.notify();
        return;
    };
    let Some(connection) = this.remote_conn(&loc.target) else {
        this.status = format!("Not connected to {}", loc.target);
        cx.notify();
        return;
    };
    let paths = remote_top_level(clip.paths.clone());
    let cut = clip.cut;
    let target_name = loc.target.clone();
    let dir_loc = loc.clone();
    let rx = tasks::submit_with(
        tasks::TaskLane::Blocking,
        tasks::TaskOptions::new(tasks::Priority::Normal).label("remote-paste"),
        move || -> RemotePasteResult {
            let mut result = RemotePasteResult {
                completed: 0,
                failed: 0,
                remaining: Vec::new(),
                affected: vec![dir_loc.uri_path()],
                rebased: Vec::new(),
            };
            for from_uri in paths {
                let Some(from_loc) = RemoteLoc::parse_path(&from_uri) else {
                    result.failed += 1;
                    continue;
                };
                if from_loc.target != target_name {
                    result.failed += 1;
                    result.remaining.push(from_uri);
                    continue;
                }
                let name = file_name_remote_path(&from_loc.path);
                if cut && (from_loc == dir_loc || from_loc.parent().as_ref() == Some(&dir_loc)) {
                    result.remaining.push(from_uri);
                    continue;
                }
                if from_loc.parent().as_ref() == Some(&dir_loc) && !cut {
                    // 在同一目录粘贴时用复制名字，而不是覆盖原文件。
                }
                if cut {
                    let to_loc = dir_loc.join(&name);
                    if from_loc.path.starts_with(&format!("{}/", dir_loc.path)) && dir_loc == from_loc {
                        result.failed += 1;
                        result.remaining.push(from_uri);
                        continue;
                    }
                    if connection.stat(&to_loc.path, false).is_ok() {
                        result.failed += 1;
                        result.remaining.push(from_uri);
                        continue;
                    }
                    match connection.rename(&from_loc.path, &to_loc.path, false) {
                        Ok(()) => {
                            result.completed += 1;
                            fold_affected(&mut result.affected, &from_loc);
                            result.rebased.push((from_uri, to_loc.uri_path()));
                        }
                        Err(_) => {
                            result.failed += 1;
                            result.remaining.push(from_uri);
                        }
                    }
                } else {
                    let to_loc = match paste_destination_remote(&connection, &dir_loc, &from_loc) {
                        Ok(loc) => loc,
                        Err(_) => {
                            result.failed += 1;
                            continue;
                        }
                    };
                    match connection.copy(&from_loc.path, &to_loc.path) {
                        Ok(_) => result.completed += 1,
                        Err(_) => result.failed += 1,
                    }
                }
            }
            result
        },
    );
    let remaining_clip = clip.cut;
    cx.spawn(async move |this, cx| {
        let Some(result) = rx.recv().await else {
            return;
        };
        let _ = this.update(cx, |this, cx| {
            for (old, new) in &result.rebased {
                this.rebase_open_documents(old, new, cx);
            }
            if remaining_clip {
                if result.remaining.is_empty() {
                    this.file_clipboard = None;
                } else {
                    this.file_clipboard = Some(crate::FileClipboard {
                        paths: result.remaining.clone(),
                        cut: true,
                    });
                }
            }
            this.open_folders.insert(dir.clone());
            this.refresh_tree_dirs(result.affected, cx);
            this.status = if result.failed == 0 {
                format!(
                    "{} {} item{}",
                    if remaining_clip { "Moved" } else { "Pasted" },
                    result.completed,
                    if result.completed == 1 { "" } else { "s" }
                )
            } else {
                format!(
                    "{} {}, {} failed",
                    if remaining_clip { "Moved" } else { "Pasted" },
                    result.completed,
                    result.failed
                )
            };
            this.tree_selection.clear();
            this.tree_anchor = None;
            this.save_session(cx);
            cx.notify();
        });
    })
    .detach();
}

pub fn move_remote_paths(
    this: &mut ZPad,
    paths: Vec<PathBuf>,
    to_dir: PathBuf,
    cx: &mut Context<ZPad>,
) {
    let dir_loc = match parse_remote(&to_dir) {
        Ok(loc) => loc,
        Err(err) => {
            this.status = err;
            cx.notify();
            return;
        }
    };
    let paths = remote_top_level(paths);
    let Some(connection) = this.remote_conn(&dir_loc.target) else {
        this.status = format!("Not connected to {}", dir_loc.target);
        cx.notify();
        return;
    };
    let target_name = dir_loc.target.clone();
    let rx = tasks::submit_with(
        tasks::TaskLane::Blocking,
        tasks::TaskOptions::new(tasks::Priority::Normal).label("remote-move"),
        move || -> RemotePasteResult {
            let mut result = RemotePasteResult {
                completed: 0,
                failed: 0,
                remaining: Vec::new(),
                affected: vec![dir_loc.uri_path()],
                rebased: Vec::new(),
            };
            for from_uri in paths {
                let Some(from_loc) = RemoteLoc::parse_path(&from_uri) else {
                    result.failed += 1;
                    continue;
                };
                if from_loc.target != target_name {
                    result.failed += 1;
                    continue;
                }
                let name = file_name_remote_path(&from_loc.path);
                if from_loc == dir_loc || from_loc.parent().as_ref() == Some(&dir_loc) {
                    continue;
                }
                if dir_loc.path.starts_with(&format!("{}/", from_loc.path)) {
                    result.failed += 1;
                    continue;
                }
                let to_loc = dir_loc.join(&name);
                if connection.stat(&to_loc.path, false).is_ok() {
                    result.failed += 1;
                    continue;
                }
                match connection.rename(&from_loc.path, &to_loc.path, false) {
                    Ok(()) => {
                        result.completed += 1;
                        fold_affected(&mut result.affected, &from_loc);
                        result.rebased.push((from_uri, to_loc.uri_path()));
                    }
                    Err(_) => result.failed += 1,
                }
            }
            result
        },
    );
    cx.spawn(async move |this, cx| {
        let Some(result) = rx.recv().await else {
            return;
        };
        let _ = this.update(cx, |this, cx| {
            for (old, new) in &result.rebased {
                this.rebase_open_documents(old, new, cx);
            }
            this.open_folders.insert(to_dir.clone());
            this.refresh_tree_dirs(result.affected, cx);
            this.tree_selection.clear();
            this.tree_anchor = None;
            this.status = if result.failed == 0 {
                format!(
                    "Moved {} item{}",
                    result.completed,
                    if result.completed == 1 { "" } else { "s" }
                )
            } else {
                format!("Moved {}, {} failed", result.completed, result.failed)
            };
            this.save_session(cx);
            cx.notify();
        });
    })
    .detach();
}

pub fn rename_remote_path(this: &mut ZPad, from: PathBuf, to: PathBuf, cx: &mut Context<ZPad>) {
    let from_loc = match parse_remote(&from) {
        Ok(loc) => loc,
        Err(err) => {
            this.status = err;
            cx.notify();
            return;
        }
    };
    let to_loc = match parse_remote(&to) {
        Ok(loc) => loc,
        Err(err) => {
            this.status = err;
            cx.notify();
            return;
        }
    };
    if from_loc == to_loc {
        return;
    }
    let Some(connection) = this.remote_conn(&from_loc.target) else {
        this.status = format!("Not connected to {}", from_loc.target);
        cx.notify();
        return;
    };
    let from_path = from_loc.path.clone();
    let to_path = to_loc.path.clone();
    let rx = tasks::submit_with(
        tasks::TaskLane::Blocking,
        tasks::TaskOptions::new(tasks::Priority::Normal).label("remote-rename"),
        move || -> Result<(), String> {
            connection
                .rename(&from_path, &to_path, false)
                .map_err(|err| err.to_string())
        },
    );
    cx.spawn(async move |this, cx| {
        let Some(result) = rx.recv().await else {
            return;
        };
        let _ = this.update(cx, |this, cx| {
            match result {
                Ok(()) => {
                    this.rebase_open_documents(&from, &to, cx);
                    let mut affected = Vec::new();
                    fold_affected(&mut affected, &from_loc);
                    fold_affected(&mut affected, &to_loc);
                    this.tree_selection.clear();
                    this.tree_selection.insert(to.clone());
                    this.tree_anchor = Some(to.clone());
                    this.status = "Renamed".into();
                    this.refresh_tree_dirs(affected, cx);
                    this.save_session(cx);
                }
                Err(error) => {
                    this.status = format!("Rename failed: {error}");
                }
            }
            cx.notify();
        });
    })
    .detach();
}

pub fn request_delete_remote_paths(this: &mut ZPad, paths: Vec<PathBuf>, cx: &mut Context<ZPad>) {
    if paths.is_empty() {
        return;
    }
    let message = if paths.len() == 1 {
        let shown = RemoteLoc::parse_path(&paths[0])
            .map(|loc| loc.display())
            .unwrap_or_else(|| paths[0].display().to_string());
        format!(
            "{shown}\n\nThis item will be permanently deleted on the remote host."
        )
    } else {
        format!(
            "{} selected items\n\nThey will be permanently deleted on the remote host.",
            paths.len()
        )
    };
    this.context_menu = None;
    this.tab_context = None;
    this.show_decision(
        DialogKind::RemoteDelete { paths },
        "Delete on remote host?",
        message,
        vec!["Delete", "Cancel"],
        cx,
    );
}

pub fn perform_remote_delete(this: &mut ZPad, paths: Vec<PathBuf>, cx: &mut Context<ZPad>) {
    let mut jobs = Vec::new();
    for path in &paths {
        let Ok(loc) = parse_remote(path) else {
            continue;
        };
        jobs.push((loc.clone(), this.remote_conn(&loc.target)));
    }
    if jobs.is_empty() {
        return;
    }
    let rx = tasks::submit_with(
        tasks::TaskLane::Blocking,
        tasks::TaskOptions::new(tasks::Priority::Normal).label("remote-delete"),
        move || -> (Vec<PathBuf>, usize) {
            let mut deleted = Vec::new();
            let mut failed = 0usize;
            for (loc, connection) in jobs {
                let Some(connection) = connection else {
                    failed += 1;
                    continue;
                };
                match connection.remove_all(&loc.path) {
                    Ok(()) => deleted.push(loc.uri_path()),
                    Err(_) => failed += 1,
                }
            }
            (deleted, failed)
        },
    );
    cx.spawn(async move |this, cx| {
        let Some((deleted, failed)) = rx.recv().await else {
            return;
        };
        let mut affected = Vec::new();
        let _ = this.update(cx, |this, cx| {
            for path in &deleted {
                if let Ok(loc) = parse_remote(path) {
                    fold_affected(&mut affected, &loc);
                }
                this.close_tabs_within(path, cx);
            }
            this.refresh_tree_dirs(affected, cx);
            this.tree_selection.clear();
            this.tree_anchor = None;
            this.status = if failed == 0 {
                format!(
                    "Deleted {} item{} on the remote host",
                    deleted.len(),
                    if deleted.len() == 1 { "" } else { "s" }
                )
            } else {
                format!("Deleted {}, {failed} failed", deleted.len())
            };
            this.save_session(cx);
            cx.notify();
        });
    })
    .detach();
}

// ---- 远程工作区搜索 ----

fn split_filter_patterns(include: &str, exclude: &str) -> (Vec<String>, Vec<String>) {
    let split = |value: &str| -> Vec<String> {
        value
            .split(|ch: char| ch.is_whitespace() || ch == ',' || ch == ';')
            .map(str::trim)
            .filter(|pattern| !pattern.is_empty())
            .map(str::to_string)
            .collect()
    };
    (split(include), split(exclude))
}

struct RemoteSearchSink {
    tx: async_channel::Sender<SearchBatch>,
    target: String,
    pending_path: Option<String>,
    pending_hits: Vec<SearchHit>,
    rows: Vec<SearchRow>,
    last_flush: std::time::Instant,
}

impl RemoteSearchSink {
    fn new(tx: async_channel::Sender<SearchBatch>, target: String) -> Self {
        Self {
            tx,
            target,
            pending_path: None,
            pending_hits: Vec::new(),
            rows: Vec::new(),
            last_flush: std::time::Instant::now(),
        }
    }

    fn push_hit(&mut self, hit: SearchHit) {
        if self.pending_path.as_deref() != Some(hit.path.as_str()) {
            self.flush_file();
            self.pending_path = Some(hit.path.clone());
        }
        self.pending_hits.push(hit);
        if self.rows.len() >= 100 {
            self.flush_rows(false, false, false, None);
        }
    }

    fn flush_file(&mut self) {
        let Some(path) = self.pending_path.take() else {
            return;
        };
        let hits = std::mem::take(&mut self.pending_hits);
        if hits.is_empty() {
            return;
        }
        let uri = RemoteLoc::new(self.target.clone(), path).uri_path();
        let target = SearchTarget::Path(uri);
        self.rows.push(SearchRow::header(target.clone(), hits.len()));
        for hit in hits {
            self.rows.push(SearchRow::hit(
                target.clone(),
                search::Hit {
                    start: hit.start,
                    end: hit.end,
                    line: hit.line as usize,
                    column: hit.column as usize,
                },
                hit.preview,
            ));
        }
    }

    fn flush_rows(
        &mut self,
        done: bool,
        cancelled: bool,
        truncated: bool,
        error: Option<String>,
    ) {
        if self.rows.is_empty()
            && !done
            && !cancelled
            && error.is_none()
            && self.last_flush.elapsed() < std::time::Duration::from_millis(16)
        {
            return;
        }
        let rows = std::mem::take(&mut self.rows);
        self.last_flush = std::time::Instant::now();
        let _ = self.tx.send_blocking(SearchBatch {
            rows,
            versions: Vec::new(),
            scanned_files: 0,
            skipped: 0,
            truncated,
            done,
            cancelled,
            error,
        });
    }

    fn finish(mut self, outcome: zpad_remote::SearchOutcome) {
        self.flush_file();
        let rows = std::mem::take(&mut self.rows);
        let _ = self.tx.send_blocking(SearchBatch {
            rows,
            versions: Vec::new(),
            scanned_files: outcome.scanned as usize,
            skipped: outcome.skipped as usize,
            truncated: outcome.truncated,
            done: true,
            cancelled: false,
            error: None,
        });
    }

    fn finish_cancelled(mut self) {
        self.pending_path = None;
        self.pending_hits.clear();
        self.rows.clear();
        let _ = self.tx.send_blocking(SearchBatch {
            rows: Vec::new(),
            versions: Vec::new(),
            scanned_files: 0,
            skipped: 0,
            truncated: false,
            done: true,
            cancelled: true,
            error: None,
        });
    }

    fn finish_error(self, error: String) {
        let _ = self.tx.send_blocking(SearchBatch {
            rows: Vec::new(),
            versions: Vec::new(),
            scanned_files: 0,
            skipped: 0,
            truncated: false,
            done: false,
            cancelled: false,
            error: Some(error),
        });
    }
}

/// 真正的远程搜索启动：在阻塞线程上运行服务端搜索，结果经 `SearchBatch` 流回。
#[allow(clippy::too_many_arguments)]
pub fn start_remote_search(
    _this: &mut ZPad,
    connection: Option<Arc<Connection>>,
    loc: RemoteLoc,
    query: String,
    options: search::SearchOptions,
    cancel: Arc<AtomicBool>,
    show_hidden: bool,
    include_filter: String,
    exclude_filter: String,
    generation: u64,
    cx: &mut Context<ZPad>,
) {
    let (include, exclude) = split_filter_patterns(&include_filter, &exclude_filter);
    let request = SearchRequest {
        root: loc.path.clone(),
        query,
        case_sensitive: options.case_sensitive,
        whole_word: options.whole_word,
        regex: options.regex,
        show_hidden,
        include,
        exclude,
        max_total: 2000,
        max_per_file: 200,
        max_file_bytes: 16 << 20,
    };
    let (tx, rx) = async_channel::bounded::<SearchBatch>(64);
    let target = loc.target.clone();
    let worker_cancel = cancel.clone();
    tasks::spawn_with(
        tasks::TaskLane::Blocking,
        tasks::TaskOptions::new(tasks::Priority::Normal)
            .key("search-stream")
            .label("remote-search"),
        move || {
            let Some(connection) = connection else {
                let _ = tx.send_blocking(SearchBatch {
                    rows: Vec::new(),
                    versions: Vec::new(),
                    scanned_files: 0,
                    skipped: 0,
                    truncated: false,
                    done: false,
                    cancelled: false,
                    error: Some(format!("Not connected to {}", loc.target)),
                });
                return;
            };
            let mut sink = RemoteSearchSink::new(tx, target);
            let outcome = {
                let sink_ref = &mut sink;
                connection.search(&request, Some(&worker_cancel), move |hit| {
                    sink_ref.push_hit(hit);
                })
            };
            match outcome {
                Ok(outcome) => sink.finish(outcome),
                Err(err) if err.is_cancelled() => sink.finish_cancelled(),
                Err(err) => sink.finish_error(err.to_string()),
            }
        },
    );
    cx.spawn(async move |this, cx| {
        while let Ok(batch) = rx.recv().await {
            let _ = this.update(cx, |this, cx| this.apply_search_batch(generation, batch, cx));
        }
        let _ = this.update(cx, |this, cx| {
            if this.search_generation == generation && this.search_busy {
                this.search_busy = false;
                this.search_cancel = None;
                cx.notify();
            }
        });
    })
    .detach();
}

impl ZPad {
    pub(crate) fn open_remote_path_uri(
        &mut self,
        loc: RemoteLoc,
        transient: bool,
        window: &mut Window,
        cx: &mut Context<ZPad>,
    ) {
        open_remote_uri(self, loc, transient, window, cx);
    }
}

// ---- 远程格式化 ----

fn run_remote_formatter(
    connection: &Connection,
    request: &ExecRequest,
) -> Result<String, String> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = connection
        .exec(request, None, |source, data| match source {
            OutputSource::Stdout => stdout.extend_from_slice(data),
            OutputSource::Stderr => stderr.extend_from_slice(data),
        })
        .map_err(|err| err.to_string())?;
    match code {
        Some(0) => Ok(String::from_utf8_lossy(&stdout).into_owned()),
        Some(code) => {
            let stderr = String::from_utf8_lossy(&stderr).trim().to_string();
            Err(if stderr.is_empty() {
                format!("formatter exited with status {code}")
            } else {
                format!("formatter exited with status {code}: {stderr}")
            })
        }
        None => Err("formatter was terminated by a signal".into()),
    }
}

fn remote_formatter_argv(
    settings: &zpad_core::settings::Settings,
    language: Option<&str>,
    loc: &RemoteLoc,
) -> Result<(String, String, String, Vec<String>), formatter::Resolution> {
    let remote_path = Path::new(&loc.path);
    match formatter::resolve_remote(settings, language, remote_path) {
        formatter::Resolution::Resolved(resolved) => {
            let expanded =
                formatter::expand_args(&resolved.argv, Some(remote_path), None, Some("2021"));
            let Some((program, rest)) = expanded.split_first() else {
                return Err(formatter::Resolution::NoTool {
                    language: resolved.language,
                    message: "No formatter command configured".into(),
                    candidates: Vec::new(),
                });
            };
            Ok((
                resolved.language,
                resolved.tool_name,
                program.clone(),
                rest.to_vec(),
            ))
        }
        other => Err(other),
    }
}

pub fn format_remote_document(
    this: &mut ZPad,
    selection_only: bool,
    cx: &mut Context<ZPad>,
) {
    if !this.settings.format_enabled {
        this.status = "Formatting is disabled in Settings".into();
        cx.notify();
        return;
    }
    if this.format_busy {
        this.status = "Formatting is already in progress".into();
        cx.notify();
        return;
    }
    let Some(doc_index) = this.active_tab().map(|tab| tab.doc) else {
        this.status = "Open a file first".into();
        cx.notify();
        return;
    };
    if this.docs[doc_index].read_only
        || this.docs[doc_index].is_hex()
        || this.docs[doc_index].is_qem()
        || this.docs[doc_index].is_large()
    {
        this.status = "Formatting needs an editable text document".into();
        cx.notify();
        return;
    }
    let Some(loc) = this.docs[doc_index].remote.clone() else {
        return;
    };
    let Some(connection) = this.remote_conn(&loc.target) else {
        this.status = format!("Not connected to {}", loc.target);
        cx.notify();
        return;
    };
    let Some(model) = this.docs[doc_index].model().cloned() else {
        return;
    };
    let path = this.docs[doc_index].path.clone();
    let language = crate::document_language_id(cx, Some(&model), path.as_deref());
    let (_language, tool_name, program, rest) =
        match remote_formatter_argv(&this.settings, language.as_deref(), &loc) {
            Ok(command) => command,
            Err(other) => {
                this.status = other.message();
                cx.notify();
                return;
            }
        };
    let version = model.read(cx).version();
    let doc_id = this.docs[doc_index].id;
    let (range, input_text) = if selection_only {
        let Some(editor) = this
            .active_tab()
            .or_else(|| this.tabs.iter().find(|tab| tab.doc == doc_index))
            .and_then(|tab| tab.editor.as_ref())
        else {
            this.status = "This tab has no text editor".into();
            cx.notify();
            return;
        };
        let selections: Vec<Selection> = editor
            .read(cx)
            .selections()
            .into_iter()
            .filter(|selection| !selection.is_empty())
            .collect();
        if selections.len() != 1 {
            this.status = "Select one piece of text to format".into();
            cx.notify();
            return;
        }
        let selection = selections[0];
        let model = model.read(cx);
        let rope = model.buffer().rope();
        let start = rope.point_utf16_to_offset(selection.start());
        let end = rope.point_utf16_to_offset(selection.end());
        let (start, end) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        (start..end, rope.text_for_range(start..end))
    } else {
        let model = model.read(cx);
        let rope = model.buffer().rope();
        (0..rope.len(), rope.text_for_range(0..rope.len()))
    };
    if input_text.trim().is_empty() {
        this.status = "There is no text to format".into();
        cx.notify();
        return;
    }
    let parent = loc
        .parent()
        .map(|parent| parent.path)
        .unwrap_or_else(|| "/".into());
    let request = ExecRequest {
        program,
        args: rest,
        cwd: parent,
        env: Vec::new(),
        stdin: input_text.clone().into_bytes(),
    };
    this.format_busy = true;
    this.status = format!("Formatting with {tool_name} on {}…", loc.target);
    cx.notify();
    cx.spawn(async move |this, cx| {
        let result = tasks::run(tasks::TaskLane::Blocking, move || {
            run_remote_formatter(&connection, &request)
        })
        .await;
        let _ = this.update(cx, |this, cx| {
            this.format_busy = false;
            let Some(index) = this.doc_index_by_id(doc_id) else {
                cx.notify();
                return;
            };
            let Some(model) = this.docs[index].model().cloned() else {
                cx.notify();
                return;
            };
            if model.read(cx).version() != version {
                this.status = "The document changed while formatting".into();
                cx.notify();
                return;
            }
            match result {
                Ok(formatted) => {
                    let formatted = history::normalize_lf(&formatted);
                    let current = {
                        let model = model.read(cx);
                        let rope = model.buffer().rope();
                        rope.text_for_range(range.clone())
                    };
                    if formatted == current {
                        this.status = format!("Already formatted ({tool_name})");
                    } else {
                        match model.update(cx, |model, cx| {
                            model.edit(vec![(range.clone(), formatted)], cx)
                        }) {
                            Ok(_) => {
                                this.status = if selection_only {
                                    format!("Formatted selection with {tool_name}")
                                } else {
                                    format!("Formatted document with {tool_name}")
                                };
                            }
                            Err(err) => {
                                this.status = format!("Format apply failed: {err}");
                            }
                        }
                    }
                }
                Err(err) => {
                    this.status = format!("Format failed ({tool_name}): {err}");
                }
            }
            cx.notify();
        });
    })
    .detach();
}

/// 单元测试辅助：直接测试远程字节解码逻辑。
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_remote_text_and_rejects_binary() {
        let meta = Metadata {
            kind: zpad_remote::EntryKind::File,
            size: 0,
            mtime_ns: 0,
            mode: 0o644,
            readonly: false,
        };
        let decoded = decode_remote_bytes("héllo\nworld\n".as_bytes().to_vec(), &meta).unwrap();
        assert_eq!(decoded.text, "héllo\nworld\n");
        assert_eq!(decoded.line_count, 2);
        assert!(decode_remote_bytes(vec![0, 1, 2, 3], &meta).is_err());
    }
}
