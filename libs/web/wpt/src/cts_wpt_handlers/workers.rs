#![forbid(unsafe_code)]

use super::*;
use crate::http_sub::uuid;

const SW: &str = "service-workers/service-worker/resources";
const JS: &str = "application/javascript";

fn redirect(r: &mut Reply, location: &str) {
    r.status = 302;
    r.set("Location", location);
}

fn same_site(py: &Py, name: &str, r: &mut Reply) -> bool {
    let stage = match name {
        "set_cookies.py" => "before_load",
        "get_cookies.py" => "on_fetch",
        "get_cookies_redirect.py" => "on_redirect_fetch",
        "worker.py" => "on_load",
        "worker_redirect.py" => "on_redirect_load",
        _ => return false,
    };
    for mode in ["Strict", "Lax", "None"] {
        r.add("Set-Cookie", format!("samesite_{}_set_{stage}=test; SameSite={mode}; path=/; Secure", mode.to_ascii_lowercase()));
    }
    if let Some(target) = name.strip_suffix("_redirect.py") {
        redirect(r, &format!("/workers/same-site-cookies/resources/{target}.py"));
        return true;
    }
    cookies::no_cache_cors(py, r);
    match name {
        "set_cookies.py" => r.typed("text/html; charset=utf-8", "<!DOCTYPE html>"),
        "get_cookies.py" => r.body = cookies::cookie_json(py, false).into_bytes(),
        _ => {
            let loaded = ["Strict", "Lax", "None"].into_iter().filter(|mode| {
                py.cookie(&format!("samesite_{}_set_before_load", mode.to_ascii_lowercase())).is_some()
            }).collect::<String>();
            r.typed("text/javascript", format!(r#"
                self.onconnect = event => {{
                    fetch('/workers/same-site-cookies/resources/get_cookies_redirect.py', {{credentials: 'include'}})
                        .then(response => response.json()).then(cookies => {{
                            let message = 'ReadOnLoad:{loaded},ReadOnFetch:';
                            for (const mode of ['Strict', 'Lax', 'None']) {{
                                if (Object.prototype.hasOwnProperty.call(cookies, 'samesite_' + mode.toLowerCase() + '_set_before_load')) message += mode;
                            }}
                            event.ports[0].postMessage(message);
                            self.close();
                        }});
                }};"#));
        }
    }
    true
}

fn vary(py: &Py, r: &mut Reply) {
    if py.has("clear-vary-value-override-cookie") {
        r.set("Set-Cookie", "vary-value-override=; Max-Age=0; Path=/");
        r.body = b"vary cookie cleared".to_vec();
    } else if let Some(value) = py.bytes_text("set-vary-value-override-cookie").filter(|s| !s.is_empty()) {
        r.set("Set-Cookie", format!("vary-value-override={value}; Path=/"));
        r.body = b"vary cookie set".to_vec();
    } else {
        if let Some(value) = py.cookie("vary-value-override").or_else(|| py.bytes_text("vary")).filter(|s| !s.is_empty()) {
            r.set("Vary", value);
        }
        r.body = b"vary response".to_vec();
    }
}

fn preload_redirect(py: &Py, r: &mut Reply) {
    if py.has("base") {
        return r.typed("text/html", "OK");
    }
    match py.text("type").as_deref() {
        Some("normal" | "redirect-to-scope3") => {
            redirect(r, "redirect-redirected.html");
            r.set("Custom-Header", "hello");
        }
        Some(kind @ ("no-location" | "no-location-with-body")) => {
            r.status = 302;
            r.set("Custom-Header", "hello");
            r.typed("text/html", if kind == "no-location" { "" } else { "<body>BODY</body>" });
        }
        Some("redirect-to-scope") => redirect(r, "redirect-scope.py?type=redirect-to-scope2"),
        Some("redirect-to-scope2") => redirect(r, "redirect-scope.py?type=redirect-to-scope3"),
        _ => r.fail(500, "unknown navigation preload redirect"),
    }
}

pub(super) fn handle(py: &Py, dir: &str, name: &str, r: &mut Reply) -> bool {
    match (dir, name) {
        ("workers/baseurl/beta", "import.py" | "importScripts.py" | "worker.py" | "xhr-worker.py" | "xhr.py") => {
            redirect(r, &format!("../gamma/{}.js", name.trim_end_matches(".py")));
            r.reason = Some("Moved".into());
            r.body = b"postMessage('executed redirecting script');".to_vec();
        }
        ("workers/interfaces/WorkerGlobalScope/location", "helper-redirect.py") => redirect(r, "post-location-members.js?a"),
        ("workers/modules/resources", "redirect.py") => {
            let Some(location) = py.bytes_text("location") else { return false };
            redirect(r, &location);
        }
        ("workers/modules/resources", "export-on-load-script.py") => {
            r.set("Access-Control-Allow-Origin", "*");
            r.set("Access-Control-Allow-Headers", "Service-Worker");
            r.typed("text/javascript", format!("export const importedModules = ['export-on-load-script.js'];// {}", now().as_secs()));
        }
        ("workers/same-site-cookies/resources", _) => return same_site(py, name, r),
        ("workers/semantics/encodings", "003-1.py") => {
            let Some(value) = py.get("x").and_then(|v| std::str::from_utf8(v).ok()) else { return false };
            r.body = if value == "å" { "PASS" } else { "FAIL" }.into();
        }
        ("workers/support", "nosiniff-error-worker.py") => {
            r.set("Content-Type", "text/html");
            r.set("X-Content-Type-Options", "nosniff");
        }
        ("workers/support", "imported_script.py") | (SW, "mime-type-worker.py") => {
            if let Some(mime) = py.bytes_text("mime") {
                r.set("Content-Type", mime);
            } else if name == "imported_script.py" {
                return false;
            }
        }
        ("service-workers/cache-storage/resources", "fetch-status.py") => r.status = py.status("status", 500),
        ("service-workers/cache-storage/resources", "vary.py") => vary(py, r),
        ("service-workers/service-worker/navigation-preload/resources", "redirect-scope.py") => preload_redirect(py, r),
        ("service-workers/service-worker/navigation-preload/resources", "cookie.py") => {
            let (Some(key), Some(site), Some(drop)) = (py.bytes_text("cookie-name"), py.bytes_text("same-site"), py.get("drop")) else { return false };
            let expiry = if drop == b"1" { "; Max-Age=0" } else { "" };
            r.set("Set-Cookie", format!("{key}=1; Secure; SameSite={site}{expiry}"));
            r.typed("text/html", py.cookie(&key).unwrap_or_else(|| "0".into()));
        }
        (SW | "service-workers/service-worker/resources/scope1", "redirect.py") => {
            let Some(location) = py.bytes_text("Redirect") else { return false };
            r.status = py.status("Status", 302);
            r.set("Location", location);
            access_control(py, r);
        }
        (SW | "service-workers/service-worker/resources/subdir" | "service-workers/service-worker/resources/scope2", "import-scripts-echo.py") => {
            let Some(mut message) = py.text("msg") else { return false };
            if let Some(subdir) = dir.strip_prefix(SW).and_then(|s| s.strip_prefix('/')) {
                message.push_str(&format!(" ({subdir}/)"));
            }
            no_cache(r);
            r.typed(JS, format!("echo_output = {};\n", json_string(&message)));
        }
        (SW | "service-workers/service-worker/resources/subdir" | "service-workers/service-worker/resources/scope2", "worker_interception_redirect_webworker.py") => {
            let Some(script) = (py.read)(&format!("{SW}/worker-interception-redirect-webworker.js")) else { return false };
            let greeting = py.text("greeting").unwrap_or_default();
            r.typed("text/javascript", String::from_utf8_lossy(&script).replace("%GREETING_TEXT%", &greeting));
        }
        (SW, _) => return service_worker(py, name, r),
        _ => return false,
    }
    true
}

fn access_control(py: &Py, r: &mut Reply) {
    if let Some(origins) = py.bytes_text("ACAOrigin") {
        for origin in origins.split(',') {
            r.add("Access-Control-Allow-Origin", origin);
        }
    }
    for (key, field) in [("ACAHeaders", "Allow-Headers"), ("ACAMethods", "Allow-Methods"),
        ("ACACredentials", "Allow-Credentials"), ("ACEHeaders", "Expose-Headers")] {
        if let Some(value) = py.bytes_text(key) {
            r.set(&format!("Access-Control-{field}"), value);
        }
    }
}

/// Both image handlers carry their own PNG as adjacent base64 byte strings.
fn embedded_png(py: &Py, r: &mut Reply) {
    let data = (py.read)(py.path).and_then(|source| {
        let (_, start) = std::str::from_utf8(&source).ok()?.split_once("decodebytes(")?;
        let (literals, _) = start.split_once(')')?;
        let encoded = literals.split_whitespace().map(|s| s.strip_prefix("b\"")?.strip_suffix('"')).collect::<Option<String>>()?;
        let bytes = base64(&encoded);
        bytes.starts_with(b"\x89PNG\r\n\x1a\n").then_some(bytes)
    });
    match data {
        Some(bytes) => r.typed("image/png", bytes),
        None => r.fail(500, "missing PNG fixture"),
    }
}

fn fetch_access(py: &Py, r: &mut Reply) {
    r.set("X-ServiceWorker-ServerHeader", "SetInTheServer");
    access_control(py, r);
    let auth = py.auth().filter(|(user, _)| !user.is_empty());
    if py.has("AuthFail") || (py.has("Auth") && auth.is_none()) {
        r.status = 401;
        r.set("WWW-Authenticate", "Basic realm=\"Restricted\"");
        r.body = b"Authentication canceled".to_vec();
        return;
    }
    if py.has("PNGIMAGE") {
        return embedded_png(py, r);
    }
    if py.has("VIDEO") {
        let ext = if py.has("mp4") { "mp4" } else { "webm" };
        let Some(video) = (py.read)(&format!("media/movie_5.{ext}")) else {
            return r.fail(500, "missing video");
        };
        r.set("Content-Type", format!("video/{ext}"));
        if !py.has("PartialContent") {
            r.body = video;
            return;
        }
        let length = video.len();
        let Some(last) = length.checked_sub(1) else { return r.fail(500, "file is too small for range requests") };
        // Force a follow-up range request by returning a single byte for the initial open range.
        let range = py.header_or("range", "bytes=0-");
        let Some((start, end)) = byte_range(&range) else { return r.fail(416, "bad byte range") };
        let start = start.unwrap_or(0);
        let end = end.unwrap_or(if range == "bytes=0-" { 0 } else { last }).min(last);
        if start > end {
            return r.fail(416, "bad byte range");
        }
        r.status = 206;
        r.set("Accept-Ranges", "bytes");
        r.set("Content-Length", (end - start + 1).to_string());
        r.set("Content-Range", format!("bytes {start}-{end}/{length}"));
        r.body = video[start..=end].to_vec();
        return;
    }
    let quoted = |bytes: &[u8]| json_string(&bytes.iter().copied().map(char::from).collect::<String>());
    let mut get = Vec::new();
    let mut post = Vec::new();
    let mut files = Vec::new();
    for (name, value) in &py.query {
        get.push(format!("{}: {}", quoted(name), quoted(value)));
    }
    let mime = py.header_or("content-type", "");
    if mime.starts_with("multipart/form-data") || mime.starts_with("application/x-www-form-urlencoded") {
        for (name, value, file) in form_fields(&mime, &py.req.body) {
            if let Some((filename, kind)) = file {
                files.push(format!(r#"{{"key": {}, "name": {}, "type": {}, "error": 0, "size": {}, "content": {}}}"#,
                    quoted(&name), quoted(&filename), quoted(kind.as_deref().unwrap_or_default()), value.len(), quoted(&value)));
            } else {
                post.push(format!("{}: {}", quoted(&name), quoted(&value)));
            }
        }
    }
    let (user, password) = auth.unwrap_or_else(|| ("undefined".into(), "undefined".into()));
    let cookie = py.cookie("cookie").unwrap_or_else(|| "undefined".into());
    r.body = format!(r#"report( {{"jsonpResult": "success", "method": {}, "headers": {}, "body": {}, "files": [{}], "GET": {{{}}}, "POST": {{{}}}, "username": {}, "password": {}, "cookie": {}}} )"#,
        json_string(py.method()), fetch::headers_json(py), quoted(&py.req.body), files.join(", "), get.join(", "), post.join(", "),
        json_string(&user), json_string(&password), json_string(&cookie)).into_bytes();
}

fn now() -> Duration {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default()
}

fn no_cache(r: &mut Reply) {
    r.set("Cache-Control", "no-cache, must-revalidate");
    r.set("Pragma", "no-cache");
}

fn service_worker(py: &Py, name: &str, r: &mut Reply) -> bool {
    match name {
        "404.py" => r.fail(404, "Page not found"),
        "success.py" => {
            if let Some(origins) = py.bytes_text("ACAOrigin") {
                for origin in origins.split(',') {
                    r.add("Access-Control-Allow-Origin", origin);
                }
            }
            r.body = br#"{ "result": "success" }"#.to_vec();
        }
        "direct.py" => {
            let query = py.req.url.query().unwrap_or("");
            if query.contains("server_slow") {
                pause(200.0);
            }
            if query.contains("server_no_content") {
                r.status = 204;
                r.set("Content-Type", "text/plain");
            } else if query.contains("server_not_found") {
                r.fail(404, "Not Found");
            } else {
                r.typed("text/plain", format!("Network with {} request", py.method()));
            }
        }
        "echo-content.py" => return fetch_api(py, name, r),
        "fetch-access-control.py" => fetch_access(py, r),
        "fetch-with-body-worker.py" => {
            if py.req.body.is_empty() {
                r.status = 400;
                r.body = b"NO BODY".to_vec();
            } else {
                r.body = b"BODY".to_vec();
            }
        }
        "fetch-request-no-freshness-headers-script.py" => {
            r.set("ETag", "abc123");
            r.typed("text/javascript", "/* empty script */");
        }
        "server-timing.py" => {
            r.set("Content-Type", "image/png");
            r.set("Server-Timing", "metric;dur=123.4;desc=\"description\"");
            if py.has("tao") {
                r.set("Timing-Allow-Origin", "*");
            }
            if py.has("cors") {
                r.set("Access-Control-Allow-Origin", "*");
                r.set("Access-Control-Expose-Headers", "Server-Timing, Timing-Allow-Origin");
            }
            if let Some(location) = py.bytes_text("redirect") {
                redirect(r, &location);
            } else {
                embedded_png(py, r);
            }
        }
        "request-headers.py" => r.typed("application/json", fetch::headers_json(py)),
        "test-request-headers-worker.py" | "test-request-mode-worker.py" => {
            let path = format!("{SW}/{}.js", name.trim_end_matches(".py"));
            let Some(script) = (py.read)(&path) else { return false };
            r.set("ETag", "etag");
            r.typed("text/javascript", String::from_utf8_lossy(&script).replace("%UUID%", &uuid()).replace("%HEADERS%", &fetch::headers_json(py)));
        }
        "echo-cookie-worker.py" => {
            let Some(key) = py.get("key") else { return false };
            let count = py.count(key) + 1;
            let data = cookies::cookie_json(py, false);
            r.typed("text/javascript", format!("// {count}\nself.addEventListener('message', e => e.source.postMessage({data}));"));
        }
        "import-echo-cookie-worker-module.py" => {
            let Some(key) = py.text("key") else { return false };
            r.typed("text/javascript", format!("import {}", json_string(&format!("./echo-cookie-worker.py?key={key}"))));
        }
        "malformed-worker.py" => {
            let script = match py.req.url.query().unwrap_or("") {
                "parse-error" => "var foo = function() {;",
                "undefined-error" => "foo.bar = 42;",
                "uncaught-exception" => "throw new DOMException('AbortError');",
                "caught-exception" => "try { throw new Error; } catch(e) {}",
                "import-malformed-script" => "importScripts('malformed-worker.py?parse-error');",
                "import-no-such-script" => "importScripts('no-such-script.js');",
                "top-level-await" => "await Promise.resolve(1);",
                "instantiation-error" => "import nonexistent from './imported-module-script.js';",
                "instantiation-error-and-top-level-await" => "import nonexistent from './imported-module-script.js'; await Promise.resolve(1);",
                _ => return false,
            };
            r.typed(JS, script);
        }
        "import-mime-type-worker.py" => {
            let query = py.text("mime").map_or_else(String::new, |mime| format!("?mime={mime}"));
            r.typed(JS, format!("importScripts({});", json_string(&format!("./mime-type-worker.py{query}"))));
        }
        "import-scripts-get.py" => {
            let (Some(output), Some(message)) = (py.text("output"), py.text("msg")) else { return false };
            no_cache(r);
            r.typed(JS, format!("{output} = {};\n", json_string(&message)));
        }
        "import-scripts-version.py" => {
            pause(100.0);
            no_cache(r);
            r.typed(JS, format!("version = \"{}\";\n", now().as_secs_f64()));
        }
        "service-worker-header.py" => {
            let script = py.header("service-worker").as_deref() == Some("script");
            if (py.has("header") && !script) || (py.has("no-header") && script) {
                r.fail(400, "Bad Request");
            } else {
                no_cache(r);
                let import = py.text("import").map_or_else(String::new, |url| format!("importScripts({});", json_string(&url)));
                r.typed(JS, format!("/* This is a service worker script */\n{import}"));
            }
        }
        "navigation-redirect-scope1.py" | "navigation-redirect-scope2.py" | "navigation-redirect-out-scope.py" => {
            if let Some(location) = py.bytes_text("url") {
                redirect(r, &location);
            } else {
                if py.has("noLocationRedirect") {
                    r.status = 302;
                }
                r.typed("text/html", "<!DOCTYPE html><script>onmessage = e => parent.postMessage({id:e.data.id,result:location.href}, '*');</script>");
            }
        }
        "navigation-redirect-body.py" => {
            if py.method() == "POST" {
                redirect(r, "./navigation-redirect-body.py?redirect");
            } else {
                let mut path = py.url_path();
                if let Some(query) = py.req.url.query() {
                    path.push('?');
                    path.push_str(query);
                }
                r.typed("text/plain", path);
            }
        }
        "bytecheck-worker.py" | "bytecheck-worker-imported-script.py" => {
            let imported = name == "bytecheck-worker-imported-script.py";
            let timed = py.get(if imported { "imported" } else { "main" }) == Some(b"time");
            let version = if timed { now().as_secs_f64().to_string() } else { "default".into() };
            r.set("Cache-Control", "max-age=0");
            if imported {
                r.set("Access-Control-Allow-Origin", "*");
                r.typed(JS, format!("// {version}\n"));
            } else {
                let path = py.text("path").unwrap_or_default();
                let query = if py.get("imported") == Some(b"time") { "?imported=time" } else { "" };
                let url = json_string(&format!("{path}bytecheck-worker-imported-script.py{query}"));
                let script = if py.get("type") == Some(b"module") { format!("import {url};") } else { format!("importScripts({url});") };
                r.typed(JS, format!("// {version}\n{script}"));
            }
        }
        "soft-update-fetch-metadata.py" => update_metadata(py, r),
        "update-worker.py" => update_worker(py, r),
        "update-worker-from-file.py" | "update_shell.py" | "update-nocookie-worker.py" => {
            let (prefix, file) = if name == "update-worker-from-file.py" {
                let Some(key) = py.get("Key") else { return false };
                let field = match py.count(key) {
                    0 => "First",
                    1 => "Second",
                    _ => return false,
                };
                let Some(file) = py.text(field) else { return false };
                (String::new(), Some(file))
            } else {
                (format!("// {}\n", uuid()), if name == "update_shell.py" { py.text("filename") } else { None })
            };
            no_cache(r);
            r.typed(JS, prefix);
            if let Some(file) = file {
                let Some(script) = (py.read)(&format!("{SW}/{file}")) else { return false };
                r.body.extend(script);
            }
        }
        "update-during-installation-worker.py" => {
            r.set("Cache-Control", "max-age=0");
            r.typed(JS, format!("// {}\nimportScripts('update-during-installation-worker.js');", uuid()));
        }
        "update-registration-with-type.py" => {
            let (Some(key), Some(classic)) = (py.get("key"), py.get("classic_first")) else { return false };
            r.set("Pragma", "no-store");
            r.set("Cache-Control", "no-store");
            let script = if (py.count(key) % 2 == 0) == (classic == b"1") {
                "importScripts('./imported-classic-script.js'); self.onmessage = e => e.source.postMessage(imported);"
            } else {
                "import * as module from './imported-module-script.js'; self.onmessage = e => e.source.postMessage(module.imported);"
            };
            r.typed(JS, script);
        }
        "update-fetch-worker.py" | "mint-new-worker.py" => {
            no_cache(r);
            let mut script = format!("// {}\n", uuid());
            if name == "update-fetch-worker.py" {
                script.push_str("self.onfetch = e => e.respondWith(fetch(e.request));");
            } else {
                if py.has("skip-waiting") {
                    script.push_str("skipWaiting();");
                }
                script.push_str("onactivate = e => e.waitUntil(clients.claim());\n\
                    let resolveWait;\nconst wait = new Promise(resolve => resolveWait = resolve);\n\
                    onmessage = e => { if (e.data === 'wait') e.waitUntil(wait); if (e.data === 'go') resolveWait(); };");
            }
            r.typed(JS, script);
        }
        _ => return false,
    }
    true
}

fn update_metadata(py: &Py, r: &mut Reply) {
    let Some(token) = py.get("token") else { return r.fail(500, "missing token") };
    r.set("Cache-Control", "no-store");
    if py.has("get_records") {
        return r.typed("application/json", fetch::observations(py, py.url_path(), token));
    }
    let mut fields = vec![format!("\"url\": {}", json_string(&py.req.url.to_string()))];
    for name in ["service-worker", "sec-fetch-dest", "sec-fetch-mode", "sec-fetch-site"] {
        let value = py.header(name).map_or_else(|| "null".into(), |v| json_string(&v));
        fields.push(format!("\"{name}\": {value}"));
    }
    py.push(token, format!("{{{}}}", fields.join(", ")).into_bytes());
    let import = py.text("importtoken").unwrap_or_default();
    let url = json_string(&format!("./soft-update-fetch-metadata.py?token={import}&kind=imported"));
    let handler = "onfetch = e => { e.request; };\n";
    let script = match py.text("kind").as_deref() {
        Some("imported") => "// Imported script.\n".into(),
        Some("classic-with-import") => format!("importScripts({url});\n{handler}"),
        Some("module-with-import") => format!("import {url};\n{handler}"),
        _ => handler.into(),
    };
    r.typed("text/javascript", script);
}

fn update_worker(py: &Py, r: &mut Reply) {
    let (Some(key), Some(mode)) = (py.get("Key"), py.text("Mode")) else {
        return r.fail(500, "missing update key or mode");
    };
    let visit = py.count(key) + 1;
    let mode = if visit == 2 { mode.as_str() } else { "normal" };
    if mode == "not_found" {
        return r.fail(404, "Page not found");
    }
    no_cache(r);
    let extra = match mode {
        "redirect" => {
            r.status = 301;
            r.set("Location", py.bytes_text("Redirect").unwrap_or_else(|| "empty.js".into()));
            ""
        }
        "syntax_error" => "badsyntax(isbad;",
        "throw_install" => "addEventListener('install', () => { throw new Error('boom'); });",
        _ => "",
    };
    r.typed(if mode == "bad_mime_type" { "text/html" } else { JS }, format!("/* {visit} */ {extra}"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_net::Url;

    fn get(stash: &Stash, target: &str, headers: &[(&str, &str)]) -> RawHttpResponse {
        let url = Url::parse(&format!("https://localhost/{target}")).unwrap();
        let headers = headers.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
        let req = RawHttpRequest { method: "GET".into(), url, headers, body: Vec::new() };
        let path = req.url.path().trim_start_matches('/');
        let read = |file: &str| match file {
            "media/movie_5.webm" => Some(b"video".to_vec()),
            "service-workers/service-worker/resources/fetch-access-control.py" => Some(br#"decodebytes(b"iVBORw0K" b"Ggo=")"#.to_vec()),
            _ => None,
        };
        super::super::handle(stash, &req, path, 8443, &read, &mut Trickle::for_cts())
    }

    fn fields<'a>(res: &'a RawHttpResponse, name: &str) -> Vec<&'a str> {
        res.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).collect()
    }

    #[test]
    fn redirects_and_cookie_observation() {
        let stash = Stash::default();
        let base = get(&stash, "workers/baseurl/beta/importScripts.py", &[]);
        assert_eq!(base.status, 302);
        assert_eq!(fields(&base, "Location"), ["../gamma/importScripts.js"]);
        let res = get(&stash, "workers/same-site-cookies/resources/worker_redirect.py", &[]);
        assert_eq!(fields(&res, "Location"), ["/workers/same-site-cookies/resources/worker.py"]);
        assert_eq!(fields(&res, "Set-Cookie").len(), 3);
        let cookies = get(&stash, "workers/same-site-cookies/resources/get_cookies.py", &[("Cookie", "k=1")]);
        assert_eq!(cookies.body, br#"{"k": "1"}"#);
        let vary = get(&stash, "service-workers/cache-storage/resources/vary.py?vary=x", &[("Cookie", "vary-value-override=y")]);
        assert_eq!(fields(&vary, "Vary"), ["y"]);
        assert_eq!(get(&stash, "service-workers/cache-storage/resources/fetch-status.py?status=206", &[]).status, 206);
    }

    #[test]
    fn script_update_changes_only_second_response_per_key() {
        let stash = Stash::default();
        let update = |key| get(&stash, &format!("{SW}/update-worker.py?Mode=bad_mime_type&Key={key}"), &[]);
        assert_eq!(fields(&update("x"), "Content-Type"), [JS]);
        assert_eq!(fields(&update("x"), "Content-Type"), ["text/html"]);
        assert_eq!(fields(&update("y"), "Content-Type"), [JS]);
        assert_eq!(fields(&update("x"), "Content-Type"), [JS]);
        let header = format!("{SW}/service-worker-header.py?header");
        assert_eq!(get(&stash, &header, &[]).status, 400);
        assert_eq!(get(&stash, &header, &[("Service-Worker", "script")]).status, 200);
        assert!(fields(&get(&stash, &format!("{SW}/mime-type-worker.py"), &[]), "Content-Type").is_empty());
    }

    #[test]
    fn update_metadata_keeps_records_and_distinguishes_absent_headers() {
        let stash = Stash::default();
        let script = format!("{SW}/soft-update-fetch-metadata.py?token=key&kind=module-with-import&importtoken=other");
        let res = get(&stash, &script, &[("Service-Worker", "script"), ("Sec-Fetch-Dest", "serviceworker")]);
        assert!(std::str::from_utf8(&res.body).unwrap().starts_with("import \"./soft-update-fetch-metadata.py?token=other&kind=imported\";"));
        let read = || get(&stash, &format!("{script}&get_records"), &[]).body;
        let records = read();
        assert_eq!(read(), records);
        let data = parse_json(std::str::from_utf8(&records).unwrap()).unwrap();
        let list = data.as_arr().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].get("sec-fetch-dest").and_then(Json::as_str), Some("serviceworker"));
        assert!(matches!(list[0].get("sec-fetch-site"), Some(Json::Null)));
    }

    #[test]
    fn cors_report_and_partial_video_are_request_dependent() {
        let stash = Stash::default();
        let fetch = |query, headers| get(&stash, &format!("{SW}/fetch-access-control.py?{query}"), headers);
        let res = fetch("ACAOrigin=a,b&Auth", &[]);
        assert_eq!(res.status, 401);
        assert_eq!(fields(&res, "Access-Control-Allow-Origin"), ["a", "b"]);
        let res = fetch("Auth", &[("Authorization", "Basic dTpw"), ("Cookie", "cookie=value")]);
        let text = std::str::from_utf8(&res.body).unwrap();
        let report = parse_json(text.strip_prefix("report( ").unwrap().strip_suffix(" )").unwrap()).unwrap();
        assert_eq!(report.get("username").and_then(Json::as_str), Some("u"));
        assert_eq!(report.get("cookie").and_then(Json::as_str), Some("value"));
        assert_eq!(fetch("PNGIMAGE", &[]).body, b"\x89PNG\r\n\x1a\n");
        assert_eq!(fetch("VIDEO&PartialContent", &[]).body, b"v");
        let res = fetch("VIDEO&PartialContent", &[("Range", "bytes=1-3")]);
        assert_eq!(res.status, 206);
        assert_eq!(fields(&res, "Content-Range"), ["bytes 1-3/5"]);
        assert_eq!(res.body, b"ide");
    }
}
