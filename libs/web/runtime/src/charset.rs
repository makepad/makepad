//! Bytes to text: a byte order mark, the `Content-Type` charset, the document's
//! own declaration (`<meta charset>` or `@charset`, in the first 1,024 bytes),
//! and UTF-8 when nothing says otherwise. UTF-8, UTF-16 and Windows-1252
//! (which the web also means by ASCII and Latin-1) are decoded; any other
//! label is passed over.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Charset {
    Utf8,
    Utf16Le,
    Utf16Be,
    Windows1252,
}

const PRESCAN: usize = 1024;

/// Windows-1252 for the bytes `0x80..=0x9F`; the rest is Latin-1.
const C1: [u16; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
];

/// The encoding a charset label names.
pub fn from_label(label: &str) -> Option<Charset> {
    let label = label.trim().trim_matches(['"', '\'']).to_ascii_lowercase();
    Some(match label.as_str() {
        "utf-8" | "utf8" | "unicode-1-1-utf-8" => Charset::Utf8,
        "utf-16" | "utf-16le" => Charset::Utf16Le,
        "utf-16be" => Charset::Utf16Be,
        "windows-1252" | "cp1252" | "x-cp1252" | "iso-8859-1" | "iso8859-1" | "iso_8859-1" | "latin1"
        | "l1" | "us-ascii" | "ascii" => Charset::Windows1252,
        _ => return None,
    })
}

/// The value of the `charset=` parameter in a content type.
fn charset_parameter(content_type: &str) -> Option<&str> {
    let lower = content_type.to_ascii_lowercase();
    let mut from = 0;
    while let Some(found) = lower[from..].find("charset") {
        let after = from + found + "charset".len();
        if let Some(value) = content_type[after..].trim_start().strip_prefix('=') {
            let value = value.trim_start();
            let value = match value.chars().next() {
                Some(quote @ ('"' | '\'')) => value[1..].split(quote).next().unwrap_or(""),
                _ => value.split([';', ' ', '\t']).next().unwrap_or(""),
            };
            return Some(value);
        }
        from = after;
    }
    None
}

/// The attributes of a tag whose name has been read, up to its `>`.
fn attributes(mut s: &str) -> Vec<(&str, &str)> {
    let space = |c: char| c.is_ascii_whitespace() || c == '/';
    let mut out = Vec::new();
    loop {
        s = s.trim_start_matches(space);
        if s.is_empty() || s.starts_with('>') {
            return out;
        }
        let end = s[1..].find(|c| space(c) || c == '=' || c == '>').map_or(s.len(), |i| i + 1);
        let name = &s[..end];
        s = s[end..].trim_start_matches(|c: char| c.is_ascii_whitespace());
        let Some(rest) = s.strip_prefix('=') else {
            out.push((name, ""));
            continue;
        };
        let rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let value = match rest.chars().next() {
            Some(quote @ ('"' | '\'')) => match rest[1..].split_once(quote) {
                Some((value, after)) => {
                    s = after;
                    value
                }
                None => return out,
            },
            _ => {
                let end = rest.find(|c: char| c.is_ascii_whitespace() || c == '>').unwrap_or(rest.len());
                s = &rest[end..];
                &rest[..end]
            }
        };
        out.push((name, value));
    }
}

/// The encoding an HTML document declares in its first bytes.
fn meta_prescan(bytes: &[u8]) -> Option<Charset> {
    // Every byte that matters to the scan is ASCII.
    let head: String = bytes[..bytes.len().min(PRESCAN)]
        .iter()
        .map(|&b| if b.is_ascii() { b.to_ascii_lowercase() as char } else { '?' })
        .collect();
    let mut s = head.as_str();
    while let Some(open) = s.find('<') {
        s = &s[open..];
        if let Some(comment) = s.strip_prefix("<!--") {
            s = comment.split_once("-->")?.1;
            continue;
        }
        let meta = s
            .strip_prefix("<meta")
            .filter(|rest| rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '/'));
        s = &s[1..];
        let Some(rest) = meta else { continue };
        let attrs = attributes(rest);
        let get = |name: &str| attrs.iter().find(|(n, _)| *n == name).map(|(_, v)| *v);
        let label = get("charset").or_else(|| {
            (get("http-equiv") == Some("content-type")).then(|| get("content").and_then(charset_parameter))?
        });
        if let Some(found) = label.and_then(from_label) {
            // A document read as bytes up to here is not UTF-16.
            return Some(match found {
                Charset::Utf16Le | Charset::Utf16Be => Charset::Utf8,
                other => other,
            });
        }
    }
    None
}

fn css_charset(bytes: &[u8]) -> Option<Charset> {
    let rest = bytes.strip_prefix(b"@charset \"")?;
    let end = rest.iter().take(PRESCAN).position(|&b| b == b'"')?;
    match from_label(std::str::from_utf8(&rest[..end]).ok()?)? {
        Charset::Utf16Le | Charset::Utf16Be => Some(Charset::Utf8),
        other => Some(other),
    }
}

pub fn decode_with(bytes: &[u8], charset: Charset) -> String {
    match charset {
        Charset::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
        Charset::Utf16Le | Charset::Utf16Be => {
            let units = bytes.chunks(2).map(|pair| match (pair, charset) {
                ([a, b], Charset::Utf16Le) => u16::from_le_bytes([*a, *b]),
                ([a, b], _) => u16::from_be_bytes([*a, *b]),
                _ => 0xFFFD,
            });
            char::decode_utf16(units).map(|c| c.unwrap_or('\u{FFFD}')).collect()
        }
        Charset::Windows1252 => bytes
            .iter()
            .map(|&b| match b {
                0x80..=0x9F => char::from_u32(C1[(b - 0x80) as usize] as u32).unwrap_or('\u{FFFD}'),
                _ => b as char,
            })
            .collect(),
    }
}

fn decode(bytes: &[u8], content_type: Option<&str>, declared: fn(&[u8]) -> Option<Charset>) -> String {
    for (mark, charset) in [
        (&[0xEF, 0xBB, 0xBF][..], Charset::Utf8),
        (&[0xFE, 0xFF][..], Charset::Utf16Be),
        (&[0xFF, 0xFE][..], Charset::Utf16Le),
    ] {
        if let Some(rest) = bytes.strip_prefix(mark) {
            return decode_with(rest, charset);
        }
    }
    let charset = content_type
        .and_then(charset_parameter)
        .and_then(from_label)
        .or_else(|| declared(bytes))
        .unwrap_or(Charset::Utf8);
    decode_with(bytes, charset)
}

/// The text of an HTML document.
pub fn decode_html(bytes: &[u8], content_type: Option<&str>) -> String {
    decode(bytes, content_type, meta_prescan)
}

/// The text of a style sheet.
pub fn decode_css(bytes: &[u8], content_type: Option<&str>) -> String {
    decode(bytes, content_type, css_charset)
}

/// The text of anything else that declares no encoding of its own.
pub fn decode_text(bytes: &[u8], content_type: Option<&str>) -> String {
    decode(bytes, content_type, |_| None)
}
