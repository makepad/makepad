//! Port 5001: [`BrowserRemoteGate`], the guest's only way to the host browser (plan §3.3).
//!
//! Wire: one request per `\n`-terminated line, in either form the inspect protocol's
//! `Req::parse` reads (`libs/remote_core/src/cmd.rs`):
//!
//! - one JSON object: `{"cmd":"app call","service":"browser","tool":"navigate","args":{"url":".."}}`
//!   (`args` an object, or a string holding one), as the guest's MCP shim sends;
//! - plain words: `cmd [sub ...] [key=value ...]`, values taken as they are.
//!
//! One JSON line answers each request: `{"ok":<value>}` or
//! `{"err":"<kind>: <message>","code":"permission_denied"|"bad_request"|"failed"}`.
//!
//! The gate answers `ping` itself, filters `app list` to the policy's tools, lets through
//! `app call` only for those tools (with the VM's own caller stamp, and only http(s) or
//! `about:blank` URLs), answers `frames` only when screenshots are allowed, and denies every
//! other command (`ui`, `edit`, `logs`, `inspect`, `hub`, `exec`, storage, anything new)
//! before it reaches the host. What is forwarded is the gate's own re-serialization of the
//! arguments it checked, never the guest's text.

use std::sync::Arc;

/// What the guest may reach through port 5001.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteGatePolicy {
    /// The caller identity stamped on every forwarded call; the guest cannot set it.
    pub vm_caller_token: String,
    /// The closed set of `(service, tool)` pairs the guest may list and call.
    pub allowed_tools: Vec<(String, String)>,
    /// `frames` (a picture of the browser surface only) is answered.
    pub allow_screenshots: bool,
    /// The longest request line.
    pub max_frame_bytes: usize,
}

impl RemoteGatePolicy {
    pub const BROWSER_TOOLS: [&'static str; 4] = ["page", "tabs", "navigate", "new_tab"];

    /// The default for a VM: the browser's four tools, no screenshots, 1 MiB lines.
    pub fn browser(vm_name: &str) -> Self {
        Self {
            vm_caller_token: format!("vm:{vm_name}"),
            allowed_tools: Self::BROWSER_TOOLS.iter().map(|t| ("browser".to_string(), t.to_string())).collect(),
            allow_screenshots: false,
            max_frame_bytes: 1 << 20,
        }
    }

    pub fn allows(&self, service: &str, tool: &str) -> bool {
        self.allowed_tools.iter().any(|(s, t)| s == service && t == tool)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserToolInfo {
    pub service: String,
    pub name: String,
    pub description: String,
    /// The tool's argument schema, JSON (host-provided).
    pub parameters_json: String,
    /// `read` or `act`.
    pub risk: String,
}

/// One call the gate lets through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserToolCall {
    pub service: String,
    pub tool: String,
    /// A JSON object: the gate's serialization of the arguments it checked.
    pub args_json: String,
    /// Always the policy's `vm_caller_token`.
    pub caller: String,
}

/// The host browser behind the gate (its AI service on the host).
pub trait BrowserRemoteTarget: Send + Sync {
    fn list_tools(&self) -> Vec<BrowserToolInfo>;
    /// The tool's text result, or why it failed.
    fn call(&self, call: &BrowserToolCall) -> Result<String, String>;
    /// A PNG of the browser window only (never a window the guest names).
    fn capture_frame(&self) -> Result<Vec<u8>, String> {
        Err("screenshots unavailable".to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateError {
    PermissionDenied(String),
    BadRequest(String),
    Failed(String),
}

impl GateError {
    pub fn code(&self) -> &'static str {
        match self {
            GateError::PermissionDenied(_) => "permission_denied",
            GateError::BadRequest(_) => "bad_request",
            GateError::Failed(_) => "failed",
        }
    }

    fn text(&self) -> String {
        match self {
            GateError::PermissionDenied(m) => format!("permission denied: {m}"),
            GateError::BadRequest(m) => format!("bad request: {m}"),
            GateError::Failed(m) => format!("failed: {m}"),
        }
    }
}

/// URL schemes no argument may carry (after control characters and white space are
/// dropped, as browsers do).
const FORBIDDEN_SCHEMES: [&str; 7] = ["file:", "javascript:", "vbscript:", "data:", "blob:", "filesystem:", "view-source:"];
/// Argument names that hold a URL: `http://`, `https://` or `about:blank` only.
const URL_KEYS: [&str; 5] = ["url", "href", "uri", "src", "link"];

fn has_forbidden_scheme(value: &str) -> bool {
    let cleaned: String = value.chars().filter(|c| !c.is_control() && !c.is_whitespace()).collect::<String>().to_ascii_lowercase();
    FORBIDDEN_SCHEMES.iter().any(|scheme| cleaned.starts_with(scheme))
}

fn url_allowed(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    !value.chars().any(|c| c.is_control() || c.is_whitespace())
        && (lower.starts_with("http://") || lower.starts_with("https://") || lower == "about:blank")
}

/// A JSON string literal.
pub fn json_str(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    Json::write_str(text, &mut out);
    out
}

fn base64(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            out.push(if i <= chunk.len() { ABC[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    out
}

/// A JSON value: what the gate reads from the guest and writes back out.
#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    /// The number's text, checked against the JSON grammar.
    Num(String),
    Str(String),
    Arr(Vec<Json>),
    /// Keys are unique (a duplicate key is a parse error, so no reader can see another value).
    Obj(Vec<(String, Json)>),
}

/// Deepest nesting the parser follows (keeps the host's stack bounded).
const JSON_MAX_DEPTH: u32 = 64;

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.b.get(self.i).is_some_and(|c| matches!(c, b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        let hit = self.b.get(self.i) == Some(&c);
        self.i += usize::from(hit);
        hit
    }

    fn lit(&mut self, word: &str, value: Json) -> Result<Json, &'static str> {
        if self.b[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Ok(value)
        } else {
            Err("bad JSON literal")
        }
    }

    fn value(&mut self, depth: u32) -> Result<Json, &'static str> {
        if depth > JSON_MAX_DEPTH {
            return Err("JSON nested too deep");
        }
        self.ws();
        match self.b.get(self.i).ok_or("JSON ends early")? {
            b'{' => {
                self.i += 1;
                let mut fields: Vec<(String, Json)> = Vec::new();
                if self.eat(b'}') {
                    return Ok(Json::Obj(fields));
                }
                loop {
                    self.ws();
                    let key = self.string()?;
                    if !self.eat(b':') {
                        return Err("expected ':' in JSON object");
                    }
                    fields.push((key, self.value(depth + 1)?));
                    if self.eat(b'}') {
                        // Sorted once, so a huge object costs no quadratic scan.
                        let mut keys: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
                        keys.sort_unstable();
                        if keys.windows(2).any(|pair| pair[0] == pair[1]) {
                            return Err("duplicate JSON key");
                        }
                        return Ok(Json::Obj(fields));
                    }
                    if !self.eat(b',') {
                        return Err("expected ',' in JSON object");
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut items = Vec::new();
                if self.eat(b']') {
                    return Ok(Json::Arr(items));
                }
                loop {
                    items.push(self.value(depth + 1)?);
                    if self.eat(b']') {
                        return Ok(Json::Arr(items));
                    }
                    if !self.eat(b',') {
                        return Err("expected ',' in JSON array");
                    }
                }
            }
            b'"' => self.string().map(Json::Str),
            b't' => self.lit("true", Json::Bool(true)),
            b'f' => self.lit("false", Json::Bool(false)),
            b'n' => self.lit("null", Json::Null),
            _ => self.number(),
        }
    }

    fn number(&mut self) -> Result<Json, &'static str> {
        let start = self.i;
        let digits = |p: &mut Self| {
            let from = p.i;
            while p.b.get(p.i).is_some_and(u8::is_ascii_digit) {
                p.i += 1;
            }
            p.i > from
        };
        self.i += usize::from(self.b.get(self.i) == Some(&b'-'));
        let leading_zero = self.b[self.i..].starts_with(b"0") && self.b.get(self.i + 1).is_some_and(u8::is_ascii_digit);
        let mut ok = digits(self) && !leading_zero;
        if self.b.get(self.i) == Some(&b'.') {
            self.i += 1;
            ok &= digits(self);
        }
        if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
            self.i += 1;
            self.i += usize::from(matches!(self.b.get(self.i), Some(b'+' | b'-')));
            ok &= digits(self);
        }
        let text = std::str::from_utf8(&self.b[start..self.i]).map_err(|_| "bad JSON number")?;
        if ok { Ok(Json::Num(text.to_string())) } else { Err("bad JSON value") }
    }

    fn hex4(&mut self) -> Result<u32, &'static str> {
        let text = self.b.get(self.i..self.i + 4).filter(|h| h.iter().all(u8::is_ascii_hexdigit)).and_then(|h| std::str::from_utf8(h).ok()).ok_or("bad \\u escape")?;
        self.i += 4;
        u32::from_str_radix(text, 16).map_err(|_| "bad \\u escape")
    }

    fn string(&mut self) -> Result<String, &'static str> {
        if self.b.get(self.i) != Some(&b'"') {
            return Err("expected a JSON string");
        }
        self.i += 1;
        let mut out = Vec::new();
        loop {
            let c = *self.b.get(self.i).ok_or("JSON string ends early")?;
            self.i += 1;
            match c {
                b'"' => return String::from_utf8(out).map_err(|_| "JSON string is not UTF-8"),
                b'\\' => {
                    let e = *self.b.get(self.i).ok_or("JSON string ends early")?;
                    self.i += 1;
                    let ch = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let hi = self.hex4()?;
                            let code = if (0xD800..0xDC00).contains(&hi) && self.b[self.i..].starts_with(b"\\u") {
                                self.i += 2;
                                let lo = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return Err("bad \\u escape");
                                }
                                0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                            } else {
                                hi
                            };
                            char::from_u32(code).ok_or("bad \\u escape")?
                        }
                        _ => return Err("bad JSON escape"),
                    };
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
                c if c < 0x20 => return Err("control character in JSON string"),
                c => out.push(c),
            }
        }
    }
}

impl Json {
    pub fn parse(text: &str) -> Result<Json, &'static str> {
        let mut parser = Parser { b: text.as_bytes(), i: 0 };
        let value = parser.value(0)?;
        parser.ws();
        if parser.i != parser.b.len() {
            return Err("trailing bytes after JSON");
        }
        Ok(value)
    }

    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }

    fn write_str(text: &str, out: &mut String) {
        out.push('"');
        for c in text.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
    }

    pub fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Num(n) => out.push_str(n),
            Json::Str(s) => Json::write_str(s, out),
            Json::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Json::Obj(fields) => {
                out.push('{');
                for (i, (k, v)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    Json::write_str(k, out);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }
}

/// One request, from either wire form.
struct Request {
    words: Vec<String>,
    fields: Vec<(String, Json)>,
}

impl Request {
    fn parse(line: &str) -> Result<Request, GateError> {
        let line = line.trim();
        if line.starts_with('{') {
            let mut fields = match Json::parse(line) {
                Ok(Json::Obj(fields)) => fields,
                Ok(_) => return Err(GateError::BadRequest("a request is one JSON object".to_string())),
                Err(e) => return Err(GateError::BadRequest(e.to_string())),
            };
            let cmd = match fields.iter().position(|(k, _)| k == "cmd") {
                Some(i) => match fields.remove(i).1 {
                    Json::Str(cmd) => cmd,
                    _ => return Err(GateError::BadRequest("`cmd` must be a string".to_string())),
                },
                None => return Err(GateError::BadRequest("no `cmd`".to_string())),
            };
            return Ok(Request { words: cmd.split_whitespace().map(str::to_string).collect(), fields });
        }
        let mut words = Vec::new();
        let mut fields = Vec::new();
        for word in line.split_ascii_whitespace() {
            match word.split_once('=') {
                Some((k, v)) => fields.push((k.to_string(), Json::Str(v.to_string()))),
                None => words.push(word.to_string()),
            }
        }
        Ok(Request { words, fields })
    }
}

pub struct BrowserRemoteGate {
    policy: RemoteGatePolicy,
    target: Arc<dyn BrowserRemoteTarget>,
}

impl BrowserRemoteGate {
    pub fn new(policy: RemoteGatePolicy, target: Arc<dyn BrowserRemoteTarget>) -> Self {
        Self { policy, target }
    }

    pub fn policy(&self) -> &RemoteGatePolicy {
        &self.policy
    }

    /// Answers one request line with one JSON line (no newline).
    pub fn handle_line(&self, line: &str) -> String {
        match self.handle(line) {
            Ok(value) => format!("{{\"ok\":{value}}}"),
            Err(err) => format!("{{\"err\":{},\"code\":\"{}\"}}", json_str(&err.text()), err.code()),
        }
    }

    /// One request: the JSON text of the answer, or why not.
    pub fn handle(&self, line: &str) -> Result<String, GateError> {
        let request = Request::parse(line)?;
        let words: Vec<&str> = request.words.iter().map(String::as_str).collect();
        match words.as_slice() {
            ["ping"] => Ok("\"pong\"".to_string()),
            ["app", "list"] => Ok(self.list()),
            ["app", "call", rest @ ..] => self.call(rest, request.fields),
            ["frames", ..] if self.policy.allow_screenshots => {
                let png = self.target.capture_frame().map_err(GateError::Failed)?;
                Ok(format!("{{\"png_base64\":\"{}\"}}", base64(&png)))
            }
            ["frames", ..] => Err(GateError::PermissionDenied("screenshots are off for this VM".to_string())),
            [] => Err(GateError::BadRequest("empty request".to_string())),
            [cmd, ..] => Err(GateError::PermissionDenied(format!("`{cmd}` is not available to the VM"))),
        }
    }

    fn list(&self) -> String {
        let tools: Vec<String> = self
            .target
            .list_tools()
            .into_iter()
            .filter(|t| self.policy.allows(&t.service, &t.name))
            .map(|t| {
                let schema = Json::parse(&t.parameters_json).ok().filter(|s| matches!(s, Json::Obj(_)));
                let schema = schema.map_or_else(|| "{\"type\":\"object\"}".to_string(), |s| s.to_text());
                format!(
                    "{{\"service\":{},\"name\":{},\"description\":{},\"parameters\":{},\"risk\":{}}}",
                    json_str(&t.service),
                    json_str(&t.name),
                    json_str(&t.description),
                    schema,
                    json_str(&t.risk)
                )
            })
            .collect();
        format!("[{}]", tools.join(","))
    }

    fn call(&self, rest: &[&str], fields: Vec<(String, Json)>) -> Result<String, GateError> {
        let bad = |m: &str| GateError::BadRequest(m.to_string());
        let (mut service, mut tool) = match rest {
            [] => (None, None),
            [both] => match both.split_once('.') {
                Some((s, t)) => (Some(s.to_string()), Some(t.to_string())),
                None => (Some(both.to_string()), None),
            },
            [s, t] => (Some(s.to_string()), Some(t.to_string())),
            _ => return Err(bad("app call takes one service and one tool")),
        };
        let mut args: Vec<(String, Json)> = Vec::new();
        for (key, value) in fields {
            match (key.as_str(), value) {
                ("service", Json::Str(s)) => service = Some(s),
                ("tool", Json::Str(t)) => tool = Some(t),
                ("service" | "tool", _) => return Err(bad("`service` and `tool` are strings")),
                // The guest's claim of who it is goes nowhere: the stamp below is the only one.
                ("caller", _) => {}
                ("args", Json::Obj(inner)) => args.extend(inner),
                ("args", Json::Str(text)) => match Json::parse(&text) {
                    Ok(Json::Obj(inner)) => args.extend(inner),
                    _ => return Err(bad("`args` must be a JSON object")),
                },
                ("args", _) => return Err(bad("`args` must be a JSON object")),
                // Plain form: `key=value` pairs are the arguments.
                (_, value) => args.push((key, value)),
            }
        }
        let (Some(service), Some(tool)) = (service, tool) else {
            return Err(bad("app call needs a service and a tool"));
        };
        if !self.policy.allows(&service, &tool) {
            return Err(GateError::PermissionDenied(format!("{service}.{tool} is not on this VM's allow-list")));
        }
        let mut seen: Vec<&str> = Vec::new();
        for (key, value) in &args {
            if seen.contains(&key.as_str()) {
                return Err(bad("an argument is given twice"));
            }
            seen.push(key);
            let Json::Str(text) = value else { continue };
            if has_forbidden_scheme(text) || (URL_KEYS.contains(&key.as_str()) && !url_allowed(text)) {
                return Err(GateError::PermissionDenied(format!("{key}: only http(s) URLs and about:blank")));
            }
        }
        let call = BrowserToolCall { service, tool, args_json: Json::Obj(args).to_text(), caller: self.policy.vm_caller_token.clone() };
        self.target.call(&call).map(|text| json_str(&text)).map_err(GateError::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trips_and_refuses_ambiguity() {
        let text = r#"{"a":[1,-2.5e3,true,null],"s":"é😀\n\"","o":{}}"#;
        let v = Json::parse(text).unwrap();
        assert_eq!(v.get("s").and_then(Json::as_str), Some("é😀\n\""));
        assert_eq!(Json::parse(&v.to_text()).unwrap(), v, "what the gate writes reads back the same");
        for bad in [r#"{"a":1,"a":2}"#, r#"{"a":1,"b":2,"a":3}"#, "01", "-00", r#""\u+041""#, r#""\ud800\u0041""#, "{\"a\":1} x", "[01x]", "{\"a\"}", "\"\u{1}\"", "-", "{\"a\":tru}"] {
            assert!(Json::parse(bad).is_err(), "{bad:?} must not parse");
        }
        let deep = "[".repeat(100) + &"]".repeat(100);
        assert!(Json::parse(&deep).is_err(), "nesting is bounded");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"Man!"), "TWFuIQ==");
    }
}
