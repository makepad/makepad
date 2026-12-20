//! Shared policy fixtures. Serve the checkout's own templates, populated with the
//! observed headers and the policy deliveries requested by the parent document.

use super::*;

fn template(py: &Py, name: &str) -> Option<String> {
    let path = format!("{}/template/{name}.template", py.path.rsplit_once('/')?.0);
    String::from_utf8((py.read)(&path)?).ok()
}

pub(super) fn scope(py: &Py, name: &str, r: &mut Reply) -> bool {
    let (kind, file) = match name {
        "document.py" => ("text/html", "document.html"),
        "worker.py" => ("text/javascript", "worker.js"),
        _ => return false,
    };
    let Some(body) = template(py, file) else { return false };
    let worker = name == "worker.py";
    let mut meta = String::new();
    let mut error = String::new();
    let Some(Json::Arr(deliveries)) = parse_json(&py.text("policyDeliveries").unwrap_or_else(|| "[]".into())) else { return false };
    for delivery in deliveries {
        let field = |key| delivery.get(key).and_then(Json::as_str);
        let (Some(method), Some(key), Some(value)) = (field("deliveryType"), field("key"), field("value")) else { return false };
        match (method, key, value) {
            ("http-rp", "referrerPolicy", _) => r.set("Referrer-Policy", value),
            ("http-rp", "mixedContent", "opt-in") if worker => r.set("Content-Security-Policy", "block-all-mixed-content"),
            ("http-rp", "upgradeInsecureRequests", "upgrade") if worker => r.set("Content-Security-Policy", "upgrade-insecure-requests"),
            ("meta", _, _) if worker => error = "<meta> cannot be used in WorkerGlobalScope".into(),
            ("meta", "referrerPolicy", _) => meta.push_str(&format!(r#"<meta name="referrer" content="{value}">"#)),
            ("http-rp", _, _) if worker => error = format!("invalid delivery key for http-rp: {key}"),
            ("http-rp" | "meta", _, _) => error = "invalid delivery key".into(),
            _ if worker => error = format!("invalid deliveryType: {method}"),
            _ => error = "invalid deliveryType".into(),
        }
    }
    let origin = py.req.url.origin().to_string();
    let body = body.replace("%(error)s", &error);
    let body = if worker {
        let url = format!("{origin}/common/security-features/resources/common.sub.js");
        let import = if matches!(py.get("type"), None | Some(b"classic")) {
            format!("importScripts(\"{url}\");")
        } else {
            format!("import \"{url}\";")
        };
        body.replace("%(import)s", &import)
    } else {
        body.replace("%(scriptOrigin)s", &origin).replace("%(meta)s", &meta)
    };
    r.set("Access-Control-Allow-Origin", "*");
    r.set("Cache-Control", "no-cache; must-revalidate");
    r.typed(kind, body);
    true
}

fn target_url(py: &Py, how: &[u8], remove: &[u8], https_port: u16) -> Option<String> {
    let url = &py.req.url;
    let mut host = url.host()?.to_string();
    let (mut scheme, mut port) = (url.scheme(), url.port());
    match how {
        b"keep-origin" | b"keep-scheme" => {}
        b"swap-origin" => host = host.strip_prefix("www1.").map_or_else(|| format!("www1.{host}"), str::to_owned),
        b"swap-scheme" | b"downgrade" if scheme == "https" => {
            scheme = "http";
            port = Some(https_port);
        }
        b"swap-scheme" => {
            scheme = "https";
            port = Some(https_port);
        }
        _ => return None,
    }
    if let Some(port) = port {
        host.push_str(&format!(":{port}"));
    }
    let mut target = format!("{scheme}://{host}{}", url.path());
    let mut sep = '?';
    for (field, value) in &py.query {
        if field == remove {
            continue;
        }
        target.push(sep);
        form_encode(&String::from_utf8_lossy(field), &mut target);
        target.push('=');
        form_encode(&String::from_utf8_lossy(value), &mut target);
        sep = '&';
    }
    Some(target)
}

/// A probe first puts a marker. Only a request reaching the server can consume
/// it or record an upgrade. The final take reports that state across origins.
fn probe(py: &Py, r: &mut Reply) -> bool {
    let (Some(action), Some(key)) = (py.get("action"), py.get("key")) else { return false };
    let path = py.text("path").unwrap_or_else(|| format!("{}{}", py.req.url.origin(), py.req.url.path()));
    let (status, result) = match action {
        b"put" => {
            let Some(value) = py.get("value") else {
                r.fail(500, "missing probe value");
                return true;
            };
            py.put_at(path, key, Stored::Bytes(value.to_vec()));
            ("success", json_string(&py.bytes_text("key").unwrap_or_default()))
        }
        b"purge" => {
            py.take_at(path, key);
            return false;
        }
        b"check-scheme" => {
            if py.req.url.scheme() == "https" {
                py.put_at(path, key, Stored::Bytes(b"upgraded".to_vec()));
            }
            return false;
        }
        b"take" => match py.take_at(path, key) {
            Some(Stored::Bytes(value)) => {
                let state = if value == b"upgraded" { "upgraded" } else { "blocked" };
                (state, json_string(&value.into_iter().map(char::from).collect::<String>()))
            }
            _ => ("allowed", "null".into()),
        },
        _ => return false,
    };
    r.set("Cache-Control", "no-cache; must-revalidate");
    r.typed("text/javascript", format!(r#"{{"status": "{status}", "result": {result}}}"#));
    true
}

pub(super) fn subresource(py: &Py, name: &str, https_port: u16, r: &mut Reply) -> bool {
    if !matches!(name, "xhr.py" | "empty.py" | "script.py" | "document.py" | "worker.py" | "shared-worker.py"
        | "static-import.py" | "stylesheet.py" | "image.py" | "svg.py" | "audio.py" | "video.py") {
        return false;
    }
    if let Some(how) = py.get("redirection").filter(|v| *v != b"no-redirect") {
        let Some(location) = target_url(py, how, b"redirection", https_port) else { return false };
        r.status = 301;
        r.set("Access-Control-Allow-Origin", "*");
        r.set("Location", location);
        return true;
    }
    if probe(py, r) {
        return true;
    }
    r.set("Access-Control-Allow-Origin", "*");
    r.set("Cache-Control", if name == "xhr.py" { "no-store" } else { "no-cache; must-revalidate" });
    let headers = || format!("{{{}}}", py.header_fields().join(", "));
    match name {
        "empty.py" => r.set("Content-Type", "text/plain"),
        "audio.py" => py.asset(r, "audio/wav", "webaudio/resources/sin_440Hz_-6dBFS_1s.wav"),
        "video.py" => py.asset(r, "video/webm", "media/movie_5.webm"),
        "xhr.py" => r.typed("application/json", format!(r#"{{"headers": {}}}"#, headers())),
        "document.py" | "script.py" | "worker.py" | "shared-worker.py" => {
            let (kind, file) = match name {
                "document.py" => ("text/html", "document.html"),
                "worker.py" => ("application/javascript", "worker.js"),
                "shared-worker.py" => ("application/javascript", "shared-worker.js"),
                _ => ("application/javascript", "script.js"),
            };
            let Some(text) = template(py, file) else { return false };
            r.typed(kind, text.replace("%(headers)s", &headers().replace('<', "\\u003c")));
        }
        "static-import.py" => {
            let (Some(text), Some(url)) = (template(py, "static-import.js"), py.text("import_url")) else { return false };
            if let Some(policy) = py.text("contentSecurityPolicy") {
                r.set("Content-Security-Policy", match policy.as_str() {
                    "script-src-self" => "script-src 'self' 'unsafe-inline'",
                    "script-src-wildcard" => "script-src * 'unsafe-inline'",
                    "script-src-none" => "script-src 'none'",
                    "worker-src-self" => "worker-src 'self'",
                    "worker-src-wildcard" => "worker-src *",
                    "worker-src-none" => "worker-src 'none'",
                    _ => return false,
                });
            }
            r.typed("application/javascript", text.replace("%(import_url)s", &crate::runner::percent_decode(&url)));
        }
        _ => {
            if name == "stylesheet.py" {
                r.set("Referrer-Policy", py.bytes_text("referrer-policy").unwrap_or_else(|| "unsafe-url".into()));
            }
            let id = py.get("id").unwrap_or_default();
            if py.has("report-headers") {
                r.typed("application/json", py.take_bytes(id).unwrap_or_default());
                return true;
            }
            if name == "stylesheet.py" && py.has("import-rule") {
                let Some(url) = target_url(py, b"swap-origin", b"import-rule", https_port) else { return false };
                r.typed("text/css", format!("@import url('{url}');"));
                return true;
            }
            let data = format!(r#"{{"headers": {}}}"#, headers());
            let embedded = name == "svg.py" && py.has("embedded-svg");
            if py.has("id") && !embedded {
                py.put(id, Stored::Bytes(data.as_bytes().to_vec()));
            }
            if name == "image.py" {
                r.typed("image/bmp", header_image(data.as_bytes()));
            } else if name == "svg.py" && !embedded {
                r.typed("image/svg+xml", "<svg xmlns='http://www.w3.org/2000/svg'></svg>");
            } else {
                let (kind, file) = if embedded {
                    ("image/svg+xml", "svg.embedded")
                } else {
                    ("text/css", match py.get("type") {
                        None | Some(b"image") => "image.css",
                        Some(b"font") => "font.css",
                        Some(b"svg") => "svg.css",
                        Some(b"stylesheet-only") => {
                            r.set("Content-Type", "text/css");
                            return true;
                        }
                        _ => return false,
                    })
                };
                let Some(text) = template(py, file) else { return false };
                r.typed(kind, text.replace("%(id)s", &String::from_utf8_lossy(id)).replace("%(property)s", &py.text("property").unwrap_or_default()));
            }
        }
    }
    true
}

/// WPT reads the request back through canvas. Each byte occupies three RGB pixels,
/// one bit per channel, most significant first. BMP rows are bottom-up BGR.
fn header_image(data: &[u8]) -> Vec<u8> {
    let side = ((data.len() * 3) as f64).sqrt().ceil() as usize;
    let stride = (side * 3).next_multiple_of(4);
    let mut bmp = vec![0; 54 + side * stride];
    bmp[..2].copy_from_slice(b"BM");
    for (offset, field) in [(2, 54 + side * side * 3), (10, 54), (14, 40), (18, side), (22, side)] {
        bmp[offset..offset + 4].copy_from_slice(&(field as u32).to_le_bytes());
    }
    bmp[26] = 1;
    bmp[28] = 24;
    for (i, byte) in data.iter().enumerate() {
        for bit in 0..8 {
            let pixel = i * 3 + bit / 3;
            let index = 54 + (side - 1 - pixel / side) * stride + (pixel % side) * 3 + 2 - bit % 3;
            bmp[index] = if byte & (128 >> bit) == 0 { 0 } else { 255 };
        }
    }
    bmp
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_net::Url;

    #[test]
    fn policy_probes_follow_real_requests_across_origins() {
        let stash = Stash::default();
        let get = |origin: &str, path: &str| {
            let url = Url::parse(&format!("{origin}/common/security-features/{path}")).unwrap();
            let req = RawHttpRequest { method: "GET".into(), url, headers: vec![("Referer".into(), "https://a.test/".into())], body: vec![] };
            super::super::handle(&stash, &req, req.url.path().trim_start_matches('/'), 8443, &|name| {
                (name == "common/security-features/scope/template/document.html.template").then(|| b"%(meta)s %(scriptOrigin)s".to_vec())
            }, &mut Trickle::for_cts())
        };
        let local = |query: &str| get("http://a.test:8080", &format!("subresource/xhr.py?key=k&path=/p&{query}"));
        let take = || String::from_utf8(local("action=take").body).unwrap();
        local("action=put&value=v");
        let redirect = local("redirection=swap-origin&action=purge");
        assert_eq!(redirect.status, 301);
        assert!(redirect.headers.contains(&("Location".into(), "http://www1.a.test:8080/common/security-features/subresource/xhr.py?key=k&path=%2Fp&action=purge".into())));
        assert!(take().contains("\"blocked\""));
        local("action=put&value=v");
        let res = get("https://b.test:8443", "subresource/xhr.py?action=purge&key=k&path=/p");
        assert!(String::from_utf8(res.body).unwrap().contains(r#""referer": "https://a.test/""#));
        assert!(take().contains("\"allowed\""));
        get("https://b.test:8443", "subresource/empty.py?action=check-scheme&key=k&path=/p");
        assert!(take().contains("\"upgraded\""));
        let page = get("https://b.test:8443", "scope/document.py?policyDeliveries=[%7B%22deliveryType%22:%22meta%22,%22key%22:%22referrerPolicy%22,%22value%22:%22origin%22%7D]");
        assert_eq!(page.body, br#"<meta name="referrer" content="origin"> https://b.test:8443"#);
        let image = header_image(&[0x81]);
        assert_eq!(&image[54..], &[0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 255, 0, 0, 0, 0, 0]);
    }
}
