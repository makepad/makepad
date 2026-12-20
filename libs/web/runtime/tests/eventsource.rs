#![forbid(unsafe_code)]
//! The test owns the sending end of the actual transport pipe. No end frame
//! is sent until the script has observed the first event.
use makepad_web_net::{BodyWriter, CancelToken, Headers, IncomingBody, NetError, NetLimits, NetTransport,
    RawHttpRequest, RawHttpResponse, StreamHead, StreamRequest, StreamResponse};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);

struct Exchange {
    headers: Headers,
    body: BodyWriter,
    cancel: CancelToken,
}

impl Exchange {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

struct Transport(mpsc::Sender<Exchange>);

impl NetTransport for Transport {
    fn round_trip(&self, _: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        Err(NetError::NoMockRoute)
    }

    fn round_trip_stream(&self, req: StreamRequest, cancel: CancelToken) -> Result<StreamResponse, NetError> {
        let path = req.url.path();
        if req.method != "GET" || !path.starts_with("/events") { return Err(NetError::NoMockRoute); }
        let status = if path == "/events/stop" { 204 } else { 200 };
        let mime = if path == "/events/wrong" { "text/plain" } else { "text/event-stream; charset=utf-8" };
        let allow = if path == "/events/wildcard" { "*" } else { "https://page.test" };
        let headers = vec![("Content-Type".into(), mime.into()), ("Access-Control-Allow-Origin".into(), allow.into()),
            ("Access-Control-Allow-Credentials".into(), "true".into())];
        let (writer, body) = IncomingBody::pipe(req.window, cancel.clone())?;
        self.0.send(Exchange { headers: req.headers, body: writer, cancel }).map_err(|_| NetError::Aborted)?;
        Ok(StreamResponse { head: StreamHead { status, status_text: None, headers, peer_ip: None }, body })
    }
}

struct Tab {
    page: PageSession,
    wake: mpsc::Receiver<()>,
    requests: mpsc::Receiver<Exchange>,
}

impl Tab {
    fn new(html: &str) -> Self {
        let (tx, wake) = mpsc::channel();
        let (transport, requests) = mpsc::channel();
        let config = RuntimeConfig { wake: Some(Arc::new(move || { let _ = tx.send(()); })), ..Default::default() };
        let mut page = PageSession::with_transport(Size::new(480., 320.), config, Transport(transport));
        page.handle_command(PageCommand::LoadHtml { base_url: "https://page.test/base".into(), html: html.into() }, &mut FixedTextMeasurer);
        page.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
        Self { page, wake, requests }
    }

    fn eval(&mut self, source: &str) -> String {
        let events = self.page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                assert!(ok, "{source}: {value}");
                Some(value)
            }
            _ => None,
        }).expect("script result")
    }

    fn until(&mut self, done: &str) {
        let end = Instant::now() + WAIT;
        while self.eval(done) != "true" {
            let time = end.saturating_duration_since(Instant::now());
            assert!(!time.is_zero(), "waiting for {done}");
            let _ = self.wake.recv_timeout(self.page.next_wakeup().map_or(time, |due| due.min(time)));
            self.page.poll(&mut FixedTextMeasurer);
        }
    }
}

#[test]
fn live_event_before_eof_reconnects_with_committed_id_and_cancels_from_listener() {
    let mut tab = Tab::new("");
    assert_eq!(tab.eval(r#"
        var log = [], es = new EventSource('https://events.test/events', {withCredentials: true});
        es.onopen = () => log.push('open-' + es.readyState);
        es.onerror = () => log.push('error-' + es.readyState);
        es.addEventListener('token', e => log.push([e.data, e.origin, e.lastEventId, e.isTrusted,
            e instanceof MessageEvent, e.target === es].join('/')));
        es.onmessage = e => { log.push(e.lastEventId + ':' + e.data); es.close(); };
        [es instanceof EventTarget, es.url, es.withCredentials, es.readyState === EventSource.CONNECTING].join()
    "#), "true,https://events.test/events,true,true");
    let mut first = tab.requests.recv_timeout(WAIT).unwrap();
    assert_eq!(first.header("Accept"), Some("text/event-stream"));
    assert_eq!(first.header("Origin"), Some("https://page.test"));
    assert!(first.header("Last-Event-ID").is_none());
    tab.until("es.readyState === es.OPEN");
    tab.page.collect_garbage();
    let payload = "\u{feff}:ping\r\nretry: 250\rretry: +7\nid: 42\nid: bad\0id\r\nevent: token\r\ndata: 🌱\r\ndata: token\r\n\r\nid: partial\n";
    for b in payload.as_bytes() { assert_eq!(first.body.try_write(&[*b]).unwrap(), 1); }
    tab.until("log.length === 2");
    assert_eq!(tab.eval("log.join('|')"), "open-1|🌱\ntoken/https://events.test/42/true/true/true");
    assert!(!first.cancel.is_cancelled());
    first.body.finish(vec![]).unwrap();
    tab.until("log.length === 3");
    assert_eq!(tab.eval("log[2]"), "error-0");
    tab.page.advance_time(Duration::from_millis(200), false, &mut FixedTextMeasurer);
    assert!(tab.requests.try_recv().is_err());
    tab.page.advance_time(Duration::from_millis(51), false, &mut FixedTextMeasurer);
    let mut next = tab.requests.recv_timeout(WAIT).unwrap();
    assert_eq!(next.header("Last-Event-ID"), Some("42"));
    next.body.write(b"data: done\n\ndata: ignored\n\n").unwrap();
    tab.until("es.readyState === EventSource.CLOSED");
    assert_eq!(tab.eval("log.slice(3).join('|')"), "open-1|42:done");
    assert!(next.cancel.is_cancelled());
    assert!(matches!(next.body.try_write(b"late"), Err(NetError::Aborted)));
    tab.page.advance_time(Duration::from_secs(5), false, &mut FixedTextMeasurer);
    assert!(tab.requests.try_recv().is_err());
}

#[test]
fn frame_navigation_retires_a_live_reader_and_its_callbacks() {
    let mut tab = Tab::new("<iframe id=f srcdoc='<p>original</p>'></iframe>");
    tab.until("f.contentDocument.querySelector('p')?.textContent === 'original'");
    tab.eval(r#"
        var seen = [], es = new f.contentWindow.EventSource('/events');
        es.onmessage = e => seen.push(e.data);
        es.onerror = () => seen.push('late error');
    "#);
    let mut live = tab.requests.recv_timeout(WAIT).unwrap();
    live.body.write(b"data: before\n\n").unwrap();
    tab.until("seen.length === 1");
    assert_eq!(tab.eval("seen.join()"), "before");
    tab.eval("f.srcdoc = '<p>new document</p>'; 0");
    tab.until("f.contentDocument.querySelector('p')?.textContent === 'new document'");
    assert_eq!(tab.eval("es.readyState === EventSource.CLOSED"), "true");
    assert!(live.cancel.is_cancelled());
    assert!(matches!(live.body.try_write(b"data: after\n\n"), Err(NetError::Aborted)));
    tab.page.advance_time(Duration::from_secs(5), false, &mut FixedTextMeasurer);
    assert_eq!(tab.eval("seen.join()"), "before");
    assert!(tab.requests.try_recv().is_err());
}

#[test]
fn terminal_responses_and_csp_never_reconnect() {
    let mut tab = Tab::new("<meta http-equiv=Content-Security-Policy content=\"connect-src https://events.test\">");
    assert_eq!(tab.eval(r#"
        var errors = [], opens = [], sources = [];
        for (const path of ['wrong', 'stop', 'wildcard', 'blocked']) {
            const url = path === 'blocked' ? '/events' : 'https://events.test/events/' + path;
            const source = new EventSource(url, {withCredentials: true});
            source.onopen = () => opens.push(path);
            source.onerror = () => errors.push(path + '-' + source.readyState);
            sources.push(source);
        }
        try { new EventSource('http://['); 'bad' } catch (e) { e.name }
    "#), "SyntaxError");
    tab.until("errors.length === 4");
    assert_eq!(tab.eval("errors.sort().join()"), "blocked-2,stop-2,wildcard-2,wrong-2");
    tab.page.advance_time(Duration::from_secs(5), false, &mut FixedTextMeasurer);
    let requests: Vec<_> = tab.requests.try_iter().collect();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|r| r.cancel.is_cancelled()));
    assert_eq!(tab.eval("opens.length"), "0");
}
