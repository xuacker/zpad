use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::atomic::write_atomic;

pub const FILE_NAME: &str = "session.json";
pub const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    #[serde(default = "schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub root: Option<String>,
    #[serde(default)]
    pub active_pane: u8,
    #[serde(default)]
    pub sidebar_open: bool,
    #[serde(default = "default_sidebar_width")]
    pub sidebar_width: f32,
    #[serde(default)]
    pub split: Option<String>,
    #[serde(default)]
    pub secondary: isize,
    #[serde(default = "default_split_ratio")]
    pub split_ratio: f32,
    #[serde(default)]
    pub left: PaneState,
    #[serde(default)]
    pub right: PaneState,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneState {
    #[serde(default)]
    pub tabs: Vec<TabState>,
    #[serde(default)]
    pub active: isize,
}

impl Default for PaneState {
    fn default() -> Self {
        Self {
            tabs: Vec::new(),
            active: -1,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TabState {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub scroll_y: f32,
    #[serde(default)]
    pub untitled: u32,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub encoding: Option<String>,
    #[serde(default)]
    pub draft: Option<String>,
    #[serde(default)]
    pub pinned: bool,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            root: None,
            active_pane: 0,
            sidebar_open: false,
            sidebar_width: default_sidebar_width(),
            split: None,
            secondary: -1,
            split_ratio: default_split_ratio(),
            left: PaneState::default(),
            right: PaneState::default(),
        }
    }
}

fn schema_version() -> u32 {
    SCHEMA_VERSION
}

fn default_sidebar_width() -> f32 {
    240.0
}

fn default_split_ratio() -> f32 {
    0.5
}

pub fn path(dir: &Path) -> PathBuf {
    dir.join(FILE_NAME)
}

pub fn exists(dir: &Path) -> bool {
    path(dir).exists()
}

/// Loads the last session, returning defaults when the file is missing or
/// corrupt. A corrupt file is kept as `session.json.bak`.
pub fn load(dir: &Path) -> Session {
    let path = path(dir);
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(_) => return Session::default(),
    };
    match serde_json::from_slice::<Session>(&data) {
        Ok(mut session) => {
            session.normalize();
            session
        }
        Err(err) => {
            tracing::warn!(path = %path.display(), %err, "invalid session, using defaults");
            let _ = fs::write(path.with_extension("json.bak"), &data);
            Session::default()
        }
    }
}

pub fn save(dir: &Path, session: &Session) -> Result<()> {
    let mut session = session.clone();
    session.normalize();
    let mut data = serde_json::to_vec_pretty(&session).context("serialize session")?;
    data.push(b'\n');
    write_atomic(&path(dir), &data, 0o600)
}

impl Session {
    pub fn normalize(&mut self) {
        if self.schema_version == 0 {
            self.schema_version = SCHEMA_VERSION;
        }
        if self.sidebar_width <= 0.0 {
            self.sidebar_width = default_sidebar_width();
        }
        if !self.split_ratio.is_finite() || self.split_ratio <= 0.0 || self.split_ratio >= 1.0 {
            self.split_ratio = default_split_ratio();
        } else {
            self.split_ratio = self.split_ratio.clamp(0.2, 0.8);
        }
        if self.active_pane > 1 {
            self.active_pane = 0;
        }
        Self::normalize_pane(&mut self.left);
        Self::normalize_pane(&mut self.right);
        if !matches!(self.split.as_deref(), Some("horizontal" | "vertical")) {
            self.split = None;
        }
        if self.right.tabs.is_empty() {
            // Older sessions stored one shared tab list and a `secondary`
            // index into it. They are still accepted: the app duplicates the
            // referenced tab into the right pane while restoring.
            if self.split.is_some() && self.left.tabs.len() >= 2 {
                if self.secondary < 0
                    || self.secondary as usize >= self.left.tabs.len()
                    || self.secondary == self.left.active
                {
                    self.secondary = (0..self.left.tabs.len())
                        .find(|index| *index as isize != self.left.active)
                        .map(|index| index as isize)
                        .unwrap_or(-1);
                }
                if self.secondary < 0 {
                    self.split = None;
                }
            } else {
                self.split = None;
                self.secondary = -1;
            }
            if self.split.is_none() {
                self.active_pane = 0;
            }
        } else {
            // Independent panes: the split is defined by the right pane's
            // own tab list, not by an index into the left one.
            if self.split.is_none() {
                self.split = Some("horizontal".into());
            }
            self.secondary = -1;
        }
    }

    fn normalize_pane(pane: &mut PaneState) {
        if pane.tabs.is_empty() {
            pane.active = -1;
        } else if pane.active < 0 || pane.active as usize >= pane.tabs.len() {
            pane.active = pane.tabs.len() as isize - 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_is_default() {
        let dir = tempfile::tempdir().unwrap();
        let session = load(dir.path());
        assert!(session.left.tabs.is_empty());
        assert_eq!(session.left.active, -1);
    }

    #[test]
    fn round_trips_tabs_and_clamps_active() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session {
            left: PaneState {
                tabs: vec![TabState {
                    path: Some("/tmp/a.txt".into()),
                    scroll_y: 12.5,
                    ..Default::default()
                }],
                active: 9,
            },
            right: PaneState {
                tabs: Vec::new(),
                active: 3,
            },
            ..Session::default()
        };
        save(dir.path(), &session).unwrap();
        let loaded = load(dir.path());
        assert_eq!(loaded.left.active, 0);
        assert_eq!(loaded.right.active, -1);
        assert_eq!(loaded.left.tabs[0].scroll_y, 12.5);
    }

    #[test]
    fn split_state_is_normalized_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let tab = || TabState {
            path: Some("/tmp/a.txt".into()),
            ..Default::default()
        };
        let session = Session {
            left: PaneState {
                tabs: vec![tab(), tab()],
                active: 0,
            },
            split: Some("vertical".into()),
            secondary: 1,
            split_ratio: 0.65,
            ..Session::default()
        };
        save(dir.path(), &session).unwrap();
        let loaded = load(dir.path());
        assert_eq!(loaded.split.as_deref(), Some("vertical"));
        assert_eq!(loaded.secondary, 1);
        assert!((loaded.split_ratio - 0.65).abs() < f32::EPSILON);
        let mut invalid = loaded.clone();
        invalid.secondary = 0;
        invalid.normalize();
        assert_eq!(invalid.secondary, 1);
        let mut no_split = loaded.clone();
        no_split.left.tabs.truncate(1);
        no_split.normalize();
        assert!(no_split.split.is_none());
        assert_eq!(no_split.secondary, -1);
    }

    #[test]
    fn independent_pane_tabs_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let tab = |path: &str| TabState {
            path: Some(path.into()),
            ..Default::default()
        };
        let session = Session {
            left: PaneState {
                tabs: vec![tab("/tmp/a.txt")],
                active: 0,
            },
            right: PaneState {
                tabs: vec![tab("/tmp/b.txt"), tab("/tmp/c.txt")],
                active: 1,
            },
            split: Some("vertical".into()),
            active_pane: 1,
            split_ratio: 0.4,
            ..Session::default()
        };
        save(dir.path(), &session).unwrap();
        let loaded = load(dir.path());
        assert_eq!(loaded.split.as_deref(), Some("vertical"));
        assert_eq!(loaded.active_pane, 1);
        assert_eq!(loaded.left.tabs.len(), 1);
        assert_eq!(loaded.right.tabs.len(), 2);
        assert_eq!(loaded.right.active, 1);
        assert_eq!(loaded.secondary, -1);

        // A right pane with tabs always implies a split, even if the axis
        // field is missing, and activePane stays in range.
        let mut repaired = loaded.clone();
        repaired.split = None;
        repaired.active_pane = 9;
        repaired.normalize();
        assert_eq!(repaired.split.as_deref(), Some("horizontal"));
        assert_eq!(repaired.active_pane, 0);
    }

    #[test]
    fn corrupt_file_is_backed_up() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(path(dir.path()), b"{oops").unwrap();
        let session = load(dir.path());
        assert!(session.left.tabs.is_empty());
        assert!(dir.path().join("session.json.bak").exists());
    }
}
