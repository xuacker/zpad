//! Background persistence for settings, session, drafts and auto-save.
//!
//! The UI thread only stages a change and hands a cheap snapshot to this
//! worker. Serialization, atomic writes and `fsync` happen on the
//! `zpad-persist` thread, so typing, scrolling and opening documents never
//! wait for the disk.
//!
//! Draft text is passed as a `BufferSnapshot`: cloning it is cheap (the rope
//! shares its nodes) and the full `String` is built on the worker thread.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc::SyncSender;
use std::thread::JoinHandle;
use std::time::SystemTime;

use gpui_monaco::text::{BufferSnapshot, LineEnding};

use zpad_core::encoding::{self, Encoding};
use zpad_core::{
    draft, encoding as text_encoding, file, history, session, settings::Settings, snippets,
};

/// Result of one manual save.
pub enum SaveOutcome {
    Saved {
        written: u64,
        line_count: usize,
        substituted: usize,
        history_note: Option<String>,
    },
    /// The text contains characters the target encoding cannot represent.
    Unencodable {
        count: usize,
        sample: String,
    },
    Failed(String),
}

/// Result of one auto-save, handed back to the UI so it can update the
/// document's size, mtime and clean state.
pub enum AutosaveOutcome {
    Written {
        written: u64,
        modified: SystemTime,
        line_count: usize,
        history_note: Option<String>,
    },
    /// The file changed between the UI's check and the worker's write; the
    /// worker refuses to overwrite it.
    Conflict,
    Failed(String),
}

/// Optional local-history capture for a save. The worker records the bytes
/// currently on disk before writing their replacement.
#[derive(Clone, Debug)]
pub struct HistoryWrite {
    pub limits: history::Limits,
    pub source: &'static str,
}

enum Job {
    EnsureSettingsDefaults(Box<Settings>),
    Settings(Box<Settings>),
    Session(Box<session::Session>),
    DraftText {
        id: String,
        entries: Vec<draft::Entry>,
        snapshot: BufferSnapshot,
    },
    DraftBytes {
        id: String,
        entries: Vec<draft::Entry>,
        bytes: Arc<Vec<u8>>,
    },
    DraftRemove {
        id: String,
        entries: Vec<draft::Entry>,
    },
    DraftPurge {
        ids: Vec<String>,
        entries: Vec<draft::Entry>,
    },
    Autosave {
        path: PathBuf,
        encoding: Encoding,
        snapshot: BufferSnapshot,
        expected_size: u64,
        expected_modified: SystemTime,
        reply: async_channel::Sender<AutosaveOutcome>,
        history: Option<HistoryWrite>,
    },
    Save {
        path: PathBuf,
        encoding: Encoding,
        snapshot: BufferSnapshot,
        substitute: bool,
        reply: async_channel::Sender<SaveOutcome>,
        history: Option<HistoryWrite>,
    },
    /// Snippet-store snapshots are cloned on the UI thread and serialized,
    /// fsynced and written here. The reply is optional so the startup
    /// starter-snippet write does not need a status callback.
    Snippets {
        store: snippets::Store,
        reply: Option<async_channel::Sender<Result<(), String>>>,
    },
    /// Barrier used by `flush`: the worker acknowledges after every earlier
    /// job has reached the disk.
    Flush(SyncSender<()>),
}

/// Handle to the persistence worker. Cloning the `Arc` is how the app and
/// `main` share it; `shutdown` (also run from `Drop`) flushes and joins.
pub struct Persist {
    tx: async_channel::Sender<Job>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl Persist {
    pub fn spawn(data_dir: PathBuf) -> Self {
        let (tx, rx) = async_channel::unbounded();
        let drafts = data_dir.join("drafts");
        let handle = std::thread::Builder::new()
            .name("zpad-persist".into())
            .spawn(move || worker(rx, data_dir, drafts))
            .expect("spawn persistence thread");
        Self {
            tx,
            handle: Mutex::new(Some(handle)),
        }
    }

    fn send(&self, job: Job) {
        if let Err(err) = self.tx.try_send(job) {
            tracing::warn!(%err, "persistence queue closed");
        }
    }

    pub fn ensure_settings_defaults(&self, settings: &Settings) {
        self.send(Job::EnsureSettingsDefaults(Box::new(settings.clone())));
    }

    pub fn settings(&self, settings: &Settings) {
        self.send(Job::Settings(Box::new(settings.clone())));
    }

    pub fn session(&self, session: &session::Session) {
        self.send(Job::Session(Box::new(session.clone())));
    }

    pub fn draft_text(&self, id: &str, entries: Vec<draft::Entry>, snapshot: BufferSnapshot) {
        self.send(Job::DraftText {
            id: id.to_string(),
            entries,
            snapshot,
        });
    }

    pub fn draft_bytes(&self, id: &str, entries: Vec<draft::Entry>, bytes: Arc<Vec<u8>>) {
        self.send(Job::DraftBytes {
            id: id.to_string(),
            entries,
            bytes,
        });
    }

    pub fn draft_remove(&self, id: &str, entries: Vec<draft::Entry>) {
        self.send(Job::DraftRemove {
            id: id.to_string(),
            entries,
        });
    }

    pub fn draft_purge(&self, ids: Vec<String>, entries: Vec<draft::Entry>) {
        self.send(Job::DraftPurge { ids, entries });
    }

    /// Stages a snippet-store snapshot. The UI thread only clones the small
    /// in-memory store; serialization and the atomic fsync happen here.
    pub fn snippets(&self, store: snippets::Store) -> async_channel::Receiver<Result<(), String>> {
        let (tx, rx) = async_channel::bounded(1);
        self.send(Job::Snippets {
            store,
            reply: Some(tx),
        });
        rx
    }

    /// Fire-and-forget form for the startup starter-snippet write.
    pub fn snippets_quiet(&self, store: snippets::Store) {
        self.send(Job::Snippets { store, reply: None });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn autosave(
        &self,
        path: PathBuf,
        encoding: Encoding,
        snapshot: BufferSnapshot,
        expected_size: u64,
        expected_modified: SystemTime,
        reply: async_channel::Sender<AutosaveOutcome>,
        history: Option<HistoryWrite>,
    ) {
        self.send(Job::Autosave {
            path,
            encoding,
            snapshot,
            expected_size,
            expected_modified,
            reply,
            history,
        });
    }

    /// Encodes and writes one document on the worker. The receiver decides
    /// what to do when the target encoding cannot represent some characters.
    #[allow(clippy::too_many_arguments)]
    pub fn save(
        &self,
        path: PathBuf,
        encoding: Encoding,
        snapshot: BufferSnapshot,
        substitute: bool,
        reply: async_channel::Sender<SaveOutcome>,
        history: Option<HistoryWrite>,
    ) {
        self.send(Job::Save {
            path,
            encoding,
            snapshot,
            substitute,
            reply,
            history,
        });
    }

    /// Waits until every job queued before this call has been written.
    pub fn flush(&self) {
        let (tx, rx) = std::sync::mpsc::sync_channel(0);
        if self.tx.send_blocking(Job::Flush(tx)).is_ok() {
            // Bounded so a worker that panicked cannot hang app shutdown.
            let _ = rx.recv_timeout(std::time::Duration::from_secs(5));
        }
    }

    /// Flushes, stops the worker and joins it. Also runs on `Drop`, so a
    /// normal app teardown still persists the last changes.
    pub fn shutdown(&self) {
        self.flush();
        self.tx.close();
        let handle = self.handle.lock().ok().and_then(|mut slot| slot.take());
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

impl Drop for Persist {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn record_history_before_write(
    data_dir: &Path,
    path: &Path,
    doc_encoding: Encoding,
    new_text: &str,
    history: Option<&HistoryWrite>,
) -> Option<String> {
    let write = history?;
    let history_dir = history::dir(data_dir);
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(_) => return None,
    };
    if meta.len() > write.limits.max_file_bytes {
        let note = history::RecordOutcome::SkippedLarge {
            size: meta.len(),
            limit: write.limits.max_file_bytes,
        }
        .note();
        // Register the skip in the index? No snapshot is stored, but the
        // caller still receives the note for the status bar.
        return note;
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(%err, path = %path.display(), "read old version for history");
            return None;
        }
    };
    // A manual save of an unchanged document must not create a duplicate
    // snapshot equal to the version being written.
    if let Ok(new_bytes) = text_encoding::encode(new_text, doc_encoding)
        && new_bytes == bytes
    {
        return None;
    }
    let old_encoding = text_encoding::detect(&bytes).unwrap_or(doc_encoding);
    match history::record(
        &history_dir,
        path,
        &bytes,
        old_encoding.id(),
        write.source,
        write.limits,
        history::now_unix(),
        None,
    ) {
        Ok(outcome) => {
            let note = outcome.note();
            if let Some(note) = &note {
                tracing::info!(path = %path.display(), %note, "local history");
            }
            note
        }
        Err(err) => {
            tracing::warn!(%err, path = %path.display(), "record local history");
            None
        }
    }
}

/// Serializes a snapshot with the buffer's own line ending. `BufferSnapshot`
/// derefs to the rope (always LF), so calling `to_string()` directly would
/// silently drop CRLF/CR line endings on save.
fn snapshot_text(snapshot: &BufferSnapshot) -> String {
    match snapshot.line_ending() {
        LineEnding::Lf => snapshot.rope().to_string(),
        ending => {
            let separator = match ending {
                LineEnding::Crlf => "\r\n",
                LineEnding::Cr => "\r",
                LineEnding::Lf => unreachable!(),
            };
            let mut out = String::new();
            for chunk in snapshot.rope().chunks() {
                let mut parts = chunk.split('\n');
                if let Some(first) = parts.next() {
                    out.push_str(first);
                }
                for part in parts {
                    out.push_str(separator);
                    out.push_str(part);
                }
            }
            out
        }
    }
}

fn worker(rx: async_channel::Receiver<Job>, data_dir: PathBuf, drafts: PathBuf) {
    while let Ok(job) = rx.recv_blocking() {
        match job {
            Job::EnsureSettingsDefaults(settings) => {
                if let Err(err) = zpad_core::settings::ensure(&data_dir, &settings) {
                    tracing::warn!(%err, "persist default settings");
                }
            }
            Job::Settings(settings) => {
                if let Err(err) = zpad_core::settings::save(&data_dir, &settings) {
                    tracing::warn!(%err, "persist settings");
                }
            }
            Job::Session(session) => {
                if let Err(err) = session::save(&data_dir, &session) {
                    tracing::warn!(%err, "persist session");
                }
            }
            Job::Snippets { mut store, reply } => {
                let started = std::time::Instant::now();
                let result = store.save().map_err(|err| err.to_string());
                crate::perf_log::log_sync_io(
                    "snippet.save.persist",
                    started.elapsed(),
                    result.as_ref().err().cloned().unwrap_or_default(),
                );
                if let Err(err) = &result {
                    tracing::warn!(%err, "persist snippets");
                }
                if let Some(reply) = reply {
                    let _ = reply.send_blocking(result);
                }
            }
            Job::DraftText {
                id,
                entries,
                snapshot,
            } => {
                let text = snapshot.to_string();
                if let Err(err) = draft::write_body(&drafts, &id, text.as_bytes()) {
                    tracing::warn!(%err, "write draft");
                } else if let Err(err) = draft::write_index(&drafts, &entries) {
                    tracing::warn!(%err, "write draft index");
                }
            }
            Job::DraftBytes { id, entries, bytes } => {
                if let Err(err) = draft::write_body(&drafts, &id, &bytes) {
                    tracing::warn!(%err, "write hex draft");
                } else if let Err(err) = draft::write_index(&drafts, &entries) {
                    tracing::warn!(%err, "write draft index");
                }
            }
            Job::DraftRemove { id, entries } => {
                draft::remove_body(&drafts, &id);
                if let Err(err) = draft::write_index(&drafts, &entries) {
                    tracing::warn!(%err, "write draft index");
                }
            }
            Job::DraftPurge { ids, entries } => {
                for id in &ids {
                    draft::remove_body(&drafts, id);
                }
                if let Err(err) = draft::write_index(&drafts, &entries) {
                    tracing::warn!(%err, "write draft index");
                }
            }
            Job::Autosave {
                path,
                encoding,
                snapshot,
                expected_size,
                expected_modified,
                reply,
                history,
            } => {
                // Re-check the metadata on the writer thread: the UI check
                // happened before this job was queued, and an external write
                // in between must not be overwritten.
                let outcome = match std::fs::metadata(&path) {
                    Ok(meta)
                        if meta.len() == expected_size
                            && meta.modified().unwrap_or(SystemTime::UNIX_EPOCH)
                                == expected_modified =>
                    {
                        let text = snapshot_text(&snapshot);
                        let history_note = record_history_before_write(
                            &data_dir,
                            &path,
                            encoding,
                            &text,
                            history.as_ref(),
                        );
                        match file::save(&path, &text, encoding) {
                            Ok(written) => {
                                let modified = std::fs::metadata(&path)
                                    .and_then(|meta| meta.modified())
                                    .unwrap_or(SystemTime::UNIX_EPOCH);
                                AutosaveOutcome::Written {
                                    written,
                                    modified,
                                    line_count: file::line_count(&text),
                                    history_note,
                                }
                            }
                            Err(err) => AutosaveOutcome::Failed(err.to_string()),
                        }
                    }
                    Ok(_) => AutosaveOutcome::Conflict,
                    Err(err) => AutosaveOutcome::Failed(err.to_string()),
                };
                let _ = reply.send_blocking(outcome);
            }
            Job::Save {
                path,
                encoding,
                snapshot,
                substitute,
                reply,
                history,
            } => {
                let text = snapshot_text(&snapshot);
                let (unencodable, sample) = encoding::unencodable_chars(&text, encoding);
                let outcome = if unencodable > 0 && !substitute {
                    SaveOutcome::Unencodable {
                        count: unencodable,
                        sample: sample
                            .iter()
                            .map(|ch| format!("U+{:04X} {ch}", *ch as u32))
                            .collect::<Vec<_>>()
                            .join("  "),
                    }
                } else {
                    let (text, substituted) = if unencodable > 0 {
                        (
                            text.chars()
                                .map(|ch| {
                                    if encoding.can_encode_char(ch) {
                                        ch
                                    } else {
                                        '?'
                                    }
                                })
                                .collect::<String>(),
                            unencodable,
                        )
                    } else {
                        (text, 0)
                    };
                    let readonly = std::fs::metadata(&path)
                        .map(|meta| meta.permissions().readonly())
                        .unwrap_or(false);
                    if readonly {
                        SaveOutcome::Failed("The file is read-only on disk".into())
                    } else {
                        let history_note = record_history_before_write(
                            &data_dir,
                            &path,
                            encoding,
                            &text,
                            history.as_ref(),
                        );
                        match file::save(&path, &text, encoding) {
                            Ok(written) => SaveOutcome::Saved {
                                written,
                                line_count: file::line_count(&text),
                                substituted,
                                history_note,
                            },
                            Err(err) => SaveOutcome::Failed(err.to_string()),
                        }
                    }
                };
                let _ = reply.send_blocking(outcome);
            }
            Job::Flush(ack) => {
                let _ = ack.send(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snippets_job_writes_snippets_file_on_worker() {
        let dir = tempfile::tempdir().unwrap();
        let persist = Persist::spawn(dir.path().to_path_buf());
        let mut store = snippets::Store::empty(dir.path());
        *store.groups_mut() = snippets::default_store().groups;
        let rx = persist.snippets(store);
        let result = rx.recv_blocking().unwrap();
        assert!(result.is_ok(), "{result:?}");
        let reloaded = snippets::Store::open(dir.path()).unwrap();
        assert!(!reloaded.groups().is_empty());
        persist.shutdown();
    }
}
