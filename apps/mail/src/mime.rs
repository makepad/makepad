//! Bounded MIME decoding shared by file and future network sources.
use crate::source::{MailMessage, OutgoingMessage};
use makepad_html::{parse_html, HtmlNode};
use makepad_widgets::{id, InternLiveId, LiveId};

pub fn parse(raw: &[u8]) -> Result<MailMessage, String> {
    let (headers, _) = split(raw)?;
    let mut message = MailMessage {
        subject: decode_words(&header(&headers, "subject")),
        from: decode_words(&header(&headers, "from")),
        to: decode_words(&format!(
            "{} {}",
            header(&headers, "to"),
            header(&headers, "cc")
        ))
        .trim()
        .into(),
        message_id: header(&headers, "message-id"),
        date: parse_date(&header(&headers, "date")),
        body_fetched: true,
        ..Default::default()
    };
    let mut parts = 0;
    let mut html = String::new();
    message.body = body(
        raw,
        0,
        &mut parts,
        &mut message.attachments,
        &mut message.incomplete,
        &mut html,
    )?;
    message.presentation = if html.is_empty() {
        crate::presentation::plain(&message.body)
    } else {
        crate::presentation::sanitize(&html)
    };
    if message.subject.is_empty() {
        message.subject = "(No subject)".into();
    }
    if message.body.is_empty() {
        message.incomplete = true;
    }
    Ok(message)
}
fn split(raw: &[u8]) -> Result<(Vec<(String, String)>, &[u8]), String> {
    let at = raw
        .windows(4)
        .position(|v| v == b"\r\n\r\n")
        .map(|p| (p, 4))
        .or_else(|| raw.windows(2).position(|v| v == b"\n\n").map(|p| (p, 2)))
        .ok_or("Message headers are incomplete")?;
    if at.0 > 256 * 1024 {
        return Err("Message headers exceed decoding limit".into());
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in String::from_utf8_lossy(&raw[..at.0]).lines() {
        if line.starts_with([' ', '\t']) {
            if let Some((_, value)) = headers.last_mut() {
                value.push(' ');
                value.push_str(line.trim());
            }
        } else if let Some((key, value)) = line.split_once(':') {
            headers.push((key.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    Ok((headers, &raw[at.0 + at.1..]))
}
fn header(headers: &[(String, String)], key: &str) -> String {
    headers
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}
pub(crate) fn parameter(value: &str, name: &str) -> String {
    // Quoted strings may contain semicolons and escaped quotes.
    let mut quoted = false;
    let mut escaped = false;
    let mut pieces = Vec::new();
    let mut start = 0;
    for (i, c) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' && quoted {
            escaped = true;
            continue;
        }
        if c == '"' {
            quoted = !quoted;
        }
        if c == ';' && !quoted {
            pieces.push(&value[start..i]);
            start = i + 1;
        }
    }
    pieces.push(&value[start..]);
    let mut extended = None;
    let mut normal = String::new();
    for piece in pieces {
        let Some((key, val)) = piece.trim().split_once('=') else {
            continue;
        };
        let val = val.trim().trim_matches('"').replace("\\\"", "\"");
        if key.trim().eq_ignore_ascii_case(name) {
            normal = decode_words(&val);
        }
        if key.trim().eq_ignore_ascii_case(&format!("{name}*")) {
            let mut chunks = val.splitn(3, '\'');
            let charset = chunks.next().unwrap_or("utf-8");
            let _language = chunks.next();
            if let Some(encoded) = chunks.next() {
                extended = Some(decode_charset(&percent(encoded), charset));
            }
        }
    }
    extended.unwrap_or(normal)
}
fn percent(text: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    let input = text.as_bytes();
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%' && i + 2 < input.len() {
            if let (Some(a), Some(b)) = (hex(input[i + 1]), hex(input[i + 2])) {
                bytes.push(a * 16 + b);
                i += 3;
                continue;
            }
        }
        bytes.push(input[i]);
        i += 1;
    }
    bytes
}
fn body(
    raw: &[u8],
    depth: usize,
    parts: &mut usize,
    attachments: &mut Vec<String>,
    incomplete: &mut bool,
    html: &mut String,
) -> Result<String, String> {
    *parts += 1;
    if depth > 16 || *parts > 4096 {
        return Err("MIME nesting exceeds decoding limit".into());
    }
    let (headers, bytes) = split(raw)?;
    let content = header(&headers, "content-type");
    let kind = content
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let disposition = header(&headers, "content-disposition");
    let name = parameter(&disposition, "filename");
    let name = if name.is_empty() {
        parameter(&content, "name")
    } else {
        name
    };
    if !name.is_empty() || disposition.to_ascii_lowercase().starts_with("attachment") {
        attachments.push(if name.is_empty() {
            "Unnamed attachment".into()
        } else {
            name
        });
        return Ok(String::new());
    }
    if kind.starts_with("multipart/") {
        let boundary = parameter(&content, "boundary");
        if boundary.is_empty() {
            *incomplete = true;
            return Ok(String::new());
        }
        let (subparts, closed) = subparts(bytes, &boundary);
        let mut choices: Vec<(bool, String)> = Vec::new();
        for part in subparts {
            let plain = split(part)
                .ok()
                .map(|(h, _)| {
                    header(&h, "content-type")
                        .to_ascii_lowercase()
                        .starts_with("text/plain")
                })
                .unwrap_or(false);
            match body(part, depth + 1, parts, attachments, incomplete, html) {
                Ok(text) => choices.push((plain, text)),
                Err(_) => *incomplete = true,
            }
        }
        if !closed {
            *incomplete = true;
        }
        if kind == "multipart/alternative" {
            return Ok(choices
                .iter()
                .find(|(plain, text)| *plain && !text.trim().is_empty())
                .or_else(|| {
                    choices
                        .iter()
                        .rev()
                        .find(|(_, text)| !text.trim().is_empty())
                })
                .map(|(_, text)| text.clone())
                .unwrap_or_default());
        }
        return Ok(choices
            .into_iter()
            .map(|(_, text)| text)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"));
    }
    let bytes = transfer_decode(&headers, bytes)?;
    if kind == "message/rfc822" {
        return body(&bytes, depth + 1, parts, attachments, incomplete, html);
    }
    if !kind.is_empty() && !kind.starts_with("text/") {
        return Ok(String::new());
    }
    let text = decode_charset(&bytes, &parameter(&content, "charset"));
    let text = if kind == "text/html" {
        html.push_str(&text);
        html_text(&text)
    } else {
        text
    };
    // NUL and other controls do not belong in the index or text renderer.
    Ok(text
        .chars()
        .filter(|c| !c.is_control() || matches!(*c, '\n' | '\t'))
        .collect())
}
/// The bodies between a multipart's boundary lines, and whether the closing
/// boundary was seen.
fn subparts<'a>(bytes: &'a [u8], boundary: &str) -> (Vec<&'a [u8]>, bool) {
    let marker = format!("--{boundary}");
    let closing = format!("--{boundary}--");
    let mut start = None;
    let mut offset = 0;
    let mut closed = false;
    let mut parts = Vec::new();
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        let trimmed = line.strip_suffix(b"\n").unwrap_or(line);
        let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
        let trimmed = trimmed.trim_ascii_end();
        if trimmed == marker.as_bytes() || trimmed == closing.as_bytes() {
            if let Some(from) = start.take() {
                parts.push(&bytes[from..offset]);
            }
            if trimmed == closing.as_bytes() {
                closed = true;
                break;
            }
            start = Some(offset + line.len());
        }
        offset += line.len();
    }
    (parts, closed)
}
fn transfer_decode(headers: &[(String, String)], bytes: &[u8]) -> Result<Vec<u8>, String> {
    let encoding = header(headers, "content-transfer-encoding").to_ascii_lowercase();
    Ok(match encoding.trim() {
        "base64" => makepad_base64::base64_decode(
            &bytes
                .iter()
                .copied()
                .filter(|b| !b.is_ascii_whitespace())
                .collect::<Vec<_>>(),
        )
        .map_err(|_| "Invalid MIME base64")?,
        "quoted-printable" => quoted_printable(bytes, false),
        _ => bytes.to_vec(),
    })
}

/// One decoded attachment part.
pub struct AttachmentPart {
    pub name: String,
    pub bytes: Vec<u8>,
    /// IMAP-style part number ("2", "1.3"), which is also how Apple Mail
    /// files an attachment it stripped out of a partial message.
    pub part: String,
}

/// The `index`th attachment of the message, counted in the same order
/// `parse` lists attachment names. `Ok(None)` when there is no such part.
pub fn attachment(raw: &[u8], index: usize) -> Result<Option<AttachmentPart>, String> {
    let mut counter = 0;
    let mut parts = 0;
    find_attachment(raw, 0, &mut parts, &mut counter, index, "")
}
fn find_attachment(
    raw: &[u8],
    depth: usize,
    parts: &mut usize,
    counter: &mut usize,
    index: usize,
    part: &str,
) -> Result<Option<AttachmentPart>, String> {
    *parts += 1;
    if depth > 16 || *parts > 4096 {
        return Err("MIME nesting exceeds decoding limit".into());
    }
    let (headers, bytes) = split(raw)?;
    let content = header(&headers, "content-type");
    let kind = content
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let disposition = header(&headers, "content-disposition");
    let name = parameter(&disposition, "filename");
    let name = if name.is_empty() {
        parameter(&content, "name")
    } else {
        name
    };
    if !name.is_empty() || disposition.to_ascii_lowercase().starts_with("attachment") {
        if *counter == index {
            return Ok(Some(AttachmentPart {
                name: if name.is_empty() {
                    "Unnamed attachment".into()
                } else {
                    name
                },
                bytes: transfer_decode(&headers, bytes)?,
                part: if part.is_empty() { "1".into() } else { part.into() },
            }));
        }
        *counter += 1;
        return Ok(None);
    }
    let child = |n: usize| {
        if part.is_empty() {
            n.to_string()
        } else {
            format!("{part}.{n}")
        }
    };
    if kind.starts_with("multipart/") {
        let boundary = parameter(&content, "boundary");
        if boundary.is_empty() {
            return Ok(None);
        }
        for (n, sub) in subparts(bytes, &boundary).0.into_iter().enumerate() {
            // `parse` skips parts it cannot decode; keep the numbering aligned.
            if let Ok(Some(found)) = find_attachment(sub, depth + 1, parts, counter, index, &child(n + 1)) {
                return Ok(Some(found));
            }
        }
        return Ok(None);
    }
    if kind == "message/rfc822" {
        // An embedded message's parts are numbered under its own part.
        let bytes = transfer_decode(&headers, bytes)?;
        return find_attachment(&bytes, depth + 1, parts, counter, index, part);
    }
    Ok(None)
}
/// The readable text of an HTML document: no scripts, styles or markup.
pub fn html_text(text: &str) -> String {
    let doc = parse_html(text, &mut None, InternLiveId::No);
    let mut result = String::new();
    let mut hidden = None;
    for node in doc.nodes {
        match node {
            HtmlNode::OpenTag { lc, .. }
                if lc == id!(script) || lc == id!(style) || lc == id!(head) =>
            {
                if hidden.is_none() {
                    hidden = Some(lc);
                }
            }
            HtmlNode::CloseTag { lc, .. } if hidden == Some(lc) => hidden = None,
            _ if hidden.is_some() => {}
            HtmlNode::Text { start, end, .. } => {
                result.push_str(&doc.decoded[start..end]);
            }
            HtmlNode::OpenTag { lc, .. } | HtmlNode::CloseTag { lc, .. }
                if [
                    id!(br),
                    id!(p),
                    id!(div),
                    id!(tr),
                    id!(li),
                    id!(h1),
                    id!(h2),
                    id!(h3),
                    id!(blockquote),
                    id!(pre),
                ]
                .contains(&lc) =>
            {
                result.push('\n')
            }
            _ => {}
        }
    }
    result
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}
fn hex(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|v| v as u8)
}
fn quoted_printable(input: &[u8], word: bool) -> Vec<u8> {
    let mut result = Vec::new();
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'=' {
            if input.get(i + 1) == Some(&b'\n') {
                i += 2;
                continue;
            }
            if input.get(i + 1..i + 3) == Some(b"\r\n") {
                i += 3;
                continue;
            }
            if let (Some(a), Some(b)) = (
                input.get(i + 1).and_then(|b| hex(*b)),
                input.get(i + 2).and_then(|b| hex(*b)),
            ) {
                result.push(a * 16 + b);
                i += 3;
                continue;
            }
        }
        result.push(if word && input[i] == b'_' {
            b' '
        } else {
            input[i]
        });
        i += 1;
    }
    result
}
pub fn decode_words(text: &str) -> String {
    let mut output = String::new();
    let mut rest = text;
    let mut previous = false;
    while let Some(start) = rest.find("=?") {
        let prefix = &rest[..start];
        let encoded = &rest[start + 2..];
        let Some(end) = encoded.find("?=") else { break };
        let mut parts = encoded[..end].splitn(3, '?');
        let charset = parts.next().unwrap_or("");
        let kind = parts.next().unwrap_or("");
        let value = parts.next().unwrap_or("");
        let decoded = if kind.eq_ignore_ascii_case("b") {
            makepad_base64::base64_decode(value.as_bytes()).ok()
        } else if kind.eq_ignore_ascii_case("q") {
            Some(quoted_printable(value.as_bytes(), true))
        } else {
            None
        };
        let Some(bytes) = decoded else {
            output.push_str(&rest[..start + 2]);
            rest = encoded;
            previous = false;
            continue;
        };
        if !(previous && prefix.trim().is_empty()) {
            output.push_str(prefix);
        }
        output.push_str(&decode_charset(&bytes, charset));
        rest = &encoded[end + 2..];
        previous = true;
    }
    output.push_str(rest);
    output
}
pub(crate) fn decode_charset(bytes: &[u8], charset: &str) -> String {
    let charset = charset.trim().to_ascii_lowercase();
    if charset.is_empty() || matches!(charset.as_str(), "utf-8" | "utf8" | "us-ascii") {
        if let Ok(s) = std::str::from_utf8(bytes) {
            return s.to_string();
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(value) = apple_charset(bytes, &charset) {
        return value;
    }
    if matches!(
        charset.as_str(),
        "iso-8859-1" | "latin1" | "windows-1252" | "cp1252" | ""
    ) {
        const WINDOWS: [char; 32] = [
            '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž',
            '\u{8f}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ',
            '\u{9d}', 'ž', 'Ÿ',
        ];
        return bytes
            .iter()
            .map(|b| {
                if (128..160).contains(b) {
                    WINDOWS[(b - 128) as usize]
                } else {
                    char::from(*b)
                }
            })
            .collect();
    }
    String::from_utf8_lossy(bytes).into_owned()
}
#[cfg(target_os = "macos")]
fn apple_charset(bytes: &[u8], name: &str) -> Option<String> {
    use std::ffi::{c_void, CString};
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(a: *const c_void, s: *const i8, e: u32) -> *const c_void;
        fn CFStringConvertIANACharSetNameToEncoding(s: *const c_void) -> u32;
        fn CFStringCreateWithBytes(
            a: *const c_void,
            b: *const u8,
            n: isize,
            e: u32,
            x: bool,
        ) -> *const c_void;
        fn CFStringGetLength(s: *const c_void) -> isize;
        fn CFStringGetMaximumSizeForEncoding(n: isize, e: u32) -> isize;
        fn CFStringGetCString(s: *const c_void, b: *mut i8, n: isize, e: u32) -> bool;
        fn CFRelease(s: *const c_void);
    }
    const UTF8: u32 = 0x08000100;
    let name = CString::new(name).ok()?;
    unsafe {
        let cs = CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), UTF8);
        if cs.is_null() {
            return None;
        }
        let encoding = CFStringConvertIANACharSetNameToEncoding(cs);
        CFRelease(cs);
        if encoding == u32::MAX {
            return None;
        }
        let value = CFStringCreateWithBytes(
            std::ptr::null(),
            bytes.as_ptr(),
            bytes.len() as isize,
            encoding,
            false,
        );
        if value.is_null() {
            return None;
        }
        let len = CFStringGetMaximumSizeForEncoding(CFStringGetLength(value), UTF8);
        if !(0..=256 * 1024 * 1024).contains(&len) {
            CFRelease(value);
            return None;
        }
        let mut buffer = vec![0u8; len as usize + 1];
        let ok = CFStringGetCString(
            value,
            buffer.as_mut_ptr().cast(),
            buffer.len() as isize,
            UTF8,
        );
        CFRelease(value);
        if !ok {
            return None;
        }
        buffer.truncate(buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len()));
        String::from_utf8(buffer).ok()
    }
}
/// An RFC 5322 (or HTTP) date as Unix seconds; 0 when it cannot be read.
pub fn parse_date(text: &str) -> i64 {
    let text = text.split_once(',').map_or(text, |(_, rest)| rest);
    let parts: Vec<_> = text.split_whitespace().collect();
    if parts.len() < 4 {
        return 0;
    }
    let Some(day) = parts[0].parse::<u32>().ok() else {
        return 0;
    };
    let months = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let Some(month) = months.iter().position(|m| parts[1].eq_ignore_ascii_case(m)) else {
        return 0;
    };
    let Some(mut year) = parts[2].parse::<i32>().ok() else {
        return 0;
    };
    if year < 50 {
        year += 2000;
    } else if year < 100 {
        year += 1900;
    }
    if !(1600..=9999).contains(&year)
        || day == 0
        || day > makepad_civil_time::days_in_month(year, month as u32 + 1)
    {
        return 0;
    }
    let time: Vec<u32> = parts[3].split(':').filter_map(|s| s.parse().ok()).collect();
    if time.len() < 2 || time[0] > 23 || time[1] > 59 {
        return 0;
    }
    let zone = parts.get(4).copied().unwrap_or("+0000");
    let offset = match zone.to_ascii_uppercase().as_str() {
        "EST" => -5 * 3600,
        "EDT" => -4 * 3600,
        "CST" => -6 * 3600,
        "CDT" => -5 * 3600,
        "MST" => -7 * 3600,
        "MDT" => -6 * 3600,
        "PST" => -8 * 3600,
        "PDT" => -7 * 3600,
        _ if zone.len() == 5 && zone.as_bytes()[1..].iter().all(u8::is_ascii_digit) => {
            let hh = zone[1..3].parse::<i64>().unwrap_or(0);
            let mm = zone[3..5].parse::<i64>().unwrap_or(0);
            (hh * 3600 + mm * 60) * if zone.starts_with('-') { -1 } else { 1 }
        }
        _ => 0,
    };
    makepad_civil_time::from_ymd(year, month as u32 + 1, day) as i64 * 86400
        + time[0] as i64 * 3600
        + time[1] as i64 * 60
        + time.get(2).copied().unwrap_or(0) as i64
        - offset
}

/// The largest plain-text body `build_rfc5322_message` accepts.
pub const MAX_OUTGOING_BODY: usize = 10 * 1024 * 1024;

fn header_safe(name: &str, value: &str) -> Result<(), String> {
    if value.chars().any(|c| c.is_control()) {
        return Err(format!("{name} cannot contain line breaks or control characters"));
    }
    Ok(())
}

/// RFC 2047 "B" encoded words for `text`, each at most 64 characters.
fn encoded_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut chunk = String::new();
    for c in text.chars() {
        // 39 bytes are 52 base64 characters: 64 with the word's frame, so
        // a word fits a 78-character line after any header name used here.
        if chunk.len() + c.len_utf8() > 39 {
            words.push(std::mem::take(&mut chunk));
        }
        chunk.push(c);
    }
    if !chunk.is_empty() {
        words.push(chunk);
    }
    words
        .iter()
        .map(|chunk| {
            let encoded = makepad_base64::base64_encode(chunk.as_bytes(), &makepad_base64::BASE64_STANDARD);
            format!("=?UTF-8?B?{}?=", String::from_utf8_lossy(&encoded))
        })
        .collect()
}

/// `Name: value` folded at white space so that no line passes 78 characters
/// where a break is possible.
fn push_header(out: &mut String, name: &str, pieces: &[String]) {
    let mut line = format!("{name}:");
    for piece in pieces {
        if line.len() + 1 + piece.len() > 78 && line.len() > name.len() + 1 {
            out.push_str(&line);
            out.push_str("\r\n");
            line = String::new();
        }
        line.push(' ');
        line.push_str(piece);
    }
    out.push_str(&line);
    out.push_str("\r\n");
}

fn text_header(out: &mut String, name: &str, value: &str) {
    let pieces: Vec<String> = if value.is_ascii() {
        value.split(' ').filter(|piece| !piece.is_empty()).map(str::to_owned).collect()
    } else {
        encoded_words(value)
    };
    push_header(out, name, &pieces);
}

/// An address list. Every piece has to be an address, so nothing typed into
/// a field becomes a header of its own or a recipient nobody wrote. A name
/// with a character RFC 5322 reserves travels as a quoted string, a name
/// outside ASCII as encoded words.
fn address_header(out: &mut String, name: &str, addresses: &[crate::contacts::WrittenAddress]) {
    let mut pieces = Vec::new();
    for (i, address) in addresses.iter().enumerate() {
        let comma = if i + 1 < addresses.len() { "," } else { "" };
        let display = address.display.as_str();
        if display.is_empty() {
            pieces.push(format!("{}{comma}", address.spec));
            continue;
        }
        if !display.is_ascii() {
            pieces.extend(encoded_words(display));
        } else if crate::contacts::needs_quoting(display) {
            // A quoted string may be folded at its spaces.
            let quoted = format!("\"{}\"", display.replace('\\', "\\\\").replace('"', "\\\""));
            pieces.extend(quoted.split(' ').map(str::to_owned));
        } else {
            pieces.extend(display.split(' ').map(str::to_owned));
        }
        pieces.push(format!("<{}>{comma}", address.spec));
    }
    push_header(out, name, &pieces);
}

fn rfc2822_utc(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (year, month, day) = makepad_civil_time::to_ymd(days as i32);
    const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} +0000",
        DAYS[makepad_civil_time::weekday(days as i32) as usize % 7],
        day,
        MONTHS[(month as usize).clamp(1, 12) - 1],
        year,
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// The message as RFC 5322 text for the provider's send call: UTF-8 plain
/// text in base64, with reply threading. Header values that could start a
/// new header line are refused.
pub fn build_rfc5322_message(draft: &OutgoingMessage) -> Result<Vec<u8>, String> {
    let (reply, references) = (draft.in_reply_to.as_deref().unwrap_or(""), draft.references.as_deref().unwrap_or(""));
    for (name, value) in [
        ("From", draft.from.as_str()),
        ("To", draft.to.as_str()),
        ("Cc", draft.cc.as_str()),
        ("Subject", draft.subject.as_str()),
        ("In-Reply-To", reply),
        ("References", references),
    ] {
        header_safe(name, value)?;
    }
    if !reply.is_ascii() || !references.is_ascii() {
        return Err("The reply's message ids are not valid".into());
    }
    let to = crate::contacts::written_recipients("To", &draft.to, true)?;
    let cc = crate::contacts::written_recipients("Cc", &draft.cc, false)?;
    let from = crate::contacts::written_recipients("From", &draft.from, false)?;
    let [sender] = from.as_slice() else {
        return Err("The sender's address is unknown".into());
    };
    if draft.body_plain.len() > MAX_OUTGOING_BODY {
        return Err("The message text is larger than 10 MB".into());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0);
    let mut nonce = [0u8; 16];
    makepad_network::os_random(&mut nonce).map_err(|_| "The system gave no random numbers".to_string())?;
    let nonce: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    // A checked address: its domain is letters, digits, dots and hyphens.
    let domain = sender.spec.rsplit_once('@').map(|(_, domain)| domain.to_ascii_lowercase()).unwrap_or_default();
    let mut out = String::new();
    address_header(&mut out, "From", &from);
    address_header(&mut out, "To", &to);
    if !cc.is_empty() {
        address_header(&mut out, "Cc", &cc);
    }
    text_header(&mut out, "Subject", &draft.subject);
    out.push_str(&format!("Date: {}\r\n", rfc2822_utc(now)));
    out.push_str(&format!("Message-ID: <{nonce}@{domain}>\r\n"));
    if !reply.trim().is_empty() {
        text_header(&mut out, "In-Reply-To", reply.trim());
    }
    if !references.trim().is_empty() {
        text_header(&mut out, "References", references.trim());
    }
    out.push_str("MIME-Version: 1.0\r\nContent-Type: text/plain; charset=\"utf-8\"\r\nContent-Transfer-Encoding: base64\r\n\r\n");
    // Text travels with CRLF line ends.
    let text = draft.body_plain.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n");
    let encoded = makepad_base64::base64_encode(text.as_bytes(), &makepad_base64::BASE64_STANDARD);
    let mut out = out.into_bytes();
    for line in encoded.chunks(76) {
        out.extend_from_slice(line);
        out.extend_from_slice(b"\r\n");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply() -> OutgoingMessage {
        OutgoingMessage {
            from: "user@gmail.com".into(),
            to: "Zoë Example <zoe@example.test>, bob@example.test".into(),
            cc: "carol@example.test".into(),
            subject: "Re: Café".into(),
            body_plain: "Dag Zoë,\n\nTot morgen.\n".into(),
            thread_id: Some("thread-1".into()),
            in_reply_to: Some("<orig-1@example.test>".into()),
            references: Some("<root@example.test> <orig-1@example.test>".into()),
        }
    }

    #[test]
    fn build_rfc5322_encodes_utf8_threading_and_rejects_header_injection() {
        let raw = build_rfc5322_message(&reply()).unwrap();
        let text = String::from_utf8(raw.clone()).unwrap();
        assert!(text.is_ascii(), "only ASCII travels in the headers and the base64 body");
        assert!(text.contains("Subject: =?UTF-8?B?"), "{text}");
        assert!(text.contains("\r\nIn-Reply-To: <orig-1@example.test>\r\n"), "{text}");
        assert!(text.contains("\r\nReferences: <root@example.test> <orig-1@example.test>\r\n"), "{text}");
        assert!(text.contains("\r\nMIME-Version: 1.0\r\n") && text.contains("Content-Transfer-Encoding: base64\r\n\r\n"));
        assert!(!text.contains("thread-1"), "the thread id is the provider's, not a header");
        assert!(text.lines().all(|line| line.len() <= 78), "lines are folded");
        assert!(!text.replace("\r\n", "").contains('\n') && !text.replace("\r\n", "").contains('\r'), "CRLF only");
        let parsed = parse(&raw).unwrap();
        assert_eq!(parsed.subject, "Re: Café");
        assert_eq!(parsed.from, "user@gmail.com");
        assert_eq!(parsed.to, "Zoë Example <zoe@example.test>, bob@example.test carol@example.test");
        assert_eq!(parsed.body, "Dag Zoë,\n\nTot morgen.\n", "the reader drops the carriage returns");
        assert!(parsed.message_id.starts_with('<') && parsed.message_id.ends_with("@gmail.com>"), "{}", parsed.message_id);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        assert!((parsed.date - now).abs() < 120, "the Date header is now, in UTC: {}", parsed.date);

        // A long subject outside ASCII folds into several encoded words and reads back whole.
        let long = "Überraschung für die ganze Mannschaft – bitte bis Freitag antworten, danke schön";
        let parsed = parse(&build_rfc5322_message(&OutgoingMessage { subject: long.into(), ..reply() }).unwrap()).unwrap();
        assert_eq!(parsed.subject, long);

        for (field, draft) in [
            ("subject", OutgoingMessage { subject: "ok\r\nBcc: evil@x.test".into(), ..reply() }),
            ("to", OutgoingMessage { to: "a@x.test\nBcc: evil@x.test".into(), ..reply() }),
            ("cc", OutgoingMessage { cc: "a@x.test\rBcc: evil@x.test".into(), ..reply() }),
            ("from", OutgoingMessage { from: "a@x.test\r\nX: y".into(), ..reply() }),
            ("in_reply_to", OutgoingMessage { in_reply_to: Some("<a@x.test>\r\nBcc: evil@x.test".into()), ..reply() }),
            ("references", OutgoingMessage { references: Some("<a@x.test>\nBcc: evil@x.test".into()), ..reply() }),
        ] {
            assert!(build_rfc5322_message(&draft).is_err(), "a line break in {field} is refused");
        }
        assert!(build_rfc5322_message(&OutgoingMessage { to: "  ".into(), ..reply() }).is_err(), "no recipient");
        assert_eq!(rfc2822_utc(784111777), "Sun, 06 Nov 1994 08:49:37 +0000");
    }

    #[test]
    fn html_text_breaks_lines_at_block_tags_and_drops_scripts() {
        let text = html_text("<head><title>t</title></head><h3>Order</h3><blockquote>quoted</blockquote><pre>code</pre><script>x()</script><p>end</p>");
        let lines: Vec<&str> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
        assert_eq!(lines, ["Order", "quoted", "code", "end"], "{text:?}");
    }

    #[test]
    fn build_rfc5322_quoted_commas_utf8_names_and_injection_defense() {
        let draft = OutgoingMessage {
            from: "Me Myself <User@Gmail.com>".into(),
            to: "\"Doe, Jane\" <jane@example.test>; Zoë Example <zoe@example.test>, bob@example.test sam@example.test".into(),
            cc: "\"Quote \\\"Q\\\" Back\\\\slash\" <q@example.test>, Ann Lee <ann@example.test>, ANN@example.test".into(),
            ..reply()
        };
        let text = String::from_utf8(build_rfc5322_message(&draft).unwrap()).unwrap();
        assert!(text.is_ascii() && text.lines().all(|line| line.len() <= 78), "ASCII, folded: {text}");
        let unfolded = text.replace("\r\n ", " ");
        let header = |name: &str| unfolded.lines().find_map(|line| line.strip_prefix(name)).unwrap_or_else(|| panic!("no {name} in {text}")).to_owned();
        assert_eq!(header("From: "), "Me Myself <User@Gmail.com>");
        let to = header("To: ");
        assert!(to.starts_with("\"Doe, Jane\" <jane@example.test>, =?UTF-8?B?") && to.ends_with("?= <zoe@example.test>, bob@example.test, sam@example.test"), "{to}");
        assert_eq!(header("Cc: "), "\"Quote \\\"Q\\\" Back\\\\slash\" <q@example.test>, Ann Lee <ann@example.test>", "escaped, and each address once");
        assert!(header("Message-ID: ").ends_with("@gmail.com>"), "{text}");
        // What was written is what a reader gets back: the comma stays inside its name.
        let read = |value: &str| -> Vec<(String, String)> {
            crate::contacts::parse_address_list(&decode_words(value)).into_iter().map(|a| (a.display_name, a.email)).collect()
        };
        let pair = |name: &str, email: &str| (name.to_owned(), email.to_owned());
        assert_eq!(read(&to), [pair("Doe, Jane", "jane@example.test"), pair("Zoë Example", "zoe@example.test"), pair("", "bob@example.test"), pair("", "sam@example.test")]);
        assert_eq!(read(&header("Cc: ")), [pair("Quote \"Q\" Back\\slash", "q@example.test"), pair("Ann Lee", "ann@example.test")]);
        // A long quoted name folds at its spaces and reads back whole.
        let long = OutgoingMessage { to: "\"Dr. Bartholomew Featherstonehaugh, Head of the Department of Antiquities (Retired)\" <b@example.test>".into(), cc: String::new(), ..reply() };
        let text = String::from_utf8(build_rfc5322_message(&long).unwrap()).unwrap();
        assert!(text.lines().all(|line| line.len() <= 78) && !text.contains("\r\nCc:"), "{text}");
        assert_eq!(read(text.replace("\r\n ", " ").lines().find_map(|line| line.strip_prefix("To: ")).unwrap()), [pair("Dr. Bartholomew Featherstonehaugh, Head of the Department of Antiquities (Retired)", "b@example.test")]);

        // Nothing that is not an address goes out, in any address header.
        for (why, bad) in [
            ("a name without an address", OutgoingMessage { to: "Jane Doe".into(), ..reply() }),
            ("words beside an address", OutgoingMessage { to: "bob@example.test, call me".into(), ..reply() }),
            ("an address outside ASCII", OutgoingMessage { to: "zoë@example.test".into(), ..reply() }),
            ("a domain of one label", OutgoingMessage { cc: "root@localhost".into(), ..reply() }),
            ("a second header in a name", OutgoingMessage { to: "\"x\r\nBcc: evil@x.test\" <a@x.test>".into(), ..reply() }),
            ("a header in an address", OutgoingMessage { cc: "<a@x.test\nBcc: evil@x.test>".into(), ..reply() }),
            ("an address list in a bracket", OutgoingMessage { to: "<a@x.test, b@x.test>".into(), ..reply() }),
            ("two senders", OutgoingMessage { from: "a@x.test, b@x.test".into(), ..reply() }),
            ("no sender", OutgoingMessage { from: " ".into(), ..reply() }),
            ("a sender that is no address", OutgoingMessage { from: "me".into(), ..reply() }),
            ("a message id outside ASCII", OutgoingMessage { in_reply_to: Some("<é@x.test>".into()), ..reply() }),
        ] {
            let result = build_rfc5322_message(&bad);
            assert!(result.is_err(), "{why} is refused: {:?}", result.map(|raw| String::from_utf8_lossy(&raw).into_owned()));
        }
        assert_eq!(build_rfc5322_message(&OutgoingMessage { to: " , ; ".into(), ..reply() }).unwrap_err(), "Add at least one recipient");
        let error = build_rfc5322_message(&OutgoingMessage { to: "bob@example.test, call me".into(), ..reply() }).unwrap_err();
        assert!(error.contains("To") && error.contains("call me"), "the error names the piece: {error}");
    }
}
