//! Exercise the real XHR bindings, event loop and worker against an in-memory server.
use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(4);

struct Server {
    hold: Mutex<mpsc::Receiver<()>>,
    requests: Arc<Mutex<Vec<RawHttpRequest>>>,
}
impl NetTransport for Server {
    fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.requests.lock().unwrap().push(req.clone());
        let mut res = match req.url.path() {
            "/json" => RawHttpResponse::new(200, br#"{"answer":42}"#),
            "/bytes" => RawHttpResponse::new(200, [0, 127, 255]),
            "/echo" => RawHttpResponse::new(201, req.body.clone()),
            "/encoding" => RawHttpResponse::new(200, [0x80]),
            "/slow" => {
                self.hold
                    .lock()
                    .unwrap()
                    .recv_timeout(WAIT)
                    .map_err(|_| NetError::NoMockRoute)?;
                RawHttpResponse::new(200, b"late")
            }
            "/auth" => {
                if req
                    .headers
                    .iter()
                    .any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v == "Basic YTpi")
                {
                    return Ok(RawHttpResponse::new(200, b"authorized"));
                }
                let mut res = RawHttpResponse::new(401, b"challenge");
                res.headers
                    .push(("WWW-Authenticate".into(), "Basic realm=\"test\"".into()));
                return Ok(res);
            }
            "/missing" => RawHttpResponse::new(404, b"missing"),
            // The body and the whole Content-Type are what the path names.
            path @ ("/sjis" | "/sjis-declared" | "/latin" | "/xml" | "/untyped") => {
                let (body, kind): (&[u8], &str) = match path {
                    "/sjis" => (b"\x83e\x83X\x83g", "text/html;charset=UTF-8"),
                    "/sjis-declared" => (b"\x83e\x83X\x83g", "text/plain;charset=Shift_JIS"),
                    "/latin" => (b"\xc2\xf0", "text/plain;charset=windows-1252"),
                    "/xml" => (b"<?xml version='1.0' encoding='windows-1252'?><a>\xff</a>", "text/xml"),
                    _ => (b"<a/>", ""),
                };
                let mut res = RawHttpResponse::new(200, body);
                res.headers.push(("Content-Type".into(), kind.into()));
                return Ok(res);
            }
            _ => return Err(NetError::NoMockRoute),
        };
        res.headers.extend([
            ("Content-Length".into(), res.body.len().to_string().into()),
            ("Content-Type".into(), "application/octet-stream".into()),
            ("Set-Cookie".into(), "hidden=1; HttpOnly".into()),
            ("X-Dup".into(), "one".into()),
            ("x-dup".into(), "two".into()),
        ]);
        Ok(res)
    }
}

struct Tab {
    page: PageSession,
    wake: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
    requests: Arc<Mutex<Vec<RawHttpRequest>>>,
}
impl Tab {
    fn new() -> Self {
        Self::with_config(RuntimeConfig::default())
    }
    fn with_config(config: RuntimeConfig) -> Self {
        let (notify, wake) = mpsc::channel();
        let (release, hold) = mpsc::channel();
        let requests = Arc::default();
        let server = Server {
            hold: Mutex::new(hold),
            requests: Arc::clone(&requests),
        };
        let config = RuntimeConfig {
            wake: Some(Arc::new(move || {
                let _ = notify.send(());
            })),
            ..config
        };
        let mut page = PageSession::with_transport(Size::new(400., 200.), config, server);
        page.handle_command(
            PageCommand::LoadHtml {
                base_url: "https://page.test/".into(),
                html: "<!doctype html><title>XHR</title>".into(),
            },
            &mut FixedTextMeasurer,
        );
        Self {
            page,
            wake,
            release,
            requests,
        }
    }
    fn eval(&mut self, source: &str) -> String {
        self.page
            .handle_command(
                PageCommand::EvalJs {
                    id: 1,
                    source: source.into(),
                },
                &mut FixedTextMeasurer,
            )
            .into_iter()
            .find_map(|e| match e {
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                    assert!(ok, "{value} while evaluating {source}");
                    Some(value)
                }
                _ => None,
            })
            .unwrap()
    }
    fn until(&mut self, expr: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let events = self.page.poll(&mut FixedTextMeasurer);
            for e in events {
                if let RuntimeEvent::Page(PageEvent::Console { level, message }) = e {
                    assert!(level < 3, "{message}");
                }
            }
            if self.eval(expr) == "true" {
                return;
            }
            self.wake
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("waiting for {expr}"));
        }
    }
}

#[test]
fn xhr_async_states_headers_body_types_and_gc() {
    let mut t = Tab::new();
    t.page.set_stress_gc(true);
    assert_eq!(
        t.eval(
            r#"
        var x = new XMLHttpRequest(), log = [], uploaded = [];
        x.onreadystatechange = () => log.push('s' + x.readyState);
        x.onloadstart = () => log.push('start');
        x.onprogress = e => log.push(e.type + e.loaded + '/' + e.total + '/' + e.lengthComputable);
        x.addEventListener('load', e => log.push(e.target === x && e instanceof ProgressEvent ? 'load' : 'bad'));
        x.onloadend = () => log.push('end');
        x.upload.onloadstart = e => uploaded.push(e.type);
        x.upload.onprogress = e => uploaded.push(e.loaded);
        x.upload.onloadend = e => uploaded.push(e.type);
        x.open('post','/echo#fragment');
        x.setRequestHeader('X-Sequence','one'); x.setRequestHeader('x-sequence','two');
        x.setRequestHeader('Cookie','forbidden=1');
        x.send('abc');
        [x.OPENED===XMLHttpRequest.OPENED, x instanceof EventTarget, x.upload instanceof XMLHttpRequestUpload,
         x.readyState, x.getResponseHeader('content-type'), x.responseText].join('|')
    "#
        ),
        "true|true|true|1||"
    );
    t.until("log.includes('end')");
    assert_eq!(t.eval("log.join('|')"), "s1|start|s2|s3|progress3/3/true|s4|load|end");
    assert_eq!(t.eval("uploaded.join('|')"), "loadstart|3|loadend");
    assert_eq!(t.eval("[x.status,x.statusText,x.response,x.responseText,x.responseURL,x.getResponseHeader('X-DUP'),x.getResponseHeader('Set-Cookie')].join('|')"),
        "201|Created|abc|abc|https://page.test/echo|one, two|");
    assert_eq!(
        t.eval("x.getAllResponseHeaders().includes('x-dup: one, two\\r\\n')"),
        "true"
    );
    let requests = t.requests.lock().unwrap();
    let req = requests.iter().find(|r| r.url.path() == "/echo").unwrap();
    assert_eq!(req.method, "POST");
    assert_eq!(req.body, b"abc");
    assert!(req
        .headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("x-sequence") && v == "one, two"));
    assert!(!req.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("cookie")));
    drop(requests);

    t.eval(r#"
        var answers = [];
        function get(path,type,check) {
            let xhr = new XMLHttpRequest();
            xhr.open('GET',path); xhr.responseType = type;
            xhr.onload = () => answers.push(check(xhr.response,xhr));
            xhr.send('ignored');
        }
        get('/json','json',(v,x) => (v === x.response && v.answer === 42) ? 'json' : 'bad');
        get('/bytes','arraybuffer',(v,x) => (v === x.response && new Uint8Array(v)[2] === 255) ? 'bytes' : 'bad');
        get('/bytes','blob',(v,x) => (v === x.response && v.size === 3 && v.type === 'application/octet-stream') ? 'blob' : 'bad');
        get('/missing','json',(v,x) => (v === null && x.status === 404) ? 'missing' : 'bad');
    "#);
    t.page.collect_garbage();
    t.until("answers.length===4");
    assert_eq!(t.eval("answers.sort().join()"), "blob,bytes,json,missing");
    assert_eq!(
        t.eval(
            r#"
        function post(body) {
            let x = new XMLHttpRequest();
            x.open('POST','/echo',false); x.send(body); return x.responseText;
        }
        let form = new FormData(); form.append('field','value');
        [post(new Uint8Array([0,72,105]).subarray(1)), post(new Blob(['blob'])),
         post(new URLSearchParams('a=b+c')), post(form).includes('name="field"\r\n\r\nvalue'),
         post(document).includes('<title>XHR</title>')].join('|')
    "#
        ),
        "Hi|blob|a=b+c|true|true"
    );
}

#[test]
fn xhr_abort_reentrant_timeout_network_error_and_sync() {
    let mut t = Tab::new();
    t.eval(
        r#"
        var x = new XMLHttpRequest(), log = [];
        x.onerror = () => log.push('error' + x.status);
        x.onabort = () => log.push('abort'+x.readyState);
        x.ontimeout = () => log.push('timeout');
        x.onload = () => log.push('load'+x.status);
        x.onloadend = () => log.push('end');
        x.open('GET','/bytes'); x.send(); x.abort();
        log.push('reset'+x.readyState); x.open('GET','/unavailable'); x.send();
    "#,
    );
    t.until("log.includes('error0')");
    assert_eq!(t.eval("log.join()"), "abort4,end,reset0,error0,end");
    assert!(t.requests.lock().unwrap().iter().all(|r| r.url.path() != "/bytes"),
        "a request aborted in the sending task reached the transport");

    t.eval(
        r#"
        log.length = 0;
        x.open('GET','/bytes');
        x.onreadystatechange = () => {
            if (x.readyState === 2) {
                x.onreadystatechange = null;
                x.open('GET','/missing');
                x.send();
            }
        };
        x.send();
    "#,
    );
    t.until("log.includes('end')");
    assert_eq!(t.eval("log.join()"), "load404,end");

    t.eval("log.length=0; x.open('GET','/slow'); x.timeout=100; x.send()");
    t.page
        .advance_time(Duration::from_millis(101), false, &mut FixedTextMeasurer);
    assert_eq!(t.eval("log.join()"), "timeout,end");
    t.release.send(()).unwrap();
    assert_eq!(
        t.eval(
            r#"
        function error(f) { try { f(); return 'none' } catch(e) { return e.name } }
        var sync = new XMLHttpRequest(), failures = [error(() => sync.send()),error(() => sync.open('TRACE','/'))];
        sync.timeout = 20; failures.push(error(() => sync.open('GET','/',false)));
        sync.timeout = 0; sync.open('GET','/encoding',false);
        failures.push(error(()=>sync.timeout=1),error(()=>sync.responseType='blob'));
        sync.overrideMimeType('text/plain;charset=windows-1252'); sync.send();
        failures.push(sync.status,sync.readyState,sync.responseText); failures.join()
    "#
        ),
        "InvalidStateError,SecurityError,InvalidAccessError,InvalidAccessError,InvalidAccessError,200,4,€"
    );
    assert_eq!(
        t.eval("sync.open('GET','/auth',false,'a','b'); sync.send(); sync.responseText"),
        "authorized"
    );
    assert_eq!(
        t.eval("sync.open('GET','/bad',false); error(()=>sync.send())"),
        "NetworkError"
    );
    assert_eq!(
        t.eval(
            r#"
        x.timeout = 0;
        x.onabort = () => { x.open('GET','/missing',false); x.send(); };
        x.open('GET','/bytes'); x.send(); x.abort();
        [x.readyState,x.status,x.responseText].join()
    "#
        ),
        "4,404,missing"
    );
}

#[test]
fn xhr_sync_deadline_and_cross_origin_filtering() {
    let mut t = Tab::with_config(RuntimeConfig {
        sync_xhr_timeout: Duration::from_millis(100),
        ..Default::default()
    });
    assert_eq!(
        t.eval(
            r#"
        var x = new XMLHttpRequest(); x.open('GET','/slow',false);
        try { x.send(); 'unexpected success' } catch(e) { [e.name,x.readyState,x.status].join() }
    "#
        ),
        "TimeoutError,4,0"
    );
    t.release.send(()).unwrap();
    t.eval(
        r#"
        var errors = 0; x.onerror = () => { if (x.status === 0 && x.getAllResponseHeaders()==='') errors++; };
        x.open('GET','https://other.test/bytes'); x.withCredentials = true; x.send();
    "#,
    );
    t.until("errors===1");
}

#[test]
fn xhr_override_mime_type_states_and_decoding() {
    let mut t = Tab::new();
    t.eval(
        r#"
        var got = {}, errors = [];
        function refused(x) {
            try { x.overrideMimeType('text/plain'); return 'allowed'; } catch (e) { return e.name; }
        }
        function get(key, path, before, read, type) {
            const x = new XMLHttpRequest();
            if (before !== null) x.overrideMimeType(before);
            x.open('GET', path);
            if (type) x.responseType = type;
            x.onload = () => got[key] = read(x);
            x.send();
            return x;
        }
        const text = x => x.responseText;
        // Set while unsent, the override outlives open().
        get('unsent', '/sjis', 'text/plain;charset=Shift-JIS', text);
        const late = get('headers', '/sjis', null, text);
        late.onreadystatechange = () => {
            if (late.readyState === 2) late.overrideMimeType('text/plain;charset=shift_jis');
            if (late.readyState >= 3) errors.push(refused(late));
        };
        get('bogus', '/latin', 'bogus;charset=Shift_JIS', text);
        get('kept', '/sjis-declared', 'text/xml', text);
        get('unknown', '/latin', 'text/plain;charset=342', text);
        get('utf16', '/latin', 'text/plain;charset=utf-16le', x => x.responseText.charCodeAt(0));
        get('declared', '/xml', null, x => x.responseXML.documentElement.textContent + x.responseText.slice(-5));
        get('textThenXml', '/xml', 'text/plain', x => [x.responseText.length > 0, x.responseXML].join());
        get('xmlThenText', '/untyped', null, x => [x.responseXML.documentElement.tagName, x.responseText].join());
        get('fallback', '/untyped', null, x => x.response.type, 'blob');
        get('invalid', '/untyped', 'bogus', x => x.response.type, 'blob');
        get('serialized', '/untyped', 'TEXT/Plain; Charset=UTF-8', x => x.response.type, 'blob');
    "#,
    );
    t.until("Object.keys(got).length === 12");
    assert_eq!(
        t.eval(
            r#"[got.unsent, got.headers, got.bogus, got.kept, got.unknown, got.utf16, got.declared,
                got.textThenXml, got.xmlThenText, got.fallback, got.invalid, got.serialized].join('|')"#
        ),
        "テスト|テスト|Âð|テスト|\u{fffd}\u{fffd}|61634|ÿÿ</a>|true,|a,<a/>|text/xml|application/octet-stream|text/plain;charset=UTF-8"
    );
    assert_eq!(t.eval("[...new Set(errors)].join()"), "InvalidStateError");
}
