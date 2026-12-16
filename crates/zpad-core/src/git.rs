//! Read-only Git helpers built on the `git` command line.
//!
//! ZPad never parses the object database itself and never invokes a shell:
//! every call runs `git` with an explicit argv, inside a timeout, and only
//! uses read-only plumbing commands. Stage/commit commands can be added later
//! on top of the same controlled runner.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use wait_timeout::ChildExt;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoInfo {
    pub root: PathBuf,
    /// Branch name, or a short commit id when HEAD is detached.
    pub branch: String,
    /// Full HEAD commit id when the repository has at least one commit.
    pub head: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStatus {
    /// Index status from `git status --porcelain` (space when unchanged).
    pub index: char,
    /// Working-tree status from `git status --porcelain`.
    pub worktree: char,
}

impl FileStatus {
    pub fn is_dirty(self) -> bool {
        self.index != ' ' || self.worktree != ' '
    }

    pub fn label(self) -> &'static str {
        if self.worktree == '?' || self.index == '?' {
            "Untracked"
        } else if self.worktree == 'D' || self.index == 'D' {
            "Deleted"
        } else if self.worktree == 'A' || self.index == 'A' {
            "Added"
        } else if self.worktree == 'R' || self.index == 'R' {
            "Renamed"
        } else if self.is_dirty() {
            "Modified"
        } else {
            "Clean"
        }
    }
}

struct GitOutput {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn run_git(cwd: &Path, args: &[&str], timeout: Duration) -> Result<GitOutput, String> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Keep git from opening a pager or prompting for credentials.
    command.env("GIT_TERMINAL_PROMPT", "0");
    command.env("GIT_OPTIONAL_LOCKS", "0");
    command.env("LC_ALL", "C");
    let mut child = command
        .spawn()
        .map_err(|err| format!("cannot start git: {err}"))?;
    let status = match child.wait_timeout(timeout) {
        Ok(Some(status)) => status,
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("git timed out after {}s", timeout.as_secs().max(1)));
        }
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("waiting for git failed: {err}"));
        }
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    if let Some(mut pipe) = child.stdout.take() {
        use std::io::Read as _;
        let _ = pipe.read_to_end(&mut stdout);
    }
    if let Some(mut pipe) = child.stderr.take() {
        use std::io::Read as _;
        let _ = pipe.read_to_end(&mut stderr);
    }
    Ok(GitOutput {
        success: status.success(),
        stdout,
        stderr,
    })
}

fn stderr_summary(output: &GitOutput) -> String {
    let text = String::from_utf8_lossy(&output.stderr);
    let text = text.trim();
    if text.is_empty() {
        "git command failed".to_string()
    } else {
        text.lines().next().unwrap_or(text).to_string()
    }
}

/// Finds the repository containing `path` (a file or directory) and its
/// current branch/HEAD. Returns `None` outside a work tree or without git.
pub fn repo_for_path(path: &Path) -> Option<RepoInfo> {
    let dir = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    let output = run_git(dir, &["rev-parse", "--show-toplevel"], DEFAULT_TIMEOUT).ok()?;
    if !output.success {
        return None;
    }
    let root_text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if root_text.is_empty() {
        return None;
    }
    let root = PathBuf::from(root_text);
    let head = run_git(&root, &["rev-parse", "--verify", "HEAD"], DEFAULT_TIMEOUT)
        .ok()
        .filter(|output| output.success)
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|text| !text.is_empty());
    let branch = match run_git(
        &root,
        &["rev-parse", "--abbrev-ref", "HEAD"],
        DEFAULT_TIMEOUT,
    ) {
        Ok(output) if output.success => {
            let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if name == "HEAD" {
                head.as_ref()
                    .map(|hash| format!("detached@{}", &hash[..hash.len().min(7)]))
                    .unwrap_or_else(|| "HEAD".into())
            } else if name.is_empty() {
                "HEAD".into()
            } else {
                name
            }
        }
        _ => "HEAD".into(),
    };
    Some(RepoInfo { root, branch, head })
}

/// Working tree status for one path inside `root`.
pub fn file_status(root: &Path, path: &Path) -> Result<FileStatus, String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "file is outside the Git repository".to_string())?;
    let rel = relative.to_string_lossy().replace('\\', "/");
    let output = run_git(
        root,
        &["status", "--porcelain", "--untracked-files=all", "--", &rel],
        DEFAULT_TIMEOUT,
    )?;
    if !output.success {
        return Err(stderr_summary(&output));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let first = text.lines().next().unwrap_or("");
    let mut chars = first.chars();
    let index = chars.next().unwrap_or(' ');
    let worktree = chars.next().unwrap_or(' ');
    Ok(FileStatus { index, worktree })
}

/// Whether the repository has any staged, modified or untracked file.
pub fn is_dirty(root: &Path) -> Result<bool, String> {
    let output = run_git(
        root,
        &["status", "--porcelain", "--untracked-files=normal"],
        DEFAULT_TIMEOUT,
    )?;
    if !output.success {
        return Err(stderr_summary(&output));
    }
    Ok(output.stdout.iter().any(|byte| !byte.is_ascii_whitespace()))
}

/// Reads `HEAD:path` for a file. `Ok(None)` means the file is untracked or
/// the repository has no commits yet; callers treat that as an empty base
/// (the whole file is added relative to HEAD).
pub fn head_text(root: &Path, path: &Path) -> Result<Option<String>, String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "file is outside the Git repository".to_string())?;
    let rel = relative.to_string_lossy().replace('\\', "/");
    let spec = format!("HEAD:{rel}");
    let output = run_git(root, &["show", &spec], DEFAULT_TIMEOUT)?;
    if output.success {
        return Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()));
    }
    let err = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    if err.contains("does not exist")
        || err.contains("exists on disk, but not in")
        || err.contains("not a valid object name")
        || err.contains("unknown revision")
        || err.contains("bad revision")
    {
        return Ok(None);
    }
    Err(stderr_summary(&output))
}

/// Convenience wrapper: the HEAD baseline for `path`, discovering its repo.
pub fn head_text_for_path(path: &Path) -> Result<Option<String>, String> {
    let repo = repo_for_path(path).ok_or_else(|| "not inside a Git repository".to_string())?;
    head_text(&repo.root, path)
}

/// Reads the file's relative path inside the repository for display.
pub fn relative_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(cwd: &Path, args: &[&str]) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[test]
    fn reads_branch_status_and_head_contents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        if !git(root, &["init", "-q", "-b", "main"]) {
            return; // git not installed in this environment
        }
        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        assert!(git(root, &["add", "a.txt"]));
        assert!(git(root, &["commit", "-q", "-m", "first"]));
        let repo = repo_for_path(&root.join("a.txt")).expect("repo");
        assert_eq!(
            repo.root,
            root.canonicalize().unwrap_or_else(|_| root.to_path_buf())
        );
        assert_eq!(repo.branch, "main");
        assert!(repo.head.is_some());
        assert_eq!(
            head_text(&repo.root, &root.join("a.txt"))
                .unwrap()
                .as_deref(),
            Some("one\ntwo\n")
        );
        assert!(
            !file_status(&repo.root, &root.join("a.txt"))
                .unwrap()
                .is_dirty()
        );
        std::fs::write(root.join("a.txt"), "one\nTWO\n").unwrap();
        let status = file_status(&repo.root, &root.join("a.txt")).unwrap();
        assert!(status.is_dirty());
        assert_eq!(status.label(), "Modified");
        assert!(is_dirty(&repo.root).unwrap());
        std::fs::write(root.join("new.txt"), "fresh\n").unwrap();
        assert_eq!(head_text(&repo.root, &root.join("new.txt")).unwrap(), None);
        assert_eq!(
            file_status(&repo.root, &root.join("new.txt"))
                .unwrap()
                .label(),
            "Untracked"
        );
        assert_eq!(relative_path(&repo.root, &root.join("a.txt")), "a.txt");
    }

    #[test]
    fn non_repository_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plain.txt");
        std::fs::write(&file, "x").unwrap();
        // A parent directory could itself be inside a repo; only assert that
        // the helper either rejects it or points at an existing root.
        if let Some(repo) = repo_for_path(&file) {
            assert!(repo.root.is_dir());
        }
    }
}
