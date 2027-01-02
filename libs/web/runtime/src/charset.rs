//! Bytes to text: a byte order mark, the `Content-Type` charset, the document's
//! own declaration (`<meta charset>` or `@charset`, in the first 1,024 bytes),
//! and UTF-8 when nothing says otherwise. Names every WHATWG Encoding Standard
//! encoding and decodes UTF-8, UTF-16, the single-byte ones (Windows-125x,
//! ISO-8859-x, KOI8-R/U, IBM866, macintosh, x-mac-cyrillic, x-user-defined),
//! the multi-byte ones (Shift_JIS, EUC-JP, ISO-2022-JP, EUC-KR, Big5, GBK,
//! gb18030) and `replacement`. `encode_form` and `encode_query` are the standard's
//! encoders, as forms and URLs use them.
use makepad_web_net::{url::PercentEncodeSet, Url};

mod cjk_tables;
mod multibyte;
#[cfg(test)]
mod tests;

pub(crate) use multibyte::{decode_multi_byte, is_multi_byte, Iso2022Jp};

pub use makepad_web_types::charset::Charset;

const PRESCAN: usize = 1024;

/// The encoding a WHATWG charset label names. Quotes are trimmed with the
/// ASCII whitespace for headers that quote the label.
pub fn from_label(label: &str) -> Option<Charset> {
    let label = label.trim_matches(|c: char| matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ' | '"' | '\''));
    Charset::for_label(label)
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
                Charset::XUserDefined => Charset::Windows1252,
                other => other,
            });
        }
    }
    None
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
                // A lead surrogate and a lone byte at the end are one error.
                let lead_surrogate = bytes.len() >= 3 && {
                    let pair = [bytes[bytes.len() - 3], bytes[bytes.len() - 2]];
                    let unit = if charset == Charset::Utf16Le { u16::from_le_bytes(pair) } else { u16::from_be_bytes(pair) };
                    (0xD800..=0xDBFF).contains(&unit)
                };
                if !lead_surrogate { out.push('\u{FFFD}'); }
            }
            Ok(out)
        }
        Charset::XUserDefined => Ok(bytes.iter().map(|&b| {
            if b < 0x80 { b as char } else { char::from_u32(0xF700 + u32::from(b)).unwrap_or('\u{FFFD}') }
        }).collect()),
        // The whole of a non-empty input is one error.
        Charset::Replacement if bytes.is_empty() => Ok(String::new()),
        Charset::Replacement if fatal => Err(()),
        Charset::Replacement => Ok('\u{FFFD}'.into()),
        _ => decode_multi_byte(bytes, charset, &mut Iso2022Jp::default(), true, fatal).map(|(text, _)| text),
    }
}

/// The standard's encoder over a whole string: `bytes` receives the output a piece at a
/// time, `None` first and the code point for each one the encoding cannot write.
fn encode_each(text: &str, charset: Charset, mut piece: impl FnMut(&[u8], Option<char>)) {
    let charset = charset.output_encoding();
    if charset == Charset::Utf8 {
        return piece(text.as_bytes(), None);
    }
    let table = charset.single_byte_table();
    let mut jis = multibyte::Iso2022JpEncoder::default();
    let mut out = Vec::with_capacity(16);
    for ch in text.chars() {
        out.clear();
        let error = if charset == Charset::Iso2022Jp {
            jis.encode(ch, &mut out)
        } else if ch.is_ascii() {
            out.push(ch as u8);
            None
        } else if let Some(table) = table {
            match table.iter().position(|&cp| cp != 0 && u32::from(cp) == u32::from(ch)) {
                Some(at) => { out.push(0x80 + at as u8); None }
                None => Some(ch),
            }
        } else if charset == Charset::XUserDefined {
            match u32::from(ch) {
                cp @ 0xF780..=0xF7FF => { out.push(cp as u8); None }
                _ => Some(ch),
            }
        } else {
            (!multibyte::encode_multi_byte(ch, charset, &mut out)).then_some(ch)
        };
        piece(&out, error);
    }
    out.clear();
    jis.finish(&mut out);
    piece(&out, None);
}

/// The bytes a form submits for `text` in a document's encoding: what it cannot write
/// becomes a decimal character reference (URL Standard, `application/x-www-form-urlencoded`
/// serializing; HTML form submission).
pub fn encode_form(text: &str, charset: Charset) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len());
    encode_each(text, charset, |out, error| {
        bytes.extend_from_slice(out);
        if let Some(ch) = error {
            bytes.extend_from_slice(format!("&#{};", u32::from(ch)).as_bytes());
        }
    });
    bytes
}

/// The URL Standard's "percent-encode after encoding". The character reference for
/// an unmappable scalar always escapes `&`, `#` and `;`, even in a query.
fn append_encoded(out: &mut String, text: &str, charset: Charset, set: PercentEncodeSet) {
    encode_each(text, charset, |bytes, error| {
        set.append(out, bytes);
        if let Some(ch) = error {
            out.push_str(&format!("%26%23{}%3B", u32::from(ch)));
        }
    });
}

/// Encode a query using the document's charset. Special schemes also escape apostrophes.
pub fn encode_query(text: &str, charset: Charset, special: bool) -> String {
    let mut query = String::with_capacity(text.len());
    let set = if special { PercentEncodeSet::SpecialQuery } else { PercentEncodeSet::Query };
    append_encoded(&mut query, text, charset, set);
    query
}

/// The URL parser's encoding override, for a `url` parsed (as UTF-8) from `input` in a
/// document encoded as `charset`: a query that came from `input` is encoded again in that
/// encoding. An inherited query stays, and so does one of a `ws:` or non-special URL.
pub fn encode_url_query(url: &mut Url, input: &str, charset: Charset) {
    if charset.output_encoding() == Charset::Utf8 || !matches!(url.scheme(), "http" | "https" | "file" | "ftp") {
        return;
    }
    let input = input.trim_matches(|c: char| c <= ' ').replace(['\t', '\n', '\r'], "");
    let before_fragment = input.split('#').next().unwrap_or("");
    if let Some((_, query)) = before_fragment.split_once('?') {
        // The setter drops one leading `?` and leaves what is already encoded.
        url.set_search(&format!("?{}", encode_query(query, charset, true)));
    }
}

/// The encoding a form submits in (HTML "picking an encoding for the form"): the first
/// `accept-charset` token that names one, UTF-8 if there are tokens but none does, else
/// the document's.
pub fn form_encoding(accept_charset: Option<&str>, document: Charset) -> Charset {
    let mut labels = accept_charset.unwrap_or("").split_ascii_whitespace().peekable();
    let picked = match labels.peek() {
        Some(_) => labels.find_map(from_label).unwrap_or(Charset::Utf8),
        None => document,
    };
    picked.output_encoding()
}

/// The `application/x-www-form-urlencoded` serializer in an encoding.
pub fn encode_urlencoded(pairs: &[(String, String)], charset: Charset) -> String {
    let mut out = String::new();
    for (name, value) in pairs {
        append_urlencoded_pair(&mut out, name, value, charset);
    }
    out
}

pub(crate) fn append_urlencoded_pair(out: &mut String, name: &str, value: &str, charset: Charset) {
    if !out.is_empty() { out.push('&'); }
    append_encoded(out, name, charset, PercentEncodeSet::Form);
    out.push('=');
    append_encoded(out, value, charset, PercentEncodeSet::Form);
}

/// Lossy decoding, for documents and files.
pub fn decode_with(bytes: &[u8], charset: Charset) -> String {
    decode_with_fatal(bytes, charset, false).unwrap_or_else(|()| String::from_utf8_lossy(bytes).into_owned())
}

fn encoding<'a>(bytes: &'a [u8], content_type: Option<&str>, declared: impl FnOnce(&[u8]) -> Option<Charset>) -> (&'a [u8], Charset) {
    if let Some(tagged) = Charset::strip_bom(bytes) { return tagged; }
    let charset = content_type
        .and_then(charset_parameter)
        .and_then(from_label)
        .or_else(|| declared(bytes))
        .unwrap_or(Charset::Utf8);
    (bytes, charset)
}

fn decode(bytes: &[u8], content_type: Option<&str>, declared: impl FnOnce(&[u8]) -> Option<Charset>) -> String {
    let (bytes, charset) = encoding(bytes, content_type, declared);
    decode_with(bytes, charset)
}

/// Wait for enough input to disambiguate a split BOM or a partial
/// encoding declaration before committing a network document.
pub(crate) fn html_encoding(bytes: &[u8], content_type: &str, last: bool) -> Option<Charset> {
    if let Some((_, charset)) = Charset::strip_bom(bytes) { return Some(charset); }
    if bytes.len() < 3 && [Charset::Utf8, Charset::Utf16Le, Charset::Utf16Be].iter().any(|c| c.bom().starts_with(bytes)) {
        return None;
    }
    if let Some(charset) = charset_parameter(content_type).and_then(from_label) { return Some(charset); }
    if last || bytes.len() >= PRESCAN {
        return Some(meta_prescan(bytes).unwrap_or(Charset::Utf8));
    }
    // A label split inside an attribute is not a declaration yet.
    let end = bytes.iter().rposition(|&b| b == b'>')?;
    meta_prescan(&bytes[..=end])
}

/// Decode only whole code points. The caller retains the suffix and
/// supplies it with the next chunk, including a final empty flush.
pub(crate) fn decode_chunk(bytes: &[u8], charset: Charset, jis: &mut Iso2022Jp, last: bool, fatal: bool) -> Result<(String, usize), ()> {
    if is_multi_byte(charset) {
        return decode_multi_byte(bytes, charset, jis, last, fatal);
    }
    let used = if last { bytes.len() } else { complete_prefix(charset, bytes) };
    Ok((decode_with_fatal(&bytes[..used], charset, fatal)?, used))
}

fn complete_prefix(charset: Charset, bytes: &[u8]) -> usize {
    match charset {
        Charset::Utf8 => {
            // A possible incomplete code point starts in the last three bytes.
            let start = bytes.len().saturating_sub(3);
            for i in start..bytes.len() {
                if bytes[i] >= 0xc2 && std::str::from_utf8(&bytes[i..])
                    .is_err_and(|e| e.valid_up_to() == 0 && e.error_len().is_none()) { return i; }
            }
            bytes.len()
        }
        Charset::Utf16Le | Charset::Utf16Be => {
            let n = bytes.len() & !1;
            if n < 2 { return n; }
            let pair = [bytes[n-2], bytes[n-1]];
            let unit = if charset == Charset::Utf16Le { u16::from_le_bytes(pair) } else { u16::from_be_bytes(pair) };
            if (0xd800..=0xdbff).contains(&unit) { n-2 } else { n }
        }
        _ => bytes.len(),
    }
}

/// Select the same encoding for document metadata and for the parser. Only
/// HTML can inherit an ASCII-compatible encoding from a same-origin parent.
pub(crate) fn document_encoding(bytes: &[u8], mime: &str, content_type: Option<&str>, parent: Option<Charset>) -> Charset {
    if makepad_web_net::MimeType::parse(mime).is_some_and(|m| m.is_json()) {
        return Charset::Utf8;
    }
    encoding(bytes, content_type, |bytes| {
        if !matches!(mime, "" | "text/html") { return None; }
        meta_prescan(bytes).or_else(|| parent.filter(|c| !matches!(c, Charset::Utf16Le | Charset::Utf16Be | Charset::Replacement)))
    }).1
}

/// The HTML tokenizer consumes the first BOM, including for streamed input.
/// For documents rendered as text, remove it before wrapping the text in HTML.
pub(crate) fn decode_document(bytes: &[u8], mime: &str, enc: Charset) -> String {
    let input = if matches!(mime, "" | "text/html") { bytes } else { bytes.strip_prefix(enc.bom()).unwrap_or(bytes) };
    decode_with(input, enc)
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
    decode(bytes, content_type, |_| fallback.and_then(from_label))
}

/// Reuse the network allocation for UTF-8 bundles. Report the actual
/// encoding so the loader only saves bytecode for the bytes it keyed.
pub(crate) fn decode_script(bytes: Vec<u8>, content_type: Option<&str>, fallback: Option<&str>) -> (String, Charset) {
    let (body, charset) = encoding(&bytes, content_type, |_| fallback.and_then(from_label));
    let source = if charset == Charset::Utf8 && body.len() == bytes.len() {
        String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
    } else {
        decode_with(body, charset)
    };
    (source, charset)
}
