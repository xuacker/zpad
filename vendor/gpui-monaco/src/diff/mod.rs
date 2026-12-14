//! Line diffing: a port of Monaco's default ("advanced") lines diff computer
//! (`vs/editor/common/diff`, MIT licensed), as used by Monaco's diff editor.
//!
//! [`compute_diff`] diffs two texts given as lines and returns the changed
//! line ranges, the character-level changes inside them and, optionally,
//! blocks of moved code. The results match Monaco's exactly (verified
//! against Monaco's diffing fixtures). [`compute_legacy_diff`] is Monaco's
//! legacy computer (`diffAlgorithm: 'legacy'`).
//!
//! # Coordinates
//!
//! Everything uses Monaco's coordinates so results compare 1:1 with Monaco:
//!
//! - Line numbers are **1-based**. A [`LineRange`] is
//!   `[start_line_number, end_line_number_exclusive)`.
//! - A [`Position`]/[`Range`] column is **1-based** and counts **UTF-16 code
//!   units** (like JavaScript string offsets).
//!
//! Use [`Position::to_point_utf16`], [`Range::to_point_utf16_range`] and
//! [`LineRange::to_rows`] to convert to the editor's 0-based
//! [`text::PointUtf16`] coordinates.
//!
//! The input lines must not contain line breaks.

mod algorithms;
mod computer;
mod heuristics;
mod lcs;
mod legacy;
#[cfg(test)]
mod legacy_tests;
mod mapping;
mod moves;
pub(crate) mod range;
mod sequences;
#[cfg(test)]
mod tests;

pub(crate) use mapping::line_range_mapping_from_range_mappings;
pub use mapping::{DetailedLineRangeMapping, LineRangeMapping, RangeMapping};
pub use range::{LineRange, Position, Range};

/// Options for [`compute_diff`] (Monaco's `ILinesDiffComputerOptions`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffOptions {
    /// Treat lines that differ only in leading/trailing whitespace as equal
    /// (no character-level changes are reported for such differences).
    pub ignore_trim_whitespace: bool,
    /// Ignore whitespace-only lines entirely. Changes are mapped back to the
    /// original line numbers, so navigation still points at the real text.
    pub ignore_blank_lines: bool,
    /// The time budget in milliseconds; 0 means no limit. When it runs out
    /// the remaining work falls back to coarse results and
    /// [`LinesDiff::hit_timeout`] is set.
    pub max_computation_time_ms: u64,
    /// Whether to detect moved blocks of code ([`LinesDiff::moves`]).
    pub compute_moves: bool,
    /// Extend character-level changes to whole sub-words (`fooBar` has the
    /// sub-words `foo` and `Bar`) when much of the sub-word changed.
    pub extend_to_subwords: bool,
}

impl Default for DiffOptions {
    /// Monaco's diff editor defaults: ignore trim whitespace, 5 s time
    /// budget, no moves, no sub-word extension.
    fn default() -> Self {
        Self {
            ignore_trim_whitespace: true,
            ignore_blank_lines: false,
            max_computation_time_ms: 5000,
            compute_moves: false,
            extend_to_subwords: false,
        }
    }
}

/// The result of [`compute_diff`] (Monaco's `LinesDiff`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinesDiff {
    /// The changes, sorted, with at least one unchanged line between any two.
    pub changes: Vec<DetailedLineRangeMapping>,
    /// Moved blocks, sorted by original line range. The original ranges (and
    /// the modified ranges) are disjoint but may touch.
    pub moves: Vec<MovedText>,
    /// Whether the time budget ran out; the diff may then be an
    /// approximation and the user could be offered a rerun with more time.
    pub hit_timeout: bool,
}

/// A block of lines that moved (Monaco's `MovedText`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovedText {
    /// Where the block was in the original and where it is in the modified
    /// text.
    pub line_range_mapping: LineRangeMapping,
    /// The diff from the original block to the moved block, contained in
    /// [`Self::line_range_mapping`]; empty if the text only moved.
    pub changes: Vec<DetailedLineRangeMapping>,
}

impl MovedText {
    /// Swaps original and modified.
    pub fn flip(&self) -> Self {
        Self {
            line_range_mapping: self.line_range_mapping.flip(),
            changes: self
                .changes
                .iter()
                .map(DetailedLineRangeMapping::flip)
                .collect(),
        }
    }
}

/// Encodes lines as UTF-16; an empty slice becomes a single empty line (a
/// text always has at least one line).
fn to_utf16_lines<S: AsRef<str>>(lines: &[S]) -> Vec<Vec<u16>> {
    if lines.is_empty() {
        return vec![Vec::new()];
    }
    lines
        .iter()
        .map(|line| line.as_ref().encode_utf16().collect())
        .collect()
}

/// Computes the diff from `original` to `modified`, both given as lines
/// without line breaks (Monaco's `DefaultLinesDiffComputer.computeDiff`).
///
/// An empty slice is treated like a single empty line. See the [module
/// docs](self) for the coordinate conventions of the result.
///
/// ```
/// use gpui_monaco::diff::{DiffOptions, compute_diff};
///
/// let diff = compute_diff(&["let a = 1;"], &["let b = 1;"], &DiffOptions::default());
/// assert_eq!(diff.changes.len(), 1);
/// let inner = diff.changes[0].inner_changes[0];
/// assert_eq!(inner.original_range.to_string(), "[1,5 -> 1,6]");
/// ```
pub fn compute_diff<S: AsRef<str>>(
    original: &[S],
    modified: &[S],
    options: &DiffOptions,
) -> LinesDiff {
    if !options.ignore_blank_lines {
        return computer::compute_diff(
            &to_utf16_lines(original),
            &to_utf16_lines(modified),
            options,
        );
    }
    let (original_lines, original_map) = without_blank_lines(original);
    let (modified_lines, modified_map) = without_blank_lines(modified);
    let mut diff = computer::compute_diff(
        &to_utf16_lines(&original_lines),
        &to_utf16_lines(&modified_lines),
        options,
    );
    remap_blank_lines(
        &mut diff,
        &original_map,
        original.len(),
        &modified_map,
        modified.len(),
    );
    diff
}

/// Filters whitespace-only lines and remembers the original 0-based row of
/// every kept line.
fn without_blank_lines<S: AsRef<str>>(lines: &[S]) -> (Vec<String>, Vec<usize>) {
    let mut kept = Vec::new();
    let mut map = Vec::new();
    for (row, line) in lines.iter().enumerate() {
        if !line.as_ref().trim().is_empty() {
            kept.push(line.as_ref().to_string());
            map.push(row);
        }
    }
    (kept, map)
}

/// Maps a 1-based line number in the filtered text back to the original text.
fn original_line(line: usize, map: &[usize], total: usize) -> usize {
    if line == 0 || map.is_empty() {
        return 1;
    }
    map.get(line - 1)
        .map(|row| row + 1)
        .unwrap_or(total + 1)
}

fn remap_line_range(range: LineRange, map: &[usize], total: usize) -> LineRange {
    if map.is_empty() {
        return LineRange::new(1, 1);
    }
    let start = original_line(range.start_line_number, map, total);
    let end = if range.end_line_number_exclusive > range.start_line_number {
        map.get(range.end_line_number_exclusive.saturating_sub(2))
            .map(|row| row + 2)
            .unwrap_or(total + 1)
            .max(start)
    } else {
        start
    };
    LineRange::new(start, end)
}

fn remap_range(range: Range, map: &[usize], total: usize) -> Range {
    Range::new(
        original_line(range.start_line_number, map, total),
        range.start_column,
        original_line(range.end_line_number, map, total),
        range.end_column,
    )
}

fn remap_mapping(
    mapping: &DetailedLineRangeMapping,
    original_map: &[usize],
    original_total: usize,
    modified_map: &[usize],
    modified_total: usize,
) -> DetailedLineRangeMapping {
    DetailedLineRangeMapping::new(
        remap_line_range(mapping.original, original_map, original_total),
        remap_line_range(mapping.modified, modified_map, modified_total),
        mapping
            .inner_changes
            .iter()
            .map(|inner| {
                RangeMapping::new(
                    remap_range(inner.original_range, original_map, original_total),
                    remap_range(inner.modified_range, modified_map, modified_total),
                )
            })
            .collect(),
    )
}

fn remap_blank_lines(
    diff: &mut LinesDiff,
    original_map: &[usize],
    original_total: usize,
    modified_map: &[usize],
    modified_total: usize,
) {
    diff.changes = diff
        .changes
        .iter()
        .map(|change| {
            remap_mapping(
                change,
                original_map,
                original_total,
                modified_map,
                modified_total,
            )
        })
        .collect();
    diff.moves = diff
        .moves
        .iter()
        .map(|moved| MovedText {
            line_range_mapping: LineRangeMapping::new(
                remap_line_range(
                    moved.line_range_mapping.original,
                    original_map,
                    original_total,
                ),
                remap_line_range(
                    moved.line_range_mapping.modified,
                    modified_map,
                    modified_total,
                ),
            ),
            changes: moved
                .changes
                .iter()
                .map(|change| {
                    remap_mapping(
                        change,
                        original_map,
                        original_total,
                        modified_map,
                        modified_total,
                    )
                })
                .collect(),
        })
        .collect();
}

/// Computes the diff from `original` to `modified` with Monaco's legacy
/// algorithm (Monaco's `LegacyLinesDiffComputer.computeDiff`, used for
/// `diffAlgorithm: 'legacy'`): a Myers line diff on trimmed lines, then a
/// character diff within each changed block of fewer than 20 lines.
///
/// Honors [`DiffOptions::ignore_trim_whitespace`] and
/// [`DiffOptions::max_computation_time_ms`]; never computes moves, so
/// [`LinesDiff::moves`] is always empty. A change's
/// [`inner_changes`](DetailedLineRangeMapping::inner_changes) is empty when
/// Monaco computes none (large blocks, pure insertions/deletions, an empty
/// side).
///
/// ```
/// use gpui_monaco::diff::{DiffOptions, compute_legacy_diff};
///
/// let diff = compute_legacy_diff(&["let a = 1;"], &["let b = 1;"], &DiffOptions::default());
/// assert_eq!(diff.changes.len(), 1);
/// let inner = diff.changes[0].inner_changes[0];
/// assert_eq!(inner.original_range.to_string(), "[1,5 -> 1,6]");
/// ```
pub fn compute_legacy_diff<S: AsRef<str>>(
    original: &[S],
    modified: &[S],
    options: &DiffOptions,
) -> LinesDiff {
    if !options.ignore_blank_lines {
        return legacy::compute_legacy_diff(
            &to_utf16_lines(original),
            &to_utf16_lines(modified),
            options,
        );
    }
    let (original_lines, original_map) = without_blank_lines(original);
    let (modified_lines, modified_map) = without_blank_lines(modified);
    let mut diff = legacy::compute_legacy_diff(
        &to_utf16_lines(&original_lines),
        &to_utf16_lines(&modified_lines),
        options,
    );
    remap_blank_lines(
        &mut diff,
        &original_map,
        original.len(),
        &modified_map,
        modified.len(),
    );
    diff
}
