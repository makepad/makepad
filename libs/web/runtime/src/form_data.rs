//! Decode Fetch Body.formData() on Request and Response.
use crate::blob_js::{BlobData, FormDataEntry, FormDataState};
use crate::js_host::{HostClass, WebHost};
use makepad_js::{error::JsResult, vm::Vm, JsValue};
use makepad_web_net::UrlSearchParams;

pub(crate) fn decode(vm: &mut Vm, h: &mut WebHost, mime: &str, bytes: &[u8]) -> JsResult<JsValue> {
    vm.check_alloc(bytes.len())?;
    let (kind, params) = mime.split_once(';').unwrap_or((mime, ""));
    let entries = if kind
        .trim()
        .eq_ignore_ascii_case("application/x-www-form-urlencoded")
    {
        // UrlSearchParams accepts an optional leading '?'. Preserve a literal '?'
        // in the entity body by supplying that prefix ourselves.
        UrlSearchParams::parse(&format!("?{}", String::from_utf8_lossy(bytes)))
            .0
            .into_iter()
            .map(|(k, v)| (k, FormDataEntry::Text(v)))
            .collect()
    } else if kind.trim().eq_ignore_ascii_case("multipart/form-data") {
        let boundary = parameter(params, "boundary")
            .filter(|s| !s.is_empty() && !s.contains(['\r', '\n']))
            .ok_or_else(|| vm.type_error("Missing multipart boundary"))?;
        multipart(bytes, &boundary).ok_or_else(|| vm.type_error("Malformed multipart form data"))?
    } else {
        return Err(vm.type_error("Body has no form media type"));
    };
    let id = h.fresh_id();
    h.host_form_data.insert(id, FormDataState { entries });
    Ok(h.alloc(vm, HostClass::FormData, id, vec![]))
}

// Quoted parameter values may contain semicolons and escaped quotes.
fn parameter(mut params: &str, key: &str) -> Option<String> {
    while let Some((name, rest)) = params.trim_start().split_once('=') {
        let rest = rest.trim_start();
        let value;
        if let Some(quoted) = rest.strip_prefix('"') {
            let mut s = String::new();
            let mut chars = quoted.chars();
            loop {
                match chars.next()? {
                    '"' => break,
                    '\\' => s.push(chars.next()?),
                    c => s.push(c),
                }
            }
            value = s;
            params = chars.as_str().trim_start().strip_prefix(';').unwrap_or("");
        } else {
            let (s, tail) = rest.split_once(';').unwrap_or((rest, ""));
            value = s.trim().to_owned();
            params = tail;
        }
        if name.trim().eq_ignore_ascii_case(key) {
            return Some(value);
        }
    }
    None
}

fn multipart(mut input: &[u8], boundary: &str) -> Option<Vec<(String, FormDataEntry)>> {
    let marker = format!("--{boundary}");
    let delimiter = format!("\r\n{marker}");
    let find = |s: &[u8], part: &[u8]| s.windows(part.len()).position(|v| v == part);
    let mut entries = Vec::new();
    if !input.starts_with(marker.as_bytes()) {
        input = &input[find(input, delimiter.as_bytes())? + 2..];
    }
    loop {
        let rest = input.strip_prefix(marker.as_bytes())?;
        let (close, rest) = rest
            .strip_prefix(b"--")
            .map_or((false, rest), |v| (true, v));
        let padding = rest
            .iter()
            .take_while(|&&b| matches!(b, b' ' | b'\t'))
            .count();
        let rest = &rest[padding..];
        if close {
            return (rest.is_empty() || rest.starts_with(b"\r\n")).then_some(entries);
        }
        let rest = rest.strip_prefix(b"\r\n")?;
        let header_end = find(rest, b"\r\n\r\n")?;
        let mut disposition = None;
        let mut mime = "text/plain";
        let headers = String::from_utf8_lossy(&rest[..header_end]);
        for line in headers.split("\r\n") {
            let (k, v) = line.split_once(':')?;
            if k.eq_ignore_ascii_case("content-disposition") {
                disposition = Some(v.trim());
            }
            if k.eq_ignore_ascii_case("content-type") {
                mime = v.trim();
            }
        }
        let (kind, params) = disposition?.split_once(';')?;
        if !kind.trim().eq_ignore_ascii_case("form-data") {
            return None;
        }
        let name = parameter(params, "name")?;
        let body = &rest[header_end + 4..];
        let end = body
            .windows(delimiter.len())
            .enumerate()
            .find_map(|(i, w)| {
                if w != delimiter.as_bytes() {
                    return None;
                }
                let rest = &body[i + w.len()..];
                let line = rest.strip_prefix(b"--").unwrap_or(rest);
                let line = &line[line
                    .iter()
                    .take_while(|&&b| matches!(b, b' ' | b'\t'))
                    .count()..];
                (line.starts_with(b"\r\n") || rest.starts_with(b"--") && line.is_empty())
                    .then_some(i)
            })?;
        let value = if let Some(filename) = parameter(params, "filename") {
            let mut file = BlobData::new(body[..end].to_vec(), mime);
            file.name = Some(filename);
            FormDataEntry::File(file)
        } else {
            FormDataEntry::Text(String::from_utf8_lossy(&body[..end]).into_owned())
        };
        entries.push((name, value));
        input = &body[end + 2..];
    }
}
