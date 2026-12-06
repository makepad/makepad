use crate::fetch_worker::{measure_svg, NavFetchJob, ResourceKind};
use crate::js_host::{HostAction, WebHost};
use crate::session::about_blank;
use crate::tree_build::{build_input, compute_styles, layout_id, presentational_hints, BuildContext, CssTraits, ImageState, Pictures, Sheets};
use crate::{ResourceOp, RuntimeEvent};
use makepad_web_css::{parse_media_query_list, parse_stylesheet, tokenizer::tokenize, BackgroundImage, Stylesheet, ViewportCtx};
use makepad_web_dom::{Dom, HtmlParser, Namespace, NodeId};
use makepad_web_layout::{compute_layout, LayoutNodeId, PaintableTree};
use makepad_web_net::{compute_referrer, Origin, ReferrerPolicy, Url};
use makepad_web_types::{FixedTextMeasurer, FontMetrics, FontSpec, PageEvent, Point, Size, SvgHandle, TextMeasurer};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Clone)]
enum Source { Inline(String), Link(Url) }
impl PartialEq for Source {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Inline(a), Self::Inline(b)) => a == b,
            (Self::Link(a), Self::Link(b)) => a.to_string() == b.to_string(),
            _ => false,
        }
    }
}

#[derive(Clone, PartialEq)]
struct SheetSpec { source: Source, media: Option<String> }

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
    pub referrer: Option<String>,
    pub referrer_policy: ReferrerPolicy,
    pub charset_name: &'static str,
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
            _ => declared().unwrap_or(Utf8),
        };
        let charset_name = match charset { Utf8 => "UTF-8", Utf16Le => "UTF-16LE", Utf16Be => "UTF-16BE", Windows1252 => "windows-1252" };
        Self { referrer: referrer.and_then(|r| compute_referrer(r, url, referring_policy)), referrer_policy, charset_name }
    }
}

/// The URL of a `<meta http-equiv="refresh">` that redirects at once: `0`,
/// optionally followed by `;url=...`. A delay, another scheme or the page's own
/// address gives `None`.
fn refresh_target(content: &str, page: &Page) -> Option<Url> {
    let content = content.trim_start();
    let digits = content.find(|c: char| !c.is_ascii_digit()).unwrap_or(content.len());
    if digits == 0 || content[..digits].trim_start_matches('0') != "" { return None; }
    let rest = content[digits..].trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
    // The delay ends the content or is followed by whitespace, `;` or `,`.
    if !rest.is_empty() && !rest.starts_with(|c: char| c.is_ascii_whitespace() || c == ';' || c == ',') { return None; }
    let rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let rest = rest.strip_prefix([';', ',']).unwrap_or(rest).trim_start_matches(|c: char| c.is_ascii_whitespace());
    // `url` is a keyword only when `=` follows it.
    let rest = match rest.get(..3).filter(|u| u.eq_ignore_ascii_case("url")) {
        Some(_) => rest[3..].trim_start_matches(|c: char| c.is_ascii_whitespace()).strip_prefix('=')
            .map_or(rest, |r| r.trim_start_matches(|c: char| c.is_ascii_whitespace())),
        None => rest,
    };
    let target = match rest.chars().next() {
        Some(q @ ('"' | '\'')) => rest[1..].split(q).next().unwrap_or(""),
        _ => rest.trim_end(),
    };
    if target.is_empty() { return None; }
    let url = Url::parse_with_base(target, &page.base).ok()?;
    let allowed = matches!(url.scheme(), "http" | "https") || (url.scheme() == "file" && page.is_file);
    let same = crate::session::document_part(&url.to_string()) == crate::session::document_part(&page.url.to_string());
    (allowed && !same).then_some(url)
}

/// The document being shown and everything read out of it.
pub(crate) struct Page {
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
    pub draining_ordered: bool,
    pub non_force_async: HashSet<NodeId>,
    pub script_sources: HashMap<u64, Result<String, String>>,
    pub blocking_script: Option<NodeId>,
    pub pending_script_errors: VecDeque<NodeId>,
    pub doc_write_depth: u8,
    pub doc_write_bytes: usize,
    pub write_truncated: bool,
    pub dom_content_loaded: bool,
    pub generation: Option<u64>,
    pub sheets_changed: bool,
    sheet_specs: Vec<SheetSpec>,
    pub sheet_cache: HashMap<String, (String, Url)>,
    requested_css: HashSet<String>,
    image_urls: HashMap<String, usize>,
    svg_sources: HashMap<NodeId, String>,
    /// `document.referrer`.
    pub referrer: Option<String>,
    pub referrer_policy: ReferrerPolicy,
    pub charset_name: &'static str,
    pub pending_form_submit: Option<PendingFormSubmit>,
    pub pending_refresh: Option<Url>,
    pub meta_refresh_checked: bool,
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
            origin: url.origin(),
            is_file: url.scheme() == "file",
            base,
            url,
            hints,
            sheets: Sheets::default(),
            traits: CssTraits::default(),
            pictures: Pictures::default(),
            parser: None, parser_blocked_on: None, blocking_script: None, pending_script_errors: VecDeque::new(),
            defer_queue: VecDeque::new(), async_scripts: HashMap::new(), ordered_scripts: VecDeque::new(), written_scripts: VecDeque::new(), draining_ordered: false, non_force_async: HashSet::new(), script_sources: HashMap::new(),
            doc_write_depth: 0, doc_write_bytes: 0, write_truncated: false, dom_content_loaded: false,
            generation: None, sheets_changed: true, sheet_specs: vec![], sheet_cache: HashMap::new(),
            requested_css: HashSet::new(), image_urls: HashMap::new(), svg_sources: HashMap::new(),
            referrer: None, referrer_policy: ReferrerPolicy::default(), charset_name: "UTF-8",
            pending_form_submit: None, pending_refresh: None, meta_refresh_checked: false,
            last_layout_passes: 0, warned_container_limit: false,
            dom,
            doc,
        }
    }

    fn request_image(&mut self, url: Url, actions: &mut Vec<HostAction>) -> usize {
        *self.image_urls.entry(url.to_string()).or_insert_with(|| {
            let index = self.pictures.states.len();
            self.pictures.states.push(ImageState::Pending);
            actions.push(HostAction::Resource(ResourceKind::Image { key: index as u64 }, url));
            index
        })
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
        self.page.referrer = meta.referrer;
        self.page.referrer_policy = meta.referrer_policy;
        if !meta.charset_name.is_empty() { self.page.charset_name = meta.charset_name; }
        self.worker.set_document_context(Some(self.page.url.clone()), meta.referrer_policy);
    }

    /// A GET of `url` started by this document.
    pub(crate) fn page_nav(&self, url: Url) -> NavFetchJob {
        NavFetchJob {
            origin: Some(self.page.origin.clone()), referrer: Some(self.page.url.clone()),
            referrer_policy: self.page.referrer_policy, user_activated: self.event_dispatch_depth > 0,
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
        let built = build_input(
            self.page.doc,
            BuildContext {
                dom: &self.page.dom,
                styles: &self.styles,
                pictures: &self.page.pictures,
                focus: self.input.focus,
                caret: self.input.caret,
                measurer: &mut *measurer,
            },
        );
        self.paint_tree = match &built.root {
            Some(root) => compute_layout(root, self.viewport, measurer),
            None => {
                let mut empty = PaintableTree::default();
                empty.viewport = self.viewport;
                empty
            }
        };
        self.owners = built.owners;
    }

    fn layout(&mut self, measurer: &mut dyn TextMeasurer) {
        // Intermediate container sizes must not clamp away the user's scroll.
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
            self.restyle(self.clock.now(), false);
        }
        for (id, offset) in scrolled {
            self.paint_tree.set_scroll_offset(id, offset);
        }
        self.paint_tree.set_viewport_scroll(viewport_scroll);
    }

}

#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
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
}

#[derive(Clone, Copy)]
enum Measure { Metrics(FontMetrics), Width(f32) }

#[derive(Default)]
pub(crate) struct TextMeasureCache {
    entries: HashMap<MeasureKey, (u64, Measure)>,
    order: std::collections::BTreeMap<u64, MeasureKey>,
    serial: u64,
}

impl TextMeasureCache {
    fn store(&mut self, key: MeasureKey, value: Measure) {
        self.serial += 1;
        if let Some((old, _)) = self.entries.insert(key.clone(), (self.serial, value)) { self.order.remove(&old); }
        self.order.insert(self.serial, key);
        if self.entries.len() > 4096 {
            if let Some((_, oldest)) = self.order.pop_first() { self.entries.remove(&oldest); }
        }
    }

    fn lookup(&mut self, key: MeasureKey) -> Option<Measure> {
        let (_, value) = *self.entries.get(&key)?;
        self.store(key, value);
        Some(value)
    }
}

struct RecordingMeasurer<'a> { cache: &'a mut TextMeasureCache, inner: &'a mut dyn TextMeasurer }
impl TextMeasurer for RecordingMeasurer<'_> {
    fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
        let width = self.inner.measure_width(font, text);
        self.cache.store(MeasureKey::new(font, Some(text)), Measure::Width(width));
        width
    }
    fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
        let metrics = self.inner.font_metrics(font);
        self.cache.store(MeasureKey::new(font, None), Measure::Metrics(metrics));
        metrics
    }
}
/// Measures from the cache; a miss is approximated (or exact for Ahem when `ahem`).
struct CachedMeasurer<'a> { cache: &'a mut TextMeasureCache, approximate: bool, ahem: bool }
impl CachedMeasurer<'_> {
    fn exact(&self, font: &FontSpec) -> bool { self.ahem && makepad_web_paint::is_ahem_font(font) }
}
impl TextMeasurer for CachedMeasurer<'_> {
    fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
        if self.exact(font) { return makepad_web_paint::AhemTextMeasurer.measure_width(font, text); }
        if let Some(Measure::Width(w)) = self.cache.lookup(MeasureKey::new(font, Some(text))) { return w; }
        self.approximate = true;
        FixedTextMeasurer.measure_width(font, text)
    }
    fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
        if self.exact(font) { return makepad_web_paint::AhemTextMeasurer.font_metrics(font); }
        if let Some(Measure::Metrics(m)) = self.cache.lookup(MeasureKey::new(font, None)) { return m; }
        self.approximate = true;
        FixedTextMeasurer.font_metrics(font)
    }
}

impl WebHost {
    pub(crate) fn update_animated_styles(&mut self) {
        self.reconcile_dom();
        if std::mem::take(&mut self.dirty.hints) {
            self.page.hints = presentational_hints(&self.page.dom, self.page.doc);
            self.dirty.engine = true;
        }
        let mut rebuilt = false;
        if std::mem::take(&mut self.dirty.engine) {
            let mut engine = self.page.sheets.engine(&self.page.hints);
            // `CSS.registerProperty` registrations outlive the sheets and win over `@property`.
            engine.adopt_registry(self.engine.registry(), true);
            self.engine = engine;
            for &(_, id) in &self.shadow.document_adopted {
                if let Some(sheet) = self.shadow.sheets.get(&id) { self.engine.add_author_stylesheet(sheet.parsed.clone()); }
            }
            (self.dirty.style, rebuilt) = (true, true);
        }
        if self.shadow.engines_dirty {
            self.rebuild_shadow_engines();
            (self.dirty.style, rebuilt) = (true, true);
        }
        if rebuilt {
            // Registered custom properties are the document's, in every shadow tree too.
            for engine in self.shadow.shadow_engines.values_mut() {
                engine.adopt_registry(self.engine.registry(), false);
            }
        }
        let now = self.clock.now();
        if std::mem::take(&mut self.dirty.style) {
            self.restyle(now, true);
            self.dirty.layout = true;
        } else if self.animations.needs_sample(now) {
            self.dirty.layout |= self.sample_animations(now);
        }
    }

    fn restyle(&mut self, now: f64, reconcile_animations: bool) {
        let vp = self.media_ctx();
        let base = compute_styles(&self.page.dom, self.page.doc, &self.engine, &self.shadow.shadow_engines,
            vp, &self.styles.containers);
        if reconcile_animations {
            if self.animations.needs_sample(now) {
                self.animations.sample(&self.page.dom,&self.base_styles,&mut self.styles,now);
            }
            let prior = if self.base_styles.elements.is_empty() { &self.styles } else { &self.base_styles };
            self.animations.reconcile(&self.page.dom,prior,&base,&self.styles,&self.engine,vp,
                now,self.has_rendered_once,self.config.max_animations);
        }
        // Static pages use a single style map. Only element styles receive
        // animation overrides, so pseudo-element maps never need copying.
        self.base_styles = if self.animations.has_effects() {
            crate::tree_build::Styles { elements: base.elements.clone(), ..Default::default() }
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
    }

    fn sample_animations(&mut self, now: f64) -> bool {
        let changed = self.animations.sample(&self.page.dom, &self.base_styles, &mut self.styles, now);
        if !self.animations.has_effects() {
            self.base_styles = Default::default();
        }
        changed
    }

    fn prepare_layout(&mut self) -> bool {
        self.update_animated_styles();
        std::mem::take(&mut self.dirty.layout)
    }

    pub(crate) fn ensure_layout_for_js(&mut self) {
        if !self.prepare_layout() { return; }
        let mut cache = std::mem::take(&mut self.text_cache);
        let mut measurer = CachedMeasurer { cache: &mut cache, approximate: false, ahem: self.config.enable_ahem_font };
        self.layout(&mut measurer);
        self.dirty.layout_approx = measurer.approximate;
        self.dirty.paint = true;
        self.text_cache = cache;
    }

    pub(crate) fn flush_layout(&mut self, inner: &mut dyn TextMeasurer) -> bool {
        let layout = self.prepare_layout();
        if !layout && !self.dirty.layout_approx { return false; }
        self.dirty.layout_approx = false;
        let mut cache = std::mem::take(&mut self.text_cache);
        self.layout(&mut RecordingMeasurer { cache: &mut cache, inner });
        self.has_rendered_once = true;
        self.text_cache = cache;
        self.dirty.paint = true;
        true
    }

    pub(crate) fn reconcile_dom(&mut self) {
        let page = &mut self.page;
        let generation = page.dom.generation();
        if page.generation != Some(generation) {
            let initial = page.generation.replace(generation).is_none();
            let dom = &page.dom;
            let base = dom.descendants(page.doc)
                .find(|&n| dom.is_element(n, Namespace::Html, "base") && dom.has_attr(n, "href"))
                .and_then(|n| Url::parse_with_base(dom.get_attr(n, "href")?, &page.url).ok())
                .unwrap_or_else(|| page.url.clone());
            if base.to_string() != page.base.to_string() {
                page.sheets_changed = true;
                page.pictures.background_urls.clear();
            }
            page.base = base;
            let mut sheets = Vec::new();
            let mut title = None;
            let mut pics = Vec::new();
            let (mut policy, mut refresh) = (None, None);
            let scan_refresh = !page.meta_refresh_checked && page.pending_refresh.is_none();
            for node in dom.descendants(page.doc) {
                let Some(e) = dom.element_data(node) else { continue };
                if e.is_html("meta") {
                    let is = |attr: &str, value: &str| e.attr(attr).is_some_and(|a| a.trim().eq_ignore_ascii_case(value));
                    if is("name", "referrer") {
                        policy = e.attr("content").and_then(ReferrerPolicy::parse_token).or(policy);
                    } else if scan_refresh && refresh.is_none() && is("http-equiv", "refresh") {
                        refresh = e.attr("content").and_then(|c| refresh_target(c, page));
                    }
                }
                if e.is_html("title") && title.is_none() {
                    title = Some(crate::tree_build::collapsed(&dom.text_content(node)));
                }
                if let Some(style) = e.attr("style") { page.traits.scan(style); }
                let source = if e.is_html("style") {
                    Some(Source::Inline(dom.text_content(node)))
                } else if e.is_html("link") && e.attr("disabled").is_none()
                    && e.attr("rel").is_some_and(|r| r.split_ascii_whitespace().any(|r| r.eq_ignore_ascii_case("stylesheet"))) {
                    e.attr("href").filter(|h| !h.trim().is_empty())
                        .and_then(|h| Url::parse_with_base(h, &page.base).ok()).map(Source::Link)
                } else { None };
                if let Some(source) = source {
                    let media = e.attr("media").filter(|m| !m.trim().is_empty()).map(str::to_owned);
                    page.traits.viewport |= media.is_some();
                    sheets.push(SheetSpec { source, media });
                }
                if e.is_html("img") || (e.ns == Namespace::Svg && e.tag == "svg") { pics.push(node); }
            }
            let (mut images, mut svgs) = (HashMap::new(), HashMap::new());
            for node in pics { self.register_picture(node, &mut images, &mut svgs); }
            self.reconcile_shadow_trees(&mut images, &mut svgs);
            let page = &mut self.page;
            if let Some(policy) = policy.filter(|&p| p != page.referrer_policy) {
                page.referrer_policy = policy;
                self.worker.set_referrer_policy(policy);
            }
            if scan_refresh {
                // Before `</head>` is parsed a later `<meta>` may still come.
                page.meta_refresh_checked = refresh.is_some() || page.parser.is_none();
                page.pending_refresh = refresh;
            }
            page.pictures.images = images;
            page.pictures.svgs.retain(|n,_| svgs.contains_key(n));
            page.svg_sources = svgs;
            let title = title.unwrap_or_default();
            if initial || self.title != title {
                self.title = title.clone();
                self.events_out.push(RuntimeEvent::Page(PageEvent::TitleChanged(title)));
            }
            if sheets != page.sheet_specs { page.sheet_specs = sheets; page.sheets_changed = true; }
            self.dirty.style = true;
        }
        if std::mem::take(&mut self.page.sheets_changed) {
            self.fonts.css_viewport = None;
            self.page.sheets = Sheets::default();
            let specs = self.page.sheet_specs.clone();
            for spec in specs {
                let media = spec.media.map(|m| parse_media_query_list(&tokenize(&m)));
                let slot = self.page.sheets.add(None, media, self.page.base.clone());
                self.add_sheet(slot, 0, spec.source, &mut HashSet::new());
            }
            self.dirty.engine = true;
        }
    }

    fn register_background_images(&mut self) {
        let page = &mut self.page;
        let styles = &self.styles;
        for style in styles.elements.values().chain(styles.before.values()).chain(styles.after.values()).chain(styles.marker.values()) {
            let bs = &style.box_style;
            for image in bs.background_images.iter().chain(bs.mask.iter().flat_map(|mask| &mask.images)) {
                let BackgroundImage::Url(raw) = image else { continue };
                if page.pictures.background_urls.contains_key(raw) { continue; }
                if let Ok(url) = Url::parse_with_base(raw, &page.base) {
                    let index = page.request_image(url, &mut self.actions);
                    page.pictures.background_urls.insert(raw.clone(), index);
                }
            }
        }
    }

    /// Reads an `<img>` or outermost inline `<svg>` into the picture tables.
    fn register_picture(&mut self, node: NodeId, images: &mut HashMap<NodeId, usize>, svgs: &mut HashMap<NodeId, String>) {
        let page = &mut self.page;
        let dom = &page.dom;
        let Some(e) = dom.element_data(node) else { return };
        if e.is_html("img") {
            if let Some(url) = e.attr("src").filter(|s| !s.trim().is_empty()).and_then(|s| Url::parse_with_base(s, &page.base).ok()) {
                images.insert(node, page.request_image(url, &mut self.actions));
            }
        } else if !dom.ancestors(node).any(|p| dom.element_data(p).is_some_and(|p| p.ns == Namespace::Svg)) {
            let source = dom.serialize_html(node);
            if page.svg_sources.get(&node) != Some(&source) {
                if let Ok((w,h)) = measure_svg(&source) {
                    self.next_id += 1;
                    const INLINE_SVG_HANDLE_BIT: u64 = 1 << 63;
                    let handle = SvgHandle(INLINE_SVG_HANDLE_BIT | self.next_id);
                    self.events_out.push(RuntimeEvent::Resource(ResourceOp::PutSvg { handle, source: source.clone() }));
                    page.pictures.svgs.insert(node, (handle, Size::new(w,h)));
                } else { page.pictures.svgs.remove(&node); }
            }
            svgs.insert(node, source);
        }
    }

    /// Walks every connected shadow tree: records each root's `<style>`
    /// texts (an empty list too), scans their CSS for traits and reads the
    /// pictures inside. Marks the shadow engines stale when a source changed.
    fn reconcile_shadow_trees(&mut self, images: &mut HashMap<NodeId, usize>, svgs: &mut HashMap<NodeId, String>) {
        let page = &mut self.page;
        let dom = &page.dom;
        let mut roots: Vec<NodeId> = dom.descendants(page.doc).filter_map(|n| dom.shadow_root(n)).collect();
        let (mut sources, mut pics) = (HashMap::new(), Vec::new());
        while let Some(sr) = roots.pop() {
            let mut texts = Vec::new();
            for node in dom.descendants(sr) {
                let Some(e) = dom.element_data(node) else { continue };
                roots.extend(e.shadow_root);
                if let Some(style) = e.attr("style") { page.traits.scan(style); }
                if e.is_html("style") {
                    let css = dom.text_content(node);
                    page.traits.scan(&css);
                    texts.push(css);
                } else if e.is_html("img") || (e.ns == Namespace::Svg && e.tag == "svg") { pics.push(node); }
            }
            sources.insert(sr, texts);
        }
        if sources != self.shadow.shadow_style_sources {
            self.shadow.shadow_style_sources = sources;
            self.shadow.engines_dirty = true;
        }
        for node in pics { self.register_picture(node, images, svgs); }
    }

    fn add_sheet(&mut self, slot: usize, depth: u8, source: Source, path: &mut HashSet<String>) {
        let mut path_entry = None;
        let (css, base) = match source {
            Source::Inline(css) => (css, self.page.base.clone()),
            Source::Link(url) => {
                let key = url.to_string();
                if !path.insert(key.clone()) { return; }
                let Some(cached) = self.page.sheet_cache.get(&key) else {
                    if self.page.requested_css.insert(key.clone()) {
                        self.actions.push(HostAction::Resource(ResourceKind::Stylesheet { slot, depth }, url));
                    }
                    path.remove(&key);
                    return;
                };
                path_entry = Some(key);
                cached.clone()
            }
        };
        self.page.traits.scan(&css);
        let mut sheet = parse_stylesheet(&css);
        if path_entry.is_some() {
            sheet.rebase_urls(&mut |raw| Url::parse_with_base(raw, &base).ok().map(|u| u.to_string()));
        }
        for import in sheet.imports() {
            if depth >= self.config.max_import_depth { continue; }
            let Ok(url) = Url::parse_with_base(&import.url, &base) else { continue };
            let media = (!import.media.queries.is_empty()).then(|| import.media.clone());
            self.page.traits.viewport |= media.is_some();
            let child = self.page.sheets.add(Some(slot), media, self.page.base.clone());
            self.add_sheet(child, depth + 1, Source::Link(url), path);
        }
        self.page.sheets.slots[slot].base = base.clone();
        self.page.sheets.slots[slot].sheet = Some(sheet);
        if let Some(key) = path_entry { path.remove(&key); }
    }
}
