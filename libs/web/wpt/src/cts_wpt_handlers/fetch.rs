#![forbid(unsafe_code)]

use super::*;
use std::collections::BTreeMap;

/// Access by name joins repeated header lines, unlike iterating the lists of values.
pub(super) fn headers_json(py: &Py) -> String {
    let mut headers = BTreeMap::<String, Vec<&str>>::new();
    for (name, value) in &py.req.headers {
        headers.entry(name.to_ascii_lowercase()).or_default().push(value);
    }
    let fields = headers.iter().map(|(name, values)| {
        format!("{}: {}", json_string(name), json_string(&values.join(", ")))
    }).collect::<Vec<_>>();
    format!("{{{}}}", fields.join(", "))
}

/// Read the pre-compressed test vectors where WPT stores them. Accept only the
/// named constant's single line of \xHH bytes, never evaluate the script.
pub(super) fn encoded_bytes(py: &Py, key: &str) -> Option<Vec<u8>> {
    let source = (py.read)(&py.path.replace(".h2.py", ".py"))?;
    let prefix = format!("{key} = b\"");
    let literal = std::str::from_utf8(&source).ok()?.lines()
        .find_map(|line| line.trim().strip_prefix(&prefix)?.strip_suffix('"'))?;
    if literal.is_empty() || literal.len() % 4 != 0 {
        return None;
    }
    literal.as_bytes().chunks_exact(4).map(|escape| {
        let digits = std::str::from_utf8(escape.strip_prefix(b"\\x")?).ok()?;
        u8::from_str_radix(digits, 16).ok()
    }).collect()
}

fn register_dictionary(py: &Py, r: &mut Reply) {
    if let Some(key) = py.get("save_header") {
        py.put(key, Stored::Bytes(headers_json(py).into_bytes()));
    }
    if let Some(key) = py.get("get_previous_header") {
        r.body = match py.take_bytes(key) {
            Some(headers) => format!("{{\"headers\": {}}}", String::from_utf8_lossy(&headers)).into_bytes(),
            None => b"{}".to_vec(),
        };
        return;
    }
    let options = py.bytes_text("use-as-dictionary").unwrap_or_else(|| {
        let pattern = py.bytes_text("match").unwrap_or_else(|| "/fetch/compression-dictionary/resources/*".into());
        let mut options = format!("match=\"{pattern}\"");
        if let Some(id) = py.bytes_text("id") {
            options.push_str(&format!(", id=\"{id}\""));
        }
        for key in ["type", "match-dest"] {
            if let Some(value) = py.bytes_text(key) {
                options.push_str(&format!(", {key}={value}"));
            }
        }
        if let Some(extra) = py.bytes_text("extra-header-option") {
            options.push_str(&format!(", {extra}"));
        }
        options
    });
    r.set("Use-As-Dictionary", options);
    r.set("Cache-Control", py.bytes_text("cache-control").unwrap_or_else(|| {
        format!("max-age={}", py.bytes_text("max-age").unwrap_or_else(|| "3600".into()))
    }));
    if let Some(age) = py.bytes_text("age") {
        r.set("Age", age);
    }
    r.set("Vary", "available-dictionary,accept-encoding");
    r.body = py.get("content").unwrap_or(b"This is a test dictionary.\n").to_vec();
    if let Some(encoding) = py.bytes_text("content_encoding") {
        if matches!(encoding.as_str(), "gzip" | "br" | "zstd" | "dcb" | "dcz") {
            let Some(data) = encoded_bytes(py, &format!("{encoding}_data")) else {
                return r.fail(500, "missing encoded dictionary");
            };
            r.body = data;
        }
        r.set("Content-Encoding", encoding);
    }
}

fn compressed_data(py: &Py, r: &mut Reply) {
    r.set("Content-Type", "text/plain");
    r.set("Vary", "available-dictionary,accept-encoding");
    if py.has("cacheable") {
        r.set("Cache-Control", "max-age=3600");
    }
    let Some(encoding) = py.bytes_text("content_encoding") else { return };
    if matches!(encoding.as_str(), "dcb" | "dcz") {
        let prefix = if py.has("large") { "large_" } else { "" };
        let Some(mut data) = encoded_bytes(py, &format!("{prefix}{encoding}_data")) else {
            return r.fail(500, "missing dictionary-compressed data");
        };
        if py.has("hash_mismatch") {
            let offset = if encoding == "dcb" { 4 } else { 8 };
            let Some(hash) = data.get_mut(offset..offset + 32) else {
                return r.fail(500, "short dictionary hash");
            };
            hash.fill(0);
        }
        r.body = data;
    }
    r.set("Content-Encoding", encoding);
}

fn target(py: &Py, r: &mut Reply) {
    match py.text("final-headers").as_deref() {
        Some(mode @ ("cors" | "cors+sw" | "navigation")) => {
            r.set("Access-Control-Allow-Methods", py.method());
            if mode == "navigation" {
                if let Some(origin) = py.header("origin") {
                    r.set("Access-Control-Allow-Origin", origin);
                }
                r.set("Access-Control-Allow-Credentials", "true");
            } else {
                r.set("Access-Control-Allow-Origin", "*");
            }
            if mode == "cors+sw" {
                r.set("Access-Control-Allow-Headers", "Service-Worker");
            }
        }
        _ => {}
    }
    if let Some(location) = py.bytes_text("redirect") {
        r.status = 301;
        return r.set("Location", location);
    }
    if let Some(mime) = py.bytes_text("mime-type") {
        r.set("Content-Type", mime);
    }
    if py.get("is-loaded-in-fenced-frame").is_some_and(|s| !s.is_empty()) {
        r.set("Supports-Loading-Mode", "fenced-frame");
    }
    if let Some(file) = py.text("file") {
        let Some(bytes) = (py.read)(&format!("fetch/local-network-access/resources/{file}")) else {
            return r.fail(500, "missing target file");
        };
        if py.get("random-js-prefix").is_some_and(|s| !s.is_empty()) {
            r.body = format!("// Random value: {}\n\n", crate::http_sub::uuid()).into_bytes();
        }
        r.body.extend(bytes);
    } else {
        r.body = py.get("body").filter(|s| !s.is_empty()).unwrap_or(b"success").to_vec();
    }
}

/// Unlike take_queue, reading the observations for these endpoints leaves them in place.
pub(super) fn observations(py: &Py, scope: String, key: &[u8]) -> String {
    let stash = py.stash.0.lock().unwrap_or_else(|e| e.into_inner());
    match stash.get(&(scope, key.to_vec())) {
        Some(Stored::Queue(data)) => json_array(data),
        _ => "[]".into(),
    }
}

fn beacon(py: &Py, r: &mut Reply, read: bool) {
    let Some(key) = py.get("uuid") else {
        return r.fail(400, "Must provide a UUID to store beacon data");
    };
    const SCOPE: &str = "beacon_data";
    if read {
        let data = observations(py, SCOPE.into(), key);
        return r.typed("text/plain", format!("{{\"data\": {data}}}"));
    }
    let origin = py.header("origin");
    if py.has("expectOrigin") && origin != py.bytes_text("expectOrigin") {
        return r.fail(500, "unexpected beacon origin");
    }
    if let Some(origin) = origin {
        r.set("Access-Control-Allow-Origin", origin);
    }
    let credentials = py.header("cookie").is_some();
    if py.method() == "OPTIONS" {
        if py.get("expectPreflight") != Some(b"true") || credentials
            || py.header("access-control-request-method").as_deref() != Some("POST")
            || !py.header_or("access-control-request-headers", "").contains("content-type") {
            return r.fail(500, "unexpected beacon preflight");
        }
        r.set("Access-Control-Allow-Headers", "content-type");
        return r.set("Access-Control-Allow-Methods", "POST");
    }
    if credentials != (py.get("expectCredentials") == Some(b"true")) {
        return r.fail(500, "unexpected beacon credentials");
    }
    let payload = if py.method() != "POST" {
        None
    } else if py.header_or("content-type", "").contains("multipart/form-data") {
        py.form("payload")
    } else if py.req.body.is_empty() {
        None
    } else {
        Some(py.req.body.strip_prefix(b"payload=").unwrap_or(&py.req.body).to_vec())
    };
    let value = match payload.as_deref().map(std::str::from_utf8).transpose() {
        Ok(Some(text)) => json_string(text),
        Ok(None) => "null".into(),
        Err(_) => return r.fail(500, "invalid UTF-8 beacon"),
    };
    let mut stash = py.stash.0.lock().unwrap_or_else(|e| e.into_inner());
    if let Stored::Queue(data) = stash.entry((SCOPE.into(), key.to_vec())).or_insert_with(|| Stored::Queue(Vec::new())) {
        data.push(value.into_bytes());
    }
}

/// Keeps one header of a request for whoever asks for it, once.
fn inspect_header(py: &Py, r: &mut Reply) {
    let (Some(id), Some(header)) = (py.get("id"), py.text("header")) else { return r.fail(500, "id and header are required") };
    r.set("Content-Type", "text/plain");
    match py.text("cmd").unwrap_or_default().to_ascii_lowercase().as_str() {
        "put" => py.put(id, Stored::Bytes(py.header_or(&header, "").into_bytes())),
        "get" => if let Some(Stored::Bytes(value)) = py.take(id) {
            r.set(&format!("x-request-{header}"), String::from_utf8_lossy(&value));
        },
        _ => r.fail(400, "ERROR: Bad Command!"),
    }
}

/// `fetch/range/resources/video-with-range.py`: an audio file or the range asked for, unless one
/// of the `rewrites` says what a request for that range gets.
fn video_with_range(py: &Py, r: &mut Reply) {
    let Some(file) = (py.read)("media/sine440.mp3") else { return r.fail(404, "no such file") };
    let header = py.header("range").filter(|h| !h.is_empty());
    let asked = header.as_deref().and_then(byte_range);
    r.status = if header.is_some() { 206 } else { 200 };
    let mut overridden = None;
    let rewrites = py.text("rewrites").and_then(|text| parse_json(&text));
    for rewrite in rewrites.as_ref().and_then(Json::as_arr).into_iter().flatten() {
        let matches = |at: usize, asked: Option<Option<usize>>| {
            let wanted = rewrite.get("request").and_then(Json::as_arr).and_then(|r| r.get(at)?.as_str());
            wanted == Some("*") || asked.is_some_and(|n| wanted == Some(n.map_or(String::new(), |n| n.to_string()).as_str()))
        };
        if !matches(0, asked.map(|(start, _)| start)) || !matches(1, asked.map(|(_, end)| end)) { continue; }
        let bound = |at: usize| Some(rewrite.get("response")?.as_arr()?.get(at)?.as_f64()? as usize);
        if let (Some(start), Some(end)) = (bound(0), bound(1)) { overridden = Some((start, end)); }
        if let Some(status) = rewrite.get("status").and_then(Json::as_f64) { r.status = status as u16; }
    }
    let (start, end) = match overridden {
        Some(range) => range,
        None if r.status == 200 => (0, file.len()),
        // The handler takes the last byte asked for as the end.
        None => asked.map_or((0, file.len()), |(start, end)| (start.unwrap_or(0), end.filter(|&e| e > 0).unwrap_or(file.len()))),
    };
    if r.status == 206 {
        r.set("Content-Range", format!("bytes {start}-{}/{}", end.saturating_sub(1), file.len()));
        r.set("Accept-Ranges", "bytes");
    }
    r.set("Cache-Control", "no-cache");
    r.typed("audio/mp3", file.get(start..end.min(file.len())).unwrap_or_default());
}

pub(super) fn handle(py: &Py, name: &str, r: &mut Reply, trickle: &mut Trickle) -> bool {
    match py.path {
        "fetch/content-disposition/resources/multiple-content-disposition.h2.py" => {
            r.typed("text/plain", "Test.\n");
            for (_, value) in py.query.iter().filter(|(key, _)| key == b"value") {
                r.add("Content-Disposition", String::from_utf8_lossy(value));
            }
        }
        "fetch/range/resources/video-with-range.py" => video_with_range(py, r),
        "html/infrastructure/urls/terminology-0/resources/echo-referrer-text.py" => {
            r.typed("text/plain", py.header_or("referer", ""));
        }
        "beacon/resources/inspect-header.py" => inspect_header(py, r),
        "fetch/local-network-access/resources/target.py" => target(py, r),
        "fetch/fetch-later/resources/set_beacon.py" | "fetch/fetch-later/resources/get_beacon.py" => {
            beacon(py, r, name == "get_beacon.py");
        }
        _ if py.path.starts_with("fetch/compression-dictionary/resources/") => match name {
            "clear-site-data.py" => {
                let Some(directive) = py.bytes_text("directive") else { return false };
                r.set("Clear-Site-Data", format!("\"{directive}\""));
                r.body = b"OK".to_vec();
            }
            "register-dictionary-network-error.py" => {
                r.status = 302;
                r.set("Location", "about:blank");
            }
            "register-dictionary.py" | "register-dictionary.h2.py" => {
                r.set("Access-Control-Allow-Origin", "*");
                register_dictionary(py, r);
            }
            "compressed-data.py" | "compressed-data.h2.py" => {
                r.set("Access-Control-Allow-Origin", "*");
                compressed_data(py, r);
                if name == "compressed-data.h2.py" && py.has("chunked_response") && r.body.len() >= 4 {
                    trickle.fixed_chunks(Duration::from_millis(100), r.body.len() / 4);
                }
            }
            "echo-headers.py" | "echo-headers2.py" => {
                r.set("Access-Control-Allow-Origin", "*");
                let headers = headers_json(py);
                r.body = match py.text("callback") {
                    Some(callback) => format!("{callback}({headers});"),
                    None => headers,
                }.into_bytes();
            }
            _ => return false,
        },
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_net::Url;

    fn request(stash: &Stash, target: &str, body: Option<&[u8]>) -> RawHttpResponse {
        let url = Url::parse(&format!("https://localhost/fetch/{target}")).unwrap();
        let headers = vec![("X-A".into(), "one".into()), ("x-a".into(), "two".into())];
        let method = if body.is_some() { "POST" } else { "GET" }.into();
        let req = RawHttpRequest { method, url, headers, body: body.unwrap_or_default().to_vec() };
        let path = req.url.path().trim_start_matches('/');
        let read = |file: &str| (file == "fetch/compression-dictionary/resources/compressed-data.py")
            .then(|| br#"    dcb_data = b"\xff\x44\x43\x42\x00""#.to_vec());
        super::super::handle(stash, &req, path, 8443, &read, &mut Trickle::for_cts())
    }

    #[test]
    fn dictionary_options_vectors_and_one_shot_request_headers() {
        let stash = Stash::default();
        let get = |name| request(&stash, &format!("compression-dictionary/resources/{name}"), None);
        let res = get("register-dictionary.py?save_header=d&match=/path/*&id=example&type=raw&max-age=20&content=abc");
        assert_eq!(res.status, 200);
        assert_eq!(res.body, b"abc");
        assert!(res.headers.contains(&("Use-As-Dictionary".into(), "match=\"/path/*\", id=\"example\", type=raw".into())));
        assert!(res.headers.contains(&("Cache-Control".into(), "max-age=20".into())));
        let read = "register-dictionary.py?get_previous_header=d";
        assert_eq!(get(read).body, br#"{"headers": {"x-a": "one, two"}}"#);
        assert_eq!(get(read).body, b"{}");
        assert_eq!(get("echo-headers2.py?callback=receive").body, br#"receive({"x-a": "one, two"});"#);
        assert_eq!(get("compressed-data.h2.py?content_encoding=dcb").body, b"\xffDCB\0");
        assert_eq!(get("compressed-data.py?content_encoding=dcz").status, 500);
        assert!(get("clear-site-data.py?directive=cache").headers.contains(&("Clear-Site-Data".into(), "\"cache\"".into())));
    }

    #[test]
    fn beacon_store_checks_credentials_and_retains_order_on_read() {
        let stash = Stash::default();
        let call = |path, data| request(&stash, &format!("fetch-later/resources/{path}"), data);
        assert_eq!(call("set_beacon.py?uuid=id&expectCredentials=true", Some(b"ignored")).status, 500);
        assert_eq!(call("set_beacon.py?uuid=id", Some(b"payload=one")).status, 200);
        assert_eq!(call("set_beacon.py?uuid=id", None).status, 200);
        assert_eq!(call("get_beacon.py?uuid=other", None).body, br#"{"data": []}"#);
        for _ in 0..2 {
            assert_eq!(call("get_beacon.py?uuid=id", None).body, br#"{"data": ["one", null]}"#);
        }
        let inspect = |cmd: &str| request(&stash, &format!("../beacon/resources/inspect-header.py?header=x-a&id=1&cmd={cmd}"), None);
        let kept = ("x-request-x-a".into(), "one, two".into());
        assert_eq!((inspect("put").status, inspect("get").headers.contains(&kept)), (200, true));
        assert!(!inspect("get").headers.contains(&kept));
        assert_eq!(inspect("drop").status, 400);
    }

    #[test]
    fn repeated_dispositions_and_rewritten_ranges() {
        let stash = Stash::default();
        let get = |target: &str| request(&stash, target, None);
        let res = get("content-disposition/resources/multiple-content-disposition.h2.py?value=inline&value=attachment%3B+a%3Db");
        let dispositions: Vec<_> = res.headers.iter().filter(|(name, _)| name == "Content-Disposition").map(|(_, v)| v.as_str()).collect();
        assert_eq!((dispositions, res.body), (vec!["inline", "attachment; a=b"], b"Test.\n".to_vec()));
        let video = |range: &str, rewrites: &str| {
            let url = Url::parse(&format!("https://localhost/fetch/range/resources/video-with-range.py?rewrites={rewrites}")).unwrap();
            let headers = if range.is_empty() { Vec::new() } else { vec![("Range".into(), range.into())] };
            let req = RawHttpRequest { method: "GET".into(), headers, body: Vec::new(), url };
            let read = |file: &str| (file == "media/sine440.mp3").then(|| (0..200).collect());
            let res = super::super::handle(&stash, &req, "fetch/range/resources/video-with-range.py", 8443, &read, &mut Trickle::for_cts());
            let range = res.headers.iter().find(|(name, _)| name == "Content-Range").map(|(_, v)| v.clone());
            (res.status, range, res.body.first().copied(), res.body.len())
        };
        assert_eq!(video("", "[]"), (200, None, Some(0), 200));
        assert_eq!(video("bytes=20-", "[]"), (206, Some("bytes 20-199/200".into()), Some(20), 180));
        let moved = r#"[{"request":["0","*"],"response":[0,100]},{"request":["100","*"],"response":[50,150]}]"#;
        assert_eq!(video("bytes=0-", moved), (206, Some("bytes 0-99/200".into()), Some(0), 100));
        assert_eq!(video("bytes=100-", moved), (206, Some("bytes 50-149/200".into()), Some(50), 100));
        assert_eq!(video("bytes=0-", r#"[{"request":["0","*"],"status":200}]"#), (200, None, Some(0), 200));
    }
}
