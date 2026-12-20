//! Cookie fixtures observe the request header. The browser's jar applies every Set-Cookie.

use super::*;

/// Keep the last value for each name, in the order the names first appeared.
fn request_cookies(py: &Py) -> Vec<(String, String)> {
    let mut positions = HashMap::new();
    let mut cookies = Vec::new();
    for (name, value) in py.cookies() {
        let index = *positions.entry(name.clone()).or_insert(cookies.len());
        if index == cookies.len() {
            cookies.push((name, value));
        } else {
            cookies[index].1 = value;
        }
    }
    cookies
}

pub(super) fn cookie_json(py: &Py, full: bool) -> String {
    let fields = request_cookies(py).into_iter().map(|(name, value)| {
        let value = if full { format!("{name}={value}") } else { value };
        format!("{}: {}", json_string(&name), json_string(&value))
    }).collect::<Vec<_>>();
    if full { format!("{{ {} }}", fields.join(",")) } else { format!("{{{}}}", fields.join(", ")) }
}

fn set_from_json(py: &Py, r: &mut Reply) {
    if let Some(set) = py.bytes_text("set") {
        let cookies = match parse_json(&set) {
            Some(Json::Arr(cookies)) => cookies,
            Some(cookie) => vec![cookie],
            None => return r.fail(500, "invalid cookie JSON"),
        };
        for cookie in cookies {
            let Some(value) = cookie.as_str().filter(|s| s.chars().all(|c| c <= '\u{ff}')) else {
                r.headers.retain(|(k, _)| k != "Set-Cookie");
                return r.fail(500, "expected a cookie byte string");
            };
            r.add("Set-Cookie", value);
        }
    }
    if let Some(location) = py.bytes_text("location") {
        r.status = 302;
        r.set("Location", location);
        r.body = br#"{"redirect": true}"#.to_vec();
    }
}

fn set_named_cookie(py: &Py, r: &mut Reply) {
    let (Some(name), Some(path)) = (py.bytes_text("name"), py.bytes_text("path")) else {
        return r.fail(500, "missing name or path");
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let year = civil_date((now.as_secs() / 86_400) as i64).0 + 1;
    let mut cookie = format!("{name}=1; Path={path}; Expires=09 Jun {year} 10:18:14 GMT");
    if let Some(site) = py.bytes_text("samesite").filter(|s| !s.is_empty()) {
        cookie.push_str(&format!(";SameSite={site}"));
    }
    if py.has("secure") {
        cookie.push_str(";Secure");
    }
    r.set("Set-Cookie", cookie);
    if let Some(origin) = py.header("origin").filter(|s| s != "null") {
        r.set("Access-Control-Allow-Origin", origin);
        r.set("Access-Control-Allow-Credentials", "true");
    }
    r.typed("application/json", "var dummy='value';");
}

/// CookieStore's helper quotes wire bytes, including spaces as %20 and literal plus as %2B.
fn quote(bytes: impl Iterator<Item = u8>) -> String {
    let mut out = String::new();
    for b in bytes {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn cookie_store(py: &Py, r: &mut Reply) {
    let body = match py.method() {
        "GET" => Vec::new(),
        "POST" => pairs(&py.req.body),
        _ => return r.fail(500, "expected GET or POST"),
    };
    let params = || py.query.iter().chain(&body);
    let charset = params().rev().find(|(k, _)| k == b"charset").map_or(&b"utf-8"[..], |(_, v)| v.as_slice());
    let charset = match charset.to_ascii_lowercase().as_slice() {
        b"utf-8" | b"utf8" => "utf-8",
        b"iso-8859-1" | b"iso8859-1" | b"latin1" => "iso-8859-1",
        _ => return r.fail(500, "unsupported cookie charset"),
    };
    r.set("Content-Type", format!("text/plain; charset={charset}"));
    if py.method() == "GET" {
        if let Some(cookie) = py.header("cookie") {
            r.body = format!("cookie={}", quote(cookie.chars().map(|c| c as u8))).into_bytes();
        }
    } else {
        let cookies = params().filter(|(k, _)| k == b"set-cookie").map(|(_, v)| v);
        if cookies.clone().any(|v| v.iter().any(u8::is_ascii_control)) {
            return r.fail(500, "control character in cookie");
        }
        let mut lines = Vec::new();
        for cookie in cookies {
            r.add("Set-Cookie", cookie.iter().copied().map(char::from).collect::<String>());
            lines.push(format!("set-cookie={}", quote(cookie.iter().copied())));
        }
        r.body = lines.join("\r\n").into_bytes();
    }
}

fn idn(py: &Py, r: &mut Reply) {
    r.set("Content-Type", "text/plain");
    // Domain bytes are deliberately not normalized, including a non-UTF-8 suffix.
    let domains = [
        ("utf8", "élève.".as_bytes()),
        ("utf8-dot", "élève。".as_bytes()),
        ("wrong-utf8", "ÿlève.".as_bytes()),
        ("punycode", b"xn--lve-6lad."),
        ("wrong-punycode", b"xn--lve-6la7i."),
        ("invalid-byte", b"\xc3\xa9l\xc3\xa8ve\xff."),
    ];
    for (action, value) in [("set", "set"), ("delete", "unset;Max-Age=0")] {
        if action == "delete" && py.has("get") {
            r.body = py.header_or("cookie", "no cookies").chars().map(|c| c as u8).collect();
            return;
        }
        for (name, prefix) in domains {
            if py.has(&format!("{action}-{name}")) {
                let Some(host) = py.bytes_text("host") else { return r.fail(500, "missing host") };
                let domain: String = prefix.iter().copied().map(char::from).collect();
                r.add("Set-Cookie", format!("{name}={value};Domain={domain}{host}"));
                r.body = action.as_bytes().to_vec();
                if action != "set" || name != "utf8" {
                    return;
                }
            }
        }
    }
}

pub(super) fn handle(py: &Py, r: &mut Reply) -> bool {
    match py.path {
        "cookies/domain/support/idn.py" => idn(py, r),
        "cookiestore/resources/cookie_helper.py" => cookie_store(py, r),
        "cookies/path/resources/echo.py" => {
            r.set("Cache-Control", "no-store");
            r.set("Access-Control-Allow-Origin", "*");
            r.typed("text/plain", py.header_or("cookie", "").chars().map(|c| c as u8).collect::<Vec<_>>());
        }
        "cookies/partitioned-cookies/resources/redirect-and-echo-cookie-header.py" => {
            let Some(location) = py.bytes_text("location") else { return false };
            r.status = 302;
            r.set("Location", format!("{location}?cookies={}", py.header_or("cookie", "")));
        }
        "cookies/resources/set-cookie.py" => set_named_cookie(py, r),
        "cookies/resources/echo-json.py" => {
            r.set("Access-Control-Allow-Credentials", "true");
            if let Some(origin) = py.header("origin") {
                r.set("Access-Control-Allow-Origin", origin);
            }
            r.typed("application/json", cookie_json(py, true));
        }
        _ => {
            let Some(script) = py.path.strip_prefix("cookies/resources/") else { return false };
            return resource(py, script, r);
        }
    }
    true
}

pub(super) fn no_cache_cors(py: &Py, r: &mut Reply) {
    r.set("Access-Control-Allow-Credentials", "true");
    r.set("Access-Control-Allow-Origin", py.header_or("origin", "*"));
    r.set("Cache-Control", "no-cache");
    r.set("Expires", "Fri, 01 Jan 1990 00:00:00 GMT");
    r.set("Content-Type", "application/json");
}

fn resource(py: &Py, script: &str, r: &mut Reply) -> bool {
    const ECHO: &str = r#"<!doctype html><script>window.location = "../samesite/resources/echo-cookies.html";</script>"#;
    let query = py.req.url.query().unwrap_or("");
    no_cache_cors(py, r);
    r.body = br#"{"success": true}"#.to_vec();
    match script {
        "imgIfMatch.py" => {
            let (Some(name), Some(value)) = (py.text("name"), py.text("value")) else { return false };
            if !name.trim().is_empty() && !value.trim().is_empty()
                && py.cookies().iter().any(|(k, v)| k == name.trim() && v == value.trim()) {
                // A transparent single pixel, with a two-entry global colour table.
                r.typed("image/gif", b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff\
                    \x21\xf9\x04\x01\0\0\0\0\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0\x3b".as_slice());
            } else {
                r.status = 500;
                r.body = br#"{"error": {"message": "The cookie's value did not match the given value."}}"#.to_vec();
            }
        }
        "list.py" => r.body = cookie_json(py, false).into_bytes(),
        "list-cookies-for-script.py" => {
            let names = request_cookies(py).iter().map(|(k, _)| json_string(k)).collect::<Vec<_>>();
            r.typed("text/javascript", format!("self._cookies = [{}];\n", names.join(", ")));
        }
        "postToParent.py" => {
            let cookies = cookie_json(py, false).replace('<', "\\u003c");
            r.typed("text/html; charset=utf-8", format!(r#"<!doctype html><script>
const data = {cookies};
data.type = "COOKIES";
try {{ data.domcookies = document.cookie; }} catch (e) {{}}
if (parent !== window) {{
    parent.postMessage(data, "*");
    if (top !== parent) top.postMessage(data, "*");
}}
if (opener) opener.postMessage(data, "*");
addEventListener("message", e => {{ if (e.data === "reload") location.reload(); }});
</script>"#));
        }
        "cookie.py" => set_from_json(py, r),
        "set.py" => r.add("Set-Cookie", crate::runner::percent_decode(query)),
        "redirectWithCORSHeaders.py" => {
            let Some(location) = py.bytes_text("location") else { return false };
            r.status = py.status("status", 302);
            r.set("Location", location);
            r.body.clear();
        }
        "drop.py" => {
            let name = py.text("name").unwrap_or_default();
            let name = name.trim();
            if name.is_empty() {
                r.status = 500;
                r.body = br#"{"error" : "Empty or missing name parameter."}"#.to_vec();
            } else {
                expire(r, name, py.req.url.scheme() == "https");
            }
        }
        "setSecure.py" => {
            r.add("Set-Cookie", format!("alone_secure={query}; secure; path=/"));
            r.add("Set-Cookie", format!("alone_insecure={query}; path=/"));
        }
        "dropSecure.py" => {
            expire(r, "alone_secure", false);
            expire(r, "alone_insecure", false);
        }
        "setSameSiteNone.py" => {
            r.add("Set-Cookie", format!("samesite_none_insecure={query}; SameSite=None; path=/"));
            r.add("Set-Cookie", format!("samesite_none_secure={query}; SameSite=None; Secure; path=/"));
        }
        "dropSameSiteNone.py" => {
            expire(r, "samesite_none_insecure", false);
            expire(r, "samesite_none_secure", true);
        }
        "setSameSite.py" | "setSameSiteDomain.py" => {
            let domain = if script == "setSameSiteDomain.py" {
                let Some(host) = py.header("host") else { return false };
                format!("; domain={}", host.split(':').next().unwrap_or_default())
            } else {
                String::new()
            };
            r.add("Set-Cookie", format!("samesite_strict={query}; SameSite=Strict; path=/{domain}"));
            r.add("Set-Cookie", format!("samesite_lax={query}; SameSite=Lax; path=/{domain}"));
            r.add("Set-Cookie", format!("samesite_none={query}; SameSite=None; path=/; Secure{domain}"));
            r.add("Set-Cookie", format!("samesite_unspecified={query}; path=/{domain}"));
            r.typed("text/html; charset=utf-8", ECHO);
        }
        "setSameSiteMultiAttribute.py" | "dropSameSiteMultiAttribute.py" => {
            let drop = script.starts_with("drop");
            // The upstream attribute dictionary keeps only the last SameSite value.
            for (suffix, site) in [
                ("unsupported", "Unsupported"), ("unsupported_none", "None"),
                ("unsupported_lax", "Lax"), ("unsupported_strict", "Strict"),
                ("none_unsupported", "Unsupported"), ("lax_unsupported", "Unsupported"),
                ("strict_unsupported", "Unsupported"), ("lax_none", "None"),
                ("lax_strict", "Strict"), ("strict_lax", "Lax"),
            ] {
                let secure = matches!(site, "Unsupported" | "None");
                if drop {
                    if !matches!(suffix, "lax_strict" | "strict_lax") {
                        expire(r, &format!("samesite_{suffix}"), secure);
                    }
                } else {
                    let flags = if secure { "; Secure" } else { "" };
                    r.add("Set-Cookie", format!("samesite_{suffix}={query}; SameSite={site}; path=/{flags}"));
                }
            }
            if !drop {
                r.typed("text/html; charset=utf-8", ECHO);
            }
        }
        "dropSameSite.py" => {
            for name in ["samesite_strict", "samesite_lax", "samesite_none", "samesite_unspecified"] {
                expire(r, name, false);
            }
        }
        _ => return false,
    }
    true
}

fn expire(r: &mut Reply, name: &str, secure: bool) {
    r.add("Set-Cookie", format!("{name}=; max-age=0; path=/{}", if secure { "; secure" } else { "" }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_net::Url;

    fn request(target: &str, cookie: &str, post: Option<&[u8]>) -> RawHttpResponse {
        let url = Url::parse(&format!("https://localhost/{target}")).unwrap();
        let method = if post.is_some() { "POST" } else { "GET" }.into();
        let mut headers = vec![("Origin".into(), "https://example.test".into())];
        if !cookie.is_empty() {
            headers.push(("Cookie".into(), cookie.into()));
        }
        let req = RawHttpRequest { method, url, headers, body: post.unwrap_or_default().to_vec() };
        let path = req.url.path().trim_start_matches('/');
        super::super::handle(&Stash::default(), &req, path, 8443, &|_| None, &mut Trickle::for_cts())
    }

    fn fields<'a>(response: &'a RawHttpResponse, name: &str) -> Vec<&'a str> {
        response.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).collect()
    }

    #[test]
    fn ordered_set_cookie_fields_and_redirect() {
        let response = request("cookies/resources/cookie.py?set=%5B%22x%3D1%3B%20Path%22%2C%22x%3D2%3B%20Path%3D%22%5D&location=%2Fnext", "", None);
        assert_eq!(response.status, 302);
        assert_eq!(fields(&response, "Location"), ["/next"]);
        assert_eq!(fields(&response, "Set-Cookie"), ["x=1; Path", "x=2; Path="]);
        let response = request("cookies/resources/set.py?x=a+b%3B%20Path=/", "", None);
        assert_eq!(fields(&response, "Set-Cookie"), ["x=a+b; Path=/"]);
        let response = request("cookies/resources/set-cookie.py?name=y&path=%2Fa&samesite=None&secure", "", None);
        let cookie = fields(&response, "Set-Cookie")[0];
        assert!(cookie.starts_with("y=1; Path=/a; Expires=09 Jun ") && cookie.ends_with(" GMT;SameSite=None;Secure"));
    }

    #[test]
    fn cookie_domains_and_samesite_are_observed_on_the_wire() {
        let response = request("cookies/domain/support/idn.py?set-invalid-byte&host=a.test", "", None);
        let bytes = fields(&response, "Set-Cookie")[0].chars().map(|c| c as u8).collect::<Vec<_>>();
        assert_eq!(bytes, b"invalid-byte=set;Domain=\xc3\xa9l\xc3\xa8ve\xff.a.test");
        let response = request("cookies/resources/setSameSiteMultiAttribute.py?test", "", None);
        let cookies = fields(&response, "Set-Cookie");
        assert_eq!(cookies.len(), 10);
        assert_eq!(cookies[1], "samesite_unsupported_none=test; SameSite=None; path=/; Secure");
        assert_eq!(cookies[9], "samesite_strict_lax=test; SameSite=Lax; path=/");
        let response = request("cookies/resources/dropSameSiteMultiAttribute.py", "", None);
        assert_eq!(fields(&response, "Set-Cookie").len(), 8);
        let image = "cookies/resources/imgIfMatch.py?name=x&value=yes";
        assert_eq!(request(image, "x=no", None).status, 500);
        let response = request(image, "x=no; x=yes", None);
        assert_eq!(fields(&response, "Content-Type"), ["image/gif"]);
        assert!(response.body.starts_with(b"GIF89a"));
    }

    #[test]
    fn cookie_echo_uses_request_fields() {
        let response = request("cookies/resources/list.py", "a=old; b=2; a=1", None);
        assert_eq!(fields(&response, "Access-Control-Allow-Origin"), ["https://example.test"]);
        assert_eq!(response.body, br#"{"a": "1", "b": "2"}"#);
        let response = request("cookies/resources/echo-json.py", "a=1", None);
        assert_eq!(response.body, br#"{ "a": "a=1" }"#);
        let response = request("cookiestore/resources/cookie_helper.py?set-cookie=b%3D%FF", "", Some(b"set-cookie=a%3D%2B+%2F"));
        assert_eq!(fields(&response, "Set-Cookie"), ["b=ÿ", "a=+ /"]);
        assert_eq!(response.body, b"set-cookie=b%3D%FF\r\nset-cookie=a%3D%2B%20%2F");
        let response = request("cookiestore/resources/cookie_helper.py?charset=iso-8859-1", "b=ÿ", None);
        assert_eq!(fields(&response, "Content-Type"), ["text/plain; charset=iso-8859-1"]);
        assert_eq!(response.body, b"cookie=b%3D%FF");
        assert_eq!(request("cookiestore/resources/cookie_helper.py", "", Some(b"set-cookie=a%3D%0D")).status, 500);
    }
}
