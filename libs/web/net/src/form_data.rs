//! WHATWG Fetch §2.1 & RFC 7578 `multipart/form-data` and
//! `application/x-www-form-urlencoded` body parsing and serialization.

use crate::mime::{MimeType, ParameterSyntax};
use crate::url::UrlSearchParams;
use std::borrow::Cow;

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
                .map(|(name, v)| FormDataEntry { name: name.into(), value: FormDataValue::Text(v.into()) })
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

/// Normalize line endings for HTML form names, filenames used as values, and text fields.
pub fn normalize_crlf(s: &str) -> Cow<'_, str> {
    if !s.contains(['\r', '\n']) { return Cow::Borrowed(s); }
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
    Cow::Owned(out)
}

/// A multipart body built directly from borrowed fields and file contents.
pub struct Multipart<'a> {
    boundary: &'a str,
    body: Vec<u8>,
}

impl<'a> Multipart<'a> {
    pub fn new(boundary: &'a str) -> Self {
        Self { boundary, body: Vec::new() }
    }

    fn parameter(&mut self, value: &str) {
        self.body.push(b'"');
        for byte in value.bytes() {
            match byte {
                b'\r' => self.body.extend_from_slice(b"%0D"),
                b'\n' => self.body.extend_from_slice(b"%0A"),
                b'"' => self.body.extend_from_slice(b"%22"),
                _ => self.body.push(byte),
            }
        }
        self.body.push(b'"');
    }

    fn start(&mut self, name: &str) {
        self.body.extend_from_slice(b"--");
        self.body.extend_from_slice(self.boundary.as_bytes());
        self.body.extend_from_slice(b"\r\nContent-Disposition: form-data; name=");
        self.parameter(&normalize_crlf(name));
    }

    pub fn text(&mut self, name: &str, value: &str) {
        self.start(name);
        self.body.extend_from_slice(b"\r\n\r\n");
        self.body.extend_from_slice(normalize_crlf(value).as_bytes());
        self.body.extend_from_slice(b"\r\n");
    }

    pub fn file(&mut self, name: &str, filename: &str, mime: &str, bytes: &[u8]) {
        self.start(name);
        self.body.extend_from_slice(b"; filename=");
        self.parameter(filename);
        self.body.extend_from_slice(b"\r\nContent-Type: ");
        let mime = if mime.is_empty() { "application/octet-stream" } else { mime };
        self.body.extend_from_slice(mime.as_bytes());
        self.body.extend_from_slice(b"\r\n\r\n");
        self.body.extend_from_slice(bytes);
        self.body.extend_from_slice(b"\r\n");
    }

    /// The closing delimiter is present even with no entries.
    pub fn finish(mut self) -> Vec<u8> {
        self.body.extend_from_slice(b"--");
        self.body.extend_from_slice(self.boundary.as_bytes());
        self.body.extend_from_slice(b"--\r\n");
        self.body
    }
}

/// Serializes the entries as multipart/form-data with the supplied boundary.
pub fn serialize_multipart(entries: &[FormDataEntry], boundary: &str) -> Vec<u8> {
    let mut body = Multipart::new(boundary);
    for entry in entries {
        match &entry.value {
            FormDataValue::Text(v) => body.text(&entry.name, v),
            FormDataValue::File { filename, content_type, bytes } => body.file(&entry.name, filename, content_type, bytes),
        }
    }
    body.finish()
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn skip_lwsp(bytes: &[u8]) -> &[u8] {
    let n = bytes
        .iter()
        .take_while(|&&b| matches!(b, b' ' | b'\t'))
        .count();
    &bytes[n..]
}

fn boundary_suffix_valid(after_delim: &[u8]) -> bool {
    let closing = after_delim.strip_prefix(b"--");
    let rest = skip_lwsp(closing.unwrap_or(after_delim));
    (closing.is_some() && rest.is_empty()) || rest.starts_with(b"\r\n") || rest.starts_with(b"\n")
}

/// Look for a delimiter at the start of a line. The preceding CRLF or LF belongs
/// to the delimiter, not the payload.
fn find_next_boundary(body: &[u8], delim: &[u8]) -> Option<(usize, usize)> {
    for (at, &b) in body.iter().enumerate() {
        if b != b'\n' { continue; }
        let Some(rest) = body[at + 1..].strip_prefix(delim) else { continue };
        if boundary_suffix_valid(rest) {
            let start = if at > 0 && body[at - 1] == b'\r' { at - 1 } else { at };
            return Some((start, body.len() - rest.len()));
        }
    }
    None
}

fn parse_multipart(boundary: &str, body: &[u8]) -> Result<Vec<FormDataEntry>, &'static str> {
    if boundary.is_empty() || boundary.contains(['\r', '\n']) {
        return Err("Invalid multipart boundary");
    }
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let mut pos = if body.strip_prefix(delim_bytes).is_some_and(boundary_suffix_valid) {
        delim_bytes.len()
    } else {
        find_next_boundary(body, delim_bytes).ok_or("Missing opening multipart boundary")?.1
    };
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
        let (part_end, next) = find_next_boundary(&body[pos..], delim_bytes)
            .ok_or("Unterminated multipart section")?;
        let part = &body[pos..pos + part_end];
        pos += next;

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
                    content_type = Some(v);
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
        let (mut name, mut filename) = (None, None);
        for (key, value) in ParameterSyntax::Disposition.parameters(disp) {
            if key.eq_ignore_ascii_case("name") {
                name.get_or_insert(value);
            } else if key.eq_ignore_ascii_case("filename") {
                filename.get_or_insert(value);
            }
            if name.is_some() && filename.is_some() { break; }
        }
        let name = name.ok_or("Missing name parameter in Content-Disposition")?;
        let value = match filename {
            Some(filename) => FormDataValue::File {
                filename,
                content_type: content_type.unwrap_or("text/plain").into(),
                bytes: payload.to_vec(),
            },
            None => FormDataValue::Text(String::from_utf8_lossy(payload).into_owned()),
        };
        entries.push(FormDataEntry { name, value });
    }
}
