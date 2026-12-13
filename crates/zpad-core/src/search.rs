use std::sync::atomic::{AtomicBool, Ordering};

use regex::{Regex, RegexBuilder};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchOptions {
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub start: usize,
    pub end: usize,
    pub line: usize,
    pub column: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    #[error("invalid regular expression: {0}")]
    Regex(String),
}

/// A compiled query, reusable across the open documents of one search so a
/// regular expression is parsed and compiled only once.
pub struct Searcher {
    regex: Option<Regex>,
}

impl Searcher {
    /// Compiles `query` once. An empty query matches nothing.
    pub fn new(query: &str, options: SearchOptions) -> Result<Self, SearchError> {
        if query.is_empty() {
            return Ok(Self { regex: None });
        }
        let pattern = if options.regex {
            query.to_string()
        } else {
            regex::escape(query)
        };
        let pattern = if options.whole_word {
            format!(r"\b(?:{pattern})\b")
        } else {
            pattern
        };
        let regex = RegexBuilder::new(&pattern)
            .case_insensitive(!options.case_sensitive)
            // Line anchors behave per line like other editors; a query that
            // spans lines lets `.` cross newlines as well.
            .multi_line(true)
            .dot_matches_new_line(query.contains('\n'))
            .build()
            .map_err(|err| SearchError::Regex(err.to_string()))?;
        Ok(Self { regex: Some(regex) })
    }

    /// Finds up to `max` matches in `text`. Offsets are byte offsets.
    pub fn search(&self, text: &str, max: usize) -> Vec<Hit> {
        self.search_cancellable(text, max, None).0
    }

    /// Finds up to `max` matches, stopping early when `cancel` becomes set.
    /// It reports `(hits, cancelled)`; a cancelled scan's partial hits are the
    /// caller's to discard.
    pub fn search_cancellable(
        &self,
        text: &str,
        max: usize,
        cancel: Option<&AtomicBool>,
    ) -> (Vec<Hit>, bool) {
        let Some(regex) = self.regex.as_ref() else {
            return (Vec::new(), false);
        };
        if max == 0 {
            return (Vec::new(), false);
        }
        let mut hits = Vec::new();
        let mut line = 0usize;
        let mut line_start = 0usize;
        let mut scanned = 0usize;
        for found in regex.find_iter(text) {
            if hits.len() >= max {
                break;
            }
            if let Some(cancel) = cancel
                && cancel.load(Ordering::Relaxed)
            {
                return (hits, true);
            }
            let start = found.start();
            let end = found.end();
            // Count newlines only from the previous hit's start, not from zero.
            for (index, byte) in text.as_bytes()[scanned..start].iter().enumerate() {
                if *byte == b'\n' {
                    line += 1;
                    line_start = scanned + index + 1;
                }
            }
            scanned = start;
            hits.push(Hit {
                start,
                end,
                line,
                column: start - line_start,
            });
        }
        (hits, false)
    }
}

/// Finds up to `max` matches in `text`. Offsets are byte offsets.
pub fn search(
    text: &str,
    query: &str,
    options: SearchOptions,
    max: usize,
) -> Result<Vec<Hit>, SearchError> {
    Ok(Searcher::new(query, options)?.search(text, max))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_case_and_whole_word() {
        let options = SearchOptions::default();
        let hits = search("Foo foo food", "foo", options, 100).unwrap();
        assert_eq!(hits.len(), 3);
        let options = SearchOptions {
            case_sensitive: true,
            whole_word: true,
            regex: false,
        };
        let hits = search("Foo foo food", "foo", options, 100).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].start, 4);
    }

    #[test]
    fn regex_and_line_positions() {
        let options = SearchOptions {
            regex: true,
            ..Default::default()
        };
        let hits = search("a\nabc\n", "a.c", options, 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 1);
        assert_eq!(hits[0].column, 0);
        assert!(search("x", "(", options, 10).is_err());
    }

    #[test]
    fn multiline_regex_and_line_anchors() {
        let options = SearchOptions {
            regex: true,
            ..Default::default()
        };
        let hits = search("start\nmiddle\nend", "start\n.*end", options, 10).unwrap();
        assert_eq!(hits.len(), 1, "a multiline query should span newlines");
        let hits = search("one\ntwo\nthree", r"^two$", options, 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 1);
        assert_eq!(hits[0].column, 0);
    }

    #[test]
    fn caps_results() {
        let hits = search("aaaa", "a", SearchOptions::default(), 2).unwrap();
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn searcher_is_reusable_and_cancellable() {
        let searcher = Searcher::new("needle", SearchOptions::default()).unwrap();
        assert_eq!(searcher.search("needle here\nno", 10).len(), 1);
        let cancel = AtomicBool::new(true);
        let (hits, cancelled) = searcher.search_cancellable("needle", 10, Some(&cancel));
        assert!(hits.is_empty());
        assert!(cancelled);
        let empty = Searcher::new("", SearchOptions::default()).unwrap();
        assert!(empty.search("anything", 10).is_empty());
    }
}
