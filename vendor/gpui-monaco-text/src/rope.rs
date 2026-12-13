//! A rope: text stored as small chunks in a [`SumTree`], so edits, slicing and
//! coordinate conversions are `O(log n)`.

use std::cmp::Ordering;
use std::fmt;
use std::ops::Range;

use arrayvec::ArrayString;
use sum_tree::{Bias, ContextLessSummary, Dimension, Item, SeekTarget, SumTree};

use crate::point::{Location, OffsetUtf16, Point, PointUtf16, Target};

/// Maximum bytes per chunk. Chunks are split on char boundaries, so a chunk can
/// be up to 3 bytes shorter than this. Larger chunks trade a little
/// copy-on-edit work for much less per-chunk and sum-tree overhead: a 20 MB
/// file would otherwise be ~80,000 256-byte chunks.
pub(crate) const CHUNK_MAX: usize = 4096;

#[derive(Clone, Default)]
struct Chunk(ArrayString<CHUNK_MAX>);

impl Item for Chunk {
    type Summary = TextSummary;

    fn summary(&self, _: ()) -> TextSummary {
        TextSummary::from(self.0.as_str())
    }
}

/// Aggregate measurements of a span of text.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct TextSummary {
    /// The extent of the text in every coordinate space.
    pub extent: Location,
    /// Chars on the first line (before the first `\n`).
    pub first_line_chars: u32,
    /// Chars on the last line (after the last `\n`).
    pub last_line_chars: u32,
    /// Row (relative to the start of the span) of the longest line by chars.
    pub longest_row: u32,
    /// Chars on [`longest_row`](Self::longest_row), excluding the newline.
    pub longest_row_chars: u32,
}

impl TextSummary {
    /// Length in bytes.
    pub fn len(&self) -> usize {
        self.extent.offset
    }

    /// Whether the span contains no text.
    pub fn is_empty(&self) -> bool {
        self.extent.offset == 0
    }

    /// The extent as a [`Point`]: the number of newlines and the byte length of the last line.
    pub fn lines(&self) -> Point {
        self.extent.point
    }
}

impl From<&str> for TextSummary {
    fn from(text: &str) -> Self {
        if text.is_ascii() {
            Self::from_ascii(text)
        } else {
            Self::from_chars(text)
        }
    }
}

impl TextSummary {
    /// [`TextSummary::from`] for ASCII text, where every char is one byte
    /// and one UTF-16 unit: measured a line at a time.
    fn from_ascii(text: &str) -> Self {
        let mut row = 0;
        let mut first_line_chars = None;
        let mut line_start = 0;
        let mut longest_row = 0;
        let mut longest_row_chars = 0;
        // Chunks are short and so are lines: a plain loop beats searching
        // for each `\n`.
        for (ix, &byte) in text.as_bytes().iter().enumerate() {
            if byte == b'\n' {
                let line_chars = (ix - line_start) as u32;
                first_line_chars.get_or_insert(line_chars);
                if line_chars > longest_row_chars {
                    longest_row = row;
                    longest_row_chars = line_chars;
                }
                row += 1;
                line_start = ix + 1;
            }
        }
        let len = text.len();
        let line_chars = (len - line_start) as u32;
        let first_line_chars = first_line_chars.unwrap_or(line_chars);
        if line_chars > longest_row_chars {
            longest_row = row;
            longest_row_chars = line_chars;
        }
        Self {
            extent: Location {
                offset: len,
                offset_utf16: OffsetUtf16(len),
                point: Point::new(row, line_chars),
                point_utf16: PointUtf16::new(row, line_chars),
                chars: len,
            },
            first_line_chars,
            last_line_chars: line_chars,
            longest_row,
            longest_row_chars,
        }
    }

    /// [`TextSummary::from`], a char at a time.
    fn from_chars(text: &str) -> Self {
        let mut extent = Location::default();
        let mut first_line_chars = 0;
        let mut line_chars = 0u32;
        let mut longest_row = 0;
        let mut longest_row_chars = 0;
        for ch in text.chars() {
            if ch == '\n' {
                if extent.point.row == 0 {
                    first_line_chars = line_chars;
                }
                if line_chars > longest_row_chars {
                    longest_row = extent.point.row;
                    longest_row_chars = line_chars;
                }
                line_chars = 0;
            } else {
                line_chars += 1;
            }
            extent.advance(ch);
        }
        if extent.point.row == 0 {
            first_line_chars = line_chars;
        }
        if line_chars > longest_row_chars {
            longest_row = extent.point.row;
            longest_row_chars = line_chars;
        }
        Self {
            extent,
            first_line_chars,
            last_line_chars: line_chars,
            longest_row,
            longest_row_chars,
        }
    }
}

impl ContextLessSummary for TextSummary {
    fn zero() -> Self {
        Self::default()
    }

    fn add_summary(&mut self, other: &Self) {
        let joined_line_chars = self.last_line_chars + other.first_line_chars;
        if joined_line_chars > self.longest_row_chars {
            self.longest_row = self.extent.point.row;
            self.longest_row_chars = joined_line_chars;
        }
        if other.longest_row_chars > self.longest_row_chars {
            self.longest_row = self.extent.point.row + other.longest_row;
            self.longest_row_chars = other.longest_row_chars;
        }
        if self.extent.point.row == 0 {
            self.first_line_chars += other.first_line_chars;
        }
        if other.extent.point.row == 0 {
            self.last_line_chars += other.first_line_chars;
        } else {
            self.last_line_chars = other.last_line_chars;
        }
        let e = &mut self.extent;
        let o = &other.extent;
        e.offset += o.offset;
        e.offset_utf16 += o.offset_utf16;
        e.chars += o.chars;
        e.point += o.point;
        e.point_utf16 += o.point_utf16;
    }
}

macro_rules! extent_dimension {
    ($ty:ty, $field:ident) => {
        impl<'a> Dimension<'a, TextSummary> for $ty {
            fn zero(_: ()) -> Self {
                Default::default()
            }

            fn add_summary(&mut self, summary: &'a TextSummary, _: ()) {
                *self += summary.extent.$field;
            }
        }
    };
}

extent_dimension!(usize, offset);
extent_dimension!(Point, point);
extent_dimension!(PointUtf16, point_utf16);
extent_dimension!(OffsetUtf16, offset_utf16);

struct Seek<T>(T);

impl<'a, T: Target> SeekTarget<'a, TextSummary, TextSummary> for Seek<T> {
    fn cmp(&self, cursor_location: &TextSummary, _: ()) -> Ordering {
        self.0.cmp_location(&cursor_location.extent)
    }
}

/// The point of `offset` in `chunk`, which starts at `start` (clamped to a
/// char boundary, like [`Rope::locate`]).
fn point_in_chunk(start: Location, chunk: Option<&Chunk>, offset: usize) -> Point {
    let Some(chunk) = chunk else {
        return start.point;
    };
    let text = chunk.0.as_str();
    let mut local = offset.saturating_sub(start.offset).min(text.len());
    while !text.is_char_boundary(local) {
        local -= 1;
    }
    let prefix = &text.as_bytes()[..local];
    match prefix.iter().rposition(|&b| b == b'\n') {
        Some(last) => Point::new(
            start.point.row + prefix.iter().filter(|&&b| b == b'\n').count() as u32,
            (local - last - 1) as u32,
        ),
        None => Point::new(start.point.row, start.point.column + local as u32),
    }
}

/// An immutable-by-default, cheaply clonable text buffer.
#[derive(Clone, Default)]
pub struct Rope {
    chunks: SumTree<Chunk>,
}

impl Rope {
    /// Creates an empty rope.
    pub fn new() -> Self {
        Self::default()
    }

    /// Summary of the whole text.
    pub fn summary(&self) -> TextSummary {
        *self.chunks.summary()
    }

    /// Length in bytes.
    pub fn len(&self) -> usize {
        self.chunks.summary().extent.offset
    }

    /// Whether the rope contains no text.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Length in UTF-16 code units.
    pub fn len_utf16(&self) -> OffsetUtf16 {
        self.chunks.summary().extent.offset_utf16
    }

    /// The position just past the last character.
    pub fn max_point(&self) -> Point {
        self.chunks.summary().extent.point
    }

    /// [`Rope::max_point`] with a UTF-16 column.
    pub fn max_point_utf16(&self) -> PointUtf16 {
        self.chunks.summary().extent.point_utf16
    }

    /// Number of lines. An empty rope has one (empty) line, like Monaco.
    pub fn line_count(&self) -> u32 {
        self.max_point().row + 1
    }

    /// Appends `text`.
    pub fn push(&mut self, mut text: &str) {
        if text.is_empty() {
            return;
        }
        // Top up the last chunk first so repeated small pushes stay compact.
        self.chunks.update_last(
            |last| {
                let room = CHUNK_MAX - last.0.len();
                if room > 0 {
                    let take = floor_char_boundary(text, room);
                    last.0.push_str(&text[..take]);
                    text = &text[take..];
                }
            },
            (),
        );
        if text.is_empty() {
            return;
        }
        let mut chunks = Vec::with_capacity(text.len() / CHUNK_MAX + 1);
        while !text.is_empty() {
            let take = floor_char_boundary(text, CHUNK_MAX);
            let mut chunk = ArrayString::new();
            chunk.push_str(&text[..take]);
            chunks.push(Chunk(chunk));
            text = &text[take..];
        }
        self.chunks.extend(chunks, ());
    }

    /// Appends another rope.
    pub fn append(&mut self, other: Rope) {
        let mut other_chunks = other.chunks;
        // Merge a small boundary pair so chunks don't degrade into slivers.
        if let (Some(last), Some(first)) = (self.chunks.last(), other_chunks.first())
            && last.0.len() + first.0.len() <= CHUNK_MAX
        {
            let first = first.0;
            self.chunks.update_last(|last| last.0.push_str(&first), ());
            let rest = {
                let mut cursor = other_chunks.cursor::<usize>(());
                cursor.seek(&first.len(), Bias::Right);
                cursor.suffix()
            };
            other_chunks = rest;
        }
        self.chunks.append(other_chunks, ());
    }

    /// The text in `range` (byte offsets, clamped to the rope) as a new rope.
    pub fn slice(&self, range: Range<usize>) -> Rope {
        let end = range.end.min(self.len());
        let start = range.start.min(end);
        let mut result = Rope::new();
        let mut cursor = self.chunks.cursor::<usize>(());
        cursor.seek(&start, Bias::Right);
        if let Some(chunk) = cursor.item() {
            let chunk_start = *cursor.start();
            let local_end = end.min(cursor.end()) - chunk_start;
            result.push(&chunk.0[start - chunk_start..local_end]);
            if end > cursor.end() {
                cursor.next();
                result.append(Rope {
                    chunks: cursor.slice(&end, Bias::Right),
                });
                if let Some(chunk) = cursor.item() {
                    result.push(&chunk.0[..end - cursor.start()]);
                }
            }
        }
        result
    }

    /// Replaces the bytes in `range` with `text`.
    pub fn replace(&mut self, range: Range<usize>, text: &str) {
        let len = self.len();
        let mut result = self.slice(0..range.start);
        result.push(text);
        result.append(self.slice(range.end..len));
        *self = result;
    }

    /// Resolves `target` to a [`Location`] in every coordinate space.
    ///
    /// Targets past the end clamp to the end. Point targets with a column past
    /// the end of their row clamp to the end of that row. Targets that fall in
    /// the middle of a character clamp to the start of that character.
    pub fn locate<T: Target>(&self, target: T) -> Location {
        let mut cursor = self.chunks.cursor::<TextSummary>(());
        cursor.seek(&Seek(target), Bias::Left);
        let mut location = cursor.start().extent;
        if let Some(chunk) = cursor.item() {
            for ch in chunk.0.chars() {
                let mut next = location;
                next.advance(ch);
                match target.cmp_location(&next) {
                    Ordering::Less => break,
                    Ordering::Equal => {
                        location = next;
                        break;
                    }
                    Ordering::Greater => location = next,
                }
            }
        }
        location
    }

    /// Converts a byte offset to a [`Point`], clamping like [`Rope::locate`].
    pub fn offset_to_point(&self, offset: usize) -> Point {
        // `locate` without its char-by-char walk: count line breaks in the
        // chunk's bytes (this is hot, e.g. for thousands of view zones).
        let mut cursor = self.chunks.cursor::<TextSummary>(());
        cursor.seek(&Seek(offset), Bias::Left);
        point_in_chunk(cursor.start().extent, cursor.item(), offset)
    }

    /// [`Rope::offset_to_point`] for each of `offsets`, which must be
    /// sorted: one cursor moves forward through them, much cheaper than a
    /// seek each.
    pub fn offsets_to_points(&self, offsets: &[usize]) -> Vec<Point> {
        let mut cursor = self.chunks.cursor::<TextSummary>(());
        let mut points = Vec::with_capacity(offsets.len());
        for &offset in offsets {
            cursor.seek_forward(&Seek(offset), Bias::Left);
            points.push(point_in_chunk(cursor.start().extent, cursor.item(), offset));
        }
        points
    }

    /// Converts a [`Point`] to a byte offset, clamping like [`Rope::locate`].
    pub fn point_to_offset(&self, point: Point) -> usize {
        let (start, text, local) = self.seek_point(point);
        start.offset + local.min(text.len())
    }

    /// [`Rope::locate`] for a [`Point`] without its char-by-char walk (row
    /// starts and line lengths are hot, e.g. per minimap line): the start
    /// of the chunk with `point`, its text, and the byte in it `point`
    /// clamps to.
    fn seek_point(&self, point: Point) -> (Location, &str, usize) {
        let mut cursor = self.chunks.cursor::<TextSummary>(());
        cursor.seek(&Seek(point), Bias::Left);
        let start = cursor.start().extent;
        let Some(chunk) = cursor.item() else {
            return (start, "", 0);
        };
        let text = chunk.0.as_str();
        // Where `point.row` starts in the chunk, and its column there.
        let (line_start, column) = if point.row == start.point.row {
            (0, start.point.column)
        } else if point.row < start.point.row {
            return (start, text, 0);
        } else {
            let newlines = (point.row - start.point.row) as usize;
            match text.match_indices('\n').nth(newlines - 1) {
                Some((ix, _)) => (ix + 1, 0),
                // The row is past the chunk: its end.
                None => return (start, text, text.len()),
            }
        };
        if point.column < column {
            return (start, text, 0);
        }
        let line_end = text[line_start..]
            .find('\n')
            .map_or(text.len(), |ix| line_start + ix);
        let mut local = line_start
            .saturating_add((point.column - column) as usize)
            .min(line_end);
        while !text.is_char_boundary(local) {
            local -= 1;
        }
        (start, text, local)
    }

    /// [`Rope::locate`] for a [`Point`], measuring only the chunk's text
    /// before it.
    fn locate_point(&self, point: Point) -> Location {
        let (mut location, text, local) = self.seek_point(point);
        let prefix = TextSummary::from(&text[..local]).extent;
        location.offset += prefix.offset;
        location.offset_utf16 += prefix.offset_utf16;
        location.chars += prefix.chars;
        location.point += prefix.point;
        location.point_utf16 += prefix.point_utf16;
        location
    }

    /// Converts a byte offset to a [`PointUtf16`], clamping like [`Rope::locate`].
    pub fn offset_to_point_utf16(&self, offset: usize) -> PointUtf16 {
        self.locate(offset).point_utf16
    }

    /// Converts a [`PointUtf16`] to a byte offset, clamping like [`Rope::locate`].
    pub fn point_utf16_to_offset(&self, point: PointUtf16) -> usize {
        self.locate(point).offset
    }

    /// Converts a byte-column [`Point`] to a UTF-16 [`PointUtf16`], clamping like [`Rope::locate`].
    pub fn point_to_point_utf16(&self, point: Point) -> PointUtf16 {
        self.locate_point(point).point_utf16
    }

    /// Converts a UTF-16 [`PointUtf16`] to a byte-column [`Point`], clamping like [`Rope::locate`].
    pub fn point_utf16_to_point(&self, point: PointUtf16) -> Point {
        self.locate(point).point
    }

    /// Converts a byte offset to a UTF-16 offset, clamping like [`Rope::locate`].
    pub fn offset_to_offset_utf16(&self, offset: usize) -> OffsetUtf16 {
        self.locate(offset).offset_utf16
    }

    /// Converts a UTF-16 offset to a byte offset, clamping like [`Rope::locate`].
    pub fn offset_utf16_to_offset(&self, offset: OffsetUtf16) -> usize {
        self.locate(offset).offset
    }

    /// Moves `offset` onto a char boundary, clamped to the rope.
    pub fn clip_offset(&self, offset: usize, bias: Bias) -> usize {
        if offset >= self.len() {
            return self.len();
        }
        let left = self.locate(offset).offset;
        if left == offset || bias == Bias::Left {
            left
        } else {
            left + self.chars_at(left).next().map_or(0, char::len_utf8)
        }
    }

    /// Clamps `point` to a valid row, a column within that row and a char
    /// boundary.
    pub fn clip_point(&self, point: Point, bias: Bias) -> Point {
        let located = self.locate(point);
        if located.point == point || bias == Bias::Left {
            return located.point;
        }
        // Mid-char with right bias: step over the char unless at end of row.
        match self.chars_at(located.offset).next() {
            Some(ch) if ch != '\n' && located.point.row == point.row => Point::new(
                located.point.row,
                located.point.column + ch.len_utf8() as u32,
            ),
            _ => located.point,
        }
    }

    /// Clamps a UTF-16 point like [`Rope::clip_point`]. A column in the middle
    /// of a surrogate pair is clipped according to `bias`.
    pub fn clip_point_utf16(&self, point: PointUtf16, bias: Bias) -> PointUtf16 {
        let located = self.locate(point);
        if located.point_utf16 == point || bias == Bias::Left {
            return located.point_utf16;
        }
        match self.chars_at(located.offset).next() {
            Some(ch) if ch != '\n' && located.point_utf16.row == point.row => PointUtf16::new(
                located.point_utf16.row,
                located.point_utf16.column + ch.len_utf16() as u32,
            ),
            _ => located.point_utf16,
        }
    }

    /// Monaco's `validateRange`: the start clips left; a non-empty range's end
    /// clips right, so a range never splits a surrogate pair.
    pub fn clip_range_utf16(&self, range: Range<PointUtf16>) -> Range<PointUtf16> {
        let start = self.clip_point_utf16(range.start, Bias::Left);
        if range.start == range.end {
            return start..start;
        }
        let end = self.clip_point_utf16(range.end, Bias::Right).max(start);
        start..end
    }

    /// Byte length of `row`, excluding the newline. Rows past the end are 0.
    pub fn line_len(&self, row: u32) -> u32 {
        if row > self.max_point().row {
            return 0;
        }
        self.locate_point(Point::new(row, u32::MAX)).point.column
    }

    /// Length of `row` in UTF-16 code units, excluding the newline.
    pub fn line_len_utf16(&self, row: u32) -> u32 {
        if row > self.max_point().row {
            return 0;
        }
        self.locate_point(Point::new(row, u32::MAX))
            .point_utf16
            .column
    }

    /// Byte range of `row`, excluding the newline.
    pub fn line_range(&self, row: u32) -> Range<usize> {
        let start = self.point_to_offset(Point::new(row, 0));
        let end = self.point_to_offset(Point::new(row, u32::MAX));
        start..end
    }

    /// The text of `row`, excluding the newline.
    pub fn line(&self, row: u32) -> String {
        self.chunks_in_range(self.line_range(row)).collect()
    }

    /// The UTF-16 code units of `row` (excluding the newline) in `columns`,
    /// like slicing the line's code units: both ends are clamped to the
    /// line's length, an end before the start reads nothing, and a column
    /// inside a surrogate pair splits it. Only the text around `columns` is
    /// read, so this is cheap on a long line. Rows past the end are empty.
    pub fn line_units_utf16(&self, row: u32, columns: Range<u32>) -> Vec<u16> {
        // `locate` clamps to the row's end and to the start of a char, so
        // read from the char holding `columns.start` through the one holding
        // `columns.end` (one unit further reaches past a split surrogate
        // pair), then cut the requested units out of that.
        let start = self.locate(PointUtf16::new(row, columns.start));
        if start.point_utf16.row != row {
            return Vec::new();
        }
        let end = self.point_utf16_to_offset(PointUtf16::new(
            row,
            columns.end.max(columns.start).saturating_add(1),
        ));
        let mut units: Vec<u16> = self
            .chunks_in_range(start.offset..end)
            .flat_map(str::encode_utf16)
            .collect();
        let base = start.point_utf16.column;
        let from = (columns.start.saturating_sub(base) as usize).min(units.len());
        let to = (columns.end.saturating_sub(base) as usize)
            .min(units.len())
            .max(from);
        units.truncate(to);
        units.drain(..from);
        units
    }

    /// Summary of the text in `range`.
    pub fn text_summary_for_range(&self, range: Range<usize>) -> TextSummary {
        let mut summary = TextSummary::default();
        for chunk in self.chunks_in_range(range) {
            ContextLessSummary::add_summary(&mut summary, &TextSummary::from(chunk));
        }
        summary
    }

    /// Iterates the rope's text as `&str` pieces covering `range`.
    pub fn chunks_in_range(&self, range: Range<usize>) -> Chunks<'_> {
        let end = range.end.min(self.len());
        let start = range.start.min(end);
        let mut cursor = self.chunks.cursor::<usize>(());
        cursor.seek(&start, Bias::Right);
        Chunks {
            cursor,
            range: start..end,
            reversed: false,
        }
    }

    /// Iterates `&str` pieces covering `range` from the end to the start.
    pub fn reversed_chunks_in_range(&self, range: Range<usize>) -> Chunks<'_> {
        let end = range.end.min(self.len());
        let start = range.start.min(end);
        let mut cursor = self.chunks.cursor::<usize>(());
        cursor.seek(&end, Bias::Left);
        Chunks {
            cursor,
            range: start..end,
            reversed: true,
        }
    }

    /// Iterates the whole text as `&str` pieces.
    pub fn chunks(&self) -> Chunks<'_> {
        self.chunks_in_range(0..self.len())
    }

    /// Chars starting at byte `offset`.
    pub fn chars_at(&self, offset: usize) -> impl Iterator<Item = char> + '_ {
        self.chunks_in_range(offset..self.len())
            .flat_map(str::chars)
    }

    /// Chars before byte `offset`, nearest first.
    pub fn reversed_chars_at(&self, offset: usize) -> impl Iterator<Item = char> + '_ {
        self.reversed_chunks_in_range(0..offset)
            .flat_map(|chunk| chunk.chars().rev())
    }

    /// The text in `range` as a `String`.
    pub fn text_for_range(&self, range: Range<usize>) -> String {
        self.chunks_in_range(range).collect()
    }

    /// Calls `f` with each line's start offset and text (without the `\n`)
    /// for the lines in `range`, which should start at a line start, until
    /// `f` returns `false`. Much faster than [`Rope::line`] per row.
    pub fn for_each_line(&self, range: Range<usize>, mut f: impl FnMut(usize, &str) -> bool) {
        let mut line = String::new();
        let mut line_start = range.start;
        for chunk in self.chunks_in_range(range) {
            let mut rest = chunk;
            while let Some(newline) = rest.find('\n') {
                // Lines within one chunk are borrowed; only lines spanning
                // chunks are copied.
                let piece = &rest[..newline];
                let (keep_going, len) = if line.is_empty() {
                    (f(line_start, piece), piece.len())
                } else {
                    line.push_str(piece);
                    (f(line_start, &line), line.len())
                };
                if !keep_going {
                    return;
                }
                line_start += len + 1;
                line.clear();
                rest = &rest[newline + 1..];
            }
            line.push_str(rest);
        }
        f(line_start, &line);
    }

    /// The text of every row, without newlines. Allocates per line; prefer
    /// [`Rope::for_each_line`] for bulk scans.
    pub fn lines(&self) -> impl Iterator<Item = String> + '_ {
        (0..self.line_count()).map(|row| self.line(row))
    }
}

/// Iterator over `&str` pieces of a rope. See [`Rope::chunks_in_range`].
pub struct Chunks<'a> {
    cursor: sum_tree::Cursor<'a, 'static, Chunk, usize>,
    range: Range<usize>,
    reversed: bool,
}

impl<'a> Iterator for Chunks<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        loop {
            if self.range.is_empty() {
                return None;
            }
            let chunk = self.cursor.item()?;
            let chunk_start = *self.cursor.start();
            let chunk_end = self.cursor.end();
            let start = self.range.start.max(chunk_start);
            let end = self.range.end.min(chunk_end);
            if self.reversed {
                self.cursor.prev();
                self.range.end = start;
            } else {
                self.cursor.next();
                self.range.start = end;
            }
            if start < end {
                return Some(&chunk.0[start - chunk_start..end - chunk_start]);
            }
        }
    }
}

impl From<&str> for Rope {
    fn from(text: &str) -> Self {
        let mut rope = Rope::new();
        rope.push(text);
        rope
    }
}

impl From<String> for Rope {
    fn from(text: String) -> Self {
        Rope::from(text.as_str())
    }
}

impl fmt::Display for Rope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for chunk in self.chunks() {
            f.write_str(chunk)?;
        }
        Ok(())
    }
}

impl fmt::Debug for Rope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.to_string(), f)
    }
}

impl PartialEq for Rope {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.chars_at(0).eq(other.chars_at(0))
    }
}

impl Eq for Rope {}

impl PartialEq<str> for Rope {
    fn eq(&self, other: &str) -> bool {
        self.len() == other.len() && self.chars_at(0).eq(other.chars())
    }
}

impl PartialEq<&str> for Rope {
    fn eq(&self, other: &&str) -> bool {
        self == *other
    }
}

/// The largest char boundary `<= max` in `text`.
fn floor_char_boundary(text: &str, max: usize) -> usize {
    if max >= text.len() {
        return text.len();
    }
    let mut i = max;
    while !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn reference_locate(text: &str, offset: usize) -> Location {
        let mut location = Location::default();
        for ch in text.chars() {
            if location.offset + ch.len_utf8() > offset {
                break;
            }
            location.advance(ch);
        }
        location
    }

    #[test]
    fn empty_rope() {
        let rope = Rope::new();
        assert_eq!(rope.len(), 0);
        assert_eq!(rope.line_count(), 1);
        assert_eq!(rope.line(0), "");
        assert_eq!(rope.max_point(), Point::zero());
        assert_eq!(rope.slice(0..10), "");
    }

    #[test]
    fn lines_and_points() {
        let rope = Rope::from("abc\n\ndéf\n𝄞x");
        assert_eq!(rope.line_count(), 4);
        assert_eq!(rope.line(2), "déf");
        assert_eq!(rope.line_len(2), 4);
        assert_eq!(rope.line_len_utf16(3), 3);
        assert_eq!(rope.point_to_offset(Point::new(2, 99)), 9);
        assert_eq!(rope.offset_to_point(9), Point::new(2, 4));
        assert_eq!(rope.point_utf16_to_offset(PointUtf16::new(3, 2)), 14);
        // Middle of the surrogate pair clips left, or right with Bias::Right.
        assert_eq!(
            rope.clip_point_utf16(PointUtf16::new(3, 1), Bias::Left),
            PointUtf16::new(3, 0)
        );
        assert_eq!(
            rope.clip_point_utf16(PointUtf16::new(3, 1), Bias::Right),
            PointUtf16::new(3, 2)
        );
        assert_eq!(rope.clip_offset(7, Bias::Left), 6);
        assert_eq!(rope.clip_offset(7, Bias::Right), 8);
    }

    #[test]
    fn line_units_utf16_slices_the_line() {
        let long = format!("{}é𝄞x", "ab".repeat(400));
        let text = format!("a𝄞b\n\n{long}");
        let rope = Rope::from(text.as_str());
        let columns = [0, 1, 2, 3, 4, 5, 799, 800, 801, 802, 803, 804, 805, 2000];
        for row in 0..4 {
            let line: Vec<u16> = text
                .split('\n')
                .nth(row as usize)
                .unwrap_or("")
                .encode_utf16()
                .collect();
            for &start in &columns {
                for &end in &columns {
                    let from = (start as usize).min(line.len());
                    let to = (end as usize).min(line.len()).max(from);
                    assert_eq!(
                        rope.line_units_utf16(row, start..end),
                        line[from..to],
                        "row {row}, {start}..{end}"
                    );
                }
            }
        }
    }

    #[test]
    fn longest_row() {
        let rope = Rope::from(&*format!("a\n{}\nbb", "x".repeat(600)));
        assert_eq!(rope.summary().longest_row, 1);
        assert_eq!(rope.summary().longest_row_chars, 600);
    }

    fn arb_text() -> impl Strategy<Value = String> {
        proptest::collection::vec(
            prop_oneof![
                Just("a".to_string()),
                Just("\n".to_string()),
                Just("é".to_string()),
                Just("𝄞".to_string()),
                Just("日本".to_string()),
                "[a-z ]{0,40}",
            ],
            0..120,
        )
        .prop_map(|parts| parts.concat())
    }

    proptest! {
        // The ASCII summary measures what the char-at-a-time one does.
        #[test]
        fn ascii_summary_matches_chars(text in "[a-c \n]{0,300}") {
            prop_assert_eq!(TextSummary::from_ascii(&text), TextSummary::from_chars(&text));
        }

        // Points located without the char walk land where `locate` does,
        // past row and line ends and inside chars too.
        #[test]
        fn located_points_match_locate(
            text in arb_text(),
            points in proptest::collection::vec((0u32..40, prop_oneof![0u32..60, Just(u32::MAX)]), 1..20),
        ) {
            let rope = Rope::from(text.as_str());
            for (row, column) in points {
                let point = Point::new(row, column);
                let expected = rope.locate(point);
                prop_assert_eq!(rope.locate_point(point), expected);
                prop_assert_eq!(rope.point_to_offset(point), expected.offset);
                prop_assert_eq!(rope.point_to_point_utf16(point), expected.point_utf16);
                prop_assert_eq!(rope.line_len(row), if row > rope.max_point().row { 0 } else { rope.locate(Point::new(row, u32::MAX)).point.column });
                prop_assert_eq!(rope.line_len_utf16(row), if row > rope.max_point().row { 0 } else { rope.locate(Point::new(row, u32::MAX)).point_utf16.column });
            }
        }

        #[test]
        fn matches_string_reference(
            text in arb_text(),
            edits in proptest::collection::vec((any::<usize>(), any::<usize>(), arb_text()), 0..8),
        ) {
            let mut rope = Rope::from(text.as_str());
            let mut reference = text.clone();
            for (a, b, insert) in edits {
                let mut start = a % (reference.len() + 1);
                let mut end = b % (reference.len() + 1);
                if start > end { std::mem::swap(&mut start, &mut end); }
                while !reference.is_char_boundary(start) { start -= 1; }
                while !reference.is_char_boundary(end) { end += 1; }
                rope.replace(start..end, &insert);
                reference.replace_range(start..end, &insert);
                prop_assert_eq!(rope.to_string(), reference.clone());
            }

            prop_assert_eq!(rope.summary(), TextSummary::from(reference.as_str()));
            let lines: Vec<&str> = reference.split('\n').collect();
            prop_assert_eq!(rope.line_count() as usize, lines.len());
            for (row, line) in lines.iter().enumerate() {
                prop_assert_eq!(&rope.line(row as u32), line);
            }
            for offset in 0..=reference.len() {
                let expected = reference_locate(&reference, offset);
                prop_assert_eq!(rope.locate(offset), expected);
                prop_assert_eq!(rope.locate(expected.point), expected);
                prop_assert_eq!(rope.locate(expected.point_utf16), expected);
                prop_assert_eq!(rope.locate(expected.offset_utf16), expected);
                let reversed: String = rope.reversed_chars_at(expected.offset).collect();
                let expected_reversed: String = reference[..expected.offset].chars().rev().collect();
                prop_assert_eq!(reversed, expected_reversed);
            }
            let len = reference.len();
            for start in (0..=len).step_by(7) {
                for end in (start..=len).step_by(13) {
                    if reference.is_char_boundary(start) && reference.is_char_boundary(end) {
                        prop_assert_eq!(rope.slice(start..end).to_string(), &reference[start..end]);
                        prop_assert_eq!(
                            rope.text_summary_for_range(start..end),
                            TextSummary::from(&reference[start..end])
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn offset_to_point_matches_locate() {
        let mut text = String::new();
        for i in 0..400 {
            text.push_str(&format!("line {i} é 😀\n"));
        }
        let rope = Rope::from(text.as_str());
        for offset in 0..=text.len() + 3 {
            assert_eq!(
                rope.offset_to_point(offset),
                rope.locate(offset).point,
                "{offset}"
            );
        }
        let offsets: Vec<usize> = (0..=text.len() + 3).step_by(7).collect();
        let points = rope.offsets_to_points(&offsets);
        for (offset, point) in offsets.iter().zip(points) {
            assert_eq!(point, rope.locate(*offset).point, "{offset}");
        }
    }
}
