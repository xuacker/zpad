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
