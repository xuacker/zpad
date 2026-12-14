use std::io::{Read, Write};

use encoding_rs::{
    BIG5, CoderResult, EUC_JP, EUC_KR, GB18030, GBK, SHIFT_JIS, UTF_16BE, UTF_16LE, WINDOWS_1251,
    WINDOWS_1252,
};

/// The encodings ZPad can open and save. The editor buffer is always UTF-8;
/// this type only describes the bytes on disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Encoding {
    #[default]
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    Utf32Le,
    Utf32Be,
    Gbk,
    Gb18030,
    Big5,
    ShiftJis,
    EucJp,
    EucKr,
    Iso88591,
    Windows1251,
    Windows1252,
}

impl Encoding {
    pub const ALL: [Encoding; 15] = [
        Encoding::Utf8,
        Encoding::Utf8Bom,
        Encoding::Utf16Le,
        Encoding::Utf16Be,
        Encoding::Utf32Le,
        Encoding::Utf32Be,
        Encoding::Gbk,
        Encoding::Gb18030,
        Encoding::Big5,
        Encoding::ShiftJis,
        Encoding::EucJp,
        Encoding::EucKr,
        Encoding::Iso88591,
        Encoding::Windows1251,
        Encoding::Windows1252,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Encoding::Utf8 => "UTF-8",
            Encoding::Utf8Bom => "UTF-8 BOM",
            Encoding::Utf16Le => "UTF-16 LE",
            Encoding::Utf16Be => "UTF-16 BE",
            Encoding::Utf32Le => "UTF-32 LE",
            Encoding::Utf32Be => "UTF-32 BE",
            Encoding::Gbk => "GBK",
            Encoding::Gb18030 => "GB18030",
            Encoding::Big5 => "BIG5",
            Encoding::ShiftJis => "Shift-JIS",
            Encoding::EucJp => "EUC-JP",
            Encoding::EucKr => "EUC-KR",
            Encoding::Iso88591 => "ISO-8859-1",
            Encoding::Windows1251 => "Windows-1251",
            Encoding::Windows1252 => "Windows-1252",
        }
    }

    /// The settings-file spelling, e.g. `utf-8-bom`.
    pub fn id(self) -> &'static str {
        match self {
            Encoding::Utf8 => "utf-8",
            Encoding::Utf8Bom => "utf-8-bom",
            Encoding::Utf16Le => "utf-16le",
            Encoding::Utf16Be => "utf-16be",
            Encoding::Utf32Le => "utf-32le",
            Encoding::Utf32Be => "utf-32be",
            Encoding::Gbk => "gbk",
            Encoding::Gb18030 => "gb18030",
            Encoding::Big5 => "big5",
            Encoding::ShiftJis => "shift-jis",
            Encoding::EucJp => "euc-jp",
            Encoding::EucKr => "euc-kr",
            Encoding::Iso88591 => "iso-8859-1",
            Encoding::Windows1251 => "windows-1251",
            Encoding::Windows1252 => "windows-1252",
        }
    }

    pub fn parse(value: &str) -> Encoding {
        match value {
            "utf-8-bom" => Encoding::Utf8Bom,
            "utf-16le" => Encoding::Utf16Le,
            "utf-16be" => Encoding::Utf16Be,
            "utf-32le" => Encoding::Utf32Le,
            "utf-32be" => Encoding::Utf32Be,
            "gbk" => Encoding::Gbk,
            "gb18030" => Encoding::Gb18030,
            "big5" => Encoding::Big5,
            "shift-jis" => Encoding::ShiftJis,
            "euc-jp" => Encoding::EucJp,
            "euc-kr" => Encoding::EucKr,
            "iso-8859-1" | "latin1" | "latin-1" => Encoding::Iso88591,
            "windows-1251" => Encoding::Windows1251,
            "windows-1252" => Encoding::Windows1252,
            _ => Encoding::Utf8,
        }
    }

    /// The BOM this encoding writes, or an empty slice when it has none.
    pub fn bom(self) -> &'static [u8] {
        match self {
            Encoding::Utf8Bom => &[0xEF, 0xBB, 0xBF],
            Encoding::Utf16Le => &[0xFF, 0xFE],
            Encoding::Utf16Be => &[0xFE, 0xFF],
            Encoding::Utf32Le => &[0xFF, 0xFE, 0x00, 0x00],
            Encoding::Utf32Be => &[0x00, 0x00, 0xFE, 0xFF],
            _ => &[],
        }
    }

    /// Whether one character survives a round trip through this encoding.
    /// Used by the save dialog's "replace with ?" option.
    pub fn can_encode_char(self, ch: char) -> bool {
        if ch.is_ascii() {
            return true;
        }
        match self {
            Encoding::Utf8
            | Encoding::Utf8Bom
            | Encoding::Utf16Le
            | Encoding::Utf16Be
            | Encoding::Utf32Le
            | Encoding::Utf32Be => true,
            Encoding::Iso88591 => (ch as u32) <= 0xFF,
            _ => {
                let Some(enc) = self.encoding_rs() else {
                    return false;
                };
                let mut buffer = [0u8; 4];
                let text = ch.encode_utf8(&mut buffer);
                let (_, _, had_errors) = enc.encode(text);
                !had_errors
            }
        }
    }

    fn encoding_rs(self) -> Option<&'static encoding_rs::Encoding> {
        match self {
            Encoding::Utf8 | Encoding::Utf8Bom => None,
            Encoding::Utf16Le => Some(UTF_16LE),
            Encoding::Utf16Be => Some(UTF_16BE),
            Encoding::Utf32Le | Encoding::Utf32Be | Encoding::Iso88591 => None,
            Encoding::Gbk => Some(GBK),
            Encoding::Gb18030 => Some(GB18030),
            Encoding::Big5 => Some(BIG5),
            Encoding::ShiftJis => Some(SHIFT_JIS),
            Encoding::EucJp => Some(EUC_JP),
            Encoding::EucKr => Some(EUC_KR),
            Encoding::Windows1251 => Some(WINDOWS_1251),
            Encoding::Windows1252 => Some(WINDOWS_1252),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("the text is not valid {0}")]
    Invalid(&'static str),
    #[error("the encoding could not be detected")]
    Unknown,
}

/// Detects the encoding of a file's bytes.
///
/// Order matches ZPad: BOM (UTF-8, UTF-16 LE/BE), a NUL-position heuristic
/// for UTF-16 without a BOM, valid UTF-8, GB18030, then BIG5. BIG5 and
/// GB18030 overlap, so the manual "Reopen With Encoding" path is the reliable
/// choice when a file is misdetected.
pub fn detect(data: &[u8]) -> Result<Encoding, DecodeError> {
    detect_inner(data, false).map(|(kind, _)| kind)
}

/// The largest window used to compare GB18030 and BIG5 script bias and to
/// feed the statistical detector. It starts at the first high byte so a long
/// ASCII header cannot hide the legacy content, and it stays small because
/// chardetng is the slowest step of detection on ambiguous text.
const LEGACY_SAMPLE_BYTES: usize = 256 * 1024;

fn legacy_sample(data: &[u8]) -> &[u8] {
    if data.len() <= LEGACY_SAMPLE_BYTES {
        return data;
    }
    let start = data
        .iter()
        .position(|byte| *byte >= 0x80)
        .unwrap_or(data.len());
    let end = (start + LEGACY_SAMPLE_BYTES).min(data.len());
    trim_incomplete_legacy(&data[start..end])
}

/// Shared detection. With `keep_gb` the GB18030 decode is returned so
/// [`detect_and_decode_owned`] can avoid decoding the same bytes twice.
fn detect_inner(data: &[u8], keep_gb: bool) -> Result<(Encoding, Option<String>), DecodeError> {
    if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Ok((Encoding::Utf8Bom, None));
    }
    if data.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
        return Ok((Encoding::Utf32Le, None));
    }
    if data.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        return Ok((Encoding::Utf32Be, None));
    }
    if data.starts_with(&[0xFF, 0xFE]) {
        return Ok((Encoding::Utf16Le, None));
    }
    if data.starts_with(&[0xFE, 0xFF]) {
        return Ok((Encoding::Utf16Be, None));
    }
    if let Some(kind) = utf32_without_bom(data) {
        return Ok((kind, None));
    }
    if let Some(kind) = utf16_without_bom(data) {
        return Ok((kind, None));
    }
    if std::str::from_utf8(data).is_ok() {
        return Ok((Encoding::Utf8, None));
    }
    // Western text has isolated high bytes (accented letters), while GBK/BIG5
    // characters occupy pairs of adjacent high bytes. Resolve that shape
    // before the CJK decoders get a chance to reinterpret isolated accents.
    if let Some(kind) = latin1_signal(data) {
        return Ok((kind, None));
    }
    let (gb_text, had_errors) = GB18030.decode_without_bom_handling(data);
    if !had_errors {
        // BIG5 bytes are often also valid GB18030. Prefer BIG5 when its
        // decoded text has a clear traditional-script signal, so ordinary
        // GBK/GB18030 files stay on their current detection path.
        let sample = legacy_sample(data);
        let (gb_sample, gb_sample_errors) = GB18030.decode_without_bom_handling(sample);
        let (big5_text, big5_errors) = BIG5.decode_without_bom_handling(sample);
        let gb_bias = if gb_sample_errors {
            script_bias(&gb_text)
        } else {
            script_bias(&gb_sample)
        };
        let big5_bias = script_bias(&big5_text);
        if !big5_errors && big5_bias > 0 && big5_bias > gb_bias {
            return Ok((Encoding::Big5, None));
        }
        // Neither decode carries a script signal: chardetng's statistical
        // model is a better tie-break than defaulting to GB18030. It is never
        // allowed to override a clear simplified/traditional signal.
        if !big5_errors
            && gb_bias.abs() <= 2
            && big5_bias.abs() <= 2
            && chardet_legacy(sample) == Some(Encoding::Big5)
        {
            return Ok((Encoding::Big5, None));
        }
        if let Some(kind) = japanese_korean_script(sample) {
            return Ok((kind, None));
        }
        return Ok((Encoding::Gb18030, keep_gb.then(|| gb_text.into_owned())));
    }
    let (_, had_errors) = BIG5.decode_without_bom_handling(data);
    if !had_errors {
        return Ok((Encoding::Big5, None));
    }
    if let Some(kind) = latin1_fallback(data) {
        return Ok((kind, None));
    }
    Err(DecodeError::Unknown)
}

/// Detects the encoding from a bounded sample of a large file.
///
/// The caller has already checked the whole file for valid UTF-8. This
/// function only has to separate UTF-16 (BOM or NUL pattern) from the
/// legacy double-byte encodings, without allocating for the full file.
/// A trailing partial double-byte sequence is ignored so a chunk boundary
/// does not look like a decode error.
pub fn detect_sample(sample: &[u8]) -> Result<Encoding, DecodeError> {
    if sample.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Ok(Encoding::Utf8Bom);
    }
    if sample.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
        return Ok(Encoding::Utf32Le);
    }
    if sample.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        return Ok(Encoding::Utf32Be);
    }
    if sample.starts_with(&[0xFF, 0xFE]) {
        return Ok(Encoding::Utf16Le);
    }
    if sample.starts_with(&[0xFE, 0xFF]) {
        return Ok(Encoding::Utf16Be);
    }
    if let Some(kind) = utf32_without_bom(sample) {
        return Ok(kind);
    }
    if let Some(kind) = utf16_without_bom(sample) {
        return Ok(kind);
    }
    if let Some(kind) = latin1_signal(sample) {
        return Ok(kind);
    }
    let sample = trim_incomplete_legacy(sample);
    // The statistical tie-break only needs a representative window; see
    // `legacy_sample`. Decoding and script bias still use the full sample.
    let legacy_window = legacy_sample(sample);
    let (gb_text, gb_errors) = GB18030.decode_without_bom_handling(sample);
    if !gb_errors {
        let (big5_text, big5_errors) = BIG5.decode_without_bom_handling(sample);
        let gb_bias = script_bias(&gb_text);
        let big5_bias = script_bias(&big5_text);
        if !big5_errors && big5_bias > 0 && big5_bias > gb_bias {
            return Ok(Encoding::Big5);
        }
        if !big5_errors
            && gb_bias.abs() <= 2
            && big5_bias.abs() <= 2
            && chardet_legacy(legacy_window) == Some(Encoding::Big5)
        {
            return Ok(Encoding::Big5);
        }
        if let Some(kind) = japanese_korean_script(legacy_window) {
            return Ok(kind);
        }
        return Ok(Encoding::Gb18030);
    }
    let (_, big5_errors) = BIG5.decode_without_bom_handling(sample);
    if !big5_errors {
        return Ok(Encoding::Big5);
    }
    if let Some(kind) = japanese_korean_script(legacy_window) {
        return Ok(kind);
    }
    if let Some(kind) = latin1_fallback(sample) {
        return Ok(kind);
    }
    Err(DecodeError::Unknown)
}

/// Last-resort single-byte detection for Western text. Bytes 0xA0–0xFF are
/// shared by ISO-8859-1 and Windows-1252; the 0x80–0x9F range only has
/// printable meaning in Windows-1252. Control bytes other than tab/newline
/// disqualify the sample, so random binary data still fails detection.
fn latin1_encoding(data: &[u8]) -> Option<Encoding> {
    let mut high = 0usize;
    let mut c1 = false;
    for &byte in data {
        if byte < 0x20 && !matches!(byte, b'\t' | b'\n' | b'\r') {
            return None;
        }
        if byte >= 0x80 {
            high += 1;
            c1 |= (0x80..=0x9F).contains(&byte);
        }
    }
    if high == 0 {
        return None;
    }
    Some(if c1 {
        Encoding::Windows1252
    } else {
        Encoding::Iso88591
    })
}

/// True when the high bytes look like single-byte accented letters rather
/// than double-byte CJK characters: at least half of them stand alone
/// between ASCII bytes.
fn latin1_signal(data: &[u8]) -> Option<Encoding> {
    let sample = &data[..data.len().min(64 * 1024)];
    let mut high = 0usize;
    let mut isolated = 0usize;
    for (index, &byte) in sample.iter().enumerate() {
        if byte < 0x20 && !matches!(byte, b'\t' | b'\n' | b'\r') {
            return None;
        }
        if byte >= 0x80 {
            high += 1;
            let before_ascii = index == 0 || sample[index - 1] < 0x80;
            let after_ascii = index + 1 == sample.len() || sample[index + 1] < 0x80;
            if before_ascii && after_ascii {
                isolated += 1;
            }
        }
    }
    if high == 0 || isolated * 2 < high {
        return None;
    }
    latin1_encoding(sample)
}

fn latin1_fallback(data: &[u8]) -> Option<Encoding> {
    let sample = &data[..data.len().min(64 * 1024)];
    latin1_encoding(sample)
}

/// Cuts a legacy-encoded sample back to a character boundary. GBK/BIG5 lead
/// bytes are 0x81–0xFE; a trailing lead byte means the next chunk completes
/// the character.
fn trim_incomplete_legacy(data: &[u8]) -> &[u8] {
    let mut index = 0;
    while index < data.len() {
        if data[index] >= 0x81 {
            if index + 1 >= data.len() {
                return &data[..index];
            }
            index += 2;
        } else {
            index += 1;
        }
    }
    data
}

/// A small language signal for the GB18030/BIG5 overlap. It intentionally
/// only breaks ties between two successful decodes; unknown or script-neutral
/// text keeps the existing GB18030 result.
fn script_bias(text: &str) -> i32 {
    const TRADITIONAL: &str = "體測驗臺灣後發現在這個國語說時會為對開關門問題電話經過還進樣麼簡";
    const SIMPLIFIED: &str = "体测验台湾后发现这个国语说时会为对开关门问题电话经过还进样么简";
    let mut score = 0;
    for ch in text.chars() {
        if TRADITIONAL.contains(ch) {
            score += 2;
        }
        if SIMPLIFIED.contains(ch) {
            score -= 2;
        }
    }
    score
}

/// chardetng's guess restricted to encodings ZPad can save. It is only a
/// tie-break for ambiguous GB18030/BIG5 data; BOM/UTF-16 handling stays in
/// this module, and unsupported guesses are ignored.
/// Recognizes Japanese/Korean legacy text from script-specific characters.
/// Kanji-only Japanese remains ambiguous and stays on the manual Reopen path,
/// which is safer than guessing between the CJK legacy encodings.
fn japanese_korean_script(data: &[u8]) -> Option<Encoding> {
    // A script test alone is too weak: GBK bytes often decode into kana or
    // Hangul-looking values through the wrong codec. Require chardetng to
    // agree with the candidate before overriding the Chinese defaults.
    match chardet_guess(data)? {
        Encoding::ShiftJis => {
            let (text, errors) = SHIFT_JIS.decode_without_bom_handling(data);
            (!errors && contains_kana(&text)).then_some(Encoding::ShiftJis)
        }
        Encoding::EucJp => {
            let (text, errors) = EUC_JP.decode_without_bom_handling(data);
            (!errors && contains_kana(&text)).then_some(Encoding::EucJp)
        }
        Encoding::EucKr => {
            let (text, errors) = EUC_KR.decode_without_bom_handling(data);
            (!errors && contains_hangul(&text)).then_some(Encoding::EucKr)
        }
        _ => None,
    }
}

fn contains_kana(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(ch as u32,
            0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF65..=0xFF9F)
    })
}

fn contains_hangul(text: &str) -> bool {
    text.chars()
        .any(|ch| matches!(ch as u32, 0x1100..=0x11FF | 0x3130..=0x318F | 0xAC00..=0xD7AF))
}

fn chardet_legacy(data: &[u8]) -> Option<Encoding> {
    match chardet_guess(data)? {
        Encoding::Gbk | Encoding::Gb18030 => Some(Encoding::Gb18030),
        Encoding::Big5 => Some(Encoding::Big5),
        _ => None,
    }
}

fn chardet_guess(data: &[u8]) -> Option<Encoding> {
    if data.len() < 32 {
        return None;
    }
    let mut detector = chardetng::EncodingDetector::new();
    detector.feed(data, true);
    let guessed = detector.guess(None, false);
    if std::ptr::eq(guessed, GBK) || std::ptr::eq(guessed, GB18030) {
        Some(Encoding::Gb18030)
    } else if std::ptr::eq(guessed, BIG5) {
        Some(Encoding::Big5)
    } else if std::ptr::eq(guessed, SHIFT_JIS) {
        Some(Encoding::ShiftJis)
    } else if std::ptr::eq(guessed, EUC_JP) {
        Some(Encoding::EucJp)
    } else if std::ptr::eq(guessed, EUC_KR) {
        Some(Encoding::EucKr)
    } else {
        None
    }
}

/// A UTF-16LE/BE file without a BOM has NUL bytes in one half of every
/// character. The thresholds follow ZPad's detector: at least four pairs,
/// most odd bytes NUL for LE (or most even bytes NUL for BE), and very few
/// NULs on the other side.
/// A UTF-32LE/BE file without a BOM has three NUL bytes in every four-byte
/// unit for ASCII text. This is only a fallback after the BOM checks.
fn utf32_without_bom(data: &[u8]) -> Option<Encoding> {
    let groups = data.len().min(4096) / 4;
    if groups < 4 {
        return None;
    }
    let mut zero = [0usize; 4];
    for group in data[..groups * 4].as_chunks::<4>().0 {
        for (index, byte) in group.iter().enumerate() {
            if *byte == 0 {
                zero[index] += 1;
            }
        }
    }
    if zero[1] * 10 > groups * 9 && zero[2] * 10 > groups * 9 && zero[3] * 10 > groups * 9 {
        return Some(Encoding::Utf32Le);
    }
    if zero[0] * 10 > groups * 9 && zero[1] * 10 > groups * 9 && zero[2] * 10 > groups * 9 {
        return Some(Encoding::Utf32Be);
    }
    None
}

fn utf16_without_bom(data: &[u8]) -> Option<Encoding> {
    let n = data.len().min(4096);
    let pairs = n / 2;
    if pairs < 4 {
        return None;
    }
    let mut even_nul = 0;
    let mut odd_nul = 0;
    for i in 0..pairs {
        if data[i * 2] == 0 {
            even_nul += 1;
        }
        if data[i * 2 + 1] == 0 {
            odd_nul += 1;
        }
    }
    if odd_nul * 3 > pairs && even_nul * 10 < pairs {
        return Some(Encoding::Utf16Le);
    }
    if even_nul * 3 > pairs && odd_nul * 10 < pairs {
        return Some(Encoding::Utf16Be);
    }
    None
}

/// Detects and decodes `data` into UTF-8 text.
pub fn detect_and_decode(data: &[u8]) -> Result<(String, Encoding), DecodeError> {
    let kind = detect(data)?;
    let text = decode(data, kind)?;
    Ok((text, kind))
}

/// Owned variant of [`detect_and_decode`]. UTF-8 input is moved into the
/// returned `String` instead of being copied, and the GB18030 candidate is
/// reused instead of decoding the same bytes a second time.
pub fn detect_and_decode_owned(data: Vec<u8>) -> Result<(String, Encoding), DecodeError> {
    // BOMs are unambiguous.
    if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Ok((decode_owned(data, Encoding::Utf8Bom)?, Encoding::Utf8Bom));
    }
    if data.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
        return Ok((decode_owned(data, Encoding::Utf32Le)?, Encoding::Utf32Le));
    }
    if data.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        return Ok((decode_owned(data, Encoding::Utf32Be)?, Encoding::Utf32Be));
    }
    if data.starts_with(&[0xFF, 0xFE]) {
        return Ok((decode_owned(data, Encoding::Utf16Le)?, Encoding::Utf16Le));
    }
    if data.starts_with(&[0xFE, 0xFF]) {
        return Ok((decode_owned(data, Encoding::Utf16Be)?, Encoding::Utf16Be));
    }
    // No-BOM UTF-16/32 must be recognized before the UTF-8 attempt: their
    // ASCII text is valid UTF-8 with NUL bytes.
    if let Some(kind) = utf32_without_bom(&data) {
        return Ok((decode_owned(data, kind)?, kind));
    }
    if let Some(kind) = utf16_without_bom(&data) {
        return Ok((decode_owned(data, kind)?, kind));
    }
    // One validation pass: `String::from_utf8` both validates and takes
    // ownership. The previous `detect` + `decode_owned` path validated the
    // whole buffer twice for every UTF-8 file.
    match String::from_utf8(data) {
        Ok(text) => Ok((text, Encoding::Utf8)),
        Err(err) => {
            let data = err.into_bytes();
            let (kind, gb_text) = detect_inner(&data, true)?;
            if kind == Encoding::Gb18030
                && let Some(text) = gb_text
            {
                return Ok((text, kind));
            }
            if kind == Encoding::Big5 {
                // The traditional-script bias was judged on a sample; validate the
                // full decode and fall back to GB18030 when the sample misled us.
                match decode(&data, Encoding::Big5) {
                    Ok(text) => return Ok((text, Encoding::Big5)),
                    Err(err) => {
                        if let Ok(text) = decode_owned(data, Encoding::Gb18030) {
                            return Ok((text, Encoding::Gb18030));
                        }
                        return Err(err);
                    }
                }
            }
            let text = decode_owned(data, kind)?;
            Ok((text, kind))
        }
    }
}

/// Decodes bytes known to be in `kind` (the "reopen with encoding" path).
pub fn decode(data: &[u8], kind: Encoding) -> Result<String, DecodeError> {
    match kind {
        Encoding::Utf8 | Encoding::Utf8Bom => {
            let data = strip_bom(data, &[0xEF, 0xBB, 0xBF]);
            std::str::from_utf8(data)
                .map(str::to_owned)
                .map_err(|_| DecodeError::Invalid("UTF-8"))
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            let enc = kind.encoding_rs().expect("UTF-16 has an encoding_rs entry");
            let bom = match kind {
                Encoding::Utf16Le => [0xFF, 0xFE],
                Encoding::Utf16Be => [0xFE, 0xFF],
                _ => unreachable!(),
            };
            let data = strip_bom(data, &bom);
            let (text, had_errors) = enc.decode_without_bom_handling(data);
            if had_errors {
                return Err(DecodeError::Invalid(kind.label()));
            }
            Ok(text.into_owned())
        }
        Encoding::Utf32Le | Encoding::Utf32Be => {
            let big_endian = kind == Encoding::Utf32Be;
            let bom: &[u8] = if big_endian {
                &[0x00, 0x00, 0xFE, 0xFF]
            } else {
                &[0xFF, 0xFE, 0x00, 0x00]
            };
            let data = strip_bom(data, bom);
            if !data.len().is_multiple_of(4) {
                return Err(DecodeError::Invalid(kind.label()));
            }
            let mut text = String::with_capacity(data.len() / 4);
            for chunk in data.as_chunks::<4>().0 {
                let value = if big_endian {
                    u32::from_be_bytes(*chunk)
                } else {
                    u32::from_le_bytes(*chunk)
                };
                text.push(char::from_u32(value).ok_or(DecodeError::Invalid(kind.label()))?);
            }
            Ok(text)
        }
        Encoding::Iso88591 => Ok(data.iter().map(|&byte| byte as char).collect()),
        Encoding::Gbk => {
            let (text, had_errors) = GBK.decode_without_bom_handling(data);
            if had_errors {
                return Err(DecodeError::Invalid("GBK"));
            }
            Ok(text.into_owned())
        }
        Encoding::Gb18030 => {
            let (text, had_errors) = GB18030.decode_without_bom_handling(data);
            if had_errors {
                return Err(DecodeError::Invalid("GB18030"));
            }
            Ok(text.into_owned())
        }
        Encoding::Big5 => {
            let (text, had_errors) = BIG5.decode_without_bom_handling(data);
            if had_errors {
                return Err(DecodeError::Invalid("BIG5"));
            }
            Ok(text.into_owned())
        }
        Encoding::ShiftJis
        | Encoding::EucJp
        | Encoding::EucKr
        | Encoding::Windows1251
        | Encoding::Windows1252 => {
            let enc = kind.encoding_rs().expect("legacy encoding");
            let (text, had_errors) = enc.decode_without_bom_handling(data);
            if had_errors {
                return Err(DecodeError::Invalid(kind.label()));
            }
            Ok(text.into_owned())
        }
    }
}

/// Owned variant of [`decode`]. UTF-8 input is moved into the returned
/// `String`; other encodings decode from the borrowed bytes as before.
pub fn decode_owned(data: Vec<u8>, kind: Encoding) -> Result<String, DecodeError> {
    match kind {
        Encoding::Utf8 | Encoding::Utf8Bom => {
            let mut text = String::from_utf8(data).map_err(|_| DecodeError::Invalid("UTF-8"))?;
            if kind == Encoding::Utf8Bom && text.starts_with('\u{feff}') {
                // The BOM is three bytes; dropping the prefix shifts the
                // remainder, but the common BOM-less case stays copy-free.
                text.drain(..'\u{feff}'.len_utf8());
            }
            Ok(text)
        }
        _ => decode(&data, kind),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TranscodeError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Decode(#[from] DecodeError),
}

/// Streams `reader` through a decoder into `writer` as UTF-8.
///
/// Memory stays bounded by the 64 KiB input and 256 KiB output buffers, so a
/// multi-gigabyte GBK/BIG5/UTF-16 file can be converted without building a
/// second full copy in memory. A BOM for the selected encoding is stripped;
/// malformed input stops the conversion with [`DecodeError::Invalid`], and
/// the caller is expected to discard the partial output.
pub fn transcode_to_utf8<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    kind: Encoding,
) -> Result<(), TranscodeError> {
    let mut prefix = [0u8; 4];
    let prefix_len = read_fill(reader, &mut prefix)?;
    let prefix = &prefix[..prefix_len];

    if matches!(kind, Encoding::Utf8 | Encoding::Utf8Bom) {
        let start = if prefix.starts_with(&[0xEF, 0xBB, 0xBF]) {
            3
        } else {
            0
        };
        writer.write_all(&prefix[start..])?;
        copy_rest(reader, writer)?;
        return Ok(());
    }

    if matches!(kind, Encoding::Utf32Le | Encoding::Utf32Be) {
        let bom: &[u8] = if kind == Encoding::Utf32Be {
            &[0x00, 0x00, 0xFE, 0xFF]
        } else {
            &[0xFF, 0xFE, 0x00, 0x00]
        };
        let start = if prefix.starts_with(bom) { 4 } else { 0 };
        let mut pending = prefix[start..].to_vec();
        let mut input = [0u8; 64 * 1024];
        let mut output = [0u8; 4];
        loop {
            let read = reader.read(&mut input)?;
            pending.extend_from_slice(&input[..read]);
            let complete = pending.len() / 4 * 4;
            let mut offset = 0;
            while offset < complete {
                let value = if kind == Encoding::Utf32Be {
                    u32::from_be_bytes([
                        pending[offset],
                        pending[offset + 1],
                        pending[offset + 2],
                        pending[offset + 3],
                    ])
                } else {
                    u32::from_le_bytes([
                        pending[offset],
                        pending[offset + 1],
                        pending[offset + 2],
                        pending[offset + 3],
                    ])
                };
                let ch = char::from_u32(value).ok_or(DecodeError::Invalid(kind.label()))?;
                writer.write_all(ch.encode_utf8(&mut output).as_bytes())?;
                offset += 4;
            }
            pending.drain(..complete);
            if read == 0 {
                if !pending.is_empty() {
                    return Err(DecodeError::Invalid(kind.label()).into());
                }
                return Ok(());
            }
        }
    }

    if kind == Encoding::Iso88591 {
        let mut output = [0u8; 4];
        for &byte in prefix {
            let ch = char::from(byte);
            writer.write_all(ch.encode_utf8(&mut output).as_bytes())?;
        }
        let mut input = [0u8; 64 * 1024];
        loop {
            let read = reader.read(&mut input)?;
            for &byte in &input[..read] {
                let ch = char::from(byte);
                writer.write_all(ch.encode_utf8(&mut output).as_bytes())?;
            }
            if read == 0 {
                return Ok(());
            }
        }
    }

    let start = match kind {
        Encoding::Utf16Le if prefix.starts_with(&[0xFF, 0xFE]) => 2,
        Encoding::Utf16Be if prefix.starts_with(&[0xFE, 0xFF]) => 2,
        _ => 0,
    };
    let mut pending = prefix[start..].to_vec();
    let encoding = kind
        .encoding_rs()
        .expect("non-UTF-8 encodings have an encoding_rs entry");
    let mut decoder = encoding.new_decoder_without_bom_handling();
    let mut input = [0u8; 64 * 1024];
    let mut output = vec![0u8; 256 * 1024];

    loop {
        let read = reader.read(&mut input)?;
        pending.extend_from_slice(&input[..read]);
        let last = read == 0;
        let mut source: &[u8] = &pending;
        loop {
            let (result, consumed, written, had_errors) =
                decoder.decode_to_utf8(source, &mut output, last);
            if had_errors {
                return Err(DecodeError::Invalid(kind.label()).into());
            }
            writer.write_all(&output[..written])?;
            source = &source[consumed..];
            if result == CoderResult::InputEmpty {
                break;
            }
        }
        pending = source.to_vec();
        if last {
            break;
        }
    }
    if !pending.is_empty() {
        return Err(DecodeError::Invalid(kind.label()).into());
    }
    Ok(())
}

fn read_fill(reader: &mut impl Read, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut read = 0;
    while read < buffer.len() {
        match reader.read(&mut buffer[read..])? {
            0 => break,
            count => read += count,
        }
    }
    Ok(read)
}

fn copy_rest(reader: &mut impl Read, writer: &mut impl Write) -> std::io::Result<()> {
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match reader.read(&mut buffer)? {
            0 => return Ok(()),
            count => writer.write_all(&buffer[..count])?,
        }
    }
}

/// Encodes UTF-8 text for disk. The UTF-8 BOM and both UTF-16 variants get
/// their BOM here; plain UTF-8 and GB18030 do not.
pub fn encode(text: &str, kind: Encoding) -> Result<Vec<u8>, DecodeError> {
    match kind {
        Encoding::Utf8 => Ok(text.as_bytes().to_vec()),
        Encoding::Utf8Bom => {
            let mut out = Vec::with_capacity(text.len() + 3);
            out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
            out.extend_from_slice(text.as_bytes());
            Ok(out)
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            // encoding_rs treats UTF-16 as decode-only: its output encoding
            // is UTF-8. Encode the UTF-16 units ourselves and add the BOM.
            let mut out = Vec::with_capacity(2 + text.len() * 2);
            if kind == Encoding::Utf16Le {
                out.extend_from_slice(&[0xFF, 0xFE]);
            } else {
                out.extend_from_slice(&[0xFE, 0xFF]);
            }
            for unit in text.encode_utf16() {
                if kind == Encoding::Utf16Le {
                    out.extend_from_slice(&unit.to_le_bytes());
                } else {
                    out.extend_from_slice(&unit.to_be_bytes());
                }
            }
            Ok(out)
        }
        Encoding::Utf32Le | Encoding::Utf32Be => {
            let big_endian = kind == Encoding::Utf32Be;
            let mut out = Vec::with_capacity(4 + text.chars().count() * 4);
            if big_endian {
                out.extend_from_slice(&[0x00, 0x00, 0xFE, 0xFF]);
            } else {
                out.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x00]);
            }
            for ch in text.chars() {
                let value = ch as u32;
                if big_endian {
                    out.extend_from_slice(&value.to_be_bytes());
                } else {
                    out.extend_from_slice(&value.to_le_bytes());
                }
            }
            Ok(out)
        }
        Encoding::Iso88591 => {
            let mut out = Vec::with_capacity(text.len());
            for ch in text.chars() {
                if ch as u32 > 0xFF {
                    return Err(DecodeError::Invalid("ISO-8859-1"));
                }
                out.push(ch as u8);
            }
            Ok(out)
        }
        Encoding::Gbk => {
            let (bytes, _, had_errors) = GBK.encode(text);
            if had_errors {
                return Err(DecodeError::Invalid("GBK"));
            }
            Ok(bytes.into_owned())
        }
        Encoding::Gb18030 => {
            let (bytes, _, had_errors) = GB18030.encode(text);
            if had_errors {
                return Err(DecodeError::Invalid("GB18030"));
            }
            Ok(strip_bom(&bytes, &[]).to_vec())
        }
        Encoding::Big5 => {
            let (bytes, _, had_errors) = BIG5.encode(text);
            if had_errors {
                return Err(DecodeError::Invalid("BIG5"));
            }
            Ok(bytes.into_owned())
        }
        Encoding::ShiftJis
        | Encoding::EucJp
        | Encoding::EucKr
        | Encoding::Windows1251
        | Encoding::Windows1252 => {
            let enc = kind.encoding_rs().expect("legacy encoding");
            let (bytes, _, had_errors) = enc.encode(text);
            if had_errors {
                return Err(DecodeError::Invalid(kind.label()));
            }
            Ok(bytes.into_owned())
        }
    }
}

/// Counts characters that `kind` cannot represent and returns a small
/// deduplicated sample for the save dialog.
pub fn unencodable_chars(text: &str, kind: Encoding) -> (usize, Vec<char>) {
    if matches!(
        kind,
        Encoding::Utf8
            | Encoding::Utf8Bom
            | Encoding::Utf16Le
            | Encoding::Utf16Be
            | Encoding::Utf32Le
            | Encoding::Utf32Be
    ) {
        return (0, Vec::new());
    }
    let mut count = 0;
    let mut sample = Vec::new();
    for ch in text.chars() {
        let bad = match kind {
            Encoding::Iso88591 => ch as u32 > 0xFF,
            _ => encode(&ch.to_string(), kind).is_err(),
        };
        if bad {
            count += 1;
            if sample.len() < 12 && !sample.contains(&ch) {
                sample.push(ch);
            }
        }
    }
    (count, sample)
}

fn strip_bom<'a>(data: &'a [u8], bom: &[u8]) -> &'a [u8] {
    if !bom.is_empty() && data.starts_with(bom) {
        &data[bom.len()..]
    } else {
        data
    }
}

/// Whether a byte stream is UTF-16: a BOM, or the no-BOM NUL heuristic.
/// Used by the binary-file check, which otherwise rejects NUL bytes.
pub fn is_utf16(data: &[u8]) -> bool {
    if is_utf32(data) {
        return false;
    }
    data.starts_with(&[0xFF, 0xFE])
        || data.starts_with(&[0xFE, 0xFF])
        || utf16_without_bom(data).is_some()
}

/// Whether a byte stream is UTF-32: a BOM or the no-BOM NUL heuristic.
pub fn is_utf32(data: &[u8]) -> bool {
    data.starts_with(&[0xFF, 0xFE, 0x00, 0x00])
        || data.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
        || utf32_without_bom(data).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_owned_reuses_utf8_and_strips_the_bom() {
        let (text, kind) = detect_and_decode_owned(b"plain".to_vec()).unwrap();
        assert_eq!(text, "plain");
        assert_eq!(kind, Encoding::Utf8);

        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice("世界".as_bytes());
        let (text, kind) = detect_and_decode_owned(with_bom).unwrap();
        assert_eq!(text, "世界");
        assert_eq!(kind, Encoding::Utf8Bom);

        // A UTF-8 file that starts with U+FEFF but was not detected as BOM
        // keeps its character when decoded through the explicit path.
        let (text, _) = detect_and_decode_owned("é".as_bytes().to_vec()).unwrap();
        assert_eq!(text, "é");
    }

    #[test]
    fn large_gbk_beyond_the_sample_is_decoded_once() {
        let line = "中文日志测试".repeat(64);
        let mut bytes = Vec::new();
        while bytes.len() < (3 << 20) {
            bytes.extend_from_slice(&encode(&line, Encoding::Gbk).unwrap());
        }
        let (text, kind) = detect_and_decode_owned(bytes).unwrap();
        assert_eq!(kind, Encoding::Gb18030);
        assert!(text.starts_with(&line));
    }

    #[test]
    fn owned_detection_checks_utf16_before_utf8() {
        // UTF-16LE ASCII is valid UTF-8 (NUL is a valid scalar), so the
        // no-BOM heuristic must win before the fast UTF-8 path.
        let utf16: Vec<u8> = "hello"
            .encode_utf16()
            .flat_map(|unit| unit.to_le_bytes())
            .collect();
        let (text, kind) = detect_and_decode_owned(utf16).unwrap();
        assert_eq!(kind, Encoding::Utf16Le);
        assert_eq!(text, "hello");

        let (text, kind) = detect_and_decode_owned(b"hello".to_vec()).unwrap();
        assert_eq!(kind, Encoding::Utf8);
        assert_eq!(text, "hello");
    }

    #[test]
    fn detects_boms() {
        assert_eq!(
            detect(&[0xEF, 0xBB, 0xBF, b'a']).unwrap(),
            Encoding::Utf8Bom
        );
        assert_eq!(detect(&[0xFF, 0xFE, b'a', 0]).unwrap(), Encoding::Utf16Le);
        assert_eq!(detect(&[0xFE, 0xFF, 0, b'a']).unwrap(), Encoding::Utf16Be);
        assert_eq!(detect(b"plain").unwrap(), Encoding::Utf8);
    }

    #[test]
    fn detects_utf16_without_bom() {
        let mut le = Vec::new();
        for ch in "hello".encode_utf16() {
            le.extend_from_slice(&ch.to_le_bytes());
        }
        assert_eq!(detect(&le).unwrap(), Encoding::Utf16Le);
        let mut be = Vec::new();
        for ch in "hello".encode_utf16() {
            be.extend_from_slice(&ch.to_be_bytes());
        }
        assert_eq!(detect(&be).unwrap(), Encoding::Utf16Be);
    }

    fn encoding_sample(kind: Encoding) -> &'static str {
        match kind {
            Encoding::ShiftJis | Encoding::EucJp => "日本語のテスト\n",
            Encoding::EucKr => "한국어 테스트\n",
            Encoding::Windows1251 => "Привет, мир\n",
            Encoding::Iso88591 | Encoding::Windows1252 => "Café résumé\n",
            _ => "第一行\nsecond line\n",
        }
    }

    #[test]
    fn round_trips_every_encoding() {
        for kind in Encoding::ALL {
            let text = encoding_sample(kind);
            let bytes = encode(text, kind).unwrap();
            let decoded = decode(&bytes, kind).unwrap();
            assert_eq!(decoded, text, "{kind:?}");
            if matches!(
                kind,
                Encoding::Utf8
                    | Encoding::Utf8Bom
                    | Encoding::Utf16Le
                    | Encoding::Utf16Be
                    | Encoding::Utf32Le
                    | Encoding::Utf32Be
            ) {
                assert_eq!(detect(&bytes).unwrap(), kind, "{kind:?}");
            }
        }
    }

    #[test]
    fn detects_japanese_and_korean_legacy_text() {
        let japanese = "日本語のテストです。これは文字コード判定のサンプルです。\n";
        let sjis = encode(japanese, Encoding::ShiftJis).unwrap();
        assert_eq!(decode(&sjis, Encoding::ShiftJis).unwrap(), japanese);
        assert_eq!(detect(&sjis).unwrap(), Encoding::ShiftJis);
        let korean = "한국어 테스트입니다. 이것은 문자 인코딩 판별 샘플입니다.\n";
        let euc_kr = encode(korean, Encoding::EucKr).unwrap();
        assert_eq!(decode(&euc_kr, Encoding::EucKr).unwrap(), korean);
        assert_eq!(detect(&euc_kr).unwrap(), Encoding::EucKr);
        let win = encode("Café", Encoding::Windows1252).unwrap();
        assert_eq!(decode(&win, Encoding::Windows1252).unwrap(), "Café");
        assert_eq!(Encoding::parse("shift-jis"), Encoding::ShiftJis);
        assert_eq!(Encoding::Windows1252.id(), "windows-1252");
    }

    #[test]
    fn utf32_and_latin1_round_trip() {
        for kind in [Encoding::Utf32Le, Encoding::Utf32Be] {
            let text = "A中😀\n";
            let bytes = encode(text, kind).unwrap();
            assert_eq!(decode(&bytes, kind).unwrap(), text);
            assert_eq!(detect(&bytes).unwrap(), kind);
            assert!(is_utf32(&bytes));
            assert!(!is_utf16(&bytes));
        }
        let bytes = encode("Café", Encoding::Iso88591).unwrap();
        assert_eq!(bytes, b"Caf\xE9");
        assert_eq!(decode(&bytes, Encoding::Iso88591).unwrap(), "Café");
        assert!(encode("中", Encoding::Iso88591).is_err());
        assert_eq!(Encoding::parse("iso-8859-1"), Encoding::Iso88591);
        let (count, sample) = unencodable_chars("Café 中文😀", Encoding::Iso88591);
        assert_eq!(count, 3);
        assert_eq!(sample, vec!['中', '文', '😀']);
        assert_eq!(Encoding::Utf8Bom.bom(), &[0xEF, 0xBB, 0xBF]);
    }

    #[test]
    fn big5_round_trips_and_can_be_selected_manually() {
        let text = "繁體中文，BIG5 測試\n";
        let bytes = encode(text, Encoding::Big5).unwrap();
        assert_eq!(decode(&bytes, Encoding::Big5).unwrap(), text);
        assert_eq!(Encoding::parse("big5"), Encoding::Big5);
        assert_eq!(Encoding::Big5.id(), "big5");
        assert!(Encoding::ALL.contains(&Encoding::Big5));
        assert_eq!(detect(&bytes).unwrap(), Encoding::Big5);
    }

    #[test]
    fn gb18030_is_detected_as_fallback() {
        let bytes = encode("中文内容", Encoding::Gb18030).unwrap();
        assert_eq!(detect(&bytes).unwrap(), Encoding::Gb18030);
        assert_eq!(detect_and_decode(&bytes).unwrap().0, "中文内容");
    }

    #[test]
    fn gb18030_handles_four_byte_sequences() {
        let text = "𠀀";
        let bytes = encode(text, Encoding::Gb18030).unwrap();
        assert!(bytes.len() >= 4, "GB18030 encoded {text:?} in {bytes:?}");
        assert_eq!(decode(&bytes, Encoding::Gb18030).unwrap(), text);
    }

    #[test]
    fn gbk_bytes_are_detected_and_decoded_as_gb18030() {
        // GBK is a subset of GB18030, so detection names the superset. This
        // is what lets legacy GBK/GB2312 files open without mojibake.
        let bytes = encode("简体中文，GBK 文件\n", Encoding::Gbk).unwrap();
        assert_eq!(detect(&bytes).unwrap(), Encoding::Gb18030);
        assert_eq!(
            detect_and_decode(&bytes).unwrap(),
            ("简体中文，GBK 文件\n".to_string(), Encoding::Gb18030)
        );
        assert_eq!(
            decode(&bytes, Encoding::Gbk).unwrap(),
            "简体中文，GBK 文件\n"
        );
        // Characters outside GBK (emoji, supplementary planes) are rejected
        // rather than silently becoming '?'; GB18030 accepts them.
        assert!(encode("😀", Encoding::Gbk).is_err());
        assert!(encode("😀", Encoding::Gb18030).is_ok());
    }

    #[test]
    fn chardetng_fallback_stays_inside_supported_encodings() {
        let simplified = encode("简体中文 GBK 文件，普通内容测试\n", Encoding::Gbk).unwrap();
        assert_eq!(chardet_legacy(&simplified), Some(Encoding::Gb18030));
        let traditional = encode("繁體中文 BIG5 檔案，一般內容測試\n", Encoding::Big5).unwrap();
        assert_eq!(chardet_legacy(&traditional), Some(Encoding::Big5));
    }

    #[test]
    fn large_ascii_prefix_keeps_traditional_script_visible() {
        // The statistical window starts at the first high byte, so a long
        // ASCII header cannot push the BIG5 content out of it.
        let mut sample = vec![b'a'; 300 * 1024];
        let traditional = "繁體中文測試臺灣檔案。".repeat(4096);
        sample.extend_from_slice(&encode(&traditional, Encoding::Big5).unwrap());
        assert_eq!(detect_sample(&sample).unwrap(), Encoding::Big5);
    }

    #[test]
    fn rejects_bad_utf8_when_asked() {
        assert!(decode(&[0xFF, 0xFF], Encoding::Utf8).is_err());
    }

    #[test]
    fn sample_detection_handles_legacy_and_utf16() {
        let gbk = encode("简体中文 GBK 文件\n", Encoding::Gbk).unwrap();
        assert_eq!(detect_sample(&gbk).unwrap(), Encoding::Gb18030);
        let big5 = encode("繁體中文 BIG5 檔案\n", Encoding::Big5).unwrap();
        assert_eq!(detect_sample(&big5).unwrap(), Encoding::Big5);

        let mut le = Vec::new();
        for ch in "hello".encode_utf16() {
            le.extend_from_slice(&ch.to_le_bytes());
        }
        assert_eq!(detect_sample(&le).unwrap(), Encoding::Utf16Le);

        // A chunk boundary in the middle of a double-byte character must not
        // look like malformed input.
        let mut split = gbk.clone();
        split.pop();
        assert_eq!(detect_sample(&split).unwrap(), Encoding::Gb18030);
    }

    #[test]
    fn latin1_and_windows1252_are_detected() {
        let latin = encode("naïve café résumé\n", Encoding::Iso88591).unwrap();
        assert_eq!(detect(&latin).unwrap(), Encoding::Iso88591);
        let win = encode("“quoted” café\n", Encoding::Windows1252).unwrap();
        assert_eq!(detect(&win).unwrap(), Encoding::Windows1252);
    }

    #[test]
    fn unencodable_replacement_helpers() {
        assert!(Encoding::Iso88591.can_encode_char('é'));
        assert!(!Encoding::Iso88591.can_encode_char('中'));
        assert!(Encoding::Gbk.can_encode_char('中'));
        assert!(!Encoding::Gbk.can_encode_char('😀'));
        assert!(Encoding::Utf32Le.can_encode_char('😀'));
        let (count, sample) = unencodable_chars("abc中😀", Encoding::Iso88591);
        assert_eq!(count, 2);
        assert!(sample.contains(&'中'));
    }

    #[test]
    fn streaming_transcode_matches_in_memory_decode() {
        for kind in Encoding::ALL {
            let text = encoding_sample(kind);
            let bytes = encode(text, kind).unwrap();
            let mut reader = std::io::Cursor::new(bytes);
            let mut out = Vec::new();
            transcode_to_utf8(&mut reader, &mut out, kind).unwrap();
            assert_eq!(
                std::str::from_utf8(&out).unwrap(),
                text,
                "{kind:?} should transcode to plain UTF-8"
            );
        }
    }

    #[test]
    fn streaming_transcode_rejects_truncated_input() {
        let bytes = encode("繁體中文", Encoding::Big5).unwrap();
        let mut reader = std::io::Cursor::new(bytes[..bytes.len() - 1].to_vec());
        let mut out = Vec::new();
        assert!(transcode_to_utf8(&mut reader, &mut out, Encoding::Big5).is_err());

        let mut reader = std::io::Cursor::new(vec![0x81]);
        let mut out = Vec::new();
        assert!(transcode_to_utf8(&mut reader, &mut out, Encoding::Gbk).is_err());
    }
}
