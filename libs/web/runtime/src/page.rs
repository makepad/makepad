#![forbid(unsafe_code)]
use crate::fetch_worker::{NavFetchJob, ResourceKind};
use crate::js_host::{HostAction, WebHost};
use crate::session::about_blank;
use crate::session_ext::CorsSetting;
use crate::style_parallel::compute_styles_with_table_hints;
use crate::tree_build::{build_input, layout_id, presentational_hints, table_hints, BuildContext, CssTraits, ImageState, Pictures, Sheets};
use makepad_web_css::{BackgroundImage, RuleOriginKind, RuleSet, Stylesheet, ViewportCtx};
use makepad_web_dom::{Dom, HtmlParser, Namespace, NodeId};
use makepad_web_layout::{compute_layout_profiled, LayoutNodeId, LayoutProfile, PaintableTree};
use makepad_web_net::{compute_referrer, NetTiming, Origin, ReferrerPolicy, Url};
use makepad_web_types::{FixedTextMeasurer, FontMetrics, FontSpec, Point, Size, TextMeasurer};
use std::collections::{HashMap, HashSet, VecDeque};

#[path = "page_reconcile.rs"]
mod page_reconcile;
#[path = "page_fe_image.rs"]
pub(crate) mod fe_image;
use page_reconcile::SheetSpec;

/// A form submission asked for by script (`form.submit()`, `requestSubmit()`,
/// `click()`), carried out once the script's turn is over.
pub(crate) struct PendingFormSubmit {
    pub form: NodeId,
    pub submitter: Option<NodeId>,
    /// Whether the call came from inside a user event, read when it was made.
    pub user_activated: bool,
}

/// What the response of a document says about the document it makes.
#[derive(Default)]
pub(crate) struct DocMeta {
    pub nav_timing: Option<(NetTiming, u8)>,
    pub referrer: Option<String>,
    pub referrer_policy: ReferrerPolicy,
    pub charset_name: &'static str,
    /// `Content-Security-Policy` `require-trusted-types-for` / `trusted-types`.
    pub trusted_types: crate::trusted_types_js::TrustedTypesCsp,
}

impl DocMeta {
    /// `document.referrer` from the referring URL and policy, the policy of the
    /// response's last valid `Referrer-Policy`, and the encoding by BOM, then
    /// the `Content-Type` charset, then UTF-8.
    pub(crate) fn from_response(headers: &[(String, String)], bytes: &[u8], content_type: Option<&str>,
        referrer: Option<&Url>, referring_policy: ReferrerPolicy, url: &Url) -> Self {
        let referrer_policy = headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("referrer-policy"))
            .filter_map(|(_, v)| ReferrerPolicy::parse_header(v)).last().unwrap_or_default();
        let declared = || {
            let ct = content_type?.to_ascii_lowercase();
            let label = ct.split(';').find_map(|p| p.trim().strip_prefix("charset=").map(str::to_owned))?;
            crate::charset::from_label(&label)
        };
        use crate::charset::Charset::*;
        let charset = match bytes {
            [0xEF, 0xBB, 0xBF, ..] => Utf8, [0xFE, 0xFF, ..] => Utf16Be, [0xFF, 0xFE, ..] => Utf16Le,
            _ => declared().or_else(|| crate::charset::meta_prescan(bytes)).unwrap_or(Utf8),
        };
        let charset_name = charset.name();
        Self { nav_timing: None, referrer: referrer.and_then(|r| compute_referrer(r, url, referring_policy)), referrer_policy, charset_name,
            trusted_types: crate::trusted_types_js::parse_csp(headers) }
    }
}

/// Network durations and page-clock offsets for this document's navigation.
#[derive(Clone, Copy, Default)]
pub(crate) struct NavTimingMarks {
    pub net_timing: Option<NetTiming>,
    pub redirect_count: u8,
    pub dom_interactive_ms: Option<f64>,
    pub dcl_start_ms: Option<f64>,
    pub dcl_end_ms: Option<f64>,
    pub dom_complete_ms: Option<f64>,
    pub load_start_ms: Option<f64>,
    pub load_end_ms: Option<f64>,
}

impl NavTimingMarks {
    pub fn interactive(&mut self, ms: f64) { self.dom_interactive_ms = Some(ms); }
    pub fn dcl_start(&mut self, ms: f64) { self.dcl_start_ms = Some(ms); }
    pub fn dcl_end(&mut self, ms: f64) { self.dcl_end_ms = Some(ms); }
    pub fn complete(&mut self, ms: f64) { self.dom_complete_ms = Some(ms); }
    pub fn load_start(&mut self, ms: f64) { self.load_start_ms = Some(ms); }
    pub fn load_end(&mut self, ms: f64) { self.load_end_ms = Some(ms); }
}

/// The document being shown and everything read out of it.
pub(crate) struct Page {
    pub timing: NavTimingMarks,
    pub dom: Dom,
    pub doc: NodeId,
    pub url: Url,
    pub base: Url,
    pub origin: Origin,
    pub is_file: bool,
    pub sheets: Sheets,
    pub hints: Stylesheet,
    pub traits: CssTraits,
    pub pictures: Pictures,
    /// The style sheet URLs asked for, so imports cannot go in circles.
    pub parser: Option<HtmlParser>,
    pub parser_blocked_on: Option<u64>,
    pub defer_queue: VecDeque<crate::modules_js::DeferItem>,
    pub async_scripts: HashMap<u64, NodeId>,
    pub ordered_scripts: VecDeque<crate::modules_js::DeferItem>,
    pub written_scripts: VecDeque<crate::scripts::ScriptOptions>,
    pub pending_writes: HashMap<NodeId, String>,
    pub draining_ordered: bool,
    pub non_force_async: HashSet<NodeId>,
    pub script_sources: HashMap<u64, Result<(String, String), String>>,
    pub script_integrity: HashMap<u64, String>,
    pub script_charset: HashMap<u64, String>,
    pub blocking_script: Option<NodeId>,
    pub pending_script_errors: VecDeque<NodeId>,
    pub doc_write_depth: u8,
    pub doc_write_bytes: usize,
    pub write_truncated: bool,
    pub dom_content_loaded: bool,
    pub generation: Option<u64>,
    pub sheets_changed: bool,
    /// The table presentational hints, rebuilt when a mutation touched a hint attribute.
    pub table_hints: Option<RuleSet>,
    /// Full reconciliation walks so far (the O(1) skips are not counted).
    pub reconcile_walks: u64,
    sheet_specs: Vec<SheetSpec>,
    scope_roots: Vec<(NodeId, Vec<i32>)>,
    pub sheet_cache: HashMap<String, (String, Url)>,
    pub(crate) requested_css: HashSet<String>,
    pub(crate) image_urls: HashMap<String, usize>,
    /// Picture entries by `(initiator origin, URL, CORS mode)`: one fetch per distinct request.
    pub(crate) image_keys: HashMap<(String, String, u8), usize>,
    /// The document and CORS mode each picture entry is fetched for.
    pub(crate) image_meta: HashMap<usize, (NodeId, CorsSetting)>,
    pub svg_sources: HashMap<NodeId, String>,
    /// Published SVG sources whose `<feImage>` pictures are still loading, as written.
    pub fe_image_pending: HashMap<makepad_web_types::SvgHandle, String>,
    pub inline_svg_nodes: Vec<NodeId>,
    /// `document.referrer`.
    pub referrer: Option<String>,
    pub referrer_policy: ReferrerPolicy,
    pub charset_name: &'static str,
    pub pending_form_submit: Option<PendingFormSubmit>,
    pub pending_refresh: Option<Url>,
    pub meta_refresh_checked: bool,
    /// The markup the document was parsed from, for the DevTools Sources panel.
    pub raw_document_html: Option<std::sync::Arc<str>>,
    last_layout_passes: usize,
    warned_container_limit: bool,
}

impl Page {
    pub(crate) fn new(dom: Dom, doc: NodeId, url: Url) -> Self {
        let base = dom
            .descendants(doc)
            .filter(|&n| dom.is_element(n, Namespace::Html, "base"))
            .find_map(|n| dom.get_attr(n, "href"))
            .and_then(|href| Url::parse_with_base(href, &url).ok())
            .unwrap_or_else(|| url.clone());
        let hints = presentational_hints(&dom, doc);
        Page {
            timing: NavTimingMarks::default(),
            origin: url.origin(),
            is_file: url.scheme() == "file",
            base,
            url,
            hints,
            sheets: Sheets::default(),
            traits: CssTraits::default(),
            pictures: Pictures::default(),
            parser: None, parser_blocked_on: None, blocking_script: None, pending_script_errors: VecDeque::new(),
            defer_queue: VecDeque::new(), async_scripts: HashMap::new(), ordered_scripts: VecDeque::new(), written_scripts: VecDeque::new(), pending_writes: HashMap::new(), draining_ordered: false, non_force_async: HashSet::new(), script_sources: HashMap::new(), script_integrity: HashMap::new(), script_charset: HashMap::new(),
            doc_write_depth: 0, doc_write_bytes: 0, write_truncated: false, dom_content_loaded: false,
            generation: None, sheets_changed: true, table_hints: None, reconcile_walks: 0, sheet_specs: vec![], scope_roots: vec![], sheet_cache: HashMap::new(),
            requested_css: HashSet::new(), image_urls: HashMap::new(), image_keys: HashMap::new(), image_meta: HashMap::new(), svg_sources: HashMap::new(), fe_image_pending: HashMap::new(), inline_svg_nodes: Vec::new(),
            referrer: None, referrer_policy: ReferrerPolicy::default(), charset_name: "UTF-8",
            pending_form_submit: None, pending_refresh: None, meta_refresh_checked: false,
            raw_document_html: None, last_layout_passes: 0, warned_container_limit: false,
            dom,
            doc,
        }
    }

    pub(crate) fn blank() -> Self {
        let (dom, doc) = Dom::new_document();
        Page::new(dom, doc, about_blank())
    }
}

impl crate::PageSession {
    /// Number of layout passes in the most recent frame or synchronous script layout flush.
    pub fn last_layout_passes(&self) -> usize { self.host.page.last_layout_passes }
}

impl WebHost {
    /// Takes what the response said about the new document and points the
    /// worker's referrer at it.
    pub(crate) fn adopt(&mut self, meta: Option<DocMeta>) {
        let meta = meta.unwrap_or_default();
        if let Some((timing, redirects)) = meta.nav_timing {
            self.page.timing.net_timing = Some(timing);
            self.page.timing.redirect_count = redirects;
        }
        self.page.referrer = meta.referrer;
        self.page.referrer_policy = meta.referrer_policy;
        if !meta.charset_name.is_empty() { self.page.charset_name = meta.charset_name; }
        self.sub.wiz.tt.csp = meta.trusted_types;
        self.worker.set_document_context(Some(self.page.url.clone()), meta.referrer_policy);
    }

    /// The entry of the top-level document's no-CORS picture at `url`.
    pub(crate) fn request_image(&mut self, url: Url) -> usize {
        self.request_image_for(self.page.doc, url, CorsSetting::NoCors)
    }

    /// The entry of the picture at `url` as `doc` asks for it with `cors`, asking for it the
    /// first time: entries are shared only by requests with the same origin, URL and CORS
    /// mode, as their responses (cookies, CORS checks) may differ. A small `data:` picture
    /// decodes at once, so the layout that follows (a script reading sizes right after the
    /// parser made the `<img>`) already has its natural size; its pixels reach the renderer
    /// through `events_out` before the next paint.
    pub(crate) fn request_image_for(&mut self, doc: NodeId, url: Url, cors: CorsSetting) -> usize {
        let url_key = url.to_string();
        let key = (self.document_origin(doc).to_string(), url_key.clone(), cors_key(cors));
        if let Some(&idx) = self.page.image_keys.get(&key) {
            return idx;
        }
        let idx = self.page.pictures.states.len();
        self.page.pictures.states.push(ImageState::Pending);
        self.page.image_keys.insert(key, idx);
        self.page.image_urls.entry(url_key).or_insert(idx);
        self.page.image_meta.insert(idx, (doc, cors));
        let Some(result) = crate::fetch_worker::decode_data_picture(&url) else {
            self.actions.push(HostAction::Resource(ResourceKind::Image { key: idx as u64 }, url));
            return idx;
        };
        let state = match result {
            Ok(payload) => {
                let (state, op) = crate::media_js::decoded_picture_state(self, idx, payload);
                self.events_out.extend(op.map(crate::RuntimeEvent::Resource));
                state
            }
            Err(_) => ImageState::Failed,
        };
        self.page.pictures.states[idx] = state;
        idx
    }

    /// The document and CORS mode a queued resource load is made for; `None` drops the load
    /// of a frame style sheet whose document is gone.
    pub(crate) fn resource_initiator(&self, kind: ResourceKind) -> Option<(NodeId, CorsSetting)> {
        match kind {
            ResourceKind::Image { key } =>
                Some(self.page.image_meta.get(&(key as usize)).copied().unwrap_or((self.page.doc, CorsSetting::NoCors))),
            ResourceKind::FrameStylesheet { iframe_id, load_id, slot, .. } => {
                let frame = self.frames.by_iframe.get(&crate::shadow_js::node_id(iframe_id))
                    .filter(|f| f.active && f.load_id == load_id)?;
                Some((frame.doc, frame.render.sheet_cors.get(&slot).copied().unwrap_or(CorsSetting::NoCors)))
            }
            _ => Some((self.page.doc, CorsSetting::NoCors)),
        }
    }

    pub(crate) fn has_user_activation(&self) -> bool {
        self.input.user_activation || self.input.has_transient_activation(self.clock.now())
    }

    pub(crate) fn consume_user_activation(&mut self) -> bool {
        let active = self.has_user_activation();
        self.input.consume_transient_activation();
        active
    }

    /// A GET of `url` started by this document.
    pub(crate) fn page_nav(&self, url: Url) -> NavFetchJob {
        self.doc_nav(self.page.doc, url)
    }

    pub(crate) fn doc_nav(&self, doc: NodeId, url: Url) -> NavFetchJob {
        NavFetchJob {
            origin: Some(self.document_origin(doc)), referrer: self.document_referrer_url(doc),
            referrer_policy: self.document_referrer_policy(doc), user_activated: self.has_user_activation(),
            allow_file: self.page.is_file, ..NavFetchJob::browser(url)
        }
    }
}


impl WebHost {
    pub(crate) fn media_ctx(&self) -> ViewportCtx {
        ViewportCtx {
            width: self.viewport.width,
            height: self.viewport.height,
            dpi: self.dpi,
            dark_mode: self.dark_mode,
        }
    }

    fn layout_pass(&mut self, measurer: &mut dyn TextMeasurer) {
        let timed = self.sub.devtools.start();
        let built = build_input(
            self.page.doc,
            BuildContext {
                dom: &self.page.dom,
                styles: &self.styles,
                pictures: &self.page.pictures,
                shadow: &self.shadow,
                focus: self.input.focus,
                caret: self.input.caret,
                measurer: &mut *measurer,
            },
        );
        self.sub.devtools.lap(timed, |p| &mut p.layout_build_us);
        // A recording splits the pass by formatting context; without one this is `compute_layout`.
        let mut profile = self.sub.devtools.recording.then(LayoutProfile::default);
        self.paint_tree = match &built.root {
            Some(root) => compute_layout_profiled(root, self.viewport, measurer, profile.as_mut()),
            None => {
                let mut empty = PaintableTree::default();
                empty.viewport = self.viewport;
                empty
            }
        };
        self.owners = built.owners;
        if let Some(profile) = profile { self.devtools_layout_profiled(profile); }
    }

    fn layout(&mut self, measurer: &mut dyn TextMeasurer) {
        // Intermediate container sizes must not clamp away the user's scroll.
        let timed = self.sub.devtools.start();
        self.dirty.local_layout_roots.clear();
        let viewport_scroll = self.paint_tree.viewport_scroll;
        let scrolled: Vec<(LayoutNodeId, Point)> = self.paint_tree.nodes.iter()
            .filter(|n| n.scroll_offset != Point::ZERO)
            .filter_map(|n| Some((n.id?, n.scroll_offset)))
            .collect();
        self.page.last_layout_passes = 0;
        loop {
            self.layout_pass(measurer);
            self.page.last_layout_passes += 1;
            if self.styles.containers.is_empty() { break; }
            let mut changed = false;
            for (&node, previous) in &mut self.styles.containers {
                let size = self.paint_tree.find(layout_id(node)).map(|n| Size::new(n.content_box.width, n.content_box.height));
                changed |= size != *previous;
                *previous = size;
            }
            if !changed { break; }
            if self.page.last_layout_passes >= self.styles.max_container_depth + 2 {
                if !self.page.warned_container_limit {
                    self.console(2, "Container queries did not converge within the nesting-depth bound".into());
                    self.page.warned_container_limit = true;
                }
                break;
            }
            // Intermediate query results belong to the same style change.
            self.restyle(self.clock.anim_now(), false);
        }
        for (id, offset) in scrolled {
            if let Some(clamped) = self.paint_tree.set_scroll_offset(id, offset) {
                if clamped != offset {
                    self.queue_scroll_events(Some(id), true);
                }
            }
        }
        let clamped_vp = self.paint_tree.set_viewport_scroll(viewport_scroll);
        if clamped_vp != viewport_scroll {
            self.queue_scroll_events(None, true);
        }
        // Child documents lay out at the content boxes the pass above gave their iframes.
        let frames = self.sub.devtools.start();
        self.layout_subframes(measurer);
        self.sub.devtools.lap(frames, |p| &mut p.layout_subframes_us);
        self.paint_cache.invalidate_layout();
        if timed.is_some() {
            let accum = &mut self.sub.devtools.frame_accum;
            accum.layout_passes = accum.layout_passes.saturating_add(self.page.last_layout_passes as u16);
            self.sub.devtools.lap(timed, |p| &mut p.layout_total_us);
        }
    }

}

#[derive(Clone, PartialEq, Eq)]
struct MeasureKey {
    families: Vec<String>,
    size: u32,
    weight: u16,
    italic: bool,
    spacing: [u32; 2],
    text: Option<String>,
}

impl MeasureKey {
    fn new(font: &FontSpec, text: Option<&str>) -> Self {
        Self { families: font.families.clone(), size: font.size_px.to_bits(), weight: font.weight,
            italic: font.italic, spacing: [font.letter_spacing.to_bits(), font.word_spacing.to_bits()], text: text.map(str::to_owned) }
    }

    #[inline]
    fn matches(&self, font: &FontSpec, text: Option<&str>) -> bool {
        self.size == font.size_px.to_bits()
            && self.weight == font.weight
            && self.italic == font.italic
            && self.spacing == [font.letter_spacing.to_bits(), font.word_spacing.to_bits()]
            && self.text.as_deref() == text
            && self.families == font.families
    }
}

#[inline]
fn hash_measure(font: &FontSpec, text: Option<&str>) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= u64::from(b);
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    mix(&mut h, &font.size_px.to_bits().to_le_bytes());
    mix(&mut h, &font.weight.to_le_bytes());
    mix(&mut h, &[u8::from(font.italic)]);
    mix(&mut h, &font.letter_spacing.to_bits().to_le_bytes());
    mix(&mut h, &font.word_spacing.to_bits().to_le_bytes());
    for f in &font.families {
        mix(&mut h, f.as_bytes());
        mix(&mut h, &[0xff]);
    }
    if let Some(t) = text {
        mix(&mut h, &[1]);
        mix(&mut h, t.as_bytes());
    } else {
        mix(&mut h, &[0]);
    }
    h
}

#[derive(Clone, Copy)]
enum Measure { Metrics(FontMetrics), Width(f32) }

/// Two-generation borrowed-lookup text measurement cache (zero allocation on hits).
#[derive(Default)]
pub(crate) struct TextMeasureCache {
    current: HashMap<u64, (MeasureKey, Measure)>,
    prev: HashMap<u64, (MeasureKey, Measure)>,
}

impl TextMeasureCache {
    fn store(&mut self, font: &FontSpec, text: Option<&str>, value: Measure) {
        let h = hash_measure(font, text);
        if let Some((k, v)) = self.current.get_mut(&h) {
            if k.matches(font, text) {
                *v = value;
                return;
            }
        }
        if self.current.len() >= 4096 {
            self.prev = std::mem::take(&mut self.current);
        }
        self.current.insert(h, (MeasureKey::new(font, text), value));
    }

    fn lookup(&mut self, font: &FontSpec, text: Option<&str>) -> Option<Measure> {
        let h = hash_measure(font, text);
        if let Some((k, v)) = self.current.get(&h) {
            if k.matches(font, text) {
                return Some(*v);
            }
        }
        if let Some((k, v)) = self.prev.get(&h) {
            if k.matches(font, text) {
                let val = *v;
                if self.current.len() < 4096 {
                    self.current.insert(h, (k.clone(), val));
                }
                return Some(val);
            }
        }
        None
    }
}

struct RecordingMeasurer<'a> { cache: &'a mut TextMeasureCache, inner: &'a mut dyn TextMeasurer }
impl TextMeasurer for RecordingMeasurer<'_> {
    fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
        let width = self.inner.measure_width(font, text);
        self.cache.store(font, Some(text), Measure::Width(width));
        width
    }
    fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
        let metrics = self.inner.font_metrics(font);
        self.cache.store(font, None, Measure::Metrics(metrics));
        metrics
    }
}
/// Measures from the cache; a miss is approximated (or exact when `ahem`,
/// where `AhemTextMeasurer` is the rig's deterministic stand-in for all fonts).
struct CachedMeasurer<'a> { cache: &'a mut TextMeasureCache, approximate: bool, ahem: bool }
impl TextMeasurer for CachedMeasurer<'_> {
    fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
        if self.ahem { return makepad_web_paint::AhemTextMeasurer.measure_width(font, text); }
        if let Some(Measure::Width(w)) = self.cache.lookup(font, Some(text)) { return w; }
        self.approximate = true;
        if makepad_web_paint::is_ahem_font(font) {
            FixedTextMeasurer.measure_width(font, text)
        } else {
            makepad_web_paint::AhemTextMeasurer.measure_width(font, text)
        }
    }
    fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
        if self.ahem { return makepad_web_paint::AhemTextMeasurer.font_metrics(font); }
        if let Some(Measure::Metrics(m)) = self.cache.lookup(font, None) { return m; }
        self.approximate = true;
        FixedTextMeasurer.font_metrics(font)
    }
}

impl WebHost {
    pub(crate) fn update_animated_styles(&mut self) {
        let timed = self.sub.devtools.start();
        self.reconcile_dom();
        self.sub.devtools.lap(timed, |p| &mut p.dom_reconcile_us);
        if std::mem::take(&mut self.dirty.hints) {
            self.page.hints = presentational_hints(&self.page.dom, self.page.doc);
            self.dirty.engine = true;
        }
        let mut rebuilt = false;
        if std::mem::take(&mut self.dirty.engine) {
            let timed = self.sub.devtools.start();
            let mut engine = self.page.sheets.engine(&self.page.hints);
            // `CSS.registerProperty` registrations outlive the sheets and win over `@property`.
            engine.adopt_registry(self.engine.registry(), true);
            self.devtools_engine_replaced(&mut engine);
            self.engine = engine;
            for (i, &(_, id)) in self.shadow.document_adopted.iter().enumerate() {
                if let Some(sheet) = self.shadow.sheets.get(&id) {
                    self.engine.add_author_stylesheet_with_source(sheet.parsed.clone(), RuleOriginKind::AdoptedStylesheet(i + 1));
                }
            }
            self.sub.devtools.lap(timed, |p| &mut p.style_engine_us);
            (self.dirty.style, rebuilt) = (true, true);
        }
        if self.shadow.engines_dirty {
            self.rebuild_shadow_engines();
            (self.dirty.style, rebuilt) = (true, true);
        }
        if rebuilt {
            self.paint_cache.invalidate_hover_filter();
            // Registered custom properties are the document's, in every shadow tree too.
            for engine in self.shadow.shadow_engines.values_mut() {
                engine.adopt_registry(self.engine.registry(), false);
            }
        }
        if !self.dirty.style && !self.dirty.attr_nodes.is_empty() {
            crate::relayout_local::try_fast_attr_restyle(self);
        }
        let now = self.clock.anim_now();
        if std::mem::take(&mut self.dirty.style) {
            self.restyle(now, true);
            self.dirty.layout = true;
        } else if self.animations.needs_sample(now) {
            let prev_animated = if !self.page.inline_svg_nodes.is_empty() {
                self.animations.animated_nodes.clone()
            } else {
                std::collections::HashSet::new()
            };
            // Paint-only samples patch the laid-out tree in place.
            if crate::anim_patch::sample_animations_incremental(self, now) == crate::anim_patch::AnimSampleOutcome::NeedsLayout {
                self.dirty.layout = true;
                if !self.page.inline_svg_nodes.is_empty() {
                    crate::svg_embed::sync_inline_svgs_for_animations(self, &prev_animated);
                }
            }
        }
    }

    fn restyle(&mut self, now: f64, reconcile_animations: bool) {
        let timed = self.sub.devtools.start();
        self.dirty.attr_nodes.clear();
        self.dirty.local_layout_roots.clear();
        let vp = self.media_ctx();
        // Mutations a turn kept from reconciliation still count.
        if self.page.table_hints.is_none() || self.page.dom.dirty_flags().contains(makepad_web_dom::DomDirtyFlags::TABLE_HINT) {
            self.page.table_hints = Some(table_hints(&self.page.dom, self.page.doc));
        }
        let hints = self.page.table_hints.as_ref().expect("table hints computed above");
        let base = compute_styles_with_table_hints(&self.page.dom, self.page.doc, &self.engine, &self.shadow,
            vp, &self.styles.containers, hints);
        if reconcile_animations {
            if self.animations.needs_sample(now) {
                self.animations.sample(&self.page.dom,&self.base_styles,&mut self.styles,&self.engine,vp,now);
            }
            // An element without a base style showed its base style.
            self.animations.reconcile(&self.page.dom,&self.base_styles,&self.styles,&base,&self.styles,&self.engine,
                &self.shadow.shadow_engines,vp,now,self.has_rendered_once,self.config.max_animations);
        }
        // Static pages use a single style map; an animated one keeps the base styles of
        // the effects' elements and their descendants only. Only element styles receive
        // animation overrides, so pseudo-element maps never need copying.
        self.base_styles = if self.animations.has_effects() {
            crate::anim_patch::sparse_base(&self.page.dom, &self.animations, &base)
        } else {
            Default::default()
        };
        self.styles = base;
        self.register_background_images();
        self.sync_document_fonts();
        // Replacing the style map removes sampled overrides even at the same timestamp.
        if self.animations.has_effects() || self.animations.needs_sample(now) {
            self.sample_animations(now);
        }
        let published = self.events_out.len();
        crate::svg_embed::sync_inline_svgs(self);
        fe_image::publish_fe_images(self, published);
        self.sub.devtools.lap(timed, |p| &mut p.style_recalc_us);
        if timed.is_some() {
            self.sub.devtools.frame_accum.style_dirty_count = self.styles.elements.len() as u32;
        }
    }

    fn sample_animations(&mut self, now: f64) -> bool {
        let vp = self.media_ctx();
        let changed = self.animations.sample(&self.page.dom, &self.base_styles, &mut self.styles, &self.engine, vp, now);
        crate::anim_patch::release_finished(self);
        changed
    }

    /// Brings styles up to date; `Some(full)` when a layout is due, `full` false when
    /// only the subtrees an incremental restyle stashed need one.
    fn prepare_layout(&mut self) -> Option<bool> {
        self.update_animated_styles();
        if std::mem::take(&mut self.dirty.layout) {
            Some(true)
        } else {
            (!self.dirty.local_layout_roots.is_empty()).then_some(false)
        }
    }

    /// A full layout, or the stashed subtrees in place when that is exact. Returns
    /// whether the full layout ran.
    fn run_layout(&mut self, full: bool, measurer: &mut dyn TextMeasurer) -> bool {
        if !full && self.layout_stashed_roots(measurer) {
            return false;
        }
        self.layout(measurer);
        true
    }

    pub(crate) fn ensure_layout_for_js(&mut self) {
        // Script read geometry after a change: the restyle and layout it forces are timed as such.
        let forced = self.sub.devtools.start();
        let Some(full) = self.prepare_layout() else { return };
        let mut cache = std::mem::take(&mut self.text_cache);
        let mut measurer = CachedMeasurer { cache: &mut cache, approximate: false, ahem: self.config.enable_ahem_font };
        let ran_full = self.run_layout(full || self.dirty.layout_approx, &mut measurer);
        // A splice keeps the approximations of the boxes it left alone.
        self.dirty.layout_approx = measurer.approximate || (!ran_full && self.dirty.layout_approx);
        if !self.styles.elements.is_empty() { self.has_rendered_once = true; }
        self.dirty.paint = true;
        self.text_cache = cache;
        self.sub.devtools.forced_layout(forced);
    }

    pub(crate) fn flush_layout(&mut self, inner: &mut dyn TextMeasurer) -> bool {
        let layout = self.prepare_layout();
        if layout.is_none() && !self.dirty.layout_approx { return false; }
        let full = layout != Some(false) || self.dirty.layout_approx;
        self.dirty.layout_approx = false;
        let mut cache = std::mem::take(&mut self.text_cache);
        self.run_layout(full, &mut RecordingMeasurer { cache: &mut cache, inner });
        self.has_rendered_once = true;
        self.text_cache = cache;
        self.dirty.paint = true;
        true
    }

    fn register_background_images(&mut self) {
        let styles = &self.styles;
        let all = styles.elements.values().chain(styles.before.values()).chain(styles.after.values()).chain(styles.marker.values());
        let wanted = wanted_images(&self.page, all);
        self.request_background_images(wanted);
        let styles = &self.styles;
        self.page.pictures.wants_unoriented |= styles.elements.values().chain(styles.before.values()).chain(styles.after.values())
            .any(|s| s.inherited.image_orientation() == makepad_web_css::ImageOrientation::None);
        self.upload_unoriented_pictures();
    }

    /// [`Self::register_background_images`] for the element styles of `nodes` alone.
    pub(crate) fn register_background_images_for(&mut self, nodes: &[NodeId]) {
        let wanted = wanted_images(&self.page, nodes.iter().filter_map(|n| self.styles.elements.get(n)));
        self.request_background_images(wanted);
        if nodes.iter().filter_map(|n| self.styles.elements.get(n))
            .any(|s| s.inherited.image_orientation() == makepad_web_css::ImageOrientation::None)
        {
            self.page.pictures.wants_unoriented = true;
            self.upload_unoriented_pictures();
        }
    }

    fn request_background_images(&mut self, wanted: Vec<(String, Url)>) {
        for (raw, url) in wanted {
            if self.page.pictures.background_urls.contains_key(&raw) { continue; }
            let index = self.request_image(url);
            self.page.pictures.background_urls.insert(raw, index);
        }
    }

    /// Uploads the unturned pixels of every EXIF-turned raster picture once some style asks for
    /// `image-orientation: none` (CSS Images 3 §5.1), from the pixels kept for `drawImage()`.
    /// Cost: one pass over each such picture's pixels, once.
    pub(crate) fn upload_unoriented_pictures(&mut self) {
        let pictures = &mut self.page.pictures;
        if !pictures.wants_unoriented || pictures.exif.len() == pictures.unoriented.len() {
            return;
        }
        let todo: Vec<(usize, u8)> = pictures.exif.iter().filter(|(i, _)| !pictures.unoriented.contains_key(i)).map(|(&i, &o)| (i, o)).collect();
        for (idx, orientation) in todo {
            let Some((w, h, rgba)) = self.page.pictures.raster_rgba.get(&idx).cloned() else { continue };
            let upright = makepad_image_decode::Decoded { width: w as usize, height: h as usize, frames: vec![rgba], ..Default::default() };
            let stored = makepad_image_decode::apply_exif_orientation(upright, makepad_image_decode::inverse_exif_orientation(u16::from(orientation)));
            let handle = makepad_web_types::ImageHandle(self.worker.handle());
            let (width, height) = (stored.width as u32, stored.height as u32);
            let rgba = stored.frames.into_iter().next().unwrap_or_default();
            self.events_out.push(crate::RuntimeEvent::Resource(crate::ResourceOp::PutImageRgba { handle, width, height, rgba }));
            self.page.pictures.unoriented.insert(idx, handle);
            self.dirty.layout = true;
        }
    }
}

/// The image URLs `styles` name that the page has not requested yet. A
/// `::first-letter` style rides on its block's box style.
fn wanted_images<'a>(page: &Page, styles: impl Iterator<Item = &'a makepad_web_css::ComputedStyle>) -> Vec<(String, Url)> {
    let mut wanted: Vec<(String, Url)> = Vec::new();
    for style in styles.flat_map(|s| std::iter::once(s).chain(s.box_style.first_letter.as_deref())) {
        let bs = &style.box_style;
        let mut extra: Vec<String> = crate::tree_build::build_images::content_image(bs).map(|s| s.url).into_iter().collect();
        extra.extend(crate::tree_build::build_images::background_fallbacks(bs).into_iter().flatten().flatten().flat_map(|f| f.urls));
        extra.extend(crate::tree_build::build_images::remote_document_urls(bs));
        let urls = bs.background_images.iter().chain(bs.mask.iter().flat_map(|mask| &mask.images))
            .filter_map(|image| if let BackgroundImage::Url(raw) = image { Some(raw) } else { None });
        for raw in urls.chain(extra.iter()) {
            if raw.trim().is_empty() || page.pictures.background_urls.contains_key(raw) { continue; }
            if let Ok(url) = Url::parse_with_base(raw, &page.base) {
                wanted.push((raw.clone(), url));
            }
        }
    }
    wanted
}

#[cfg(test)]
mod tests {
    use crate::{PageSession, RuntimeConfig, RuntimeEvent};
    use makepad_web_net::{MockTransport, RawHttpResponse, Url};
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
    use std::time::Duration;

    #[test]
    fn nested_imports_share_their_layer_and_preserve_rollback_order() {
        let base = Url::parse("https://example.test/").unwrap();
        let mut transport = MockTransport::default();
        for (path, css) in [
            ("outer.css", "@import 'inner.css'; #target { --winner: outer !important; }"),
            ("inner.css", "#target { --winner: inner !important; color: red; }"),
            ("named.css", "#target { animation-composition: add; transition-behavior: allow-discrete; }"),
        ] {
            let mut r = RawHttpResponse::new(200, css.as_bytes().to_vec());
            r.headers.push(("Content-Type".into(), "text/css".into()));
            transport.insert("GET", &Url::parse_with_base(path, &base).unwrap(), r);
        }
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), transport);
        page.handle_command(PageCommand::LoadHtml { base_url: base.to_string(), html: r#"<!doctype html>
            <style>
                @layer named, rollback;
                @import "outer.css" layer;
                @import "named.css" layer(named);
                #target { --winner: unlayered; color: green; }
                @layer named { #target { width: 23px; } }
                @layer rollback { #target { all: revert-layer !important; } }
            </style><div id="target" style="width: 99px"></div>"#.into() }, &mut FixedTextMeasurer);
        page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
        let result = page.handle_command(PageCommand::EvalJs { id: 1, source: r#"
            const s = getComputedStyle(target);
            const sheet = new CSSStyleSheet();
            sheet.replaceSync('@layer foo { @scope (.a) { b { width: 1px; } } }');
            const scope = sheet.cssRules[0].cssRules[0], rules = scope.cssRules;
            const held = rules[0], decl = held.style;
            scope.insertRule('i {}', 0);
            decl.width = '5px';
            const moved = rules[1] === held && held.parentRule === scope && held.style.width === '5px';
            scope.deleteRule(0);
            [s.getPropertyValue('--winner'), s.width, s.animationComposition, s.transitionBehavior,
             moved && rules[0] === held && decl.width === '5px'].join('|')
        "#.into() }, &mut FixedTextMeasurer);
        let value = result.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
            _ => None,
        });
        assert_eq!(value.as_deref(), Some("outer|23px|add|allow-discrete|true"));
    }

    /// A small `data:` picture decodes when it is asked for, so an inline script after the
    /// `<img>` reads its size and `complete` without waiting for a worker.
    #[test]
    fn data_url_image_decodes_synchronously_before_inline_script_layout() {
        let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAADCAIAAAA2iEnWAAAAD0lEQVR4nGNgaGAAIRQKAB+VAwEwym9BAAAAAElFTkSuQmCC";
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), MockTransport::default());
        page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(), html: format!(r#"<!doctype html>
            <body style="margin:0"><img id="i" src="{png}"><script>
                window.seen = [i.naturalWidth, i.naturalHeight, i.complete, i.getBoundingClientRect().width, i.offsetHeight].join("|");
            </script>"#) }, &mut FixedTextMeasurer);
        let result = page.handle_command(PageCommand::EvalJs { id: 1, source: "window.seen".into() }, &mut FixedTextMeasurer);
        let value = result.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
            _ => None,
        });
        assert_eq!(value.as_deref(), Some("2|3|true|2|3"), "natural size, complete and laid-out size are known to the inline script");
    }
}

/// A hashable key for a CORS settings state.
fn cors_key(cors: CorsSetting) -> u8 {
    match cors { CorsSetting::NoCors => 0, CorsSetting::Anonymous => 1, CorsSetting::UseCredentials => 2 }
}
