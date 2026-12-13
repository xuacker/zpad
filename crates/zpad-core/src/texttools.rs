use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use serde_json::Value;

pub const MAX_INPUT: usize = 512 << 10;
pub const MAX_JSON_OUTPUT: usize = 8 << 20;
pub const MAX_FORMAT_OUTPUT: usize = 8 << 20;
pub const MAX_JSON_DEPTH: usize = 128;

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("the input is empty")]
    Empty,
    #[error("the text is not valid base64")]
    Base64,
    #[error("the decoded data is not text")]
    NotText,
    #[error("invalid JSON: {0}")]
    Json(String),
    #[error("invalid INI: {0}")]
    Ini(String),
    #[error("invalid XML: {0}")]
    Xml(String),
    #[error("invalid YAML: {0}")]
    Yaml(String),
    #[error("invalid TOML: {0}")]
    Toml(String),
    #[error("invalid URL encoding")]
    Url,
    #[error("invalid Unicode escape")]
    Unicode,
    #[error("invalid timestamp")]
    Timestamp,
    #[error("invalid hex bytes")]
    Hex,
    #[error("invalid HTML: {0}")]
    Html(String),
    #[error("JSON is nested too deeply")]
    JsonDepth,
    #[error("the formatted JSON is too large")]
    JsonOutput,
    #[error("the input is too large")]
    TooLarge,
}

pub fn encode_base64(text: &str) -> String {
    STANDARD.encode(text.as_bytes())
}

pub fn decode_base64(text: &str) -> Result<String, ToolError> {
    let cleaned: String = text
        .chars()
        .filter(|ch| !matches!(ch, ' ' | '\t' | '\r' | '\n' | '\x0b' | '\x0c'))
        .collect();
    if cleaned.is_empty() {
        return Err(ToolError::Empty);
    }
    for engine in [&STANDARD, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD] {
        if let Ok(bytes) = engine.decode(cleaned.as_bytes()) {
            return String::from_utf8(bytes).map_err(|_| ToolError::NotText);
        }
    }
    Err(ToolError::Base64)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Md5Mode {
    Hex32Lower,
    Hex32Upper,
    Hex16Lower,
    Hex16Upper,
}

pub fn md5(text: &str, mode: Md5Mode) -> String {
    let digest = format!("{:x}", md5::compute(text.as_bytes()));
    match mode {
        Md5Mode::Hex32Lower => digest,
        Md5Mode::Hex32Upper => digest.to_uppercase(),
        Md5Mode::Hex16Lower => digest[8..24].to_string(),
        Md5Mode::Hex16Upper => digest[8..24].to_uppercase(),
    }
}

pub fn encode_url(text: &str) -> String {
    urlencoding::encode(text).into_owned()
}

pub fn decode_url(text: &str) -> Result<String, ToolError> {
    urlencoding::decode(text)
        .map(|value| value.into_owned())
        .map_err(|_| ToolError::Url)
}

pub fn unicode_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ch if ch as u32 <= 0xFFFF && (ch.is_control() || !ch.is_ascii()) => {
                out.push_str(&format!("\\u{:04X}", ch as u32));
            }
            ch if ch as u32 > 0xFFFF => {
                out.push_str(&format!("\\u{{{:X}}}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out
}

pub fn unicode_unescape(text: &str) -> Result<String, ToolError> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '\\' {
            out.push(chars[index]);
            index += 1;
            continue;
        }
        index += 1;
        let Some(kind) = chars.get(index).copied() else {
            return Err(ToolError::Unicode);
        };
        index += 1;
        match kind {
            '\\' => out.push('\\'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'u' | 'U' | 'x' => {
                let (digits, length) = if kind == 'u' && chars.get(index) == Some(&'{') {
                    let start = index + 1;
                    let end = chars
                        .iter()
                        .enumerate()
                        .skip(start)
                        .find(|(_, ch)| **ch == '}')
                        .map(|(at, _)| at)
                        .ok_or(ToolError::Unicode)?;
                    (
                        chars[start..end].iter().collect::<String>(),
                        end + 1 - index,
                    )
                } else {
                    let length = match kind {
                        'u' => 4,
                        'U' => 8,
                        'x' => 2,
                        _ => unreachable!(),
                    };
                    let end = index + length;
                    if end > chars.len() {
                        return Err(ToolError::Unicode);
                    }
                    (chars[index..end].iter().collect::<String>(), length)
                };
                let value = u32::from_str_radix(&digits, 16).map_err(|_| ToolError::Unicode)?;
                out.push(char::from_u32(value).ok_or(ToolError::Unicode)?);
                index += length;
            }
            _ => return Err(ToolError::Unicode),
        }
    }
    Ok(out)
}

pub fn convert_timestamp(text: &str) -> Result<String, ToolError> {
    let input = text.trim();
    if input.is_empty() {
        return Err(ToolError::Empty);
    }
    if input
        .strip_prefix('-')
        .unwrap_or(input)
        .chars()
        .all(|ch| ch.is_ascii_digit())
    {
        let seconds = input.parse::<i64>().map_err(|_| ToolError::Timestamp)?;
        let date = chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, 0)
            .ok_or(ToolError::Timestamp)?;
        return Ok(date.format("%Y-%m-%d %H:%M:%S UTC").to_string());
    }
    let date = chrono::DateTime::parse_from_rfc3339(input).map_err(|_| ToolError::Timestamp)?;
    Ok(date.timestamp().to_string())
}

pub fn yaml_to_json(text: &str) -> Result<String, ToolError> {
    let value: serde_yaml::Value =
        serde_yaml::from_str(text).map_err(|err| ToolError::Yaml(err.to_string()))?;
    serde_json::to_string_pretty(&value).map_err(|err| ToolError::Json(err.to_string()))
}

pub fn toml_to_json(text: &str) -> Result<String, ToolError> {
    let value: toml::Value =
        toml::from_str(text).map_err(|err| ToolError::Toml(err.to_string()))?;
    serde_json::to_string_pretty(&value).map_err(|err| ToolError::Json(err.to_string()))
}

pub fn sort_json_keys(text: &str) -> Result<String, ToolError> {
    let mut value = parse_json(text)?;
    sort_value(&mut value);
    serde_json::to_string_pretty(&value).map_err(|err| ToolError::Json(err.to_string()))
}

fn sort_value(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = std::mem::take(map).into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            for (_, child) in &mut entries {
                sort_value(child);
            }
            *map = entries.into_iter().collect();
        }
        Value::Array(items) => {
            for item in items {
                sort_value(item);
            }
        }
        _ => {}
    }
}

pub fn hex_encode(text: &str) -> String {
    text.as_bytes()
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn hex_decode(text: &str) -> Result<String, ToolError> {
    let cleaned: String = text
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != ',' && *ch != ':' && *ch != '-')
        .collect();
    let cleaned = cleaned.strip_prefix("0x").unwrap_or(&cleaned);
    if cleaned.is_empty() || !cleaned.len().is_multiple_of(2) {
        return Err(ToolError::Hex);
    }
    let mut bytes = Vec::with_capacity(cleaned.len() / 2);
    for index in (0..cleaned.len()).step_by(2) {
        bytes.push(u8::from_str_radix(&cleaned[index..index + 2], 16).map_err(|_| ToolError::Hex)?);
    }
    String::from_utf8(bytes).map_err(|_| ToolError::NotText)
}

pub fn format_html(text: &str) -> Result<String, ToolError> {
    let mut out = String::with_capacity(text.len() + 64);
    let mut depth = 0usize;
    let mut index = 0;
    while index < text.len() {
        if !text[index..].starts_with('<') {
            let end = text[index..]
                .find('<')
                .map(|offset| index + offset)
                .unwrap_or(text.len());
            let content = text[index..end].trim();
            if !content.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&"  ".repeat(depth));
                out.push_str(content);
            }
            index = end;
            continue;
        }
        let end =
            html_tag_end(text, index).ok_or_else(|| ToolError::Html("unclosed tag".into()))?;
        let raw = text[index..end].trim();
        let is_close = raw.starts_with("</");
        let is_special = raw.starts_with("<!") || raw.starts_with("<?");
        if is_close {
            depth = depth.saturating_sub(1);
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&"  ".repeat(depth));
        out.push_str(raw);
        if !is_close && !is_special && !raw.ends_with("/>") {
            let name = html_tag_name(raw);
            if !is_void_html_tag(&name) {
                depth += 1;
            }
        }
        index = end;
    }
    if out.is_empty() {
        return Err(ToolError::Html("empty document".into()));
    }
    out.push('\n');
    Ok(out)
}

pub fn minify_html(text: &str) -> Result<String, ToolError> {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    let mut quote = None;
    let mut pending_space = false;
    for ch in text.chars() {
        if in_tag {
            out.push(ch);
            if let Some(active) = quote {
                if ch == active {
                    quote = None;
                }
            } else if ch == '"' || ch == '\'' {
                quote = Some(ch);
            } else if ch == '>' {
                in_tag = false;
                pending_space = false;
            }
            continue;
        }
        match ch {
            '<' => {
                if pending_space && !out.ends_with('>') {
                    out.push(' ');
                }
                pending_space = false;
                out.push('<');
                in_tag = true;
            }
            ch if ch.is_whitespace() => pending_space = true,
            _ => {
                if pending_space && !out.is_empty() {
                    out.push(' ');
                }
                pending_space = false;
                out.push(ch);
            }
        }
    }
    if out.is_empty() {
        return Err(ToolError::Html("empty document".into()));
    }
    Ok(out)
}

fn html_tag_end(text: &str, start: usize) -> Option<usize> {
    let mut quote = None;
    for (offset, ch) in text[start..].char_indices() {
        if let Some(active) = quote {
            if ch == active {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '>' => return Some(start + offset + ch.len_utf8()),
            _ => {}
        }
    }
    None
}

fn html_tag_name(tag: &str) -> String {
    tag.trim_start_matches('<')
        .trim_start()
        .split(|ch: char| ch.is_whitespace() || ch == '/' || ch == '>')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn is_void_html_tag(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

/// Parses and re-emits YAML with the serializer's canonical indentation.
/// Comments and quoting style are not preserved, matching the JSON tool.
pub fn format_yaml(text: &str) -> Result<String, ToolError> {
    let value: serde_yaml::Value =
        serde_yaml::from_str(text).map_err(|err| ToolError::Yaml(err.to_string()))?;
    let out = serde_yaml::to_string(&value).map_err(|err| ToolError::Yaml(err.to_string()))?;
    if out.len() > MAX_FORMAT_OUTPUT {
        return Err(ToolError::TooLarge);
    }
    Ok(out)
}

/// Parses and re-emits TOML with `toml`'s pretty printer.
pub fn format_toml(text: &str) -> Result<String, ToolError> {
    let value: toml::Value =
        toml::from_str(text).map_err(|err| ToolError::Toml(err.to_string()))?;
    let out = toml::to_string_pretty(&value).map_err(|err| ToolError::Toml(err.to_string()))?;
    if out.len() > MAX_FORMAT_OUTPUT {
        return Err(ToolError::TooLarge);
    }
    Ok(out)
}

pub fn format_json(text: &str) -> Result<String, ToolError> {
    let value = parse_json(text)?;
    let mut out =
        serde_json::to_string_pretty(&value).map_err(|err| ToolError::Json(err.to_string()))?;
    out.push('\n');
    if out.len() > MAX_JSON_OUTPUT {
        return Err(ToolError::JsonOutput);
    }
    Ok(out)
}

pub fn minify_json(text: &str) -> Result<String, ToolError> {
    let value = parse_json(text)?;
    serde_json::to_string(&value).map_err(|err| ToolError::Json(err.to_string()))
}

fn parse_json(text: &str) -> Result<Value, ToolError> {
    if text.trim().is_empty() {
        return Err(ToolError::Empty);
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for ch in text.chars() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' | '[' => {
                depth += 1;
                if depth > MAX_JSON_DEPTH {
                    return Err(ToolError::JsonDepth);
                }
            }
            '}' | ']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    serde_json::from_str(text).map_err(|err| ToolError::Json(err.to_string()))
}

/// Normalizes an INI file: one blank line between sections, `[name]`
/// headers, `key = value` pairs, trimmed comments and no trailing blank
/// lines. Unknown bare lines are kept trimmed.
pub fn format_ini(text: &str) -> Result<String, ToolError> {
    if text.trim().is_empty() {
        return Err(ToolError::Empty);
    }
    let mut lines: Vec<String> = Vec::new();
    let mut pending_blank = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            pending_blank = !lines.is_empty();
            continue;
        }
        if pending_blank {
            if lines.last().is_some_and(|last| !last.is_empty()) {
                lines.push(String::new());
            }
            pending_blank = false;
        }
        if line.starts_with(';') || line.starts_with('#') {
            lines.push(line.to_string());
        } else if line.starts_with('[') && line.ends_with(']') {
            let name = line[1..line.len() - 1].trim();
            if name.is_empty() {
                return Err(ToolError::Ini("empty section name".into()));
            }
            if lines.last().is_some_and(|last| !last.is_empty()) {
                lines.push(String::new());
            }
            lines.push(format!("[{name}]"));
        } else if let Some((key, value)) = line.split_once('=') {
            let key = key.trim();
            if key.is_empty() {
                return Err(ToolError::Ini("empty key".into()));
            }
            lines.push(format!("{key} = {}", value.trim()));
        } else {
            lines.push(line.to_string());
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    let mut out = lines.join("\n");
    out.push('\n');
    if out.len() > MAX_FORMAT_OUTPUT {
        return Err(ToolError::TooLarge);
    }
    Ok(out)
}

/// Pretty-prints XML with two-space indentation. The tokenizer preserves
/// comments, CDATA, processing instructions and doctypes, and validates that
/// opening/closing tags are balanced.
pub fn format_xml(text: &str) -> Result<String, ToolError> {
    if text.trim().is_empty() {
        return Err(ToolError::Empty);
    }
    let mut out: Vec<String> = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut index = 0usize;
    let bytes = text.as_bytes();
    while index < bytes.len() {
        if bytes[index] != b'<' {
            let end = text[index..]
                .find('<')
                .map(|offset| index + offset)
                .unwrap_or(text.len());
            let content = text[index..end].trim();
            if !content.is_empty() {
                push_xml_line(&mut out, stack.len(), content);
            }
            index = end;
            continue;
        }
        if text[index..].starts_with("<!--") {
            let end = text[index + 4..]
                .find("-->")
                .map(|offset| index + 4 + offset + 3)
                .ok_or_else(|| ToolError::Xml("unterminated comment".into()))?;
            push_xml_line(&mut out, stack.len(), text[index..end].trim());
            index = end;
        } else if text[index..].starts_with("<![CDATA[") {
            let end = text[index + 9..]
                .find("]]>")
                .map(|offset| index + 9 + offset + 3)
                .ok_or_else(|| ToolError::Xml("unterminated CDATA".into()))?;
            push_xml_line(&mut out, stack.len(), text[index..end].trim());
            index = end;
        } else if text[index..].starts_with("<?") {
            let end = text[index + 2..]
                .find("?>")
                .map(|offset| index + 2 + offset + 2)
                .ok_or_else(|| ToolError::Xml("unterminated processing instruction".into()))?;
            push_xml_line(&mut out, stack.len(), text[index..end].trim());
            index = end;
        } else if text[index..].starts_with("<!") {
            let end = xml_declaration_end(text, index)
                .ok_or_else(|| ToolError::Xml("unterminated declaration".into()))?;
            push_xml_line(&mut out, stack.len(), text[index..end].trim());
            index = end;
        } else {
            let end = xml_tag_end(text, index)
                .ok_or_else(|| ToolError::Xml("unterminated tag".into()))?;
            let raw = text[index..end].trim();
            if let Some(name) = raw.strip_prefix("</") {
                let name = xml_name(name)
                    .ok_or_else(|| ToolError::Xml("missing closing tag name".into()))?;
                let Some(open) = stack.pop() else {
                    return Err(ToolError::Xml(format!("unexpected </{name}>")));
                };
                if open != name {
                    return Err(ToolError::Xml(format!(
                        "expected </{open}>, found </{name}>"
                    )));
                }
                push_xml_line(&mut out, stack.len(), raw);
            } else {
                let inner = raw
                    .strip_prefix('<')
                    .and_then(|raw| raw.strip_suffix('>'))
                    .unwrap_or(raw);
                let self_closing = inner.trim_end().ends_with('/');
                let name =
                    xml_name(inner).ok_or_else(|| ToolError::Xml("missing tag name".into()))?;
                push_xml_line(&mut out, stack.len(), raw);
                if !self_closing {
                    stack.push(name);
                }
            }
            index = end;
        }
    }
    if let Some(open) = stack.last() {
        return Err(ToolError::Xml(format!("unclosed <{open}>")));
    }
    let mut out = out.join("\n");
    out.push('\n');
    if out.len() > MAX_FORMAT_OUTPUT {
        return Err(ToolError::TooLarge);
    }
    Ok(out)
}

fn push_xml_line(out: &mut Vec<String>, depth: usize, line: &str) {
    out.push(format!("{}{}", "  ".repeat(depth), line));
}

fn xml_name(text: &str) -> Option<String> {
    let text = text.trim_start();
    let text = text.strip_prefix('/').unwrap_or(text).trim_start();
    let end = text
        .find(|ch: char| ch.is_whitespace() || ch == '/' || ch == '>')
        .unwrap_or(text.len());
    let name = &text[..end];
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// Finds the `>` ending a tag, skipping quoted attribute values.
fn xml_tag_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut quote = None;
    let mut index = start + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' | b'"' if quote == Some(bytes[index]) => quote = None,
            b'\'' | b'"' if quote.is_none() => quote = Some(bytes[index]),
            b'>' if quote.is_none() => return Some(index + 1),
            _ => {}
        }
        index += 1;
    }
    None
}

/// Finds the end of a `<!DOCTYPE ... [ ... ]>` declaration.
fn xml_declaration_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut quote = None;
    let mut brackets = 0usize;
    let mut index = start + 2;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' | b'"' if quote == Some(bytes[index]) => quote = None,
            b'\'' | b'"' if quote.is_none() => quote = Some(bytes[index]),
            b'[' if quote.is_none() => brackets += 1,
            b']' if quote.is_none() => brackets = brackets.saturating_sub(1),
            b'>' if quote.is_none() && brackets == 0 => return Some(index + 1),
            _ => {}
        }
        index += 1;
    }
    None
}

pub fn count_lines(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.bytes().filter(|byte| *byte == b'\n').count() + 1
    }
}

/// Prefixes each line with a zero-padded number and `separator`.
pub fn number_lines(text: &str, separator: &str, first: usize, width: usize) -> String {
    let width = width.max(1);
    let mut out = String::with_capacity(text.len() + 8);
    let mut number = first;
    let mut start = 0;
    for (index, ch) in text.char_indices() {
        if ch == '\n' {
            out.push_str(&format!("{number:0width$}{separator}"));
            out.push_str(&text[start..index]);
            out.push('\n');
            number += 1;
            start = index + 1;
        }
    }
    if start < text.len() {
        out.push_str(&format!("{number:0width$}{separator}"));
        out.push_str(&text[start..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trip_and_errors() {
        let text = "hello 世界";
        let encoded = encode_base64(text);
        assert_eq!(decode_base64(&encoded).unwrap(), text);
        assert!(decode_base64("!!!").is_err());
        assert_eq!(decode_base64("aGVsbG8").unwrap(), "hello");
    }

    #[test]
    fn md5_shapes() {
        assert_eq!(
            md5("abc", Md5Mode::Hex32Lower),
            "900150983cd24fb0d6963f7d28e17f72"
        );
        assert_eq!(
            md5("abc", Md5Mode::Hex32Upper),
            "900150983CD24FB0D6963F7D28E17F72"
        );
        assert_eq!(md5("abc", Md5Mode::Hex16Lower), "3cd24fb0d6963f7d");
        assert_eq!(md5("abc", Md5Mode::Hex16Upper), "3CD24FB0D6963F7D");
    }

    #[test]
    fn yaml_formatting_round_trips_and_rejects_broken_input() {
        let out = format_yaml("b: 1\na:\n  - x\n  - y\n").unwrap();
        let value: serde_yaml::Value = serde_yaml::from_str(&out).unwrap();
        assert_eq!(value["b"].as_u64(), Some(1));
        assert_eq!(value["a"][1].as_str(), Some("y"));
        assert!(format_yaml("a: [").is_err());
    }

    #[test]
    fn toml_formatting_round_trips_and_rejects_broken_input() {
        let out = format_toml("title='zpad'\n[server]\nport=8080\n").unwrap();
        let value: toml::Value = toml::from_str(&out).unwrap();
        assert_eq!(value["title"].as_str(), Some("zpad"));
        assert_eq!(value["server"]["port"].as_integer(), Some(8080));
        assert!(format_toml("port =").is_err());
    }

    #[test]
    fn json_format_and_minify() {
        let formatted = format_json(r#"{"b":1,"a":[2,3]}"#).unwrap();
        assert!(formatted.contains("\"a\""));
        assert!(formatted.contains("\"b\""));
        assert_eq!(minify_json(&formatted).unwrap(), r#"{"b":1,"a":[2,3]}"#);
        assert!(format_json("{").is_err());
    }

    #[test]
    fn ini_formatting_normalizes_sections_and_pairs() {
        let out = format_ini("  [ app ]\nname=zpad\n\n\n; keep\n port =  8080 \n").unwrap();
        assert_eq!(out, "[app]\nname = zpad\n\n; keep\nport = 8080\n");
        assert!(format_ini("[]").is_err());
        assert_eq!(
            format_ini("").unwrap_err().to_string(),
            "the input is empty"
        );
    }

    #[test]
    fn xml_formatting_indents_and_validates() {
        let out =
            format_xml("<?xml version=\"1.0\"?><root><a x=\"1>2\"/><b>text</b><!-- c --></root>")
                .unwrap();
        assert_eq!(
            out,
            "<?xml version=\"1.0\"?>\n<root>\n  <a x=\"1>2\"/>\n  <b>\n    text\n  </b>\n  <!-- c -->\n</root>\n"
        );
        assert!(format_xml("<a><b></a>").is_err());
        assert!(format_xml("<a>").is_err());
    }

    #[test]
    fn conversions_and_escapes_round_trip() {
        assert_eq!(encode_url("a b/中"), "a%20b%2F%E4%B8%AD");
        assert_eq!(decode_url("a%20b%2F%E4%B8%AD").unwrap(), "a b/中");
        let escaped = unicode_escape("A中😀\\");
        assert_eq!(escaped, "A\\u4E2D\\u{1F600}\\\\");
        assert_eq!(unicode_unescape(&escaped).unwrap(), "A中😀\\");
        assert_eq!(hex_encode("A中"), "41 E4 B8 AD");
        assert_eq!(hex_decode("41 E4 B8 AD").unwrap(), "A中");
        assert!(hex_decode("0").is_err());
    }

    #[test]
    fn yaml_toml_json_and_sorting() {
        assert_eq!(
            yaml_to_json("b: 1\na: [x, y]\n").unwrap(),
            "{\n  \"b\": 1,\n  \"a\": [\n    \"x\",\n    \"y\"\n  ]\n}"
        );
        let json = toml_to_json("title = 'zpad'\n[server]\nport = 8080\n").unwrap();
        assert!(json.contains("\"server\""));
        assert_eq!(
            sort_json_keys(r#"{"b":1,"a":{"d":4,"c":3}}"#).unwrap(),
            "{\n  \"a\": {\n    \"c\": 3,\n    \"d\": 4\n  },\n  \"b\": 1\n}"
        );
    }

    #[test]
    fn timestamps_convert_both_ways() {
        assert_eq!(convert_timestamp("0").unwrap(), "1970-01-01 00:00:00 UTC");
        assert_eq!(convert_timestamp("1970-01-01T00:00:01Z").unwrap(), "1");
    }

    #[test]
    fn html_format_and_minify() {
        let formatted = format_html("<html><body><br><p>hi</p></body></html>").unwrap();
        assert_eq!(
            formatted,
            "<html>\n  <body>\n    <br>\n    <p>\n      hi\n    </p>\n  </body>\n</html>\n"
        );
        assert_eq!(
            minify_html("<p> hello   world </p>\n<p>x</p>").unwrap(),
            "<p> hello world </p><p>x</p>"
        );
    }

    #[test]
    fn line_numbers_and_counts() {
        assert_eq!(count_lines(""), 0);
        assert_eq!(count_lines("a\nb"), 2);
        assert_eq!(number_lines("a\nb\n", ". ", 1, 2), "01. a\n02. b\n");
    }
}
