//! Bytes to text: a byte order mark, the `Content-Type` charset, the document's
//! own declaration (`<meta charset>` or `@charset`, in the first 1,024 bytes),
//! and UTF-8 when nothing says otherwise. Implements WHATWG Encoding Standard
//! UTF-8, UTF-16, single-byte encodings (Windows-125x, ISO-8859-x, KOI8-R/U,
//! IBM866, macintosh, x-mac-cyrillic), and Shift_JIS.
mod tables;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Charset {
    Utf8,
    Utf16Le,
    Utf16Be,
    Windows1252,
    Ibm866,
    Iso8859_2,
    Iso8859_3,
    Iso8859_4,
    Iso8859_5,
    Iso8859_6,
    Iso8859_7,
    Iso8859_8,
    Iso8859_8I,
    Iso8859_10,
    Iso8859_13,
    Iso8859_14,
    Iso8859_15,
    Iso8859_16,
    Koi8R,
    Koi8U,
    Macintosh,
    Windows874,
    Windows1250,
    Windows1251,
    Windows1253,
    Windows1254,
    Windows1255,
    Windows1256,
    Windows1257,
    Windows1258,
    XMacCyrillic,
    ShiftJis,
}

impl Charset {
    /// Canonical WHATWG encoding name (for `document.characterSet`).
    pub fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf16Le => "UTF-16LE",
            Self::Utf16Be => "UTF-16BE",
            Self::Windows1252 => "windows-1252",
            Self::Ibm866 => "IBM866",
            Self::Iso8859_2 => "ISO-8859-2",
            Self::Iso8859_3 => "ISO-8859-3",
            Self::Iso8859_4 => "ISO-8859-4",
            Self::Iso8859_5 => "ISO-8859-5",
            Self::Iso8859_6 => "ISO-8859-6",
            Self::Iso8859_7 => "ISO-8859-7",
            Self::Iso8859_8 => "ISO-8859-8",
            Self::Iso8859_8I => "ISO-8859-8-I",
            Self::Iso8859_10 => "ISO-8859-10",
            Self::Iso8859_13 => "ISO-8859-13",
            Self::Iso8859_14 => "ISO-8859-14",
            Self::Iso8859_15 => "ISO-8859-15",
            Self::Iso8859_16 => "ISO-8859-16",
            Self::Koi8R => "KOI8-R",
            Self::Koi8U => "KOI8-U",
            Self::Macintosh => "macintosh",
            Self::Windows874 => "windows-874",
            Self::Windows1250 => "windows-1250",
            Self::Windows1251 => "windows-1251",
            Self::Windows1253 => "windows-1253",
            Self::Windows1254 => "windows-1254",
            Self::Windows1255 => "windows-1255",
            Self::Windows1256 => "windows-1256",
            Self::Windows1257 => "windows-1257",
            Self::Windows1258 => "windows-1258",
            Self::XMacCyrillic => "x-mac-cyrillic",
            Self::ShiftJis => "Shift_JIS",
        }
    }

    /// Lowercase encoding name (for `TextDecoder.prototype.encoding`).
    pub fn encoding_name(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Utf16Le => "utf-16le",
            Self::Utf16Be => "utf-16be",
            Self::Windows1252 => "windows-1252",
            Self::Ibm866 => "ibm866",
            Self::Iso8859_2 => "iso-8859-2",
            Self::Iso8859_3 => "iso-8859-3",
            Self::Iso8859_4 => "iso-8859-4",
            Self::Iso8859_5 => "iso-8859-5",
            Self::Iso8859_6 => "iso-8859-6",
            Self::Iso8859_7 => "iso-8859-7",
            Self::Iso8859_8 => "iso-8859-8",
            Self::Iso8859_8I => "iso-8859-8-i",
            Self::Iso8859_10 => "iso-8859-10",
            Self::Iso8859_13 => "iso-8859-13",
            Self::Iso8859_14 => "iso-8859-14",
            Self::Iso8859_15 => "iso-8859-15",
            Self::Iso8859_16 => "iso-8859-16",
            Self::Koi8R => "koi8-r",
            Self::Koi8U => "koi8-u",
            Self::Macintosh => "macintosh",
            Self::Windows874 => "windows-874",
            Self::Windows1250 => "windows-1250",
            Self::Windows1251 => "windows-1251",
            Self::Windows1253 => "windows-1253",
            Self::Windows1254 => "windows-1254",
            Self::Windows1255 => "windows-1255",
            Self::Windows1256 => "windows-1256",
            Self::Windows1257 => "windows-1257",
            Self::Windows1258 => "windows-1258",
            Self::XMacCyrillic => "x-mac-cyrillic",
            Self::ShiftJis => "shift_jis",
        }
    }

    pub fn bom(self) -> &'static [u8] {
        match self {
            Self::Utf8 => b"\xEF\xBB\xBF",
            Self::Utf16Le => b"\xFF\xFE",
            Self::Utf16Be => b"\xFE\xFF",
            _ => b"",
        }
    }

    fn single_byte_table(self) -> Option<&'static [u16; 128]> {
        Some(match self {
            Self::Windows1252 => &tables::WINDOWS_1252,
            Self::Ibm866 => &tables::IBM866,
            Self::Iso8859_2 => &tables::ISO_8859_2,
            Self::Iso8859_3 => &tables::ISO_8859_3,
            Self::Iso8859_4 => &tables::ISO_8859_4,
            Self::Iso8859_5 => &tables::ISO_8859_5,
            Self::Iso8859_6 => &tables::ISO_8859_6,
            Self::Iso8859_7 => &tables::ISO_8859_7,
            Self::Iso8859_8 | Self::Iso8859_8I => &tables::ISO_8859_8,
            Self::Iso8859_10 => &tables::ISO_8859_10,
            Self::Iso8859_13 => &tables::ISO_8859_13,
            Self::Iso8859_14 => &tables::ISO_8859_14,
            Self::Iso8859_15 => &tables::ISO_8859_15,
            Self::Iso8859_16 => &tables::ISO_8859_16,
            Self::Koi8R => &tables::KOI8_R,
            Self::Koi8U => &tables::KOI8_U,
            Self::Macintosh => &tables::MACINTOSH,
            Self::Windows874 => &tables::WINDOWS_874,
            Self::Windows1250 => &tables::WINDOWS_1250,
            Self::Windows1251 => &tables::WINDOWS_1251,
            Self::Windows1253 => &tables::WINDOWS_1253,
            Self::Windows1254 => &tables::WINDOWS_1254,
            Self::Windows1255 => &tables::WINDOWS_1255,
            Self::Windows1256 => &tables::WINDOWS_1256,
            Self::Windows1257 => &tables::WINDOWS_1257,
            Self::Windows1258 => &tables::WINDOWS_1258,
            Self::XMacCyrillic => &tables::X_MAC_CYRILLIC,
            _ => return None,
        })
    }
}

const PRESCAN: usize = 1024;

/// The encoding a WHATWG charset label names.
pub fn from_label(label: &str) -> Option<Charset> {
    let label = label.trim_matches(|c: char| matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ' | '"' | '\'')).to_ascii_lowercase();
    Some(match label.as_str() {
        "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8" | "utf-8" | "utf8" | "x-unicode20utf8" => Charset::Utf8,
        "utf-16" | "utf-16le" | "csunicode" | "iso-10646-ucs-2" | "ucs-2" | "unicode" | "unicodefeff" => Charset::Utf16Le,
        "utf-16be" | "unicodefffe" => Charset::Utf16Be,
        "ansi_x3.4-1968" | "ascii" | "cp1252" | "cp819" | "csisolatin1" | "ibm819" | "iso-8859-1" | "iso-ir-100"
        | "iso8859-1" | "iso88591" | "iso_8859-1" | "iso_8859-1:1987" | "l1" | "latin1" | "us-ascii"
        | "windows-1252" | "x-cp1252" => Charset::Windows1252,
        "866" | "cp866" | "csibm866" | "ibm866" => Charset::Ibm866,
        "csisolatin2" | "iso-8859-2" | "iso-ir-101" | "iso8859-2" | "iso88592" | "iso_8859-2" | "iso_8859-2:1987"
        | "l2" | "latin2" => Charset::Iso8859_2,
        "csisolatin3" | "iso-8859-3" | "iso-ir-109" | "iso8859-3" | "iso88593" | "iso_8859-3" | "iso_8859-3:1988"
        | "l3" | "latin3" => Charset::Iso8859_3,
        "csisolatin4" | "iso-8859-4" | "iso-ir-110" | "iso8859-4" | "iso88594" | "iso_8859-4" | "iso_8859-4:1988"
        | "l4" | "latin4" => Charset::Iso8859_4,
        "csisolatincyrillic" | "cyrillic" | "iso-8859-5" | "iso-ir-144" | "iso8859-5" | "iso88595" | "iso_8859-5"
        | "iso_8859-5:1988" => Charset::Iso8859_5,
        "arabic" | "asmo-708" | "csiso88596e" | "csiso88596i" | "csisolatinarabic" | "ecma-114" | "iso-8859-6"
        | "iso-8859-6-e" | "iso-8859-6-i" | "iso-ir-127" | "iso8859-6" | "iso88596" | "iso_8859-6"
        | "iso_8859-6:1987" => Charset::Iso8859_6,
        "csisolatingreek" | "ecma-118" | "elot_928" | "greek" | "greek8" | "iso-8859-7" | "iso-ir-126"
        | "iso8859-7" | "iso88597" | "iso_8859-7" | "iso_8859-7:1987" | "sun_eu_greek" => Charset::Iso8859_7,
        "csiso88598e" | "csisolatinhebrew" | "hebrew" | "iso-8859-8" | "iso-8859-8-e" | "iso-ir-138" | "iso8859-8"
        | "iso88598" | "iso_8859-8" | "iso_8859-8:1988" | "visual" => Charset::Iso8859_8,
        "csiso88598i" | "iso-8859-8-i" | "logical" => Charset::Iso8859_8I,
        "csisolatin6" | "iso-8859-10" | "iso-ir-157" | "iso8859-10" | "iso885910" | "l6" | "latin6" => Charset::Iso8859_10,
        "iso-8859-13" | "iso8859-13" | "iso885913" => Charset::Iso8859_13,
        "iso-8859-14" | "iso8859-14" | "iso885914" => Charset::Iso8859_14,
        "csisolatin9" | "iso-8859-15" | "iso8859-15" | "iso885915" | "iso_8859-15" | "l9" => Charset::Iso8859_15,
        "iso-8859-16" => Charset::Iso8859_16,
        "cskoi8r" | "koi" | "koi8" | "koi8-r" | "koi8_r" => Charset::Koi8R,
        "koi8-ru" | "koi8-u" => Charset::Koi8U,
        "csmacintosh" | "mac" | "macintosh" | "x-mac-roman" => Charset::Macintosh,
        "dos-874" | "iso-8859-11" | "iso8859-11" | "iso885911" | "tis-620" | "windows-874" => Charset::Windows874,
        "cp1250" | "windows-1250" | "x-cp1250" => Charset::Windows1250,
        "cp1251" | "windows-1251" | "x-cp1251" => Charset::Windows1251,
        "cp1253" | "windows-1253" | "x-cp1253" => Charset::Windows1253,
        "cp1254" | "csisolatin5" | "iso-8859-9" | "iso-ir-148" | "iso8859-9" | "iso88599" | "iso_8859-9"
        | "iso_8859-9:1989" | "l5" | "latin5" | "windows-1254" | "x-cp1254" => Charset::Windows1254,
        "cp1255" | "windows-1255" | "x-cp1255" => Charset::Windows1255,
        "cp1256" | "windows-1256" | "x-cp1256" => Charset::Windows1256,
        "cp1257" | "windows-1257" | "x-cp1257" => Charset::Windows1257,
        "cp1258" | "windows-1258" | "x-cp1258" => Charset::Windows1258,
        "x-mac-cyrillic" | "x-mac-ukrainian" => Charset::XMacCyrillic,
        "csshiftjis" | "ms932" | "ms_kanji" | "shift-jis" | "shift_jis" | "sjis" | "windows-31j" | "x-sjis" => Charset::ShiftJis,
        _ => return None,
    })
}

/// The value of the `charset=` parameter in a content type.
pub(crate) fn charset_parameter(content_type: &str) -> Option<&str> {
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
        if s.is_empty() || s.starts_with('>') { return out; }
        let end = s[1..].find(|c| space(c) || c == '=' || c == '>').map_or(s.len(), |i| i + 1);
        let name = &s[..end];
        s = s[end..].trim_start_matches(|c: char| c.is_ascii_whitespace());
        let Some(rest) = s.strip_prefix('=') else { out.push((name, "")); continue; };
        let rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let value = match rest.chars().next() {
            Some(quote @ ('"' | '\'')) => match rest[1..].split_once(quote) {
                Some((value, after)) => { s = after; value }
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
pub(crate) fn meta_prescan(bytes: &[u8]) -> Option<Charset> {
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
        let meta = s.strip_prefix("<meta")
            .filter(|rest| rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '/'));
        s = &s[1..];
        let Some(rest) = meta else { continue };
        let attrs = attributes(rest);
        let get = |name: &str| attrs.iter().find(|(n, _)| *n == name).map(|(_, v)| *v);
        let label = get("charset").or_else(|| {
            (get("http-equiv") == Some("content-type")).then(|| get("content").and_then(charset_parameter))?
        });
        if let Some(found) = label.and_then(from_label) {
            return Some(match found {
                Charset::Utf16Le | Charset::Utf16Be => Charset::Utf8,
                other => other,
            });
        }
    }
    None
}

fn decode_shift_jis(bytes: &[u8], fatal: bool) -> Result<String, ()> {
    let jis = tables::jis0208();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        i += 1;
        if b <= 0x80 {
            out.push(b as char);
        } else if (0xA1..=0xDF).contains(&b) {
            out.push(char::from_u32(0xFF61 + (b - 0xA1) as u32).unwrap());
        } else if (0x81..=0x9F).contains(&b) || (0xE0..=0xFC).contains(&b) {
            if i >= bytes.len() {
                if fatal { return Err(()); }
                out.push('\u{FFFD}');
                break;
            }
            let trail = bytes[i];
            i += 1;
            let cp = if (0x40..=0x7E).contains(&trail) || (0x80..=0xFC).contains(&trail) {
                let offset = if trail < 0x7F { 0x40 } else { 0x41 };
                let lead_offset = if b < 0xA0 { 0x81 } else { 0xC1 };
                let ptr = (b as usize - lead_offset) * 188 + (trail as usize - offset);
                if (8836..=10715).contains(&ptr) {
                    (0xE000 + ptr - 8836) as u32
                } else {
                    jis.get(ptr).copied().unwrap_or(0) as u32
                }
            } else {
                0
            };
            if let Some(ch) = (cp != 0).then(|| char::from_u32(cp)).flatten() {
                out.push(ch);
            } else {
                if fatal { return Err(()); }
                out.push('\u{FFFD}');
                if trail < 0x80 { i -= 1; }
            }
        } else {
            if fatal { return Err(()); }
            out.push('\u{FFFD}');
        }
    }
    Ok(out)
}

pub fn decode_with_fatal(bytes: &[u8], charset: Charset, fatal: bool) -> Result<String, ()> {
    if let Some(table) = charset.single_byte_table() {
        let mut out = String::with_capacity(bytes.len());
        for &b in bytes {
            if b < 0x80 {
                out.push(b as char);
            } else {
                let cp = table[(b - 0x80) as usize];
                if cp == 0 {
                    if fatal { return Err(()); }
                    out.push('\u{FFFD}');
                } else {
                    out.push(char::from_u32(cp as u32).unwrap_or('\u{FFFD}'));
                }
            }
        }
        return Ok(out);
    }
    match charset {
        Charset::Utf8 => {
            if fatal {
                std::str::from_utf8(bytes).map(str::to_owned).map_err(|_| ())
            } else {
                Ok(String::from_utf8_lossy(bytes).into_owned())
            }
        }
        Charset::Utf16Le | Charset::Utf16Be => {
            let units = bytes.chunks_exact(2).map(|pair| match charset {
                Charset::Utf16Le => u16::from_le_bytes([pair[0], pair[1]]),
                _ => u16::from_be_bytes([pair[0], pair[1]]),
            });
            let mut out = String::with_capacity(bytes.len());
            for c in char::decode_utf16(units) {
                match c {
                    Ok(ch) => out.push(ch),
                    Err(_) if fatal => return Err(()),
                    Err(_) => out.push('\u{FFFD}'),
                }
            }
            if bytes.len() % 2 != 0 {
                if fatal { return Err(()); }
                out.push('\u{FFFD}');
            }
            Ok(out)
        }
        Charset::ShiftJis => decode_shift_jis(bytes, fatal),
        _ => unreachable!(),
    }
}

pub fn decode_with(bytes: &[u8], charset: Charset) -> String {
    decode_with_fatal(bytes, charset, false).unwrap_or_default()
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

/// The text of a style sheet (CSS Syntax 3 §3.2): its BOM, the `Content-Type` charset, a
/// leading `@charset "...";`, then UTF-8.
pub fn decode_css(bytes: &[u8], content_type: Option<&str>) -> String {
    decode_css_with_fallback(bytes, content_type, None)
}

/// `decode_css` with the environment encoding (the referring document's, or a `<link charset>`)
/// tried after `@charset` and before UTF-8.
pub fn decode_css_with_fallback(bytes: &[u8], content_type: Option<&str>, fallback: Option<&str>) -> String {
    makepad_web_css::decode_stylesheet_bytes(bytes, content_type.and_then(charset_parameter), fallback)
}

/// The text of anything else that declares no encoding of its own.
pub fn decode_text(bytes: &[u8], content_type: Option<&str>) -> String {
    decode(bytes, content_type, |_| None)
}

/// Decodes text using BOM, `Content-Type` charset, an explicit fallback label
/// (such as `<script charset="...">`), or UTF-8.
pub fn decode_text_with_fallback(bytes: &[u8], content_type: Option<&str>, fallback: Option<&str>) -> String {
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
        .or_else(|| fallback.and_then(from_label))
        .unwrap_or(Charset::Utf8);
    decode_with(bytes, charset)
}
