//! Stable operation-based diff container for Qem huge files.
//!
//! A diff is a small UTF-8 JSON manifest plus a binary payload of inserted
//! text. Manifest coordinates use Qem text positions (line0, col0 in
//! document text units) and operations are replayed in recorded order from
//! the verified base file. The payload is intentionally binary-friendly and
//! never parses `.qem.editlog`.

use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::atomic;
use crate::transaction::{FileIdentity, sha256_bytes};

pub const QEM_DIFF_FORMAT: &str = "zpad-qem-diff";
pub const QEM_DIFF_VERSION: u32 = 1;
const MAGIC: &[u8; 8] = b"ZPDIFF01";
const HEADER_LEN: usize = 8 + 4 + 8 + 8; // magic, manifest len, payload len, flags/reserved

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffBase {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    pub size: u64,
    pub mtime_ns: u64,
    pub device: u64,
    pub inode: u64,
    pub sample_fnv64: u64,
    pub sha256: String,
    pub encoding: String,
    pub line_ending: String,
}

impl DiffBase {
    pub fn from_identity(
        identity: &FileIdentity,
        path: Option<PathBuf>,
        encoding: impl Into<String>,
        line_ending: impl Into<String>,
    ) -> Result<Self> {
        let sha256 = identity
            .sha256
            .clone()
            .context("diff base identity requires a SHA-256 hash")?;
        Ok(Self {
            path,
            size: identity.size,
            mtime_ns: identity.mtime_ns,
            device: identity.device,
            inode: identity.inode,
            sample_fnv64: identity.sample_fnv64,
            sha256,
            encoding: encoding.into(),
            line_ending: line_ending.into(),
        })
    }

    pub fn identity(&self) -> FileIdentity {
        FileIdentity {
            size: self.size,
            mtime_ns: self.mtime_ns,
            device: self.device,
            inode: self.inode,
            sample_fnv64: self.sample_fnv64,
            sha256: Some(self.sha256.clone()),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffOperation {
    pub start_line: u64,
    pub start_col: u64,
    pub len_chars: u64,
    pub payload_offset: u64,
    pub payload_len: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffManifest {
    pub format: String,
    pub version: u32,
    pub base: DiffBase,
    pub operations: Vec<DiffOperation>,
    pub payload_len: u64,
    pub payload_sha256: String,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QemDiffFile {
    pub manifest: DiffManifest,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QemEditOp {
    pub line0: usize,
    pub col0: usize,
    pub len_chars: usize,
    pub payload: String,
}

impl QemDiffFile {
    pub fn decode_operations(&self) -> Result<Vec<QemEditOp>> {
        let mut ops = Vec::with_capacity(self.manifest.operations.len());
        for op in &self.manifest.operations {
            let start = usize::try_from(op.payload_offset).context("payload offset overflow")?;
            let end = start
                .checked_add(usize::try_from(op.payload_len).context("payload length overflow")?)
                .context("payload range overflow")?;
            let bytes = self
                .payload
                .get(start..end)
                .context("diff operation payload out of bounds")?;
            let payload = String::from_utf8(bytes.to_vec())
                .context("diff operation payload is not valid UTF-8")?;
            ops.push(QemEditOp {
                line0: usize::try_from(op.start_line).context("line position overflow")?,
                col0: usize::try_from(op.start_col).context("column position overflow")?,
                len_chars: usize::try_from(op.len_chars).context("range length overflow")?,
                payload,
            });
        }
        Ok(ops)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// Encodes operations into the binary container. `base` must carry a SHA-256.
pub fn encode_diff(
    base: DiffBase,
    encoding_note: (String, String),
    ops: &[QemEditOp],
) -> Result<Vec<u8>> {
    let (encoding, line_ending) = encoding_note;
    let mut base = base;
    base.encoding = encoding;
    base.line_ending = line_ending;
    let mut payload = Vec::new();
    let mut operations = Vec::with_capacity(ops.len());
    for op in ops {
        let offset = payload.len() as u64;
        let bytes = op.payload.as_bytes();
        payload.extend_from_slice(bytes);
        operations.push(DiffOperation {
            start_line: op.line0 as u64,
            start_col: op.col0 as u64,
            len_chars: op.len_chars as u64,
            payload_offset: offset,
            payload_len: bytes.len() as u64,
        });
    }
    let manifest = DiffManifest {
        format: QEM_DIFF_FORMAT.to_string(),
        version: QEM_DIFF_VERSION,
        base,
        operations,
        payload_len: payload.len() as u64,
        payload_sha256: sha256_bytes(&payload),
        created_at_ms: now_ms(),
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    let mut out = Vec::with_capacity(HEADER_LEN + manifest_bytes.len() + payload.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(manifest_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    out.extend_from_slice(&manifest_bytes);
    out.extend_from_slice(&payload);
    Ok(out)
}

pub fn write_diff(
    path: &Path,
    base: DiffBase,
    encoding_note: (String, String),
    ops: &[QemEditOp],
) -> Result<()> {
    let bytes = encode_diff(base, encoding_note, ops)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    atomic::write_atomic(path, &bytes, 0o644)
        .with_context(|| format!("write diff {}", path.display()))?;
    Ok(())
}

pub fn decode_diff(data: &[u8]) -> Result<QemDiffFile> {
    if data.len() < HEADER_LEN {
        bail!("diff file is too short");
    }
    if &data[..8] != MAGIC {
        bail!("not a ZPad diff file (bad magic)");
    }
    let manifest_len = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
    let payload_len = u64::from_le_bytes(data[12..20].try_into().unwrap()) as usize;
    let flags = u64::from_le_bytes(data[20..28].try_into().unwrap());
    if flags != 0 {
        bail!("unsupported diff flags {flags:#x}");
    }
    let manifest_start = HEADER_LEN;
    let manifest_end = manifest_start
        .checked_add(manifest_len)
        .context("manifest length overflow")?;
    let payload_end = manifest_end
        .checked_add(payload_len)
        .context("payload length overflow")?;
    if payload_end > data.len() {
        bail!("diff file is truncated");
    }
    if payload_end != data.len() {
        bail!("diff file has trailing bytes");
    }
    let manifest: DiffManifest = serde_json::from_slice(&data[manifest_start..manifest_end])
        .context("invalid diff manifest JSON")?;
    if manifest.format != QEM_DIFF_FORMAT {
        bail!("unsupported diff format {}", manifest.format);
    }
    if manifest.version != QEM_DIFF_VERSION {
        bail!("unsupported diff version {}", manifest.version);
    }
    if manifest.payload_len != payload_len as u64 {
        bail!("manifest payload length does not match container");
    }
    let payload = data[manifest_end..payload_end].to_vec();
    if sha256_bytes(&payload) != manifest.payload_sha256 {
        bail!("diff payload checksum mismatch");
    }
    let diff = QemDiffFile { manifest, payload };
    // Validate all operation ranges eagerly so callers can trust them.
    let _ = diff.decode_operations()?;
    Ok(diff)
}

pub fn read_diff(path: &Path) -> Result<QemDiffFile> {
    let data = fs::read(path).with_context(|| format!("read diff {}", path.display()))?;
    decode_diff(&data)
}

/// Reads only the JSON manifest without loading the binary payload. Useful
/// for the Apply Diff dialog preflight before the worker verifies hashes.
pub fn read_manifest(path: &Path) -> Result<DiffManifest> {
    let mut file = File::open(path).with_context(|| format!("open diff {}", path.display()))?;
    let mut header = [0u8; HEADER_LEN];
    file.read_exact(&mut header)
        .with_context(|| format!("read diff header {}", path.display()))?;
    if &header[..8] != MAGIC {
        bail!("not a ZPad diff file (bad magic)");
    }
    let manifest_len = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
    let payload_len = u64::from_le_bytes(header[12..20].try_into().unwrap());
    let flags = u64::from_le_bytes(header[20..28].try_into().unwrap());
    if flags != 0 {
        bail!("unsupported diff flags {flags:#x}");
    }
    let file_len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let expected = u64::from(HEADER_LEN as u32)
        .checked_add(manifest_len as u64)
        .and_then(|value| value.checked_add(payload_len))
        .context("diff length overflow")?;
    if file_len != expected {
        bail!("diff file size does not match header");
    }
    let mut manifest_bytes = vec![0u8; manifest_len];
    file.read_exact(&mut manifest_bytes)
        .context("read diff manifest")?;
    let manifest: DiffManifest =
        serde_json::from_slice(&manifest_bytes).context("invalid diff manifest JSON")?;
    if manifest.format != QEM_DIFF_FORMAT {
        bail!("unsupported diff format {}", manifest.format);
    }
    if manifest.version != QEM_DIFF_VERSION {
        bail!("unsupported diff version {}", manifest.version);
    }
    if manifest.payload_len != payload_len {
        bail!("manifest payload length does not match container");
    }
    Ok(manifest)
}

/// Verifies the base file identity, including full SHA-256.
pub fn verify_base(base: &DiffBase, path: &Path) -> Result<()> {
    base.identity()
        .verify_strong(path)?
        .map_err(|reason| anyhow::anyhow!("diff base does not match: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn base_for(path: &Path, bytes: &[u8]) -> DiffBase {
        fs::write(path, bytes).unwrap();
        let identity = FileIdentity::capture_strong(path).unwrap();
        DiffBase::from_identity(&identity, Some(path.to_path_buf()), "UTF-8", "LF").unwrap()
    }

    #[test]
    fn diff_container_round_trips_and_validates_checksums() {
        let dir = tempfile::tempdir().unwrap();
        let base_path = dir.path().join("base.txt");
        let base = base_for(&base_path, b"hello world\nsecond line\n");
        let ops = vec![
            QemEditOp {
                line0: 0,
                col0: 0,
                len_chars: 0,
                payload: ">> ".into(),
            },
            QemEditOp {
                line0: 1,
                col0: 0,
                len_chars: 6,
                payload: "SECOND".into(),
            },
        ];
        let diff_path = dir.path().join("base.txt.zpad-diff");
        write_diff(
            &diff_path,
            base.clone(),
            ("UTF-8".into(), "LF".into()),
            &ops,
        )
        .unwrap();
        let decoded = read_diff(&diff_path).unwrap();
        assert_eq!(decoded.manifest.base, base);
        assert_eq!(decoded.decode_operations().unwrap(), ops);
        verify_base(&decoded.manifest.base, &base_path).unwrap();

        let mut bytes = fs::read(&diff_path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        assert!(decode_diff(&bytes).is_err());
    }

    #[test]
    fn diff_rejects_wrong_base_and_non_utf8_payload() {
        let dir = tempfile::tempdir().unwrap();
        let base_path = dir.path().join("base.txt");
        let base = base_for(&base_path, b"original");
        fs::write(&base_path, b"modified").unwrap();
        assert!(verify_base(&base, &base_path).is_err());

        let mut payload = Vec::new();
        payload.extend_from_slice(b"ok");
        let manifest = DiffManifest {
            format: QEM_DIFF_FORMAT.into(),
            version: QEM_DIFF_VERSION,
            base: base.clone(),
            operations: vec![DiffOperation {
                start_line: 0,
                start_col: 0,
                len_chars: 0,
                payload_offset: 0,
                payload_len: 3,
            }],
            payload_len: 3,
            payload_sha256: sha256_bytes(b"ok\xff"),
            created_at_ms: 0,
        };
        payload.push(0xff);
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&(manifest_bytes.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        bytes.extend_from_slice(&0u64.to_le_bytes());
        bytes.extend_from_slice(&manifest_bytes);
        bytes.extend_from_slice(&payload);
        assert!(decode_diff(&bytes).is_err());
    }
}
