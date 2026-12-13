//! P2 search over immutable mmap text snapshots.
//!
//! Literals use `memchr::memmem`, multiple literals use Aho-Corasick, and
//! regular expressions use `regex-automata`. Searches never copy the
//! document; they return byte offsets plus the snapshot version, and the UI
//! checks that version before installing the results. Cancellation is an
//! atomic flag checked between chunks (literal paths) and between matches
//! (regex paths).

use std::sync::atomic::{AtomicBool, Ordering};

use aho_corasick::AhoCorasick;
use anyhow::{Context, Result};
use memchr::memmem;
use regex_automata::meta::Regex;
use zpad_text::{DocumentSnapshot, MmapDocument};

const CHUNK_SIZE: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchQuery {
    Literal(String),
    AnyOf(Vec<String>),
    Regex(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchOptions {
    pub case_sensitive: bool,
    pub whole_word: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            case_sensitive: true,
            whole_word: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub start: u64,
    pub end: u64,
    /// Index in [`SearchQuery::AnyOf`], when the engine can preserve it.
    pub pattern: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct SearchOutcome {
    pub version: u64,
    pub hits: Vec<SearchHit>,
    pub truncated: bool,
    pub cancelled: bool,
}

impl SearchOutcome {
    /// Whether these results still describe `snapshot`. A worker or later
    /// editable snapshot must use this before touching the UI.
    pub fn is_current(&self, snapshot: &DocumentSnapshot) -> bool {
        self.version == snapshot.version()
    }
}

/// Searches an mmap snapshot without copying it. `limit` caps the returned
/// hits; `cancel` may be set by another thread at any time.
pub fn search(
    snapshot: &DocumentSnapshot,
    query: &SearchQuery,
    options: SearchOptions,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<SearchOutcome> {
    let version = snapshot.version();
    if limit == 0 || is_empty_query(query) {
        return Ok(SearchOutcome {
            version,
            hits: Vec::new(),
            truncated: false,
            cancelled: false,
        });
    }
    if cancel.load(Ordering::Relaxed) {
        return Ok(SearchOutcome {
            version,
            hits: Vec::new(),
            truncated: false,
            cancelled: true,
        });
    }

    match query {
        SearchQuery::Literal(text) => {
            if !options.whole_word && options.case_sensitive {
                Ok(literal_search(
                    snapshot,
                    text.as_bytes(),
                    version,
                    limit,
                    cancel,
                ))
            } else if !options.whole_word && !options.case_sensitive && text.is_ascii() {
                any_of_search(
                    snapshot,
                    std::slice::from_ref(text),
                    options,
                    version,
                    limit,
                    cancel,
                )
            } else {
                let pattern = literal_pattern(text, options);
                regex_search(snapshot, &pattern, version, limit, cancel)
            }
        }
        SearchQuery::AnyOf(patterns) => {
            if patterns.is_empty() {
                return Ok(SearchOutcome {
                    version,
                    hits: Vec::new(),
                    truncated: false,
                    cancelled: false,
                });
            }
            let all_ascii = patterns.iter().all(|pattern| pattern.is_ascii());
            if options.whole_word || (!options.case_sensitive && !all_ascii) {
                let alternatives = patterns
                    .iter()
                    .filter(|pattern| !pattern.is_empty())
                    .map(|pattern| escape_regex(pattern))
                    .collect::<Vec<_>>()
                    .join("|");
                let body = if options.whole_word {
                    format!(r"\b(?:{alternatives})\b")
                } else {
                    format!("(?:{alternatives})")
                };
                let flags = if options.case_sensitive {
                    "(?m)"
                } else {
                    "(?mi)"
                };
                return regex_search(snapshot, &format!("{flags}{body}"), version, limit, cancel);
            }
            any_of_search(snapshot, patterns, options, version, limit, cancel)
        }
        SearchQuery::Regex(pattern) => {
            // A query containing a newline is an explicit multiline search, so
            // let `.` cross line boundaries as well as enabling per-line `^$`.
            let flags = format!(
                "(?m{}{})",
                if options.case_sensitive { "" } else { "i" },
                if pattern.contains('\n') { "s" } else { "" }
            );
            let pattern = if options.whole_word {
                format!("{flags}\\b(?:{pattern})\\b")
            } else {
                format!("{flags}{pattern}")
            };
            regex_search(snapshot, &pattern, version, limit, cancel)
        }
    }
}

fn is_empty_query(query: &SearchQuery) -> bool {
    match query {
        SearchQuery::Literal(text) => text.is_empty(),
        SearchQuery::AnyOf(patterns) => patterns.iter().all(String::is_empty),
        SearchQuery::Regex(pattern) => pattern.is_empty(),
    }
}

fn literal_pattern(text: &str, options: SearchOptions) -> String {
    let escaped = escape_regex(text);
    let pattern = if options.whole_word {
        format!(r"\b(?:{escaped})\b")
    } else {
        escaped
    };
    if options.case_sensitive {
        format!("(?m){pattern}")
    } else {
        format!("(?mi){pattern}")
    }
}

fn escape_regex(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(
            ch,
            '.' | '+'
                | '*'
                | '?'
                | '('
                | ')'
                | '|'
                | '['
                | ']'
                | '{'
                | '}'
                | '^'
                | '$'
                | '\\'
                | '#'
                | '&'
                | '-'
                | '~'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn literal_search(
    snapshot: &DocumentSnapshot,
    pattern: &[u8],
    version: u64,
    limit: usize,
    cancel: &AtomicBool,
) -> SearchOutcome {
    let mut outcome = SearchOutcome {
        version,
        hits: Vec::with_capacity(limit.min(256)),
        truncated: false,
        cancelled: false,
    };
    if pattern.is_empty() {
        return outcome;
    }
    let bytes = snapshot.bytes();
    let finder = memmem::Finder::new(pattern);
    let overlap = pattern.len().saturating_sub(1);
    let mut emitted_until = 0usize;
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        if cancel.load(Ordering::Relaxed) {
            outcome.cancelled = true;
            return outcome;
        }
        let end = (cursor + CHUNK_SIZE + overlap).min(bytes.len());
        for found in finder.find_iter(&bytes[cursor..end]) {
            let start = cursor + found;
            let end = start + pattern.len();
            if start < emitted_until {
                continue;
            }
            outcome.hits.push(SearchHit {
                start: start as u64,
                end: end as u64,
                pattern: None,
            });
            emitted_until = end;
            if outcome.hits.len() >= limit {
                outcome.truncated = true;
                return outcome;
            }
        }
        cursor += CHUNK_SIZE;
    }
    outcome
}

fn any_of_search(
    snapshot: &DocumentSnapshot,
    patterns: &[String],
    options: SearchOptions,
    version: u64,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<SearchOutcome> {
    let mut accepted = Vec::new();
    for (index, pattern) in patterns.iter().enumerate() {
        if !pattern.is_empty() {
            accepted.push((index, pattern.as_bytes()));
        }
    }
    let mut outcome = SearchOutcome {
        version,
        hits: Vec::with_capacity(limit.min(256)),
        truncated: false,
        cancelled: false,
    };
    if accepted.is_empty() {
        return Ok(outcome);
    }
    let ac = AhoCorasick::builder()
        .ascii_case_insensitive(!options.case_sensitive)
        .build(accepted.iter().map(|(_, pattern)| *pattern))
        .context("build Aho-Corasick matcher")?;
    let max_pattern_len = accepted
        .iter()
        .map(|(_, pattern)| pattern.len())
        .max()
        .unwrap_or(1);
    let overlap = max_pattern_len.saturating_sub(1);
    let bytes = snapshot.bytes();
    let mut emitted_until = 0usize;
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        if cancel.load(Ordering::Relaxed) {
            outcome.cancelled = true;
            return Ok(outcome);
        }
        let end = (cursor + CHUNK_SIZE + overlap).min(bytes.len());
        for found in ac.find_iter(&bytes[cursor..end]) {
            let start = cursor + found.start();
            let end = cursor + found.end();
            if start < emitted_until {
                continue;
            }
            outcome.hits.push(SearchHit {
                start: start as u64,
                end: end as u64,
                pattern: Some(accepted[found.pattern().as_usize()].0),
            });
            emitted_until = end;
            if outcome.hits.len() >= limit {
                outcome.truncated = true;
                return Ok(outcome);
            }
        }
        cursor += CHUNK_SIZE;
    }
    Ok(outcome)
}

fn regex_search(
    snapshot: &DocumentSnapshot,
    pattern: &str,
    version: u64,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<SearchOutcome> {
    let regex = Regex::new(pattern).with_context(|| format!("compile search regex {pattern:?}"))?;
    let mut outcome = SearchOutcome {
        version,
        hits: Vec::with_capacity(limit.min(256)),
        truncated: false,
        cancelled: false,
    };
    for found in regex.find_iter(snapshot.bytes()) {
        if cancel.load(Ordering::Relaxed) {
            outcome.cancelled = true;
            return Ok(outcome);
        }
        outcome.hits.push(SearchHit {
            start: found.start() as u64,
            end: found.end() as u64,
            pattern: None,
        });
        if outcome.hits.len() >= limit {
            outcome.truncated = true;
            break;
        }
    }
    Ok(outcome)
}

/// Maps byte offsets to a line using the P1 block index. The column is in
/// bytes until the UTF-16 column layer is added.
pub fn hit_line(
    snapshot: &MmapDocument,
    index: &zpad_text::LineIndex,
    hit: &SearchHit,
) -> Option<u64> {
    snapshot.line_of_offset(index, hit.start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;
    use zpad_text::MmapDocument;

    fn doc(text: &str) -> (tempfile::TempDir, DocumentSnapshot) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("text.txt");
        fs::write(&path, text).unwrap();
        let doc = Arc::new(MmapDocument::open(&path).unwrap());
        (dir, doc)
    }

    fn run(
        snapshot: &DocumentSnapshot,
        query: SearchQuery,
        options: SearchOptions,
        limit: usize,
    ) -> SearchOutcome {
        search(snapshot, &query, options, limit, &AtomicBool::new(false)).unwrap()
    }

    #[test]
    fn literal_case_and_whole_word() {
        let (_dir, doc) = doc("foo Foo food foo_bar\n");
        let hits = run(
            &doc,
            SearchQuery::Literal("foo".into()),
            SearchOptions::default(),
            10,
        );
        assert_eq!(hits.hits.len(), 3);
        let hits = run(
            &doc,
            SearchQuery::Literal("foo".into()),
            SearchOptions {
                case_sensitive: true,
                whole_word: true,
            },
            10,
        );
        assert_eq!(hits.hits.len(), 1);
        assert_eq!(hits.hits[0].start, 0);
    }

    #[test]
    fn unicode_case_insensitive_and_regex() {
        let (_dir, doc) = doc("Ä ä\n123 456\n");
        let hits = run(
            &doc,
            SearchQuery::Literal("ä".into()),
            SearchOptions {
                case_sensitive: false,
                whole_word: false,
            },
            10,
        );
        assert_eq!(hits.hits.len(), 2);
        let hits = run(
            &doc,
            SearchQuery::Regex(r"\d+".into()),
            SearchOptions::default(),
            10,
        );
        assert_eq!(hits.hits.len(), 2);
    }

    #[test]
    fn multiline_regex_spans_newlines() {
        let (_dir, doc) = doc("start\nmiddle\nend\n");
        let hits = run(
            &doc,
            SearchQuery::Regex("start\n.*end".into()),
            SearchOptions::default(),
            10,
        );
        assert_eq!(hits.hits.len(), 1);
    }

    #[test]
    fn any_of_keeps_pattern_ids_and_limits() {
        let (_dir, doc) = doc("alpha beta alpha gamma\n");
        let hits = run(
            &doc,
            SearchQuery::AnyOf(vec!["alpha".into(), "beta".into(), "missing".into()]),
            SearchOptions::default(),
            2,
        );
        assert_eq!(hits.hits.len(), 2);
        assert!(hits.truncated);
        assert_eq!(hits.hits[0].pattern, Some(0));
        assert_eq!(hits.hits[1].pattern, Some(1));
    }

    #[test]
    fn any_of_case_insensitive_unicode_and_line_mapping() {
        let (_dir, doc) = doc("Äpfel\näpfel beta\n");
        let hits = run(
            &doc,
            SearchQuery::AnyOf(vec!["äPFEL".into(), "BETA".into()]),
            SearchOptions {
                case_sensitive: false,
                whole_word: false,
            },
            10,
        );
        assert_eq!(hits.hits.len(), 3);
        let index = doc.line_index();
        assert_eq!(hit_line(&doc, &index, &hits.hits[1]), Some(1));
    }

    #[test]
    fn cancellation_and_version_checks() {
        let (_dir, snapshot) = doc("needle needle\n");
        let cancel = AtomicBool::new(true);
        let hits = search(
            &snapshot,
            &SearchQuery::Literal("needle".into()),
            SearchOptions::default(),
            10,
            &cancel,
        )
        .unwrap();
        assert!(hits.cancelled);
        assert!(hits.hits.is_empty());
        assert!(hits.is_current(&snapshot));

        let (_other_dir, other) = doc("other\n");
        assert!(!hits.is_current(&other));
    }

    #[test]
    fn literal_crosses_chunk_boundaries() {
        let mut text = vec![b'x'; CHUNK_SIZE + 5];
        text.extend_from_slice(b"needle");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunk.txt");
        fs::write(&path, &text).unwrap();
        let doc = Arc::new(MmapDocument::open(&path).unwrap());
        let hits = run(
            &doc,
            SearchQuery::Literal("needle".into()),
            SearchOptions::default(),
            10,
        );
        assert_eq!(hits.hits.len(), 1);
        assert_eq!(hits.hits[0].start as usize, CHUNK_SIZE + 5);
    }
}
