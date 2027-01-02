#![forbid(unsafe_code)]
//! The style, subresource and layout pipeline of child browsing contexts.
//!
//! Each active `<iframe>` document keeps its own style sheets, computed styles and laid-out
//! [`PaintableTree`]. After the top-level layout, [`WebHost::layout_subframes`] walks the
//! frames shallowest first, lays each one out at its `<iframe>`'s content-box size, then
//! hangs every tree off its parent's `PaintableTree::subframes`, deepest first, so the
//! painter splices it in at the iframe's own paint slot.
//!
//! Cost: a frame whose DOM, sheets, size, focus and pictures are unchanged keeps its
//! `Arc<PaintableTree>` (O(1)). DOM changes in it are dealt out to it
//! (`WebHost::deal_out_changes`) and restyle and lay out their own subtrees by the page's
//! incremental pipeline, which the frame's document enters through `WebHost::with_frame_view`;
//! what that cannot do exactly takes one style pass and one layout of the frame's document.

use crate::anim_runtime::AnimationEngine;
use crate::fetch_worker::ResourceKind;
use crate::frames::FrameState;
use crate::js_host::{HostAction, WebHost};
use crate::session_ext::CorsSetting;
use crate::page::frame_view::FrameView;
use crate::tree_build::{layout_id, presentational_hint_css, ImageState, Sheets, Styles};
use makepad_web_css::{parse_media_query_list, parse_stylesheet, tokenizer::tokenize, BackgroundImage, ComputedStyle, CssRule, MediaRule, RuleOriginKind, StyleEngine, Stylesheet};
use makepad_web_dom::{Namespace, NodeId};
use makepad_web_layout::{LayoutNodeId, PaintNode, PaintableTree};
use makepad_web_net::Url;
use makepad_web_types::{Point, Size, TextMeasurer};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Where one of a frame document's style sheets comes from, in document order.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum FrameSheetSource {
    Inline(String),
    /// A `<link rel=stylesheet>`, by its absolute URL.
    Link(String),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FrameSheetSpec {
    pub source: FrameSheetSource,
    pub media: Option<String>,
    /// The `<link>`'s CORS settings; its `@import`s are fetched the same way.
    pub cors: CorsSetting,
}

/// What a frame's last layout was made from besides its document's DOM and styles; an equal
/// key reuses the tree.
#[derive(Clone, Copy, PartialEq)]
struct LayoutKey {
    size: (u32, u32),
    sheets: u64,
    pictures_ready: usize,
    cross_origin_to_parent: bool,
}

pub(crate) struct FrameRenderState {
    pub sheets: Sheets,
    pub sheet_specs: Vec<FrameSheetSpec>,
    /// The CORS settings each sheet slot (and its imports) is fetched with.
    pub sheet_cors: HashMap<usize, CorsSetting>,
    /// Fetched sheet text and final URL by requested URL.
    pub sheet_cache: HashMap<String, (String, Url)>,
    pub requested_css: HashSet<String>,
    pub hints: Stylesheet,
    /// The text `hints` were parsed from.
    hint_css: String,
    pub style_engine: StyleEngine,
    pub styles: Styles,
    /// Sparse un-animated base styles for elements currently targeted by CSS/Web animations in this frame.
    pub base_styles: Styles,
    /// CSS transitions, CSS `@keyframes`, and Web Animations owned by this frame's document.
    pub animations: AnimationEngine,
    pub has_rendered_once: bool,
    pub paint_tree: Arc<PaintableTree>,
    pub owners: HashMap<LayoutNodeId, NodeId>,
    pub pseudo_boxes: crate::pseudo_element_js::PseudoBoxes,
    pub layout_count: u64,
    /// The DOM generation the sheets, hints and pictures are current at; `None` reads them again.
    pub generation: Option<u64>,
    pub(crate) view: FrameView,
    pub dirty_style: bool,
    pub dirty_layout: bool,
    /// The last holder layout supplied no usable viewport. Keep child changes pending
    /// until a holder layout can size this frame, including responsive measurement.
    pub waiting_for_viewport: bool,
    /// The frame viewport's scroll, kept across layouts.
    pub scroll: Point,
    /// A sheet of the document changed or arrived: its engine is built again.
    pub(crate) dirty_engine: bool,
    sheets_version: u64,
    /// The viewport the styles are of.
    pub(crate) styled_size: Option<Size>,
    /// The color scheme preference the styles are of, and the only one the page supports.
    pub(crate) dark: bool,
    pub(crate) page_dark: Option<bool>,
    /// The [`Self::own_view`] the loaded document knows of.
    pub(crate) told: Option<(Size, bool)>,
    key: Option<LayoutKey>,
}

impl Default for FrameRenderState {
    fn default() -> Self {
        Self::new(0)
    }
}

impl FrameRenderState {
    pub(crate) fn new(anim_tag: u32) -> Self {
        Self {
            sheets: Sheets::default(), sheet_specs: Vec::new(), sheet_cors: HashMap::new(), sheet_cache: HashMap::new(),
            requested_css: HashSet::new(), hints: Stylesheet::default(), hint_css: String::new(), style_engine: StyleEngine::new(),
            styles: Styles::default(), base_styles: Styles::default(), animations: AnimationEngine::with_tag(anim_tag),
            has_rendered_once: false, paint_tree: Arc::default(), owners: HashMap::new(),
            pseudo_boxes: HashMap::new(), layout_count: 0,
            generation: None, view: FrameView::default(), dirty_style: true, dirty_layout: true,
            waiting_for_viewport: false, scroll: Point::ZERO,
            dirty_engine: true, sheets_version: 0, styled_size: None, dark: false, page_dark: None, told: None, key: None,
        }
    }

    /// Whether the laid-out tree lags the styles or the DOM.
    pub(crate) fn layout_due(&self) -> bool {
        self.dirty_layout || !self.view.dirty.local_layout_roots.is_empty()
    }

    /// A linked sheet of this frame arrived (or failed: `None` keeps it empty).
    pub(crate) fn sheet_arrived(&mut self, requested: &Url, sheet: Option<(String, Url)>) {
        let key = requested.to_string();
        self.sheet_cache.insert(key, sheet.unwrap_or_else(|| (String::new(), requested.clone())));
        self.dirty_engine = true;
    }
}

/// What a frame's document and its shadow trees name.
#[derive(Default)]
struct FrameScan {
    /// The `<style>` and `<link rel=stylesheet>` of the document in tree order.
    specs: Vec<FrameSheetSpec>,
    /// The `<img>` sources, those in shadow trees too.
    images: Vec<(NodeId, Url, CorsSetting)>,
    /// The `<style>` texts of every shadow tree, an empty list too.
    shadow_styles: HashMap<NodeId, Vec<String>>,
}

fn scan_frame_doc(h: &WebHost, doc: NodeId, base: &Url) -> FrameScan {
    let dom = &h.page.dom;
    let mut scan = FrameScan::default();
    let mut trees = vec![doc];
    while let Some(tree) = trees.pop() {
        let mut texts = (tree != doc).then(Vec::new);
        for n in dom.descendants(tree) {
            let Some(e) = dom.element_data(n) else { continue };
            trees.extend(e.shadow_root);
            if e.ns != Namespace::Html || h.shadow.disabled_sheets.contains(&n) { continue; }
            let media = e.attr("media").map(str::to_owned).filter(|m| !m.trim().is_empty());
            let cors = CorsSetting::from_attr(e.attr("crossorigin"));
            match (e.tag.as_str(), &mut texts) {
                ("style", _) if !h.csp_allows_style(doc, n) => {}
                ("style", Some(texts)) => texts.push(dom.text_content(n)),
                ("style", None) => scan.specs.push(FrameSheetSpec { source: FrameSheetSource::Inline(dom.text_content(n)), media, cors: CorsSetting::NoCors }),
                ("link", None) => {
                    let rel = e.attr("rel").unwrap_or("");
                    let is_sheet = rel.split_ascii_whitespace().any(|r| r.eq_ignore_ascii_case("stylesheet"))
                        && !rel.split_ascii_whitespace().any(|r| r.eq_ignore_ascii_case("alternate"));
                    let href = e.attr("href").map(str::trim).filter(|h| !h.is_empty());
                    if let (true, Some(url)) = (is_sheet, href.and_then(|h| Url::parse_with_base(h, base).ok())) {
                        scan.specs.push(FrameSheetSpec { source: FrameSheetSource::Link(url.to_string()), media, cors });
                    }
                }
                ("img", _) => {
                    if let Some(url) = e.attr("src").map(str::trim).filter(|s| !s.is_empty()).and_then(|s| Url::parse_with_base(s, base).ok()) {
                        scan.images.push((n, url, cors));
                    }
                }
                _ => {}
            }
        }
        if let Some(texts) = texts { scan.shadow_styles.insert(tree, texts); }
    }
    scan
}

/// Absolute URLs for every `url()` of a frame's sheet, so the shared picture table never
/// resolves a frame's relative reference against the top-level document.
fn rebase(sheet: &mut Stylesheet, base: &Url) {
    sheet.rebase_urls(&mut |raw| (!raw.trim().is_empty()).then(|| Url::parse_with_base(raw, base).ok()).flatten().map(|u| u.to_string()));
}

struct SheetLoad<'a> {
    render: &'a mut FrameRenderState,
    actions: &'a mut Vec<HostAction>,
    iframe_id: u64,
    load_id: u64,
    max_depth: u8,
}

impl SheetLoad<'_> {
    /// Parses one sheet and expands its `@import`s in place (as the top-level loader does),
    /// asking for every linked sheet not fetched yet.
    fn load(&mut self, slot: usize, depth: u8, css: &str, base: &Url, path: &mut Vec<String>) -> Stylesheet {
        let mut sheet = crate::view_transitions_css::parse_stylesheet(css);
        rebase(&mut sheet, base);
        if sheet.imports().next().is_none() { return sheet; }
        let mut rules = Vec::new();
        for rule in std::mem::take(&mut sheet.rules) {
            let CssRule::Import(import) = rule else { rules.push(rule); continue };
            let url = (depth < self.max_depth).then(|| Url::parse_with_base(&import.url, base).ok()).flatten();
            let child = url.and_then(|url| self.link(slot, depth + 1, url, path)).unwrap_or_default()
                .into_import_layer(import.layer.as_deref());
            if import.media.queries.is_empty() {
                rules.extend(child.rules);
            } else {
                rules.push(CssRule::Media(MediaRule { query: import.media, rules: child.rules }));
            }
        }
        sheet.rules = rules;
        sheet
    }

    fn link(&mut self, slot: usize, depth: u8, url: Url, path: &mut Vec<String>) -> Option<Stylesheet> {
        let key = url.to_string();
        if path.contains(&key) { return None; }
        // The text is out of the cache while its imports are read: `path` keeps them from asking
        // for this sheet again.
        let Some(cached) = self.render.sheet_cache.remove(&key) else {
            if self.render.requested_css.insert(key) {
                let kind = ResourceKind::FrameStylesheet { iframe_id: self.iframe_id, load_id: self.load_id, slot, depth };
                self.actions.push(HostAction::Resource(kind, url));
            }
            return None;
        };
        path.push(key);
        let (css, final_url) = &cached;
        let sheet = self.load(slot, depth, css, final_url, path);
        let key = path.pop().expect("pushed above");
        self.render.sheet_cache.insert(key, cached);
        Some(sheet)
    }
}

/// The holder's content box and the axis that can take a responsive measurement.
struct FrameBox {
    size: Size,
    axis: Option<bool>,
}

impl FrameBox {
    fn new(n: &PaintNode) -> Self {
        Self {
            size: Size::new(n.content_box.width, n.content_box.height),
            axis: crate::observers_js::frame_axis(&n.style),
        }
    }

    fn measure(&self, frame: &FrameState) -> Option<(bool, f32)> {
        self.axis.filter(|_| frame.responsive_opted_in)
            .map(|w| (w, if w { self.size.height } else { self.size.width }))
    }

    /// The initial viewport on the responsive axis can make a zero-sized box usable.
    fn layout_size(&self, frame: &FrameState) -> Option<Size> {
        let mut size = self.size;
        let measure = self.measure(frame);
        if let Some((width, _)) = measure.filter(|_| frame.needs_responsive_measure || frame.last_non_responsive_size != measure) {
            if width { size.width = 300.; } else { size.height = 150.; }
        }
        (size.width > 0. && size.height > 0.).then_some(size)
    }
}

impl WebHost {
    /// The `<iframe>` holding `doc`, when `doc` is an active child document.
    pub(crate) fn parent_frame_of(&self, iframe: NodeId) -> Option<NodeId> {
        let parent_doc = self.owner_document(iframe);
        if parent_doc == self.page.doc { None } else { self.frames.frame_of_doc(parent_doc) }
    }

    /// The laid-out tree of the document holding `iframe` (top-level or a frame's).
    pub(crate) fn holder_tree(&self, iframe: NodeId) -> Option<&PaintableTree> {
        let parent_doc = self.owner_document(iframe);
        if parent_doc == self.page.doc { return Some(&self.paint_tree); }
        let parent = self.frames.frame_of_doc(parent_doc)?;
        Some(&self.frames.by_iframe.get(&parent)?.render.paint_tree)
    }

    /// Whether the last layout gave `n` a box.
    pub(crate) fn has_box(&self, n: NodeId) -> bool {
        self.is_in_active_doc(n) && self.holder_tree(n).is_some_and(|tree| tree.index_of(layout_id(n)).is_some())
    }

    /// The computed styles of the document holding `n` (top-level or a frame's).
    pub(crate) fn holder_styles(&self, n: NodeId) -> Option<&Styles> {
        let doc = self.owner_document(n);
        if doc == self.page.doc { return Some(&self.styles); }
        let parent = self.frames.frame_of_doc(doc)?;
        Some(&self.frames.by_iframe.get(&parent)?.render.styles)
    }

    /// A local splice can grow a zero-sized iframe. Only the main tree is spliced,
    /// so a direct index lookup suffices even for a page with nested frames.
    pub(crate) fn has_revealed_subframe(&self) -> bool {
        self.frames.by_iframe.iter().any(|(&iframe, f)| {
            f.active && f.remote.is_none() && f.render.waiting_for_viewport
                && self.paint_tree.find(layout_id(iframe)).is_some_and(|n| FrameBox::new(n).layout_size(f).is_some())
        })
    }

    /// Reconciles stylesheets/images, computes styles, and lays out all active `<iframe>`
    /// documents at their laid-out `content_box` size (recursively up to `MAX_IFRAME_DEPTH`),
    /// attaching each `Arc<PaintableTree>` into its parent `PaintableTree::subframes`.
    pub(crate) fn layout_subframes(&mut self, measurer: &mut dyn TextMeasurer) {
        if self.frames.by_iframe.is_empty() { return; }
        let mut order: Vec<(usize, NodeId)> = self.frames.by_iframe.iter()
            .filter(|(iframe, f)| f.active && self.is_in_active_doc(**iframe))
            .map(|(iframe, f)| (self.frame_depth(f.doc), *iframe))
            .collect();
        order.sort_unstable_by_key(|&(depth, iframe)| (depth, iframe.0.get()));
        let mut laid_out = Vec::with_capacity(order.len());
        for &(depth, iframe) in &order {
            if self.frames.popups.contains_key(&iframe) {
                // A window of its own has no box in the page, and no tree takes it.
                self.render_frame(iframe, self.frame_viewport_size(iframe), measurer);
                continue;
            }
            let holder = self.holder_tree(iframe).and_then(|t| t.find(layout_id(iframe))).map(FrameBox::new);
            let Some(f) = self.frames.by_iframe.get_mut(&iframe) else { continue };
            let size = holder.as_ref().and_then(|h| h.layout_size(f));
            f.render.waiting_for_viewport = size.is_none();
            let Some(holder) = holder else { continue };
            let measure = holder.measure(f);
            if f.last_non_responsive_size != measure {
                f.last_non_responsive_size = measure;
                f.needs_responsive_measure |= measure.is_some();
            }
            let Some(size) = size else { continue };
            if let Some((_, binding)) = f.remote {
                let id = layout_id(iframe);
                self.paint_tree.subframes.remove(&id);
                if let Some(surface) = binding { self.paint_tree.embedded_surfaces.insert(id, surface); }
                continue;
            }
            self.render_frame(iframe, size, measurer);
            laid_out.push((depth, iframe));
        }
        let shown: HashSet<LayoutNodeId> = laid_out.iter().map(|&(_, iframe)| layout_id(iframe)).collect();
        // Deepest first, so a tree is complete before its parent takes it.
        for &(_, iframe) in laid_out.iter().rev() {
            let Some(tree) = self.frames.by_iframe.get(&iframe).map(|f| &f.render.paint_tree) else { continue };
            if tree.subframes.keys().any(|id| !shown.contains(id)) {
                self.with_frame_tree_mut(iframe, |tree| tree.subframes.retain(|id, _| shown.contains(id)));
            }
            let (id, tree) = (layout_id(iframe), self.frames.by_iframe[&iframe].render.paint_tree.clone());
            match self.parent_frame_of(iframe) {
                None => { self.paint_tree.subframes.insert(id, tree); }
                Some(parent) => {
                    let held = self.frames.by_iframe.get(&parent).and_then(|p| p.render.paint_tree.subframes.get(&id));
                    if !held.is_some_and(|held| Arc::ptr_eq(held, &tree)) {
                        self.with_frame_tree_mut(parent, |holder| holder.subframes.insert(id, tree));
                    }
                }
            }
        }
    }

    fn cross_origin_to_parent(&self, iframe: NodeId, url: &Url) -> bool {
        if self.page.dom.get_attr(iframe, "sandbox").is_some_and(|tokens|
            !tokens.split_ascii_whitespace().any(|t| t.eq_ignore_ascii_case("allow-same-origin"))) {
            return true;
        }
        if url.scheme() == "about" && matches!(url.path(), "blank" | "srcdoc") { return false; }
        let parent_doc = self.parent_frame_of(iframe).map_or(self.page.doc, |id| self.frames.by_iframe[&id].doc);
        !url.origin().same_origin(&self.document_origin(parent_doc))
    }

    /// Effective viewport size of an `<iframe>`: its laid-out content box when available,
    /// else its last styled size, else its `width`/`height` HTML attributes (defaulting to 300×150).
    /// A window `window.open` made has the size asked for, or that of the page's.
    pub(crate) fn frame_viewport_size(&self, iframe: NodeId) -> Size {
        if let Some(popup) = self.frames.popups.get(&iframe) { return popup.features.viewport(self.viewport); }
        if let Some(n) = self.holder_tree(iframe).and_then(|t| t.find(layout_id(iframe))) {
            if n.content_box.width > 0.0 && n.content_box.height > 0.0 {
                return Size::new(n.content_box.width, n.content_box.height);
            }
        }
        if let Some(size) = self.frames.by_iframe.get(&iframe).and_then(|f| f.render.styled_size) {
            if size.width > 0.0 && size.height > 0.0 {
                return size;
            }
        }
        let attr_px = |k: &str, def: f32| {
            self.page.dom.get_attr(iframe, k)
                .and_then(|s| s.trim().trim_end_matches("px").parse::<f32>().ok())
                .unwrap_or(def)
        };
        Size::new(attr_px("width", 300.0), attr_px("height", 150.0))
    }

    /// Brings `iframe`'s sheets, computed styles, and CSS/Web animations up to date for `size` at `now`.
    pub(crate) fn sync_frame_styles(&mut self, iframe: NodeId, size: Size, now: f64) {
        // Changes not dealt out yet: each document learns of its own first.
        if self.page.generation != Some(self.page.dom.generation()) { self.reconcile_dom(); }
        let Some(mut render) = self.take_render(iframe) else { return };
        let (doc, load_id) = { let frame = &self.frames.by_iframe[&iframe]; (frame.doc, frame.load_id) };
        let generation = self.page.dom.generation();
        if render.generation != Some(generation) {
            self.read_frame_document(&mut render, iframe, doc);
            render.generation = Some(generation);
        }
        if std::mem::take(&mut render.dirty_engine) {
            let base = render.view.base.take().expect("the document was read");
            self.rebuild_frame_engine(&mut render, iframe, load_id, &base);
            render.view.base = Some(base);
            self.shadow.adopt_registry(doc, &render.style_engine);
            render.dirty_style = true;
        }
        if self.shadow.engines_dirty {
            self.put_render(iframe, render);
            self.sync_shadow_engines();
            let Some(synced) = self.take_render(iframe) else { return };
            render = synced;
        }
        // A new viewport, the first one included, or color scheme is an environment change: the
        // document's responsive images select again.
        let dark = self.frame_preference(iframe, render.page_dark);
        let resized = render.styled_size != Some(size) || render.dark != dark;
        render.dark = dark;
        // A visibility flip can request layout without a DOM edit in this frame.
        let queued = render.view.dirty.restyle_queued();
        let pending = queued || render.layout_due() || render.dirty_style || resized;
        render.styles.containers.has_effects = render.animations.has_effects();
        let flipped = render.styles.sync_auto_contents(&self.page.pictures.remembered, pending);
        if !render.dirty_style && !resized && (queued || !flipped.is_empty()) {
            self.put_render(iframe, render);
            self.with_frame_view(iframe, |h| {
                h.hold_anchors();
                if !flipped.is_empty() && !h.restyle_flipped_contents(flipped) { h.dirty.style = true; }
                h.restyle_queued();
            });
            // A repaint may be in the tree already.
            self.paint_cache.invalidate_paint();
            self.paint_cache.moved_geometry();
            self.dirty.paint = true;
            let Some(restyled) = self.take_render(iframe) else { return };
            render = restyled;
        }
        if render.dirty_style || resized {
            render.styled_size = Some(size);
            render.dirty_style = false;
            render.dirty_layout = true;
            self.put_render(iframe, render);
            self.with_frame_view(iframe, |h| { h.hold_anchors(); h.restyle(now, true) });
            let Some(restyled) = self.take_render(iframe) else { return };
            render = restyled;
        } else if render.animations.needs_sample(now) {
            self.put_render(iframe, render);
            self.in_document(Some(iframe), |h| h.sample_in_place(now));
            return;
        }
        self.put_render(iframe, render);
        if resized { crate::media_js::refresh_frame_images(self, doc); }
    }

    /// Reads a frame's style sheets, presentational hints, language and `<img>`s out of its
    /// document. O(frame nodes); restyles nothing when none of them changed.
    fn read_frame_document(&mut self, render: &mut FrameRenderState, iframe: NodeId, doc: NodeId) {
        let url = &self.frames.by_iframe[&iframe].url;
        // An `about:srcdoc` document resolves against its container's address.
        let base = if url.scheme() == "about" { self.document_base(doc) }
            else { crate::frames_nav::frame_base(&self.page.dom, doc, url) };
        let FrameScan { specs, images, shadow_styles } = scan_frame_doc(self, doc, &base);
        self.shadow.set_style_sources(doc, shadow_styles);
        for (img, src, cors) in images {
            if !self.media.node_image.contains_key(&img) && !crate::lazy_images::defer(self, img) {
                let index = self.request_image_for(doc, src, cors);
                self.media.node_image.insert(img, index);
            }
        }
        if specs != render.sheet_specs || render.view.base.as_ref() != Some(&base) {
            render.sheet_specs = specs;
            render.view.base = Some(base);
            render.dirty_engine = true;
        }
        self.sync_shadow_hints(doc);
        let hint_css = presentational_hint_css(&self.page.dom, doc);
        if hint_css != render.hint_css {
            render.hints = parse_stylesheet(&hint_css);
            render.hint_css = hint_css;
            if !render.dirty_engine {
                render.style_engine.set_presentational_hints(render.hints.clone());
                render.dirty_style = true;
            }
        }
        render.page_dark = crate::color_scheme::page_preference(&self.page.dom, doc);
        let lang = crate::dom_adapter::pragma_language(&self.page.dom, doc);
        if lang.as_deref() != self.page.dom.document_language(doc) {
            self.page.dom.set_document_language(doc, lang.as_deref());
            render.dirty_style = true;
        }
    }

    /// Ensures `iframe` has up-to-date computed styles and reconciled/sampled animations
    /// (used by JS queries such as `getComputedStyle`, `getAnimations`, and `element.animate`).
    pub(crate) fn ensure_frame_styled(&mut self, iframe: NodeId) {
        if !self.frames.by_iframe.get(&iframe).is_some_and(|f| f.active && f.remote.is_none()) || !self.is_in_active_doc(iframe) {
            return;
        }
        self.ensure_styled_around(iframe);
        let size = self.frame_viewport_size(iframe);
        let now = self.clock.anim_now();
        self.sync_frame_styles(iframe, size, now);
    }

    /// Updates styles and samples active animations for all connected child frames.
    /// Static frames whose DOM/sheets/focus did not change stay O(1) untouched.
    pub(crate) fn update_frame_animated_styles(&mut self, now: f64) {
        if self.frames.by_iframe.is_empty() { return; }
        // The page's own restyle may have moved `:focus-within` in a frame.
        let generation = self.page.dom.generation();
        if self.page.generation != Some(generation) { self.reconcile_dom(); }
        // Geometry reads visit this path too. Check the frame's own state before
        // walking its ancestry or adding it to the depth-sorted work list.
        let mut order = Vec::new();
        for (&iframe, f) in &self.frames.by_iframe {
            if !f.active || f.remote.is_some() { continue; }
            let styled = f.render.styled_size.is_some();
            let needs_restyle = styled && (
                f.render.dirty_style
                || f.render.dirty_engine
                || f.render.generation != Some(generation)
                || f.render.view.dirty.restyle_queued()
            );
            let needs_sample = (styled || f.render.animations.has_effects())
                && f.render.animations.needs_sample(now);
            if (needs_restyle || needs_sample || self.preference_moved(iframe)) && self.is_in_active_doc(iframe) {
                order.push((self.frame_depth(f.doc), iframe));
            }
        }
        order.sort_unstable_by_key(|&(depth, iframe)| (depth, iframe.0.get()));
        for &(_, iframe) in &order {
            let size = self.frame_viewport_size(iframe);
            self.sync_frame_styles(iframe, size, now);
        }
        if !order.is_empty() { self.sync_nested_preferences(now); }
    }

    fn render_frame(&mut self, iframe: NodeId, size: Size, measurer: &mut dyn TextMeasurer) {
        let now = self.clock.anim_now();
        self.sync_frame_styles(iframe, size, now);
        let Some(frame) = self.frames.by_iframe.get(&iframe) else { return };
        let (doc, render) = (frame.doc, &frame.render);
        // Any picture finishing (an `<img>` or a background of the frame) may change its layout.
        let pictures_ready = self.page.pictures.states.iter().filter(|s| !matches!(s, ImageState::Pending)).count();
        let key = LayoutKey {
            size: (size.width.to_bits(), size.height.to_bits()), sheets: render.sheets_version,
            pictures_ready,
            cross_origin_to_parent: self.cross_origin_to_parent(iframe, &frame.url),
        };
        let full = render.key != Some(key) || render.dirty_layout || render.paint_tree.nodes.is_empty();
        if !full && !render.layout_due() { return; }
        // The `<img>`s about to be laid out, which the page's reconciliation does not list.
        let whole = [doc];
        let roots = if full { &whole[..] } else { &render.view.dirty.local_layout_roots[..] };
        let dom = &self.page.dom;
        let images: Vec<(NodeId, usize)> = roots.iter().flat_map(|&root| std::iter::once(root).chain(dom.descendants(root)))
            .filter_map(|n| self.media.node_image.get(&n).map(|&i| (n, i))).collect();
        self.page.pictures.images.extend(images);
        let scroll = render.scroll;
        let Some((spliced, scroll)) = self.with_frame_view(iframe, |h| {
            let spliced = h.run_layout(full, measurer);
            h.paint_tree.cross_origin_to_parent = key.cross_origin_to_parent;
            h.paint_tree.set_viewport_scroll(scroll);
            h.after_frame_layout();
            (spliced, h.paint_tree.viewport_scroll)
        }) else { return };
        let Some(frame) = self.frames.by_iframe.get_mut(&iframe) else { return };
        let render = &mut frame.render;
        render.scroll = scroll;
        render.layout_count = render.layout_count.wrapping_add(1);
        render.key = Some(key);
        render.dirty_layout = false;
        render.view.laid_out.extend(spliced.unwrap_or_else(|| vec![doc]));
        render.has_rendered_once |= !render.styles.elements.is_empty();
    }

    fn rebuild_frame_engine(&mut self, render: &mut FrameRenderState, iframe: NodeId, load_id: u64, base: &Url) {
        render.sheets = Sheets::default();
        let specs = std::mem::take(&mut render.sheet_specs);
        render.sheet_cors = specs.iter().enumerate().map(|(slot, spec)| (slot, spec.cors)).collect();
        let max_depth = self.config.max_import_depth;
        let mut load = SheetLoad {
            render: &mut *render, actions: &mut self.actions, iframe_id: u64::from(iframe.0.get()), load_id, max_depth,
        };
        let mut loaded = Vec::with_capacity(specs.len());
        for (slot, spec) in specs.iter().enumerate() {
            let sheet = match &spec.source {
                FrameSheetSource::Inline(css) => Some(load.load(slot, 0, css, base, &mut Vec::new())),
                FrameSheetSource::Link(href) => Url::parse(href).ok().and_then(|url| load.link(slot, 0, url, &mut Vec::new())),
            };
            loaded.push(sheet);
        }
        for (spec, sheet) in specs.iter().zip(loaded) {
            let media = spec.media.as_deref().map(|m| parse_media_query_list(&tokenize(m)));
            let slot = render.sheets.add(None, media, base.clone(), None);
            render.sheets.slots[slot].sheet = sheet.map(Arc::new);
        }
        render.sheet_specs = specs;
        let mut next_engine = render.sheets.engine(&render.hints);
        // A shadow tree's sheets are read with its engine.
        render.view.reset_traits();
        let doc = self.frames.by_iframe[&iframe].doc;
        let adopted = self.shadow.shadow_adopted.get(&doc).into_iter().flatten();
        for (i, sheet) in adopted.filter_map(|&(_, id)| self.shadow.active_sheet(id)).enumerate() {
            render.view.traits.scan(&sheet.raw_css);
            next_engine.add_author_stylesheet_with_source(sheet.parsed.clone(), RuleOriginKind::AdoptedStylesheet(i + 1));
        }
        next_engine.adopt_inline_cache(&render.style_engine);
        render.style_engine = next_engine;
        render.sheets_version = render.sheets_version.wrapping_add(1);
        for spec in &render.sheet_specs {
            if let FrameSheetSource::Inline(css) = &spec.source { render.view.traits.scan(css); }
        }
        for (css, _) in render.sheet_cache.values() { render.view.traits.scan(css); }
        render.view.paint_cache.invalidate_hover_filter();
    }

    /// Asks for the background and mask images a frame's styles name (already absolute).
    pub(crate) fn register_frame_backgrounds(&mut self, doc: NodeId, base: &Url, styles: &Styles) {
        self.request_frame_pictures(doc, base, styles.elements.values().chain(styles.before.values())
            .chain(styles.after.values()).chain(styles.marker.values()));
    }

    /// [`Self::register_frame_backgrounds`] for the styles of `nodes` alone.
    pub(crate) fn register_frame_backgrounds_of(&mut self, doc: NodeId, base: &Url, styles: &Styles, nodes: &[NodeId]) {
        self.request_frame_pictures(doc, base, nodes.iter()
            .flat_map(|n| [&styles.elements, &styles.before, &styles.after, &styles.marker].into_iter().filter_map(move |map| map.get(n))));
    }

    fn request_frame_pictures<'s>(&mut self, doc: NodeId, base: &Url, styles: impl Iterator<Item = &'s ComputedStyle>) {
        let styles: Vec<&ComputedStyle> = styles.collect();
        let all = styles.iter().copied()
            .flat_map(|s| std::iter::once(s).chain(s.box_style.first_letter.as_deref())
                .chain(s.box_style.ext.as_deref().and_then(|e| e.first_line.as_deref())));
        for style in all {
            let bs = &style.box_style;
            let mut extra: Vec<String> = crate::tree_build::build_images::content_image(bs).map(|s| s.url).into_iter().collect();
            extra.extend(crate::tree_build::build_images::background_fallbacks(bs).into_iter().flatten().flatten().flat_map(|f| f.urls));
            extra.extend(crate::tree_build::build_images::remote_document_urls(bs));
            let urls = bs.paint.background_images.iter().chain(bs.fx.mask.iter().flat_map(|mask| &mask.images))
                .filter_map(|image| if let BackgroundImage::Url(raw) = image { Some(raw) } else { None });
            for raw in urls.chain(extra.iter()) {
                if raw.trim().is_empty() || self.page.pictures.background_urls.contains_key(raw) { continue; }
                let (text, spec) = crate::page::css_urls::untag(raw);
                if text.is_empty() || text.starts_with('#') { continue; }
                let Ok(url) = Url::parse_with_base(&text, base) else { continue };
                let index = self.request_css_image_in(doc, url, spec.as_ref());
                self.page.pictures.background_urls.insert(raw.clone(), index);
            }
        }
        self.page.pictures.wants_unoriented |= styles.iter().any(|s| s.inherited.image_orientation() == makepad_web_css::ImageOrientation::None);
        self.upload_unoriented_pictures();
    }

    /// Takes the tree of `iframe` and those above it out of their holders, outermost first, so
    /// each is its frame's alone. Gives the frames from `iframe` up, and whether each was held.
    pub(crate) fn detach_frame_path(&mut self, iframe: NodeId) -> Option<Vec<(NodeId, bool)>> {
        let mut path = vec![(iframe, false)];
        while let Some(parent) = self.parent_frame_of(path.last()?.0) {
            if path.len() > crate::frames::MAX_IFRAME_DEPTH { return None; }
            path.push((parent, false));
        }
        for k in (0..path.len()).rev() {
            let id = layout_id(path[k].0);
            path[k].1 = match path.get(k + 1) {
                None => self.paint_tree.subframes.remove(&id).is_some(),
                Some((holder, _)) => self.frames.by_iframe.get_mut(holder).is_some_and(|h|
                    h.render.paint_tree.subframes.contains_key(&id)
                        && Arc::make_mut(&mut h.render.paint_tree).subframes.remove(&id).is_some()),
            };
        }
        Some(path)
    }

    pub(crate) fn reattach_frame_path(&mut self, path: &[(NodeId, bool)]) {
        for (k, &(iframe, _)) in path.iter().enumerate().filter(|(_, (_, held))| *held) {
            let id = layout_id(iframe);
            let Some(tree) = self.frames.by_iframe.get(&iframe).filter(|f| f.remote.is_none()).map(|f| f.render.paint_tree.clone()) else { continue };
            match path.get(k + 1) {
                None => { self.paint_tree.subframes.insert(id, tree); }
                Some((holder, _)) => if let Some(h) = self.frames.by_iframe.get_mut(holder) {
                    Arc::make_mut(&mut h.render.paint_tree).subframes.insert(id, tree);
                },
            }
        }
    }

    /// Runs `f` on the laid-out tree of `iframe` with every tree above it detached first,
    /// so no shared `Arc` is cloned, then hangs the path back in place.
    pub(crate) fn with_frame_tree_mut<R>(&mut self, iframe: NodeId, f: impl FnOnce(&mut PaintableTree) -> R) -> Option<R> {
        let path = self.detach_frame_path(iframe)?;
        let result = self.frames.by_iframe.get_mut(&iframe).map(|frame| {
            let tree = Arc::make_mut(&mut frame.render.paint_tree);
            let r = f(tree);
            frame.render.scroll = tree.viewport_scroll;
            r
        });
        self.reattach_frame_path(&path);
        self.paint_cache.invalidate_paint();
        self.paint_cache.moved_geometry();
        self.dirty.paint = true;
        result
    }
}

#[cfg(test)]
#[test]
fn frame_tree_origin_tracks_sandbox_and_parent_origin() {
    use crate::{PageSession, RuntimeConfig};
    use makepad_web_types::{FixedTextMeasurer, PageCommand};
    let size = Size::new(160., 120.);
    let mut p = PageSession::new(size, RuntimeConfig { enable_js: false, ..Default::default() });
    p.handle_command(PageCommand::LoadHtml { base_url: "https://a.test/".into(),
        html: "<iframe id=f srcdoc='<p>frame</p>'></iframe>".into() }, &mut FixedTextMeasurer);
    let h = &mut p.host;
    let f = h.page.dom.get_element_by_id(h.page.doc, "f").unwrap();
    let tree = |h: &WebHost| h.frames.by_iframe[&f].render.paint_tree.clone();
    h.render_frame(f, size, &mut FixedTextMeasurer);
    let original = tree(h);
    assert!(!original.cross_origin_to_parent);
    h.render_frame(f, size, &mut FixedTextMeasurer);
    assert!(Arc::ptr_eq(&original, &tree(h)), "equal inputs reuse the frame tree");
    h.page.dom.set_attr(f, "sandbox", "allow-scripts");
    h.render_frame(f, size, &mut FixedTextMeasurer);
    assert!(tree(h).cross_origin_to_parent);
    h.page.dom.set_attr(f, "sandbox", "allow-scripts ALLOW-SAME-ORIGIN");
    h.render_frame(f, size, &mut FixedTextMeasurer);
    assert!(!tree(h).cross_origin_to_parent);
    let url = Url::parse("https://b.test/frame").unwrap();
    h.frames.by_iframe.get_mut(&f).unwrap().url = url.clone();
    h.render_frame(f, size, &mut FixedTextMeasurer);
    assert!(tree(h).cross_origin_to_parent, "origin changes invalidate an otherwise equal key");
    h.page.origin = url.origin();
    h.page.url = url;
    h.render_frame(f, size, &mut FixedTextMeasurer);
    assert!(!tree(h).cross_origin_to_parent, "a changed embedding origin invalidates the key");
}

#[cfg(test)]
#[test]
fn iframe_css_keyframes_transitions_and_web_animations_update_paint_tree_and_display_list() {
    use crate::{PageSession, RuntimeConfig, RuntimeEvent};
    use makepad_web_types::{DisplayItem, FixedTextMeasurer, PageCommand, PageEvent};
    use std::time::Duration;

    fn eval(p: &mut PageSession, source: &str) -> String {
        let evs = p.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        let (ok, val) = evs.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some((ok, value)),
            _ => None,
        }).expect("EvalResult");
        assert!(ok, "JS failed: {source} -> {val}");
        val
    }

    fn box_width_in_frame(p: &PageSession, iframe_id: &str, elem_id: &str) -> f32 {
        let iframe = p.host.page.dom.get_element_by_id(p.host.page.doc, iframe_id).expect("iframe");
        let f = &p.host.frames.by_iframe[&iframe];
        let el = p.host.page.dom.get_element_by_id(f.doc, elem_id).expect("elem in frame");
        f.render.paint_tree.find(layout_id(el)).expect("laid out box in frame").border_box.width
    }

    fn max_fill_rect_width(p: &PageSession, r: u8, g: u8, b: u8) -> f32 {
        let dl = p.display_list().expect("display list");
        dl.items.iter().filter_map(|it| match it {
            DisplayItem::FillRect { rect, color, .. } if color.r == r && color.g == g && color.b == b => Some(rect.width),
            _ => None,
        }).fold(0.0_f32, f32::max)
    }

    // 1. CSS @keyframes inside an <iframe> advances across frames, invalidates Arc<PaintableTree>,
    //    updates rendered DisplayList, fires animationend, and returns to O(1) cache hit when done.
    let mut p = PageSession::new(Size::new(320., 240.), RuntimeConfig::default());
    p.handle_command(PageCommand::LoadHtml {
        base_url: "https://anim.test/".into(),
        html: r#"<!doctype html><body><iframe id="f" width="200" height="100" srcdoc="<!doctype html><style>
            @keyframes grow { from { width: 20px; opacity: 0.2; } to { width: 120px; opacity: 1; } }
            #b { width: 20px; height: 24px; background: rgb(255, 0, 0); animation: grow 10000ms linear forwards; }
        </style><div id=b></div><script>
            window.__ended = 0;
            document.getElementById('b').addEventListener('animationend', () => { window.__ended++; });
        </script>"></iframe></body>"#.into(),
    }, &mut FixedTextMeasurer);
    let iframe = p.host.page.dom.get_element_by_id(p.host.page.doc, "f").unwrap();
    assert!(p.has_active_animations(), "iframe @keyframes must report active animations");
    assert!(p.has_pending_raf(), "iframe @keyframes must report pending rAF");
    let tree0 = p.host.frames.by_iframe[&iframe].render.paint_tree.clone();
    let w0 = box_width_in_frame(&p, "f", "b");
    let dl_w0 = max_fill_rect_width(&p, 255, 0, 0);
    assert!(w0 >= 19.0 && w0 < 40.0, "initial keyframe width near 20px, got {w0}");
    assert!((dl_w0 - w0).abs() < 1.5, "initial painted rect matches box width: {dl_w0} vs {w0}");

    p.advance_time(Duration::from_millis(5000), true, &mut FixedTextMeasurer);
    let tree500 = p.host.frames.by_iframe[&iframe].render.paint_tree.clone();
    assert!(!Arc::ptr_eq(&tree0, &tree500), "animated iframe must invalidate cached Arc<PaintableTree>");
    let w500 = box_width_in_frame(&p, "f", "b");
    let dl_w500 = max_fill_rect_width(&p, 255, 0, 0);
    assert!(w500 > w0 + 35.0 && w500 < 105.0, "mid-keyframe width advanced smoothly: w0={w0} w500={w500}");
    assert!((dl_w500 - w500).abs() < 1.5, "mid-keyframe painted rect matches animated width: {dl_w500} vs {w500}");
    let cs500 = eval(&mut p, "const d = f.contentDocument; getComputedStyle(d.getElementById('b')).width + '|' + getComputedStyle(d.getElementById('b')).opacity");
    let (cs_w, cs_op) = cs500.split_once('|').expect("width|opacity");
    let cs_w_px: f32 = cs_w.trim_end_matches("px").parse().expect("px");
    let cs_op_val: f32 = cs_op.parse().expect("opacity");
    assert!((cs_w_px - w500).abs() < 5.0 && cs_op_val > 0.5 && cs_op_val < 0.95, "iframe getComputedStyle reflects live @keyframes: {cs500}");

    p.advance_time(Duration::from_millis(6000), true, &mut FixedTextMeasurer);
    let w1000 = box_width_in_frame(&p, "f", "b");
    assert!((w1000 - 120.0).abs() < 1.5, "final keyframe width 120px, got {w1000}");
    assert_eq!(eval(&mut p, "String(f.contentWindow.__ended)"), "1", "animationend fired inside iframe");
    assert!(!p.has_active_animations(), "finished iframe @keyframes clears active animations");
    let tree1000 = p.host.frames.by_iframe[&iframe].render.paint_tree.clone();
    p.advance_time(Duration::from_millis(100), true, &mut FixedTextMeasurer);
    let tree1100 = p.host.frames.by_iframe[&iframe].render.paint_tree.clone();
    assert!(Arc::ptr_eq(&tree1000, &tree1100), "finished iframe returns to O(1) Arc<PaintableTree> cache hit");

    // 2. CSS transition inside an <iframe> interpolates across frames and fires transitionend.
    let mut pt = PageSession::new(Size::new(320., 240.), RuntimeConfig::default());
    pt.handle_command(PageCommand::LoadHtml {
        base_url: "https://trans.test/".into(),
        html: r#"<!doctype html><body><iframe id="f" width="200" height="100" srcdoc="<!doctype html><style>
            #b { width: 20px; height: 24px; background: rgb(0, 0, 255); transition: width 10000ms linear; }
        </style><div id=b></div>"></iframe></body>"#.into(),
    }, &mut FixedTextMeasurer);
    let tf = pt.host.page.dom.get_element_by_id(pt.host.page.doc, "f").unwrap();
    let t_static0 = pt.host.frames.by_iframe[&tf].render.paint_tree.clone();
    assert!(!pt.has_active_animations());
    pt.advance_time(Duration::from_millis(50), true, &mut FixedTextMeasurer);
    assert!(Arc::ptr_eq(&t_static0, &pt.host.frames.by_iframe[&tf].render.paint_tree), "static iframe reuses tree");

    eval(&mut pt, r#"
        const d = f.contentDocument, b = d.getElementById('b');
        window.__trEnd = '';
        b.addEventListener('transitionend', e => { window.__trEnd = e.propertyName; });
        b.style.width = '120px';
        String(d.getAnimations().length)
    "#);
    assert!(pt.has_active_animations(), "iframe CSS transition must report active");
    let tw0 = box_width_in_frame(&pt, "f", "b");
    pt.advance_time(Duration::from_millis(5000), true, &mut FixedTextMeasurer);
    let tw500 = box_width_in_frame(&pt, "f", "b");
    let dl_tw500 = max_fill_rect_width(&pt, 0, 0, 255);
    assert!(tw500 > tw0 + 35.0 && tw500 < 105.0, "mid-transition width advanced smoothly: tw0={tw0} tw500={tw500}");
    assert!((dl_tw500 - tw500).abs() < 1.5, "mid-transition painted rect matches box width: {dl_tw500} vs {tw500}");
    pt.advance_time(Duration::from_millis(6000), true, &mut FixedTextMeasurer);
    let tw1000 = box_width_in_frame(&pt, "f", "b");
    assert!((tw1000 - 120.0).abs() < 1.5, "final transition width 120px, got {tw1000}");
    assert_eq!(eval(&mut pt, "window.__trEnd"), "width", "transitionend fired inside iframe");

    // 3. Web Animations element.animate() + document.getAnimations() inside an <iframe>
    //    updates rendered output while a sibling static <iframe> remains an O(1) cache hit!
    let mut pw = PageSession::new(Size::new(400., 300.), RuntimeConfig::default());
    pw.handle_command(PageCommand::LoadHtml {
        base_url: "https://waapi.test/".into(),
        html: r#"<!doctype html><body>
            <iframe id="anim" width="200" height="100" srcdoc="<!doctype html><div id=box style='width:10px;height:24px;background:rgb(0,128,0)'></div>"></iframe>
            <iframe id="stat" width="120" height="100" srcdoc="<!doctype html><div id=s style='width:30px;height:20px'>static</div>"></iframe>
        </body>"#.into(),
    }, &mut FixedTextMeasurer);
    let anim_f = pw.host.page.dom.get_element_by_id(pw.host.page.doc, "anim").unwrap();
    let stat_f = pw.host.page.dom.get_element_by_id(pw.host.page.doc, "stat").unwrap();
    let wa_res = eval(&mut pw, r#"
        const ad = anim.contentDocument;
        const box = ad.getElementById('box');
        window.__wa = box.animate([{ width: '10px', opacity: 0.1 }, { width: '110px', opacity: 0.9 }], { duration: 10000, fill: 'forwards' });
        window.__finEvt = false;
        window.__finProm = false;
        window.__wa.addEventListener('finish', () => { window.__finEvt = true; });
        window.__wa.finished.then(() => { window.__finProm = true; });
        [document.getAnimations().length, ad.getAnimations().length, box.getAnimations().length].join('|')
    "#);
    assert_eq!(wa_res, "0|1|1", "iframe WAAPI animation belongs to iframe document, not root");
    assert!(pw.has_active_animations(), "iframe element.animate() must report active");
    assert!(pw.has_pending_raf(), "iframe element.animate() must report pending rAF");

    let anim_tree0 = pw.host.frames.by_iframe[&anim_f].render.paint_tree.clone();
    let stat_tree0 = pw.host.frames.by_iframe[&stat_f].render.paint_tree.clone();
    let bw0 = box_width_in_frame(&pw, "anim", "box");

    pw.advance_time(Duration::from_millis(5000), true, &mut FixedTextMeasurer);
    let anim_tree500 = pw.host.frames.by_iframe[&anim_f].render.paint_tree.clone();
    let stat_tree500 = pw.host.frames.by_iframe[&stat_f].render.paint_tree.clone();
    assert!(!Arc::ptr_eq(&anim_tree0, &anim_tree500), "animated iframe tree must invalidate");
    assert!(Arc::ptr_eq(&stat_tree0, &stat_tree500), "static sibling iframe stays an O(1) Arc<PaintableTree> cache hit");
    let bw500 = box_width_in_frame(&pw, "anim", "box");
    let dl_bw500 = max_fill_rect_width(&pw, 0, 128, 0);
    assert!(bw500 > bw0 + 35.0 && bw500 < 95.0, "mid-WAAPI width advanced smoothly: bw0={bw0} bw500={bw500}");
    assert!((dl_bw500 - bw500).abs() < 1.5, "mid-WAAPI painted rect matches box width: {dl_bw500} vs {bw500}");
    let cs_wa: f32 = eval(&mut pw, "getComputedStyle(anim.contentDocument.getElementById('box')).width")
        .trim_end_matches("px").parse().expect("px");
    assert!((cs_wa - bw500).abs() < 5.0, "iframe getComputedStyle reflects live WAAPI: {cs_wa} vs {bw500}");

    pw.advance_time(Duration::from_millis(6000), true, &mut FixedTextMeasurer);
    let bw1000 = box_width_in_frame(&pw, "anim", "box");
    assert!((bw1000 - 110.0).abs() < 1.5, "final WAAPI width 110px, got {bw1000}");
    assert_eq!(eval(&mut pw, "[window.__wa.playState, window.__finEvt, window.__finProm].join('|')"), "finished|true|true");
    assert!(!pw.has_active_animations(), "finished WAAPI animation clears active flag");

    // 4. Paint-only animations (background-color, opacity, transform) inside an <iframe>
    //    patch the child's PaintableTree in place with ZERO iframe relayouts and ZERO parent relayouts!
    let mut pp = PageSession::new(Size::new(320., 240.), RuntimeConfig::default());
    pp.handle_command(PageCommand::LoadHtml {
        base_url: "https://paint-only.test/".into(),
        html: r#"<!doctype html><body><iframe id="f" width="200" height="100" srcdoc="<!doctype html><style>
            @keyframes tint {
                from { background-color: rgb(255, 0, 0); opacity: 0.4; transform: translateX(0px); }
                to { background-color: rgb(0, 0, 255); opacity: 0.9; transform: translateX(20px); }
            }
            #box { width: 40px; height: 24px; background-color: rgb(255, 0, 0); opacity: 0.4; transform: translateX(0px); animation: tint 10000ms linear forwards; }
        </style><div id=box></div>"></iframe></body>"#.into(),
    }, &mut FixedTextMeasurer);
    let pf = pp.host.page.dom.get_element_by_id(pp.host.page.doc, "f").unwrap();
    let parent_layouts_0 = pp.host.paint_cache.layout_gen;
    let frame_layouts_0 = pp.host.frames.by_iframe[&pf].render.layout_count;
    let dl_has_mixed_color = |p: &PageSession| {
        p.display_list().expect("dl").items.iter().any(|it| match it {
            DisplayItem::FillRect { color, .. } => color.r > 40 && color.r < 220 && color.b > 40 && color.b < 220,
            _ => false,
        })
    };
    assert!(!dl_has_mixed_color(&pp), "initial color is near red, not mid-blend");

    pp.advance_time(Duration::from_millis(5000), true, &mut FixedTextMeasurer);
    assert_eq!(pp.host.paint_cache.layout_gen, parent_layouts_0, "paint-only iframe @keyframes must not relayout parent");
    assert_eq!(pp.host.frames.by_iframe[&pf].render.layout_count, frame_layouts_0, "paint-only iframe @keyframes must not relayout iframe");
    assert!(dl_has_mixed_color(&pp), "patched iframe paint tree updated DisplayList with interpolated color");
    let mid_op: f32 = eval(&mut pp, "getComputedStyle(f.contentDocument.getElementById('box')).opacity").parse().unwrap();
    assert!(mid_op > 0.55 && mid_op < 0.8, "iframe opacity interpolated via paint-only patch: {mid_op}");

    // Finish CSS @keyframes, then run a paint-only WAAPI element.animate() inside the iframe — still 0 relayouts!
    pp.advance_time(Duration::from_millis(6000), true, &mut FixedTextMeasurer);
    assert_eq!(pp.host.paint_cache.layout_gen, parent_layouts_0);
    assert_eq!(pp.host.frames.by_iframe[&pf].render.layout_count, frame_layouts_0);
    eval(&mut pp, "f.contentDocument.getElementById('box').animate([{ backgroundColor: 'rgb(255, 0, 0)' }, { backgroundColor: 'rgb(0, 0, 255)' }], { duration: 10000, fill: 'forwards' }); 0");
    pp.advance_time(Duration::from_millis(5000), true, &mut FixedTextMeasurer);
    assert_eq!(pp.host.paint_cache.layout_gen, parent_layouts_0, "paint-only iframe WAAPI must not relayout parent");
    assert_eq!(pp.host.frames.by_iframe[&pf].render.layout_count, frame_layouts_0, "paint-only iframe WAAPI must not relayout iframe");
    assert!(dl_has_mixed_color(&pp), "the iframe shows the WAAPI tick");
}
