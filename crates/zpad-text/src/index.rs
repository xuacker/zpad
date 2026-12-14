use std::ops::Range;

use memchr::memchr2;

/// Every block checkpoint covers this many bytes. 1 GiB therefore costs 256
/// checkpoints instead of one offset per line.
pub const DEFAULT_BLOCK_SIZE: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Block {
    /// Byte offset where the block starts.
    start: u64,
    /// Index of the line containing `start`.
    line: u64,
    /// Start of the line containing `start`; it may be before `start`.
    line_start: u64,
}

/// Two-level line index: block checkpoints plus block-local scans.
#[derive(Clone, Debug)]
pub struct LineIndex {
    block_size: usize,
    len: u64,
    blocks: Vec<Block>,
    line_count: u64,
}

impl LineIndex {
    /// Builds the checkpoint table and the total line count. Lines end at
    /// LF, CRLF or a lone CR; the final empty line after a terminator counts,
    /// matching the editor's line numbering.
    pub fn build(text: &[u8], block_size: usize) -> Self {
        assert!(block_size > 0, "block size must be positive");
        let len = text.len();
        let mut blocks = Vec::with_capacity(len / block_size + 2);
        let mut next_block = 0usize;
        let mut line = 0u64;
        let mut line_start = 0u64;

        let mut search = 0usize;
        while search < len {
            let Some(relative) = memchr2(b'\r', b'\n', &text[search..]) else {
                break;
            };
            let at = search + relative;
            let end = if text[at] == b'\r' && text.get(at + 1) == Some(&b'\n') {
                at + 2
            } else {
                at + 1
            };
            // Starts before the end of the terminator belong to this line.
            while next_block < end {
                blocks.push(Block {
                    start: next_block as u64,
                    line,
                    line_start,
                });
                next_block += block_size;
            }
            line += 1;
            line_start = end as u64;
            // Skip both bytes of CRLF so the LF is not counted again.
            search = end;
        }
        while next_block <= len {
            blocks.push(Block {
                start: next_block as u64,
                line,
                line_start,
            });
            next_block += block_size;
        }

        Self {
            block_size,
            len: len as u64,
            blocks,
            line_count: line + 1,
        }
    }

    pub fn block_size(&self) -> usize {
        self.block_size
    }

    pub fn line_count(&self) -> u64 {
        self.line_count
    }

    pub fn byte_len(&self) -> u64 {
        self.len
    }

    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// Heap held by the checkpoint table (the document bytes are outside
    /// this index).
    pub fn memory_bytes(&self) -> usize {
        self.blocks.capacity() * std::mem::size_of::<Block>()
    }

    /// Byte offset where `line` starts. The index is only a checkpoint
    /// table, so this scans at most the block containing the line.
    pub fn line_start(&self, text: &[u8], line: u64) -> Option<u64> {
        if line >= self.line_count {
            return None;
        }
        let index = self
            .blocks
            .partition_point(|block| block.line <= line)
            .saturating_sub(1);
        let block = self.blocks[index];
        let mut start = block.line_start;
        for _ in block.line..line {
            let (_, end) = next_break(text, start as usize)?;
            start = end as u64;
        }
        Some(start)
    }

    /// Line containing `offset`. The offset may be the document length.
    pub fn line_of_offset(&self, text: &[u8], offset: u64) -> Option<u64> {
        if offset > self.len {
            return None;
        }
        let index = self
            .blocks
            .partition_point(|block| block.start <= offset)
            .saturating_sub(1);
        let block = self.blocks[index];
        let start = block.start as usize;
        let end = offset as usize;
        let mut count = 0u64;
        let mut at = start;

        // A block can start on the LF half of a CRLF; that LF is not a
        // second line break.
        if at > 0 && at < text.len() && text[at] == b'\n' && text[at - 1] == b'\r' {
            if end > at {
                count = 1;
            }
            at += 1;
        }
        while at < end {
            match text[at] {
                b'\r' => {
                    let break_end = if text.get(at + 1) == Some(&b'\n') {
                        at + 2
                    } else {
                        at + 1
                    };
                    // A cursor within CRLF/CR/LF still belongs to the line
                    // ending there; only a position after the terminator
                    // starts the next line.
                    if break_end <= end {
                        count += 1;
                    }
                    at = break_end;
                }
                b'\n' => {
                    let break_end = at + 1;
                    if break_end <= end {
                        count += 1;
                    }
                    at = break_end;
                }
                _ => at += 1,
            }
        }
        Some(block.line + count)
    }

    /// Byte ranges for up to `count` consecutive lines, resolving the first
    /// line start once and then following terminators. The virtual renderer
    /// uses this instead of calling `line_range` per visible row, which would
    /// rescan the block for every row.
    pub fn line_ranges(&self, text: &[u8], first: u64, count: usize) -> Vec<Range<u64>> {
        if count == 0 || first >= self.line_count {
            return Vec::new();
        }
        let mut ranges = Vec::with_capacity(count.min(256));
        let mut start = match self.line_start(text, first) {
            Some(start) => start,
            None => return ranges,
        };
        let len = self.len;
        let mut line = first;
        while ranges.len() < count && line < self.line_count {
            let (end, next) = if start >= len {
                (len, len)
            } else {
                match next_break(text, start as usize) {
                    Some((break_at, after)) => (break_at as u64, after as u64),
                    None => (len, len),
                }
            };
            ranges.push(start..end);
            start = next;
            line += 1;
        }
        ranges
    }

    /// Byte range of a line without its terminator (a CR before LF is
    /// excluded). The final empty line has an empty range.
    pub fn line_range(&self, text: &[u8], line: u64) -> Option<Range<u64>> {
        let start = self.line_start(text, line)?;
        let len = self.len;
        let end = if start >= len {
            len
        } else {
            match next_break(text, start as usize) {
                Some((break_at, _)) => break_at as u64,
                None => len,
            }
        };
        let end = if end > start && text[end as usize - 1] == b'\r' {
            end - 1
        } else {
            end
        };
        Some(start..end)
    }

    /// Byte position of the first line terminator and the position after it.
    pub fn next_line(&self, text: &[u8], offset: u64) -> Option<(u64, u64)> {
        next_break(text, offset as usize).map(|(break_at, end)| (break_at as u64, end as u64))
    }
}

/// Finds the next CR/LF and returns `(terminator_start, after_terminator)`.
fn next_break(text: &[u8], from: usize) -> Option<(usize, usize)> {
    let at = memchr2(b'\r', b'\n', text.get(from..)?)? + from;
    let end = if text[at] == b'\r' && text.get(at + 1) == Some(&b'\n') {
        at + 2
    } else {
        at + 1
    };
    Some((at, end))
}

/// A naive line-start table used only by tests and benchmarks to validate
/// the checkpoint index.
#[doc(hidden)]
#[allow(dead_code)]
pub fn naive_line_starts(text: &[u8]) -> Vec<u64> {
    let mut starts = vec![0];
    let mut at = 0usize;
    while at < text.len() {
        match text[at] {
            b'\r' => {
                let end = if text.get(at + 1) == Some(&b'\n') {
                    at + 2
                } else {
                    at + 1
                };
                starts.push(end as u64);
                at = end;
            }
            b'\n' => {
                at += 1;
                starts.push(at as u64);
            }
            _ => at += 1,
        }
    }
    starts
}

/// Finds the next line terminator from a raw slice, for unbounded line
/// scans. The virtual view uses the bounded `MmapDocument::first_lines`
/// instead; this helper stays for callers that already know the line is
/// small.
#[doc(hidden)]
#[allow(dead_code)]
pub fn first_line_span(text: &[u8], from: usize) -> Option<(Range<usize>, usize)> {
    if from > text.len() {
        return None;
    }
    match next_break(text, from) {
        Some((break_at, end)) => {
            let content_end = if text[break_at] == b'\r' {
                break_at
            } else if break_at > from && text[break_at - 1] == b'\r' {
                break_at - 1
            } else {
                break_at
            };
            Some((from..content_end, end))
        }
        None => Some((from..text.len(), text.len())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(text: &[u8], block_size: usize) {
        let index = LineIndex::build(text, block_size);
        let starts = naive_line_starts(text);
        assert_eq!(index.line_count() as usize, starts.len(), "{text:?}");
        for (line, &want) in starts.iter().enumerate() {
            assert_eq!(
                index.line_start(text, line as u64),
                Some(want),
                "line {line} of {text:?}"
            );
        }
        for offset in 0..=text.len() {
            let want = starts.partition_point(|&start| start <= offset as u64) - 1;
            assert_eq!(
                index.line_of_offset(text, offset as u64),
                Some(want as u64),
                "offset {offset} of {text:?}"
            );
        }
        for (line, &start) in starts.iter().enumerate() {
            let want_end = starts
                .get(line + 1)
                .map(|&next| {
                    let mut end = next as usize;
                    if end > 0 && text[end - 1] == b'\n' {
                        end -= 1;
                    }
                    if end > start as usize && text[end - 1] == b'\r' {
                        end -= 1;
                    }
                    end
                })
                .unwrap_or(text.len());
            assert_eq!(
                index.line_range(text, line as u64),
                Some(start..want_end as u64),
                "range {line} of {text:?}"
            );
        }
        for first in 0..starts.len() {
            let count = starts.len() - first;
            let ranges = index.line_ranges(text, first as u64, count);
            let want = (first..starts.len())
                .filter_map(|line| index.line_range(text, line as u64))
                .collect::<Vec<_>>();
            assert_eq!(ranges, want, "ranges {first}.. of {text:?}");
        }
    }

    #[test]
    fn lf_crlf_cr_and_empty_lines() {
        for text in [
            b"".as_slice(),
            b"a",
            b"a\n",
            b"a\nb",
            b"a\n\nb\n",
            b"a\r\nb\r\n",
            b"a\rb\r",
            b"a\r\nb\rc\n",
            b"\n\n\n",
        ] {
            for block_size in [1, 2, 3, 4, 7, 16, DEFAULT_BLOCK_SIZE] {
                check(text, block_size);
            }
        }
    }

    #[test]
    fn long_lines_and_block_boundaries() {
        let mut text = vec![b'x'; 40];
        text.extend_from_slice(b"\r\n");
        text.extend_from_slice(b"tail");
        for block_size in [1, 3, 5, 8, 40, 41] {
            check(&text, block_size);
        }
        let huge = vec![b'y'; 100_000];
        let index = LineIndex::build(&huge, 4096);
        assert_eq!(index.line_count(), 1);
        assert_eq!(index.line_start(&huge, 0), Some(0));
        assert_eq!(index.line_of_offset(&huge, 99_999), Some(0));
    }
}
