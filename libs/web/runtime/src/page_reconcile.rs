//! Reconciling the page's tables with its DOM after mutations: the `<base>`,
//! `<meta>` and `<title>`, the style sheets, the pictures, the shadow trees
//! and the frames.
//!
//! The DOM records which aspects its mutations touched ([`DomDirtyFlags`]).
//! A class toggle, an inline style edit or a text update touches none that a
//! walk reads, so it costs O(1) here; anything else is brought up to date in
//! one walk over the document (plus one over each connected shadow tree).
#![forbid(unsafe_code)]

use super::Page;
use crate::fetch_worker::ResourceKind;
use crate::js_host::{HostAction, WebHost};
use crate::tree_build::Sheets;
use crate::RuntimeEvent;
use makepad_web_css::{parse_media_query_list, parse_stylesheet, tokenizer::tokenize, CssRule, MediaRule, ScopeRule, SelectorList, Stylesheet};
use makepad_web_dom::{Dom, DomDirtyDelta, DomDirtyFlags, Namespace, NodeId};
use makepad_web_net::{ReferrerPolicy, Url};
use makepad_web_types::PageEvent;
use std::collections::{HashMap, HashSet};

#[derive(Clone)]
pub(super) enum Source { Inline(String), Link(Url) }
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
pub(super) struct SheetSpec { source: Source, media: Option<String>, origin: Option<NodeId> }

/// Child indices from the document element to the owner element's parent.
/// Reconciliation checks these only for sheets that actually have implicit scopes.
fn owner_scope_path(dom: &Dom, owner: NodeId) -> Vec<i32> {
    let mut path = Vec::new();
    let mut node = dom.parent(owner);
    while let Some(el) = node {
        node = dom.parent(el);
        if node.is_none_or(|p| dom.element_data(p).is_none()) { break; }
        let mut index = 1;
        let mut sibling = dom.prev_sibling(el);
        while let Some(prev) = sibling {
            index += i32::from(dom.element_data(prev).is_some());
            sibling = dom.prev_sibling(prev);
        }
        path.push(index);
    }
    path
}

fn owner_scope_selector(path: &[i32]) -> makepad_web_css::SelectorList {
    use makepad_web_css::selector::{Combinator, ComplexSelector, Compound, PseudoClass, SimpleSelector};
    // Compounds in an engine selector run from the subject to its ancestors.
    let mut compounds: Vec<_> = path.iter().map(|&b| Compound {
        simples: vec![SimpleSelector::Pseudo(PseudoClass::NthChild { a: 0, b, of: None })],
        combinator: Combinator::Child,
    }).collect();
    compounds.push(Compound { simples: vec![SimpleSelector::Pseudo(PseudoClass::Root)], combinator: Combinator::Child });
    makepad_web_css::SelectorList { selectors: vec![ComplexSelector {
        compounds, pseudo_element: None, slotted: None, specificity: Default::default(),
    }] }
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

fn rel_has(e: &makepad_web_dom::ElementData, token: &str) -> bool {
    e.attr("rel").is_some_and(|r| r.split_ascii_whitespace().any(|r| r.eq_ignore_ascii_case(token)))
}

/// A style sheet source in document order; a `<link>` keeps its raw `href`
/// until the walk has found the document's `<base>`.
enum PendingSheet { Inline(NodeId, String), Link(NodeId, String) }

/// Everything one walk over the document reads, in document order.
#[derive(Default)]
struct DocScan {
    base_href: Option<String>,
    policy: Option<ReferrerPolicy>,
    refresh_contents: Vec<String>,
    title: Option<String>,
    sheets: Vec<(PendingSheet, Option<String>)>,
    preload_hrefs: Vec<(NodeId, String)>,
    pics: Vec<NodeId>,
    shadow_roots: Vec<NodeId>,
    frames: Vec<NodeId>,
}

/// The single traversal: `<base>`/`<meta>`/`<title>`, `<style>`/`<link>`,
/// picture candidates, shadow roots and frames, plus the inline `style`
/// attributes' CSS traits.
fn scan_document(page: &mut Page, scan_refresh: bool) -> DocScan {
    let dom = &page.dom;
    let mut scan = DocScan::default();
    for node in dom.descendants(page.doc) {
        let Some(e) = dom.element_data(node) else { continue };
        if let Some(sr) = e.shadow_root { scan.shadow_roots.push(sr); }
        if let Some(style) = e.attr("style") { page.traits.scan(style); }
        if crate::svg_embed::is_picture_element(e) { scan.pics.push(node); }
        if e.ns != Namespace::Html { continue; }
        match e.tag.as_str() {
            "base" if scan.base_href.is_none() => scan.base_href = e.attr("href").map(str::to_owned),
            "meta" => {
                let is = |attr: &str, value: &str| e.attr(attr).is_some_and(|a| a.trim().eq_ignore_ascii_case(value));
                if is("name", "referrer") {
                    scan.policy = e.attr("content").and_then(ReferrerPolicy::parse_token).or(scan.policy);
                } else if scan_refresh && is("http-equiv", "refresh") {
                    scan.refresh_contents.extend(e.attr("content").map(str::to_owned));
                }
            }
            "title" if scan.title.is_none() => scan.title = Some(crate::tree_build::collapsed(&dom.text_content(node))),
            "style" => {
                let media = e.attr("media").filter(|m| !m.trim().is_empty()).map(str::to_owned);
                scan.sheets.push((PendingSheet::Inline(node, dom.text_content(node)), media));
            }
            "link" => {
                if e.attr("disabled").is_none() && rel_has(e, "stylesheet") {
                    if let Some(href) = e.attr("href").filter(|h| !h.trim().is_empty()) {
                        let media = e.attr("media").filter(|m| !m.trim().is_empty()).map(str::to_owned);
                        scan.sheets.push((PendingSheet::Link(node, href.to_owned()), media));
                    }
                }
                if rel_has(e, "preload") && e.attr("as").is_some_and(|a| a.trim().eq_ignore_ascii_case("image")) {
                    if let Some(href) = e.attr("href").filter(|h| !h.trim().is_empty()) {
                        scan.preload_hrefs.push((node, href.to_owned()));
                    }
                }
            }
            "iframe" | "frame" => scan.frames.push(node),
            _ => {}
        }
    }
    scan
}

impl WebHost {
    /// Marks the DOM reconciled after a change the caller restyles or patches itself
    /// (a pseudo-state or a form value), draining its dirty flags and elements so they
    /// neither restyle the page nor fill the bounded dirty-element set.
    pub(crate) fn sync_dom_generation(&mut self) {
        let _ = self.page.dom.take_dirty();
        self.page.generation = Some(self.page.dom.generation());
    }

    /// Brings the page's tables up to date with its DOM: O(1) when the
    /// mutations since the last call touched no aspect a walk reads.
    pub(crate) fn reconcile_dom(&mut self) {
        let generation = self.page.dom.generation();
        if self.page.generation != Some(generation) {
            let initial = self.page.generation.replace(generation).is_none();
            // Drained on the first reconciliation too, so the parse's own flags do not
            // send the first change after it down the full path.
            let drained = self.page.dom.take_dirty();
            let delta = if initial { DomDirtyDelta { flags: DomDirtyFlags::ALL, attr_nodes: None } } else { drained };
            let flags = delta.flags;
            if flags.contains(DomDirtyFlags::TABLE_HINT) { self.page.table_hints = None; }
            // Inline `style` text feeds only the viewport trait; once set, nothing to learn.
            let page = &self.page;
            let walk = flags.intersects(DomDirtyFlags::RECONCILE_WALK)
                || (flags.contains(DomDirtyFlags::INLINE_STYLE) && !page.traits.viewport);
            if walk {
                self.reconcile_walk(initial);
            } else if flags.contains(DomDirtyFlags::TREE) && self.scope_paths_moved() {
                self.page.sheets_changed = true;
            }
            // Attribute changes on a few elements of a laid-out page restyle just those.
            let attr_only = !walk && !self.dirty.style && !self.dirty.engine && !self.dirty.layout && self.has_rendered_once
                && !self.paint_tree.nodes.is_empty()
                && (flags.0 & !(DomDirtyFlags::ATTR.0 | DomDirtyFlags::INLINE_STYLE.0)) == 0;
            let queued = match delta.attr_nodes.filter(|n| attr_only && !n.is_empty()) {
                Some(nodes) => crate::relayout_local::queue_attr_nodes(self, nodes),
                None => false,
            };
            if !queued {
                self.dirty.attr_nodes.clear();
                self.dirty.style = true;
            }
        }
        self.check_meta_refresh();
        if std::mem::take(&mut self.page.sheets_changed) {
            self.fonts.css_viewport = None;
            self.page.sheets = Sheets::default();
            self.page.scope_roots.clear();
            let specs = self.page.sheet_specs.clone();
            for spec in specs {
                let media = spec.media.map(|m| parse_media_query_list(&tokenize(&m)));
                let slot = self.page.sheets.add(None, media, self.page.base.clone(), spec.origin);
                if let Some((mut sheet, base)) = self.load_sheet(slot, 0, spec.source, &mut HashSet::new()) {
                    if let Some(owner) = spec.origin {
                        sheet.bind_scope_root(|| {
                            let path = owner_scope_path(&self.page.dom, owner);
                            let selector = owner_scope_selector(&path);
                            self.page.scope_roots.push((owner, path));
                            selector
                        });
                    }
                    self.page.sheets.slots[slot].sheet = Some(sheet);
                    self.page.sheets.slots[slot].base = base;
                }
            }
            self.dirty.engine = true;
        }
    }

    /// Once parsing finishes, scans `<meta http-equiv=refresh>` once without forcing
    /// a full reconcile walk or style invalidation on the first post-load DOM mutation.
    fn check_meta_refresh(&mut self) {
        let page = &mut self.page;
        if page.meta_refresh_checked || page.pending_refresh.is_some() || page.parser.is_some() {
            return;
        }
        let refresh = page.dom.descendants(page.doc).find_map(|node| {
            let e = page.dom.element_data(node)?;
            if e.ns != Namespace::Html || e.tag != "meta" {
                return None;
            }
            let is_refresh = e.attr("http-equiv").is_some_and(|a| a.trim().eq_ignore_ascii_case("refresh"));
            is_refresh.then(|| e.attr("content")).flatten().and_then(|c| refresh_target(c, page))
        });
        page.meta_refresh_checked = true;
        page.pending_refresh = refresh;
    }

    fn scope_paths_moved(&self) -> bool {
        let page = &self.page;
        page.scope_roots.iter().any(|(node, path)| owner_scope_path(&page.dom, *node) != *path)
    }

    fn reconcile_walk(&mut self, initial: bool) {
        let page = &mut self.page;
        page.reconcile_walks += 1;
        let scan_refresh = !page.meta_refresh_checked && page.pending_refresh.is_none();
        let scan = scan_document(page, scan_refresh);
        let base = scan.base_href.as_deref().and_then(|href| Url::parse_with_base(href, &page.url).ok())
            .unwrap_or_else(|| page.url.clone());
        if base.to_string() != page.base.to_string() {
            page.sheets_changed = true;
            page.pictures.background_urls.clear();
        }
        page.base = base;
        let refresh = scan.refresh_contents.iter().find_map(|c| refresh_target(c, page));
        let (mut sheets, mut link_sheets, mut style_nodes) = (Vec::new(), Vec::new(), Vec::new());
        for (pending, media) in scan.sheets {
            let (source, origin) = match pending {
                PendingSheet::Inline(node, css) => {
                    style_nodes.push((node, css.clone()));
                    (Source::Inline(css), node)
                }
                PendingSheet::Link(node, href) => {
                    let Ok(url) = Url::parse_with_base(&href, &page.base) else { continue };
                    link_sheets.push((node, url.clone()));
                    (Source::Link(url), node)
                }
            };
            page.traits.viewport |= media.is_some();
            sheets.push(SheetSpec { source, media, origin: Some(origin) });
        }
        let preload_imgs: Vec<(NodeId, Url)> = scan.preload_hrefs.into_iter()
            .filter_map(|(node, href)| Some((node, Url::parse_with_base(&href, &page.base).ok()?))).collect();
        let (mut images, mut svg_nodes) = (HashMap::new(), Vec::new());
        for node in scan.pics { self.register_picture(node, &mut images, &mut svg_nodes); }
        let mut frames = scan.frames;
        self.reconcile_shadow_trees(scan.shadow_roots, &mut images, &mut svg_nodes, &mut frames);
        for (node, url) in link_sheets { crate::media_js::register_link_stylesheet(self, node, &url); }
        for (node, css) in style_nodes { crate::media_js::register_style_element(self, node, css); }
        for (node, url) in preload_imgs { crate::media_js::register_link_preload_image(self, node, url); }
        let page = &mut self.page;
        if let Some(policy) = scan.policy.filter(|&p| p != page.referrer_policy) {
            page.referrer_policy = policy;
            self.worker.set_referrer_policy(policy);
        }
        if scan_refresh {
            // Before `</head>` is parsed a later `<meta>` may still come.
            page.meta_refresh_checked = refresh.is_some() || page.parser.is_none();
            page.pending_refresh = refresh;
        }
        page.pictures.images = images;
        page.inline_svg_nodes = svg_nodes;
        let title = scan.title.unwrap_or_default();
        if initial || self.title != title {
            self.title = title.clone();
            self.events_out.push(RuntimeEvent::Page(PageEvent::TitleChanged(title)));
        }
        if sheets != page.sheet_specs {
            page.sheet_specs = sheets;
            page.sheets_changed = true;
        } else if page.scope_roots.iter().any(|(node, path)| owner_scope_path(&page.dom, *node) != *path) {
            page.sheets_changed = true;
        }
        for frame in frames {
            if self.frames.discovered.insert(frame) {
                self.actions.push(HostAction::FrameNavigate(frame));
            }
        }
    }

    /// Reads an `<img>`, `<embed>`, `<object>`, `<video poster>`, or outermost inline `<svg>` into the picture tables.
    fn register_picture(&mut self, node: NodeId, images: &mut HashMap<NodeId, usize>, svg_nodes: &mut Vec<NodeId>) {
        let vp = self.media_ctx();
        if self.page.dom.is_element(node, Namespace::Html, "img") { crate::media_js::track_responsive(self, node); }
        let page = &mut self.page;
        let dom = &page.dom;
        let Some(e) = dom.element_data(node) else { return };
        if e.ns == Namespace::Html {
            let (fire_load, is_img) = (!e.is_html("video"), e.is_html("img"));
            let (url, density) = if is_img {
                crate::picture_src::resolve_img_source(dom, node, &page.base, &vp).map_or((None, 1.0), |(u, d)| (Some(u), d))
            } else { (crate::svg_embed::embed_image_url(e, &page.base), 1.0) };
            page.pictures.set_density(node, density);
            if let Some(url) = url {
                let key = url.to_string();
                let cors = crate::session_ext::CorsSetting::from_attr(self.page.dom.get_attr(node, "crossorigin"));
                let idx = self.request_image_for(self.page.doc, url, cors);
                images.insert(node, idx);
                if fire_load {
                    crate::media_js::register_img_waiter(self, node, idx, &key);
                }
            } else if is_img {
                self.media.node_image.remove(&node);
                self.media.notified.remove(&node);
            }
        } else if !dom.ancestors(node).any(|p| dom.element_data(p).is_some_and(|p| p.ns == Namespace::Svg)) {
            svg_nodes.push(node);
        }
    }

    /// Walks every connected shadow tree, starting from `roots` (the document's
    /// shadow roots in tree order, taken last first): records each root's
    /// `<style>` texts (an empty list too), scans their CSS for traits, reads
    /// the pictures inside and collects the frames. Marks the shadow engines
    /// stale when a source changed.
    fn reconcile_shadow_trees(&mut self, mut roots: Vec<NodeId>, images: &mut HashMap<NodeId, usize>,
        svg_nodes: &mut Vec<NodeId>, frames: &mut Vec<NodeId>) {
        let page = &mut self.page;
        let dom = &page.dom;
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
                } else if crate::svg_embed::is_picture_element(e) { pics.push(node); }
                if e.is_html("iframe") || e.is_html("frame") { frames.push(node); }
            }
            sources.insert(sr, texts);
        }
        if sources != self.shadow.shadow_style_sources {
            self.shadow.shadow_style_sources = sources;
            self.shadow.engines_dirty = true;
        }
        for node in pics { self.register_picture(node, images, svg_nodes); }
    }

    fn load_sheet(&mut self, slot: usize, depth: u8, source: Source, path: &mut HashSet<String>) -> Option<(Stylesheet, Url)> {
        let mut path_entry = None;
        let (css, base) = match source {
            Source::Inline(css) => (css, self.page.base.clone()),
            Source::Link(url) => {
                let key = url.to_string();
                if !path.insert(key.clone()) { return None; }
                let Some(cached) = self.page.sheet_cache.get(&key) else {
                    if self.page.requested_css.insert(key.clone()) {
                        self.actions.push(HostAction::Resource(ResourceKind::Stylesheet { slot, depth }, url));
                    }
                    path.remove(&key);
                    return None;
                };
                path_entry = Some(key);
                cached.clone()
            }
        };
        self.page.traits.scan(&css);
        let mut sheet = parse_stylesheet(&css);
        if path_entry.is_some() {
            sheet.rebase_urls(&mut |raw| (!raw.trim().is_empty()).then(|| Url::parse_with_base(raw, &base).ok()).flatten().map(|u| u.to_string()));
        }
        // Expand each import at its source position, before wrapping the entire
        // imported subtree. Nested anonymous layers then share one parent and
        // a layer statement preceding an import keeps its original precedence.
        if sheet.imports().next().is_some() {
            let mut rules = Vec::new();
            for rule in sheet.rules {
                let CssRule::Import(import) = rule else { rules.push(rule); continue };
                let loaded = if depth < self.config.max_import_depth && !import.url.trim().is_empty() {
                    Url::parse_with_base(&import.url, &base).ok()
                        .and_then(|url| self.load_sheet(slot, depth + 1, Source::Link(url), path))
                } else { None };
                let mut child = loaded.map(|(sheet, _)| sheet).unwrap_or_default();
                if let Some((start, end)) = import.scope { scope_import(&mut child, start, end); }
                let child = child.into_import_layer(import.layer.as_deref());
                if import.media.queries.is_empty() {
                    rules.extend(child.rules);
                } else {
                    self.page.traits.viewport = true;
                    rules.push(CssRule::Media(MediaRule { query: import.media, rules: child.rules }));
                }
            }
            sheet.rules = rules;
        }
        if let Some(key) = path_entry { path.remove(&key); }
        Some((sheet, base))
    }
}

/// `@import url(...) scope(<start>) to (<end>)` (Cascade 6 §2.5): the imported style rules
/// apply inside that scope; an empty `scope()` (no start) binds, like an implicit `@scope`, to
/// the owner node's parent through `bind_scope_root`. Global rules (fonts, keyframes, layer
/// order, `@property`) stay outside the scope.
fn scope_import(sheet: &mut Stylesheet, start: Option<SelectorList>, end: Option<SelectorList>) {
    let (mut global, rules): (Vec<CssRule>, Vec<CssRule>) = std::mem::take(&mut sheet.rules).into_iter().partition(|r|
        matches!(r, CssRule::FontFace(_) | CssRule::Keyframes(_) | CssRule::LayerStatement(_) | CssRule::Property(_)));
    global.push(CssRule::Scope(ScopeRule { start, end, rules }));
    sheet.rules = global;
}

#[cfg(test)]
mod tests {
    use crate::js_host::HostAction;
    use crate::{PageSession, RuntimeConfig, RuntimeEvent};
    use makepad_web_net::{MockTransport, ReferrerPolicy};
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

    fn eval(page: &mut PageSession, source: &str) -> String {
        let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { value, .. }) => Some(value),
            _ => None,
        }).unwrap_or_default()
    }

    #[test]
    fn single_pass_reconcile_matches_legacy_base_meta_sheet_iframe_order() {
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), MockTransport::default());
        // The `<link>` comes before the `<base>` it resolves against; two refresh metas, the first invalid.
        page.handle_command(PageCommand::LoadHtml { base_url: "https://a.test/dir/page.html".into(), html: r#"<!doctype html>
            <link rel=stylesheet href="one.css" media="print"><style>p{color:red}</style>
            <base href="https://b.test/root/"><base href="https://c.test/">
            <meta name=referrer content=no-referrer><title> First  title </title><title>Second</title>
            <link rel=preload as=image href="pre.png"><style>q{}</style>
            <img id=i1 src="a.png"><iframe id=f1 srcdoc="x"></iframe>
            <div id=host></div><svg id=s1><svg id=s2></svg></svg><img id=i2 src="b.png"><iframe id=f2 srcdoc="y"></iframe>"#.into() },
            &mut FixedTextMeasurer);
        eval(&mut page, "const sr = host.attachShadow({mode:'open'}); sr.innerHTML = '<style>b{}</style><iframe srcdoc=z></iframe><img src=c.png>'; 1");
        let h = &mut page.host;
        let walks = h.page.reconcile_walks;
        h.frames.discovered.clear();
        h.actions.clear();
        h.page.generation = None;
        h.reconcile_dom();
        let p = &h.page;
        assert_eq!(p.base.to_string(), "https://b.test/root/", "the first <base href> wins");
        assert_eq!(p.referrer_policy, ReferrerPolicy::NoReferrer);
        assert_eq!(h.title, "First title");
        let sources: Vec<String> = p.sheet_specs.iter().map(|s| match &s.source {
            super::Source::Inline(css) => css.clone(),
            super::Source::Link(url) => url.to_string(),
        }).collect();
        assert_eq!(sources, ["https://b.test/root/one.css", "p{color:red}", "q{}"], "document order, links on the final base");
        assert_eq!(p.sheet_specs[0].media.as_deref(), Some("print"));
        let id = |name: &str| p.dom.get_element_by_id(p.doc, name).unwrap();
        let frames: Vec<_> = h.actions.iter().filter_map(|a| match a { HostAction::FrameNavigate(n) => Some(*n), _ => None }).collect();
        let shadow_frame = frames.last().copied().unwrap();
        assert_eq!(frames, [id("f1"), id("f2"), shadow_frame], "document frames in order, then shadow-tree frames");
        assert!(p.dom.shadow_root(id("host")).is_some_and(|sr| p.dom.contains(sr, shadow_frame)));
        let mut pictures: Vec<_> = p.pictures.images.keys().copied().collect();
        pictures.sort();
        assert_eq!(pictures.len(), 3, "two document <img>s and one in the shadow tree");
        assert_eq!(p.inline_svg_nodes, [id("s1")], "only the outermost <svg>");
        assert_eq!(h.shadow.shadow_style_sources.values().next().map(Vec::len), Some(1));
        assert_eq!(p.reconcile_walks, walks + 1, "one forced walk");
        // A class toggle and a text update skip the walk; a new <style> takes one.
        let walks = page.host.page.reconcile_walks;
        eval(&mut page, "i1.className = 'hot'; host.textContent = 'n'; 1");
        assert_eq!(page.host.page.reconcile_walks, walks, "class and text mutations need no walk");
        assert_eq!(eval(&mut page, "const s = document.createElement('style'); s.textContent = '#i2{width:7px}'; \
            document.body.append(s); getComputedStyle(i2).width"), "7px");
        assert_eq!(page.host.page.reconcile_walks, walks + 1, "an inserted <style> walks once");
        assert_eq!(eval(&mut page, "document.title = 'Third'; document.title"), "Third");
        assert_eq!(page.host.title, "Third", "a <title> text change is reconciled");
    }
}
