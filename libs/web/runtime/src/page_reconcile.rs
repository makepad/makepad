#![forbid(unsafe_code)]
//! Reconciling the page's tables with its DOM after mutations: the `<base>`,
//! `<meta>` and `<title>`, the style sheets, the pictures, the shadow trees
//! and the frames.
//!
//! The DOM records which aspects its mutations touched ([`DomDirtyFlags`]).
//! A class toggle, an inline style edit or a text update touches none that a
//! walk reads, so it costs O(1) here; anything else is brought up to date in
//! one walk over the document (plus one over each connected shadow tree).

use super::Page;
use crate::fetch_worker::{ResourceFetchOverride, ResourceKind, ResourceOverrideKey};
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
        compounds, pseudo_element: None, slotted: None, part: None, specificity: Default::default(),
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
    /// The first `<meta http-equiv="content-language" content>`'s language, if it set one.
    content_language: Option<String>,
}

/// Which document categories a reconciliation walk needs to collect and commit.
#[derive(Clone, Copy)]
struct WalkMask {
    meta: bool,
    sheets: bool,
    pics: bool,
    frames: bool,
    shadow_trees: bool,
    inline_traits: bool,
}

/// The single traversal: `<base>`/`<meta>`/`<title>`, `<style>`/`<link>`,
/// picture candidates, shadow roots and frames, plus the inline `style`
/// attributes' CSS traits — each gated by `mask` so a picture-only mutation
/// never clones every `<style>` sheet or re-checks `<meta>`/`<title>`.
fn scan_document(page: &mut Page, scan_refresh: bool, mask: WalkMask) -> DocScan {
    let dom = &page.dom;
    let mut scan = DocScan::default();
    for node in dom.descendants(page.doc) {
        let Some(e) = dom.element_data(node) else { continue };
        if mask.shadow_trees {
            if let Some(sr) = e.shadow_root { scan.shadow_roots.push(sr); }
        }
        if mask.inline_traits {
            if let Some(style) = e.attr("style") { page.traits.scan(style); }
        }
        if mask.pics && crate::svg_embed::is_picture_element(e) { scan.pics.push(node); }
        if e.ns != Namespace::Html { continue; }
        match e.tag.as_str() {
            "base" if mask.meta && scan.base_href.is_none() => scan.base_href = e.attr("href").map(str::to_owned),
            "meta" if mask.meta => {
                let is = |attr: &str, value: &str| e.attr(attr).is_some_and(|a| a.trim().eq_ignore_ascii_case(value));
                if is("name", "referrer") {
                    scan.policy = e.attr("content").and_then(ReferrerPolicy::parse_token).or(scan.policy);
                } else if scan_refresh && is("http-equiv", "refresh") {
                    scan.refresh_contents.extend(e.attr("content").map(str::to_owned));
                } else if scan.content_language.is_none() && is("http-equiv", "content-language") {
                    // HTML §4.2.5.3: an empty or comma-separated pragma sets nothing; a later one may.
                    scan.content_language = e.attr("content").and_then(crate::dom_adapter::single_language);
                }
            }
            "title" if mask.meta && scan.title.is_none() => scan.title = Some(crate::tree_build::collapsed(&dom.text_content(node))),
            "style" if mask.sheets => {
                let media = e.attr("media").filter(|m| !m.trim().is_empty()).map(str::to_owned);
                scan.sheets.push((PendingSheet::Inline(node, dom.text_content(node)), media));
            }
            "link" if mask.sheets || mask.pics => {
                if mask.sheets && e.attr("disabled").is_none() && rel_has(e, "stylesheet") {
                    if let Some(href) = e.attr("href").filter(|h| !h.trim().is_empty()) {
                        let media = e.attr("media").filter(|m| !m.trim().is_empty()).map(str::to_owned);
                        scan.sheets.push((PendingSheet::Link(node, href.to_owned()), media));
                    }
                }
                if mask.pics && rel_has(e, "preload") && e.attr("as").is_some_and(|a| a.trim().eq_ignore_ascii_case("image")) {
                    if let Some(href) = e.attr("href").filter(|h| !h.trim().is_empty()) {
                        scan.preload_hrefs.push((node, href.to_owned()));
                    }
                }
            }
            "iframe" | "frame" if mask.frames => scan.frames.push(node),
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
        // With no restyle queued, no element snapshot waits for one.
        if self.dirty.attr_nodes.is_empty() {
            self.page.dom.clear_element_snapshots();
        }
        self.page.generation = Some(self.page.dom.generation());
    }

    /// Brings the page's tables up to date with its DOM: O(1) when the
    /// mutations since the last call touched no aspect a walk reads.
    pub(crate) fn reconcile_dom(&mut self) {
        let generation = self.page.dom.generation();
        if self.page.generation != Some(generation) {
            let initial = self.page.generation.replace(generation).is_none();
            // With no restyle queued, every element snapshot of an earlier cycle was restyled
            // in full since (its queue dropped): they are stale.
            if self.dirty.attr_nodes.is_empty() {
                self.page.dom.retire_stale_element_snapshots();
            }
            // Drained on the first reconciliation too, so the parse's own flags do not
            // send the first change after it down the full path.
            let (drained, attrs_in_snapshots) = self.page.dom.take_dirty_with_snapshot_cover();
            let delta = if initial {
                DomDirtyDelta { flags: DomDirtyFlags::ALL, attr_nodes: None, attr_layout_input: Vec::new(), tree_parents: None }
            } else {
                drained
            };
            let flags = delta.flags;
            if initial || flags.contains(DomDirtyFlags::PRES_HINT) { self.dirty.hints = true; }
            if flags.contains(DomDirtyFlags::TABLE_HINT) { self.page.table_hints = None; }
            let had_font_units = self.page.traits.font_units;
            let page = &mut self.page;
            let inline = flags.contains(DomDirtyFlags::INLINE_STYLE);
            let tree_inline_unbounded = flags.contains(DomDirtyFlags::TREE) && delta.tree_parents.is_none();
            let walk = flags.intersects(DomDirtyFlags::RECONCILE_WALK)
                || (inline && (!page.traits.viewport || (!page.traits.font_units && (delta.attr_nodes.is_none() || tree_inline_unbounded))));
            if !walk && inline && !page.traits.font_units {
                for &node in delta.attr_nodes.iter().flatten() {
                    if let Some(css) = page.dom.get_attr(node, "style") { page.traits.scan(css); }
                }
                if flags.contains(DomDirtyFlags::TREE) && !page.traits.font_units {
                    if let Some(parents) = delta.tree_parents.as_deref() {
                        'scan_tree: for &p in parents {
                            if page.dom.ancestors(p).any(|a| parents.contains(&a)) {
                                continue;
                            }
                            for n in std::iter::once(p).chain(page.dom.descendants(p)) {
                                if let Some(css) = page.dom.get_attr(n, "style") {
                                    page.traits.scan(css);
                                    if page.traits.font_units { break 'scan_tree; }
                                }
                            }
                        }
                    }
                }
            }
            if walk {
                self.reconcile_walk(initial, flags);
            } else if flags.contains(DomDirtyFlags::TREE) && self.scope_paths_moved() {
                self.page.sheets_changed = true;
            }
            if !had_font_units && self.page.traits.font_units {
                self.sync_font_unit_table();
            }
            // Bounded attribute and/or structural tree/text mutations on a laid-out page
            // without sheet/frame/table-hint changes restyle only their affected subtrees.
            // (`META_HEAD` changes that affect style — `<base>` or `content-language` — already
            // set `page.sheets_changed` or `dirty.style` during `reconcile_walk` above.)
            let local_flags_ok = !self.dirty.style && !self.dirty.engine && !self.page.sheets_changed
                && self.has_rendered_once && !self.paint_tree.nodes.is_empty()
                && !flags.intersects(
                    DomDirtyFlags::STYLE_SHEET
                        | DomDirtyFlags::FRAME_SHADOW
                        | DomDirtyFlags::TABLE_HINT,
                );
            let queued = if local_flags_ok {
                match (delta.attr_nodes, delta.tree_parents) {
                    (Some(attrs), Some(parents)) => {
                        let a_ok = attrs.is_empty()
                            || crate::relayout_local::queue_attr_nodes(self, attrs, &delta.attr_layout_input);
                        let t_ok = parents.is_empty()
                            || crate::relayout_local::queue_tree_parents(self, parents);
                        // When neither list overflowed and both are empty, all edits occurred on
                        // strictly detached nodes and require no document restyle.
                        a_ok && t_ok
                    }
                    // Past its bound the element list is in the snapshots, uncapped.
                    (None, Some(parents)) if attrs_in_snapshots && self.page.dom.element_snapshot_count() > 0 => {
                        crate::relayout_local::queue_snapshot_attr_overflow(self)
                            && (parents.is_empty() || crate::relayout_local::queue_tree_parents(self, parents))
                    }
                    _ => false,
                }
            } else {
                false
            };
            if !queued {
                self.dirty.attr_nodes.clear();
                self.dirty.attr_layout_input.clear();
                self.dirty.tree_parents.clear();
                // The full restyle reads every element as it is now.
                self.page.dom.clear_element_snapshots();
                self.dirty.style = true;
            } else if !self.dirty.attr_nodes.is_empty() {
                // Later cycles keep the queued elements' snapshots until the restyle diffs them.
                self.page.dom.mark_element_snapshot_consumer();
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
                if let Some((mut sheet, base)) = self.load_sheet(slot, 0, spec.source, None, &mut HashSet::new()) {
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
            // A new engine restyles everything: no snapshot is needed.
            self.page.dom.clear_element_snapshots();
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

    fn reconcile_walk(&mut self, initial: bool, flags: DomDirtyFlags) {
        let has_shadows = !self.shadow.shadow_style_sources.is_empty();
        let want_meta = initial || flags.contains(DomDirtyFlags::META_HEAD);
        let want_sheets = initial || flags.intersects(DomDirtyFlags::STYLE_SHEET | DomDirtyFlags::META_HEAD);
        let want_pics = initial || flags.intersects(
            DomDirtyFlags::MEDIA_IMG | DomDirtyFlags::META_HEAD | DomDirtyFlags::FRAME_SHADOW | DomDirtyFlags::STYLE_SHEET
        );
        let want_frames = initial || flags.contains(DomDirtyFlags::FRAME_SHADOW);
        let want_shadow_trees = initial || flags.contains(DomDirtyFlags::FRAME_SHADOW)
            || (has_shadows && (want_sheets || want_pics || flags.contains(DomDirtyFlags::INLINE_STYLE)));
        let want_inline_traits = initial || flags.contains(DomDirtyFlags::INLINE_STYLE);
        let mask = WalkMask {
            meta: want_meta,
            sheets: want_sheets,
            pics: want_pics,
            frames: want_frames,
            shadow_trees: want_shadow_trees,
            inline_traits: want_inline_traits,
        };
        let page = &mut self.page;
        page.reconcile_walks += 1;
        let scan_refresh = want_meta && !page.meta_refresh_checked && page.pending_refresh.is_none();
        let scan = scan_document(page, scan_refresh, mask);
        if want_meta {
            let base = scan.base_href.as_deref().and_then(|href| Url::parse_with_base(href, &page.url).ok())
                .unwrap_or_else(|| page.url.clone());
            if base.to_string() != page.base.to_string() {
                page.sheets_changed = true;
                page.pictures.background_urls.clear();
            }
            page.base = base;
            let meta_language = scan.content_language;
            if meta_language != page.meta_content_language {
                page.meta_content_language = meta_language;
                self.dirty.style = true;
            }
        }
        let page = &mut self.page;
        let refresh = if scan_refresh {
            scan.refresh_contents.iter().find_map(|c| refresh_target(c, page))
        } else {
            None
        };
        let (mut sheets, mut link_sheets, mut style_nodes) = (Vec::new(), Vec::new(), Vec::new());
        if want_sheets {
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
        }
        let preload_imgs: Vec<(NodeId, Url)> = if want_pics {
            scan.preload_hrefs.into_iter()
                .filter_map(|(node, href)| Some((node, Url::parse_with_base(&href, &page.base).ok()?))).collect()
        } else {
            Vec::new()
        };
        let (mut images, mut svg_nodes) = (HashMap::new(), Vec::new());
        if want_pics {
            for node in scan.pics { self.register_picture(node, &mut images, &mut svg_nodes); }
        }
        let mut frames = scan.frames;
        if want_shadow_trees {
            let update_shadow_sheets = initial || want_sheets || flags.contains(DomDirtyFlags::FRAME_SHADOW);
            self.reconcile_shadow_trees(
                scan.shadow_roots,
                update_shadow_sheets,
                want_pics,
                &mut images,
                &mut svg_nodes,
                &mut frames,
            );
        }
        for (node, url) in link_sheets { crate::media_js::register_link_stylesheet(self, node, &url); }
        for (node, css) in style_nodes { crate::media_js::register_style_element(self, node, css); }
        for (node, url) in preload_imgs { crate::media_js::register_link_preload_image(self, node, url); }
        let page = &mut self.page;
        if want_meta {
            if let Some(policy) = scan.policy.filter(|&p| p != page.referrer_policy) {
                page.referrer_policy = policy;
                self.worker.set_referrer_policy(policy);
            }
            if scan_refresh {
                // Before `</head>` is parsed a later `<meta>` may still come.
                page.meta_refresh_checked = refresh.is_some() || page.parser.is_none();
                page.pending_refresh = refresh;
            }
            let title = scan.title.unwrap_or_default();
            if initial || self.title != title {
                self.title = title.clone();
                self.events_out.push(RuntimeEvent::Page(PageEvent::TitleChanged(title)));
            }
        }
        if want_pics {
            page.pictures.images = images;
            page.inline_svg_nodes = svg_nodes;
        }
        if want_sheets {
            if sheets != page.sheet_specs {
                page.sheet_specs = sheets;
                page.sheets_changed = true;
            } else if page.scope_roots.iter().any(|(node, path)| owner_scope_path(&page.dom, *node) != *path) {
                page.sheets_changed = true;
            }
        } else if flags.contains(DomDirtyFlags::TREE) && self.scope_paths_moved() {
            self.page.sheets_changed = true;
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
        if self.page.dom.is_element(node, Namespace::Html, "img") {
            crate::media_js::track_responsive(self, node);
            if crate::lazy_images::defer(self, node) { return; }
        }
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
    fn reconcile_shadow_trees(
        &mut self,
        mut roots: Vec<NodeId>,
        update_sheets: bool,
        want_pics: bool,
        images: &mut HashMap<NodeId, usize>,
        svg_nodes: &mut Vec<NodeId>,
        frames: &mut Vec<NodeId>,
    ) {
        let page = &mut self.page;
        let dom = &page.dom;
        let (mut sources, mut pics) = (HashMap::new(), Vec::new());
        while let Some(sr) = roots.pop() {
            let mut texts = Vec::new();
            for node in dom.descendants(sr) {
                let Some(e) = dom.element_data(node) else { continue };
                roots.extend(e.shadow_root);
                if let Some(style) = e.attr("style") { page.traits.scan(style); }
                if update_sheets && e.is_html("style") {
                    let css = dom.text_content(node);
                    page.traits.scan(&css);
                    texts.push(css);
                } else if want_pics && crate::svg_embed::is_picture_element(e) { pics.push(node); }
                if e.is_html("iframe") || e.is_html("frame") { frames.push(node); }
            }
            if update_sheets {
                sources.insert(sr, texts);
            }
        }
        if update_sheets && sources != self.shadow.shadow_style_sources {
            self.shadow.shadow_style_sources = sources;
            self.shadow.engines_dirty = true;
        }
        if want_pics {
            for node in pics { self.register_picture(node, images, svg_nodes); }
        }
    }

    /// `fetch` is what an `@import`'s request modifiers change about its load (CSS Values 5
    /// §4.5.4); such a load caches under its own key, never sharing another request's response.
    fn load_sheet(&mut self, slot: usize, depth: u8, source: Source, fetch: Option<ResourceFetchOverride>,
        path: &mut HashSet<String>) -> Option<(Stylesheet, Url)> {
        let mut path_entry = None;
        let (css, base) = match source {
            Source::Inline(css) => (css, self.page.base.clone()),
            Source::Link(url) => {
                let key = sheet_key(&url, fetch.as_ref());
                if !path.insert(key.clone()) { return None; }
                let Some(cached) = self.page.sheet_cache.get(&key) else {
                    if self.page.requested_css.insert(key.clone()) {
                        self.request_sheet(SheetLoad { url, key: key.clone(), fetch, slot, depth });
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
            super::css_urls::rebase_sheet_urls(&mut sheet.rules, &base, &mut self.page.sheet_url_referrers);
        }
        // Expand each import at its source position, before wrapping the entire
        // imported subtree. Nested anonymous layers then share one parent and
        // a layer statement preceding an import keeps its original precedence.
        if sheet.imports().next().is_some() {
            let mut rules = Vec::new();
            for rule in sheet.rules {
                let CssRule::Import(import) = rule else { rules.push(rule); continue };
                // An external sheet is the referrer of the loads its URLs start, its plain
                // `@import`s included.
                let fetch = (import.request.is_some() || path_entry.is_some())
                    .then(|| ResourceFetchOverride::from_spec(import.request.as_ref(), path_entry.is_some().then(|| base.clone())));
                let loaded = if depth < self.config.max_import_depth && !import.url.trim().is_empty() {
                    Url::parse_with_base(&import.url, &base).ok()
                        .and_then(|url| self.load_sheet(slot, depth + 1, Source::Link(url), fetch, path))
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

/// One style sheet load: its URL, its cache key and what its request modifiers change.
pub(crate) struct SheetLoad { url: Url, key: String, fetch: Option<ResourceFetchOverride>, slot: usize, depth: u8 }

/// The `sheet_cache` key of a load of `url`: requests whose modifiers change credentials,
/// referrer policy or integrity never share a response (CSS Values 5 §4.5.4).
pub(crate) fn sheet_key(url: &Url, fetch: Option<&ResourceFetchOverride>) -> String {
    match fetch.map(ResourceFetchOverride::cache_key).filter(|k| !k.is_empty()) {
        Some(mods) => format!("{url}\u{0}{mods}"),
        None => url.to_string(),
    }
}

impl WebHost {
    /// Starts `load`, or queues it while another load of its URL is in flight: one fetch
    /// per URL at a time, so the request each completion answers is known.
    fn request_sheet(&mut self, load: SheetLoad) {
        let SheetLoad { url, key, fetch, slot, depth } = load;
        let bare = url.to_string();
        if self.page.sheet_inflight.contains_key(&bare) {
            self.page.sheet_queue.entry(bare).or_default().push_back(SheetLoad { url, key, fetch, slot, depth });
            return;
        }
        if let Some(fetch) = fetch.filter(|f| !f.is_empty()) {
            self.worker.set_override(ResourceOverrideKey::Stylesheet(slot, depth, bare.clone()), fetch);
        }
        self.page.sheet_inflight.insert(bare, key);
        self.actions.push(HostAction::Resource(ResourceKind::Stylesheet { slot, depth }, url));
    }

    /// Ends the in-flight load of `url`, starts the next load queued for that URL and returns
    /// the cache key the finished load was requested under.
    pub(crate) fn finish_sheet_load(&mut self, url: &str) -> String {
        let key = self.page.sheet_inflight.remove(url).unwrap_or_else(|| url.to_string());
        let queue = self.page.sheet_queue.get_mut(url);
        let next = queue.and_then(std::collections::VecDeque::pop_front);
        if self.page.sheet_queue.get(url).is_some_and(|q| q.is_empty()) { self.page.sheet_queue.remove(url); }
        if let Some(next) = next { self.request_sheet(next); }
        key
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
