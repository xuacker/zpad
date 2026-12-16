use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Lazily reads the folders the sidebar expands. Only the children of a
/// folder that has been asked for are read, so a large workspace does not
/// cost a full walk at open time.
#[derive(Debug)]
pub struct Tree {
    root: PathBuf,
    show_hidden: bool,
    cache: HashMap<PathBuf, Vec<PathBuf>>,
    dirs: HashSet<PathBuf>,
    /// Bumped whenever the cached directory listing is discarded, so the
    /// sidebar can cache its flattened rows.
    revision: u64,
}

impl Tree {
    pub fn new(root: impl Into<PathBuf>, show_hidden: bool) -> Self {
        Self {
            root: root.into(),
            show_hidden,
            cache: HashMap::new(),
            dirs: HashSet::new(),
            revision: 0,
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn name(&self) -> String {
        self.root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.root.display().to_string())
    }

    pub fn set_show_hidden(&mut self, show: bool) {
        if self.show_hidden != show {
            self.show_hidden = show;
            self.refresh();
        }
    }

    pub fn refresh(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.cache.clear();
        self.dirs.clear();
    }

    pub fn roots(&mut self) -> Vec<PathBuf> {
        self.children(&self.root.clone())
    }

    pub fn children(&mut self, dir: &Path) -> Vec<PathBuf> {
        if let Some(children) = self.cache.get(dir) {
            return children.clone();
        }
        let mut children = Vec::new();
        let Ok(entries) = std::fs::read_dir(dir) else {
            self.cache.insert(dir.to_path_buf(), Vec::new());
            return children;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !self.show_hidden && name.starts_with('.') {
                continue;
            }
            if matches!(
                name.as_ref(),
                ".DS_Store" | ".git" | ".mygo" | "node_modules"
            ) {
                continue;
            }
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            if is_dir {
                self.dirs.insert(path.clone());
            }
            children.push(path);
        }
        children.sort_by(|a, b| {
            let a_dir = self.dirs.contains(a);
            let b_dir = self.dirs.contains(b);
            b_dir.cmp(&a_dir).then_with(|| compare_names(a, b))
        });
        self.cache.insert(dir.to_path_buf(), children.clone());
        children
    }

    pub fn is_dir(&self, path: &Path) -> bool {
        self.dirs.contains(path) || path.is_dir()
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
        let mut tree = Tree::new(dir.path(), false);
        let roots = tree.roots();
        let names: Vec<String> = roots
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["src", "README.md"]);
        assert!(tree.is_dir(&roots[0]));
        let children = tree.children(&roots[0]);
        assert_eq!(children.len(), 1);
        tree.set_show_hidden(true);
        let names: Vec<String> = tree
            .roots()
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&".hidden".to_string()));
        assert!(!names.contains(&".git".to_string()));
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
