use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::atomic::write_atomic;

pub const INDEX: &str = "index.json";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub untitled: u32,
    #[serde(default)]
    pub encoding: String,
    #[serde(default)]
    pub saved_at: i64,
    /// A raw byte copy from the hex editor rather than UTF-8 text.
    #[serde(default)]
    pub binary: bool,
}

/// The directory of unsaved-text recovery copies.
#[derive(Debug)]
pub struct Store {
    dir: PathBuf,
    entries: Vec<Entry>,
}

impl Store {
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir).with_context(|| format!("create drafts dir {}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
        let mut entries = read_index(dir);
        entries.retain(|entry| valid_id(&entry.id) && dir.join(&entry.id).is_file());
        entries.sort_by_key(|entry| (entry.saved_at, entry.id.clone()));
        Ok(Self {
            dir: dir.to_path_buf(),
            entries,
        })
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn text(&self, id: &str) -> Result<String> {
        let path = self.dir.join(id);
        fs::read_to_string(&path).with_context(|| format!("read draft {}", path.display()))
    }

    pub fn bytes(&self, id: &str) -> Result<Vec<u8>> {
        let path = self.dir.join(id);
        fs::read(&path).with_context(|| format!("read draft {}", path.display()))
    }

    /// Writes the copy and its index entry. A copy whose id is no longer
    /// valid or whose `alive` check fails is skipped.
    pub fn save(
        &mut self,
        mut entry: Entry,
        text: &str,
        alive: impl FnOnce() -> bool,
    ) -> Result<bool> {
        if !valid_id(&entry.id) || !alive() {
            return Ok(false);
        }
        if entry.saved_at == 0 {
            entry.saved_at = now_nanos();
        }
        write_atomic(&self.dir.join(&entry.id), text.as_bytes(), 0o600)?;
        self.entries.retain(|existing| existing.id != entry.id);
        self.entries.push(entry);
        self.entries
            .sort_by_key(|entry| (entry.saved_at, entry.id.clone()));
        self.write_index()?;
        Ok(true)
    }

    /// Writes a raw hex-editor recovery copy.
    pub fn save_bytes(
        &mut self,
        mut entry: Entry,
        bytes: &[u8],
        alive: impl FnOnce() -> bool,
    ) -> Result<bool> {
        if !valid_id(&entry.id) || !alive() {
            return Ok(false);
        }
        if entry.saved_at == 0 {
            entry.saved_at = now_nanos();
        }
        entry.binary = true;
        write_atomic(&self.dir.join(&entry.id), bytes, 0o600)?;
        self.entries.retain(|existing| existing.id != entry.id);
        self.entries.push(entry);
        self.entries
            .sort_by_key(|entry| (entry.saved_at, entry.id.clone()));
        self.write_index()?;
        Ok(true)
    }

    pub fn remove(&mut self, id: &str) -> Result<()> {
        self.entries.retain(|entry| entry.id != id);
        let _ = fs::remove_file(self.dir.join(id));
        self.write_index()
    }

    pub fn purge(&mut self) -> Result<()> {
        for entry in std::mem::take(&mut self.entries) {
            let _ = fs::remove_file(self.dir.join(entry.id));
        }
        self.write_index()
    }

    fn write_index(&self) -> Result<()> {
        let mut data = serde_json::to_vec_pretty(&self.entries).context("serialize drafts")?;
        data.push(b'\n');
        write_atomic(&self.dir.join(INDEX), &data, 0o600)
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn now_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as i64)
        .unwrap_or(0)
}

fn read_index(dir: &Path) -> Vec<Entry> {
    let path = dir.join(INDEX);
    let Ok(data) = fs::read(&path) else {
        return Vec::new();
    };
    match serde_json::from_slice::<Vec<Entry>>(&data) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!(path = %path.display(), %err, "invalid draft index");
            let _ = fs::write(path.with_extension("json.bak"), &data);
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_load_remove_and_purge() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let entry = Entry {
            id: new_id(),
            path: Some("/tmp/a.txt".into()),
            untitled: 0,
            encoding: "utf-8".into(),
            saved_at: 0,
            binary: false,
        };
        assert!(store.save(entry.clone(), "unsaved text", || true).unwrap());
        assert_eq!(store.text(&entry.id).unwrap(), "unsaved text");
        let reopened = Store::open(dir.path()).unwrap();
        assert_eq!(reopened.entries().len(), 1);
        store.remove(&entry.id).unwrap();
        assert!(store.entries().is_empty());
        assert!(!dir.path().join(&entry.id).exists());
        store.purge().unwrap();
    }

    #[test]
    fn binary_drafts_round_trip_raw_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let entry = Entry {
            id: new_id(),
            path: Some("/tmp/image.bin".into()),
            untitled: 0,
            encoding: "binary".into(),
            saved_at: 0,
            binary: false,
        };
        let bytes = vec![0x00, 0xFF, 0x80, b'\n', 0x7F];
        assert!(store.save_bytes(entry.clone(), &bytes, || true).unwrap());
        let reopened = Store::open(dir.path()).unwrap();
        assert!(reopened.entries()[0].binary);
        assert_eq!(reopened.bytes(&entry.id).unwrap(), bytes);
        assert!(reopened.text(&entry.id).is_err());
    }

    #[test]
    fn rejects_bad_ids_and_dead_writes() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let mut entry = Entry {
            id: "../evil".into(),
            path: None,
            untitled: 0,
            encoding: "utf-8".into(),
            saved_at: 0,
            binary: false,
        };
        assert!(!store.save(entry.clone(), "x", || true).unwrap());
        entry.id = new_id();
        assert!(!store.save(entry, "x", || false).unwrap());
        assert!(store.entries().is_empty());
    }
}
