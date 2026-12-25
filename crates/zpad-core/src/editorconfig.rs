//! A small, dependency-free `.editorconfig` reader.
//!
//! The resolver walks from the file's directory up to the first config with
//! `root = true`, then applies matching sections from the outermost file to
//! the nearest one. The supported glob syntax covers the patterns used by
//! real projects: `*`, `**`, `?`, character classes, brace alternation and
//! numeric ranges. Unknown or malformed properties are ignored.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;

use crate::encoding::Encoding;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndentStyle {
    Tabs,
    Spaces,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Eol {
    Lf,
    Crlf,
    Cr,
}

/// Effective properties for one file, after inheritance and matching.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Resolved {
    pub indent_style: Option<IndentStyle>,
    pub indent_size: Option<u32>,
    pub tab_width: Option<u32>,
    pub end_of_line: Option<Eol>,
    pub charset: Option<Encoding>,
    pub trim_trailing_whitespace: Option<bool>,
    pub insert_final_newline: Option<bool>,
    pub max_line_length: Option<u32>,
}

impl Resolved {
    pub fn is_empty(&self) -> bool {
        self.indent_style.is_none()
            && self.indent_size.is_none()
            && self.tab_width.is_none()
            && self.end_of_line.is_none()
            && self.charset.is_none()
            && self.trim_trailing_whitespace.is_none()
            && self.insert_final_newline.is_none()
            && self.max_line_length.is_none()
    }
}

#[derive(Clone, Debug)]
struct Section {
    regex: Option<Regex>,
    properties: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default)]
struct Config {
    root: bool,
    sections: Vec<Section>,
}

fn strip_inline_comment(value: &str) -> &str {
    let bytes = value.as_bytes();
    for index in 1..bytes.len() {
        if (bytes[index] == b'#' || bytes[index] == b';') && bytes[index - 1].is_ascii_whitespace()
        {
            return value[..index].trim_end();
        }
    }
    value.trim()
}

fn parse_config(text: &str) -> Config {
    let mut config = Config::default();
    let mut current: Option<Section> = None;
    let mut in_section = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if let Some(section) = current.take() {
                config.sections.push(section);
            }
            let pattern = line[1..line.len() - 1].trim();
            current = Some(Section {
                regex: glob_regex(pattern),
                properties: Vec::new(),
            });
            in_section = true;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = strip_inline_comment(value.trim()).to_string();
        if !in_section {
            if key == "root" && value.eq_ignore_ascii_case("true") {
                config.root = true;
            }
            continue;
        }
        if key.is_empty() {
            continue;
        }
        if let Some(section) = current.as_mut() {
            section.properties.push((key, value));
        }
    }
    if let Some(section) = current.take() {
        config.sections.push(section);
    }
    config
}

fn glob_regex(pattern: &str) -> Option<Regex> {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return None;
    }
    let has_slash = pattern.contains('/');
    let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
    let mut out = String::from("^");
    if !has_slash {
        // A pattern without a slash matches a basename at any depth.
        out.push_str("(?:.*/)?");
    }
    glob_to_regex(pattern, &mut out)?;
    out.push('$');
    Regex::new(&out).ok()
}

fn glob_to_regex(pattern: &str, out: &mut String) -> Option<()> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        match ch {
            '\\' => {
                index += 1;
                if index < chars.len() {
                    push_literal(out, chars[index]);
                }
                index += 1;
            }
            '*' => {
                if index + 1 < chars.len() && chars[index + 1] == '*' {
                    index += 2;
                    if index < chars.len() && chars[index] == '/' {
                        out.push_str("(?:.*/)?");
                        index += 1;
                    } else {
                        out.push_str(".*");
                    }
                } else {
                    out.push_str("[^/]*");
                    index += 1;
                }
            }
            '?' => {
                out.push_str("[^/]");
                index += 1;
            }
            '[' => {
                let start = index;
                let mut end = index + 1;
                if end < chars.len() && (chars[end] == '!' || chars[end] == '^') {
                    end += 1;
                }
                if end < chars.len() && chars[end] == ']' {
                    end += 1;
                }
                while end < chars.len() && chars[end] != ']' {
                    end += 1;
                }
                if end >= chars.len() {
                    out.push_str("\\[");
                    index += 1;
                    continue;
                }
                out.push('[');
                let mut cursor = start + 1;
                if cursor < end && chars[cursor] == '!' {
                    out.push('^');
                    cursor += 1;
                }
                while cursor < end {
                    let c = chars[cursor];
                    if c == '\\' {
                        out.push_str("\\\\");
                    } else if c == ']' {
                        out.push_str("\\]");
                    } else {
                        out.push(c);
                    }
                    cursor += 1;
                }
                out.push(']');
                index = end + 1;
            }
            '{' => {
                let Some(end) = find_brace_end(&chars, index) else {
                    push_literal(out, '{');
                    index += 1;
                    continue;
                };
                let inner: String = chars[index + 1..end].iter().collect();
                out.push_str("(?:");
                if let Some((first, last)) = parse_range(&inner) {
                    let step = if first <= last { 1 } else { -1 };
                    let mut value = first;
                    let mut first_item = true;
                    loop {
                        if !first_item {
                            out.push('|');
                        }
                        first_item = false;
                        out.push_str(&value.to_string());
                        if value == last {
                            break;
                        }
                        value += step;
                        if (value - first).abs() > 10_000 {
                            return None;
                        }
                    }
                } else {
                    let alternatives = split_alternatives(&inner);
                    if alternatives.len() == 1 && !inner.contains(',') {
                        push_literal(out, '{');
                        glob_to_regex(&inner, out)?;
                        push_literal(out, '}');
                    } else {
                        for (alt_index, alternative) in alternatives.iter().enumerate() {
                            if alt_index > 0 {
                                out.push('|');
                            }
                            glob_to_regex(alternative, out)?;
                        }
                    }
                }
                out.push(')');
                index = end + 1;
            }
            _ => {
                push_literal(out, ch);
                index += 1;
            }
        }
    }
    Some(())
}

fn find_brace_end(chars: &[char], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = start;
    while index < chars.len() {
        match chars[index] {
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

fn parse_range(inner: &str) -> Option<(i64, i64)> {
    let (first, last) = inner.split_once("..")?;
    if last.contains("..") {
        return None;
    }
    Some((first.trim().parse().ok()?, last.trim().parse().ok()?))
}

fn split_alternatives(inner: &str) -> Vec<String> {
    let mut alternatives = Vec::new();
    let mut depth = 0usize;
    let mut current = String::new();
    for ch in inner.chars() {
        match ch {
            '{' => {
                depth += 1;
                current.push(ch);
            }
            '}' => {
                depth = depth.saturating_sub(1);
                current.push(ch);
            }
            ',' if depth == 0 => {
                alternatives.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    alternatives.push(current);
    alternatives
}

fn push_literal(out: &mut String, ch: char) {
    if matches!(
        ch,
        '.' | '+' | '^' | '$' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '\\' | '*' | '?'
    ) {
        out.push('\\');
    }
    out.push(ch);
}

/// How long a resolved file keeps serving cached results. EditorConfig
/// files rarely change; the TTL keeps long-running editors eventually
/// picking up edits without statting the directory chain on every call.
const CACHE_TTL: Duration = Duration::from_secs(5);
const CACHE_LIMIT: usize = 512;

struct CachedResolved {
    resolved: Resolved,
    loaded_at: Instant,
}

fn resolve_cache() -> &'static Mutex<HashMap<PathBuf, CachedResolved>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedResolved>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Cached form of [`resolve_for_file`] for UI-facing callers.
///
/// File opens run `prefetch_for_file` on the open worker, so the first
/// `document_prefs` lookup on the UI thread usually hits memory instead of
/// walking and reading `.editorconfig` files from disk. Save-time and
/// settings lookups share the same cache.
pub fn resolve_for_file_cached(path: &Path) -> Resolved {
    let key = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if let Ok(cache) = resolve_cache().lock()
        && let Some(entry) = cache.get(&key)
        && entry.loaded_at.elapsed() < CACHE_TTL
    {
        return entry.resolved.clone();
    }
    let resolved = resolve_for_file(&key);
    if let Ok(mut cache) = resolve_cache().lock() {
        if cache.len() >= CACHE_LIMIT {
            cache.clear();
        }
        cache.insert(
            key,
            CachedResolved {
                resolved: resolved.clone(),
                loaded_at: Instant::now(),
            },
        );
    }
    resolved
}

/// Resolves and caches `path`'s EditorConfig properties. Intended to run on
/// a background worker before the UI asks for the same file.
pub fn prefetch_for_file(path: &Path) -> Resolved {
    resolve_for_file_cached(path)
}

/// Resolves the effective EditorConfig properties for `path`.
pub fn resolve_for_file(path: &Path) -> Resolved {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let start = absolute.parent().unwrap_or_else(|| Path::new("."));
    let mut chain: Vec<(PathBuf, Config)> = Vec::new();
    let mut dir = Some(start.to_path_buf());
    while let Some(current) = dir {
        let candidate = current.join(".editorconfig");
        if let Ok(text) = std::fs::read_to_string(&candidate) {
            let config = parse_config(&text);
            let root = config.root;
            chain.push((current.clone(), config));
            if root {
                break;
            }
        }
        dir = current.parent().map(Path::to_path_buf);
    }
    let mut properties: BTreeMap<String, String> = BTreeMap::new();
    for (base, config) in chain.iter().rev() {
        let Ok(relative) = absolute.strip_prefix(base) else {
            continue;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        for section in &config.sections {
            let Some(regex) = section.regex.as_ref() else {
                continue;
            };
            if !regex.is_match(&relative) {
                continue;
            }
            for (key, value) in &section.properties {
                if value.eq_ignore_ascii_case("unset") {
                    properties.remove(key);
                } else {
                    properties.insert(key.clone(), value.clone());
                }
            }
        }
    }
    resolved_from_properties(&properties)
}

fn resolved_from_properties(properties: &BTreeMap<String, String>) -> Resolved {
    let mut resolved = Resolved::default();
    let lower = |key: &str| {
        properties
            .get(key)
            .map(|value| value.trim().to_ascii_lowercase())
    };
    resolved.indent_style = match lower("indent_style").as_deref() {
        Some("tab") => Some(IndentStyle::Tabs),
        Some("space") => Some(IndentStyle::Spaces),
        _ => None,
    };
    let tab_width = lower("tab_width").and_then(|value| value.parse::<u32>().ok());
    resolved.tab_width = tab_width.filter(|width| *width > 0 && *width <= 16);
    resolved.indent_size = match lower("indent_size").as_deref() {
        Some("tab") => resolved.tab_width,
        Some(value) => value
            .parse::<u32>()
            .ok()
            .filter(|size| *size > 0 && *size <= 16),
        None => None,
    };
    resolved.end_of_line = match lower("end_of_line").as_deref() {
        Some("lf") => Some(Eol::Lf),
        Some("crlf") => Some(Eol::Crlf),
        Some("cr") => Some(Eol::Cr),
        _ => None,
    };
    resolved.charset = match lower("charset").as_deref() {
        Some("utf-8") => Some(Encoding::Utf8),
        Some("utf-8-bom") => Some(Encoding::Utf8Bom),
        Some("latin1") => Some(Encoding::Iso88591),
        Some("utf-16le") => Some(Encoding::Utf16Le),
        Some("utf-16be") => Some(Encoding::Utf16Be),
        _ => None,
    };
    resolved.trim_trailing_whitespace = match lower("trim_trailing_whitespace").as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    resolved.insert_final_newline = match lower("insert_final_newline").as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    resolved.max_line_length = match lower("max_line_length").as_deref() {
        Some("off") => None,
        Some(value) => value.parse::<u32>().ok().filter(|length| *length > 0),
        None => None,
    };
    resolved
}

/// Applies the save-time whitespace rules from EditorConfig to LF text.
/// Returns `Some(new_text)` only when the text actually changes.
pub fn transform_text(text: &str, resolved: &Resolved) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let mut out = text.to_string();
    if resolved.trim_trailing_whitespace == Some(true) {
        let mut trimmed = String::with_capacity(out.len());
        for chunk in out.split_inclusive('\n') {
            if let Some(line) = chunk.strip_suffix('\n') {
                trimmed.push_str(line.trim_end_matches([' ', '\t']));
                trimmed.push('\n');
            } else {
                trimmed.push_str(chunk.trim_end_matches([' ', '\t']));
            }
        }
        out = trimmed;
    }
    match resolved.insert_final_newline {
        Some(true) => {
            if !out.ends_with('\n') {
                out.push('\n');
            }
        }
        Some(false) => {
            while out.ends_with('\n') {
                out.pop();
            }
        }
        None => {}
    }
    (out != text).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn cached_resolution_reuses_recent_results() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let file = root.join("src/main.rs");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        write(
            &root.join(".editorconfig"),
            "root = true\n[*.rs]\nindent_size = 3\n",
        );
        assert_eq!(resolve_for_file_cached(&file).indent_size, Some(3));
        // Within the cache TTL the earlier resolution is served even after
        // the file changes; the uncached path sees the new value at once.
        write(
            &root.join(".editorconfig"),
            "root = true\n[*.rs]\nindent_size = 7\n",
        );
        assert_eq!(resolve_for_file_cached(&file).indent_size, Some(3));
        assert_eq!(resolve_for_file(&file).indent_size, Some(7));
    }

    #[test]
    fn globs_cover_common_patterns() {
        let matches = |pattern: &str, path: &str| {
            glob_regex(pattern).is_some_and(|regex| regex.is_match(path))
        };
        assert!(matches("*.rs", "src/main.rs"));
        assert!(matches("*.rs", "main.rs"));
        assert!(!matches("*.rs", "main.rs.bak"));
        assert!(matches("*.{js,ts}", "web/app.ts"));
        assert!(!matches("*.{js,ts}", "web/app.rs"));
        assert!(matches("src/**/*.rs", "src/a/b.rs"));
        assert!(matches("src/**/*.rs", "src/a.rs"));
        assert!(matches("src/*.rs", "src/a.rs"));
        assert!(!matches("src/*.rs", "src/a/b.rs"));
        assert!(matches("file[0-9].txt", "dir/file4.txt"));
        assert!(!matches("file[0-9].txt", "dir/filex.txt"));
        assert!(matches("v{1..3}.txt", "v2.txt"));
        assert!(!matches("v{1..3}.txt", "v4.txt"));
        assert!(matches("/root.txt", "root.txt"));
        assert!(!matches("/root.txt", "sub/root.txt"));
    }

    #[test]
    fn inheritance_and_root_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join(".editorconfig"),
            "root = true\n\n[*]\nindent_style = space\nindent_size = 4\ncharset = utf-8\n\n[*.rs]\ntab_width = 4\n",
        );
        write(
            &root.join("sub/.editorconfig"),
            "[*.{rs,toml}]\nindent_size = 2\ntrim_trailing_whitespace = true\ninsert_final_newline = true\n",
        );
        write(&root.join("sub/file.rs"), "fn main() {}\n");
        let resolved = resolve_for_file(&root.join("sub/file.rs"));
        assert_eq!(resolved.indent_style, Some(IndentStyle::Spaces));
        assert_eq!(resolved.indent_size, Some(2));
        assert_eq!(resolved.charset, Some(Encoding::Utf8));
        assert_eq!(resolved.trim_trailing_whitespace, Some(true));
        assert_eq!(resolved.insert_final_newline, Some(true));
        // A sibling directory's config does not leak.
        write(&root.join("other/file.rs"), "");
        let other = resolve_for_file(&root.join("other/file.rs"));
        assert_eq!(other.indent_size, Some(4));
        assert_eq!(other.trim_trailing_whitespace, None);
    }

    #[test]
    fn unset_clears_parent_value_and_root_stops_walk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join(".editorconfig"),
            "[*]\nindent_size = 8\nend_of_line = crlf\n",
        );
        write(
            &root.join("project/.editorconfig"),
            "root = true\n[*]\nindent_style = tab\nindent_size = tab\ntab_width = 3\nend_of_line = unset\n",
        );
        write(&root.join("project/a.py"), "");
        let resolved = resolve_for_file(&root.join("project/a.py"));
        assert_eq!(resolved.indent_style, Some(IndentStyle::Tabs));
        assert_eq!(resolved.tab_width, Some(3));
        assert_eq!(resolved.indent_size, Some(3));
        assert_eq!(resolved.end_of_line, None);
        assert_eq!(resolved.charset, None);
    }

    #[test]
    fn parses_charset_eol_and_length() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            &root.join(".editorconfig"),
            "[*.md]\ncharset = utf-8-bom\nend_of_line = lf\nmax_line_length = 100 # comment\n\n[*.txt]\ncharset = latin1\nend_of_line = cr\nmax_line_length = off\n",
        );
        write(&root.join("a.md"), "");
        write(&root.join("b.txt"), "");
        let md = resolve_for_file(&root.join("a.md"));
        assert_eq!(md.charset, Some(Encoding::Utf8Bom));
        assert_eq!(md.end_of_line, Some(Eol::Lf));
        assert_eq!(md.max_line_length, Some(100));
        let txt = resolve_for_file(&root.join("b.txt"));
        assert_eq!(txt.charset, Some(Encoding::Iso88591));
        assert_eq!(txt.end_of_line, Some(Eol::Cr));
        assert_eq!(txt.max_line_length, None);
    }

    #[test]
    fn transforms_trim_and_final_newline() {
        let rules = Resolved {
            trim_trailing_whitespace: Some(true),
            insert_final_newline: Some(true),
            ..Default::default()
        };
        assert_eq!(
            transform_text("a  \nb\t\nlast  ", &rules).unwrap(),
            "a\nb\nlast\n"
        );
        assert_eq!(transform_text("a\nb\n", &rules), None);
        let strip = Resolved {
            insert_final_newline: Some(false),
            ..Default::default()
        };
        assert_eq!(transform_text("a\nb\n", &strip).unwrap(), "a\nb");
        assert_eq!(transform_text("a\nb", &strip), None);
        assert_eq!(transform_text("", &rules), None);
    }
}
