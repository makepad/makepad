#![forbid(unsafe_code)]
//! The style, subresource and layout pipeline of child browsing contexts.
//!
//! Each active `<iframe>` document keeps its own style sheets, computed styles and laid-out
//! [`PaintableTree`]. After the top-level layout, [`WebHost::layout_subframes`] walks the
//! frames shallowest first, lays each one out at its `<iframe>`'s content-box size, then
//! hangs every tree off its parent's `PaintableTree::subframes`, deepest first, so the
//! painter splices it in at the iframe's own paint slot.
//!
//! Cost: a frame whose DOM, sheets, size, focus and pictures are unchanged reuses its
//! `Arc<PaintableTree>` (O(1)); otherwise one style pass and one layout of that frame's
//! document only (O(frame nodes)). Child DOM mutations bump the shared DOM generation, which
//! already restyles the top-level document, so no separate dirty channel is needed.

use crate::fetch_worker::ResourceKind;
use crate::js_host::{HostAction, WebHost};
use crate::session_ext::CorsSetting;
use crate::style_parallel::compute_styles;
use crate::tree_build::{build_input, layout_id, presentational_hints, BuildContext, ImageState, Sheets, Styles};
use makepad_web_css::{parse_media_query_list, parse_stylesheet, tokenizer::tokenize, BackgroundImage, CssRule, MediaRule, StyleEngine, Stylesheet, ViewportCtx};
use makepad_web_dom::{Namespace, NodeId};
use makepad_web_layout::{compute_layout, LayoutNodeId, PaintableTree};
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

/// What a frame's last layout was made from; an equal key reuses the tree.
#[derive(Clone, Copy, PartialEq)]
struct LayoutKey {
    size: (u32, u32),
    generation: u64,
    sheets: u64,
    focus: Option<NodeId>,
    caret: usize,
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
    pub style_engine: StyleEngine,
    pub styles: Styles,
    pub paint_tree: Arc<PaintableTree>,
    pub owners: HashMap<LayoutNodeId, NodeId>,
    /// The DOM generation the sheets and hints were read at.
    pub generation: Option<u64>,
    /// The effective document base URL last used to rebase inline stylesheet URLs.
    last_base: Option<String>,
    pub dirty_style: bool,
    pub dirty_layout: bool,
    /// The frame viewport's scroll, kept across layouts.
    pub scroll: Point,
    dirty_engine: bool,
    sheets_version: u64,
    styled_size: Option<Size>,
    key: Option<LayoutKey>,
}

impl Default for FrameRenderState {
    fn default() -> Self {
        Self {
            sheets: Sheets::default(), sheet_specs: Vec::new(), sheet_cors: HashMap::new(), sheet_cache: HashMap::new(),
            requested_css: HashSet::new(), hints: Stylesheet::default(), style_engine: StyleEngine::new(),
            styles: Styles::default(), paint_tree: Arc::default(), owners: HashMap::new(), generation: None, last_base: None,
            dirty_style: true, dirty_layout: true, scroll: Point::ZERO, dirty_engine: true, sheets_version: 0,
            styled_size: None, key: None,
        }
    }
}

impl FrameRenderState {
    /// A linked sheet of this frame arrived (or failed: `None` keeps it empty).
    pub(crate) fn sheet_arrived(&mut self, requested: &Url, sheet: Option<(String, Url)>) {
        let key = requested.to_string();
        self.sheet_cache.insert(key, sheet.unwrap_or_else(|| (String::new(), requested.clone())));
        self.dirty_engine = true;
    }
}

/// The `<style>` and `<link rel=stylesheet>` of `doc` in tree order, and its `<img>` sources.
fn scan_frame_doc(h: &WebHost, doc: NodeId, base: &Url) -> (Vec<FrameSheetSpec>, Vec<(NodeId, Url, CorsSetting)>) {
    let dom = &h.page.dom;
    let (mut specs, mut images) = (Vec::new(), Vec::new());
    for n in dom.descendants(doc) {
        let Some(e) = dom.element_data(n) else { continue };
        if e.ns != Namespace::Html { continue; }
        let media = e.attr("media").map(str::to_owned).filter(|m| !m.trim().is_empty());
        let cors = CorsSetting::from_attr(e.attr("crossorigin"));
        match e.tag.as_str() {
            "style" => specs.push(FrameSheetSpec { source: FrameSheetSource::Inline(dom.text_content(n)), media, cors: CorsSetting::NoCors }),
            "link" => {
                let rel = e.attr("rel").unwrap_or("");
                let is_sheet = rel.split_ascii_whitespace().any(|r| r.eq_ignore_ascii_case("stylesheet"))
                    && !rel.split_ascii_whitespace().any(|r| r.eq_ignore_ascii_case("alternate"));
                let href = e.attr("href").map(str::trim).filter(|h| !h.is_empty());
                if let (true, Some(url)) = (is_sheet, href.and_then(|h| Url::parse_with_base(h, base).ok())) {
                    specs.push(FrameSheetSpec { source: FrameSheetSource::Link(url.to_string()), media, cors });
                }
            }
            "img" => {
                if let Some(url) = e.attr("src").map(str::trim).filter(|s| !s.is_empty()).and_then(|s| Url::parse_with_base(s, base).ok()) {
                    images.push((n, url, cors));
                }
            }
            _ => {}
        }
    }
    (specs, images)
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
    fn load(&mut self, slot: usize, depth: u8, css: &str, base: &Url, path: &mut HashSet<String>) -> Stylesheet {
        let mut sheet = parse_stylesheet(css);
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

    fn link(&mut self, slot: usize, depth: u8, url: Url, path: &mut HashSet<String>) -> Option<Stylesheet> {
        let key = url.to_string();
        if !path.insert(key.clone()) { return None; }
        let Some((css, final_url)) = self.render.sheet_cache.get(&key).cloned() else {
            if self.render.requested_css.insert(key.clone()) {
                let kind = ResourceKind::FrameStylesheet { iframe_id: self.iframe_id, load_id: self.load_id, slot, depth };
                self.actions.push(HostAction::Resource(kind, url));
            }
            path.remove(&key);
            return None;
        };
        let sheet = self.load(slot, depth, &css, &final_url, path);
        path.remove(&key);
        Some(sheet)
    }
}

impl WebHost {
    /// The `<iframe>` holding `doc`, when `doc` is an active child document.
    fn parent_frame_of(&self, iframe: NodeId) -> Option<NodeId> {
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

    /// The computed styles of the document holding `n` (top-level or a frame's).
    pub(crate) fn holder_styles(&self, n: NodeId) -> Option<&Styles> {
        let doc = self.owner_document(n);
        if doc == self.page.doc { return Some(&self.styles); }
        let parent = self.frames.frame_of_doc(doc)?;
        Some(&self.frames.by_iframe.get(&parent)?.render.styles)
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
            let Some(n) = self.holder_tree(iframe).and_then(|t| t.find(layout_id(iframe))) else { continue };
            let mut size = Size::new(n.content_box.width, n.content_box.height);
            let axis = crate::observers_js::frame_axis(&n.style);
            let Some(f) = self.frames.by_iframe.get_mut(&iframe) else { continue };
            let measure = axis.filter(|_| f.responsive_opted_in).map(|w| (w, if w { size.height } else { size.width }));
            if f.last_non_responsive_size != measure {
                f.last_non_responsive_size = measure;
                f.needs_responsive_measure |= measure.is_some();
            }
            if let Some((width, _)) = measure.filter(|_| f.needs_responsive_measure) {
                if width { size.width = 300.; } else { size.height = 150.; }
            }
            if size.width <= 0. || size.height <= 0. { continue; }
            self.render_frame(iframe, size, measurer);
            laid_out.push((depth, iframe));
        }
        // Deepest first, so a tree is complete before its parent takes it.
        for &(_, iframe) in laid_out.iter().rev() {
            let Some(tree) = self.frames.by_iframe.get(&iframe).map(|f| f.render.paint_tree.clone()) else { continue };
            match self.parent_frame_of(iframe) {
                None => { self.paint_tree.subframes.insert(layout_id(iframe), tree); }
                Some(parent) => if let Some(pf) = self.frames.by_iframe.get_mut(&parent) {
                    Arc::make_mut(&mut pf.render.paint_tree).subframes.insert(layout_id(iframe), tree);
                },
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

    fn render_frame(&mut self, iframe: NodeId, size: Size, measurer: &mut dyn TextMeasurer) {
        let Some(frame) = self.frames.by_iframe.get_mut(&iframe) else { return };
        let mut render = std::mem::take(&mut frame.render);
        let (doc, url, load_id) = (frame.doc, frame.url.clone(), frame.load_id);
        let generation = self.page.dom.generation();
        let base = crate::frames_nav::frame_base(&self.page.dom, doc, &url);
        if render.generation != Some(generation) {
            let (specs, images) = scan_frame_doc(self, doc, &base);
            for (img, src, cors) in images {
                if !self.media.node_image.contains_key(&img) && !crate::lazy_images::defer(self, img) {
                    let index = self.request_image_for(doc, src, cors);
                    self.media.node_image.insert(img, index);
                }
            }
            let base_str = base.to_string();
            if specs != render.sheet_specs || render.last_base.as_deref() != Some(base_str.as_str()) {
                render.sheet_specs = specs;
                render.last_base = Some(base_str);
                render.dirty_engine = true;
            }
            let hints = presentational_hints(&self.page.dom, doc);
            if hints != render.hints {
                render.hints = hints;
                if !render.dirty_engine {
                    render.style_engine.set_presentational_hints(render.hints.clone());
                    render.dirty_style = true;
                }
            }
            render.generation = Some(generation);
            render.dirty_style = true;
        }
        if std::mem::take(&mut render.dirty_engine) {
            self.rebuild_frame_engine(&mut render, iframe, load_id, &base);
            render.dirty_style = true;
        }
        let styled_for = Some(size);
        if render.dirty_style || render.styled_size != styled_for {
            let vp = ViewportCtx { width: size.width, height: size.height, dpi: self.dpi, dark_mode: self.dark_mode };
            render.styles = compute_styles(&self.page.dom, doc, &render.style_engine, &self.shadow, vp, &HashMap::new());
            render.styled_size = styled_for;
            render.dirty_style = false;
            let styles = &mut render.styles;
            for style in styles.elements.values_mut().chain(styles.before.values_mut()).chain(styles.after.values_mut()).chain(styles.marker.values_mut()) {
                crate::page::css_urls::tag_style_absolute(style, &base);
            }
            self.register_frame_backgrounds(doc, &base, styles);
        }
        // `<img>` entries of the frame, which the top-level reconciliation does not list.
        let frame_images: Vec<(NodeId, usize)> = self.page.dom.descendants(doc)
            .filter_map(|n| self.media.node_image.get(&n).map(|&i| (n, i))).collect();
        // Any picture finishing (an `<img>` or a background of the frame) may change its layout.
        let pictures_ready = self.page.pictures.states.iter().filter(|s| !matches!(s, ImageState::Pending)).count();
        let key = LayoutKey {
            size: (size.width.to_bits(), size.height.to_bits()), generation, sheets: render.sheets_version,
            focus: self.input.focus, caret: self.input.caret, pictures_ready,
            cross_origin_to_parent: self.cross_origin_to_parent(iframe, &url),
        };
        if render.key != Some(key) || render.dirty_layout || render.paint_tree.nodes.is_empty() {
            for (n, i) in frame_images { self.page.pictures.images.insert(n, i); }
            let built = build_input(doc, BuildContext {
                dom: &self.page.dom, styles: &render.styles, pictures: &self.page.pictures, shadow: &self.shadow,
                focus: self.input.focus, caret: self.input.caret, measurer: &mut *measurer,
            });
            let mut tree = match &built.root {
                Some(root) => compute_layout(root, size, measurer),
                None => {
                    let mut empty = PaintableTree::default();
                    empty.viewport = size;
                    empty
                }
            };
            let old = &render.paint_tree;
            for n in old.nodes.iter().filter(|n| n.scroll_offset != Point::ZERO) {
                if let Some(id) = n.id { tree.set_scroll_offset(id, n.scroll_offset); }
            }
            render.scroll = tree.set_viewport_scroll(render.scroll);
            tree.cross_origin_to_parent = key.cross_origin_to_parent;
            render.paint_tree = Arc::new(tree);
            render.owners = built.owners;
            render.key = Some(key);
            render.dirty_layout = false;
        } else if !render.paint_tree.subframes.is_empty() {
            Arc::make_mut(&mut render.paint_tree).subframes.clear();
        }
        if let Some(frame) = self.frames.by_iframe.get_mut(&iframe) { frame.render = render; }
    }

    fn rebuild_frame_engine(&mut self, render: &mut FrameRenderState, iframe: NodeId, load_id: u64, base: &Url) {
        render.sheets = Sheets::default();
        let specs = render.sheet_specs.clone();
        render.sheet_cors = specs.iter().enumerate().map(|(slot, spec)| (slot, spec.cors)).collect();
        let max_depth = self.config.max_import_depth;
        let mut load = SheetLoad {
            render: &mut *render, actions: &mut self.actions, iframe_id: u64::from(iframe.0.get()), load_id, max_depth,
        };
        let mut loaded = Vec::with_capacity(specs.len());
        for (slot, spec) in specs.iter().enumerate() {
            let sheet = match &spec.source {
                FrameSheetSource::Inline(css) => Some(load.load(slot, 0, css, base, &mut HashSet::new())),
                FrameSheetSource::Link(href) => Url::parse(href).ok().and_then(|url| load.link(slot, 0, url, &mut HashSet::new())),
            };
            loaded.push(sheet);
        }
        for (spec, sheet) in specs.into_iter().zip(loaded) {
            let media = spec.media.map(|m| parse_media_query_list(&tokenize(&m)));
            let slot = render.sheets.add(None, media, base.clone(), None);
            render.sheets.slots[slot].sheet = sheet;
        }
        render.style_engine = render.sheets.engine(&render.hints);
        render.sheets_version = render.sheets_version.wrapping_add(1);
    }

    /// Asks for the background and mask images a frame's styles name (already absolute).
    fn register_frame_backgrounds(&mut self, doc: NodeId, base: &Url, styles: &Styles) {
        let all = styles.elements.values().chain(styles.before.values()).chain(styles.after.values()).chain(styles.marker.values())
            .flat_map(|s| std::iter::once(s).chain(s.box_style.first_letter.as_deref())
                .chain(s.box_style.ext.as_deref().and_then(|e| e.first_line.as_deref())));
        for style in all {
            let bs = &style.box_style;
            let mut extra: Vec<String> = crate::tree_build::build_images::content_image(bs).map(|s| s.url).into_iter().collect();
            extra.extend(crate::tree_build::build_images::background_fallbacks(bs).into_iter().flatten().flatten().flat_map(|f| f.urls));
            extra.extend(crate::tree_build::build_images::remote_document_urls(bs));
            let urls = bs.background_images.iter().chain(bs.mask.iter().flat_map(|mask| &mask.images))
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
        self.page.pictures.wants_unoriented |= styles.elements.values().chain(styles.before.values()).chain(styles.after.values())
            .any(|s| s.inherited.image_orientation() == makepad_web_css::ImageOrientation::None);
        self.upload_unoriented_pictures();
    }

    /// Runs `f` on the laid-out tree of `iframe` with every tree above it detached first,
    /// so no shared `Arc` is cloned, then hangs the path back in place.
    pub(crate) fn with_frame_tree_mut<R>(&mut self, iframe: NodeId, f: impl FnOnce(&mut PaintableTree) -> R) -> Option<R> {
        let mut path = vec![iframe];
        while let Some(parent) = self.parent_frame_of(*path.last()?) {
            if path.len() > crate::frames::MAX_IFRAME_DEPTH { return None; }
            path.push(parent);
        }
        for k in (0..path.len()).rev() {
            let id = layout_id(path[k]);
            match path.get(k + 1) {
                None => { self.paint_tree.subframes.remove(&id); }
                Some(holder) => if let Some(h) = self.frames.by_iframe.get_mut(holder) {
                    Arc::make_mut(&mut h.render.paint_tree).subframes.remove(&id);
                },
            }
        }
        let result = self.frames.by_iframe.get_mut(&iframe).map(|frame| {
            let tree = Arc::make_mut(&mut frame.render.paint_tree);
            let r = f(tree);
            frame.render.scroll = tree.viewport_scroll;
            r
        });
        for k in 0..path.len() {
            let id = layout_id(path[k]);
            let Some(tree) = self.frames.by_iframe.get(&path[k]).map(|f| f.render.paint_tree.clone()) else { continue };
            match path.get(k + 1) {
                None => { self.paint_tree.subframes.insert(id, tree); }
                Some(holder) => if let Some(h) = self.frames.by_iframe.get_mut(holder) {
                    Arc::make_mut(&mut h.render.paint_tree).subframes.insert(id, tree);
                },
            }
        }
        self.paint_cache.invalidate_paint();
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
