//! Local file history and workspace-replace transactions.
//!
//! Old file bytes are content-addressed, zstd-compressed and pruned by
//! per-file count, age and total capacity. The same blob store backs
//! workspace-replace transactions so one command can restore every file
//! changed by a bulk replace. Snapshots are deliberately captured as raw
//! bytes: previews decode them with the recorded encoding, and undo writes
//! the exact previous bytes through the atomic helper.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use similar::TextDiff;

use crate::atomic::write_atomic;
use crate::encoding;
use crate::encoding::Encoding;

pub const DIR_NAME: &str = "history";
pub const INDEX_FILE: &str = "index.json";
pub const TRANSACTIONS_FILE: &str = "transactions.json";
pub const MAX_TRANSACTIONS: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_file_bytes: u64,
    pub max_versions: usize,
    pub retention_secs: u64,
    pub max_total_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_file_bytes: 16 << 20,
            max_versions: 20,
            retention_secs: 30 * 86_400,
            max_total_bytes: 2048 << 20,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub path: String,
    pub created_at: u64,
    pub source: String,
    pub hash: String,
    pub size: u64,
    /// Compressed size of the referenced blob.
    #[serde(default)]
    pub stored: u64,
    pub encoding: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub txn: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordOutcome {
    Stored(Entry),
    Duplicate,
    SkippedLarge { size: u64, limit: u64 },
}

impl RecordOutcome {
    pub fn is_stored(&self) -> bool {
        matches!(self, RecordOutcome::Stored(_))
    }

    pub fn note(&self) -> Option<String> {
        match self {
            RecordOutcome::SkippedLarge { size, limit } => Some(format!(
                "history skipped: {} exceeds {}",
                format_bytes(*size),
                format_bytes(*limit)
            )),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TransactionFile {
    pub path: String,
    pub encoding: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub before_hash: Option<String>,
    #[serde(default)]
    pub after_hash: Option<String>,
    #[serde(default)]
    pub applied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub restored: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Transaction {
    pub id: String,
    pub created_at: u64,
    pub query: String,
    pub replacement: String,
    #[serde(default)]
    pub preserve_case: bool,
    #[serde(default)]
    pub matches: usize,
    pub files: Vec<TransactionFile>,
    #[serde(default)]
    pub undone: bool,
    #[serde(default)]
    pub undone_at: Option<u64>,
}

impl Transaction {
    pub fn applied_count(&self) -> usize {
        self.files.iter().filter(|file| file.applied).count()
    }

    pub fn restored_count(&self) -> usize {
        self.files.iter().filter(|file| file.restored).count()
    }
}

#[derive(Clone, Debug)]
pub struct UndoReport {
    pub transaction: Transaction,
    pub restored: usize,
    pub conflicts: usize,
    pub failed: usize,
    pub undone: bool,
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

pub fn dir(data_dir: &Path) -> PathBuf {
    data_dir.join(DIR_NAME)
}

pub fn path_key(path: &Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    absolute.to_string_lossy().into_owned()
}

fn index_path(dir: &Path) -> PathBuf {
    dir.join(INDEX_FILE)
}

fn transactions_path(dir: &Path) -> PathBuf {
    dir.join(TRANSACTIONS_FILE)
}

fn object_path(dir: &Path, hash: &str) -> PathBuf {
    let prefix = hash.get(..2).unwrap_or("00");
    let rest = hash.get(2..).unwrap_or(hash);
    dir.join("objects").join(prefix).join(format!("{rest}.zst"))
}

fn new_id(now: u64) -> String {
    format!("{now}-{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
}

/// Generates a transaction id with the same shape as history entry ids.
pub fn new_transaction_id(now: u64) -> String {
    new_id(now)
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.1} GiB", bytes as f64 / (1 << 30) as f64)
    } else if bytes >= 1 << 20 {
        format!("{:.1} MiB", bytes as f64 / (1 << 20) as f64)
    } else if bytes >= 1 << 10 {
        format!("{:.1} KiB", bytes as f64 / (1 << 10) as f64)
    } else {
        format!("{bytes} B")
    }
}

pub fn hash_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Reads the history index newest-first. Missing or corrupt indexes read as
/// empty so history can never block opening a document.
pub fn read_index(dir: &Path) -> Vec<Entry> {
    let path = index_path(dir);
    let Ok(data) = std::fs::read(path) else {
        return Vec::new();
    };
    let mut entries: Vec<Entry> = serde_json::from_slice(&data).unwrap_or_default();
    entries.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    entries
}

fn write_index(dir: &Path, entries: &[Entry]) -> Result<()> {
    let mut data = serde_json::to_vec_pretty(entries).context("serialize history index")?;
    data.push(b'\n');
    write_atomic(&index_path(dir), &data, 0o600).context("write history index")
}

fn write_blob(dir: &Path, bytes: &[u8]) -> Result<(String, u64)> {
    let hash = hash_bytes(bytes);
    let path = object_path(dir, &hash);
    if let Ok(meta) = std::fs::metadata(&path) {
        return Ok((hash, meta.len()));
    }
    let compressed = zstd::encode_all(bytes, 3).context("compress history blob")?;
    write_atomic(&path, &compressed, 0o600).context("write history blob")?;
    Ok((hash, compressed.len() as u64))
}

pub fn read_blob(dir: &Path, hash: &str) -> Result<Vec<u8>> {
    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(anyhow!("invalid history blob id"));
    }
    let path = object_path(dir, hash);
    let data = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    zstd::decode_all(&data[..]).context("decompress history blob")
}

/// Decodes a history entry for preview or restore. Falls back to detection
/// when the recorded encoding label cannot decode the bytes.
pub fn entry_text(dir: &Path, entry: &Entry) -> Result<String> {
    let bytes = read_blob(dir, &entry.hash)?;
    let kind = Encoding::parse(&entry.encoding);
    match encoding::decode(&bytes, kind) {
        Ok(text) => Ok(text),
        Err(_) => encoding::detect_and_decode(&bytes)
            .map(|(text, _)| text)
            .map_err(|err| anyhow!("decode history entry: {err:?}")),
    }
}

/// Records `bytes` for `path` if it differs from the latest snapshot for that
/// path and is within the configured size limit.
#[allow(clippy::too_many_arguments)]
pub fn record(
    dir: &Path,
    path: &Path,
    bytes: &[u8],
    encoding_id: &str,
    source: &str,
    limits: Limits,
    now: u64,
    txn: Option<&str>,
) -> Result<RecordOutcome> {
    if bytes.len() as u64 > limits.max_file_bytes {
        return Ok(RecordOutcome::SkippedLarge {
            size: bytes.len() as u64,
            limit: limits.max_file_bytes,
        });
    }
    let key = path_key(path);
    let hash = hash_bytes(bytes);
    let mut entries = read_index(dir);
    if let Some(latest) = entries.iter().find(|entry| entry.path == key)
        && latest.hash == hash
        && latest.txn.as_deref() == txn
    {
        return Ok(RecordOutcome::Duplicate);
    }
    if txn.is_none()
        && let Some(latest) = entries.iter().find(|entry| entry.path == key)
        && latest.hash == hash
    {
        return Ok(RecordOutcome::Duplicate);
    }
    let (hash, stored) = write_blob(dir, bytes)?;
    let entry = Entry {
        id: new_id(now),
        path: key,
        created_at: now,
        source: source.to_string(),
        hash,
        size: bytes.len() as u64,
        stored,
        encoding: encoding_id.to_string(),
        txn: txn.map(str::to_string),
    };
    entries.insert(0, entry.clone());
    let transactions = read_transactions(dir);
    let protected = transaction_hashes(&transactions);
    entries = prune_entries(entries, limits, now, &protected);
    write_index(dir, &entries)?;
    cleanup_blobs(dir, &entries, &transactions);
    Ok(RecordOutcome::Stored(entry))
}

fn prune_entries(
    mut entries: Vec<Entry>,
    limits: Limits,
    now: u64,
    protected: &HashSet<String>,
) -> Vec<Entry> {
    entries.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    if limits.retention_secs > 0 {
        entries.retain(|entry| {
            now.saturating_sub(entry.created_at) <= limits.retention_secs
                || protected.contains(&entry.hash)
        });
    }
    if limits.max_versions > 0 {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        entries.retain(|entry| {
            let count = counts.entry(entry.path.clone()).or_default();
            *count += 1;
            *count <= limits.max_versions || protected.contains(&entry.hash)
        });
    }
    if limits.max_total_bytes > 0 {
        let mut unique_sizes: BTreeMap<String, u64> = BTreeMap::new();
        for entry in &entries {
            unique_sizes
                .entry(entry.hash.clone())
                .or_insert(entry.stored);
        }
        let mut total: u64 = unique_sizes.values().sum();
        if total > limits.max_total_bytes {
            let mut kept = Vec::with_capacity(entries.len());
            // Oldest entries are dropped first.
            let mut remaining = entries;
            while let Some(entry) = remaining.pop() {
                let removable = !protected.contains(&entry.hash);
                let size = unique_sizes.get(&entry.hash).copied().unwrap_or(0);
                let still_referenced = remaining.iter().any(|other| other.hash == entry.hash);
                if removable && total > limits.max_total_bytes {
                    if !still_referenced {
                        total = total.saturating_sub(size);
                        unique_sizes.remove(&entry.hash);
                    }
                } else {
                    kept.push(entry);
                }
            }
            kept.reverse();
            entries = kept;
        }
    }
    entries
}

fn transaction_hashes(transactions: &[Transaction]) -> HashSet<String> {
    let mut hashes = HashSet::new();
    for transaction in transactions {
        for file in &transaction.files {
            if let Some(hash) = &file.before_hash {
                hashes.insert(hash.clone());
            }
            if let Some(hash) = &file.after_hash {
                hashes.insert(hash.clone());
            }
        }
    }
    hashes
}

fn cleanup_blobs(dir: &Path, entries: &[Entry], transactions: &[Transaction]) {
    let mut referenced: HashSet<String> = entries.iter().map(|entry| entry.hash.clone()).collect();
    referenced.extend(transaction_hashes(transactions));
    let objects = dir.join("objects");
    let Ok(prefixes) = std::fs::read_dir(&objects) else {
        return;
    };
    for prefix in prefixes.flatten() {
        let Ok(files) = std::fs::read_dir(prefix.path()) else {
            continue;
        };
        for file in files.flatten() {
            let Some(name) = file.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".zst") else {
                continue;
            };
            let Some(prefix_name) = prefix.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let hash = format!("{prefix_name}{stem}");
            if !referenced.contains(&hash) {
                let _ = std::fs::remove_file(file.path());
            }
        }
        let _ = std::fs::remove_dir(prefix.path());
    }
}

pub fn read_transactions(dir: &Path) -> Vec<Transaction> {
    let Ok(data) = std::fs::read(transactions_path(dir)) else {
        return Vec::new();
    };
    serde_json::from_slice(&data).unwrap_or_default()
}

fn write_transactions(dir: &Path, transactions: &[Transaction]) -> Result<()> {
    let mut data = serde_json::to_vec_pretty(transactions).context("serialize transactions")?;
    data.push(b'\n');
    write_atomic(&transactions_path(dir), &data, 0o600).context("write transactions")
}

pub fn save_transaction(dir: &Path, transaction: &Transaction) -> Result<()> {
    let mut transactions = read_transactions(dir);
    transactions.retain(|existing| existing.id != transaction.id);
    transactions.push(transaction.clone());
    if transactions.len() > MAX_TRANSACTIONS {
        let overflow = transactions.len() - MAX_TRANSACTIONS;
        transactions.drain(0..overflow);
    }
    write_transactions(dir, &transactions)?;
    let entries = read_index(dir);
    cleanup_blobs(dir, &entries, &transactions);
    Ok(())
}

pub fn latest_transaction(dir: &Path) -> Option<Transaction> {
    read_transactions(dir).pop()
}

pub fn transaction_by_id(dir: &Path, id: &str) -> Option<Transaction> {
    read_transactions(dir)
        .into_iter()
        .find(|transaction| transaction.id == id)
}

/// Stores the exact bytes that a workspace replacement is about to replace,
/// even when the file is larger than the visible-history limit. Returns the
/// content hash needed for the transaction record.
pub fn store_transaction_before(dir: &Path, bytes: &[u8]) -> Result<String> {
    Ok(write_blob(dir, bytes)?.0)
}

/// Ensures the post-replace bytes are present in the blob store so undo can
/// verify that no further edits happened before restoring.
pub fn store_transaction_after(dir: &Path, bytes: &[u8]) -> Result<String> {
    Ok(write_blob(dir, bytes)?.0)
}

/// Restores the most recent workspace-replace transaction that is not fully
/// undone. Files changed since the replace are left untouched and reported as
/// conflicts; the transaction record keeps per-file status for a later retry.
pub fn undo_last_transaction(dir: &Path, limits: Limits, now: u64) -> Result<UndoReport> {
    let mut transactions = read_transactions(dir);
    let Some(transaction) = transactions
        .iter_mut()
        .rev()
        .find(|transaction| !transaction.undone)
    else {
        return Err(anyhow!("No workspace replace transaction to undo"));
    };
    let mut conflicts = 0usize;
    let mut failed = 0usize;
    for file in &mut transaction.files {
        if !file.applied || file.restored {
            continue;
        }
        let path = PathBuf::from(&file.path);
        let current = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) => {
                file.undo_error = Some(format!("cannot read file: {err}"));
                failed += 1;
                continue;
            }
        };
        let current_hash = hash_bytes(&current);
        if file.after_hash.as_deref() != Some(current_hash.as_str()) {
            file.undo_error = Some("file changed since the replace".into());
            conflicts += 1;
            continue;
        }
        let Some(before_hash) = file.before_hash.as_deref() else {
            file.undo_error = Some("missing previous version".into());
            failed += 1;
            continue;
        };
        let before = match read_blob(dir, before_hash) {
            Ok(bytes) => bytes,
            Err(err) => {
                file.undo_error = Some(format!("previous version unavailable: {err}"));
                failed += 1;
                continue;
            }
        };
        // Keep the replaced content as a normal history entry when it fits.
        if let Err(err) = record(
            dir,
            &path,
            &current,
            &file.encoding,
            "undo workspace replace",
            limits,
            now,
            None,
        ) {
            tracing::warn!(%err, path = %path.display(), "record undo history");
        }
        match write_atomic(&path, &before, 0o644) {
            Ok(()) => {
                file.restored = true;
                file.undo_error = None;
            }
            Err(err) => {
                file.undo_error = Some(err.to_string());
                failed += 1;
            }
        }
    }
    let restored = transaction.files.iter().filter(|f| f.restored).count();
    let undone = transaction
        .files
        .iter()
        .filter(|file| file.applied)
        .all(|file| file.restored);
    if undone {
        transaction.undone = true;
        transaction.undone_at = Some(now);
    }
    let report = UndoReport {
        transaction: transaction.clone(),
        restored,
        conflicts,
        failed,
        undone,
    };
    write_transactions(dir, &transactions)?;
    let entries = read_index(dir);
    cleanup_blobs(dir, &entries, &transactions);
    Ok(report)
}

/// Normalizes CRLF/CR to LF for diffing and editor rope edits.
pub fn normalize_lf(text: &str) -> String {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text.to_string()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkingChangeKind {
    /// Line exists in the working buffer but not in the base (HEAD).
    Added,
    /// Line replaced a different base line.
    Modified,
    /// A base line is absent from the working buffer; `row` anchors the
    /// deletion in the working buffer.
    Removed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkingLineChange {
    pub row: usize,
    pub kind: WorkingChangeKind,
}

/// Computes precise per-line working-tree changes relative to a base text
/// (used for Git gutter markers). `current` is the working buffer and `base`
/// is HEAD; both should be normalized to LF. Unlike [`diff_hunks`], nearby
/// changes do not merge across unchanged lines, so added and modified lines
/// stay visually distinct.
pub fn working_line_changes(current: &str, base: &str) -> Vec<WorkingLineChange> {
    let diff = TextDiff::from_lines(current, base);
    let mut by_row: BTreeMap<usize, WorkingChangeKind> = BTreeMap::new();
    for op in diff.ops() {
        match op.as_tag_tuple().0 {
            similar::DiffTag::Equal => {}
            similar::DiffTag::Delete => {
                // Old (current) lines missing from base: added in working.
                for row in op.old_range() {
                    by_row.insert(row, WorkingChangeKind::Added);
                }
            }
            similar::DiffTag::Insert => {
                // New (base) lines missing from current: a deletion in
                // working, anchored at the following current row.
                let row = op.old_range().start;
                by_row.entry(row).or_insert(WorkingChangeKind::Removed);
            }
            similar::DiffTag::Replace => {
                let old = op.old_range();
                let new = op.new_range();
                let paired = old.len().min(new.len());
                for row in old.start..old.start + paired {
                    by_row.insert(row, WorkingChangeKind::Modified);
                }
                // Extra current lines beyond the paired replacement are
                // additions relative to the base.
                for row in old.start + paired..old.end {
                    by_row.insert(row, WorkingChangeKind::Added);
                }
                // Extra base lines mean current deleted lines; anchor at the
                // end of the replaced block.
                if new.len() > old.len() {
                    by_row.entry(old.end).or_insert(WorkingChangeKind::Removed);
                }
            }
        }
    }
    by_row
        .into_iter()
        .map(|(row, kind)| WorkingLineChange { row, kind })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    /// ' ' context, '-' current/removed, '+' historical/added.
    pub tag: char,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffHunk {
    pub old_start_line: usize,
    pub old_end_line: usize,
    pub old_byte_start: usize,
    pub old_byte_end: usize,
    /// Byte range covered by this hunk in the historical/new text.
    pub new_byte_start: usize,
    pub new_byte_end: usize,
    pub old_lines: Vec<String>,
    pub new_lines: Vec<String>,
    /// Exact historical text to insert for this hunk.
    pub replacement: String,
    pub context_before: Vec<String>,
    pub context_after: Vec<String>,
    pub preview: Vec<DiffLine>,
}

impl DiffHunk {
    pub fn removed_count(&self) -> usize {
        self.preview.iter().filter(|line| line.tag == '-').count()
    }

    pub fn added_count(&self) -> usize {
        self.preview.iter().filter(|line| line.tag == '+').count()
    }
}

/// Computes line-based hunks that transform `current` into `historical`.
/// Both inputs should use LF line endings (call [`normalize_lf`] first).
pub fn diff_hunks(current: &str, historical: &str) -> Vec<DiffHunk> {
    let diff = TextDiff::from_lines(current, historical);
    let old_slices = diff.old_slices();
    let new_slices = diff.new_slices();
    let mut old_offsets = Vec::with_capacity(old_slices.len() + 1);
    let mut offset = 0usize;
    for line in old_slices {
        old_offsets.push(offset);
        offset += line.len();
    }
    old_offsets.push(offset);
    let mut new_offsets = Vec::with_capacity(new_slices.len() + 1);
    let mut offset = 0usize;
    for line in new_slices {
        new_offsets.push(offset);
        offset += line.len();
    }
    new_offsets.push(offset);
    let mut hunks = Vec::new();
    for group in diff.grouped_ops(2) {
        let mut old_start = usize::MAX;
        let mut old_end = 0usize;
        let mut new_start = usize::MAX;
        let mut new_end = 0usize;
        let mut changed = false;
        for op in &group {
            let tag = op.as_tag_tuple().0;
            if tag == similar::DiffTag::Equal {
                continue;
            }
            changed = true;
            let old_range = op.old_range();
            let new_range = op.new_range();
            old_start = old_start.min(old_range.start);
            old_end = old_end.max(old_range.end);
            new_start = new_start.min(new_range.start);
            new_end = new_end.max(new_range.end);
        }
        if !changed || old_start == usize::MAX {
            continue;
        }
        let old_lines: Vec<String> = old_slices[old_start..old_end]
            .iter()
            .map(|line| (*line).to_string())
            .collect();
        let new_lines: Vec<String> = new_slices[new_start..new_end]
            .iter()
            .map(|line| (*line).to_string())
            .collect();
        let replacement = new_lines.concat();
        let old_byte_start = old_offsets[old_start];
        let old_byte_end = old_offsets[old_end];
        let new_byte_start = new_offsets[new_start];
        let new_byte_end = new_offsets[new_end];
        let context_before = old_slices[old_start.saturating_sub(2)..old_start]
            .iter()
            .map(|line| (*line).to_string())
            .collect();
        let after_end = (old_end + 2).min(old_slices.len());
        let context_after = old_slices[old_end..after_end]
            .iter()
            .map(|line| (*line).to_string())
            .collect();
        let mut preview = Vec::new();
        for op in &group {
            let old_range = op.old_range();
            let new_range = op.new_range();
            match op.as_tag_tuple().0 {
                similar::DiffTag::Equal => {
                    for line in &old_slices[old_range] {
                        preview.push(DiffLine {
                            tag: ' ',
                            text: (*line).to_string(),
                        });
                    }
                }
                similar::DiffTag::Delete => {
                    for line in &old_slices[old_range] {
                        preview.push(DiffLine {
                            tag: '-',
                            text: (*line).to_string(),
                        });
                    }
                }
                similar::DiffTag::Insert => {
                    for line in &new_slices[new_range] {
                        preview.push(DiffLine {
                            tag: '+',
                            text: (*line).to_string(),
                        });
                    }
                }
                similar::DiffTag::Replace => {
                    for line in &old_slices[old_range] {
                        preview.push(DiffLine {
                            tag: '-',
                            text: (*line).to_string(),
                        });
                    }
                    for line in &new_slices[new_range] {
                        preview.push(DiffLine {
                            tag: '+',
                            text: (*line).to_string(),
                        });
                    }
                }
            }
        }
        hunks.push(DiffHunk {
            old_start_line: old_start,
            old_end_line: old_end,
            old_byte_start,
            old_byte_end,
            new_byte_start,
            new_byte_end,
            old_lines,
            new_lines,
            replacement,
            context_before,
            context_after,
            preview,
        });
    }
    hunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_dedups_and_reads_entries() {
        let dir = tempfile::tempdir().unwrap();
        let history = dir.path().join("history");
        let file = dir.path().join("note.txt");
        let limits = Limits::default();
        let first = record(
            &history, &file, b"one\n", "utf-8", "save", limits, 100, None,
        )
        .unwrap();
        assert!(first.is_stored());
        let duplicate = record(
            &history, &file, b"one\n", "utf-8", "save", limits, 110, None,
        )
        .unwrap();
        assert_eq!(duplicate, RecordOutcome::Duplicate);
        let second = record(
            &history, &file, b"two\n", "utf-8", "save", limits, 120, None,
        )
        .unwrap();
        assert!(second.is_stored());
        let entries = read_index(&history);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].size, 4);
        assert_eq!(entry_text(&history, &entries[0]).unwrap(), "two\n");
        assert_eq!(entry_text(&history, &entries[1]).unwrap(), "one\n");
    }

    #[test]
    fn skips_large_files_with_a_note() {
        let dir = tempfile::tempdir().unwrap();
        let history = dir.path().join("history");
        let limits = Limits {
            max_file_bytes: 4,
            ..Limits::default()
        };
        let outcome = record(
            &history,
            Path::new("/tmp/big.txt"),
            b"12345",
            "utf-8",
            "save",
            limits,
            1,
            None,
        )
        .unwrap();
        assert_eq!(outcome, RecordOutcome::SkippedLarge { size: 5, limit: 4 });
        assert!(outcome.note().unwrap().contains("history skipped"));
        assert!(read_index(&history).is_empty());
        assert!(!history.join("objects").exists());
    }

    #[test]
    fn prunes_by_age_versions_and_total_size_and_cleans_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let history = dir.path().join("history");
        let file = dir.path().join("a.txt");
        let limits = Limits {
            max_file_bytes: 1 << 20,
            max_versions: 2,
            retention_secs: 1000,
            max_total_bytes: 1 << 20,
        };
        for index in 0..4u32 {
            record(
                &history,
                &file,
                format!("version {index}\n").as_bytes(),
                "utf-8",
                "save",
                limits,
                u64::from(index) * 100,
                None,
            )
            .unwrap();
        }
        let entries = read_index(&history);
        assert_eq!(entries.len(), 2);
        assert_eq!(entry_text(&history, &entries[0]).unwrap(), "version 3\n");
        assert_eq!(entry_text(&history, &entries[1]).unwrap(), "version 2\n");
        let blobs = std::fs::read_dir(history.join("objects"))
            .unwrap()
            .flatten()
            .flat_map(|dir| std::fs::read_dir(dir.path()).unwrap().flatten())
            .count();
        assert_eq!(blobs, 2);
        // Age pruning drops everything once the clock advances past retention.
        record(
            &history,
            &dir.path().join("b.txt"),
            b"fresh\n",
            "utf-8",
            "save",
            limits,
            5000,
            None,
        )
        .unwrap();
        let entries = read_index(&history);
        assert_eq!(entries.len(), 1);
        assert!(entries[0].path.ends_with("b.txt"));
        // Total capacity drops oldest entries first and keeps the newest.
        let cap_dir = dir.path().join("cap");
        for index in 0..3u32 {
            let bytes: Vec<u8> = (0..200u32)
                .map(|i| ((i * 73 + index * 31) % 251) as u8)
                .collect();
            let tight = Limits {
                max_file_bytes: 1 << 20,
                max_versions: 20,
                retention_secs: 1000,
                max_total_bytes: 260,
            };
            record(
                &cap_dir,
                &dir.path().join(format!("c{index}.txt")),
                &bytes,
                "utf-8",
                "save",
                tight,
                6000 + u64::from(index),
                None,
            )
            .unwrap();
        }
        let entries = read_index(&cap_dir);
        assert_eq!(entries.len(), 1);
        assert!(entries[0].path.ends_with("c2.txt"));
    }

    #[test]
    fn transaction_undo_restores_and_reports_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let history = dir.path().join("history");
        let file_a = dir.path().join("a.txt");
        let file_b = dir.path().join("b.txt");
        let before_a = b"foo one\n";
        let after_a = b"bar one\n";
        let before_b = b"foo two\n";
        let after_b = b"bar two\n";
        std::fs::write(&file_a, before_a).unwrap();
        std::fs::write(&file_b, before_b).unwrap();
        let before_a_hash = store_transaction_before(&history, before_a).unwrap();
        let after_a_hash = store_transaction_after(&history, after_a).unwrap();
        let before_b_hash = store_transaction_before(&history, before_b).unwrap();
        let after_b_hash = store_transaction_after(&history, after_b).unwrap();
        std::fs::write(&file_a, after_a).unwrap();
        std::fs::write(&file_b, after_b).unwrap();
        let txn = Transaction {
            id: "t1".into(),
            created_at: 100,
            query: "foo".into(),
            replacement: "bar".into(),
            preserve_case: false,
            matches: 2,
            files: vec![
                TransactionFile {
                    path: path_key(&file_a),
                    encoding: "utf-8".into(),
                    size: before_a.len() as u64,
                    before_hash: Some(before_a_hash),
                    after_hash: Some(after_a_hash),
                    applied: true,
                    error: None,
                    restored: false,
                    undo_error: None,
                },
                TransactionFile {
                    path: path_key(&file_b),
                    encoding: "utf-8".into(),
                    size: before_b.len() as u64,
                    before_hash: Some(before_b_hash),
                    after_hash: Some(after_b_hash),
                    applied: true,
                    error: None,
                    restored: false,
                    undo_error: None,
                },
            ],
            undone: false,
            undone_at: None,
        };
        save_transaction(&history, &txn).unwrap();
        // Modify b after the replace; undo must skip it as a conflict.
        std::fs::write(&file_b, b"manual edit\n").unwrap();
        let report = undo_last_transaction(&history, Limits::default(), 200).unwrap();
        assert_eq!(report.restored, 1);
        assert_eq!(report.conflicts, 1);
        assert!(!report.undone);
        assert_eq!(std::fs::read(&file_a).unwrap(), before_a);
        assert_eq!(std::fs::read(&file_b).unwrap(), b"manual edit\n");
        let stored = latest_transaction(&history).unwrap();
        assert!(!stored.undone);
        assert_eq!(stored.files[0].undo_error, None);
        assert!(stored.files[1].undo_error.is_some());
        // After restoring b's content to the post-replace version, retry succeeds.
        std::fs::write(&file_b, after_b).unwrap();
        let report = undo_last_transaction(&history, Limits::default(), 300).unwrap();
        assert_eq!(report.restored, 2);
        assert!(report.undone);
        assert_eq!(std::fs::read(&file_b).unwrap(), before_b);
        let stored = latest_transaction(&history).unwrap();
        assert!(stored.undone);
        assert_eq!(stored.restored_count(), 2);
    }

    #[test]
    fn diff_hunks_transform_current_into_history() {
        let current = "a\nb\nc\nd\ne\nf\n";
        let historical = "a\nB\nc\nd\nE\nf\n";
        let hunks = diff_hunks(current, historical);
        // Context=2 merges the two nearby edits into one hunk.
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].context_before, vec!["a\n".to_string()]);
        assert_eq!(hunks[0].context_after, vec!["f\n".to_string()]);
        assert_eq!(hunks[0].removed_count(), 2);
        assert_eq!(hunks[0].added_count(), 2);
        let mut result = current.to_string();
        for hunk in hunks.iter().rev() {
            result.replace_range(hunk.old_byte_start..hunk.old_byte_end, &hunk.replacement);
        }
        assert_eq!(result, historical);
        // Insertion and deletion at the edges.
        let current = "one\ntwo\n";
        let historical = "zero\none\n";
        let hunks = diff_hunks(current, historical);
        let mut result = current.to_string();
        for hunk in hunks.iter().rev() {
            result.replace_range(hunk.old_byte_start..hunk.old_byte_end, &hunk.replacement);
        }
        assert_eq!(result, historical);
        assert!(diff_hunks("same\n", "same\n").is_empty());
        assert_eq!(normalize_lf("a\r\nb\rc"), "a\nb\nc");

        // Reverse application uses the new-side byte range and old lines.
        let current = "a\nB\nc\nd\nE\nf\n";
        let historical = "a\nb\nc\nd\ne\nf\n";
        let hunks = diff_hunks(current, historical);
        let mut forward = current.to_string();
        for hunk in hunks.iter().rev() {
            forward.replace_range(hunk.old_byte_start..hunk.old_byte_end, &hunk.replacement);
        }
        assert_eq!(forward, historical);
        let mut backward = historical.to_string();
        for hunk in hunks.iter().rev() {
            backward.replace_range(
                hunk.new_byte_start..hunk.new_byte_end,
                &hunk.old_lines.concat(),
            );
        }
        assert_eq!(backward, current);
        // Insertion and deletion offsets also round-trip on the new side.
        let current = "one\ntwo\n";
        let historical = "zero\none\n";
        let hunks = diff_hunks(current, historical);
        let mut backward = historical.to_string();
        for hunk in hunks.iter().rev() {
            backward.replace_range(
                hunk.new_byte_start..hunk.new_byte_end,
                &hunk.old_lines.concat(),
            );
        }
        assert_eq!(backward, current);
    }

    #[test]
    fn working_line_changes_distinguish_added_modified_and_removed() {
        let base = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";
        let current = "one\nTWO\nthree\nnew-a\nnew-b\nfive\nsix\n";
        let changes = working_line_changes(current, base);
        let kind = |row: usize| {
            changes
                .iter()
                .find(|change| change.row == row)
                .map(|change| change.kind)
        };
        assert_eq!(kind(1), Some(WorkingChangeKind::Modified));
        // The replaced block pairs the first current line with a base line
        // and treats the extra current line as an addition.
        assert_eq!(kind(3), Some(WorkingChangeKind::Modified));
        assert_eq!(kind(4), Some(WorkingChangeKind::Added));
        // "seven" is missing at the end; anchored at row 7 (clamped by the
        // UI when drawing).
        assert_eq!(kind(7), Some(WorkingChangeKind::Removed));
        let added = working_line_changes("a\nx\ny\nb\n", "a\nb\n");
        assert_eq!(
            added
                .iter()
                .map(|change| (change.row, change.kind))
                .collect::<Vec<_>>(),
            vec![(1, WorkingChangeKind::Added), (2, WorkingChangeKind::Added)]
        );
        let removed = working_line_changes("a\nc\n", "a\nb\nc\n");
        assert_eq!(
            removed,
            vec![WorkingLineChange {
                row: 1,
                kind: WorkingChangeKind::Removed,
            }]
        );
        assert!(working_line_changes("same\n", "same\n").is_empty());
    }
}
