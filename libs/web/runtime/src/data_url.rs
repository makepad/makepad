//! `data:` URLs (WHATWG Fetch §4.2 "data: URL processor") with WHATWG MIME Sniffing §4.4
//! MIME type parsing and serialization, and the percent and forgiving-base64 decoders
//! they use. Pure functions, no I/O: the fetch workers call them for `data:` requests.
#![forbid(unsafe_code)]

/// WHATWG Fetch §6 `data:` URL processor with WHATWG MIME Sniffing §4.4 MIME parsing/serialization.
pub(crate) fn parse_data_url_whatwg(raw_url: &str, max_bytes: usize) -> Result<(Vec<u8>, String), String> {
    let without_frag = raw_url.split('#').next().unwrap_or(raw_url);
    let rest = without_frag.strip_prefix("data:").ok_or_else(|| "invalid data URL".to_owned())?;
    let (meta, body_str) = rest.split_once(',').ok_or_else(|| "data URL missing comma".to_owned())?;
    let is_ascii_ws = |c: char| matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ');
    let mut mime_str = meta.trim_matches(is_ascii_ws).to_owned();
    let mut is_base64 = false;
    if mime_str.len() >= 6 && mime_str[mime_str.len() - 6..].eq_ignore_ascii_case("base64") {
        let prefix = mime_str[..mime_str.len() - 6].trim_end_matches(is_ascii_ws);
        if let Some(before_semi) = prefix.strip_suffix(';') {
            mime_str = before_semi.to_owned();
            is_base64 = true;
        }
    }
    if mime_str.starts_with(';') {
        mime_str.insert_str(0, "text/plain");
    }
    let mime = parse_and_serialize_mime(&mime_str).unwrap_or_else(|| "text/plain;charset=US-ASCII".into());
    let decoded_pct = percent_decode_bytes(body_str);
    let bytes = if is_base64 {
        forgiving_base64_decode(&decoded_pct)?
    } else {
        decoded_pct
    };
    if bytes.len() > max_bytes {
        return Err("data URL exceeds max body bytes".into());
    }
    Ok((bytes, mime))
}

fn is_http_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

fn is_http_ws(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | b'\r' | b' ')
}

fn is_http_qstr_byte(b: u8) -> bool {
    b == b'\t' || (0x20..=0x7E).contains(&b) || b >= 0x80
}

fn parse_and_serialize_mime(input: &str) -> Option<String> {
    let trimmed = input.trim_matches(|c: char| matches!(c, '\t' | '\n' | '\r' | ' '));
    let (ty, rest) = trimmed.split_once('/')?;
    if ty.is_empty() || !ty.bytes().all(is_http_token_byte) { return None; }
    let (sub_raw, params_raw) = rest.split_once(';').map_or((rest, ""), |(s, p)| (s, p));
    let sub = sub_raw.trim_end_matches(|c: char| matches!(c, '\t' | '\n' | '\r' | ' '));
    if sub.is_empty() || !sub.bytes().all(is_http_token_byte) { return None; }
    let mut out = format!("{}/{}", ty.to_ascii_lowercase(), sub.to_ascii_lowercase());
    let mut seen: Vec<String> = Vec::new();
    let bytes = params_raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && is_http_ws(bytes[i]) { i += 1; }
        let name_start = i;
        while i < bytes.len() && bytes[i] != b';' && bytes[i] != b'=' { i += 1; }
        let name = std::str::from_utf8(&bytes[name_start..i]).ok()?.to_ascii_lowercase();
        if i >= bytes.len() { break; }
        if bytes[i] == b';' { i += 1; continue; }
        i += 1; // skip '='
        let (val, was_quoted) = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let mut v = String::new();
            while i < bytes.len() {
                if bytes[i] == b'"' { i += 1; break; }
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    v.push(bytes[i + 1] as char);
                    i += 2;
                } else {
                    v.push(bytes[i] as char);
                    i += 1;
                }
            }
            while i < bytes.len() && bytes[i] != b';' { i += 1; }
            if i < bytes.len() && bytes[i] == b';' { i += 1; }
            (v, true)
        } else {
            let val_start = i;
            while i < bytes.len() && bytes[i] != b';' { i += 1; }
            let raw_v = std::str::from_utf8(&bytes[val_start..i]).ok()?
                .trim_end_matches(|c: char| matches!(c, '\t' | '\n' | '\r' | ' '));
            if i < bytes.len() && bytes[i] == b';' { i += 1; }
            (raw_v.to_owned(), false)
        };
        if name.is_empty() || !name.bytes().all(is_http_token_byte) { continue; }
        if (!was_quoted && val.is_empty()) || !val.bytes().all(is_http_qstr_byte) { continue; }
        if seen.contains(&name) { continue; }
        seen.push(name.clone());
        out.push(';');
        out.push_str(&name);
        out.push('=');
        if !val.is_empty() && val.bytes().all(is_http_token_byte) {
            out.push_str(&val);
        } else {
            out.push('"');
            for ch in val.chars() {
                if ch == '"' || ch == '\\' { out.push('\\'); }
                out.push(ch);
            }
            out.push('"');
        }
    }
    Some(out)
}

/// `%XX` escapes undone byte by byte; a `%` without two hex digits stays as it is.
pub(crate) fn percent_decode_bytes(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    let hex = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

fn forgiving_base64_decode(input: &[u8]) -> Result<Vec<u8>, String> {
    let mut clean: Vec<u8> = input.iter().copied()
        .filter(|b| !matches!(b, b'\t' | b'\n' | b'\x0C' | b'\r' | b' '))
        .collect();
    if clean.len() % 4 == 0 {
        if clean.ends_with(b"==") { clean.truncate(clean.len() - 2); }
        else if clean.ends_with(b"=") { clean.pop(); }
    }
    if clean.len() % 4 == 1 {
        return Err("invalid base64 length".into());
    }
    let mut out = Vec::with_capacity((clean.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in clean {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err("invalid base64 character".into()),
        };
        buf = (buf << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Ok(out)
}
