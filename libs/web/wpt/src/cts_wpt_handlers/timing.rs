//! Navigation and resource timing fixtures. Keep the timing opt-in independent of CORS.

use super::*;

const TAO: &str = "Timing-Allow-Origin";
const ACAO: &str = "Access-Control-Allow-Origin";

pub(super) fn handle(py: &Py, r: &mut Reply, trickle: &mut Trickle) -> bool {
    let field = |r: &mut Reply, name, key| {
        if let Some(value) = py.bytes_text(key) {
            r.set(name, value);
        }
    };
    match py.path {
        "navigation-timing/resources/redirect-tao.py" => {
            redirect_to_location(py, r);
            field(r, TAO, "tao");
        }
        "navigation-timing/resources/navigation_type_post_back.py" => {
            r.typed("text/html", r#"<!doctype html><body><a href="blank_page_green.html">navigate away</a>."#);
        }
        "navigation-timing/resources/respond-slowly.py" => {
            r.typed("text/html", r#"<script>
const entry = performance.getEntriesByType("navigation")[0];
const times = [];
function record() { times.push(entry.responseEnd, entry.duration); }
record();
function loaded() {
    record();
    setTimeout(() => { record(); parent.postMessage(times, "*"); }, 0);
}
</script><body onload="loaded()">"#);
            let chunk = b"1234567890";
            trickle.chunk(Duration::ZERO, r.body.len() + chunk.len());
            trickle.fixed_chunks(Duration::from_millis(10), chunk.len());
            r.body.extend(chunk.repeat(100));
        }
        "resource-timing/SyntheticResponse.py" => return synthetic(py, r, trickle),
        "element-timing/resources/multiple-redirects.py" => element_redirect(py, r),
        "resource-timing/resources/header-delay.py" | "resource-timing/resources/header-delay.h2.py" => {
            let Some(ms) = py.number::<u64>("delay") else { return false };
            header_delay(py, r, trickle, delay(ms as f64));
        }
        "resource-timing/resources/resource-timing-content-length.py" => {
            let (Some(content), Some(length)) = (py.get("content"), py.get("length")) else { return false };
            let mut head = vec![b"HTTP/1.1 200 OK".as_slice(), b"Content-Type: text/plain;charset=UTF-8", b"Connection: close"];
            let field;
            if length != b"none" {
                let value = match length {
                    b"auto" => content.len().to_string(),
                    bytes if bytes.iter().all(u8::is_ascii_digit) => String::from_utf8_lossy(bytes).into_owned(),
                    _ => return false,
                };
                field = format!("Content-Length:{value}");
                head.push(field.as_bytes());
            }
            raw(r, &head, content);
        }
        "resource-timing/resources/cors-ahem.py" => {
            if py.header("if-none-match").as_deref() == Some("123abc") {
                r.status = 304;
                r.set("X-HTTP-STATUS", "304");
            } else {
                py.asset(r, "font/truetype", "fonts/Ahem.ttf");
                if r.status == 200 {
                    r.set("Cache-Control", "public, max-age=86400");
                    r.set("ETag", "123abc");
                    r.set(ACAO, "*");
                    r.set(TAO, "*");
                }
            }
        }
        "resource-timing/resources/TAOResponse.py" => tao_response(py, r),
        "resource-timing/resources/multi_redirect.py" => multi_redirect(py, r),
        "resource-timing/resources/redirect-without-location.py" => r.status = 302,
        "resource-timing/resources/redirect-cors.py" | "resource-timing/resources/cacheable-and-validated.py" => {
            let redirect = py.path.ends_with("/redirect-cors.py");
            if redirect {
                field(r, ACAO, "allow_origin");
                field(r, TAO, "timing_allow_origin");
            } else {
                if let Some(origin) = py.header("origin") {
                    r.set(ACAO, origin);
                }
                if py.get("timing_allow_origin").is_some_and(|v| !v.is_empty()) {
                    field(r, TAO, "timing_allow_origin");
                }
                r.set("Cache-Control", "max-age=60");
                r.set("ETag", "assdfsdfe");
            }
            if py.method() == "OPTIONS" {
                r.status = 204;
                for (request, allow) in [("Access-Control-Request-Method", "Access-Control-Allow-Methods"),
                                         ("Access-Control-Request-Headers", "Access-Control-Allow-Headers")] {
                    if let Some(value) = py.header(request).filter(|v| !v.is_empty()) {
                        r.set(allow, value);
                    }
                }
            } else if redirect {
                r.status = 302;
                field(r, "Location", "location");
            } else if py.header("cache-control").is_some() {
                r.status = 304;
                r.reason = Some("NotModified".into());
            } else {
                r.body = py.get("content").unwrap_or_default().into();
            }
        }
        "resource-timing/resources/fake_responses.py" => {
            r.set(ACAO, "*");
            if py.method() == "OPTIONS" {
                r.status = 204;
                r.set("Access-Control-Allow-Headers", "*");
                return true;
            }
            r.set(TAO, "*");
            let matched = conditional(py, r);
            if let Some(location) = py.bytes_text("redirect").filter(|s| !s.is_empty()) {
                r.status = 302;
                r.reason = Some("Moved".into());
                r.set("Location", location);
            } else if let Some(url) = py.text("url").filter(|s| !s.is_empty()) {
                let name = url.split('?').next().unwrap_or_default();
                py.asset(r, "text/javascript", &format!("resource-timing/resources/{name}"));
            } else if matched {
                r.status = 304;
                r.reason = Some("SUPERCOOL".into());
            } else {
                r.typed("text/plain", "MAYBE NOT");
            }
        }
        "resource-timing/resources/content-type.py" | "resource-timing/resources/status-code.py" => {
            r.status = py.status("status", 200);
            if py.path.ends_with("/status-code.py") {
                r.reason = Some(String::new());
            } else {
                field(r, "Content-Type", "content_type");
            }
            field(r, ACAO, "allow_origin");
            field(r, TAO, "tao_value");
        }
        "resource-timing/resources/compressed-data.py" => {
            r.set("Content-Type", "text/plain");
            field(r, ACAO, "allow_origin");
            field(r, "Content-Encoding", "content_encoding");
            let key = match py.get("content_encoding") {
                Some(b"dcb") => "dcb_data",
                Some(b"dcz") => "dcz_data",
                _ => return true,
            };
            let Some(bytes) = fetch::encoded_bytes(py, key) else { return false };
            r.body = bytes;
        }
        "resource-timing/resources/compressed-js.py" | "resource-timing/resources/content-encoding-headers.py" => {
            field(r, "Content-Encoding", "content_encoding");
            py.asset(r, "text/javascript", "resource-timing/resources/dummy.js");
            if py.path.ends_with("/compressed-js.py") && r.status == 200 {
                field(r, ACAO, "allow_origin");
                match py.get("content_encoding") {
                    Some(b"gzip") | Some(b"unrecognizedname") => r.body = makepad_fast_inflate::gzip_compress(&r.body, 9),
                    Some(b"deflate") => r.body = makepad_fast_inflate::zlib_compress(&r.body, 6),
                    Some(b"identity") => {}
                    _ => r.body.clear(),
                }
            }
        }
        "resource-timing/resources/gzip_xml.py" => {
            py.asset(r, "text/plain", "resource-timing/resources/resource_timing_test0.xml");
            if r.status == 200 {
                field(r, ACAO, "allow_origin");
                r.set("Content-Encoding", "gzip");
                r.body = makepad_fast_inflate::gzip_compress(&r.body, 9);
            }
        }
        "resource-timing/resources/preflight.py" => {
            r.set(ACAO, "*");
            r.set(TAO, "*");
            r.set("Access-Control-Max-Age", "0");
            if py.method() == "OPTIONS" {
                r.set("Access-Control-Allow-Headers", "X-Require-Preflight");
            }
        }
        "resource-timing/resources/empty.py" => r.set("Content-Type", "text/plain"),
        "resource-timing/resources/eventsource.py" => r.set("Content-Type", "text/event-stream"),
        "resource-timing/resources/delay-css.py" => {
            trickle.before_headers(delay(py.number("delay").unwrap_or(1000.0)));
            r.typed("text/css", "/* */");
        }
        _ => return false,
    }
    true
}

/// CTS carries H2 test origins over HTTP/1, omitting the HTTP/1 reason phrase.
fn header_delay(py: &Py, r: &mut Reply, trickle: &mut Trickle, interval: Duration) {
    let h2 = py.path.ends_with(".h2.py");
    let mut send = |code: u16, reason: &str, headers: &str, body: &str| {
        let phrase = if h2 { "" } else { reason };
        let data = format!("HTTP/1.1 {code} {phrase}\r\n{headers}\r\n{body}");
        trickle.chunk(interval, data.len());
        r.body.extend_from_slice(data.as_bytes());
    };
    r.status = RAW;
    if py.has("with100") {
        send(100, "Continue", "", "");
    }
    if py.has("with103") {
        let link = if h2 { "" } else { "Link: <resources/empty.js>;rel=preload;as=script\r\n" };
        send(103, "Early Hints", link, "");
    }
    let tao = if py.has("tao") { "Timing-Allow-Origin: *\r\n" } else { "" };
    send(200, "OK", &format!("{tao}Content-Type: text/plain\r\nAccess-Control-Allow-Origin: *\r\n"), "Hello World");
}

fn element_redirect(py: &Py, r: &mut Reply) {
    let (Some(count), Some(target)) = (py.number::<u64>("redirect_count"), py.bytes_text("final_resource"))
        else { return r.fail(500, "missing redirect parameter") };
    let step = py.number::<u64>("step").unwrap_or(1);
    if step == 0 || step > count {
        return r.fail(500, "invalid redirect step");
    }
    if let Some(value) = py.bytes_text(&format!("tao{step}")).filter(|v| !v.is_empty()) {
        r.set(TAO, value);
    }
    let origin = py.bytes_text(&format!("origin{step}")).unwrap_or_default();
    let next = if step == count {
        format!("{origin}{target}")
    } else {
        // Only visit supplied parameters, regardless of the requested chain length.
        let mut next = format!("{origin}/{}?redirect_count={count}&final_resource={target}", py.path);
        for (key, value) in &py.query {
            let Some(index) = key.strip_prefix(b"tao").or_else(|| key.strip_prefix(b"origin")) else { continue };
            let Ok(index) = std::str::from_utf8(index).unwrap_or("").parse::<u64>() else { continue };
            if (1..=count).contains(&index) {
                next.push('&');
                next.extend(key.iter().copied().map(char::from));
                next.push('=');
                next.extend(value.iter().copied().map(char::from));
            }
        }
        format!("{next}&step={}", step + 1)
    };
    r.status = 302;
    r.set("Location", next);
}

fn tao_response(py: &Py, r: &mut Reply) {
    let origin = py.header("origin");
    if let Some(origin) = &origin {
        r.set(ACAO, origin);
    }
    let Some(tao) = py.bytes_text("tao") else { return r.fail(500, "missing tao") };
    let origin = origin.as_deref();
    match tao.as_str() {
        "null" | "Null" => r.set(TAO, &tao),
        "wildcard" => r.set(TAO, "*"),
        "multi_wildcard" | "match_wildcard" => {
            r.set(TAO, if tao == "multi_wildcard" { "*" } else { "fake" });
            r.add(TAO, "*");
        }
        "origin" | "space" | "multi" | "match_origin" | "uppercase" => {
            let Some(origin) = origin else { return r.fail(500, "missing origin") };
            r.set(TAO, origin);
            match tao.as_str() {
                "multi" => r.add(TAO, "*"),
                "match_origin" => r.add(TAO, "fake"),
                "space" => r.set(TAO, format!("{origin} *")),
                "uppercase" => r.set(TAO, origin.to_ascii_uppercase()),
                _ => {}
            }
        }
        _ if tao.starts_with("origin_port_") => {
            let Some(origin) = origin else { return r.fail(500, "missing origin") };
            let port = &tao["origin_port_".len()..];
            let host = origin.split(':').take(2).collect::<Vec<_>>().join(":");
            r.set(TAO, format!("{host}:{port}"));
        }
        _ => {}
    }
    if py.get("img").is_some_and(|v| !v.is_empty()) {
        py.asset(r, "image/png", "resource-timing/resources/blue.png");
    } else {
        r.typed("text/plain", "TEST");
    }
}

fn multi_redirect(py: &Py, r: &mut Reply) {
    let (Some(page), Some(cross), Some(target)) = (py.bytes_text("page_origin"), py.bytes_text("cross_origin"), py.text("final_resource"))
        else { return r.fail(500, "missing redirect parameter") };
    let step = py.number::<i32>("step").unwrap_or(1);
    let remaining = py.number::<i64>("tao_steps").unwrap_or(0);
    let value = py.bytes_text("tao_value").unwrap_or_else(|| "*".into());
    if remaining > 0 {
        r.set(TAO, &value);
    }
    r.status = 302;
    if matches!(step, 1 | 2) {
        let next = if step == 1 { &cross } else { &page };
        // urllib.parse.quote preserves slashes and escapes spaces as %20.
        let mut quoted = String::new();
        form_encode(&target, &mut quoted);
        let quoted = quoted.replace("%2F", "/").replace('+', "%20");
        r.set("Location", format!("{next}/{}?page_origin={page}&cross_origin={cross}&final_resource={quoted}&tao_value={value}&tao_steps={}&step={}",
            py.path, remaining.saturating_sub(1), step + 1));
    } else {
        r.set("Location", format!("{page}{target}"));
    }
}

/// Ordered resource-timing-level1 commands, with delays before and between sends.
fn synthetic(py: &Py, r: &mut Reply, trickle: &mut Trickle) -> bool {
    use crate::runner::percent_decode;
    let mut pending = Duration::ZERO;
    let mut sent = false;
    let mut final_status = false;
    for arg in py.req.url.query().unwrap_or_default().split('&') {
        if arg.starts_with("ignored") {
            continue;
        } else if let Some(ms) = arg.strip_suffix("ms").and_then(|v| v.parse::<f64>().ok()) {
            // The upstream helper adds 15 ms to avoid undersleeping the requested interval.
            if !sent && r.status != RAW {
                trickle.before_headers(delay(ms + 15.0));
            } else {
                pending = (pending + delay(ms + 15.0)).min(MAX_PAUSE);
            }
        } else if let Some(location) = arg.strip_prefix("redirect:").filter(|_| r.status != RAW) {
            r.status = 302;
            r.reason = Some("WEBPERF MARKETING".into());
            r.set("Location", percent_decode(location));
            r.body = b"TEST".to_vec();
            return true;
        } else if let Some(mime) = arg.strip_prefix("mime:").filter(|_| !sent) {
            r.add("Content-Type", percent_decode(mime));
        } else if let Some(text) = arg.strip_prefix("send:") {
            let start = r.body.len();
            if !sent && r.status == RAW {
                if !final_status {
                    r.body.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
                }
                for (name, value) in &r.headers {
                    if !makepad_web_net::is_valid_header_value(value) {
                        return false;
                    }
                    r.body.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
                }
                r.body.extend_from_slice(b"\r\n");
            }
            let text = percent_decode(text);
            r.body.extend_from_slice(text.as_bytes());
            trickle.chunk(pending, r.body.len() - start);
            sent = true;
            pending = Duration::ZERO;
        } else if let Some(value) = arg.strip_prefix("status:") {
            let Ok(code @ 100..=599) = percent_decode(value).parse::<u16>() else { return false };
            r.status = RAW;
            final_status = code >= 200;
            let reason = match code { 100 => "Continue", 103 => "Early Hints", 200 => "OK", _ => "" };
            let end = if final_status { "\r\n" } else { "\r\n\r\n" };
            let line = format!("HTTP/1.1 {code} {reason}{end}");
            trickle.chunk(pending, line.len());
            r.body.extend_from_slice(line.as_bytes());
            pending = Duration::ZERO;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_net::Url;

    fn request(method: &str, target: &str, trickle: &mut Trickle) -> RawHttpResponse {
        let url = Url::parse(target).unwrap();
        let headers = vec![("Origin".into(), "https://a.test:8080".into()), ("Access-Control-Request-Method".into(), "PUT".into())];
        let req = RawHttpRequest { method: method.into(), url, headers, body: vec![] };
        super::super::handle(&Stash::default(), &req, req.url.path().trim_start_matches('/'), 8443, &|_| None, trickle)
    }

    #[test]
    fn timing_redirects_opt_in_per_hop() {
        let get = |url: &str| request("GET", url, &mut Trickle::for_cts());
        let mut url = "https://a.test/resource-timing/resources/multi_redirect.py?page_origin=https://a.test&cross_origin=https://b.test\
            &final_resource=/end%3Fx%3D1%26y%3D2&tao_steps=2".to_owned();
        for (next, allow) in [("https://b.test/", true), ("https://a.test/", true), ("https://a.test/end", false)] {
            let response = get(&url);
            assert_eq!(response.status, 302);
            assert_eq!(response.headers.contains(&(TAO.into(), "*".into())), allow);
            url = response.headers.into_iter().find(|(k, _)| k == "Location").unwrap().1.into();
            assert!(url.starts_with(next));
        }
        assert_eq!(url, "https://a.test/end?x=1&y=2");
        let tao = get("https://b.test/resource-timing/resources/TAOResponse.py?tao=match_origin");
        assert_eq!(tao.headers.iter().filter(|(k, _)| k == TAO).map(|(_, v)| v.as_str()).collect::<Vec<_>>(), ["https://a.test:8080", "fake"]);
        let options = request("OPTIONS", "https://b.test/resource-timing/resources/redirect-cors.py?location=/end", &mut Trickle::for_cts());
        assert_eq!(options.status, 204);
        assert_eq!(options.headers, [("Access-Control-Allow-Methods".into(), "PUT".into())]);
    }

    #[test]
    fn timing_interim_and_split_headers_are_paced() {
        let mut trickle = Trickle::for_cts();
        let res = request("GET", "https://a.test/resource-timing/resources/header-delay.py?delay=17&with100&with103&tao", &mut trickle);
        assert_eq!(res.status, RAW);
        let mut body = Vec::new();
        let mut delays = Vec::new();
        trickle.write(&res.body, &mut body, |d| delays.push(d)).unwrap();
        assert_eq!(delays, [Duration::from_millis(17); 3]);
        let body = String::from_utf8(body).unwrap();
        assert!(body.starts_with("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nLink: "));
        assert!(body.contains("\r\n\r\nHTTP/1.1 200 OK\r\nTiming-Allow-Origin: *\r\n"));
        assert!(body.ends_with("\r\n\r\nHello World"));

        let mut trickle = Trickle::for_cts();
        let res = request("GET", "https://a.test/resource-timing/SyntheticResponse.py?status:200&flush&25ms&mime:text/plain&send:ok", &mut trickle);
        assert_eq!(res.status, RAW);
        let mut body = Vec::new();
        delays.clear();
        trickle.write(&res.body, &mut body, |d| delays.push(d)).unwrap();
        assert_eq!(delays, [Duration::from_millis(40)]);
        assert_eq!(body, b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\nok");
    }

    #[test]
    fn timing_length_is_independent_of_sent_bytes() {
        let url = "https://a.test/resource-timing/resources/resource-timing-content-length.py?content=abc%FF&length=";
        for (length, expected) in [("none", ""), ("auto", "Content-Length:4\r\n"), ("1", "Content-Length:1\r\n")] {
            let res = request("GET", &format!("{url}{length}"), &mut Trickle::for_cts());
            assert_eq!(res.status, RAW);
            assert!(res.body.ends_with(&[format!("Connection: close\r\n{expected}\r\n").as_bytes(), b"abc\xff"].concat()));
        }
    }

    #[test]
    fn timing_body_writes_are_paced() {
        let mut trickle = Trickle::for_cts();
        let res = request("GET", "https://a.test/resource-timing/SyntheticResponse.py?mime=text/plain&send:a+b&25ms&send:%26", &mut trickle);
        let mut body = Vec::new();
        let mut delays = Vec::new();
        trickle.write(&res.body, &mut body, |d| delays.push(d)).unwrap();
        assert_eq!(body, b"a+b&");
        assert_eq!(delays, [Duration::from_millis(40)]);
    }
}
