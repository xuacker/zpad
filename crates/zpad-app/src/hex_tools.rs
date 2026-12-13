//! Hex-view display helpers: ASCII decoding, data inspection and the
//! binary-analysis state shown in the side panel.

use std::fmt::Write as _;
use std::ops::Range;

use encoding_rs::{BIG5, EUC_JP, Encoding, GB18030, GBK, SHIFT_JIS, UTF_8, UTF_16BE, UTF_16LE};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HexDisplayEncoding {
    #[default]
    Ascii,
    Latin1,
    Utf8,
    Gbk,
    Gb18030,
    Big5,
    ShiftJis,
    EucJp,
    Utf16Le,
    Utf16Be,
    Utf32Le,
    Utf32Be,
}

impl HexDisplayEncoding {
    pub const ALL: &'static [Self] = &[
        Self::Ascii,
        Self::Latin1,
        Self::Utf8,
        Self::Gbk,
        Self::Gb18030,
        Self::Big5,
        Self::ShiftJis,
        Self::EucJp,
        Self::Utf16Le,
        Self::Utf16Be,
        Self::Utf32Le,
        Self::Utf32Be,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Ascii => "ASCII",
            Self::Latin1 => "Latin-1",
            Self::Utf8 => "UTF-8",
            Self::Gbk => "GBK",
            Self::Gb18030 => "GB18030",
            Self::Big5 => "BIG5",
            Self::ShiftJis => "Shift-JIS",
            Self::EucJp => "EUC-JP",
            Self::Utf16Le => "UTF-16LE",
            Self::Utf16Be => "UTF-16BE",
            Self::Utf32Le => "UTF-32LE",
            Self::Utf32Be => "UTF-32BE",
        }
    }

    fn encoding_rs(self) -> Option<&'static Encoding> {
        match self {
            Self::Utf8 => Some(UTF_8),
            Self::Gbk => Some(GBK),
            Self::Gb18030 => Some(GB18030),
            Self::Big5 => Some(BIG5),
            Self::ShiftJis => Some(SHIFT_JIS),
            Self::EucJp => Some(EUC_JP),
            Self::Utf16Le => Some(UTF_16LE),
            Self::Utf16Be => Some(UTF_16BE),
            Self::Ascii | Self::Latin1 | Self::Utf32Le | Self::Utf32Be => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HexEndian {
    #[default]
    Little,
    Big,
}

impl HexEndian {
    pub fn label(self) -> &'static str {
        match self {
            Self::Little => "LE",
            Self::Big => "BE",
        }
    }

    pub fn flip(self) -> Self {
        match self {
            Self::Little => Self::Big,
            Self::Big => Self::Little,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HexPanel {
    #[default]
    None,
    Inspector,
    Analysis,
}

/// Interpreted values starting at the cursor. Values that do not fit in the
/// remaining document are `None`.
#[derive(Clone, Debug)]
pub struct InspectorValues {
    pub int8: i8,
    pub uint8: u8,
    pub int16: Option<i16>,
    pub uint16: Option<u16>,
    pub int32: Option<i32>,
    pub uint32: Option<u32>,
    pub int64: Option<i64>,
    pub uint64: Option<u64>,
    pub float32: Option<f32>,
    pub float64: Option<f64>,
}

impl InspectorValues {
    pub fn from_bytes(bytes: &[u8], offset: usize, endian: HexEndian) -> Option<Self> {
        let first = *bytes.get(offset)?;
        let read =
            |length: usize| -> Option<&[u8]> { bytes.get(offset..offset.checked_add(length)?) };
        let order = |bytes: &[u8]| -> Vec<u8> {
            match endian {
                HexEndian::Little => bytes.to_vec(),
                HexEndian::Big => bytes.iter().rev().copied().collect(),
            }
        };
        let int16 = read(2).map(|raw| {
            let bytes: [u8; 2] = order(raw).try_into().expect("two bytes");
            i16::from_le_bytes(bytes)
        });
        let uint16 = int16.map(|value| value as u16);
        let int32 = read(4).map(|raw| {
            let bytes: [u8; 4] = order(raw).try_into().expect("four bytes");
            i32::from_le_bytes(bytes)
        });
        let uint32 = int32.map(|value| value as u32);
        let float32 = int32.map(|value| f32::from_bits(value as u32));
        let int64 = read(8).map(|raw| {
            let bytes: [u8; 8] = order(raw).try_into().expect("eight bytes");
            i64::from_le_bytes(bytes)
        });
        let uint64 = int64.map(|value| value as u64);
        let float64 = int64.map(|value| f64::from_bits(value as u64));
        Some(Self {
            int8: first as i8,
            uint8: first,
            int16,
            uint16,
            int32,
            uint32,
            int64,
            uint64,
            float32,
            float64,
        })
    }
}

#[derive(Clone, Debug)]
pub struct HexAnalysis {
    pub scope: String,
    pub range: Range<usize>,
    pub report: zpad_binary::AnalysisReport,
}

/// Uppercase, space-separated hex for clipboard use.
pub fn to_hex_string(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().saturating_mul(3));
    for (index, byte) in bytes.iter().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        let _ = write!(out, "{byte:02X}");
    }
    out
}

/// Decode a selected byte range for the "copy as text" action.
pub fn decode_text(bytes: &[u8], encoding: HexDisplayEncoding) -> String {
    match encoding {
        HexDisplayEncoding::Ascii => bytes
            .iter()
            .map(|&byte| {
                if (0x20..=0x7E).contains(&byte) {
                    byte as char
                } else {
                    '.'
                }
            })
            .collect(),
        HexDisplayEncoding::Latin1 => bytes
            .iter()
            .map(|&byte| {
                if (0x20..=0x7E).contains(&byte) || byte >= 0xA0 {
                    byte as char
                } else {
                    '.'
                }
            })
            .collect(),
        HexDisplayEncoding::Utf16Le => decode_utf16_text(bytes, false),
        HexDisplayEncoding::Utf16Be => decode_utf16_text(bytes, true),
        HexDisplayEncoding::Utf32Le => decode_utf32_text(bytes, false),
        HexDisplayEncoding::Utf32Be => decode_utf32_text(bytes, true),
        other => other
            .encoding_rs()
            .map(|encoding| encoding.decode(bytes).0.into_owned())
            .unwrap_or_default(),
    }
}

/// Decode the 16-byte ASCII column. A multi-byte character occupies its
/// first byte; the remaining bytes are `·`. Invalid bytes are `.`.
pub fn decode_row(
    bytes: &[u8],
    start: usize,
    end: usize,
    encoding: HexDisplayEncoding,
) -> Vec<char> {
    let end = end.min(bytes.len());
    if start >= end {
        return Vec::new();
    }
    let mut cells = vec!['.'; end - start];
    match encoding {
        HexDisplayEncoding::Ascii => {
            for offset in start..end {
                let byte = bytes[offset];
                cells[offset - start] = if (0x20..=0x7E).contains(&byte) {
                    byte as char
                } else {
                    '.'
                };
            }
        }
        HexDisplayEncoding::Latin1 => {
            for offset in start..end {
                let byte = bytes[offset];
                cells[offset - start] = if (0x20..=0x7E).contains(&byte) || byte >= 0xA0 {
                    byte as char
                } else {
                    '.'
                };
            }
        }
        HexDisplayEncoding::Utf16Le | HexDisplayEncoding::Utf16Be => {
            let big_endian = encoding == HexDisplayEncoding::Utf16Be;
            let mut offset = start;
            while offset < end {
                let Some((ch, length)) = decode_utf16_char(bytes, offset, big_endian) else {
                    offset += 1;
                    continue;
                };
                paint_char(&mut cells, start, end, offset, length, ch);
                offset += length;
            }
        }
        HexDisplayEncoding::Utf32Le | HexDisplayEncoding::Utf32Be => {
            let big_endian = encoding == HexDisplayEncoding::Utf32Be;
            let mut offset = start;
            while offset < end {
                let Some((ch, length)) = decode_utf32_char(bytes, offset, big_endian) else {
                    offset += 1;
                    continue;
                };
                paint_char(&mut cells, start, end, offset, length, ch);
                offset += length;
            }
        }
        _ => {
            let Some(encoding_rs) = encoding.encoding_rs() else {
                return cells;
            };
            let boundary = multibyte_boundary(bytes, start, encoding);
            let mut offset = boundary;
            while offset < end {
                let Some((ch, length)) = decode_one(bytes, offset, encoding_rs) else {
                    offset += 1;
                    continue;
                };
                paint_char(&mut cells, start, end, offset, length, ch);
                offset += length;
            }
        }
    }
    cells
}

fn paint_char(
    cells: &mut [char],
    row_start: usize,
    row_end: usize,
    offset: usize,
    length: usize,
    ch: char,
) {
    let char_end = offset.saturating_add(length).min(row_end);
    for at in offset..char_end {
        if at < row_start {
            continue;
        }
        let cell = &mut cells[at - row_start];
        *cell = if at == offset {
            if ch.is_control() { '.' } else { ch }
        } else {
            '·'
        };
    }
}

fn decode_one(bytes: &[u8], offset: usize, encoding: &'static Encoding) -> Option<(char, usize)> {
    for length in 1..=4 {
        let end = offset.checked_add(length)?;
        if end > bytes.len() {
            break;
        }
        let (decoded, _, had_errors) = encoding.decode(&bytes[offset..end]);
        if !had_errors && decoded.chars().count() == 1 {
            return decoded.chars().next().map(|ch| (ch, length));
        }
    }
    None
}

fn multibyte_boundary(bytes: &[u8], start: usize, encoding: HexDisplayEncoding) -> usize {
    if start == 0 {
        return 0;
    }
    if start < bytes.len()
        && is_lead(encoding, bytes[start - 1])
        && is_trail(encoding, bytes[start])
        && decode_one(
            bytes,
            start - 1,
            encoding.encoding_rs().expect("multibyte encoding"),
        )
        .is_some_and(|(_, length)| start - 1 + length > start)
    {
        return start - 1;
    }
    let encoding_rs = encoding.encoding_rs().expect("multibyte encoding");
    if decode_one(bytes, start, encoding_rs).is_some() {
        return start;
    }
    for back in 1..=3 {
        let candidate = start.saturating_sub(back);
        if candidate == start {
            break;
        }
        if decode_one(bytes, candidate, encoding_rs)
            .is_some_and(|(_, length)| candidate + length > start)
        {
            return candidate;
        }
    }
    start
}

fn is_lead(encoding: HexDisplayEncoding, byte: u8) -> bool {
    match encoding {
        HexDisplayEncoding::ShiftJis => {
            (0x81..=0x9F).contains(&byte) || (0xE0..=0xFC).contains(&byte)
        }
        HexDisplayEncoding::EucJp => byte == 0x8E || byte == 0x8F || byte >= 0xA1,
        HexDisplayEncoding::Gbk | HexDisplayEncoding::Gb18030 | HexDisplayEncoding::Big5 => {
            (0x81..=0xFE).contains(&byte)
        }
        _ => false,
    }
}

fn is_trail(encoding: HexDisplayEncoding, byte: u8) -> bool {
    match encoding {
        HexDisplayEncoding::ShiftJis => {
            (0x40..=0x7E).contains(&byte) || (0x80..=0xFC).contains(&byte)
        }
        HexDisplayEncoding::EucJp => byte >= 0xA1,
        HexDisplayEncoding::Gbk | HexDisplayEncoding::Gb18030 => {
            (0x40..=0xFE).contains(&byte) && byte != 0x7F
        }
        HexDisplayEncoding::Big5 => (0x40..=0x7E).contains(&byte) || (0xA1..=0xFE).contains(&byte),
        _ => false,
    }
}

fn decode_utf16_char(bytes: &[u8], offset: usize, big_endian: bool) -> Option<(char, usize)> {
    let unit = |at: usize| -> Option<u16> {
        let raw = bytes.get(at..at + 2)?;
        Some(if big_endian {
            u16::from_be_bytes([raw[0], raw[1]])
        } else {
            u16::from_le_bytes([raw[0], raw[1]])
        })
    };
    let first = unit(offset)?;
    if (0xD800..=0xDBFF).contains(&first) {
        let second = unit(offset + 2)?;
        if (0xDC00..=0xDFFF).contains(&second) {
            let code =
                0x1_0000 + ((u32::from(first) - 0xD800) << 10) + (u32::from(second) - 0xDC00);
            return char::from_u32(code).map(|ch| (ch, 4));
        }
        return None;
    }
    if (0xDC00..=0xDFFF).contains(&first) {
        return None;
    }
    char::from_u32(u32::from(first)).map(|ch| (ch, 2))
}

fn decode_utf32_char(bytes: &[u8], offset: usize, big_endian: bool) -> Option<(char, usize)> {
    let raw = bytes.get(offset..offset + 4)?;
    let value = if big_endian {
        u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]])
    } else {
        u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]])
    };
    char::from_u32(value).map(|ch| (ch, 4))
}

fn decode_utf16_text(bytes: &[u8], big_endian: bool) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.as_chunks::<2>().0 {
        units.push(if big_endian {
            u16::from_be_bytes([chunk[0], chunk[1]])
        } else {
            u16::from_le_bytes([chunk[0], chunk[1]])
        });
    }
    String::from_utf16_lossy(&units)
}

fn decode_utf32_text(bytes: &[u8], big_endian: bool) -> String {
    let mut out = String::with_capacity(bytes.len() / 4);
    for chunk in bytes.as_chunks::<4>().0 {
        let value = if big_endian {
            u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
        } else {
            u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
        };
        out.push(char::from_u32(value).unwrap_or('\u{FFFD}'));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_row_marks_non_printable() {
        let cells = decode_row(b"A\x00B", 0, 3, HexDisplayEncoding::Ascii);
        assert_eq!(cells, vec!['A', '.', 'B']);
    }

    #[test]
    fn utf8_row_and_split_character() {
        let bytes = b"A\xE4\xB8\xADB";
        assert_eq!(
            decode_row(bytes, 0, 5, HexDisplayEncoding::Utf8),
            vec!['A', '中', '·', '·', 'B']
        );
        let split = decode_row(bytes, 2, 5, HexDisplayEncoding::Utf8);
        assert_eq!(split, vec!['·', '·', 'B']);
    }

    #[test]
    fn utf16_row_marks_continuation() {
        let bytes = [b'A', 0, 0x2D, 0x4E];
        assert_eq!(
            decode_row(&bytes, 0, 4, HexDisplayEncoding::Utf16Le),
            vec!['A', '·', '中', '·']
        );
    }

    #[test]
    fn legacy_and_utf32_display() {
        let (gbk, _, had_errors) = encoding_rs::GBK.encode("中文");
        assert!(!had_errors);
        assert_eq!(
            decode_row(&gbk, 0, gbk.len(), HexDisplayEncoding::Gbk),
            vec!['中', '·', '文', '·']
        );
        let utf32: Vec<u8> = "A中"
            .chars()
            .flat_map(|ch| (ch as u32).to_le_bytes())
            .collect();
        assert_eq!(
            decode_row(&utf32, 0, utf32.len(), HexDisplayEncoding::Utf32Le),
            vec!['A', '·', '·', '·', '中', '·', '·', '·']
        );
        assert_eq!(decode_text(&utf32, HexDisplayEncoding::Utf32Le), "A中");
    }

    #[test]
    fn inspector_respects_endianness() {
        let bytes = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        let little = InspectorValues::from_bytes(&bytes, 0, HexEndian::Little).unwrap();
        assert_eq!(little.uint16, Some(0x0201));
        assert_eq!(little.uint32, Some(0x0403_0201));
        assert_eq!(little.uint64, Some(0x0807_0605_0403_0201));
        let big = InspectorValues::from_bytes(&bytes, 0, HexEndian::Big).unwrap();
        assert_eq!(big.uint16, Some(0x0102));
        assert_eq!(big.uint32, Some(0x0102_0304));
    }

    #[test]
    fn inspector_reports_missing_bytes() {
        let values = InspectorValues::from_bytes(&[0xFF, 0x7F], 0, HexEndian::Little).unwrap();
        assert_eq!(values.uint8, 0xFF);
        assert_eq!(values.int8, -1);
        assert!(values.uint32.is_none());
        assert!(values.int64.is_none());
    }

    #[test]
    fn hex_string_is_uppercase_spaced() {
        assert_eq!(to_hex_string(&[0, 0xab, 0x10]), "00 AB 10");
    }
}
