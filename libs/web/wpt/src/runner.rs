#![forbid(unsafe_code)]

//! Serving the tests ([`WptFsTransport`]) and running them on a pool of
//! worker threads ([`run_wpt_cases`]).
//!
//! Each worker keeps one script-free and one scripted `PageSession` and
//! reuses them for every case it takes, so a case costs one navigation, not a
//! thread or a realm. Time inside a page is virtual: timers and animation
//! frames advance a session clock, so an `async_test` or a `reftest-wait`
//! page finishes without sleeping.
use crate::discovery::{is_print, metadata, resolve_href, PageMetadata};
use crate::shims::{self, REPORT_PREFIX};
use crate::testdriver::{reply_script, Command};
use crate::{
    RefRelation, ReftestLink, WptCase, WptCaseResult, WptOutcome, WptReport, WptRunConfig, WptSubtestResult, WptTestKind,
};
use makepad_web_net::{Host, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
use makepad_web_paint::{
    diff_framebuffers, encode_ppm, rasterize_display_list, render_diff_image, PixelDiff, RgbaFramebuffer,
    SoftwareResources, SoftwareTextMeasurer,
};
use makepad_web_runtime::{PageSession, PrintSettings, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{Color, DisplayList, EdgeSizes, PageCommand, PageEvent, Size};
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Virtual time a testharness page gets before it counts as timed out, as wptrunner allows, and
/// what one with `<meta name=timeout content=long>` gets.
const HARNESS_VIRTUAL_MS: f64 = 10_000.0;
const LONG_HARNESS_VIRTUAL_MS: f64 = 60_000.0;
/// Animation frames a `reftest-wait` page gets to take the class off.
const REFTEST_WAIT_FRAMES: usize = 200;
const FRAME: Duration = Duration::from_millis(16);
/// The paper of print reftests: 5 by 3 inches with margins of half an inch.
const PAPER: PrintSettings = PrintSettings { page: Size::new(480.0, 288.0), margins: EdgeSizes::all(48.0) };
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
        // Use the runtime's XML document parser for CSS tests and references.
        // Top-level application/xml currently displays the source as text.
        "xml" => "application/xhtml+xml",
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

/// Only the file name selects the scheme. Variants can themselves contain URLs.
pub(crate) fn page_name(path: &str) -> &str {
    path.split(['?', '#']).next().unwrap_or(path).rsplit('/').next().unwrap_or(path)
}

pub(crate) fn secure_page(path: &str) -> bool {
    let name = page_name(path);
    name.contains(".https.") || name.contains(".serviceworker.")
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
        // Fallbacks never replace explicit virtual files or checkout files.
        let shared = || {
            if let Some(resource) = crate::script_tests::resource(self, path) {
                return Some(resource);
            }
            if path == shims::WEBIDL_PARSER {
                return self.resolve(shims::WEBIDL_BUNDLE);
            }
            shims::shared_reference(path).or_else(|| shims::missing_fallback(path))
                .map(|(text, ty)| (as_html(path, text.as_bytes().to_vec()), ty))
        };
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
    wake: Receiver<()>,
    origin: String,
    secure_origin: String,
    resources: SoftwareResources,
    measurer: SoftwareTextMeasurer,
    console: Vec<String>,
    failure: Option<String>,
    commands: Vec<String>,
    input: crate::testdriver::TestDriver,
    eval_results: Vec<(u64, bool, String)>,
}

impl Session {
    fn new(viewport: Size, server: &crate::WptLoopbackServer, enable_js: bool) -> Self {
        // Only a wakeup is queued. A poll drains the actual results from the runtime.
        let (notify, wake) = sync_channel(1);
        let mut config = RuntimeConfig {
            enable_js, fetch_workers: 2, enable_ahem_font: true,
            wake: Some(Arc::new(move || { let _ = notify.try_send(()); })),
            ..RuntimeConfig::default()
        };
        let mut input = crate::testdriver::TestDriver::new(&mut config);
        input.touch_scrolls = true;
        config.ws_transport = Some(Arc::new(server.transport()));
        let mut page = PageSession::with_transport(viewport, config, server.transport());
        page.set_hosted_popups(true);
        Self {
            page,
            scripted: enable_js,
            wake,
            origin: server.origin(),
            secure_origin: server.secure_origin(),
            resources: SoftwareResources::default(),
            measurer: SoftwareTextMeasurer::default(),
            console: Vec::new(),
            failure: None,
            commands: Vec::new(),
            input,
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
                    ResourceOp::PutImageEncoded { handle, width, height, rgba, encoded, max_dim } => {
                        let rgba = match rgba {
                            Some(pixels) => Arc::unwrap_or_clone(pixels),
                            None => match makepad_image_decode::decode_bounded(&encoded, max_dim, &makepad_image_decode::Limits::WEB) {
                                Ok(image) if (image.width, image.height) == (width as usize, height as usize) => image.into_first_frame(),
                                _ => {
                                    self.failure = Some(format!("could not restore {width}x{height} image"));
                                    continue;
                                }
                            },
                        };
                        self.resources.images.insert(handle, RgbaFramebuffer { width, height, rgba });
                    }
                    ResourceOp::RemoveImage { handle } => {
                        self.resources.images.remove(&handle);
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
                RuntimeEvent::Page(PageEvent::Crashed(reason)) => self.failure = Some(format!("crashed: {reason}")),
                RuntimeEvent::Page(PageEvent::Console { level, message }) => {
                    if level >= 3 && message.starts_with("Script aborted") {
                        self.failure = Some(message.clone());
                    }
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
                Ok(Command::Input(ticks)) => {
                    for tick in ticks {
                        if tick.touch_scroll == Some(true) {
                            let ev = self.page.set_scroll_gesture_active(true, &mut self.measurer);
                            self.take(ev);
                        }
                        for input in tick.events {
                            let ev = self.page.handle_command(PageCommand::Input(input), &mut self.measurer);
                            self.take(ev);
                        }
                        if tick.touch_scroll == Some(false) {
                            let ev = self.page.set_scroll_gesture_active(false, &mut self.measurer);
                            self.take(ev);
                        }
                        let ev = self.page.advance_time(tick.duration, true, &mut self.measurer);
                        self.take(ev);
                    }
                    reply_script(id, Ok(None))
                }
                Ok(Command::Computed { label, path }) => match self.page.a11y_computed(&path, &mut self.measurer) {
                    Ok((role, name)) => reply_script(id, Ok(Some(if label { &name } else { &role }))),
                    Err(reason) => reply_script(id, Err(reason)),
                },
                Ok(Command::Answer(json)) => reply_script(id, Ok(Some(&json))),
                Ok(Command::Visible(visible)) => {
                    let ev = self.page.set_visibility(visible, &mut self.measurer);
                    self.take(ev);
                    reply_script(id, Ok(None))
                }
                Ok(Command::Permission { name, granted }) => reply_script(id, self.page.set_permission(&name, granted).map(|()| None)),
                Err(reason) => reply_script(id, Err(reason)),
            };
            self.eval(0, &reply);
        }
    }

    /// Loads `path`; false when it is still loading at `deadline`.
    fn load(&mut self, path: &str, deadline: Instant) -> bool {
        let origin = if secure_page(path) { &self.secure_origin } else { &self.origin };
        let url = format!("{origin}/{path}");
        // A fragment-only navigation scrolls the current document. Each CSS
        // variant needs a new document and a fresh execution of its scripts.
        if path.starts_with("css/") && url.split_once('#').is_some_and(|(base, _)| {
            self.page.url().split('#').next() == Some(base)
        }) {
            let ev = self.page.handle_command(PageCommand::Navigate { url: "about:blank".into() }, &mut self.measurer);
            self.take(ev);
        }
        self.console.clear();
        self.failure = None;
        self.commands.clear();
        self.input.reset();
        self.page.forget_permissions();
        self.input.clear_cookies();
        self.eval_results.clear();
        let ev = self.page.set_visibility(true, &mut self.measurer);
        self.take(ev);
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

    fn snapshot(&self, path: &str, verify_scenes: bool) -> Result<RgbaFramebuffer, Verdict> {
        use makepad_web_paint::{flatten_scene, FallbackOrder, FontFaceBytes, PaintDamage, PaintIndex, SceneEmitter,
            SceneIndex, SceneInputs, SceneOverrides, SceneSpatial, ShaperCatalog};
        use makepad_web_types::{Rect, SceneLimits};
        let list = self.page.display_list().ok_or_else(|| Verdict::new(WptOutcome::Error, format!("{path} painted no frame")))?;
        let reference = rasterize_display_list(list, &self.resources);
        if !verify_scenes { return Ok(reference); }
        let tree = self.page.paint_tree();
        let viewport = list.viewport;
        // The catalog interns specifications. Both rasterizations resolve
        // them against this page's same set of software font resources.
        let fonts = ShaperCatalog::new(std::array::from_fn(|_| FontFaceBytes::empty("")), FallbackOrder::BundledFirst);
        let scene = SceneEmitter::new(SceneLimits::DEFAULT).emit(tree, viewport, &SceneInputs {
            placement_id: 1, dpi: 1., fonts: &fonts, index: &PaintIndex::build(tree), resource_gen: &|_| 1,
            resource_rev: 1, wheel_listeners: &[], embedded_frames: &[], anim_tracks: &[], damage: PaintDamage::All,
        }).scene;
        scene.validate(1, &SceneLimits::DEFAULT)
            .map_err(|error| Verdict::new(WptOutcome::Error, format!("{path} produced an invalid scene ({error})")))?;
        let (index, live) = (SceneIndex::new(&scene), SceneOverrides::default());
        let spatial = SceneSpatial::new(&scene, &index, &live);
        let visible = spatial.visible_blocks(Rect::new(0., 0., viewport.width, viewport.height));
        let actual = rasterize_display_list(&flatten_scene(&spatial, &fonts, Some(&visible)), &self.resources);
        if actual.width != reference.width || actual.height != reference.height || actual.rgba != reference.rgba {
            let diff = diff_framebuffers(&reference, &actual);
            let mut error = Verdict::new(WptOutcome::Error, format!("{path} scene differs from display list by {} pixels at {:?}",
                diff.diff_pixels, diff.diff_bbox));
            error.diff = Some(diff);
            return Err(error);
        }
        Ok(actual)
    }

    /// The document as it prints, page by page. What only shows in print is asked for by the
    /// first print and arrives with the polls after it.
    fn print(&mut self, deadline: Instant) -> Vec<RgbaFramebuffer> {
        const SETTLING_PRINTS: usize = 3;
        let mut prints = 0;
        loop {
            let printed = self.page.print(&PAPER, &mut self.measurer);
            prints += 1;
            if printed.pending { let _ = self.wake.recv_timeout(Duration::from_millis(50)); }
            let ev = self.page.poll(&mut self.measurer);
            let arrived = ev.iter().any(|e| matches!(e, RuntimeEvent::Resource(_)));
            self.take(ev);
            if Instant::now() >= deadline || !printed.pending && !(arrived && prints < SETTLING_PRINTS) {
                return printed.pages.iter().map(|p| rasterize_display_list(&p.list, &self.resources)).collect();
            }
        }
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

/// How the pages of `test` differ from those of `reference` (the page that differs most), and
/// whether every one is within `fuzzy`. A screenshot is a single page.
fn compare_pages(test: &[RgbaFramebuffer], reference: &[RgbaFramebuffer], fuzzy: &crate::FuzzySpec) -> (usize, PixelDiff, bool) {
    let diffs: Vec<_> = test.iter().zip(reference).map(|(a, b)| diff_framebuffers(a, b)).collect();
    let within = !test.is_empty() && test.len() == reference.len() && diffs.iter().all(|d| fuzzy.matches(d));
    let (at, worst) = diffs.into_iter().enumerate().max_by_key(|(at, d)| (d.diff_pixels, std::cmp::Reverse(*at))).unwrap_or_default();
    (at, worst, within)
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

    fn page_metadata(&self, path: &str) -> PageMetadata {
        let Some((bytes, _)) = self.transport.resolve(path) else { return PageMetadata::default() };
        let svg = path.starts_with("css/") && page_name(path).ends_with(".svg");
        metadata(&String::from_utf8_lossy(&bytes), svg)
    }

    fn page_has_script(&self, path: &str) -> (bool, Vec<ReftestLink>) {
        let meta = self.page_metadata(path);
        let refs = meta.links.iter().map(|(relation, href)| ReftestLink {
            relation: *relation,
            ref_path: resolve_href(path, href),
            fuzzy: meta.fuzzy_for(href),
        });
        (meta.has_script, refs.collect())
    }

    /// Reftests compare the painted frame, or with `print` the pages the document asks to have
    /// compared. Crashtests require the same rendering pipeline plus a clean load and removal of
    /// both wait classes.
    fn render(&mut self, path: &str, kind: WptTestKind, has_script: bool, print: bool, deadline: Instant) -> Result<Vec<RgbaFramebuffer>, Verdict> {
        let crash = kind == WptTestKind::Crashtest;
        let scripted = crash || has_script;
        if crash && self.transport.resolve(path).is_none() {
            return Err(Verdict::new(WptOutcome::Error, format!("missing document {path}")));
        }
        let pages = if print { self.page_metadata(path).pages } else { Vec::new() };
        self.next_eval += 2;
        let (id, rendered_id) = (self.next_eval - 1, self.next_eval);
        let verify_scenes = self.config.verify_scenes;
        let s = self.session(scripted);
        if !s.load(path, deadline) {
            return Err(Verdict::new(WptOutcome::Timeout, format!("{path} did not finish loading")));
        }
        if scripted {
            s.dispatch_input();
            s.frame();
            let wait = |s: &mut Session| -> Result<bool, Verdict> {
                if crash {
                    if let Some(why) = &s.failure {
                        return Err(Verdict::new(WptOutcome::Error, why.clone()));
                    }
                    if s.page.stats().js_errors > 0 {
                        return Err(Verdict::new(WptOutcome::Error, format!("script error: {}", s.errors())));
                    }
                }
                let check = if crash {
                    "!!document.documentElement && (document.documentElement.classList.contains('test-wait') || document.documentElement.classList.contains('reftest-wait'))"
                } else {
                    "!!document.documentElement && document.documentElement.classList.contains('reftest-wait')"
                };
                match s.eval(id, check).as_deref() {
                    Some("true") => Ok(true),
                    Some("false") => Ok(false),
                    _ if crash => Err(Verdict::new(WptOutcome::Error, "could not check document root")),
                    _ => Ok(false),
                }
            };
            if wait(s)? {
                // WPT reftest spec: fire `TestRendered` on the root element after the initial render.
                let _ = s.eval(rendered_id, "document.documentElement.dispatchEvent(new Event('TestRendered', { bubbles: true }))");
                s.frame();
                let mut frames = 0;
                let mut waited = 0.0;
                while wait(s)? {
                    if (!crash && (frames == REFTEST_WAIT_FRAMES || waited >= HARNESS_VIRTUAL_MS)) || Instant::now() >= deadline {
                        let class = if crash { "test-wait or reftest-wait" } else { "reftest-wait" };
                        return Err(Verdict::new(WptOutcome::Timeout, format!("{path} kept {class}")));
                    }
                    if crash && !s.page.is_loading() && !s.page.has_pending_raf() && s.page.next_wakeup().is_none() && s.commands.is_empty() {
                        let _ = s.wake.recv_timeout(deadline.saturating_duration_since(Instant::now()));
                        let ev = s.page.poll(&mut s.measurer);
                        s.take(ev);
                        continue;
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
        // The screenshot comes two animation frames after the page is ready.
        for _ in 0..if crash { 0 } else { 2 } {
            if s.page.has_pending_raf() { s.frame(); }
        }
        if crash {
            let origin = if secure_page(path) { &s.secure_origin } else { &s.origin };
            let expected = format!("{origin}/{path}");
            if s.page.is_loading() || percent_decode(s.page.url()) != percent_decode(&expected)
                || s.page.title() == "Could not load page" {
                return Err(Verdict::new(WptOutcome::Error, format!("{path} did not commit a document")));
            }
        }
        if print {
            let compared = |page: usize| pages.is_empty() || pages.iter().any(|(first, last)| (*first..=*last).contains(&page));
            return Ok(s.print(deadline).into_iter().enumerate().filter(|(i, _)| compared(i + 1)).map(|(_, page)| page).collect());
        }
        let frame = s.snapshot(path, verify_scenes)?;
        if crash && Instant::now() >= deadline {
            return Err(Verdict::new(WptOutcome::Timeout, format!("{path} exceeded the page deadline")));
        }
        Ok(vec![frame])
    }

    /// Compares `test` against `refs` (any match, every mismatch), following
    /// a reference's own references up to [`MAX_REF_CHAIN`] deep.
    fn compare(
        &mut self,
        id: &str,
        test: &[RgbaFramebuffer],
        refs: &[ReftestLink],
        variant: &str,
        print: bool,
        depth: usize,
        deadline: Instant,
    ) -> Result<Verdict, Verdict> {
        let mut match_seen = false;
        let mut matched = false;
        let mut first_fail: Option<(Verdict, Vec<RgbaFramebuffer>)> = None;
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
                let viewport = if print { PAPER.page } else { self.config.viewport };
                let blank = DisplayList { viewport, background: Color::WHITE, ..Default::default() };
                (vec![rasterize_display_list(&blank, &SoftwareResources::default())], Vec::new())
            } else {
                let (scripted, chain) = self.page_has_script(&ref_path);
                if self.transport.resolve(&link.ref_path).is_none() {
                    return Err(Verdict::new(WptOutcome::Error, format!("missing reference {}", link.ref_path)));
                }
                (self.render(&ref_path, WptTestKind::Reftest, scripted, print, deadline)?, chain)
            };
            let (page, diff, within) = compare_pages(test, &reference, &link.fuzzy);
            last_diff = Some(diff);
            let ok = match link.relation {
                RefRelation::Match => {
                    match_seen = true;
                    within && (depth + 1 >= MAX_REF_CHAIN || chain.is_empty()
                        || self.compare(id, &reference, &chain, variant, print, depth + 1, deadline)?.outcome == WptOutcome::Pass)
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
                if test.len() != reference.len() {
                    v.detail.push_str(&format!(", {} pages against {}", test.len(), reference.len()));
                } else if print {
                    v.detail.push_str(&format!(" on page {}", page + 1));
                }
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

    /// Writes every page of both.
    fn dump(&self, id: &str, test: &[RgbaFramebuffer], reference: &[RgbaFramebuffer]) {
        let Some(dir) = &self.config.dump_diff_dir else { return };
        let _ = std::fs::create_dir_all(dir);
        for page in 0..test.len().max(reference.len()) {
            let mut stem = id.replace(['/', '\\'], "__");
            if page > 0 { stem.push_str(&format!(".page{}", page + 1)); }
            let write = |kind: &str, fb: &RgbaFramebuffer| {
                let _ = std::fs::write(dir.join(format!("{stem}.{kind}.ppm")), encode_ppm(fb));
            };
            let (test, reference) = (test.get(page), reference.get(page));
            if let Some(fb) = test { write("test", fb); }
            if let Some(fb) = reference { write("ref", fb); }
            if let (Some(test), Some(reference)) = (test, reference) { write("diff", &render_diff_image(test, reference)); }
        }
    }

    fn reftest(&mut self, case: &WptCase, path: &str, deadline: Instant) -> Verdict {
        let print = is_print(path);
        let test = match self.render(path, case.kind, case.has_script, print, deadline) {
            Ok(pages) => pages,
            Err(v) => return v,
        };
        let variant = if path.starts_with("css/") {
            path.find(['?', '#']).map_or("", |start| &path[start..])
        } else {
            path.strip_prefix(&case.rel_path).unwrap_or("")
        };
        match self.compare(&case.id, &test, &case.refs, variant, print, 0, deadline) {
            Ok(v) | Err(v) => v,
        }
    }

    /// Runs a `check-layout-th.js` or `testharness.js` page until its
    /// report line, advancing virtual time while it waits. A page that
    /// times out still reports the subtests it finished, as upstream's
    /// harness timeout does (the built-in harness only: the rest time out).
    fn harness(&mut self, path: &str, deadline: Instant) -> Verdict {
        self.next_eval += 1;
        let timeout_eval = self.next_eval;
        let worker = path.starts_with("css/") && page_name(path).ends_with(".any.worker.html");
        let long = self.transport.resolve(path).is_some_and(|(page, _)| metadata(&String::from_utf8_lossy(&page), false).long);
        let budget = if long { LONG_HARNESS_VIRTUAL_MS } else { HARNESS_VIRTUAL_MS };
        let s = self.session(true);
        let mut timed_out = (!s.load(path, deadline)).then(|| "page did not finish loading".to_owned());
        let mut waited = 0.0;
        while timed_out.is_none() && s.report().is_none() {
            if !s.commands.is_empty() && Instant::now() < deadline {
                s.dispatch_input();
                continue;
            }
            // Dedicated workers run on the wall clock, independently of window timers.
            if worker && Instant::now() < deadline {
                let start = Instant::now();
                let _ = s.wake.recv_timeout(FRAME.min(deadline.saturating_duration_since(start)));
                let ev = s.page.advance_time(start.elapsed(), true, &mut s.measurer);
                s.take(ev);
                continue;
            }
            let idle = s.commands.is_empty() && !s.page.has_pending_raf() && s.page.next_wakeup().is_none();
            // Fetch promises can still be outstanding after load with no timers or
            // animation frames. Let the worker signal delivery before declaring a stall.
            if idle && waited < budget && Instant::now() < deadline {
                let left = deadline.saturating_duration_since(Instant::now());
                if s.wake.recv_timeout(left.min(Duration::from_millis(500))).is_ok() {
                    let ev = s.page.poll(&mut s.measurer);
                    s.take(ev);
                    continue;
                }
            }
            if idle || waited >= budget || Instant::now() >= deadline {
                let why = if idle { "no report and nothing left to run" } else { "no report in time" };
                let errors = s.errors();
                timed_out = Some(if errors.is_empty() { why.to_owned() } else { format!("{why}: {errors}") });
                break;
            }
            let step = s.page.next_wakeup().unwrap_or(FRAME).clamp(Duration::ZERO, FRAME);
            let ev = s.page.advance_time(step, true, &mut s.measurer);
            s.take(ev);
            waited += step.as_secs_f64() * 1000.0 + 0.001;
        }
        if let Some(why) = timed_out {
            let _ = s.eval(timeout_eval, &format!("typeof {0} == 'function' && {0}()", shims::HARNESS_TIMEOUT_FN));
            let mut v = Verdict::new(WptOutcome::Timeout, why);
            v.subtests = s.report().and_then(parse_json).map_or_else(Vec::new, |json| subtests_of(&json));
            if !v.subtests.is_empty() {
                let passed = v.subtests.iter().filter(|t| t.passed).count();
                v.detail = format!("{} ({passed}/{} subtests passed before the timeout)", v.detail, v.subtests.len());
            }
            return v;
        }
        let report = s.report().unwrap_or("");
        let Some(json) = parse_json(report) else {
            return Verdict::new(WptOutcome::Error, "unreadable report");
        };
        let subtests = subtests_of(&json);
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

    /// Runs the page at `path` (the case's, or one of its variants) within
    /// the per-test timeout; a panic is an error.
    fn run_page(&mut self, case: &WptCase, path: &str) -> Verdict {
        let deadline = Instant::now() + self.config.per_test_timeout;
        match catch_unwind(AssertUnwindSafe(|| match case.kind {
            WptTestKind::Reftest => self.reftest(case, path, deadline),
            WptTestKind::Crashtest => match self.render(path, case.kind, case.has_script, false, deadline) {
                Ok(_) => Verdict::new(WptOutcome::Pass, ""),
                Err(v) => v,
            },
            WptTestKind::CheckLayout | WptTestKind::Testharness => self.harness(path, deadline),
        })) {
            Ok(v) => {
                if case.kind == WptTestKind::Crashtest && v.outcome != WptOutcome::Pass {
                    self.scripted = None;
                }
                v
            }
            Err(panic) => {
                // The sessions may be half-way through a change: start over.
                self.static_session = None;
                self.scripted = None;
                let what = panic.downcast_ref::<&str>().map(|s| s.to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned()).unwrap_or_default();
                Verdict::new(WptOutcome::Error, format!("panic: {what}"))
            }
        }
    }

    /// Every variant runs, as WPT runs each as a test of its own: the case
    /// takes the first variant that did not pass and holds the subtests of
    /// all, one standing for a variant that reported none.
    fn run_variants(&mut self, case: &WptCase) -> Verdict {
        let base = case.rel_path.split(['?', '#']).next().unwrap_or(&case.rel_path);
        let mut subtests = Vec::new();
        let mut first_miss: Option<Verdict> = None;
        let mut last = Verdict::new(WptOutcome::Pass, "");
        for variant in &case.variants {
            let path = format!("{base}{variant}");
            let mut v = self.run_page(case, &path);
            if v.subtests.is_empty() {
                let passed = v.outcome == WptOutcome::Pass;
                let message = (!passed).then(|| format!("{}: {}", v.outcome.name(), v.detail));
                subtests.push(WptSubtestResult { name: path.clone(), passed, message });
            } else {
                subtests.extend(v.subtests.drain(..).map(|t| WptSubtestResult { name: format!("{path}: {}", t.name), ..t }));
            }
            if v.outcome == WptOutcome::Pass {
                last = v;
            } else if first_miss.is_none() {
                v.detail = format!("{path}: {}", v.detail);
                first_miss = Some(v);
            }
        }
        let mut verdict = first_miss.unwrap_or(last);
        verdict.subtests = subtests;
        verdict
    }

    /// A synchronous layout or paint can wedge before the next deadline
    /// check. Only a child process can contain that or a fatal native crash.
    fn isolated_crash(&self, exe: &Path, path: &str) -> Verdict {
        let config = self.config;
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--crash-page").arg(path)
            .arg("--wpt-root").arg(config.wpt_root.as_ref().expect("checkout"))
            .arg("--timeout-ms").arg(config.per_test_timeout.as_millis().to_string())
            .arg("--viewport").arg(format!("{}x{}", config.viewport.width, config.viewport.height));
        if !config.use_fast_shims { cmd.arg("--real-testharness"); }
        if config.body_onload_stand_in { cmd.arg("--body-onload-stand-in"); }
        if config.verify_scenes { cmd.arg("--verify-scenes"); }
        let output = match cmd.output() {
            Ok(output) => output,
            Err(e) => return Verdict::new(WptOutcome::Error, format!("cannot start crashtest: {e}")),
        };
        if output.status.code() == Some(124) {
            return Verdict::new(WptOutcome::Timeout, format!("{path} exceeded the page deadline"));
        }
        if !output.status.success() {
            return Verdict::new(WptOutcome::Error, format!("crashtest process ended with {}", output.status));
        }
        let report = WptReport::from_json(&String::from_utf8_lossy(&output.stdout));
        let Some(result) = report.and_then(|mut r| r.results.pop()) else {
            return Verdict::new(WptOutcome::Error, "missing crashtest report");
        };
        Verdict::new(result.outcome, result.detail)
    }

    fn run(&mut self, case: &WptCase, crash_exe: Option<&Path>) -> WptCaseResult {
        let started = Instant::now();
        let verdict = if let Some(reason) = &case.skip_reason {
            Verdict::new(WptOutcome::Skip, reason.clone())
        } else if let Some(exe) = crash_exe.filter(|_| case.kind == WptTestKind::Crashtest) {
            self.isolated_crash(exe, &case.rel_path)
        } else if case.variants.is_empty() {
            self.run_page(case, &case.rel_path)
        } else {
            self.run_variants(case)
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

/// The `tests` of a harness report; only `PASS` (status 0) passes.
fn subtests_of(json: &Json) -> Vec<WptSubtestResult> {
    json.get("tests").and_then(Json::as_arr).map_or_else(Vec::new, |tests| {
        tests.iter().map(|t| WptSubtestResult {
            name: t.get("name").and_then(Json::as_str).unwrap_or("").to_owned(),
            passed: t.get("status").and_then(Json::as_f64) == Some(0.0),
            message: t.get("message").and_then(Json::as_str).map(str::to_owned),
        }).collect()
    })
}

/// Runs the cases `config` selects on `config.threads` workers and scores
/// them. Results keep the order of `cases`.
pub fn run_wpt_cases(
    cases: &[WptCase],
    virtual_files: Arc<HashMap<String, (Vec<u8>, &'static str)>>,
    config: &WptRunConfig,
) -> WptReport {
    run_cases(cases, virtual_files, config, None)
}

pub(crate) fn run_cases(
    cases: &[WptCase],
    virtual_files: Arc<Files>,
    config: &WptRunConfig,
    crash_exe: Option<&Path>,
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
                    let result = worker.run(case, crash_exe);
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
