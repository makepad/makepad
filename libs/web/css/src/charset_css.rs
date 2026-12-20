//! CSS Syntax 3 byte stream decoding. Labels use the Encoding Standard.
use makepad_web_types::charset::{shift_jis_pair, Charset};

fn encoding(label: &str) -> Option<Charset> {
    let enc = Charset::for_label(label.trim_matches([' ', '\t', '\r', '\n', '\x0c']))?;
    // Unsupported labels leave the next source of an encoding in play.
    match enc {
        Charset::Utf8 | Charset::Utf16Le | Charset::Utf16Be | Charset::ShiftJis => Some(enc),
        _ => enc.single_byte_table().map(|_| enc),
    }
}

fn declared_encoding(bytes: &[u8]) -> Option<Charset> {
    let head = bytes[..bytes.len().min(1024)].strip_prefix(b"@charset \"")?;
    let end = head.iter().position(|&b| b == b'"')?;
    if head.get(end + 1) != Some(&b';') { return None; }
    match encoding(std::str::from_utf8(&head[..end]).ok()?)? {
        Charset::Utf16Le | Charset::Utf16Be => Some(Charset::Utf8),
        enc => Some(enc),
    }
}

fn shift_jis(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(bytes.len());
    let mut input = bytes.iter().copied().peekable();
    while let Some(lead) = input.next() {
        let ch = match lead {
            0..=0x80 => Some(lead as char),
            0xa1..=0xdf => char::from_u32(0xff61 + u32::from(lead - 0xa1)),
            0x81..=0x9f | 0xe0..=0xfc => input.peek().copied().and_then(|trail| {
                let ch = shift_jis_pair(lead, trail);
                if ch.is_some() || !trail.is_ascii() { input.next(); }
                ch
            }),
            _ => None,
        };
        result.push(ch.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    result
}

/// Decodes a stylesheet using its BOM, transport label, leading charset declaration,
/// or environment encoding, in that order. UTF-8 is the default.
pub fn decode_stylesheet_bytes(bytes: &[u8], http_charset: Option<&str>, fallback_charset: Option<&str>) -> String {
    let (bytes, enc) = Charset::strip_bom(bytes).unwrap_or_else(|| {
        let enc = http_charset.and_then(encoding).or_else(|| declared_encoding(bytes))
            .or_else(|| fallback_charset.and_then(encoding)).unwrap_or(Charset::Utf8);
        (bytes, enc)
    });
    match enc {
        Charset::Utf16Le | Charset::Utf16Be => {
            let mut chunks = bytes.chunks_exact(2);
            let units = chunks.by_ref().map(|p| if matches!(enc, Charset::Utf16Le) {
                u16::from_le_bytes([p[0], p[1]])
            } else { u16::from_be_bytes([p[0], p[1]]) });
            let mut s: String = char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect();
            if !chunks.remainder().is_empty() { s.push(char::REPLACEMENT_CHARACTER); }
            s
        }
        Charset::ShiftJis => shift_jis(bytes),
        _ => {
            let Some(table) = enc.single_byte_table() else {
                return String::from_utf8_lossy(bytes).into_owned();
            };
            bytes.iter().map(|&b| {
                if b.is_ascii() { return b as char; }
                let cp = table[usize::from(b - 128)];
                if cp == 0 { char::REPLACEMENT_CHARACTER } else {
                    char::from_u32(u32::from(cp)).unwrap_or(char::REPLACEMENT_CHARACTER)
                }
            }).collect()
        }
    }
}
