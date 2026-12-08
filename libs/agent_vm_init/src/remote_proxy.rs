//! Guest Unix sockets for the host's vsock services, and the browser MCP stdio shim.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

pub const BROWSER_SOCKET: &str = "/run/makepad-remote/browser.sock";
pub const CLIPBOARD_SOCKET: &str = "/run/makepad-remote/clipboard.sock";
pub const PORT_BROWSER: u32 = 5001;
pub const PORT_CLIPBOARD: u32 = 5002;

/// One byte stream to the host (a vsock stream in the VM, anything in tests).
pub struct HostStream {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    /// Shuts the stream down both ways so a blocked read returns.
    pub closer: Box<dyn Fn() + Send + Sync>,
}

/// Opens a fresh host stream.
pub type Connector = Arc<dyn Fn() -> io::Result<HostStream> + Send + Sync>;

fn host_stream(socket: UnixStream) -> io::Result<HostStream> {
    Ok(HostStream {
        reader: Box::new(socket.try_clone()?),
        writer: Box::new(socket.try_clone()?),
        closer: Box::new(move || {
            let _ = socket.shutdown(Shutdown::Both);
        }),
    })
}

/// AF_VSOCK to the host (CID 2) on `port`.
#[cfg(target_os = "linux")]
pub fn vsock_connector(port: u32) -> Connector {
    Arc::new(move || {
        let file = crate::sys::vsock_connect(makepad_agent_vm_proto::VSOCK_CID_HOST, port)?;
        // Read, write and shutdown work on a connected stream socket of either family.
        host_stream(UnixStream::from(std::os::fd::OwnedFd::from(file)))
    })
}

/// A Unix-socket connector (tests, and the MCP shim reaching browser.sock).
pub fn unix_connector(path: PathBuf) -> Connector {
    Arc::new(move || host_stream(UnixStream::connect(&path)?))
}

/// The VM's browser and clipboard routes.
#[cfg(target_os = "linux")]
pub fn default_routes() -> Vec<(PathBuf, Connector)> {
    vec![
        (BROWSER_SOCKET.into(), vsock_connector(PORT_BROWSER)),
        (CLIPBOARD_SOCKET.into(), vsock_connector(PORT_CLIPBOARD)),
    ]
}

fn bind_route(path: &Path) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
        if !fs::symlink_metadata(parent)?.is_dir() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected a socket directory"));
        }
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => match UnixStream::connect(path) {
            Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(path)?,
            Ok(_) => return Err(io::Error::new(io::ErrorKind::AddrInUse, "socket is active")),
            Err(err) => return Err(err),
        },
        Ok(_) => return Err(io::Error::new(io::ErrorKind::AlreadyExists, "expected a stale socket")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let listener = UnixListener::bind(path)?;
    if let Err(err) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
        let _ = fs::remove_file(path);
        return Err(err);
    }
    Ok(listener)
}

fn splice(client: UnixStream, connect: &Connector) -> io::Result<()> {
    let mut host = connect()?;
    let close = || {
        let _ = client.shutdown(Shutdown::Both);
        (host.closer)();
    };
    thread::scope(|scope| {
        thread::Builder::new().spawn_scoped(scope, || {
            let _ = io::copy(&mut &client, &mut host.writer);
            close();
        })?;
        let _ = io::copy(&mut host.reader, &mut &client);
        close();
        Ok(())
    })
}

/// The listeners for one guest init.
pub struct RemoteProxy {
    stopping: Arc<AtomicBool>,
    listeners: Mutex<Vec<(PathBuf, JoinHandle<()>)>>,
}

impl RemoteProxy {
    /// Binds each guest socket and opens a fresh host connection for each client.
    pub fn start(routes: Vec<(PathBuf, Connector)>) -> io::Result<RemoteProxy> {
        let proxy = Self {
            stopping: Arc::new(AtomicBool::new(false)),
            listeners: Mutex::new(Vec::new()),
        };
        for (path, connect) in routes {
            let listener = bind_route(&path)?;
            let stopping = proxy.stopping.clone();
            let worker = thread::Builder::new().spawn(move || {
                for client in listener.incoming() {
                    if stopping.load(Ordering::Acquire) {
                        break;
                    }
                    let client = match client {
                        Ok(client) => client,
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(err) => {
                            eprintln!("agent-init: remote bridge accept: {err}");
                            break;
                        }
                    };
                    let connect = connect.clone();
                    if let Err(err) = thread::Builder::new().spawn(move || {
                        if let Err(err) = splice(client, &connect) {
                            eprintln!("agent-init: remote bridge connection: {err}");
                        }
                    }) {
                        eprintln!("agent-init: remote bridge worker: {err}");
                    }
                }
            });
            match worker {
                Ok(worker) => crate::mux::lock(&proxy.listeners).push((path, worker)),
                Err(err) => {
                    let _ = fs::remove_file(path);
                    return Err(err);
                }
            }
        }
        Ok(proxy)
    }

    /// Stops accepting, wakes the listeners and removes their socket files.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        for (path, worker) in crate::mux::lock(&self.listeners).drain(..) {
            if UnixStream::connect(&path).is_ok() {
                let _ = worker.join();
            }
            let _ = fs::remove_file(path);
        }
    }
}

impl Drop for RemoteProxy {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<Json>),
    Object(BTreeMap<String, Json>),
}

impl Json {
    fn parse(text: &str) -> Result<Self, &'static str> {
        let mut parser = Parser(text);
        let value = parser.value(0)?;
        parser.whitespace();
        if parser.0.is_empty() { Ok(value) } else { Err("trailing bytes in JSON") }
    }

    fn object<const N: usize>(fields: [(&str, Json); N]) -> Self {
        Self::Object(fields.into_iter().map(|(key, value)| (key.to_owned(), value)).collect())
    }

    fn string(text: &str) -> Self {
        Self::String(text.to_owned())
    }

    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Self::Object(fields) => fields.get(key),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    fn text(&self, key: &str) -> Option<&str> {
        self.get(key)?.as_str()
    }

    fn write_string(out: &mut String, text: &str) {
        use std::fmt::Write;
        out.push('"');
        for c in text.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c < ' ' => write!(out, "\\u{:04x}", c as u32).unwrap(),
                c => out.push(c),
            }
        }
        out.push('"');
    }

    fn write(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Self::Number(text) => out.push_str(text),
            Self::String(text) => Self::write_string(out, text),
            Self::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i != 0 { out.push(','); }
                    item.write(out);
                }
                out.push(']');
            }
            Self::Object(fields) => {
                out.push('{');
                for (i, (key, value)) in fields.iter().enumerate() {
                    if i != 0 { out.push(','); }
                    Self::write_string(out, key);
                    out.push(':');
                    value.write(out);
                }
                out.push('}');
            }
        }
    }

    fn line(&self) -> String {
        let mut line = String::new();
        self.write(&mut line);
        line.push('\n');
        line
    }
}

struct Parser<'a>(&'a str);

impl Parser<'_> {
    fn whitespace(&mut self) {
        self.0 = self.0.trim_start_matches([' ', '\t', '\r', '\n']);
    }

    fn take(&mut self, prefix: &str) -> bool {
        if let Some(rest) = self.0.strip_prefix(prefix) {
            self.0 = rest;
            true
        } else {
            false
        }
    }

    fn value(&mut self, depth: usize) -> Result<Json, &'static str> {
        self.whitespace();
        match self.0.as_bytes().first() {
            Some(b'{' | b'[') if depth == 64 => Err("JSON nested too deep"),
            Some(b'{') => {
                self.0 = &self.0[1..];
                let mut fields = BTreeMap::new();
                self.whitespace();
                if !self.take("}") {
                    loop {
                        self.whitespace();
                        let key = self.string()?;
                        self.whitespace();
                        if !self.take(":") { return Err("expected ':'"); }
                        if fields.insert(key, self.value(depth + 1)?).is_some() {
                            return Err("duplicate JSON key");
                        }
                        self.whitespace();
                        if self.take("}") { break; }
                        if !self.take(",") { return Err("expected ','"); }
                    }
                }
                Ok(Json::Object(fields))
            }
            Some(b'[') => {
                self.0 = &self.0[1..];
                let mut items = Vec::new();
                self.whitespace();
                if !self.take("]") {
                    loop {
                        items.push(self.value(depth + 1)?);
                        self.whitespace();
                        if self.take("]") { break; }
                        if !self.take(",") { return Err("expected ','"); }
                    }
                }
                Ok(Json::Array(items))
            }
            Some(b'"') => self.string().map(Json::String),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ if self.take("true") => Ok(Json::Bool(true)),
            _ if self.take("false") => Ok(Json::Bool(false)),
            _ if self.take("null") => Ok(Json::Null),
            _ => Err("expected a JSON value"),
        }
    }

    fn digits(&mut self) -> bool {
        let len = self.0.len();
        self.0 = self.0.trim_start_matches(|c: char| c.is_ascii_digit());
        self.0.len() != len
    }

    fn number(&mut self) -> Result<Json, &'static str> {
        let start = self.0;
        self.take("-");
        if !self.take("0") && !self.digits() { return Err("expected an integer"); }
        if self.take(".") && !self.digits() { return Err("expected fractional digits"); }
        if self.take("e") || self.take("E") {
            if !self.take("+") { self.take("-"); }
            if !self.digits() { return Err("expected exponent digits"); }
        }
        Ok(Json::Number(start[..start.len() - self.0.len()].to_owned()))
    }

    fn hex4(&mut self) -> Result<u32, &'static str> {
        let hex = self.0.get(..4).filter(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or("expected four hex digits")?;
        self.0 = &self.0[4..];
        u32::from_str_radix(hex, 16).map_err(|_| "invalid Unicode escape")
    }

    fn unicode(&mut self) -> Result<char, &'static str> {
        let high = self.hex4()?;
        let scalar = if (0xd800..=0xdbff).contains(&high) {
            if !self.take("\\u") { return Err("expected a low surrogate"); }
            let low = self.hex4()?;
            if !(0xdc00..=0xdfff).contains(&low) { return Err("invalid low surrogate"); }
            0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00)
        } else {
            high
        };
        char::from_u32(scalar).ok_or("invalid Unicode scalar")
    }

    fn string(&mut self) -> Result<String, &'static str> {
        if !self.take("\"") { return Err("expected a string"); }
        let mut out = String::new();
        loop {
            let end = self.0.find(|c| c == '"' || c == '\\' || c < ' ').ok_or("unterminated string")?;
            out.push_str(&self.0[..end]);
            self.0 = &self.0[end..];
            if self.take("\"") { return Ok(out); }
            if !self.take("\\") { return Err("unescaped control character"); }
            let escape = self.0.chars().next().ok_or("unterminated escape")?;
            self.0 = &self.0[escape.len_utf8()..];
            out.push(match escape {
                '"' | '\\' | '/' => escape,
                'b' => '\u{8}',
                'f' => '\u{c}',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'u' => self.unicode()?,
                _ => return Err("invalid string escape"),
            });
        }
    }
}

struct GateStream {
    reader: BufReader<Box<dyn Read + Send>>,
    writer: Box<dyn Write + Send>,
    closer: Box<dyn Fn() + Send + Sync>,
}

impl GateStream {
    fn open(connect: &Connector) -> io::Result<Self> {
        let HostStream { reader, writer, closer } = connect()?;
        Ok(Self { reader: BufReader::new(reader), writer, closer })
    }

    fn exchange(&mut self, line: &str) -> io::Result<String> {
        self.writer.write_all(line.as_bytes())?;
        self.writer.flush()?;
        let mut reply = String::new();
        self.reader.read_line(&mut reply)?;
        if !reply.ends_with('\n') {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "incomplete gate reply"));
        }
        Ok(reply)
    }
}

impl Drop for GateStream {
    fn drop(&mut self) {
        (self.closer)();
    }
}

struct Gate<'a> {
    connect: &'a Connector,
    stream: Option<GateStream>,
}

impl Gate<'_> {
    /// One gate exchange. A stale stream is reopened and the request sent again only for
    /// `app list`: a lost reply to `app call` may follow an action the host already ran.
    fn request(&mut self, request: Json) -> Result<Json, String> {
        let line = request.line();
        let mut retried = request.text("cmd") != Some("app list");
        let reply = loop {
            let stream = match &mut self.stream {
                Some(stream) => stream,
                None => self.stream.insert(GateStream::open(self.connect).map_err(|e| e.to_string())?),
            };
            match stream.exchange(&line) {
                Ok(reply) => break reply,
                Err(err) => {
                    self.stream = None;
                    if retried { return Err(err.to_string()); }
                    retried = true;
                }
            }
        };
        let Json::Object(mut fields) = Json::parse(&reply)? else {
            return Err("expected a gate reply object".into());
        };
        if let Some(Json::String(err)) = fields.remove("err") {
            return Err(err);
        }
        fields.remove("ok").ok_or_else(|| "missing gate result".into())
    }

    fn list(&mut self) -> Result<Json, String> {
        let Json::Array(rows) = self.request(Json::object([("cmd", Json::string("app list"))]))? else {
            return Err("expected a gate tool list".into());
        };
        let mut tools = Vec::new();
        for row in rows {
            let service = row.text("service").ok_or("missing tool service")?;
            if matches!(service, "ui" | "edit" | "logs" | "inspect" | "hub" | "exec") {
                continue;
            }
            let name = row.text("name").ok_or("missing tool name")?;
            let description = row.text("description").ok_or("missing tool description")?;
            let Some(schema @ Json::Object(_)) = row.get("parameters") else {
                return Err("missing tool schema".into());
            };
            tools.push(Json::object([
                ("name", Json::String(format!("{service}__{name}"))),
                ("description", Json::string(description)),
                ("inputSchema", schema.clone()),
            ]));
        }
        Ok(Json::object([("tools", Json::Array(tools))]))
    }

    fn call(&mut self, params: &Json) -> Result<String, String> {
        let (service, tool) = params.text("name").and_then(|name| name.split_once("__"))
            .filter(|(s, t)| !s.is_empty() && !t.is_empty()).ok_or("expected <service>__<tool>")?;
        let args = match params.get("arguments") {
            Some(args @ Json::Object(_)) => args.clone(),
            None => Json::object([]),
            _ => return Err("tool arguments must be an object".into()),
        };
        let result = self.request(Json::object([
            ("cmd", Json::string("app call")),
            ("service", Json::string(service)),
            ("tool", Json::string(tool)),
            ("args", args),
        ]))?;
        match result {
            Json::String(text) => Ok(text),
            _ => Err("expected text from the gate".into()),
        }
    }
}

fn rpc_error(code: i32, message: &str) -> Json {
    Json::object([("code", Json::Number(code.to_string())), ("message", Json::string(message))])
}

fn dispatch(gate: &mut Gate<'_>, request: &Json) -> Result<Json, Json> {
    let params = request.get("params").unwrap_or(&Json::Null);
    match request.text("method") {
        Some("initialize") => Ok(Json::object([
            ("protocolVersion", Json::string(params.text("protocolVersion").unwrap_or("2025-06-18"))),
            ("capabilities", Json::object([("tools", Json::object([]))])),
            ("serverInfo", Json::object([
                ("name", Json::string("makepad-vm-browser")),
                ("version", Json::string("0.1.0")),
            ])),
        ])),
        Some("ping") => Ok(Json::object([])),
        Some("tools/list") => gate.list().map_err(|err| rpc_error(-32603, &err)),
        Some("tools/call") => {
            let call = gate.call(params);
            let is_error = call.is_err();
            let content = Json::object([
                ("type", Json::string("text")),
                ("text", Json::String(call.unwrap_or_else(|err| err))),
            ]);
            Ok(Json::object([("content", Json::Array(vec![content])), ("isError", Json::Bool(is_error))]))
        }
        _ => Err(rpc_error(-32601, "method not found")),
    }
}

/// Serves newline-delimited MCP on stdio, opening the gate on the first tool request.
pub fn run_mcp_browser(connect: &Connector, mut input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    let mut gate = Gate { connect, stream: None };
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line)? == 0 { return Ok(()); }
        let request = std::str::from_utf8(&line).ok().and_then(|s| Json::parse(s).ok());
        let (id, reply) = match request {
            Some(request) => {
                let Some(id) = request.get("id") else { continue };
                (id.clone(), dispatch(&mut gate, &request))
            }
            None => (Json::Null, Err(rpc_error(-32700, "parse error"))),
        };
        let payload = match reply {
            Ok(value) => ("result", value),
            Err(error) => ("error", error),
        };
        let response = Json::object([("jsonrpc", Json::string("2.0")), ("id", id), payload]);
        output.write_all(response.line().as_bytes())?;
        output.flush()?;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const NAMES: [&str; 4] = ["page", "tabs", "navigate", "new_tab"];
    const PAGE: &str = "title: Example\nurl: https://example.org";

    fn mock_gate(host: UnixListener) -> Vec<String> {
        let (mut client, _) = host.accept().unwrap();
        let mut requests = Vec::new();
        for line in BufReader::new(client.try_clone().unwrap()).lines() {
            let line = line.unwrap();
            let request = Json::parse(&line).unwrap();
            requests.push(line);
            let reply = match request.text("cmd") {
                Some("app list") => {
                    let tools = NAMES.map(|name| format!(
                        r#"{{"service":"browser","name":"{name}","description":"Host {name}","parameters":{{"type":"object"}},"risk":"read"}}"#));
                    format!(r#"{{"ok":[{}]}}"#, tools.join(","))
                }
                Some("app call") if request.text("service") == Some("browser")
                    && request.text("tool").is_some_and(|t| NAMES.contains(&t)) => {
                    if request.text("tool") == Some("page") {
                        r#"{"ok":"title: Example\nurl: https://example.org"}"#.into()
                    } else {
                        r#"{"ok":"done"}"#.into()
                    }
                }
                _ => r#"{"err":"permission denied: unavailable tool","code":"permission_denied"}"#.into(),
            };
            writeln!(client, "{reply}").unwrap();
        }
        requests
    }

    #[test]
    fn guest_remote_proxy_unix_to_vsock_mcp_roundtrip() {
        let dir = std::env::temp_dir().join(format!("mp-bridge-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let host_path = dir.join("host5001.sock");
        let socket = dir.join("browser.sock");
        let host = UnixListener::bind(&host_path).unwrap();
        let server = thread::spawn(move || mock_gate(host));
        drop(UnixListener::bind(&socket).unwrap()); // A stale socket from a previous init.
        let proxy = RemoteProxy::start(vec![(socket.clone(), unix_connector(host_path.clone()))]).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&socket).unwrap().permissions().mode() & 0o777, 0o600);

        let input = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"browser__page","arguments":{}}}
{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"ui__eval"}}
this is not JSON
{"jsonrpc":"2.0","id":5,"method":"foo/bar"}
"#;
        let mut output = Vec::new();
        run_mcp_browser(&unix_connector(socket.clone()), input.as_bytes(), &mut output).unwrap();
        let requests = server.join().unwrap();
        proxy.stop();
        assert!(!socket.exists(), "stopping the proxy removes its socket");
        fs::remove_file(dir.join("host5001.sock")).unwrap();
        fs::remove_dir(&dir).unwrap();

        let replies: Vec<_> = std::str::from_utf8(&output).unwrap().lines()
            .map(|line| Json::parse(line).unwrap()).collect();
        assert_eq!(replies.len(), 6, "notifications have no reply");
        for (reply, id) in replies.iter().zip(["1", "2", "3", "4", "null", "5"]) {
            assert_eq!(reply.text("jsonrpc"), Some("2.0"));
            assert_eq!(reply.get("id"), Some(&Json::parse(id).unwrap()));
        }
        let init = replies[0].get("result").unwrap();
        assert_eq!(init.text("protocolVersion"), Some("2025-03-26"));
        assert_eq!(init.get("serverInfo"), Some(&Json::parse(r#"{"name":"makepad-vm-browser","version":"0.1.0"}"#).unwrap()));

        let Some(Json::Array(tools)) = replies[1].get("result").unwrap().get("tools") else {
            panic!("tools/list must return an array");
        };
        let names: Vec<_> = tools.iter().map(|t| t.text("name").unwrap()).collect();
        assert_eq!(names, ["browser__page", "browser__tabs", "browser__navigate", "browser__new_tab"]);
        assert_eq!(tools[0].text("description"), Some("Host page"));
        assert_eq!(tools[0].get("inputSchema").unwrap().text("type"), Some("object"));
        for (reply, error, text) in [(&replies[2], false, PAGE), (&replies[3], true, "permission denied: unavailable tool")] {
            let result = reply.get("result").unwrap();
            assert_eq!(result.get("isError"), Some(&Json::Bool(error)));
            let Some(Json::Array(content)) = result.get("content") else { panic!("missing content") };
            assert_eq!(content.len(), 1);
            assert_eq!(content[0].text("type"), Some("text"));
            assert_eq!(content[0].text("text"), Some(text));
        }
        assert_eq!(replies[4].get("error"), Some(&rpc_error(-32700, "parse error")));
        assert_eq!(replies[5].get("error"), Some(&rpc_error(-32601, "method not found")));

        let received: Vec<_> = requests.iter().map(|line| Json::parse(line).unwrap()).collect();
        assert_eq!(received.len(), 3, "only the list and two calls reach the gate");
        assert_eq!(received[1], Json::parse(r#"{"cmd":"app call","service":"browser","tool":"page","args":{}}"#).unwrap());
        assert_eq!(received[2], Json::parse(r#"{"cmd":"app call","service":"ui","tool":"eval","args":{}}"#).unwrap());
    }

    #[test]
    fn json_preserves_numbers_and_unicode_and_rejects_ambiguous_values() {
        let value = Json::parse(r#"{"n":-123456789012345678901.2300E+04,"s":"\ud83d\ude00\n\"\\\u0000","v":[null,false,true]}"#).unwrap();
        assert_eq!(value.text("s"), Some("😀\n\"\\\0"));
        assert_eq!(value.get("n"), Some(&Json::Number("-123456789012345678901.2300E+04".into())));
        assert_eq!(Json::parse(&value.line()), Ok(value));
        for bad in [r#"{"a":1,"\u0061":2}"#, r#""\ud800\u0000""#, r#""\udfff""#, r#""\u+001""#,
                    "00", "-01", "1.", "1e+", "[true,]", "{}[]"] {
            assert!(Json::parse(bad).is_err(), "{bad} must be rejected");
        }
        let deepest = "[".repeat(64) + "0" + &"]".repeat(64);
        assert!(Json::parse(&deepest).is_ok());
        assert!(Json::parse(&format!("[{deepest}]")).is_err());
    }

    #[test]
    fn mcp_connects_lazily_and_reopens_a_broken_gate() {
        use std::io::Cursor;
        use std::sync::atomic::AtomicUsize;
        let opens = Arc::new(AtomicUsize::new(0));
        let count = opens.clone();
        let connect: Connector = Arc::new(move || {
            // The first stream breaks mid-frame. The second lists only hidden services.
            let reply = match count.fetch_add(1, Ordering::SeqCst) {
                0 => "{\"ok\":".to_owned(),
                1 => {
                    let rows = ["ui", "edit", "logs", "inspect", "hub", "exec"]
                        .map(|s| format!(r#"{{"service":"{s}","name":"x","description":"","parameters":{{}}}}"#));
                    format!("{{\"ok\":[{}]}}\n", rows.join(","))
                }
                _ => panic!("unexpected gate connection"),
            };
            Ok(HostStream { reader: Box::new(Cursor::new(reply)), writer: Box::new(io::sink()), closer: Box::new(|| {}) })
        });
        let mut output = Vec::new();
        run_mcp_browser(&connect, &b"{\"id\":1,\"method\":\"ping\"}\n{\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"invalid\"}}\n"[..], &mut output).unwrap();
        assert_eq!(opens.load(Ordering::SeqCst), 0);
        let replies: Vec<_> = std::str::from_utf8(&output).unwrap().lines().map(|s| Json::parse(s).unwrap()).collect();
        assert_eq!(replies[0].get("result"), Some(&Json::object([])));
        assert_eq!(replies[1].get("result").unwrap().get("isError"), Some(&Json::Bool(true)));
        output.clear();
        run_mcp_browser(&connect, &b"{\"id\":3,\"method\":\"tools/list\"}\n"[..], &mut output).unwrap();
        assert_eq!(opens.load(Ordering::SeqCst), 2);
        let reply = Json::parse(std::str::from_utf8(&output).unwrap()).unwrap();
        assert_eq!(reply.get("result").unwrap().get("tools"), Some(&Json::Array(Vec::new())));
    }
}
