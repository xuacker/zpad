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
    /// Up to four independent panes, indexed by pane id (0..=3). Newer
    /// sessions persist the nested split tree in `layout`; `left`/`right`
    /// stay in sync for older readers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub panes: Vec<PaneState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<LayoutNode>,
}

/// One node of the nested pane split tree. A leaf carries `pane`; a split
/// carries `axis`, `ratio` and two children.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayoutNode {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub axis: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ratio: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first: Option<Box<LayoutNode>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second: Option<Box<LayoutNode>>,
}

impl LayoutNode {
    pub fn leaf(pane: u8) -> Self {
        Self {
            pane: Some(pane),
            axis: None,
            ratio: None,
            first: None,
            second: None,
        }
    }

    pub fn split(axis: &str, ratio: f32, first: LayoutNode, second: LayoutNode) -> Self {
        Self {
            pane: None,
            axis: Some(axis.to_string()),
            ratio: Some(ratio),
            first: Some(Box::new(first)),
            second: Some(Box::new(second)),
        }
    }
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
    /// Collapsed and manual folding regions (Monaco `FoldingStateMemento`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folds: Option<FoldingState>,
}

/// Persisted folded/manual regions for one tab.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FoldingState {
    #[serde(default)]
    pub line_count: u32,
    #[serde(default)]
    pub folded_imports: bool,
    #[serde(default)]
    pub regions: Vec<FoldingRegionState>,
}

/// One persisted folding region (Monaco `ILineMemento`). `checksum` is the
/// engine's hash of the region's second and last lines; a mismatch after an
/// edit makes restore skip the stale region.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FoldingRegionState {
    #[serde(default)]
    pub start_row: u32,
    #[serde(default)]
    pub end_row: u32,
    #[serde(default)]
    pub is_collapsed: bool,
    #[serde(default)]
    pub manual: bool,
    #[serde(default)]
    pub checksum: Option<i32>,
}

/// Keep session folding data bounded like `foldingMaximumRegions`.
pub const MAX_FOLD_REGIONS: usize = 5000;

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
            panes: Vec::new(),
            layout: None,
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
        if self.active_pane > 3 {
            self.active_pane = 0;
        }
        if self.panes.len() > 4 {
            self.panes.truncate(4);
        }
        for pane in &mut self.panes {
            Self::normalize_pane(pane);
        }
        if let Some(layout) = self.layout.take() {
            let mut seen = Vec::new();
            let cleaned = Self::normalize_layout(layout, &mut seen, 0);
            if let Some(cleaned) = cleaned.filter(|_| !seen.is_empty()) {
                self.layout = Some(cleaned);
                if self.panes.len() < 4 {
                    self.panes.resize_with(4, PaneState::default);
                }
            }
        }
        Self::normalize_pane(&mut self.left);
        Self::normalize_pane(&mut self.right);
        if !matches!(self.split.as_deref(), Some("horizontal" | "vertical")) {
            self.split = None;
        }
        if self.layout.is_some() {
            // Newer schema: `panes` and `layout` are authoritative; keep the
            // legacy left/right mirrors normalized without resetting the
            // saved active pane or collapsing splits here.
            self.secondary = -1;
        } else if self.right.tabs.is_empty() {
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
        for tab in &mut pane.tabs {
            if let Some(folds) = tab.folds.as_mut() {
                folds
                    .regions
                    .retain(|region| region.start_row < region.end_row);
                if folds.regions.len() > MAX_FOLD_REGIONS {
                    folds.regions.truncate(MAX_FOLD_REGIONS);
                }
                if folds.regions.is_empty() && !folds.folded_imports {
                    tab.folds = None;
                }
            }
        }
        if pane.tabs.is_empty() {
            pane.active = -1;
        } else if pane.active < 0 || pane.active as usize >= pane.tabs.len() {
            pane.active = pane.tabs.len() as isize - 1;
        }
    }

    fn normalize_layout(node: LayoutNode, seen: &mut Vec<u8>, depth: usize) -> Option<LayoutNode> {
        if depth > 4 || seen.len() >= 4 {
            return None;
        }
        if let Some(pane) = node.pane {
            if pane > 3 || seen.contains(&pane) {
                return None;
            }
            seen.push(pane);
            return Some(LayoutNode::leaf(pane));
        }
        let axis = node.axis.as_deref()?;
        if !matches!(axis, "horizontal" | "vertical") {
            return None;
        }
        let first = Self::normalize_layout(*node.first?, seen, depth + 1)?;
        let second = Self::normalize_layout(*node.second?, seen, depth + 1)?;
        let ratio = node
            .ratio
            .filter(|ratio| ratio.is_finite() && *ratio > 0.0 && *ratio < 1.0)
            .unwrap_or(0.5)
            .clamp(0.2, 0.8);
        Some(LayoutNode::split(axis, ratio, first, second))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_nested_four_pane_layout() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session {
            active_pane: 3,
            panes: vec![
                PaneState {
                    tabs: vec![TabState {
                        path: Some("/tmp/a.txt".into()),
                        ..Default::default()
                    }],
                    active: 0,
                },
                PaneState::default(),
                PaneState {
                    tabs: vec![TabState {
                        path: Some("/tmp/c.txt".into()),
                        ..Default::default()
                    }],
                    active: 0,
                },
                PaneState {
                    tabs: vec![TabState {
                        path: Some("/tmp/d.txt".into()),
                        ..Default::default()
                    }],
                    active: 0,
                },
            ],
            layout: Some(LayoutNode::split(
                "horizontal",
                0.4,
                LayoutNode::split("vertical", 0.5, LayoutNode::leaf(0), LayoutNode::leaf(2)),
                LayoutNode::split("vertical", 0.5, LayoutNode::leaf(1), LayoutNode::leaf(3)),
            )),
            ..Session::default()
        };
        save(dir.path(), &session).unwrap();
        let loaded = load(dir.path());
        assert_eq!(loaded.active_pane, 3);
        assert_eq!(loaded.panes.len(), 4);
        let layout = loaded.layout.unwrap();
        assert_eq!(layout.axis.as_deref(), Some("horizontal"));
        assert_eq!(layout.ratio, Some(0.4));
        let first = layout.first.unwrap();
        assert_eq!(first.first.unwrap().pane, Some(0));
        assert_eq!(first.second.unwrap().pane, Some(2));
        let second = layout.second.unwrap();
        assert_eq!(second.second.unwrap().pane, Some(3));
    }

    #[test]
    fn rejects_invalid_or_duplicate_layout_leaves() {
        let mut session = Session {
            layout: Some(LayoutNode::split(
                "horizontal",
                0.5,
                LayoutNode::leaf(0),
                LayoutNode::leaf(0),
            )),
            ..Session::default()
        };
        session.normalize();
        assert!(session.layout.is_none());
    }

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
    #[test]
    fn folding_state_round_trips_and_normalizes() {
        let dir = tempfile::tempdir().unwrap();
        let folds = FoldingState {
            line_count: 42,
            folded_imports: false,
            regions: vec![
                FoldingRegionState {
                    start_row: 1,
                    end_row: 8,
                    is_collapsed: true,
                    manual: false,
                    checksum: Some(-12345),
                },
                FoldingRegionState {
                    start_row: 4,
                    end_row: 4,
                    is_collapsed: true,
                    manual: true,
                    checksum: None,
                },
                FoldingRegionState {
                    start_row: 10,
                    end_row: 12,
                    is_collapsed: false,
                    manual: true,
                    checksum: Some(7),
                },
            ],
        };
        let session = Session {
            left: PaneState {
                tabs: vec![TabState {
                    path: Some("/tmp/a.rs".into()),
                    folds: Some(folds.clone()),
                    ..Default::default()
                }],
                active: 0,
            },
            ..Session::default()
        };
        save(dir.path(), &session).unwrap();
        let loaded = load(dir.path());
        let saved = loaded.left.tabs[0].folds.as_ref().expect("folds restored");
        assert_eq!(saved.line_count, 42);
        assert_eq!(saved.regions.len(), 2, "single-line region pruned");
        assert_eq!(saved.regions[0].start_row, 1);
        assert_eq!(saved.regions[0].end_row, 8);
        assert!(saved.regions[0].is_collapsed);
        assert_eq!(saved.regions[0].checksum, Some(-12345));
        assert!(saved.regions[1].manual);

        // Empty folds are omitted from the persisted session.
        let mut empty = folds.clone();
        empty.regions.clear();
        let mut pane = PaneState {
            tabs: vec![TabState {
                folds: Some(empty),
                ..Default::default()
            }],
            active: 0,
        };
        Session::normalize_pane(&mut pane);
        assert!(pane.tabs[0].folds.is_none());

        // Huge region lists are capped.
        let mut big = folds;
        big.regions = (0..MAX_FOLD_REGIONS + 10)
            .map(|i| FoldingRegionState {
                start_row: i as u32 * 2,
                end_row: i as u32 * 2 + 1,
                is_collapsed: true,
                manual: false,
                checksum: None,
            })
            .collect();
        let mut pane = PaneState {
            tabs: vec![TabState {
                folds: Some(big),
                ..Default::default()
            }],
            active: 0,
        };
        Session::normalize_pane(&mut pane);
        assert_eq!(
            pane.tabs[0].folds.as_ref().unwrap().regions.len(),
            MAX_FOLD_REGIONS
        );
    }

    #[test]
    fn legacy_tabs_without_folds_load() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            path(dir.path()),
            br#"{"left":{"tabs":[{"path":"/tmp/a.txt","scrollY":4.0}],"active":0}}"#,
        )
        .unwrap();
        let session = load(dir.path());
        assert_eq!(session.left.tabs.len(), 1);
        assert!(session.left.tabs[0].folds.is_none());
        assert_eq!(session.left.tabs[0].scroll_y, 4.0);
    }
}
