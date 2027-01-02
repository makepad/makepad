use super::*;

const HINTS: &[&str] = &[
    "device-memory", "dpr", "viewport-width", "rtt", "downlink", "ect", "sec-ch-ua",
    "sec-ch-ua-arch", "sec-ch-ua-platform", "sec-ch-ua-model", "sec-ch-ua-mobile",
    "sec-ch-ua-full-version", "sec-ch-ua-platform-version", "sec-ch-prefers-color-scheme",
    "sec-ch-prefers-reduced-motion", "sec-ch-ua-bitness", "sec-ch-viewport-height",
    "sec-ch-device-memory", "sec-ch-dpr", "sec-ch-viewport-width", "sec-ch-ua-full-version-list",
    "sec-ch-ua-wow64", "sec-ch-prefers-reduced-transparency",
];
const MEMORY: &str = "sec-ch-device-memory,device-memory";

fn script_value(value: &str) -> String {
    json_string(value).replace('<', "\\u003c")
}

pub(super) fn handle(py: &Py, r: &mut Reply) -> bool {
    let received = |r: &mut Reply, name: &str, field: &str| {
        if let Some(value) = py.header(name) {
            r.set(&format!("{field}-received"), value);
        }
    };
    let memory = py.header("sec-ch-device-memory").is_some();
    let legacy = py.header("device-memory").is_some();
    let both = if memory && legacy { "PASS" } else { "FAIL" };
    match py.path {
        "client-hints/accept-ch-stickiness/resources/do-expect-received.py"
        | "client-hints/accept-ch-stickiness/resources/do-not-expect-received.py"
        | "client-hints/accept-ch-stickiness/resources/expect-received.py" => {
            let result = if py.path.ends_with("/do-not-expect-received.py") {
                if memory || legacy { "FAIL" } else { "PASS" }
            } else if py.path.ends_with("/do-expect-received.py") {
                both
            } else if !memory {
                "DEVICE-MEMORY"
            } else if !legacy {
                "DEVICE-MEMORY-DEPRECATED"
            } else if py.header("sec-ch-ua").is_none() {
                "UA"
            } else if py.header("sec-ch-ua-mobile").is_none() {
                "MOBILE"
            } else if py.header("sec-ch-ua-platform").is_none() {
                "PLATFORM"
            } else {
                "PASS"
            };
            r.set("Access-Control-Allow-Origin", "*");
            r.typed("text/html", format!(r#"<script>(window.opener || window.parent).postMessage("{result}", "*");</script>"#));
            return true;
        }
        "client-hints/accept-ch-stickiness/resources/accept-ch-and-redir.py" => {
            r.status = 301;
            r.set("Location", py.bytes_text("url").unwrap_or_default());
            r.set("Accept-CH", "sec-ch-device-memory, device-memory, Sec-CH-DPR, DPR");
            return true;
        }
        "client-hints/clear-site-data/resources/check-client-hints.py" => {
            let result = if memory { "HadDeviceMemory" } else { "MissingDeviceMemory" };
            r.typed("text/html", format!(r#"<script>window.opener.postMessage("{result}", "*");</script>"#));
            return true;
        }
        "client-hints/clear-site-data/resources/clear-site-data-iframe.sub.py" => {
            let target = py.text("target").unwrap_or_else(|| "*".into());
            let target = target.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;");
            r.typed("text/html", format!(r#"<iframe src="https://{{{{hosts[][]}}}}:{{{{ports[https][0]}}}}/client-hints/clear-site-data/resources/clear-site-data.py?{target}"></iframe>"#));
            return true;
        }
        "client-hints/clear-site-data/resources/clear-site-data.py" => {
            let target = py.bytes_text("target").unwrap_or_else(|| "*".into());
            r.set("Clear-Site-Data", format!("\"{target}\""));
            r.typed("text/html", r#"<script>window.onload = () => {
                window.top.location.href = "/client-hints/clear-site-data/resources/check-client-hints.py";
            };</script>"#);
            return true;
        }
        "client-hints/critical-ch/resources/redirect-critical-hint.py" => {
            let Some(location) = py.bytes_text("location") else { return false };
            r.status = 302;
            r.set("Location", location);
            r.set("Access-Control-Allow-Origin", "*");
            if py.has("critical") {
                r.set("Accept-CH", "sec-ch-dpr,dpr");
                r.set("Critical-CH", "sec-ch-dpr,dpr");
            }
            return true;
        }
        "client-hints/critical-ch/resources/echo-critical-hint.py" => {
            let critical = if py.has("mismatch") { "sec-ch-viewport-width,viewport-width" } else { MEMORY };
            for (field, hints) in [("Accept-CH", MEMORY), ("Critical-CH", critical)] {
                if py.has("multiple") {
                    for hint in hints.split(',') {
                        r.add(field, hint);
                    }
                } else {
                    r.set(field, hints);
                }
            }
            let mut result = py.get("token").map_or_else(|| both.to_owned(), |key| (py.count(key) + 1).to_string());
            if py.header("sec-ch-viewport-width").is_some() && py.header("viewport-width").is_some() {
                result = "MISMATCH".into();
            }
            r.set("Cache-Control", "no-store");
            r.typed("text/html; charset=UTF-8", format!(r#"<script>fetch('clear-client-hints.html').finally(() =>
                (window.opener || window.top).postMessage('{result}', '*'))</script>"#));
        }
        "client-hints/service-workers/critical-ch/echo-hint-in-html.py"
        | "client-hints/service-workers/resources/echo-hint-in-html.py" => {
            if py.path.contains("/critical-ch/") {
                r.set("Accept-CH", MEMORY);
                r.set("Critical-CH", MEMORY);
            }
            r.set("Cache-Control", "no-store");
            r.typed("text/html; charset=UTF-8", both);
        }
        "client-hints/inner-delegation/resources/was-sec-ch-device-memory-received.py" => {
            if !memory {
                r.status = 400;
            }
        }
        "client-hints/resources/stale-echo-client-hints.py" => {
            stale_hints(py, r);
            return true;
        }
        "client-hints/resources/expect-client-hints-headers-iframe.py" => {
            let mut result = "PASS".to_owned();
            for &name in HINTS {
                let Some(expected) = py.get(name) else { return false };
                let expected = expected == b"true";
                let value = py.header(name);
                if expected != value.as_ref().is_some_and(|s| !s.is_empty()) {
                    let want = if expected { "True" } else { "False" };
                    result = format!("FAIL {name} {want} {}", value.as_deref().unwrap_or("None"));
                    break;
                }
            }
            r.set("Access-Control-Allow-Origin", "*");
            r.typed("text/html", format!("<script>window.parent.postMessage({}, '*');</script>", script_value(&result)));
            return true;
        }
        "client-hints/resources/viewport.py" | "client-hints/resources/viewport-frame.py" => {
            let width = py.header("sec-ch-viewport-width");
            let height = py.header("sec-ch-viewport-height");
            let body = if py.path.ends_with("/viewport.py") {
                width.zip(height).map_or_else(|| "FAIL".into(), |(w, h)| format!("{w},{h}"))
            } else {
                let w = script_value(width.as_deref().unwrap_or("FAIL"));
                let h = script_value(height.as_deref().unwrap_or("FAIL"));
                format!("<script>(window.opener || window.parent).postMessage({{ viewportWidth: {w}, viewportHeight: {h} }}, '*');</script>")
            };
            r.set("Access-Control-Allow-Origin", "*");
            r.typed("text/html", body);
            return true;
        }
        "client-hints/resources/2x3-svg-scaled-by-sec-ch-width.py" => {
            let (width, height) = if let Some(value) = py.header("sec-ch-width") {
                let Ok(n) = value.trim().parse::<i64>() else { return false };
                (2 * i128::from(n), 3 * i128::from(n))
            } else {
                (1, 1)
            };
            r.typed("image/svg+xml", format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}"><rect width="100%" height="100%" fill="green"/></svg>"#));
            return true;
        }
        "client-hints/resources/script-set-dpr-header.py" => {
            r.typed("text/javascript", format!("dprHeader = {};", script_value(&py.header_or("sec-ch-dpr", ""))));
            return true;
        }
        "client-hints/resources/sec-ch-ua.py" => {
            let ua = py.header_or("sec-ch-ua", "");
            let text = ua.replace('&', "&amp;").replace('<', "&lt;");
            r.typed("text/html", format!("<script>window.opener.postMessage({{ header: {} }}, '*');</script>Sec-CH-UA: {text}", script_value(&ua)));
            return true;
        }
        "client-hints/resources/echo-ua-client-hints-received.py" => {
            for name in ["sec-ch-ua", "sec-ch-ua-arch", "sec-ch-ua-platform", "sec-ch-ua-platform-version",
                "sec-ch-ua-model", "sec-ch-ua-full-version", "sec-ch-ua-full-version-list", "sec-ch-ua-wow64"] {
                received(r, name, name);
            }
        }
        "client-hints/resources/echo-client-hints-received.py" | "client-hints/accept-ch-stickiness/resources/echo-client-hints-received.py" => {
            received(r, "sec-ch-device-memory", "device-memory");
            received(r, "device-memory", "device-memory-deprecated");
            if py.path.starts_with("client-hints/resources/") {
                for name in ["dpr", "viewport-width", "viewport-height", "prefers-color-scheme", "prefers-reduced-motion", "prefers-reduced-transparency"] {
                    received(r, &format!("sec-ch-{name}"), name);
                }
                received(r, "sec-ch-ua-mobile", "mobile");
                received(r, "dpr", "dpr-deprecated");
                received(r, "viewport-width", "viewport-width-deprecated");
                for name in ["rtt", "downlink", "ect"] {
                    received(r, name, name);
                }
            }
        }
        _ => return false,
    }
    r.set("Access-Control-Allow-Origin", "*");
    r.set("Access-Control-Allow-Headers", "*");
    r.set("Access-Control-Expose-Headers", "*");
    true
}

fn stale_hints(py: &Py, r: &mut Reply) {
    let Some(token) = py.get("token") else { return r.fail(500, "missing token") };
    let query = py.has("query");
    let fields = HINTS.iter().copied().chain(["width", "sec-ch-width"])
        .filter_map(|name| py.header(name).map(|value| (name.into(), value.into()))).collect::<Headers>();
    for (name, value) in &fields {
        // The WPT client looks for this spelling.
        r.set(&format!("{name}-recieved"), value);
    }
    let key = (py.url_path(), token.to_vec());
    let (count, previous) = {
        let mut stash = py.stash.0.lock().unwrap_or_else(|e| e.into_inner());
        let (mut count, previous) = match stash.remove(&key) {
            Some(Stored::ClientHints { count, fields }) => (count, fields),
            _ => (0, Vec::new()),
        };
        if !query {
            count += 1;
        }
        if !query || count < 2 {
            stash.insert(key, Stored::ClientHints { count, fields });
        }
        (count, previous)
    };
    for (name, value) in previous {
        r.set(&format!("{name}-previous"), value);
    }
    if query {
        r.set("Count", count.to_string());
    } else {
        let id: String = crate::http_sub::uuid().chars().filter(char::is_ascii_alphanumeric).take(20).collect();
        r.set("Unique-Id", &id);
        r.set("Cache-Control", "private, max-age=0, stale-while-revalidate=60");
        r.typed("text/html", format!("report('{id}')"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_net::Url;

    fn request(stash: &Stash, target: &str, headers: &[(&str, &str)]) -> RawHttpResponse {
        let url = Url::parse(&format!("https://a.test/client-hints/{target}")).unwrap();
        let headers = headers.iter().map(|&(k, v)| (k.into(), v.into())).collect();
        let req = RawHttpRequest { method: "GET".into(), url, headers, body: vec![] };
        super::super::handle(stash, &req, req.url.path().trim_start_matches('/'), 8443, &|_| None, &mut Trickle::for_cts())
    }

    #[test]
    fn critical_hints_count_requests_and_check_both_fields() {
        let stash = Stash::default();
        let target = "critical-ch/resources/echo-critical-hint.py?multiple&mismatch&token=t";
        for expected in ["'1'", "'2'"] {
            let response = request(&stash, target, &[]);
            assert!(String::from_utf8_lossy(&response.body).contains(expected));
            assert!(response.headers.contains(&("Critical-CH".into(), "viewport-width".into())));
            assert!(response.headers.contains(&("Accept-CH".into(), "sec-ch-device-memory".into())));
        }
        let check = "accept-ch-stickiness/resources/do-expect-received.py";
        let headers = [("Device-Memory", "4"), ("Sec-CH-Device-Memory", "4")];
        assert!(String::from_utf8_lossy(&request(&stash, check, &headers[..1]).body).contains("FAIL"));
        assert!(String::from_utf8_lossy(&request(&stash, check, &headers).body).contains("PASS"));
    }

    #[test]
    fn stale_hints_distinguish_query_and_revalidation() {
        let stash = Stash::default();
        let target = "resources/stale-echo-client-hints.py?token=t";
        request(&stash, target, &[("DPR", "1")]);
        let second = request(&stash, target, &[("DPR", "2")]);
        assert!(second.headers.contains(&("dpr-previous".into(), "1".into())));
        let query = format!("{target}&query");
        let result = request(&stash, &query, &[("DPR", "3")]);
        assert!(result.headers.contains(&("Count".into(), "2".into())));
        assert!(result.headers.contains(&("dpr-previous".into(), "2".into())));
        assert!(result.headers.contains(&("dpr-recieved".into(), "3".into())));
        assert_eq!(request(&stash, &query, &[]).headers, [("Count".into(), "0".into())]);
    }
}
