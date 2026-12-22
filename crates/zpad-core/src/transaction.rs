//! File identity and save-transaction journaling for Qem large-file saves.
//!
//! Qem performs the actual atomic write (temporary file + fsync + rename +
//! parent-directory fsync). This module supplies the layer above it: a fast
//! identity check that is cheap even for multi-gigabyte files, an optional
//! strong SHA-256 check for high-assurance workflows, and a small journal
//! recording save attempts so crash recovery can inspect what happened.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const SAMPLE_WINDOW_BYTES: usize = 64 * 1024;
const SAMPLE_ANCHORS: usize = 5;
const FULL_SAMPLE_LIMIT: u64 = SAMPLE_WINDOW_BYTES as u64;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileIdentity {
    pub size: u64,
    pub mtime_ns: u64,
    pub device: u64,
    pub inode: u64,
    /// FNV-1a over a deterministic sample of head/middle/tail windows.
    pub sample_fnv64: u64,
    /// Optional full-file SHA-256, populated by explicit strong checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl FileIdentity {
    pub fn capture(path: &Path, with_sha256: bool) -> io::Result<Self> {
        let metadata = fs::metadata(path)?;
        let (device, inode) = platform_identity(&metadata);
        let size = metadata.len();
        let mtime_ns = metadata
            .modified()?
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .min(u64::MAX as u128) as u64;
        let sample_fnv64 = sample_file_fingerprint(path, size)?;
        let sha256 = if with_sha256 {
            Some(sha256_file(path)?)
        } else {
            None
        };
        Ok(Self {
            size,
            mtime_ns,
            device,
            inode,
            sample_fnv64,
            sha256,
        })
    }

    /// Captures a strong identity (including SHA-256). This reads the whole
    /// file; call it from a background task for multi-gigabyte documents.
    pub fn capture_strong(path: &Path) -> io::Result<Self> {
        Self::capture(path, true)
    }

    /// Refreshes the optional full hash without changing the fast identity.
    pub fn with_strong_hash(&self, path: &Path) -> io::Result<Self> {
        let mut next = self.clone();
        next.sha256 = Some(sha256_file(path)?);
        Ok(next)
    }

    /// Fast check used before a save: metadata plus sampled content. Returns
    /// the reason string when the live file no longer matches.
    pub fn verify_fast(&self, path: &Path) -> io::Result<Result<(), String>> {
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(Err("the file no longer exists".into()));
            }
            Err(err) => return Err(err),
        };
        let (device, inode) = platform_identity(&metadata);
        if metadata.len() != self.size {
            return Ok(Err(format!(
                "size changed ({} -> {})",
                self.size,
                metadata.len()
            )));
        }
        if device != self.device || inode != self.inode {
            return Ok(Err("file identity (device/inode) changed".into()));
        }
        let mtime_ns = metadata
            .modified()?
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .min(u64::MAX as u128) as u64;
        if mtime_ns != self.mtime_ns {
            return Ok(Err("modification time changed".into()));
        }
        let sample = sample_file_fingerprint(path, self.size)?;
        if sample != self.sample_fnv64 {
            return Ok(Err("file content sample changed".into()));
        }
        Ok(Ok(()))
    }

    /// Verifies identity including SHA-256 when one is recorded. Missing
    /// hash falls back to the fast check.
    pub fn verify_strong(&self, path: &Path) -> io::Result<Result<(), String>> {
        let fast = self.verify_fast(path)?;
        if fast.is_err() {
            return Ok(fast);
        }
        if let Some(expected) = &self.sha256 {
            let actual = sha256_file(path)?;
            if &actual != expected {
                return Ok(Err("file content SHA-256 changed".into()));
            }
        }
        Ok(Ok(()))
    }
}

#[cfg(unix)]
fn platform_identity(metadata: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

#[cfg(not(unix))]
fn platform_identity(_metadata: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_encode(&hasher.finalize())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Deterministic five-window FNV-1a fingerprint. The read cost is bounded
/// to at most 320 KiB regardless of file size.
pub fn sample_file_fingerprint(path: &Path, size: u64) -> io::Result<u64> {
    let mut file = File::open(path)?;
    let mut state: u64 = 0xcbf29ce484222325;
    fn mix(state: &mut u64, bytes: &[u8]) {
        for &byte in bytes {
            *state ^= u64::from(byte);
            *state = state.wrapping_mul(0x100000001b3);
        }
    }
    mix(&mut state, &size.to_le_bytes());
    if size == 0 {
        return Ok(state);
    }
    if size <= FULL_SAMPLE_LIMIT {
        let mut bytes = vec![0u8; size as usize];
        file.read_exact(&mut bytes)?;
        mix(&mut state, &bytes);
        return Ok(state);
    }
    let window = SAMPLE_WINDOW_BYTES as u64;
    let last = size - window;
    let anchors = [0u64, size / 4, size / 2, size / 4 * 3, last];
    let mut starts: Vec<u64> = Vec::with_capacity(SAMPLE_ANCHORS);
    for (index, anchor) in anchors.into_iter().enumerate() {
        let start = if index == 0 || index + 1 == anchors.len() {
            anchor.min(last)
        } else {
            anchor.saturating_sub(window / 2).min(last)
        };
        if starts.last().copied() != Some(start) {
            starts.push(start);
        }
    }
    let mut buffer = vec![0u8; SAMPLE_WINDOW_BYTES];
    for start in starts {
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buffer)?;
        mix(&mut state, &start.to_le_bytes());
        mix(&mut state, &buffer);
    }
    Ok(state)
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TransactionPhase {
    Preparing,
    Staged,
    Committing,
    Committed,
    Aborted,
    Conflict,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TransactionRecord {
    pub id: String,
    pub target: PathBuf,
    pub old_identity: Option<FileIdentity>,
    pub new_identity: Option<FileIdentity>,
    pub generation: u64,
    pub phase: TransactionPhase,
    pub staging_file: Option<PathBuf>,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl TransactionRecord {
    pub fn new(id: impl Into<String>, target: PathBuf, generation: u64) -> Self {
        Self {
            id: id.into(),
            target,
            old_identity: None,
            new_identity: None,
            generation,
            phase: TransactionPhase::Preparing,
            staging_file: None,
            created_at_ms: now_ms(),
            note: None,
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// Small JSON journal under `<data_dir>/transactions`. One file per save
/// attempt; records are removed on clean success/abort and left behind for
/// startup inspection after a crash.
#[derive(Clone, Debug)]
pub struct TransactionLog {
    dir: PathBuf,
}

impl TransactionLog {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("transactions"),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn record_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    pub fn write(&self, record: &TransactionRecord) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let mut data = serde_json::to_vec_pretty(record)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        data.push(b'\n');
        let path = self.record_path(&record.id);
        let temp = path.with_extension("json.tmp");
        {
            let mut file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&temp)?;
            file.write_all(&data)?;
            file.sync_all()?;
        }
        fs::rename(&temp, &path)?;
        Ok(())
    }

    pub fn load(&self, id: &str) -> io::Result<Option<TransactionRecord>> {
        let path = self.record_path(id);
        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let record = serde_json::from_slice(&data)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        Ok(Some(record))
    }

    pub fn remove(&self, id: &str) -> io::Result<()> {
        match fs::remove_file(self.record_path(id)) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub fn list(&self) -> io::Result<Vec<TransactionRecord>> {
        let mut records = Vec::new();
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(records),
            Err(err) => return Err(err),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(data) = fs::read(&path) else {
                continue;
            };
            if let Ok(record) = serde_json::from_slice::<TransactionRecord>(&data) {
                records.push(record);
            }
        }
        records.sort_by_key(|record| record.created_at_ms);
        Ok(records)
    }

    /// Startup cleanup: records in terminal phases are removed; records whose
    /// target is gone or whose old identity no longer matches are marked as
    /// conflict instead of being silently discarded. Returns the records
    /// that still need attention.
    pub fn recover_interrupted(&self) -> io::Result<Vec<TransactionRecord>> {
        let mut attention = Vec::new();
        for mut record in self.list()? {
            match record.phase {
                TransactionPhase::Committed | TransactionPhase::Aborted => {
                    let _ = self.remove(&record.id);
                }
                TransactionPhase::Conflict => attention.push(record),
                _ => {
                    let status = match &record.old_identity {
                        Some(identity) => identity.verify_fast(&record.target),
                        None => Ok(Ok(())),
                    };
                    match status {
                        Ok(Ok(())) => {
                            // Old content is still present; the save never
                            // committed. Mark aborted and clean it up.
                            record.phase = TransactionPhase::Aborted;
                            let _ = self.remove(&record.id);
                        }
                        Ok(Err(reason)) => {
                            record.phase = TransactionPhase::Conflict;
                            record.note = Some(format!(
                                "interrupted save: target changed ({reason}); inspect before overwriting"
                            ));
                            let _ = self.write(&record);
                            attention.push(record);
                        }
                        Err(err) => {
                            record.phase = TransactionPhase::Conflict;
                            record.note = Some(format!("interrupted save: {err}"));
                            let _ = self.write(&record);
                            attention.push(record);
                        }
                    }
                }
            }
        }
        Ok(attention)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str, bytes: &[u8]) -> (PathBuf, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        fs::write(&path, bytes).unwrap();
        (path, dir)
    }

    #[test]
    fn identity_detects_same_size_rewrite_and_mtime_change() {
        let (path, _dir) = temp_file("identity.txt", &vec![b'a'; 200_000]);
        let identity = FileIdentity::capture(&path, false).unwrap();
        assert!(identity.verify_fast(&path).unwrap().is_ok());

        // Same length, same mtime forced via filetime-style touch fallback:
        // rewrite content and restore mtime would still be detected via sample.
        fs::write(&path, vec![b'b'; 200_000]).unwrap();
        let mismatch = identity.verify_fast(&path).unwrap();
        assert!(mismatch.is_err());

        let fresh = FileIdentity::capture(&path, false).unwrap();
        assert_ne!(identity.sample_fnv64, fresh.sample_fnv64);
    }

    #[test]
    fn strong_hash_matches_known_sha256() {
        let (path, _dir) = temp_file("hash.txt", b"abc");
        let identity = FileIdentity::capture_strong(&path).unwrap();
        assert_eq!(
            identity.sha256.as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert!(identity.verify_strong(&path).unwrap().is_ok());
    }

    #[test]
    fn transaction_journal_round_trip_and_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let target = dir.path().join("doc.txt");
        fs::write(&target, b"before").unwrap();
        let log = TransactionLog::new(&data);
        let mut record = TransactionRecord::new("tx1", target.clone(), 7);
        record.old_identity = Some(FileIdentity::capture(&target, false).unwrap());
        record.phase = TransactionPhase::Committing;
        log.write(&record).unwrap();
        assert_eq!(log.load("tx1").unwrap(), Some(record.clone()));
        assert_eq!(log.list().unwrap().len(), 1);

        // File untouched: interrupted save is aborted and cleaned.
        let attention = log.recover_interrupted().unwrap();
        assert!(attention.is_empty());
        assert!(log.list().unwrap().is_empty());

        // File changed externally: interrupted record becomes conflict.
        let mut record = TransactionRecord::new("tx2", target.clone(), 8);
        record.old_identity = Some(FileIdentity::capture(&target, false).unwrap());
        record.phase = TransactionPhase::Preparing;
        log.write(&record).unwrap();
        fs::write(&target, b"changed externally").unwrap();
        let attention = log.recover_interrupted().unwrap();
        assert_eq!(attention.len(), 1);
        assert_eq!(attention[0].phase, TransactionPhase::Conflict);
    }
}
