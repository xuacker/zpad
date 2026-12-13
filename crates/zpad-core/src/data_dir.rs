use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Name of the rewrite's data directory. Deliberately separate from the Go
/// ZPad directory: the two apps must not fight over settings, session or
/// drafts.
pub const APP_DIR_NAME: &str = "zpad-rs";

/// Resolves the directory this app keeps its settings, session, drafts,
/// snippets, statistics and logs in.
///
/// `ZPAD_DATA_DIR` wins, which the tests and portable builds use. Otherwise
/// the XDG config directory is used on Linux (`$XDG_CONFIG_HOME/zpad-rs`,
/// normally `~/.config/zpad-rs`), and the platform config directory
/// elsewhere.
pub fn resolve() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("ZPAD_DATA_DIR") {
        let dir = PathBuf::from(dir);
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("create data dir {}", dir.display()))?;
        return Ok(dir);
    }

    let base = if cfg!(target_os = "linux") {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
        })
    } else if cfg!(target_os = "windows") {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else {
        None
    };

    let base = base.unwrap_or_else(|| PathBuf::from("."));
    let dir = base.join(APP_DIR_NAME);
    std::fs::create_dir_all(&dir).with_context(|| format!("create data dir {}", dir.display()))?;
    Ok(dir)
}

/// Opens (and creates) `dir/drafts`.
pub fn drafts_dir(dir: &Path) -> PathBuf {
    dir.join("drafts")
}
