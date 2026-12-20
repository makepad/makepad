use super::*;

pub(super) fn handle(py: &Py, name: &str, r: &mut Reply) -> bool {
    let options = py.method() == "OPTIONS";
    let token = py.get("token");
    match name {
        "304.py" => revalidate(py, r),
        "checkandremove.py" => {
            let Some(key) = token else { return false };
            r.body.push(if py.take(key).is_some() { b'1' } else { b'0' });
        }
        "cors-makeheader.py" | "preflight.py" | "preflight-partitioning.py" => {
            let partitioned = name == "preflight-partitioning.py";
            if partitioned {
                r.set("Access-Control-Allow-Origin", "*");
            }
            let check = if partitioned { py.method() == "GET" } else { py.has("check") };
            if check {
                let Some(key) = token else {
                    r.fail(500, "missing token");
                    return true;
                };
                let seen = py.take(key).is_some();
                if seen && py.get("check") == Some(b"keep") {
                    py.put(key, Stored::Count(1));
                }
                r.typed("text/plain", if seen { "1" } else { "0" });
                return true;
            }
            if name == "cors-makeheader.py" {
                make_header(py, r);
            } else {
                if options {
                    let Some(method) = py.header("access-control-request-method") else {
                        r.fail(400, "ERROR: No access-control-request-method in preflight!");
                        return true;
                    };
                    r.set("Access-Control-Allow-Methods", method);
                    if let Some(age) = py.bytes_text("max_age") {
                        r.set("Access-Control-Max-Age", age);
                    }
                }
                r.set("Access-Control-Allow-Origin", "*");
                r.set("Access-Control-Allow-Headers", "x-print");
                r.typed("text/plain", py.header_or("x-print", "NO"));
            }
            if let (true, Some(key)) = (options, token) {
                py.put(key, Stored::Count(1));
            }
        }
        "status.py" => {
            status(py, r);
            if !py.has("type") {
                r.headers.retain(|(key, _)| !key.eq_ignore_ascii_case("content-type"));
            }
            if let Some(origin) = py.header("origin") {
                r.set("Access-Control-Allow-Origin", origin);
            }
            r.set("Access-Control-Expose-Headers", "X-Request-Method");
            r.set("X-A-C-Request-Method", py.header_or("access-control-request-method", ""));
            if let Some(headers) = py.bytes_text("headers") {
                r.set("Access-Control-Allow-Headers", headers);
            }
            if options {
                r.set("Access-Control-Allow-Methods", "GET, CHICKEN, HEAD, POST, PUT");
                r.status = py.status("preflight", r.status);
            }
        }
        "cors-cookie.py" => {
            let origin = py.bytes_text("origin").or_else(|| py.header("origin"));
            if let Some(origin) = origin.filter(|o| o != "none") {
                r.set("Access-Control-Allow-Origin", origin);
            }
            let credentials = py.bytes_text("credentials").unwrap_or_else(|| "true".into());
            if credentials != "none" {
                r.set("Access-Control-Allow-Credentials", credentials);
            }
            let id = py.bytes_text("ident").unwrap_or_else(|| "test".into());
            if let Some(value) = py.cookie(&id) {
                r.set("Set-Cookie", format!("{id}=; Max-Age=0; Path=/"));
                r.typed("text/plain", value);
            } else {
                r.set("Set-Cookie", format!("{id}=COOKIE; Path=/"));
                r.typed("text/plain", "NO_COOKIE");
            }
        }
        "cache-304.py" if py.header("if-none-match").as_deref() == Some("mybestscript-v1") => {
            r.status = 304;
            r.reason = Some("YEP".into());
        }
        "cache-304.py" => {
            r.set("Access-Control-Allow-Origin", "*");
            r.set("Cache-Control", "must-revalidate");
            r.set("ETag", "mybestscript-v1");
            r.typed("text/javascript", "function hep() { }");
        }
        "expose-headers.py" => raw(r, &[b"HTTP/1.1 221 ALL YOUR BASE BELONG TO H1", b"Access-Control-Allow-Origin: *",
            b"Connection: close", b"BB-8: hey", b"Content-Language: mkay", py.get("expose").unwrap_or_default()], b""),
        _ => return false,
    }
    true
}

/// Odd requests populate the cache. Only the matching validator earns a 304.
fn revalidate(py: &Py, r: &mut Reply) {
    const ETAG: &str = "abcdef";
    r.set("Access-Control-Expose-Headers", "content-language");
    let error = |r: &mut Reply, message: &str| {
        r.fail(299, message);
        r.reason = Some("Client Error".into());
        r.set("Access-Control-Allow-Origin", "*");
        r.set("Cache-Control", "no-store");
    };
    let Some(value) = py.header("content-language") else {
        return error(r, "no req_num header in request");
    };
    let Ok(number) = value.trim().parse::<i64>() else { return r.fail(500, "invalid request number") };
    if number > 8 {
        return error(r, &format!("req_num {number} out of range"));
    }
    let validator = py.header("if-none-match");
    if number % 2 != 0 {
        if validator.is_some_and(|s| !s.is_empty()) {
            return error(r, "If-None-Match on first request");
        }
        r.set("Access-Control-Allow-Origin", "*");
        r.set("Cache-Control", "private, max-age=3, must-revalidate");
        r.set("ETag", ETAG);
        r.typed("text/plain", "Success");
    } else {
        match validator.as_deref() {
            None => return error(r, "If-None-Match missing"),
            Some(ETAG) => {}
            Some(_) => return error(r, "If-None-Match '%s' mismatches"),
        }
        r.status = 304;
        match number {
            4 => r.add("Access-Control-Expose-Headers", "a, b"),
            6 => r.add("Access-Control-Expose-Headers", "a"),
            8 => r.set("Access-Control-Allow-Origin", "other.origin.example:80"),
            _ => {}
        }
    }
    for field in ["content-language", "A", "B"] {
        r.set(field, number.to_string());
    }
}

fn make_header(py: &Py, r: &mut Reply) {
    let origin = py.bytes_text("origin").or_else(|| py.header("origin").filter(|s| !s.is_empty()));
    if let Some(origin) = origin.filter(|o| o != "none") {
        r.set("Access-Control-Allow-Origin", origin);
    }
    for (param, field) in [("origin2", "Origin"), ("headers", "Headers"), ("credentials", "Credentials"), ("methods", "Methods")] {
        if let Some(value) = py.bytes_text(param) {
            r.add(&format!("Access-Control-Allow-{field}"), value);
        }
    }
    let code = if py.method() == "OPTIONS" && py.has("preflight") { "preflight" } else { "code" };
    if py.has(code) || py.has("location") {
        r.status = py.status(code, if py.has("location") { 302 } else { 200 });
        r.reason = Some("StatusText".into());
        if let Some(location) = py.bytes_text("location").filter(|_| (300..400).contains(&r.status)) {
            r.set("Location", location);
        }
    }
    let mut fields = py.header_fields();
    fields.push(format!("\"get_value\": {}", json_string(&py.bytes_text("get_value").unwrap_or_default())));
    r.body = format!("{{{}}}", fields.join(", ")).into_bytes();
}

#[test]
fn cors_revalidation_requires_a_real_validator() {
    let request = |number: &str, etag: Option<&str>| {
        let url = makepad_web_net::Url::parse("https://a.test/cors/resources/304.py").unwrap();
        let mut headers = vec![("Content-Language".into(), number.into())];
        if let Some(etag) = etag {
            headers.push(("If-None-Match".into(), etag.into()));
        }
        let req = RawHttpRequest { method: "GET".into(), url, headers, body: vec![] };
        super::handle(&Stash::default(), &req, "cors/resources/304.py", 8443, &|_| None, &mut Trickle::for_cts())
    };
    for (number, tag) in [("1", Some("abcdef")), ("2", None), ("2", Some("wrong")), ("9", None)] {
        let response = request(number, tag);
        assert_eq!(response.status, 299);
        assert!(response.headers.contains(&("Cache-Control".into(), "no-store".into())));
    }
    let first = request("1", None);
    assert_eq!(first.body, b"Success");
    assert!(first.headers.contains(&("ETag".into(), "abcdef".into())));
    for (number, expose) in [("2", None), ("4", Some("a, b")), ("6", Some("a")), ("8", None)] {
        let response = request(number, Some("abcdef"));
        assert_eq!(response.status, 304);
        assert!(response.body.is_empty());
        assert!(response.headers.contains(&("B".into(), number.into())));
        let values = response.headers.iter().filter(|(k, _)| k == "Access-Control-Expose-Headers").map(|(_, v)| v.as_str());
        assert!(values.eq(["content-language"].into_iter().chain(expose)));
        assert_eq!(response.headers.iter().any(|(k, _)| k == "Access-Control-Allow-Origin"), number == "8");
    }
}
