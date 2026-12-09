//! WHATWG Fetch §2.1 & RFC 7578 `multipart/form-data` and
//! `application/x-www-form-urlencoded` body parsing and serialization.

use crate::mime::MimeType;
use crate::url::UrlSearchParams;

/// One entry of a `FormData` payload (either a string field or a file part).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormDataEntry {
    pub name: String,
    pub value: FormDataValue,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormDataValue {
    Text(String),
    File {
        filename: String,
        content_type: String,
        bytes: Vec<u8>,
    },
}

/// Extracts the `boundary` parameter from a `multipart/form-data` `Content-Type`
/// header using WHATWG MIME Sniffing §4.4 (correctly skipping empty parameters
/// such as `multipart/form-data;boundary=;boundary=b`).
pub fn extract_multipart_boundary(content_type: &str) -> Option<String> {
    let mime = MimeType::parse(content_type)?;
    if mime.essence() != "multipart/form-data" {
        return None;
    }
    let boundary = mime.parameter("boundary")?;
    if boundary.is_empty() {
        None
    } else {
        Some(boundary.to_owned())
    }
}

/// Parses a `FormData` body according to its `Content-Type` header
/// (`multipart/form-data` or `application/x-www-form-urlencoded`).
pub fn parse_form_data(content_type: &str, body: &[u8]) -> Result<Vec<FormDataEntry>, &'static str> {
    let mime = MimeType::parse(content_type).ok_or("Invalid Content-Type")?;
    match mime.essence().as_str() {
        "application/x-www-form-urlencoded" => {
            let params = UrlSearchParams::parse_urlencoded_bytes(body);
            Ok(params
                .0
                .into_iter()
                .map(|(name, v)| FormDataEntry { name, value: FormDataValue::Text(v) })
                .collect())
        }
        "multipart/form-data" => {
            let boundary = mime
                .parameter("boundary")
                .filter(|b| !b.is_empty())
                .ok_or("Missing multipart boundary")?;
            parse_multipart(boundary, body)
        }
        _ => Err("Unsupported FormData Content-Type"),
    }
}

/// Serializes `entries` as `multipart/form-data` with the supplied `boundary`.
/// Note: per WHATWG Fetch, an empty entry list still emits the closing
/// `--{boundary}--\r\n` delimiter (wait: empty FormData produces `--boundary--\r\n`).
pub fn serialize_multipart(entries: &[FormDataEntry], boundary: &str) -> Vec<u8> {
    fn escape_param(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for ch in s.chars() {
            match ch {
                '\r' => out.push_str("%0D"),
                '\n' => out.push_str("%0A"),
                '"' => out.push_str("%22"),
                c => out.push(c),
            }
        }
        out
    }
    fn normalize_crlf(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    out.push_str("\r\n");
                }
                '\n' => out.push_str("\r\n"),
                other => out.push(other),
            }
        }
        out
    }
    let mut out = Vec::new();
    for entry in entries {
        out.extend_from_slice(b"--");
        out.extend_from_slice(boundary.as_bytes());
        out.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"");
        out.extend_from_slice(escape_param(&normalize_crlf(&entry.name)).as_bytes());
        match &entry.value {
            FormDataValue::Text(v) => {
                out.extend_from_slice(b"\"\r\n\r\n");
                out.extend_from_slice(normalize_crlf(v).as_bytes());
                out.extend_from_slice(b"\r\n");
            }
            FormDataValue::File { filename, content_type, bytes } => {
                out.extend_from_slice(b"\"; filename=\"");
                out.extend_from_slice(escape_param(filename).as_bytes());
                out.extend_from_slice(b"\"\r\nContent-Type: ");
                out.extend_from_slice(
                    if content_type.is_empty() {
                        b"application/octet-stream"
                    } else {
                        content_type.as_bytes()
                    },
                );
                out.extend_from_slice(b"\r\n\r\n");
                out.extend_from_slice(bytes);
                out.extend_from_slice(b"\r\n");
            }
        }
    }
    out.extend_from_slice(b"--");
    out.extend_from_slice(boundary.as_bytes());
    out.extend_from_slice(b"--\r\n");
    out
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_disposition_param(header: &str, target: &str) -> Option<String> {
    let mut rest = header;
    while let Some((_, after)) = rest.split_once(';') {
        let trimmed = after.trim_start_matches([' ', '\t']);
        let eq = trimmed.find('=');
        let semi = trimmed.find(';');
        if semi.is_some_and(|s| eq.is_none_or(|e| s < e)) {
            rest = &trimmed[semi.unwrap()..];
            continue;
        }
        let Some(eq) = eq else {
            break;
        };
        let (k, val_and_more) = (&trimmed[..eq], &trimmed[eq + 1..]);
        let key = k.trim_matches([' ', '\t']);
        let v = val_and_more.trim_start_matches([' ', '\t']);
        let (parsed, next_rest) = if let Some(after_quote) = v.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = after_quote.char_indices();
            let mut end = after_quote.len();
            while let Some((i, ch)) = chars.next() {
                if ch == '\\' {
                    if let Some((_, esc)) = chars.next() {
                        out.push(esc);
                    }
                } else if ch == '"' {
                    end = i + 1;
                    break;
                } else {
                    out.push(ch);
                }
            }
            (out, &after_quote[end..])
        } else {
            let end = v.find(';').unwrap_or(v.len());
            (v[..end].trim_end_matches([' ', '\t']).to_owned(), &v[end..])
        };
        if key.eq_ignore_ascii_case(target) {
            return Some(parsed);
        }
        rest = next_rest;
    }
    None
}

fn skip_lwsp(bytes: &[u8]) -> &[u8] {
    let n = bytes
        .iter()
        .take_while(|&&b| matches!(b, b' ' | b'\t'))
        .count();
    &bytes[n..]
}

fn boundary_suffix_valid(after_delim: &[u8]) -> bool {
    if let Some(rest) = after_delim.strip_prefix(b"--") {
        let rest = skip_lwsp(rest);
        rest.is_empty() || rest.starts_with(b"\r\n") || rest.starts_with(b"\n")
    } else {
        let rest = skip_lwsp(after_delim);
        rest.starts_with(b"\r\n") || rest.starts_with(b"\n")
    }
}

fn find_opening_boundary(body: &[u8], delim: &[u8]) -> Option<usize> {
    if body.starts_with(delim) && boundary_suffix_valid(&body[delim.len()..]) {
        return Some(0);
    }
    let mut i = 0;
    while i < body.len() {
        if body[i] == b'\n' {
            let candidate = i + 1;
            if body[candidate..].starts_with(delim)
                && boundary_suffix_valid(&body[candidate + delim.len()..])
            {
                return Some(candidate);
            }
        }
        i += 1;
    }
    None
}

fn find_next_boundary(haystack: &[u8], delim: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i < haystack.len() {
        let (eol_len, after_eol) = if haystack[i..].starts_with(b"\r\n") {
            (2, i + 2)
        } else if haystack[i] == b'\n' {
            (1, i + 1)
        } else {
            i += 1;
            continue;
        };
        if haystack[after_eol..].starts_with(delim)
            && boundary_suffix_valid(&haystack[after_eol + delim.len()..])
        {
            return Some((i, eol_len + delim.len()));
        }
        i += 1;
    }
    None
}

fn parse_multipart(boundary: &str, body: &[u8]) -> Result<Vec<FormDataEntry>, &'static str> {
    if boundary.is_empty() || boundary.contains(['\r', '\n']) {
        return Err("Invalid multipart boundary");
    }
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let start =
        find_opening_boundary(body, delim_bytes).ok_or("Missing opening multipart boundary")?;
    let mut pos = start + delim_bytes.len();
    let mut entries = Vec::new();
    loop {
        if body[pos..].starts_with(b"--") {
            return Ok(entries);
        }
        while pos < body.len() && matches!(body[pos], b' ' | b'\t') {
            pos += 1;
        }
        if body[pos..].starts_with(b"\r\n") {
            pos += 2;
        } else if body[pos..].starts_with(b"\n") {
            pos += 1;
        } else {
            return Err("Invalid multipart boundary line ending");
        }
        let (part_end, consumed) = find_next_boundary(&body[pos..], delim_bytes)
            .ok_or("Unterminated multipart section")?;
        let part = &body[pos..pos + part_end];
        pos += part_end + consumed;

        let (head_bytes, payload) = if let Some(sep) = find_bytes(part, b"\r\n\r\n") {
            (&part[..sep], &part[sep + 4..])
        } else if let Some(sep) = find_bytes(part, b"\n\n") {
            (&part[..sep], &part[sep + 2..])
        } else {
            return Err("Missing multipart part header terminator");
        };
        let head = std::str::from_utf8(head_bytes).map_err(|_| "Invalid multipart header UTF-8")?;
        let mut disposition = None;
        let mut content_type = None;
        for line in head.split('\n').map(|l| l.trim_end_matches('\r')) {
            if let Some((k, v)) = line.split_once(':') {
                let k = k.trim_matches([' ', '\t']);
                let v = v.trim_matches([' ', '\t']);
                if k.eq_ignore_ascii_case("content-disposition") {
                    disposition = Some(v);
                } else if k.eq_ignore_ascii_case("content-type") {
                    content_type = Some(v.to_owned());
                }
            }
        }
        let disp = disposition.ok_or("Missing Content-Disposition in multipart part")?;
        let disp_type = disp
            .split(';')
            .next()
            .unwrap_or("")
            .trim_matches([' ', '\t']);
        if !disp_type.eq_ignore_ascii_case("form-data") {
            return Err("Invalid Content-Disposition type in multipart part");
        }
        let name = parse_disposition_param(disp, "name")
            .ok_or("Missing name parameter in Content-Disposition")?;
        let value = match parse_disposition_param(disp, "filename") {
            Some(filename) => FormDataValue::File {
                filename,
                content_type: content_type.unwrap_or_else(|| "text/plain".into()),
                bytes: payload.to_vec(),
            },
            None => FormDataValue::Text(String::from_utf8_lossy(payload).into_owned()),
        };
        entries.push(FormDataEntry { name, value });
    }
}
