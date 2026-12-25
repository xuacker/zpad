//! Snippets: grouped text templates stored in `snippets.json`.
//!
//! The schema is this rewrite's own and deliberately independent from the Go
//! version's snippet store. Loading and saving repair whatever a hand edit or
//! an older build left behind: names, prefixes and descriptions are trimmed,
//! names and prefixes are truncated, empty snippets are dropped, and both
//! the group/snippet counts and the body size are capped.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::atomic::write_atomic;

pub const FILE_NAME: &str = "snippets.json";
pub const SCHEMA_VERSION: u32 = 1;

pub const MAX_GROUPS: usize = 100;
pub const MAX_SNIPPETS_PER_GROUP: usize = 50;
pub const MAX_NAME_CHARS: usize = 40;
pub const MAX_PREFIX_CHARS: usize = 40;
pub const MAX_BODY_BYTES: usize = 8192;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Snippet {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub description: String,
}

impl Snippet {
    pub fn new(
        name: impl Into<String>,
        prefix: impl Into<String>,
        body: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            prefix: prefix.into(),
            body: body.into(),
            description: description.into(),
        }
    }

    /// Trims the editable fields and enforces the name, prefix and body
    /// limits. A snippet with an empty name or a blank body is not valid and
    /// the store drops it.
    pub fn normalize(&mut self) {
        self.name = truncate_chars(self.name.trim(), MAX_NAME_CHARS);
        self.prefix = truncate_chars(self.prefix.trim(), MAX_PREFIX_CHARS);
        self.description = self.description.trim().to_string();
        self.body = truncate_bytes(&self.body, MAX_BODY_BYTES);
    }

    pub fn is_valid(&self) -> bool {
        !self.name.is_empty() && !self.body.trim().is_empty()
    }

    fn matches(&self, query_lower: &str) -> bool {
        self.name.to_lowercase().contains(query_lower)
            || self.prefix.to_lowercase().contains(query_lower)
            || self.description.to_lowercase().contains(query_lower)
            || self.body.to_lowercase().contains(query_lower)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SnippetGroup {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub snippets: Vec<Snippet>,
}

impl SnippetGroup {
    /// Trims the group name, repairs every snippet, drops invalid ones and
    /// caps the group size.
    pub fn normalize(&mut self) {
        self.name = self.name.trim().to_string();
        for snippet in &mut self.snippets {
            snippet.normalize();
        }
        self.snippets.retain(Snippet::is_valid);
        self.snippets.truncate(MAX_SNIPPETS_PER_GROUP);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SnippetStore {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub groups: Vec<SnippetGroup>,
}

impl Default for SnippetStore {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            groups: Vec::new(),
        }
    }
}

impl SnippetStore {
    /// Repairs every group and caps the number of groups.
    pub fn normalize(&mut self) {
        if self.schema_version == 0 {
            self.schema_version = SCHEMA_VERSION;
        }
        self.groups.truncate(MAX_GROUPS);
        for group in &mut self.groups {
            group.normalize();
        }
    }

    /// Every snippet with its group and in-group indexes, in display order.
    pub fn flatten(&self) -> Vec<(usize, usize, &Snippet)> {
        self.groups
            .iter()
            .enumerate()
            .flat_map(|(group_index, group)| {
                group
                    .snippets
                    .iter()
                    .enumerate()
                    .map(move |(snippet_index, snippet)| (group_index, snippet_index, snippet))
            })
            .collect()
    }

    /// Case-insensitive substring search over name, prefix, description and
    /// body. A blank query returns every snippet.
    pub fn find(&self, query: &str) -> Vec<(usize, usize, &Snippet)> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return self.flatten();
        }
        self.flatten()
            .into_iter()
            .filter(|(_, _, snippet)| snippet.matches(&query))
            .collect()
    }

    /// Appends a repaired group, returning its index. Fails at the group cap.
    pub fn insert_group(&mut self, mut group: SnippetGroup) -> Option<usize> {
        if self.groups.len() >= MAX_GROUPS {
            return None;
        }
        group.normalize();
        self.groups.push(group);
        Some(self.groups.len() - 1)
    }

    /// Removes the group at `index`, returning it when it existed.
    pub fn remove_group(&mut self, index: usize) -> Option<SnippetGroup> {
        if index >= self.groups.len() {
            return None;
        }
        Some(self.groups.remove(index))
    }

    /// Appends a repaired snippet to `group_index`, returning its in-group
    /// index. Invalid snippets and a full group are rejected.
    pub fn insert_snippet(&mut self, group_index: usize, mut snippet: Snippet) -> Option<usize> {
        let group = self.groups.get_mut(group_index)?;
        if group.snippets.len() >= MAX_SNIPPETS_PER_GROUP {
            return None;
        }
        snippet.normalize();
        if !snippet.is_valid() {
            return None;
        }
        group.snippets.push(snippet);
        Some(group.snippets.len() - 1)
    }

    /// Removes the snippet at `snippet_index` in `group_index`.
    pub fn remove_snippet(&mut self, group_index: usize, snippet_index: usize) -> Option<Snippet> {
        let group = self.groups.get_mut(group_index)?;
        if snippet_index >= group.snippets.len() {
            return None;
        }
        Some(group.snippets.remove(snippet_index))
    }
}

/// A few useful starters so a first launch has something to show. Users can
/// edit or delete all of them.
pub fn default_store() -> SnippetStore {
    let mut store = SnippetStore {
        schema_version: SCHEMA_VERSION,
        groups: vec![
            SnippetGroup {
                name: "Code".into(),
                snippets: vec![
                    Snippet::new(
                        "Function",
                        "fn",
                        "function ${1:name}(${2:args}) {\n\t$0\n}",
                        "Function declaration",
                    ),
                    Snippet::new(
                        "For Loop",
                        "for",
                        "for (const ${1:item} of ${2:items}) {\n\t$0\n}",
                        "Iterate over a collection",
                    ),
                    Snippet::new(
                        "If Statement",
                        "if",
                        "if (${1:condition}) {\n\t$0\n}",
                        "Conditional block",
                    ),
                    Snippet::new(
                        "Log",
                        "log",
                        "console.log(${1:value});",
                        "Print a value to the console",
                    ),
                ],
            },
            SnippetGroup {
                name: "Markdown".into(),
                snippets: vec![Snippet::new(
                    "Todo",
                    "todo",
                    "- [ ] ${1:task}",
                    "Markdown task list item",
                )],
            },
        ],
    };
    store.normalize();
    store
}

/// The snippet file inside `dir`.
pub fn path(dir: &Path) -> PathBuf {
    dir.join(FILE_NAME)
}

/// The in-memory snippet store plus the directory its file lives in.
/// The in-memory snippet store plus the directory its file lives in.
///
/// Cloning is cheap enough to hand a consistent snapshot to the persistence
/// worker while the UI keeps editing its own copy.
#[derive(Clone, Debug)]
pub struct Store {
    dir: PathBuf,
    data: SnippetStore,
}

impl Store {
    /// An empty store rooted at `dir`, for callers that cannot create the
    /// directory yet. `save` will create it.
    pub fn empty(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            data: SnippetStore::default(),
        }
    }

    /// Loads and repairs `dir/snippets.json`. A missing or unreadable file
    /// yields an empty store; a malformed file is kept as
    /// `snippets.json.bak` so a hand edit cannot stop the app from starting.
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)
            .with_context(|| format!("create snippets dir {}", dir.display()))?;
        let path = path(dir);
        let mut data = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<SnippetStore>(&bytes) {
                Ok(data) => data,
                Err(err) => {
                    tracing::warn!(
                        path = %path.display(),
                        %err,
                        "invalid snippets, using an empty store"
                    );
                    let _ = fs::write(path.with_extension("json.bak"), &bytes);
                    SnippetStore::default()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => SnippetStore::default(),
            Err(err) => {
                tracing::warn!(path = %path.display(), %err, "cannot read snippets");
                SnippetStore::default()
            }
        };
        data.normalize();
        Ok(Self {
            dir: dir.to_path_buf(),
            data,
        })
    }

    /// Repairs the store and writes it atomically with private permissions.
    pub fn save(&mut self) -> Result<()> {
        self.data.normalize();
        let mut data = serde_json::to_vec_pretty(&self.data).context("serialize snippets")?;
        data.push(b'\n');
        write_atomic(&path(&self.dir), &data, 0o600)
    }

    pub fn store(&self) -> &SnippetStore {
        &self.data
    }

    pub fn groups(&self) -> &[SnippetGroup] {
        &self.data.groups
    }

    pub fn groups_mut(&mut self) -> &mut Vec<SnippetGroup> {
        &mut self.data.groups
    }

    pub fn flatten(&self) -> Vec<(usize, usize, &Snippet)> {
        self.data.flatten()
    }

    pub fn find(&self, query: &str) -> Vec<(usize, usize, &Snippet)> {
        self.data.find(query)
    }

    pub fn insert_group(&mut self, group: SnippetGroup) -> Option<usize> {
        self.data.insert_group(group)
    }

    pub fn remove_group(&mut self, index: usize) -> Option<SnippetGroup> {
        self.data.remove_group(index)
    }

    pub fn insert_snippet(&mut self, group_index: usize, snippet: Snippet) -> Option<usize> {
        self.data.insert_snippet(group_index, snippet)
    }

    pub fn remove_snippet(&mut self, group_index: usize, snippet_index: usize) -> Option<Snippet> {
        self.data.remove_snippet(group_index, snippet_index)
    }
}

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

/// Keeps at most `max` characters, counting characters rather than bytes so
/// a multi-byte name never ends mid-codepoint.
fn truncate_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

/// Keeps at most `max` bytes without splitting a UTF-8 codepoint.
fn truncate_bytes(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_string();
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_is_an_empty_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(store.store().schema_version, SCHEMA_VERSION);
        assert!(store.groups().is_empty());
        assert!(store.flatten().is_empty());
        assert!(!path(dir.path()).exists());
    }

    #[test]
    fn save_and_reload_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let group = SnippetGroup {
            name: "Rust".into(),
            snippets: vec![Snippet::new(
                "Print",
                "println",
                "println!(\"{}\", ${1:value});",
                "Print a line",
            )],
        };
        assert_eq!(store.insert_group(group), Some(0));
        assert_eq!(
            store.insert_snippet(
                0,
                Snippet::new("Main", "main", "fn main() {\n\t$0\n}", "Entry point"),
            ),
            Some(1)
        );
        store.save().unwrap();

        let reopened = Store::open(dir.path()).unwrap();
        assert_eq!(reopened.store(), store.store());
        assert_eq!(reopened.groups()[0].snippets.len(), 2);
        let flattened = reopened.flatten();
        assert_eq!((flattened[0].0, flattened[0].1), (0, 0));
        assert_eq!((flattened[1].0, flattened[1].1), (0, 1));
        assert_eq!(flattened[1].2.name, "Main");
        assert!(
            reopened
                .find("PRINTLN")
                .iter()
                .any(|(_, _, hit)| hit.name == "Print")
        );

        let raw = fs::read_to_string(path(dir.path())).unwrap();
        assert!(raw.contains("\"schemaVersion\": 1"));
    }

    #[test]
    fn load_repairs_oversized_empty_and_extra_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mut groups: Vec<SnippetGroup> = (0..(MAX_GROUPS + 2))
            .map(|index| SnippetGroup {
                name: format!("Group {index}"),
                snippets: Vec::new(),
            })
            .collect();
        let mut snippets: Vec<Snippet> = (0..(MAX_SNIPPETS_PER_GROUP + 2))
            .map(|index| Snippet::new(format!("Snippet {index}"), format!("p{index}"), "body", ""))
            .collect();
        snippets[0].name = "n".repeat(MAX_NAME_CHARS + 10);
        snippets[0].prefix = "p".repeat(MAX_PREFIX_CHARS + 10);
        snippets[0].body = "x".repeat(MAX_BODY_BYTES + 10);
        snippets.push(Snippet::new("", "empty-name", "body", ""));
        snippets.push(Snippet::new("Blank body", "blank", "  \n\t", ""));
        groups[0].snippets = snippets;
        groups[1].snippets = vec![Snippet::new("Unicode", "u", "é".repeat(5000), "")];

        let raw = serde_json::to_vec(&SnippetStore {
            schema_version: 0,
            groups,
        })
        .unwrap();
        fs::write(path(dir.path()), raw).unwrap();

        let store = Store::open(dir.path()).unwrap();
        let data = store.store();
        assert_eq!(data.schema_version, SCHEMA_VERSION);
        assert_eq!(data.groups.len(), MAX_GROUPS);
        assert_eq!(data.groups[0].snippets.len(), MAX_SNIPPETS_PER_GROUP);

        let first = &data.groups[0].snippets[0];
        assert_eq!(first.name.chars().count(), MAX_NAME_CHARS);
        assert_eq!(first.prefix.chars().count(), MAX_PREFIX_CHARS);
        assert_eq!(first.body.len(), MAX_BODY_BYTES);
        assert!(first.is_valid());

        let unicode = &data.groups[1].snippets[0];
        assert!(unicode.body.len() <= MAX_BODY_BYTES);
        assert_eq!(unicode.body.len(), MAX_BODY_BYTES);
        assert_eq!(unicode.body.chars().count(), MAX_BODY_BYTES / 2);
        assert!(unicode.body.chars().all(|character| character == 'é'));
    }

    #[test]
    fn save_normalizes_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        assert_eq!(
            store.insert_group(SnippetGroup {
                name: "  Rust  ".into(),
                snippets: Vec::new(),
            }),
            Some(0)
        );
        store.groups_mut()[0].snippets.push(Snippet {
            name: "x".repeat(MAX_NAME_CHARS + 3),
            prefix: String::new(),
            body: "ok".into(),
            description: String::new(),
        });
        store.groups_mut()[0]
            .snippets
            .push(Snippet::new("", "dropped", "body", ""));
        store.save().unwrap();

        let saved: SnippetStore =
            serde_json::from_slice(&fs::read(path(dir.path())).unwrap()).unwrap();
        assert_eq!(saved.groups[0].name, "Rust");
        assert_eq!(saved.groups[0].snippets.len(), 1);
        assert_eq!(
            saved.groups[0].snippets[0].name.chars().count(),
            MAX_NAME_CHARS
        );
    }

    #[test]
    fn find_matches_prefix_name_and_body_case_insensitively() {
        let store = default_store();
        let hits = store.find("FN");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].2.name, "Function");
        assert_eq!(hits[0].2.prefix, "fn");

        let hits = store.find("for loop");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].2.prefix, "for");

        let hits = store.find("CONSOLE");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].2.prefix, "log");

        let hits = store.find("TASK LIST");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].2.name, "Todo");

        assert_eq!(store.find("   ").len(), store.flatten().len());
        assert!(store.find("no such snippet").is_empty());
    }

    #[test]
    fn default_store_has_grouped_starters() {
        let store = default_store();
        assert_eq!(store.schema_version, SCHEMA_VERSION);
        assert!(!store.groups.is_empty());
        let prefixes: Vec<&str> = store
            .flatten()
            .iter()
            .map(|(_, _, snippet)| snippet.prefix.as_str())
            .collect();
        for expected in ["fn", "for", "if", "log", "todo"] {
            assert!(prefixes.contains(&expected), "missing starter {expected}");
        }
    }

    #[test]
    fn caps_are_enforced_on_insert() {
        let mut store = SnippetStore::default();
        for index in 0..MAX_GROUPS {
            let group = SnippetGroup {
                name: format!("Group {index}"),
                snippets: Vec::new(),
            };
            assert_eq!(store.insert_group(group), Some(index));
        }
        assert_eq!(
            store.insert_group(SnippetGroup {
                name: "Overflow".into(),
                snippets: Vec::new(),
            }),
            None
        );
        assert_eq!(store.groups.len(), MAX_GROUPS);

        for index in 0..MAX_SNIPPETS_PER_GROUP {
            let snippet = Snippet::new(format!("Snippet {index}"), "p", "body", "");
            assert_eq!(store.insert_snippet(0, snippet), Some(index));
        }
        assert_eq!(
            store.insert_snippet(0, Snippet::new("Overflow", "p", "body", "")),
            None
        );
        assert_eq!(store.groups[0].snippets.len(), MAX_SNIPPETS_PER_GROUP);
        assert_eq!(
            store.insert_snippet(1, Snippet::new("", "p", "body", "")),
            None
        );
        assert_eq!(
            store.insert_snippet(MAX_GROUPS, Snippet::new("Missing", "p", "body", "")),
            None
        );

        let removed = store.remove_snippet(0, 0).unwrap();
        assert_eq!(removed.name, "Snippet 0");
        assert_eq!(store.groups[0].snippets.len(), MAX_SNIPPETS_PER_GROUP - 1);
        assert!(store.remove_snippet(0, MAX_SNIPPETS_PER_GROUP).is_none());

        let removed = store.remove_group(0).unwrap();
        assert_eq!(removed.name, "Group 0");
        assert_eq!(store.groups.len(), MAX_GROUPS - 1);
        assert!(store.remove_group(MAX_GROUPS).is_none());
    }

    #[test]
    fn corrupt_file_is_backed_up() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(path(dir.path()), b"{not json").unwrap();
        let store = Store::open(dir.path()).unwrap();
        assert!(store.groups().is_empty());
        assert!(dir.path().join("snippets.json.bak").exists());
    }

    #[cfg(unix)]
    #[test]
    fn saved_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.save().unwrap();
        let mode = fs::metadata(path(dir.path())).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
