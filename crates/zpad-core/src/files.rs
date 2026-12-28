use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

/// Maximum directory entries read for one folder. Huge folders (build output,
/// caches, node_modules) keep a bounded snapshot and show a truncation row.
pub const MAX_TREE_DIR_ENTRIES: usize = 4096;

/// One directory entry in an immutable tree snapshot.
#[derive(Debug, Clone)]
pub struct TreeEntry {
    pub path: PathBuf,
    pub name: Arc<str>,
    pub is_dir: bool,
}

/// The sorted, bounded listing read for one directory.
#[derive(Debug, Clone, Default)]
pub struct DirListing {
    pub entries: Vec<TreeEntry>,
    pub truncated: bool,
}

/// Reads one directory off the UI thread. The caller merges the result into an
/// immutable [`Tree`] snapshot with [`Tree::with_listing`].
pub fn read_dir_entries(dir: &Path, show_hidden: bool) -> DirListing {
    let mut entries = Vec::new();
    let mut truncated = false;
    if let Ok(read) = std::fs::read_dir(dir) {
        for entry in read.flatten() {
            if entries.len() >= MAX_TREE_DIR_ENTRIES {
                truncated = true;
                break;
            }
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            if matches!(
                name.as_ref(),
                ".DS_Store" | ".git" | ".mygo" | "node_modules"
            ) {
                continue;
            }
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            entries.push(TreeEntry {
                path,
                name: Arc::from(name.as_ref()),
                is_dir,
            });
        }
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| compare_names(&a.path, &b.path))
    });
    DirListing { entries, truncated }
}

/// Builds a directory listing from remote entries (name, is_dir) using the
/// same hidden/noise filtering, natural sort order and cap as
/// [`read_dir_entries`]. Paths are formed by joining `parent` (a synthetic
/// remote URI path in the app) with each name.
pub fn remote_listing(parent: &Path, raw: Vec<(String, bool)>, show_hidden: bool) -> DirListing {
    let mut entries = Vec::new();
    let mut truncated = false;
    for (name, is_dir) in raw {
        if entries.len() >= MAX_TREE_DIR_ENTRIES {
            truncated = true;
            break;
        }
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        if matches!(
            name.as_str(),
            ".DS_Store" | ".git" | ".mygo" | "node_modules"
        ) {
            continue;
        }
        let path = parent.join(&name);
        entries.push(TreeEntry {
            path,
            name: Arc::from(name.as_str()),
            is_dir,
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| compare_names(&a.path, &b.path))
    });
    DirListing { entries, truncated }
}

/// Immutable snapshot of the folders the sidebar has read. Directory reads
/// happen on a background worker; each arrived listing produces a new
/// revision with [`Tree::with_listing`], leaving the previous rows visible
/// until the replacement is ready.
#[derive(Debug, Clone)]
pub struct Tree {
    root: PathBuf,
    show_hidden: bool,
    revision: u64,
    children: HashMap<PathBuf, Rc<[TreeEntry]>>,
    truncated: HashSet<PathBuf>,
}

impl Tree {
    pub fn new(root: impl Into<PathBuf>, show_hidden: bool) -> Self {
        Self {
            root: root.into(),
            show_hidden,
            revision: 0,
            children: HashMap::new(),
            truncated: HashSet::new(),
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn show_hidden(&self) -> bool {
        self.show_hidden
    }

    pub fn name(&self) -> String {
        self.root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.root.display().to_string())
    }

    /// The cached listing for `dir`, or `None` while its background read is
    /// still pending.
    pub fn children(&self, dir: &Path) -> Option<&Rc<[TreeEntry]>> {
        self.children.get(dir)
    }

    pub fn is_truncated(&self, dir: &Path) -> bool {
        self.truncated.contains(dir)
    }

    /// Returns a new snapshot with one directory listing replaced. The old
    /// snapshot stays intact for any in-flight render.
    pub fn with_listing(&self, dir: PathBuf, listing: DirListing) -> Self {
        let mut next = self.clone();
        next.revision = self.revision.wrapping_add(1);
        next.children
            .insert(dir.clone(), Rc::from(listing.entries.into_boxed_slice()));
        if listing.truncated {
            next.truncated.insert(dir);
        } else {
            next.truncated.remove(&dir);
        }
        next
    }
}

/// Natural, case-insensitive name order: digit runs compare by value
/// (`2` before `02`), letters by lower-case, with an exact-case tie-break
/// that puts the lower-case name first.
fn compare_names(a: &Path, b: &Path) -> std::cmp::Ordering {
    let a = a.file_name().unwrap_or_default().to_string_lossy();
    let b = b.file_name().unwrap_or_default().to_string_lossy();
    compare_strings(&a, &b)
}

fn compare_strings(a: &str, b: &str) -> std::cmp::Ordering {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let (an, ni) = number_run(&a, i);
            let (bn, nj) = number_run(&b, j);
            match an.cmp(&bn) {
                std::cmp::Ordering::Equal => {
                    match (ni - i).cmp(&(nj - j)) {
                        std::cmp::Ordering::Equal => {}
                        order => return order,
                    }
                    i = ni;
                    j = nj;
                }
                order => return order,
            }
            continue;
        }
        let al = a[i].to_ascii_lowercase();
        let bl = b[j].to_ascii_lowercase();
        match al.cmp(&bl) {
            std::cmp::Ordering::Equal => {
                i += 1;
                j += 1;
            }
            order => return order,
        }
    }
    match (i == a.len(), j == b.len()) {
        (true, true) => a.cmp(&b),
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        (false, false) => unreachable!(),
    }
}

fn number_run(chars: &[char], start: usize) -> (u128, usize) {
    let mut end = start;
    while end < chars.len() && chars[end].is_ascii_digit() {
        end += 1;
    }
    let digits: String = chars[start..end].iter().collect();
    (digits.parse::<u128>().unwrap_or(0), end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order_and_dirs_first() {
        assert_eq!(compare_strings("2", "02"), std::cmp::Ordering::Less);
        assert_eq!(compare_strings("a2", "a10"), std::cmp::Ordering::Less);
        assert_eq!(compare_strings("B", "a"), std::cmp::Ordering::Greater);
        assert_eq!(compare_strings("a", "A"), std::cmp::Ordering::Greater);
    }

    #[test]
    fn reads_lazily_and_skips_noise() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.path().join("README.md"), "# hi").unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".hidden"), "x").unwrap();
        let roots = read_dir_entries(dir.path(), false);
        let names: Vec<&str> = roots
            .entries
            .iter()
            .map(|entry| entry.name.as_ref())
            .collect();
        assert_eq!(names, vec!["src", "README.md"]);
        assert!(roots.entries[0].is_dir);
        let tree = Tree::new(dir.path(), false).with_listing(dir.path().to_path_buf(), roots);
        assert_eq!(tree.revision(), 1);
        let listed = tree.children(dir.path()).expect("root listing");
        let children = read_dir_entries(&listed[0].path, false);
        assert_eq!(children.entries.len(), 1);
        assert_eq!(children.entries[0].name.as_ref(), "main.rs");
        let hidden = read_dir_entries(dir.path(), true);
        assert!(
            hidden
                .entries
                .iter()
                .any(|entry| entry.name.as_ref() == ".hidden")
        );
        assert!(
            !hidden
                .entries
                .iter()
                .any(|entry| entry.name.as_ref() == ".git")
        );
    }

    #[test]
    fn listing_caps_large_directories_and_records_truncation() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..(MAX_TREE_DIR_ENTRIES + 8) {
            std::fs::write(dir.path().join(format!("f{index:05}.txt")), "x").unwrap();
        }
        let listing = read_dir_entries(dir.path(), false);
        assert!(listing.truncated);
        assert_eq!(listing.entries.len(), MAX_TREE_DIR_ENTRIES);
        let tree = Tree::new(dir.path(), false).with_listing(dir.path().to_path_buf(), listing);
        assert!(tree.is_truncated(dir.path()));
        let replacement = DirListing::default();
        let next = tree.with_listing(dir.path().to_path_buf(), replacement);
        assert_eq!(next.revision(), 2);
        assert!(!next.is_truncated(dir.path()));
        assert_eq!(next.children(dir.path()).map(|c| c.len()), Some(0));
        // The previous snapshot remains usable while a refresh is in flight.
        assert!(tree.is_truncated(dir.path()));
        assert_eq!(
            tree.children(dir.path()).map(|c| c.len()),
            Some(MAX_TREE_DIR_ENTRIES)
        );
    }
}

/// Copies a file, directory tree or symlink. Destination must not already
/// exist. File permission bits and symlink targets are preserved; directory
/// permissions are applied after their children have been created.
pub fn copy_path(source: &Path, dest: &Path) -> Result<(), String> {
    if std::fs::symlink_metadata(dest).is_ok() {
        return Err(format!("{} already exists", dest.display()));
    }
    copy_inner(source, dest)
}

fn copy_inner(source: &Path, dest: &Path) -> Result<(), String> {
    let meta =
        std::fs::symlink_metadata(source).map_err(|err| format!("{}: {err}", source.display()))?;
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        let target =
            std::fs::read_link(source).map_err(|err| format!("{}: {err}", source.display()))?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, dest)
            .map_err(|err| format!("{}: {err}", dest.display()))?;
        #[cfg(not(unix))]
        {
            let _ = target;
            return Err("symlink copy is unsupported on this platform".into());
        }
        return Ok(());
    }
    if file_type.is_dir() {
        std::fs::create_dir(dest).map_err(|err| format!("{}: {err}", dest.display()))?;
        let entries =
            std::fs::read_dir(source).map_err(|err| format!("{}: {err}", source.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| err.to_string())?;
            copy_inner(&entry.path(), &dest.join(entry.file_name()))?;
        }
        let _ = std::fs::set_permissions(dest, meta.permissions());
        return Ok(());
    }
    std::fs::copy(source, dest).map_err(|err| format!("{}: {err}", dest.display()))?;
    let _ = std::fs::set_permissions(dest, meta.permissions());
    Ok(())
}

/// Removes a file, symlink or directory tree.
pub fn remove_path(path: &Path) -> Result<(), String> {
    let meta =
        std::fs::symlink_metadata(path).map_err(|err| format!("{}: {err}", path.display()))?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        std::fs::remove_dir_all(path).map_err(|err| format!("{}: {err}", path.display()))
    } else {
        std::fs::remove_file(path).map_err(|err| format!("{}: {err}", path.display()))
    }
}

fn copy_name(source: &Path, index: u32) -> std::ffi::OsString {
    let suffix = if index <= 1 {
        " copy".to_string()
    } else {
        format!(" copy {index}")
    };
    let name = source
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let is_dir = std::fs::symlink_metadata(source)
        .map(|meta| meta.is_dir())
        .unwrap_or(false);
    if is_dir {
        return format!("{name}{suffix}").into();
    }
    let path = Path::new(&name);
    match (path.file_stem(), path.extension()) {
        (Some(stem), Some(ext)) => format!(
            "{}{suffix}.{}",
            stem.to_string_lossy(),
            ext.to_string_lossy()
        )
        .into(),
        _ => format!("{name}{suffix}").into(),
    }
}

/// Picks a non-existing sibling path for a duplicate, e.g. `note copy.txt`,
/// `note copy 2.txt`, `folder copy`.
pub fn duplicate_destination(source: &Path) -> PathBuf {
    let parent = source.parent().unwrap_or_else(|| Path::new("."));
    for index in 1..10_000u32 {
        let candidate = parent.join(copy_name(source, index));
        if std::fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    parent.join(format!("copy-{}", std::process::id()))
}

/// Destination for pasting `source` into `dir`, reusing its name when free
/// and falling back to a unique `copy` name on conflict.
pub fn paste_destination(dir: &Path, source: &Path) -> PathBuf {
    let Some(name) = source.file_name() else {
        return dir.to_path_buf();
    };
    let direct = dir.join(name);
    if std::fs::symlink_metadata(&direct).is_err() {
        direct
    } else {
        duplicate_destination(&direct)
    }
}

#[cfg(test)]
mod copy_tests {
    use super::*;

    #[test]
    fn copies_tree_and_preserves_mode() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a.txt"), "a").unwrap();
        std::fs::write(src.join("sub/b.txt"), "b").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(src.join("a.txt"), std::fs::Permissions::from_mode(0o640))
                .unwrap();
        }
        let dest = root.path().join("dest");
        copy_path(&src, &dest).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("a.txt")).unwrap(), "a");
        assert_eq!(
            std::fs::read_to_string(dest.join("sub/b.txt")).unwrap(),
            "b"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dest.join("a.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o640);
        }
        assert!(copy_path(&src, &dest).is_err());
        remove_path(&dest).unwrap();
        assert!(!dest.exists());
    }

    #[test]
    fn duplicate_and_paste_names_avoid_collisions() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("note.txt");
        std::fs::write(&file, "x").unwrap();
        let dup = duplicate_destination(&file);
        assert_eq!(dup.file_name().unwrap(), "note copy.txt");
        copy_path(&file, &dup).unwrap();
        let dup2 = duplicate_destination(&file);
        assert_eq!(dup2.file_name().unwrap(), "note copy 2.txt");
        let sub = root.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        assert_eq!(paste_destination(&sub, &file), sub.join("note.txt"));
        std::fs::write(sub.join("note.txt"), "existing").unwrap();
        assert_eq!(
            paste_destination(&sub, &file).file_name().unwrap(),
            "note copy.txt"
        );
        let dir = root.path().join("folder");
        std::fs::create_dir(&dir).unwrap();
        let dir_dup = duplicate_destination(&dir);
        assert_eq!(dir_dup.file_name().unwrap(), "folder copy");
    }
}
