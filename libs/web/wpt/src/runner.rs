#![forbid(unsafe_code)]

//! Serving the tests ([`WptFsTransport`]) and running them on a pool of
//! worker threads ([`run_wpt_cases`]).
//!
//! Each worker keeps one script-free and one scripted `PageSession` and
//! reuses them for every case it takes, so a case costs one navigation, not a
//! thread or a realm. Time inside a page is virtual: timers and animation
//! frames advance a session clock, so an `async_test` or a `reftest-wait`
//! page finishes without sleeping.
use crate::discovery::{parse_metadata, resolve_href};
use crate::shims::{self, REPORT_PREFIX};
use crate::{
    RefRelation, ReftestLink, WptCase, WptCaseResult, WptOutcome, WptReport, WptRunConfig, WptSubtestResult, WptTestKind,
};
use makepad_web_net::{Host, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
use makepad_web_paint::{
    diff_framebuffers, encode_ppm, rasterize_display_list, render_diff_image, PixelDiff, RgbaFramebuffer,
    SoftwareResources, SoftwareTextMeasurer,
};
use makepad_web_runtime::{PageSession, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{Color, DisplayList, PageCommand, PageEvent, Size};
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Virtual time a testharness page gets before it counts as timed out.
const HARNESS_VIRTUAL_MS: f64 = 5_000.0;
/// Animation frames a `reftest-wait` page gets to take the class off.
const REFTEST_WAIT_FRAMES: usize = 200;
const FRAME: Duration = Duration::from_millis(16);
/// How deep a reference's own references are followed.
const MAX_REF_CHAIN: usize = 4;

type Files = HashMap<String, (Vec<u8>, &'static str)>;

struct FsState {
    /// The checkout, canonicalized; files outside it are never served.
    root: Option<PathBuf>,
    files: Arc<Files>,
    fast_shims: bool,
    /// Append [`shims::BODY_ONLOAD_STAND_IN_JS`] to the fast `testharness.js`.
    body_onload_stand_in: bool,
}

/// Serves `http://wpt.test/<path>` from the harness shims, the in-memory
/// files and a WPT checkout, in that order. Nothing else is reachable: other
/// hosts and schemes fail with `NetError::NoMockRoute`, and a path that leaves
/// the checkout (`..`, a symlink out) is a 404.
#[derive(Clone)]
pub struct WptFsTransport {
    state: Arc<FsState>,
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" | "htm" => "text/html; charset=utf-8",
        "xht" | "xhtml" => "text/html; charset=utf-8",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
}

/// An XHTML page as the HTML that builds the same tree; other files as they are.
fn as_html(path: &str, bytes: Vec<u8>) -> Vec<u8> {
    if path.ends_with(".xht") || path.ends_with(".xhtml") {
        crate::xhtml::xhtml_to_html_bytes(&bytes)
    } else {
        bytes
    }
}

impl WptFsTransport {
    /// `root` is a WPT checkout (or none); `files` win over it.
    pub fn new(root: Option<&Path>, files: Arc<HashMap<String, (Vec<u8>, &'static str)>>, fast_shims: bool) -> Self {
        let root = root.and_then(|r| r.canonicalize().ok());
        Self { state: Arc::new(FsState { root, files, fast_shims, body_onload_stand_in: false }) }
    }

    /// Also serves the opt-in `<body onload>` stand-in with the fast harness.
    pub fn with_body_onload_stand_in(self, on: bool) -> Self {
        let s = &self.state;
        Self { state: Arc::new(FsState { root: s.root.clone(), files: s.files.clone(), fast_shims: s.fast_shims, body_onload_stand_in: on }) }
    }

    /// The bytes and content type at `path` (relative to the served root,
    /// `/`-separated; any trailing `?query` is stripped for file lookup).
    pub fn resolve(&self, path: &str) -> Option<(Vec<u8>, &'static str)> {
        let path = path.split(['?', '#']).next().unwrap_or(path).trim_start_matches('/');
        let s = &self.state;
        if let Some((text, ty)) = shims::always(path).or_else(|| s.fast_shims.then(|| shims::fast(path)).flatten()) {
            let mut bytes = text.as_bytes().to_vec();
            if s.body_onload_stand_in && s.fast_shims && path == "resources/testharness.js" {
                bytes.extend_from_slice(shims::BODY_ONLOAD_STAND_IN_JS.as_bytes());
            }
            return Some((bytes, ty));
        }
        if let Some((bytes, ty)) = s.files.get(path) {
            return Some((as_html(path, bytes.clone()), ty));
        }
        // A reference every suite shares stands in when the checkout is a partial one.
        let shared = || shims::shared_reference(path).or_else(|| shims::missing_fallback(path))
            .map(|(text, ty)| (as_html(path, text.as_bytes().to_vec()), ty));
        let Some(root) = s.root.as_ref() else { return shared() };
        if path.split('/').any(|p| p == ".." || p.contains('\\')) {
            return None;
        }
        let Some(full) = root.join(path).canonicalize().ok().filter(|full| full.starts_with(root) && full.is_file()) else {
            return shared();
        };
        let bytes = std::fs::read(&full).ok()?;
        Some((as_html(path, bytes), content_type(path)))
    }
}

impl NetTransport for WptFsTransport {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let url = &req.url;
        let ours = url.scheme() == "http"
            && matches!(url.host(), Some(Host::Domain(d)) if d == "wpt.test")
            && url.port().is_none_or(|p| p == 80);
        if !ours {
            return Err(NetError::NoMockRoute);
        }
        let path = percent_decode(url.path());
        let response = match (req.method.as_str(), self.resolve(&path)) {
            ("GET" | "HEAD", Some((body, ty))) => {
                if body.len() > limits.max_body_bytes {
                    return Err(NetError::ResponseTooLarge);
                }
                let mut r = RawHttpResponse::new(200, if req.method == "HEAD" { Vec::new() } else { body });
                r.headers.push(("Content-Type".into(), ty.into()));
                r
            }
            ("GET" | "HEAD", None) => RawHttpResponse::new(404, b"not found".to_vec()),
            _ => RawHttpResponse::new(405, b"method not allowed".to_vec()),
        };
        Ok(response)
    }
}

pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A parsed JSON value: what `testharnessreport.js` posts and what
/// [`WptReport::to_json`] writes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub(crate) fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub(crate) fn as_arr(&self) -> Option<&Vec<Json>> {
        if let Json::Arr(a) = self { Some(a) } else { None }
    }
    pub(crate) fn as_str(&self) -> Option<&str> {
        if let Json::Str(s) = self { Some(s) } else { None }
    }
    pub(crate) fn as_f64(&self) -> Option<f64> {
        if let Json::Num(n) = self { Some(*n) } else { None }
    }
}

struct JsonParser<'a> {
    b: &'a [u8],
    i: usize,
    depth: usize,
}

impl JsonParser<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn eat(&mut self, lit: &str) -> Option<()> {
        self.b[self.i..].starts_with(lit.as_bytes()).then(|| self.i += lit.len())
    }
    fn value(&mut self) -> Option<Json> {
        self.ws();
        self.depth += 1;
        if self.depth > 512 {
            return None;
        }
        let v = match *self.b.get(self.i)? {
            b'n' => self.eat("null").map(|_| Json::Null),
            b't' => self.eat("true").map(|_| Json::Bool(true)),
            b'f' => self.eat("false").map(|_| Json::Bool(false)),
            b'"' => self.string().map(Json::Str),
            b'[' => {
                self.i += 1;
                let mut items = Vec::new();
                self.ws();
                if self.eat("]").is_none() {
                    loop {
                        items.push(self.value()?);
                        self.ws();
                        if self.eat(",").is_some() {
                            continue;
                        }
                        self.eat("]")?;
                        break;
                    }
                }
                Some(Json::Arr(items))
            }
            b'{' => {
                self.i += 1;
                let mut fields = Vec::new();
                self.ws();
                if self.eat("}").is_none() {
                    loop {
                        self.ws();
                        let k = self.string()?;
                        self.ws();
                        self.eat(":")?;
                        fields.push((k, self.value()?));
                        self.ws();
                        if self.eat(",").is_some() {
                            continue;
                        }
                        self.eat("}")?;
                        break;
                    }
                }
                Some(Json::Obj(fields))
            }
            _ => {
                let s = self.i;
                while self.i < self.b.len() && matches!(self.b[self.i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                    self.i += 1;
                }
                std::str::from_utf8(&self.b[s..self.i]).ok()?.parse().ok().map(Json::Num)
            }
        };
        self.depth -= 1;
        v
    }
    fn hex4(&mut self) -> Option<u32> {
        let h = std::str::from_utf8(self.b.get(self.i..self.i + 4)?).ok()?;
        self.i += 4;
        u32::from_str_radix(h, 16).ok()
    }
    fn string(&mut self) -> Option<String> {
        self.eat("\"")?;
        let mut out = Vec::new();
        loop {
            let c = *self.b.get(self.i)?;
            self.i += 1;
            match c {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => {
                    let e = *self.b.get(self.i)?;
                    self.i += 1;
                    let ch = match e {
                        b'n' => '\n',
                        b't' => '\t',
                        b'r' => '\r',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'u' => {
                            let mut u = self.hex4()?;
                            // A high surrogate pairs only with a following low one; a lone half is U+FFFD.
                            let lo = self.b.get(self.i..self.i + 6).filter(|t| t.starts_with(b"\\u")).and_then(|t| {
                                std::str::from_utf8(&t[2..]).ok().and_then(|h| u32::from_str_radix(h, 16).ok())
                            });
                            if let (true, Some(lo @ 0xdc00..=0xdfff)) = ((0xd800..0xdc00).contains(&u), lo) {
                                self.i += 6;
                                u = 0x10000 + ((u - 0xd800) << 10) + (lo - 0xdc00);
                            }
                            char::from_u32(u).unwrap_or('\u{fffd}')
                        }
                        e => e as char,
                    };
                    let mut buf = [0; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
                c => out.push(c),
            }
        }
    }
}

pub(crate) fn parse_json(text: &str) -> Option<Json> {
    let mut p = JsonParser { b: text.as_bytes(), i: 0, depth: 0 };
    let v = p.value()?;
    p.ws();
    (p.i == p.b.len()).then_some(v)
}

/// One `PageSession` and the pictures its frames name.
struct Session {
    page: PageSession,
    scripted: bool,
    origin: String,
    resources: SoftwareResources,
    measurer: SoftwareTextMeasurer,
    console: Vec<String>,
    commands: Vec<String>,
    input: crate::testdriver::InputState,
    eval_results: Vec<(u64, bool, String)>,
}

impl Session {
    fn new(viewport: Size, server: &crate::WptLoopbackServer, enable_js: bool) -> Self {
        let config = RuntimeConfig { enable_js, fetch_workers: 2, enable_ahem_font: true, ..RuntimeConfig::default() };
        Self {
            page: PageSession::with_transport(viewport, config, server.transport()),
            scripted: enable_js,
            origin: server.origin(),
            resources: SoftwareResources::default(),
            measurer: SoftwareTextMeasurer::default(),
            console: Vec::new(),
            commands: Vec::new(),
            input: Default::default(),
            eval_results: Vec::new(),
        }
    }

    fn take(&mut self, mut events: Vec<RuntimeEvent>) {
        const MAX_FONT_REFLOW_POLLS: usize = 16;
        // A reflow poll can deliver another face. Lay out against each new font snapshot.
        for _ in 0..MAX_FONT_REFLOW_POLLS {
            if !self.take_events(events) { return; }
            self.measurer.fonts = self.resources.fonts.clone();
            self.page.invalidate_fonts();
            events = self.page.poll(&mut self.measurer);
        }
        if self.take_events(events) {
            self.measurer.fonts = self.resources.fonts.clone();
            self.page.invalidate_fonts();
            eprintln!("wpt: font changes continued after {MAX_FONT_REFLOW_POLLS} reflow polls, layout pending");
        }
    }

    fn take_events(&mut self, events: Vec<RuntimeEvent>) -> bool {
        let mut fonts_changed = false;
        for e in events {
            match e {
                RuntimeEvent::Resource(op) => match op {
                    ResourceOp::Clear => {
                        self.resources.images.clear();
                        self.resources.canvases.clear();
                        self.resources.svgs.clear();
                        fonts_changed |= self.resources.fonts.clear();
                    }
                    ResourceOp::PutFont { handle, family, weight_min, weight_max, italic, unicode_ranges, sfnt_bytes } => {
                        fonts_changed |= self.resources.fonts.put(handle.0, &family, weight_min, weight_max, italic, &unicode_ranges, &sfnt_bytes);
                    }
                    ResourceOp::RemoveFont { handle } => {
                        fonts_changed |= self.resources.fonts.remove(handle.0);
                    }
                    ResourceOp::SetFontOrder { handles } => {
                        let order: Vec<_> = handles.into_iter().map(|h| h.0).collect();
                        fonts_changed |= self.resources.fonts.set_order(&order);
                    }
                    ResourceOp::PutImageRgba { handle, width, height, rgba } => {
                        self.resources.images.insert(handle, RgbaFramebuffer { width, height, rgba });
                    }
                    ResourceOp::PutCanvasRgba { handle, width, height, rgba } => {
                        self.resources.canvases.insert(handle, RgbaFramebuffer { width, height, rgba });
                    }
                    ResourceOp::RemoveCanvas { handle } => {
                        self.resources.canvases.remove(&handle);
                    }
                    ResourceOp::PutSvg { handle, source } => {
                        self.resources.put_svg(handle, &source);
                    }
                    ResourceOp::RemoveSvg { handle } => {
                        self.resources.remove_svg(handle);
                    }
                    _ => {}
                },
                RuntimeEvent::Page(PageEvent::Console { message, .. }) => {
                    if let Some(cmd) = message.strip_prefix(crate::testdriver::PREFIX) { self.commands.push(cmd.into()); }
                    else { self.console.push(message); }
                }
                RuntimeEvent::Page(PageEvent::EvalResult { id, ok, value }) => self.eval_results.push((id, ok, value)),
                _ => {}
            }
        }
        fonts_changed
    }

    fn dispatch_input(&mut self) {
        for cmd in std::mem::take(&mut self.commands) {
            let Some((id, plan)) = self.input.decode(&cmd) else { continue };
            let reply = match plan {
                Ok(ticks) => {
                    for tick in ticks {
                        for input in tick.events {
                            let ev = self.page.handle_command(PageCommand::Input(input), &mut self.measurer);
                            self.take(ev);
                        }
                        let ev = self.page.advance_time(tick.duration, true, &mut self.measurer);
                        self.take(ev);
                    }
                    format!("window.__wptTdResolve({id})")
                }
                Err(reason) => format!("window.__wptTdReject({id}, '{reason}')"),
            };
            self.eval(0, &reply);
        }
    }

    /// Loads `path`; false when it is still loading at `deadline`.
    fn load(&mut self, path: &str, deadline: Instant) -> bool {
        self.console.clear();
        self.commands.clear();
        self.input = Default::default();
        self.eval_results.clear();
        let url = format!("{}/{path}", self.origin);
        let ev = self.page.handle_command(PageCommand::Navigate { url }, &mut self.measurer);
        self.take(ev);
        let mut advanced = Duration::ZERO;
        let slice = Duration::from_millis(if self.scripted { 5 } else { 25 });
        while self.page.is_loading() && Instant::now() < deadline {
            if !self.commands.is_empty() { self.dispatch_input(); continue }
            let due = self.scripted && (self.page.has_pending_raf() || self.page.next_wakeup().is_some());
            if due && advanced.as_secs_f64() * 1000.0 < HARNESS_VIRTUAL_MS {
                self.frame();
                advanced += FRAME;
            }
            if self.page.is_loading() && self.commands.is_empty() {
                // A wakeup can also be the wall-clock first-paint deadline for a
                // pending stylesheet. Give the fetch worker time even after a frame.
                let poll = if due { Duration::from_millis(1) } else { slice };
                let ev = self.page.poll_until_idle(&mut self.measurer, poll.min(deadline.saturating_duration_since(Instant::now())));
                self.take(ev);
            }
        }
        !self.page.is_loading()
    }

    fn eval(&mut self, id: u64, source: &str) -> Option<String> {
        let ev = self.page.handle_command(PageCommand::EvalJs { id, source: source.into() }, &mut self.measurer);
        self.take(ev);
        let at = self.eval_results.iter().position(|(i, ..)| *i == id)?;
        let (_, ok, value) = self.eval_results.remove(at);
        ok.then_some(value)
    }

    fn frame(&mut self) {
        let ev = self.page.advance_time(FRAME, true, &mut self.measurer);
        self.take(ev);
    }

    fn snapshot(&self) -> Option<RgbaFramebuffer> {
        self.page.display_list().map(|list| rasterize_display_list(list, &self.resources))
    }

    fn report(&self) -> Option<&str> {
        self.console.iter().rev().find_map(|l| l.strip_prefix(REPORT_PREFIX))
    }

    fn errors(&self) -> String {
        let errors: Vec<&str> = self.console.iter().filter(|l| !l.starts_with(REPORT_PREFIX)).map(String::as_str).take(3).collect();
        errors.join(" | ")
    }
}

/// What a check found; folded into a [`WptCaseResult`].
struct Verdict {
    outcome: WptOutcome,
    detail: String,
    diff: Option<PixelDiff>,
    subtests: Vec<WptSubtestResult>,
}

impl Verdict {
    fn new(outcome: WptOutcome, detail: impl Into<String>) -> Self {
        Self { outcome, detail: detail.into(), diff: None, subtests: Vec::new() }
    }
}

struct Worker<'a> {
    transport: &'a crate::WptLoopbackServer,
    config: &'a WptRunConfig,
    static_session: Option<Session>,
    scripted: Option<Session>,
    next_eval: u64,
}

impl Worker<'_> {
    fn session(&mut self, scripted: bool) -> &mut Session {
        let (viewport, transport) = (self.config.viewport, self.transport);
        let slot = if scripted { &mut self.scripted } else { &mut self.static_session };
        slot.get_or_insert_with(|| Session::new(viewport, transport, scripted))
    }

    fn page_has_script(&self, path: &str) -> (bool, Vec<ReftestLink>) {
        let Some((bytes, _)) = self.transport.resolve(path) else { return (false, Vec::new()) };
        let meta = parse_metadata(&String::from_utf8_lossy(&bytes));
        let refs = meta.links.iter().map(|(relation, href)| ReftestLink {
            relation: *relation,
            ref_path: resolve_href(path, href),
            fuzzy: meta.fuzzy_for(href),
        });
        (meta.has_script, refs.collect())
    }

    /// Renders `path` as a reftest screenshot: after load, after
    /// `reftest-wait` comes off, with the frame's pictures.
    fn render(&mut self, path: &str, scripted: bool, deadline: Instant) -> Result<RgbaFramebuffer, Verdict> {
        self.next_eval += 2;
        let (id, rendered_id) = (self.next_eval - 1, self.next_eval);
        let s = self.session(scripted);
        if !s.load(path, deadline) {
            return Err(Verdict::new(WptOutcome::Timeout, format!("{path} did not finish loading")));
        }
        if scripted {
            s.dispatch_input();
            s.frame();
            let check = "document.documentElement.classList.contains('reftest-wait')";
            if s.eval(id, check).as_deref() == Some("true") {
                // WPT reftest spec: fire `TestRendered` on the root element after the initial render.
                let _ = s.eval(rendered_id, "document.documentElement.dispatchEvent(new Event('TestRendered'))");
                s.frame();
                let mut frames = 0;
                let mut waited = 0.0;
                while s.eval(id, check).as_deref() == Some("true") {
                    if frames == REFTEST_WAIT_FRAMES || waited >= HARNESS_VIRTUAL_MS || Instant::now() >= deadline {
                        return Err(Verdict::new(WptOutcome::Timeout, format!("{path} kept reftest-wait")));
                    }
                    s.dispatch_input();
                    if s.page.is_loading() && !s.page.has_pending_raf() {
                        let ev = s.page.poll_until_idle(&mut s.measurer, Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())));
                        s.take(ev);
                    }
                    let step = if s.page.has_pending_raf() || s.page.is_loading() {
                        FRAME
                    } else if let Some(wake) = s.page.next_wakeup() {
                        wake.clamp(FRAME, Duration::from_millis(250))
                    } else {
                        FRAME
                    };
                    let ev = s.page.advance_time(step, true, &mut s.measurer);
                    s.take(ev);
                    waited += step.as_secs_f64() * 1000.0;
                    frames += 1;
                }
            }
        }
        s.snapshot().ok_or_else(|| Verdict::new(WptOutcome::Error, format!("{path} painted no frame")))
    }

    /// Compares `test` against `refs` (any match, every mismatch), following
    /// a reference's own references up to [`MAX_REF_CHAIN`] deep.
    fn compare(
        &mut self,
        id: &str,
        test: &RgbaFramebuffer,
        refs: &[ReftestLink],
        variant: &str,
        depth: usize,
        deadline: Instant,
    ) -> Result<Verdict, Verdict> {
        let mut match_seen = false;
        let mut matched = false;
        let mut first_fail: Option<(Verdict, RgbaFramebuffer)> = None;
        let mut last_diff = None;
        for link in refs {
            if link.relation == RefRelation::Match && matched {
                continue;
            }
            let ref_path = if variant.is_empty() || link.ref_path.contains(['?', '#']) {
                std::borrow::Cow::Borrowed(link.ref_path.as_str())
            } else {
                std::borrow::Cow::Owned(format!("{}{variant}", link.ref_path))
            };
            let (reference, chain) = if link.ref_path == "about:blank" {
                let blank = DisplayList { viewport: self.config.viewport, background: Color::WHITE, ..Default::default() };
                (rasterize_display_list(&blank, &SoftwareResources::default()), Vec::new())
            } else {
                let (scripted, chain) = self.page_has_script(&ref_path);
                if self.transport.resolve(&link.ref_path).is_none() {
                    return Err(Verdict::new(WptOutcome::Error, format!("missing reference {}", link.ref_path)));
                }
                (self.render(&ref_path, scripted, deadline)?, chain)
            };
            let diff = diff_framebuffers(test, &reference);
            last_diff = Some(diff);
            let within = link.fuzzy.matches(&diff);
            let ok = match link.relation {
                RefRelation::Match => {
                    match_seen = true;
                    within && (depth + 1 >= MAX_REF_CHAIN || chain.is_empty()
                        || self.compare(id, &reference, &chain, variant, depth + 1, deadline)?.outcome == WptOutcome::Pass)
                }
                RefRelation::Mismatch => !within,
            };
            if ok {
                matched |= link.relation == RefRelation::Match;
            } else if first_fail.is_none() {
                let what = if link.relation == RefRelation::Match { "differs from" } else { "is the same as" };
                let mut v = Verdict::new(WptOutcome::Fail, format!(
                    "{what} {}: {} pixels differ, max channel delta {}", link.ref_path, diff.diff_pixels, diff.max_channel_delta
                ));
                v.diff = Some(diff);
                if link.relation == RefRelation::Mismatch {
                    if depth == 0 {
                        self.dump(id, test, &reference);
                    }
                    return Ok(v);
                }
                first_fail = Some((v, reference));
            }
        }
        if match_seen && !matched {
            // Dumps only once no other reference matched: the final outcome is a failure.
            let Some((v, reference)) = first_fail else { return Ok(Verdict::new(WptOutcome::Fail, "no reference matched")) };
            if depth == 0 {
                self.dump(id, test, &reference);
            }
            return Ok(v);
        }
        let mut v = Verdict::new(WptOutcome::Pass, "");
        v.diff = last_diff;
        Ok(v)
    }

    fn dump(&self, id: &str, test: &RgbaFramebuffer, reference: &RgbaFramebuffer) {
        let Some(dir) = &self.config.dump_diff_dir else { return };
        let stem = id.replace(['/', '\\'], "__");
        let _ = std::fs::create_dir_all(dir);
        for (kind, fb) in [("test", test), ("ref", reference)] {
            let _ = std::fs::write(dir.join(format!("{stem}.{kind}.ppm")), encode_ppm(fb));
        }
        let _ = std::fs::write(dir.join(format!("{stem}.diff.ppm")), encode_ppm(&render_diff_image(test, reference)));
    }

    fn reftest(&mut self, case: &WptCase, path: &str, deadline: Instant) -> Verdict {
        let test = match self.render(path, case.has_script, deadline) {
            Ok(fb) => fb,
            Err(v) => return v,
        };
        let variant = path.strip_prefix(&case.rel_path).unwrap_or("");
        match self.compare(&case.id, &test, &case.refs, variant, 0, deadline) {
            Ok(v) | Err(v) => v,
        }
    }

    /// Runs a `check-layout-th.js` or `testharness.js` page until its
    /// report line, advancing virtual time while it waits.
    fn harness(&mut self, path: &str, deadline: Instant) -> Verdict {
        let s = self.session(true);
        if !s.load(path, deadline) {
            return Verdict::new(WptOutcome::Timeout, "page did not finish loading");
        }
        let mut waited = 0.0;
        while s.report().is_none() {
            if !s.commands.is_empty() && Instant::now() < deadline {
                s.dispatch_input();
                continue;
            }
            let idle = s.commands.is_empty() && !s.page.has_pending_raf() && s.page.next_wakeup().is_none();
            if idle || waited >= HARNESS_VIRTUAL_MS || Instant::now() >= deadline {
                let why = if idle { "no report and nothing left to run" } else { "no report in time" };
                let errors = s.errors();
                return Verdict::new(WptOutcome::Timeout, if errors.is_empty() { why.to_owned() } else { format!("{why}: {errors}") });
            }
            let step = s.page.next_wakeup().unwrap_or(FRAME).clamp(Duration::ZERO, FRAME);
            let ev = s.page.advance_time(step, true, &mut s.measurer);
            s.take(ev);
            waited += step.as_secs_f64() * 1000.0 + 0.001;
        }
        let report = s.report().unwrap_or("");
        let Some(json) = parse_json(report) else {
            return Verdict::new(WptOutcome::Error, "unreadable report");
        };
        let subtests: Vec<WptSubtestResult> = json.get("tests").and_then(Json::as_arr).map_or_else(Vec::new, |tests| {
            tests.iter().map(|t| WptSubtestResult {
                name: t.get("name").and_then(Json::as_str).unwrap_or("").to_owned(),
                passed: t.get("status").and_then(Json::as_f64) == Some(0.0),
                message: t.get("message").and_then(Json::as_str).map(str::to_owned),
            }).collect()
        });
        let harness_status = json.get("status").and_then(Json::as_f64).unwrap_or(0.0);
        let failed: Vec<&WptSubtestResult> = subtests.iter().filter(|t| !t.passed).collect();
        let mut v = if harness_status != 0.0 {
            let message = json.get("message").and_then(Json::as_str).unwrap_or("harness error");
            Verdict::new(WptOutcome::Error, format!("harness status {harness_status}: {message}"))
        } else if subtests.is_empty() {
            Verdict::new(WptOutcome::Error, "no subtests")
        } else if let Some(first) = failed.first() {
            Verdict::new(WptOutcome::Fail, format!(
                "{}/{} subtests failed; {}: {}", failed.len(), subtests.len(), first.name, first.message.as_deref().unwrap_or("")
            ))
        } else {
            Verdict::new(WptOutcome::Pass, format!("{} subtests", subtests.len()))
        };
        v.subtests = subtests;
        v
    }

    fn run(&mut self, case: &WptCase) -> WptCaseResult {
        let started = Instant::now();
        let verdict = if let Some(reason) = &case.skip_reason {
            Verdict::new(WptOutcome::Skip, reason.clone())
        } else {
            let deadline = started + self.config.per_test_timeout;
            match catch_unwind(AssertUnwindSafe(|| {
                let mut run = |path: &str| match case.kind {
                    WptTestKind::Reftest => self.reftest(case, path, deadline),
                    WptTestKind::CheckLayout | WptTestKind::Testharness => self.harness(path, deadline),
                };
                if case.variants.is_empty() { return run(&case.rel_path) }
                let base = case.rel_path.split(['?', '#']).next().unwrap_or(&case.rel_path);
                let mut subtests = Vec::new();
                let mut verdict = Verdict::new(WptOutcome::Pass, "");
                for variant in &case.variants {
                    let path = format!("{base}{variant}");
                    verdict = run(&path);
                    for t in &mut verdict.subtests { t.name = format!("{path}: {}", t.name) }
                    subtests.append(&mut verdict.subtests);
                    if verdict.outcome != WptOutcome::Pass {
                        verdict.detail = format!("{path}: {}", verdict.detail);
                        break;
                    }
                }
                verdict.subtests = subtests;
                verdict
            })) {
                Ok(v) => v,
                Err(panic) => {
                    // The sessions may be half-way through a change: start over.
                    self.static_session = None;
                    self.scripted = None;
                    let what = panic.downcast_ref::<&str>().map(|s| s.to_string())
                        .or_else(|| panic.downcast_ref::<String>().cloned()).unwrap_or_default();
                    Verdict::new(WptOutcome::Error, format!("panic: {what}"))
                }
            }
        };
        WptCaseResult {
            id: case.id.clone(),
            module: case.module.clone(),
            kind: case.kind,
            outcome: verdict.outcome,
            elapsed_us: started.elapsed().as_micros() as u64,
            detail: verdict.detail,
            diff: verdict.diff,
            subtests: verdict.subtests,
        }
    }
}

/// Runs the cases `config` selects on `config.threads` workers and scores
/// them. Results keep the order of `cases`.
pub fn run_wpt_cases(
    cases: &[WptCase],
    virtual_files: Arc<HashMap<String, (Vec<u8>, &'static str)>>,
    config: &WptRunConfig,
) -> WptReport {
    let started = Instant::now();
    let selected = config.select(cases);
    let transport = crate::WptLoopbackServer::start(config.wpt_root.as_deref(), virtual_files, config.use_fast_shims, config.body_onload_stand_in);
    let cursor = AtomicUsize::new(0);
    let slots: Mutex<Vec<Option<WptCaseResult>>> = Mutex::new(vec![None; selected.len()]);
    let threads = config.threads.max(1).min(selected.len().max(1));
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let mut worker = Worker {
                    transport: &transport,
                    config,
                    static_session: None,
                    scripted: None,
                    next_eval: 0,
                };
                loop {
                    let i = cursor.fetch_add(1, Ordering::Relaxed);
                    let Some(case) = selected.get(i) else { break };
                    let result = worker.run(case);
                    slots.lock().unwrap_or_else(|e| e.into_inner())[i] = Some(result);
                }
            });
        }
    });
    let results = slots.into_inner().unwrap_or_else(|e| e.into_inner()).into_iter().flatten().collect();
    WptReport::from_results(results, started.elapsed().as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trips_the_report_shapes() {
        let v = parse_json(r#"{"status":0,"message":null,"tests":[{"name":"a \"q\" é😀","status":1,"message":"x\ny"}],"n":-1.5e2}"#).unwrap();
        let t = &v.get("tests").unwrap().as_arr().unwrap()[0];
        assert_eq!(t.get("name").unwrap().as_str(), Some("a \"q\" é😀"));
        assert_eq!(t.get("message").unwrap().as_str(), Some("x\ny"));
        assert_eq!(v.get("n").unwrap().as_f64(), Some(-150.0));
        assert_eq!(v.get("message"), Some(&Json::Null));
        assert!(parse_json("{\"a\":1} x").is_none());
        assert!(parse_json(&"[".repeat(2000)).is_none());
        assert_eq!(percent_decode("/a%20b/%zz"), "/a b/%zz");
    }
}
