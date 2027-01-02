#![forbid(unsafe_code)]
//! Reconciling the page's tables with its DOM after mutations: the `<base>`,
//! `<meta>` and `<title>`, the style sheets, the pictures, the shadow trees
//! and the frames.
//!
//! The DOM records which aspects its mutations touched ([`DomDirtyFlags`]).
//! A class toggle or a text update touches none that a walk reads, so it costs
//! O(1) here. Pictures, inline styles and shadow trees cost the ones that
//! changed, which the DOM lists. Anything else is brought up to date in one walk
//! over the document (plus one over each connected shadow tree).

use super::Page;
use crate::fetch_worker::{ResourceFetchOverride, ResourceKind, ResourceOverrideKey};
use crate::js_host::{HostAction, WebHost};
use crate::shadow_js::{ShadowSheet, ShadowSheetSource};
use crate::tree_build::{CssTraits, SheetSlot};
use crate::RuntimeEvent;
use makepad_web_css::{parse_media_query_list, tokenizer::tokenize, CssRule, MediaRule, ScopeRule, SelectorList, Stylesheet};
use makepad_web_dom::{Dom, DomDirtyDelta, DomDirtyFlags, Namespace, NodeId};
use makepad_web_net::{ReferrerPolicy, RequestDestination, Url};
use makepad_web_types::PageEvent;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Clone, PartialEq)]
pub(super) enum Source { Inline(Arc<str>), Link(Url) }

#[derive(Clone, PartialEq)]
pub(super) struct SheetSpec { pub(super) source: Source, media: Option<String>, pub(super) origin: Option<NodeId> }

/// Parsing and URL rebasing depend only on the source. Import expansion and
/// implicit scope roots depend on the load path and the sheet's owner.
pub(super) struct ParsedSheet {
    sheet: Arc<Stylesheet>,
    traits: CssTraits,
    referrers: HashMap<String, Url>,
    /// The custom properties an external sheet gives a URL.
    custom_urls: HashSet<String>,
    imports: bool,
    scopes: bool,
    font_faces: bool,
}

impl ParsedSheet {
    fn new(css: &str, external_base: Option<&Url>) -> Self {
        fn inspect(rules: &[CssRule], scopes: &mut bool, faces: &mut bool) {
            for rule in rules {
                match rule {
                    CssRule::Scope(s) => {
                        *scopes |= s.start.is_none();
                        inspect(&s.rules, scopes, faces);
                    }
                    CssRule::Media(m) => inspect(&m.rules, scopes, faces),
                    CssRule::Container(c) => inspect(&c.rules, scopes, faces),
                    CssRule::Supports(s) => inspect(&s.rules, scopes, faces),
                    CssRule::LayerBlock(l) => inspect(&l.rules, scopes, faces),
                    CssRule::FontFace(_) => *faces = true,
                    _ => {}
                }
            }
        }
        let mut sheet = crate::view_transitions_css::parse_stylesheet(css);
        let mut traits = CssTraits::default();
        traits.scan(css);
        let (mut referrers, mut custom_urls) = (HashMap::new(), HashSet::new());
        if let Some(base) = external_base {
            sheet.rebase_urls(&mut |raw| (!raw.trim().is_empty()).then(|| Url::parse_with_base(raw, base).ok()).flatten().map(|u| u.to_string()));
            super::css_urls::rebase_sheet_urls(&mut sheet.rules, base, &custom_urls, &mut referrers);
            custom_urls = super::css_urls::custom_urls(&mut sheet.rules);
        }
        let imports = sheet.imports().next().is_some();
        let (mut scopes, mut font_faces) = (false, false);
        inspect(&sheet.rules, &mut scopes, &mut font_faces);
        Self { sheet: Arc::new(sheet), traits, referrers, custom_urls, imports, scopes, font_faces }
    }
}

pub(crate) struct ExternalSheet {
    pub text: String,
    pub base: Url,
    parsed: ParsedSheet,
}

impl ExternalSheet {
    pub(crate) fn new(text: String, base: Url) -> Arc<Self> {
        let parsed = ParsedSheet::new(&text, Some(&base));
        Arc::new(Self { text, base, parsed })
    }

    pub(super) fn custom_urls(&self) -> &HashSet<String> { &self.parsed.custom_urls }
}

impl Page {
    pub(crate) fn cache_stylesheet(&mut self, key: String, text: String, base: Url) {
        if !self.sheet_cache.get(&key).is_some_and(|s| s.text == text && s.base == base) {
            self.sheet_cache.insert(key, ExternalSheet::new(text, base));
        }
        self.sheets_changed = true;
    }
}

impl Page {
    /// Adds an outermost `<svg>` to `inline_svg_nodes`, which holds the document's in tree order
    /// and then each shadow tree's.
    fn insert_inline_svg(&mut self, node: NodeId) {
        let (dom, list) = (&self.dom, &self.inline_svg_nodes);
        let root = dom.subtree_root(node);
        // Most come last in their tree: look there before anywhere else.
        let place = |tree: &[NodeId]| match tree.last() {
            Some(&last) if !dom.precedes(last, node) => tree.partition_point(|&n| dom.precedes(n, node)),
            _ => tree.len(),
        };
        let shadow = list.partition_point(|&n| dom.subtree_root(n) == self.doc);
        let at = if root == self.doc {
            place(&list[..shadow])
        } else {
            let of_tree = |n: &NodeId| dom.subtree_root(*n) == root;
            match list[shadow..].iter().position(of_tree) {
                Some(first) => {
                    let first = shadow + first;
                    let len = list[first..].iter().take_while(|n| of_tree(n)).count();
                    first + place(&list[first..first + len])
                }
                None => list.len(),
            }
        };
        if list.get(at) != Some(&node) { self.inline_svg_nodes.insert(at, node); }
    }
}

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

fn rel_has(e: &makepad_web_dom::ElementData, token: &str) -> bool {
    e.attr("rel").is_some_and(|r| r.split_ascii_whitespace().any(|r| r.eq_ignore_ascii_case(token)))
}

impl WebHost {
    pub(crate) fn requests_render_block(&self, n: NodeId) -> bool {
        self.page.dom.get_attr(n, "blocking").is_some_and(|tokens| tokens.split_ascii_whitespace().any(|t| t == "render"))
    }

    pub(crate) fn block_render_for_script(&mut self, n: NodeId, doc: NodeId) {
        if doc == self.page.doc && self.requests_render_block(n) && !crate::frames::body_exists(&self.page.dom, doc) {
            self.page.render_scripts.insert(n);
        }
    }

    fn expected_fragment(&self, link: NodeId) -> Option<String> {
        let el = self.page.dom.element_data(link)?;
        if !el.is_html("link") || !rel_has(el, "expect") || !self.requests_render_block(link)
            || !crate::media_js::sheet_media_matches(self, link) { return None; }
        let url = Url::parse_with_base(el.attr("href")?, &self.page.base).ok()?;
        if !url.eq_excluding_fragment(&self.page.url) { return None; }
        Some(url.fragment()?.to_owned())
    }

    /// Snapshot the internal resource links before running the first body
    /// script. ID changes after a target has been parsed cannot re-block it.
    pub(crate) fn update_render_expectations(&mut self) {
        let page = &self.page;
        if page.expected_elements.is_none() {
            if !crate::frames::body_exists(&page.dom, page.doc) { return; }
            let head = page.dom.document_element(page.doc).and_then(|html| page.dom.children(html)
                .find(|&n| page.dom.is_element(n, Namespace::Html, "head")));
            let links = head.into_iter().flat_map(|head| page.dom.descendants(head))
                .filter_map(|n| Some((n, self.expected_fragment(n)?))).collect();
            self.page.expected_elements = Some(links);
        }
        let Some(mut links) = self.page.expected_elements.take() else { return };
        links.retain(|(n, fragment)| {
            if !self.page.dom.is_connected(self.page.doc, *n)
                || self.expected_fragment(*n).as_ref() != Some(fragment) { return false; }
            self.fragment_target(self.page.doc, fragment).is_none_or(|target| {
                self.page.parser.as_ref().is_some_and(|p| p.is_open_element(target))
            })
        });
        self.page.expected_elements = Some(links);
    }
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
    preload_images: Vec<NodeId>,
    /// The preloads of anything else.
    preload_links: Vec<NodeId>,
    connections: Vec<(NodeId, makepad_web_net::ConnectionHint)>,
    pics: Vec<NodeId>,
    shadow_roots: Vec<NodeId>,
    frames: Vec<NodeId>,
    /// The first `<meta http-equiv="content-language" content>`'s language, if it set one.
    content_language: Option<String>,
    /// The schemes of the first valid `<meta name="color-scheme">`.
    color_schemes: Option<(bool, bool)>,
    /// The policies of `<meta http-equiv="content-security-policy">` children of the head.
    csp_metas: Vec<(NodeId, String)>,
}

/// What connected shadow trees hold, the trees in them included.
#[derive(Default)]
struct ShadowScan {
    /// The `<style>` texts of each tree, an empty list too.
    sources: HashMap<NodeId, Vec<String>>,
    /// The sheets of the trees that load one.
    linked: HashMap<NodeId, Vec<ShadowSheet>>,
    pics: Vec<NodeId>,
    frames: Vec<NodeId>,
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
        if mask.pics && (crate::svg_embed::is_picture_element(e) || crate::media_js::is_svg_image_element(e)) {
            scan.pics.push(node);
        }
        if e.ns != Namespace::Html { continue; }
        match e.tag.as_str() {
            "base" if mask.meta && scan.base_href.is_none() => scan.base_href = e.attr("href").map(str::to_owned),
            "meta" if mask.meta => {
                let is = |attr: &str, value: &str| e.attr(attr).is_some_and(|a| a.trim().eq_ignore_ascii_case(value));
                if is("name", "referrer") {
                    scan.policy = e.attr("content").and_then(ReferrerPolicy::parse_meta).or(scan.policy);
                } else if is("name", "color-scheme") {
                    scan.color_schemes = scan.color_schemes.or_else(|| e.attr("content").and_then(crate::color_scheme::supported));
                } else if scan_refresh && is("http-equiv", "refresh") {
                    scan.refresh_contents.extend(e.attr("content").map(str::to_owned));
                } else if scan.content_language.is_none() && is("http-equiv", "content-language") {
                    // HTML §4.2.5.3: an empty or comma-separated pragma sets nothing; a later one may.
                    scan.content_language = e.attr("content").and_then(crate::dom_adapter::single_language);
                } else if is("http-equiv", "content-security-policy")
                    && dom.parent(node).and_then(|p| dom.element_data(p)).is_some_and(|p| p.is_html("head")) {
                    scan.csp_metas.extend(e.attr("content").map(|policy| (node, policy.to_owned())));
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
                if mask.pics && rel_has(e, "preconnect") {
                    scan.connections.push((node, makepad_web_net::ConnectionHint::Preconnect));
                } else if mask.pics && rel_has(e, "dns-prefetch") {
                    scan.connections.push((node, makepad_web_net::ConnectionHint::DnsPrefetch));
                }
                if mask.pics && rel_has(e, "preload") {
                    match crate::fetch_js::preload::destination(e) {
                        Some(RequestDestination::Image) if e.attr("integrity").is_none_or(|v| v.trim().is_empty())
                            => scan.preload_images.push(node),
                        Some(_) => scan.preload_links.push(node),
                        None => {}
                    }
                }
            }
            "iframe" | "frame" | "object" | "embed" if mask.frames && crate::frames::is_frame_el(e) => scan.frames.push(node),
            _ => {}
        }
    }
    scan
}

/// The mutation lists can overflow. Every link or unlink still marks its parent and the path
/// to the document, through the hosts of shadow trees. For tree-only edits a marked ancestor
/// covers all changes below it, including insertions; a host those in its shadow tree.
fn dirty_tree_roots(dom: &Dom, doc: NodeId) -> Option<Vec<NodeId>> {
    let mut roots = Vec::new();
    let mut stack = vec![doc];
    while let Some(node) = stack.pop() {
        if dom.dirty_bits(node) & makepad_web_dom::DIRTY_SELF != 0 {
            dom.element_data(node)?;
            roots.push(node);
        } else if dom.has_dirty_descendants(node) {
            if dom.shadow_root(node).is_some() {
                roots.push(node);
                continue;
            }
            stack.extend(dom.children(node).filter(|&n| dom.dirty_bits(n) != 0));
        }
    }
    Some(roots)
}

/// A slot's assignment can change, or a selector in `:has-slotted()` can start matching
/// an assigned element after a change below it. Follow the flat ancestry, including slots
/// and their hosts, once per shared path. `None` when the edits are not known one by one.
fn touched_shadow_trees(dom: &Dom, delta: &DomDirtyDelta) -> Option<Vec<NodeId>> {
    let (attrs, parents) = (delta.attr_nodes.as_ref()?, delta.tree_parents.as_ref()?);
    let mut trees: Vec<NodeId> = Vec::new();
    let mut seen = HashSet::new();
    for start in parents.iter().copied().chain(attrs.iter().filter_map(|&n| dom.flat_tree_parent(n))) {
        for n in std::iter::once(start).chain(crate::shadow_js::flat_ancestors(dom, start)) {
            if !seen.insert(n) { break; }
            if let Some(tree) = dom.shadow_root(n) { trees.push(tree); }
        }
    }
    Some(trees)
}

/// Whether the engine that indexed one of two sheets holds the other's rules. A sheet loaded again
/// is the parsed one it was; one with imports or implicit scopes was expanded anew.
fn same_sheet(a: &Arc<Stylesheet>, b: &Arc<Stylesheet>) -> bool { Arc::ptr_eq(a, b) || a == b }

fn same_slot(a: &SheetSlot, b: &SheetSlot) -> bool {
    a.origin == b.origin && a.media == b.media && a.base == b.base && match (&a.sheet, &b.sheet) {
        (Some(a), Some(b)) => same_sheet(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// What a reconciliation found out about the sheets besides the document's own list.
#[derive(Default)]
struct SheetChanges {
    /// The document's engine is stale whatever its sheets are: it is a new one, or on another base.
    engine: bool,
    /// The shadow trees that came, went or changed with sheets to load.
    trees: HashSet<NodeId>,
}

impl WebHost {
    /// Marks the DOM reconciled after a change the caller restyles or patches itself
    /// (a pseudo-state or a form value), draining its dirty flags and elements so they
    /// neither restyle the page nor fill the bounded dirty-element set.
    pub(crate) fn sync_dom_generation(&mut self) {
        let mut delta = self.page.dom.take_dirty_for_restyle();
        // The caller's change is in the page; a frame still learns of its own.
        if !self.frames.by_iframe.is_empty() { self.deal_out_changes(&mut delta); }
        // With no restyle queued, no element snapshot waits for one.
        if !self.attr_restyle_queued() {
            self.page.dom.clear_element_snapshots();
        }
        self.page.generation = Some(self.page.dom.generation());
    }

    /// Brings the page's tables up to date with its DOM: O(1) when the
    /// mutations since the last call touched no aspect a walk reads.
    pub(crate) fn reconcile_dom(&mut self) {
        self.styles.containers.has_effects = self.animations.has_effects();
        // Synchronous focus, selection and top-layer reads need child styles in
        // this flush. Waiting until after the cascade would expose empty boxes.
        self.reveal_used_contents();
        let flipped = self.styles.sync_auto_contents(&self.page.pictures.remembered, self.dirty.layout_pending());
        let generation = self.page.dom.generation();
        let shadow_sheets_changed = std::mem::take(&mut self.shadow.shadow_sheets_changed);
        let mut changes = SheetChanges::default();
        if self.page.generation != Some(generation) || shadow_sheets_changed {
            let initial = self.page.generation.replace(generation).is_none();
            changes.engine = initial;
            // With no restyle queued, every element snapshot of an earlier cycle was restyled
            // in full since (its queue dropped): they are stale.
            if !self.attr_restyle_queued() {
                self.page.dom.retire_stale_element_snapshots();
            }
            // Drained on the first reconciliation too, so the parse's own flags do not
            // send the first change after it down the full path.
            let drained = self.page.dom.take_dirty_for_restyle();
            let mut delta = if initial {
                DomDirtyDelta { flags: DomDirtyFlags::ALL, ..Default::default() }
            } else {
                drained
            };
            if !initial && !self.frames.by_iframe.is_empty() {
                self.deal_out_changes(&mut delta);
            }
            let flags = if shadow_sheets_changed { delta.flags | DomDirtyFlags::STYLE_SHEET } else { delta.flags };
            if initial || flags.contains(DomDirtyFlags::PRES_HINT) { self.dirty.hints = true; }
            let had_font_units = self.page.traits.font_units;
            let page = &mut self.page;
            let listed = |aspect, list: &mut Option<Vec<NodeId>>| if flags.contains(aspect) { list.take() } else { Some(Vec::new()) };
            let pictures = listed(DomDirtyFlags::MEDIA_IMG, &mut delta.pictures);
            let styled = listed(DomDirtyFlags::INLINE_STYLE, &mut delta.inline_styles);
            let hosts = listed(DomDirtyFlags::SHADOW, &mut delta.shadow_hosts);
            let walk_flags = DomDirtyFlags(DomDirtyFlags::RECONCILE_WALK.0 & !(DomDirtyFlags::MEDIA_IMG | DomDirtyFlags::SHADOW).0);
            if let (Some(mut pictures), Some(styled), Some(hosts), false) = (pictures, styled, hosts, flags.intersects(walk_flags)) {
                for node in styled {
                    if let Some(css) = page.dom.get_attr(node, "style") { page.traits.scan(css); }
                }
                changes.trees = self.reconcile_shadow_hosts(hosts, delta.shadow_detached, &mut pictures);
                self.reconcile_pictures(pictures);
                if flags.contains(DomDirtyFlags::TREE) && self.scope_paths_moved() {
                    self.page.sheets_changed = true;
                }
            } else {
                self.reconcile_walk(initial, flags, &mut changes);
            }
            if !had_font_units && self.page.traits.font_units {
                self.sync_font_unit_table();
            }
            self.queue_changes(flags, delta);
            // A script can satisfy a pending expectation and write another
            // blocking script in one turn, before the parser steps again.
            if !self.page.parser_sheet_turn && self.page.parser.is_some()
                && self.page.expected_elements.as_ref().is_some_and(|links| !links.is_empty()) {
                self.update_render_expectations();
            }
        }
        // With the DOM's own changes queued, only the contents that show or skip are restyled.
        if !flipped.is_empty() && !self.dirty.style && !self.dirty.engine && !self.page.sheets_changed
            && !self.restyle_flipped_contents(flipped)
        {
            self.dirty.style = true;
        }
        self.check_meta_refresh();
        let reload = std::mem::take(&mut self.page.sheets_changed);
        if reload {
            // Load every sheet again, from its parsed rules, and compare what the engine has
            // indexed. A change past that, or in a shadow tree, leaves the engine as it is.
            let before = std::mem::take(&mut self.page.sheets);
            self.page.scope_roots.clear();
            self.page.sheet_url_referrers = Default::default();
            let engine_dirty = std::mem::take(&mut self.dirty.engine);
            let (indexed, specs) = (self.page.indexed_roots.min(before.roots.len()), self.page.sheet_specs.len());
            self.load_document_sheets(indexed.min(specs));
            let now = &self.page.sheets;
            // Adopted rules follow the document's: nothing can be appended in front of them.
            let kept = !changes.engine && now.roots.len() == indexed
                && (specs == indexed || self.shadow.document_adopted.is_empty())
                && now.roots.iter().zip(&before.roots).all(|(&a, &b)| same_slot(&now.slots[a], &before.slots[b]));
            if !kept || before.roots.len() > indexed { self.fonts.css_viewport = None; }
            if !kept { self.drop_element_snapshots(); }
            self.dirty.engine = engine_dirty || !kept;
        }
        // The retained slots are an exact prefix. Reconciliation may run several
        // times before the next style update indexes the accumulated tail.
        self.load_document_sheets(self.page.sheet_specs.len());
        if reload {
            self.load_shadow_sheets(None);
            // A new engine has the style update do this.
            if !self.dirty.engine && self.sync_registered_urls() { self.reconcile_dom(); }
        } else if !changes.trees.is_empty() {
            self.load_shadow_sheets(Some(changes.trees));
        }
    }

    /// Fills the document's roots up to `count` from its sheet specs.
    fn load_document_sheets(&mut self, count: usize) {
        for i in self.page.sheets.roots.len()..count {
            let spec = self.page.sheet_specs[i].clone();
            let media = spec.media.map(|m| parse_media_query_list(&tokenize(&m)));
            let slot = self.page.sheets.add(None, media, self.page.base.clone(), spec.origin);
            if let Some((sheet, base)) = self.load_sheet(slot, 0, spec.source, None, &mut HashSet::new()) {
                if spec.origin.is_some_and(|n| self.sheet_off(n)) { continue; }
                self.page.sheets.slots[slot].sheet = Some(sheet);
                self.page.sheets.slots[slot].base = base;
            }
        }
    }

    /// Queues the changes of the document in view for an incremental restyle, or asks for a full
    /// one (`dirty.style`) when that would not be exact.
    pub(super) fn queue_changes(&mut self, flags: DomDirtyFlags, mut delta: DomDirtyDelta) {
        // Table attributes that come or go with a subtree are that subtree's restyle's to read,
        // unless they give the document other hint rules. One on an element in place is listed
        // with no other: that restyles in full.
        let hints_changed = flags.contains(DomDirtyFlags::TABLE_HINT)
            && crate::tree_build::TableHints::refresh(&mut self.page.table_hints, &self.page.dom, self.page.doc);
        // Bounded attribute and/or structural tree/text mutations on a laid-out page
        // without sheet/frame/table-hint changes restyle only their affected subtrees.
        // A shadow tree that takes other rules asks for its document's full restyle itself.
        // (`META_HEAD` changes that affect style — `<base>` or `content-language` — already
        // set `page.sheets_changed` or `dirty.style` during `reconcile_walk` above.)
        // An inserted element's `@starting-style` and a slot's `:has-slotted` are the
        // incremental restyle's own: `recompute_structural_subtrees` starts the transitions,
        // and [`Self::queue_slot_flips`] restyles the slots whose assigned nodes changed.
        let local_flags_ok = !self.dirty.style && !self.dirty.engine && !self.page.sheets_changed
            && self.has_rendered_once && !self.paint_tree.nodes.is_empty()
            && !hints_changed && !flags.intersects(DomDirtyFlags::STYLE_SHEET | DomDirtyFlags::FRAME);
        let slot_edits = self.page.traits.has_slotted && flags.intersects(DomDirtyFlags::TREE | DomDirtyFlags::ATTR | DomDirtyFlags::TEXT);
        let queued = if local_flags_ok {
            if delta.tree_parents.is_none() && flags.contains(DomDirtyFlags::TREE)
                && !flags.intersects(DomDirtyFlags::ATTR | DomDirtyFlags::TEXT)
                && self.frames.by_iframe.is_empty()
            {
                delta.tree_parents = dirty_tree_roots(&self.page.dom, self.page.doc);
                delta.attr_nodes = Some(Vec::new());
            }
            // Edits not known one by one may have moved any slottable.
            let slot_trees = if slot_edits { touched_shadow_trees(&self.page.dom, &delta) } else { Some(Vec::new()) };
            // A changing text label still needs line layout, but neither
            // :empty nor an element selector changed. Keep directionality,
            // shadow trees and replaced content on the structural path.
            if let Some(parents) = &mut delta.tree_parents {
                let dom = &self.page.dom;
                let pending = &mut self.dirty.local_layout_roots;
                let mut seen = if pending.is_empty() || delta.text_replacements.is_empty() {
                    None
                } else {
                    Some(pending.iter().copied().collect::<HashSet<_>>())
                };
                let mut text = delta.text_replacements.iter().copied().peekable();
                parents.retain(|&p| {
                    if text.next_if_eq(&p).is_none() || dom.subtree_root(p) != self.page.doc {
                        return true;
                    }
                    let mut skipped = false;
                    if std::iter::once(p).chain(dom.ancestors(p)).any(|n| {
                        skipped |= self.styles.elements.get(&n).is_some_and(|s| self.styles.containers.defer(n, s));
                        dom.element_data(n).is_some_and(|e|
                            e.ns != Namespace::Html || e.shadow_root.is_some() || e.is_html("bdi")
                            || e.attr("dir").is_some_and(|d| d.eq_ignore_ascii_case("auto"))
                            || crate::tree_build::is_replaced(e))
                    })
                    {
                        return true;
                    }
                    // No box shows text that `display: none` holds.
                    let hidden = self.paint_tree.index_of(crate::tree_build::layout_id(p)).is_none()
                        && std::iter::once(p).chain(dom.ancestors(p)).find_map(|n| self.styles.elements.get(&n))
                            .is_some_and(|s| s.box_style.display == makepad_web_css::Display::None);
                    // A reveal rebuilds the formatting context from current DOM text.
                    if !skipped && !hidden && seen.as_mut().is_none_or(|s| s.insert(p)) { pending.push(p); }
                    false
                });
            }
            let queued = match (delta.attr_nodes, delta.tree_parents) {
                _ if slot_trees.is_none() => false,
                (Some(attrs), Some(parents)) => {
                    if !parents.is_empty() { crate::relayout_local::queue_tree_parents(self, parents); }
                    attrs.is_empty() || crate::relayout_local::queue_attr_nodes(self, attrs, &delta.attr_layout_input)
                }
                _ => false,
            };
            queued && slot_trees.is_some_and(|trees| self.queue_slot_flips(trees))
        } else {
            false
        };
        if !queued {
            self.dirty.attr_nodes.clear();
            self.dirty.attr_layout_input.clear();
            self.dirty.tree_parents.clear();
            // The full restyle reads every element as it is now.
            self.drop_element_snapshots();
            self.dirty.style = true;
        } else if !self.dirty.attr_nodes.is_empty() {
            // Later cycles keep the queued elements' snapshots until the restyle diffs them.
            self.page.dom.mark_element_snapshot_consumer();
        }
    }

    /// Queues the slots of the shadow trees `trees` whose `:has-slotted` match may have flipped
    /// for an incremental restyle, as far as [`makepad_web_css::Invalidations::slot_assignment`]
    /// says that reaches: a slot whose rules read only its own match restyles when one cascade of
    /// it gives another style than it shows; a wider reach restyles the slot's subtree, or the
    /// whole shadow tree from its host when it reaches siblings or `:has()` anchors. `false` when
    /// only a full restyle is exact. Cost: one cascade per styled slot of `trees`.
    fn queue_slot_flips(&mut self, trees: Vec<NodeId>) -> bool {
        use makepad_web_css::Reach;
        if trees.is_empty() {
            return true;
        }
        if self.page.table_hints.is_none() {
            self.page.table_hints = Some(crate::tree_build::TableHints::of(&self.page.dom, self.page.doc));
        }
        let mut roots: Vec<NodeId> = Vec::new();
        {
            let host = &*self;
            let dom = &host.page.dom;
            let hints = &host.page.table_hints.as_ref().expect("table hints computed above").rules;
            let scope = crate::style_parallel::StyleScope::new(dom, &host.engine, &host.shadow, host.media_ctx(),
                &host.styles.containers, hints, host.media.top_layer_set(), true);
            let mut worker = crate::style_parallel::StyleWorker::within(&scope);
            for tree in trees {
                let (Some(shadow_host), Some(engine)) = (dom.shadow_host(tree), host.shadow.shadow_engines.get(&tree)) else { continue };
                if dom.composed_root(tree) != host.page.doc {
                    continue;
                }
                let inv = engine.invalidation().slot_assignment().to_invalidation();
                if inv.is_empty() {
                    continue;
                }
                let self_only = inv.anchors.is_empty() && Reach::SELF.contains(inv.reach);
                let subtree = inv.anchors.is_empty() && (Reach::SELF | Reach::DESCENDANTS).contains(inv.reach);
                for slot in dom.descendants(tree).filter(|&n| dom.is_element(n, Namespace::Html, "slot")) {
                    let Some(shown) = host.base_styles.elements.get_arc(&slot).or_else(|| host.styles.elements.get_arc(&slot)) else { continue };
                    if !self_only {
                        roots.push(if subtree { slot } else { shadow_host });
                        continue;
                    }
                    let Some(data) = dom.element_data(slot) else { continue };
                    let parent = crate::shadow_js::flat_parent_element(dom, slot);
                    let parent_style = parent.and_then(|p| host.base_styles.elements.get_arc(&p).or_else(|| host.styles.elements.get_arc(&p)));
                    if parent.is_some() && parent_style.is_none() {
                        roots.push(slot);
                        continue;
                    }
                    let (engine, walk) = scope.enter(slot, parent);
                    worker.start_in(&scope, host, slot);
                    let new = crate::style_parallel::resolve_element(&scope, engine, slot, data, parent_style, &mut worker, walk);
                    let maps = &host.styles;
                    if new.style != *shown || [(&new.before, &maps.before), (&new.after, &maps.after), (&new.marker, &maps.marker)]
                        .iter().any(|(new, map)| new.as_deref() != map.get(&slot))
                    {
                        roots.push(slot);
                    }
                }
            }
        }
        if !roots.is_empty() {
            crate::session::push_unique(&mut self.dirty.pseudo_nodes, roots);
        }
        true
    }

    /// Drops the element snapshots of the document in view: it restyles in full.
    pub(crate) fn drop_element_snapshots(&mut self) {
        if self.frames.by_iframe.is_empty() {
            self.page.dom.clear_element_snapshots();
        } else {
            let _ = self.page.dom.take_element_snapshots_of(self.page.doc);
        }
    }

    /// Whether an element with a snapshot still waits for its incremental restyle.
    fn attr_restyle_queued(&self) -> bool {
        !self.dirty.attr_nodes.is_empty()
            || self.frames.by_iframe.values().any(|f| !f.render.view.dirty.attr_nodes.is_empty())
    }

    /// The sheets of the shadow trees that load any: `<link>`s and `@import`s, expanded as the
    /// document's are. Each takes a slot that is no root of the document's. Looks at `trees`
    /// (`None`: at all); those whose sheets come out as they were keep their engines.
    fn load_shadow_sheets(&mut self, trees: Option<HashSet<NodeId>>) {
        let mut loaded: HashMap<NodeId, Vec<Arc<Stylesheet>>> = HashMap::new();
        let looks_at = |root: &NodeId| trees.as_ref().is_none_or(|trees| trees.contains(root));
        // The faces of a tree are its own: they change nothing in the document's engine.
        let engine_dirty = self.dirty.engine;
        let specs: Vec<_> = self.shadow.linked_specs.iter().filter(|(root, _)| looks_at(root))
            .map(|(&root, specs)| (root, specs.clone())).collect();
        if let Some(trees) = &trees { self.page.sheet_url_referrers.drop_trees(trees.iter()); }
        for (root, specs) in specs {
            let mut sheets = Vec::new();
            // The sheets name their URLs in an empty table, which is then the tree's.
            let document_referrers = std::mem::take(&mut self.page.sheet_url_referrers.document);
            for spec in specs {
                if self.sheet_off(spec.owner) { continue; }
                let source = match spec.source {
                    ShadowSheetSource::Style(css) => {
                        self.page.inline_sheets.entry(css.clone()).or_insert_with(|| ParsedSheet::new(&css, None));
                        Source::Inline(css)
                    }
                    ShadowSheetSource::Link(url) => match Url::parse(&url) { Ok(url) => Source::Link(url), Err(_) => continue },
                };
                let (slot, requested) = (self.page.sheets.slots.len(), self.page.requested_css.len());
                self.page.sheets.slots.push(SheetSlot { base: self.page.base.clone(), sheet: None, media: None,
                    imports: Vec::new(), origin: Some(spec.owner) });
                let sheet = self.load_sheet(slot, 0, source, None, &mut HashSet::new());
                // Only a request that is on its way still needs the slot.
                if self.page.requested_css.len() == requested { self.page.sheets.slots.pop(); }
                let Some((mut sheet, _)) = sheet else { continue };
                if let Some(media) = spec.media {
                    self.page.traits.viewport = true;
                    let rules = &mut Arc::make_mut(&mut sheet).rules;
                    let inner = std::mem::take(rules);
                    rules.push(CssRule::Media(MediaRule { query: parse_media_query_list(&tokenize(&media)), rules: inner }));
                }
                sheets.push(sheet);
            }
            loaded.insert(root, sheets);
            let own = std::mem::replace(&mut self.page.sheet_url_referrers.document, document_referrers);
            self.page.sheet_url_referrers.add_tree(root, own);
        }
        self.dirty.engine = engine_dirty;
        let linked = &mut self.shadow.linked_sheets;
        let kept: HashMap<_, _> = linked.extract_if(|root, old| !looks_at(root) || loaded.get(root)
            .is_some_and(|new| new.len() == old.len() && new.iter().zip(&*old).all(|(a, b)| same_sheet(a, b)))).collect();
        loaded.retain(|root, _| !kept.contains_key(root));
        if !loaded.is_empty() || !linked.is_empty() { self.shadow.set_linked_sheets(loaded); }
        self.shadow.linked_sheets.extend(kept);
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
            is_refresh.then(|| e.attr("content")).flatten().and_then(|c| crate::frames_nav::refresh_target(c, &page.base, &page.url, page.is_file))
        });
        page.meta_refresh_checked = true;
        page.pending_refresh = refresh;
    }

    fn scope_paths_moved(&self) -> bool {
        let page = &self.page;
        page.scope_roots.iter().any(|(node, path)| owner_scope_path(&page.dom, *node) != *path)
    }

    fn reconcile_walk(&mut self, initial: bool, flags: DomDirtyFlags, changes: &mut SheetChanges) {
        let has_shadows = self.shadow.shadow_style_sources.get(&self.page.doc).is_some_and(|trees| !trees.is_empty());
        let want_meta = initial || flags.contains(DomDirtyFlags::META_HEAD);
        let want_sheets = initial || flags.intersects(DomDirtyFlags::STYLE_SHEET | DomDirtyFlags::META_HEAD);
        let want_pics = initial || flags.intersects(
            DomDirtyFlags::MEDIA_IMG | DomDirtyFlags::META_HEAD | DomDirtyFlags::FRAME | DomDirtyFlags::SHADOW
                | DomDirtyFlags::STYLE_SHEET
        );
        let want_frames = initial || flags.intersects(DomDirtyFlags::FRAME | DomDirtyFlags::SHADOW);
        let want_shadow_trees = initial || flags.intersects(DomDirtyFlags::FRAME | DomDirtyFlags::SHADOW)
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
        let mut scan = scan_document(page, scan_refresh, mask);
        let doc = page.doc;
        if want_sheets || want_meta { self.settle_meta_policies(doc); }
        scan.sheets.retain(|(sheet, _)| match sheet {
            PendingSheet::Inline(node, _) => self.csp_allows_style(doc, *node),
            PendingSheet::Link(..) => true,
        });
        if want_meta {
            let base = self.document_base(doc);
            let page = &mut self.page;
            if base != page.base {
                page.sheets_changed = true;
                changes.engine = true;
                page.inline_sheets.clear();
                page.pictures.background_urls.clear();
            }
            page.base = base;
            let meta_language = scan.content_language;
            if meta_language != page.meta_content_language {
                page.meta_content_language = meta_language;
                page.sync_document_language();
                self.dirty.style = true;
            }
            self.set_page_schemes(scan.color_schemes);
        }
        let vp = self.media_ctx();
        let page = &mut self.page;
        let refresh = if scan_refresh {
            scan.refresh_contents.iter().find_map(|c| crate::frames_nav::refresh_target(c, &page.base, &page.url, page.is_file))
        } else {
            None
        };
        let (mut sheets, mut link_sheets, mut style_nodes) = (Vec::new(), Vec::new(), Vec::new());
        if want_sheets {
            // CSSOM §6.2: the first titled, non-alternate sheet added names the preferred
            // set. Creation order stands in for the order of insertion.
            if page.preferred_sheet_set.is_none() {
                page.preferred_sheet_set = scan.sheets.iter()
                    .map(|(pending, _)| match pending { PendingSheet::Inline(n, _) | PendingSheet::Link(n, _) => *n })
                    .filter_map(|n| Some((n, page.dom.element_data(n)?)))
                    .filter(|(_, e)| !rel_has(e, "alternate") && e.attr("title").is_some_and(|t| !t.is_empty()))
                    .min_by_key(|(n, _)| n.0)
                    .and_then(|(_, e)| e.attr("title")).map(str::to_owned);
            }
            let mut old = std::mem::take(&mut page.inline_sheets);
            for (pending, media) in scan.sheets {
                let (source, origin) = match pending {
                    PendingSheet::Inline(node, css) => {
                        let (css, parsed) = if let Some((text, cached)) = page.inline_sheets.get_key_value(css.as_str()) {
                            (text.clone(), cached.sheet.clone())
                        } else {
                            let (text, cached) = old.remove_entry(css.as_str())
                                .unwrap_or_else(|| (Arc::from(css.as_str()), ParsedSheet::new(&css, None)));
                            let parsed = cached.sheet.clone();
                            page.inline_sheets.insert(text.clone(), cached);
                            (text, parsed)
                        };
                        style_nodes.push((node, css.clone(), parsed));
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
            scan.preload_images.into_iter()
                .filter_map(|node| Some((node, crate::picture_src::resolve_preload_source(&page.dom, node, &page.base, &vp)?))).collect()
        } else {
            Vec::new()
        };
        let (mut images, mut svg_nodes) = (HashMap::new(), Vec::new());
        if want_pics {
            for node in scan.pics { self.register_picture(node, &mut images, &mut svg_nodes); }
        }
        let mut frames = scan.frames;
        if want_shadow_trees {
            let update_sheets = initial || want_sheets || flags.contains(DomDirtyFlags::SHADOW);
            let found = self.scan_shadow_trees(scan.shadow_roots, update_sheets, want_pics);
            if update_sheets {
                let old = std::mem::replace(&mut self.shadow.linked_specs, found.linked);
                let linked = &self.shadow.linked_specs;
                changes.trees.extend(old.keys().chain(linked.keys()).filter(|root| old.get(root) != linked.get(root)));
                self.shadow.set_style_sources(self.page.doc, found.sources);
            }
            for node in found.pics { self.register_picture(node, &mut images, &mut svg_nodes); }
            frames.extend(found.frames);
        }
        for (node, url) in link_sheets { crate::media_js::register_link_stylesheet(self, node, &url); }
        for (node, css, sheet) in style_nodes { crate::media_js::register_style_element(self, node, css, &sheet); }
        for (node, url) in preload_imgs { crate::media_js::register_link_preload_image(self, node, url); }
        let page = &mut self.page;
        if want_meta {
            if let Some(policy) = scan.policy.filter(|&p| p != page.referrer_policy) {
                page.referrer_policy = policy;
                self.worker.set_referrer_policy(policy);
            }
            // A `<meta>` policy holds from when it is in the head.
            for (node, policy) in scan.csp_metas {
                if page.csp_metas.insert(node) {
                    if let Some(of) = self.documents.policies.get_mut(&page.doc) { of.add_meta(&policy); }
                }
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
        let mut repictured = Vec::new();
        if want_pics {
            // The walk reads the page's document; a frame's entries stay while it does.
            if !self.frames.by_iframe.is_empty() {
                let (dom, frames, shown) = (&page.dom, &self.frames, &self.media.node_image);
                images.extend(page.pictures.images.iter().map(|(&n, &i)| (n, i))
                    .filter(|&(n, i)| shown.get(&n) == Some(&i) && frames.by_doc.contains_key(&dom.composed_root(n))));
            }
            let old = std::mem::replace(&mut page.pictures.images, images);
            let new = &page.pictures.images;
            repictured.extend(old.iter().filter(|&(n, i)| new.get(n) != Some(i)).map(|(&n, _)| n));
            repictured.extend(new.iter().filter(|&(n, i)| old.get(n) != Some(i)).map(|(&n, _)| n));
            page.inline_svg_nodes = svg_nodes;
        }
        if want_sheets {
            if page.scope_roots.iter().any(|(node, path)| owner_scope_path(&page.dom, *node) != *path) {
                page.sheets_changed = true;
            }
            if sheets != page.sheet_specs {
                // Adopted rules follow the document sheets. A tail cannot be
                // inserted in front of them in an already indexed engine.
                page.sheets_changed |= !sheets.starts_with(&page.sheet_specs)
                    || !self.shadow.document_adopted.is_empty()
                    || page.sheet_specs.iter().any(|s| s.origin.is_some_and(|n|
                        self.shadow.disabled_sheets.contains(&n) || page.dom.element_data(n).is_some_and(|e| e.attr("title").is_some() || rel_has(e, "alternate"))));
                page.sheet_specs = sheets;
            }
        } else if flags.contains(DomDirtyFlags::TREE) && self.scope_paths_moved() {
            self.page.sheets_changed = true;
        }
        for frame in frames {
            if self.frames.discovered.insert(frame) {
                self.actions.push(HostAction::FrameNavigate(frame));
            }
        }
        for link in scan.preload_links { crate::fetch_js::preload::register(self, link); }
        for (link, kind) in scan.connections { crate::fetch_js::preload::connection_hint(self, link, kind); }
        // A shown element whose picture changed lays out in place; a new one, with its tree.
        for n in repictured {
            crate::media_js::relayout_picture_box(self, n);
        }
    }

    /// Brings the picture tables up to date with the pictures that `changed` (see
    /// [`DomDirtyDelta::pictures`]), as the walk would. Costs them, not the document.
    fn reconcile_pictures(&mut self, changed: Vec<NodeId>) {
        if changed.is_empty() { return; }
        let (dom, doc) = (&self.page.dom, self.page.doc);
        let mut nodes = Vec::with_capacity(changed.len());
        for node in changed {
            // A `<picture>` and its `<source>`s select for its `<img>`s.
            let picture = match dom.element_data(node) {
                Some(e) if e.is_html("picture") => node,
                Some(e) if e.is_html("source") => match dom.parent(node) { Some(p) => p, None => continue },
                _ => { nodes.push(node); continue }
            };
            if !dom.is_element(picture, Namespace::Html, "picture") { continue; }
            nodes.extend(dom.children(picture).filter(|&n| dom.is_element(n, Namespace::Html, "img")));
        }
        // The slot of a freed node may hold anything by now, so clear every listed node unconditionally.
        if !self.page.inline_svg_nodes.is_empty() {
            let left: HashSet<NodeId> = nodes.iter().copied().collect();
            self.page.inline_svg_nodes.retain(|n| !left.contains(n));
        }
        for node in nodes {
            let dom = &self.page.dom;
            let (root, old) = (dom.composed_root(node), self.page.pictures.images.get(&node).copied());
            // A frame's entry stays while the frame shows it.
            if root != doc && old.is_some() && self.media.node_image.get(&node).copied() == old
                && self.frames.by_doc.contains_key(&root) { continue; }
            let (mut images, mut svgs) = (HashMap::new(), Vec::new());
            if root == doc {
                let e = dom.element_data(node);
                let in_shadow = dom.subtree_root(node) != doc;
                if in_shadow && e.is_some_and(crate::frames::is_frame_el) && self.frames.discovered.insert(node) {
                    self.actions.push(HostAction::FrameNavigate(node));
                }
                if e.is_some_and(|e| crate::svg_embed::is_picture_element(e) || crate::media_js::is_svg_image_element(e)) {
                    self.register_picture(node, &mut images, &mut svgs);
                }
            }
            for svg in svgs { self.page.insert_inline_svg(svg); }
            let new = images.remove(&node);
            match new {
                Some(entry) => self.page.pictures.images.insert(node, entry),
                None => self.page.pictures.images.remove(&node),
            };
            if new != old { crate::media_js::relayout_picture_box(self, node); }
        }
    }

    /// Reads an `<img>`, `<embed>`, `<object>`, `<video poster>`, or outermost inline `<svg>` into the picture tables.
    fn register_picture(&mut self, node: NodeId, images: &mut HashMap<NodeId, usize>, svg_nodes: &mut Vec<NodeId>) {
        let vp = self.media_ctx();
        if self.page.dom.is_element(node, Namespace::Html, "img") {
            crate::media_js::track_responsive(self, node);
            if crate::lazy_images::defer(self, node) { return; }
        }
        if let Some(href) = crate::media_js::svg_image_href(self, node) {
            let Ok(url) = Url::parse_with_base(&href, &self.page.base) else { return };
            let key = url.to_string();
            let cors = crate::session_ext::CorsSetting::from_attr(self.page.dom.get_attr(node, "crossorigin"));
            let idx = self.request_image_for(self.page.doc, url, cors);
            images.insert(node, idx);
            crate::media_js::register_img_waiter(self, node, idx, &key);
            return;
        }
        let auto = crate::media_js::auto_sizes(self, node);
        let page = &mut self.page;
        let dom = &page.dom;
        let Some(e) = dom.element_data(node) else { return };
        if crate::media_js::is_svg_image_element(e) { return; }
        if crate::frames::is_document_embed(e) {
            if let Some(&entry) = self.frames.failed_objects.get(&node) { images.insert(node, entry); }
            return;
        }
        if e.ns == Namespace::Html {
            let (fire_load, is_img) = (!e.is_html("video"), e.is_html("img"));
            let (url, density) = if is_img {
                crate::picture_src::resolve_img_source(dom, node, &page.base, auto, &vp).map_or((None, 1.0), |(u, d)| (Some(u), d))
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

    /// Walks the shadow trees at `roots` (taken last first) and those in them:
    /// collects their sheets, pictures and frames, and scans their CSS for traits.
    fn scan_shadow_trees(&mut self, mut roots: Vec<NodeId>, want_sheets: bool, want_pics: bool) -> ShadowScan {
        let page = &mut self.page;
        let dom = &page.dom;
        let mut found = ShadowScan::default();
        while let Some(sr) = roots.pop() {
            let mut texts = Vec::new();
            // The tree's sheets in order, kept only when one of them is a load.
            let (mut specs, mut loads) = (Vec::new(), false);
            for node in dom.descendants(sr) {
                let Some(e) = dom.element_data(node) else { continue };
                roots.extend(e.shadow_root);
                if let Some(style) = e.attr("style") { page.traits.scan(style); }
                let enabled = want_sheets && !self.shadow.disabled_sheets.contains(&node);
                let media = || e.attr("media").filter(|m| !m.trim().is_empty()).map(str::to_owned);
                if enabled && e.is_html("style") {
                    let css = dom.text_content(node);
                    page.traits.scan(&css);
                    loads |= css.as_bytes().windows(7).any(|w| w.eq_ignore_ascii_case(b"@import"));
                    specs.push(ShadowSheet { owner: node, source: ShadowSheetSource::Style(Arc::from(css.as_str())), media: media() });
                    texts.push(css);
                } else if enabled && e.is_html("link") && rel_has(e, "stylesheet") && !rel_has(e, "alternate") && e.attr("disabled").is_none() {
                    let url = e.attr("href").filter(|h| !h.trim().is_empty()).and_then(|href| Url::parse_with_base(href, &page.base).ok());
                    if let Some(url) = url {
                        loads = true;
                        specs.push(ShadowSheet { owner: node, source: ShadowSheetSource::Link(url.to_string()), media: media() });
                    }
                } else if want_pics && (crate::svg_embed::is_picture_element(e) || crate::media_js::is_svg_image_element(e)) {
                    found.pics.push(node);
                }
                if crate::frames::is_frame_el(e) { found.frames.push(node); }
            }
            if want_sheets {
                found.sources.insert(sr, texts);
                if loads { found.linked.insert(sr, specs); }
            }
        }
        found
    }

    /// Brings the tables up to date with the shadow trees that `hosts` have or had (see
    /// [`DomDirtyDelta::shadow_hosts`]) and those in them, as the walk would, and adds the pictures
    /// to look at again. Costs the trees that came or took other sheets. One that went costs a look
    /// at each tree and picture in the tables, as it may have changed since. Gives the trees whose
    /// sheets are to load again.
    fn reconcile_shadow_hosts(&mut self, hosts: Vec<NodeId>, shadow_detached: bool, pictures: &mut Vec<NodeId>) -> HashSet<NodeId> {
        let mut reload = HashSet::new();
        if hosts.is_empty() { return reload; }
        let (dom, doc) = (&self.page.dom, self.page.doc);
        let shown: Vec<NodeId> = hosts.iter().filter(|&&host| dom.composed_root(host) == doc)
            .filter_map(|&host| dom.shadow_root(host)).collect();
        let mut sources = self.shadow.shadow_style_sources.remove(&doc).unwrap_or_default();
        let trees = sources.len();
        if shown.len() < hosts.len() || shadow_detached {
            let gone = |n: NodeId| dom.composed_root(n) != doc;
            sources.retain(|&root, _| !gone(root));
            reload.extend(self.shadow.linked_specs.extract_if(|&root, _| gone(root)).map(|(root, _)| root));
            let (images, svgs) = (&self.page.pictures.images, &self.page.inline_svg_nodes);
            pictures.extend(images.keys().chain(svgs).copied().filter(|&n| gone(n)));
        }
        let mut changed = sources.len() != trees;
        let mut found = self.scan_shadow_trees(shown, true, true);
        for (root, texts) in found.sources {
            let linked = found.linked.remove(&root);
            if linked.as_ref() != self.shadow.linked_specs.get(&root) {
                reload.insert(root);
                match linked {
                    Some(specs) => self.shadow.linked_specs.insert(root, specs),
                    None => self.shadow.linked_specs.remove(&root),
                };
            }
            changed |= sources.insert(root, texts.clone()) != Some(texts);
        }
        self.shadow.shadow_style_sources.insert(doc, sources);
        self.shadow.engines_dirty |= changed;
        pictures.extend(found.pics);
        for frame in found.frames {
            if self.frames.discovered.insert(frame) { self.actions.push(HostAction::FrameNavigate(frame)); }
        }
        reload
    }

    /// Links keep their own response even when a later fetch of their URL returns
    /// different bytes. Imports and shadow trees use the document's shared table.
    pub(crate) fn external_sheet(&self, owner: Option<NodeId>, key: &str) -> Option<&Arc<ExternalSheet>> {
        if let Some(node) = owner.filter(|n| self.media.notified.get(n).is_some_and(|k| k == key)) {
            self.media.linked_sheets.get(&node)
        } else {
            self.page.sheet_cache.get(key)
        }
    }

    /// `fetch` is what an `@import`'s request modifiers change about its load (CSS Values 5
    /// §4.5.4); such a load caches under its own key, never sharing another request's response.
    fn load_sheet(&mut self, slot: usize, depth: u8, source: Source, fetch: Option<ResourceFetchOverride>,
        path: &mut HashSet<String>) -> Option<(Arc<Stylesheet>, Url)> {
        let mut path_entry = None;
        let linked;
        let (cached, base) = match source {
            Source::Inline(css) => (&self.page.inline_sheets[&css], self.page.base.clone()),
            Source::Link(url) => {
                let fetch = if depth == 0 {
                    self.page.sheets.slots[slot].origin.and_then(|n| self.page.dom.element_data(n)).and_then(ResourceFetchOverride::for_link)
                } else { fetch };
                let key = sheet_key(&url, fetch.as_ref());
                // Referrers and request modifiers distinguish fetches, not import cycles.
                let entry = url.to_string();
                if !path.insert(entry.clone()) { return None; }
                let owner = self.page.sheets.slots[slot].origin.filter(|_| depth == 0);
                let Some(cached) = self.external_sheet(owner, &key) else {
                    if self.page.requested_css.insert(key.clone()) {
                        self.request_sheet(SheetLoad { url, key: key.clone(), fetch, slot, depth });
                    }
                    path.remove(&entry);
                    return None;
                };
                path_entry = Some(entry);
                linked = cached.clone();
                (&linked.parsed, linked.base.clone())
            }
        };
        // Disabled sheets can still have outstanding import loads. Their URLs
        // must not supply the referrer for a different, active sheet.
        let owner = self.page.sheets.slots[slot].origin;
        let active = !owner.is_some_and(|n| self.sheet_off(n));
        if active {
            self.page.traits.include(cached.traits);
            for (url, referrer) in &cached.referrers {
                self.page.sheet_url_referrers.document.entry(url.clone()).or_insert_with(|| referrer.clone());
            }
        }
        let mut sheet = cached.sheet.clone();
        if cached.custom_urls.iter().any(|name| self.page.registered_urls.contains(name)) {
            super::css_urls::rebase_sheet_urls(&mut Arc::make_mut(&mut sheet).rules, &base, &self.page.registered_urls, &mut self.page.sheet_url_referrers.document);
        }
        let bind = active && depth == 0 && (cached.scopes || cached.imports);
        // A new face can change the winning faces appended after the author rules.
        if cached.font_faces || cached.imports {
            self.fonts.css_viewport = None;
            self.dirty.engine = true;
        }
        // Expand each import at its source position, before wrapping the entire
        // imported subtree. Nested anonymous layers then share one parent and
        // a layer statement preceding an import keeps its original precedence.
        if cached.imports {
            let mut rules = Vec::new();
            for rule in std::mem::take(&mut Arc::make_mut(&mut sheet).rules) {
                let CssRule::Import(import) = rule else { rules.push(rule); continue };
                // An external sheet is the referrer of the loads its URLs start, its plain
                // `@import`s included.
                let fetch = (import.request.is_some() || path_entry.is_some())
                    .then(|| ResourceFetchOverride::from_spec(import.request.as_ref(), path_entry.is_some().then(|| base.clone())));
                // Each import can nest another layer, scope and media query. Use the
                // parser's recursion budget for RuntimeConfig's legacy default.
                let limit = match self.config.max_import_depth {
                    4 => makepad_web_css::MAX_NEST_DEPTH as u8,
                    configured => configured,
                };
                let loaded = if depth < limit && !import.url.trim().is_empty() {
                    Url::parse_with_base(&import.url, &base).ok()
                        .and_then(|url| self.load_sheet(slot, depth + 1, Source::Link(url), fetch, path))
                } else { None };
                let mut child = loaded.map(|(sheet, _)| Arc::unwrap_or_clone(sheet)).unwrap_or_default();
                if let Some((start, end)) = import.scope { scope_import(&mut child, start, end); }
                let child = child.into_import_layer(import.layer.as_deref());
                if import.media.queries.is_empty() {
                    rules.extend(child.rules);
                } else {
                    self.page.traits.viewport = true;
                    rules.push(CssRule::Media(MediaRule { query: import.media, rules: child.rules }));
                }
            }
            Arc::make_mut(&mut sheet).rules = rules;
        }
        // Implicit scope paths are the document tree's.
        if let Some(owner) = owner.filter(|&n| bind && self.page.dom.subtree_root(n) == self.page.doc) {
            Arc::make_mut(&mut sheet).bind_scope_root(|| {
                let path = owner_scope_path(&self.page.dom, owner);
                let selector = owner_scope_selector(&path);
                self.page.scope_roots.push((owner, path));
                selector
            });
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
    /// CSSOM §6.2: whether the owner's sheet has its disabled flag set, by script, by
    /// being an alternate, or by belonging to another set than the preferred one.
    pub(crate) fn sheet_off(&self, n: NodeId) -> bool {
        if self.shadow.disabled_sheets.contains(&n) { return true; }
        // A disabled `<link>` has no sheet to flag.
        if self.page.dom.element_data(n).is_some_and(|e| e.is_html("link") && e.attr("disabled").is_some()) { return false; }
        if self.shadow.enabled_sheets.contains(&n) || self.page.dom.subtree_root(n) != self.page.doc { return false; }
        let Some(e) = self.page.dom.element_data(n) else { return false };
        match e.attr("title").filter(|t| !t.is_empty()) {
            Some(title) => self.page.preferred_sheet_set.as_deref() != Some(title),
            None => e.is_html("link") && rel_has(e, "alternate"),
        }
    }

    /// Starts `load`, or queues it while another load of its URL is in flight: one fetch
    /// per URL at a time, so the request each completion answers is known.
    fn request_sheet(&mut self, load: SheetLoad) {
        let SheetLoad { mut url, key, fetch, slot, depth } = load;
        self.upgrade_insecure(self.page.doc, &mut url);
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

    /// The load of `url` never became a request, so no answer will end it.
    pub(crate) fn sheet_not_sent(&mut self, url: &str) {
        self.finish_sheet_load(url);
        self.release_loaded_slots();
    }

    /// Takes back the slots shadow trees made requests in, whether these failed or not. Slots go by
    /// their place, so only once no request names one, and only those behind the document's.
    pub(crate) fn release_loaded_slots(&mut self) {
        if !self.page.sheet_inflight.is_empty() { return; }
        let sheets = &mut self.page.sheets;
        sheets.slots.truncate(sheets.roots.last().map_or(0, |&last| last + 1));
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
    use std::sync::Arc;

    fn eval(page: &mut PageSession, source: &str) -> String {
        let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { value, .. }) => Some(value),
            _ => None,
        }).unwrap_or_default()
    }

    /// Without a fetch worker no request is sent, so no answer ever ends the load.
    #[test]
    fn a_sheet_that_could_not_be_requested_is_not_in_flight() {
        let config = RuntimeConfig { max_inflight_fetches: 0, ..Default::default() };
        let mut page = PageSession::with_transport(Size::new(300., 200.), config, MockTransport::default());
        page.handle_command(PageCommand::LoadHtml { base_url: "https://page.test/".into(),
            html: "<!doctype html><style>p{color:red}</style><link rel=stylesheet href=a.css><div id=host></div>".into() }, &mut FixedTextMeasurer);
        let slots = page.host.page.sheets.slots.len();
        eval(&mut page, "const root = host.attachShadow({mode: 'open'}); root.innerHTML = '<link rel=stylesheet href=b.css><link rel=stylesheet href=c.css>'; 0");
        page.poll(&mut FixedTextMeasurer);
        assert!(page.host.page.requested_css.iter().any(|url| url.ends_with("b.css")), "it was asked for");
        assert!(page.host.page.sheet_inflight.is_empty() && page.host.page.sheet_queue.is_empty());
        assert_eq!(page.host.page.sheets.slots.len(), slots);
    }

    #[test]
    fn hidden_contents_defer_style_and_measurement_until_revealed() {
        use makepad_web_types::{FontMetrics, FontSpec, TextMeasurer};
        struct Probe { hidden: usize, visible: usize }
        impl TextMeasurer for Probe {
            fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
                FixedTextMeasurer.font_metrics(font)
            }
            fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
                if text.contains('Z') { self.hidden += 1; }
                if text.contains('V') { self.visible += 1; }
                FixedTextMeasurer.measure_width(font, text)
            }
        }
        let mut m = Probe { hidden: 0, visible: 0 };
        let mut page = PageSession::with_transport(Size::new(400., 300.), RuntimeConfig::default(), MockTransport::default());
        let html = "<!doctype html><style>#outer{content-visibility:hidden;contain-intrinsic-size:100px 40px}
            #outer b{font-size:23px}</style>Visible<div id=outer><div><b id=inner>ZZZZ</b></div></div>";
        page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(), html: html.into() }, &mut m);
        page.host.flush_layout(&mut m);
        let dom = &page.host.page.dom;
        let outer = dom.get_element_by_id(page.host.page.doc, "outer").unwrap();
        let styled_inner = dom.descendants(outer).filter(|n| page.host.styles.elements.contains_key(n)).count();
        let height = page.paint_tree().find(crate::tree_build::layout_id(outer)).unwrap().border_box.height;
        eprintln!("styled_inner={styled_inner} shaped_inner={} outer_height={height}", m.hidden);
        assert_eq!((styled_inner, m.hidden, height), (0, 0, 40.));
        assert!(m.visible > 0);
        let parent = dom.first_child(outer).unwrap();
        let child = page.host.page.dom.create_element(makepad_web_dom::Namespace::Html, "i");
        page.host.page.dom.append_child(parent, child).unwrap();
        page.host.flush_layout(&mut m);
        assert!(!page.host.styles.elements.contains_key(&parent));
        assert!(!page.host.styles.elements.contains_key(&child));
        assert_eq!(eval(&mut page, "getComputedStyle(inner).fontSize"), "23px");
        page.host.page.dom.set_attr(outer, "style", "content-visibility:visible");
        page.host.flush_layout(&mut m);
        assert!(page.host.styles.elements.contains_key(&child));
        assert!(m.hidden > 0, "the revealed text reaches the same measurer");
    }

    #[test]
    fn offscreen_auto_defers_descendants_until_viewport_reveal() {
        let mut page = PageSession::with_transport(Size::new(400., 300.), RuntimeConfig::default(), MockTransport::default());
        page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(),
            html: "<!doctype html><div id=space style='height:3000px'></div>
                <section id=boundary style='content-visibility:auto;contain-intrinsic-size:100px 40px'>
                <div><p id=inside style='font-size:24px'>Text</p></div></section>".into() }, &mut FixedTextMeasurer);
        page.advance_time(std::time::Duration::from_millis(16), true, &mut FixedTextMeasurer);
        let dom = &page.host.page.dom;
        let [space, outer, inner] = ["space", "boundary", "inside"].map(|id|
            dom.get_element_by_id(page.host.page.doc, id).unwrap());
        assert_eq!(page.host.page.pictures.remembered[&outer].skipped, Some(true));
        assert!(!page.host.styles.elements.contains_key(&inner));
        assert_eq!(eval(&mut page, "getComputedStyle(inside).fontSize"), "24px");
        page.host.page.dom.set_attr(space, "style", "height:0");
        page.advance_time(std::time::Duration::from_millis(16), true, &mut FixedTextMeasurer);
        assert_eq!(page.host.page.pictures.remembered[&outer].skipped, Some(false));
        assert!(page.host.styles.elements.contains_key(&inner));
        assert!(page.paint_tree().find(crate::tree_build::layout_id(inner)).is_some());
    }

    #[test]
    fn typing_on_a_large_page_only_reflows_the_edited_block() {
        let mut page = PageSession::with_transport(Size::new(1200., 300.), RuntimeConfig::default(), MockTransport::default());
        let html = format!("<!doctype html><style>body{{margin:0}}div{{height:20px;white-space:nowrap}}</style>\
            <div id=edit>x</div>{}", "<div>unchanged</div>".repeat(25_000));
        page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(), html }, &mut FixedTextMeasurer);
        page.host.flush_layout(&mut FixedTextMeasurer);
        let dom = &page.host.page.dom;
        let total = dom.node_count();
        assert!(total >= 50_000);
        let edit = dom.get_element_by_id(page.host.page.doc, "edit").unwrap();
        let text = dom.first_child(edit).unwrap();
        let initial = page.render_work().boxes_laid_out;
        let full = page.host.page.full_restyles;
        crate::tree_build::LAYOUT_ELEMENTS.set(0);
        for _ in 0..100 {
            page.host.page.dom.append_character_data(text, "a");
            page.host.flush_layout(&mut FixedTextMeasurer);
        }
        let boxes_laid_out = page.render_work().boxes_laid_out - initial;
        let touched = crate::tree_build::LAYOUT_ELEMENTS.take();
        eprintln!("typing total_nodes={total} relayout_nodes_touched={touched} boxes_including_wrappers={boxes_laid_out}");
        assert_eq!(page.host.page.full_restyles, full);
        assert!((100..200).contains(&touched));
        assert!((100..=200).contains(&boxes_laid_out));
        let boxes = |p: &PageSession| {
            let t = p.paint_tree();
            (t.content_size, t.nodes.iter().filter_map(|n| Some((n.id?, n.border_box, n.content_box, n.overflow_rect,
                n.lines.iter().map(|line| line.rect).collect::<Vec<_>>()))).collect::<Vec<_>>())
        };
        let incremental = boxes(&page);
        page.host.dirty.style = true;
        page.host.dirty.layout = true;
        page.host.flush_layout(&mut FixedTextMeasurer);
        assert!(incremental == boxes(&page), "local and full geometry must agree");
    }

    #[test]
    fn appending_styles_indexes_only_the_tail_and_reuses_parsed_sheets() {
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), MockTransport::default());
        page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(),
            html: "<style id=first>p{width:7px}</style><p id=target></p>".into() }, &mut FixedTextMeasurer);
        let root = page.host.page.sheets.slots[0].sheet.clone().unwrap();
        let builds = page.host.page.engine_builds;
        let count = page.host.engine.rule_set().len();
        assert_eq!(eval(&mut page, r#"
            const width = () => getComputedStyle(target).width;
            function append(text) {
                const s = document.createElement('style');
                s.textContent = text;
                document.head.append(s);
                return width();
            }
            const widths = [];
            for (let i=10; i<20; ++i) widths.push(append('p{width:'+i+'px}'));
            widths.push(append(first.textContent));
            widths.join()
        "#), "10px,11px,12px,13px,14px,15px,16px,17px,18px,19px,7px");
        let p = &page.host.page;
        assert_eq!(p.engine_builds, builds);
        assert_eq!(page.host.engine.rule_set().len(), count + 11);
        assert_eq!(p.inline_sheets.len(), 11);
        assert!(Arc::ptr_eq(&root, p.sheets.slots[11].sheet.as_ref().unwrap()));
        assert_eq!(eval(&mut page, "first.remove(); width()"), "7px");
        assert!(page.host.page.engine_builds > builds);
        assert!(Arc::ptr_eq(&root, page.host.page.sheets.slots[10].sheet.as_ref().unwrap()));
    }

    #[test]
    fn editing_removing_and_disabling_sheets_updates_the_cascade() {
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), MockTransport::default());
        page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(),
            html: "<style id=first>#target{width:31px}</style><style>p{width:12px}</style><p id=target></p>".into() },
            &mut FixedTextMeasurer);
        assert_eq!(eval(&mut page, r#"
            const width = () => getComputedStyle(target).width, sheet = document.styleSheets[0];
            sheet.disabled = true;
            const values = [sheet.disabled, width(), sheet.type];
            first.textContent = '#target{width:42px}';
            values.push(width());
            sheet.disabled = false;
            values.push(sheet.disabled, width());
            first.textContent = '#target{width:53px}';
            values.push(width());
            first.remove();
            values.push(width());
            values.join()
        "#), "true,12px,text/css,12px,false,42px,53px,12px");
        assert_eq!(page.host.page.inline_sheets.len(), 1);
        assert_eq!(eval(&mut page, r#"
            const adopted = new CSSStyleSheet({disabled:true});
            adopted.replaceSync('p{width:65px}');
            document.adoptedStyleSheets = [adopted];
            const initial = width();
            adopted.disabled = false;
            const extra = document.createElement('style');
            extra.textContent = 'p{width:27px}';
            document.head.append(extra);
            const enabled = width();
            adopted.disabled = true;
            [initial,enabled,width()].join()
        "#), "12px,65px,27px");
    }

    #[test]
    fn shadow_sheet_flags_follow_the_owner_and_adoption() {
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), MockTransport::default());
        page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(),
            html: "<div id=host></div>".into() }, &mut FixedTextMeasurer);
        assert_eq!(eval(&mut page, r#"
            const root = host.attachShadow({mode:'open'});
            root.innerHTML = '<style>p{width:7px}</style><style>p{width:12px}</style><p></p>';
            const width = () => getComputedStyle(root.querySelector('p')).width;
            const local = root.querySelectorAll('style')[1].sheet;
            const adopted = new CSSStyleSheet();
            adopted.replaceSync('p{width:23px}');
            root.adoptedStyleSheets = [adopted];
            const seen = [width()];
            adopted.disabled = true;
            seen.push(width());
            local.disabled = true;
            seen.push(width());
            local.disabled = false;
            seen.push(width());
            adopted.disabled = false;
            seen.push(width());
            seen.join()
        "#), "23px,12px,7px,12px,23px");
    }

    #[test]
    fn import_chain_beyond_four_stops_on_a_cycle() {
        let mut transport = MockTransport::default();
        for i in 0..8 {
            let url = makepad_web_net::Url::parse(&format!("https://example.test/{i}.css")).unwrap();
            let next = if i == 7 { 0 } else { i + 1 };
            let css = format!("@import '{next}.css'; p{{width:{}px}}", 20 + i);
            let mut response = makepad_web_net::RawHttpResponse::new(200, css.into_bytes());
            response.headers.push(("Content-Type".into(), "text/css".into()));
            transport.insert("GET", &url, response);
        }
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), transport);
        page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(),
            html: "<link rel=stylesheet href=0.css><p id=target></p>".into() }, &mut FixedTextMeasurer);
        page.poll_until_idle(&mut FixedTextMeasurer, std::time::Duration::from_secs(1));
        let sheet = page.host.page.sheets.slots[0].sheet.as_ref().unwrap();
        assert_eq!(sheet.rules.len(), 8);
        assert_eq!(eval(&mut page, "getComputedStyle(target).width"), "20px");
    }

    #[test]
    fn external_sheet_keeps_its_parsed_rules_and_referrer_across_rebuilds() {
        let mut transport = MockTransport::default();
        let url = makepad_web_net::Url::parse("https://example.test/css/main.css").unwrap();
        let mut response = makepad_web_net::RawHttpResponse::new(200, b"p{width:25px} .unused{background:url(a.png)}".to_vec());
        response.headers.push(("Content-Type".into(), "text/css".into()));
        transport.insert("GET", &url, response);
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), transport);
        page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(),
            html: "<style>p{width:7px}</style><link rel=stylesheet href=css/main.css><p id=target></p>".into() },
            &mut FixedTextMeasurer);
        page.poll_until_idle(&mut FixedTextMeasurer, std::time::Duration::from_secs(1));
        let sheet = page.host.page.sheets.slots[1].sheet.clone().unwrap();
        assert_eq!(eval(&mut page, r#"
            const link = document.styleSheets[1], width = () => getComputedStyle(target).width;
            const initial = width();
            link.disabled = true;
            const off = width();
            link.disabled = false;
            [initial,off,width()].join()
        "#), "25px,7px,25px");
        let p = &page.host.page;
        assert!(Arc::ptr_eq(&sheet, p.sheets.slots[1].sheet.as_ref().unwrap()));
        assert_eq!(p.sheet_url_referrers.document["https://example.test/css/a.png"].to_string(), url.to_string());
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
            super::Source::Inline(css) => css.to_string(),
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
        assert_eq!(h.shadow.shadow_style_sources.values().flat_map(|trees| trees.values()).next().map(Vec::len), Some(1));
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

    /// Edits that touch pictures and inline styles only, in a document and a shadow tree full of
    /// other elements: each costs no walk and leaves the tables as a walk would.
    #[test]
    fn picture_and_inline_style_changes_take_no_walk_and_agree_with_one() {
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), MockTransport::default());
        let html = format!("<!doctype html><svg id=s1></svg><div id=a>{}</div><svg id=s2></svg><picture id=pic><source id=src srcset=one.png>\
            <img id=i1 src=fallback.png></picture><div id=b></div><div id=host></div>", "<p>text</p>".repeat(1000));
        page.handle_command(PageCommand::LoadHtml { base_url: "https://a.test/".into(), html }, &mut FixedTextMeasurer);
        eval(&mut page, "const el = (t, ns) => ns ? document.createElementNS('http://www.w3.org/2000/svg', t) : document.createElement(t);
            const sr = host.attachShadow({mode:'open'}); sr.innerHTML = '<p>x</p><svg></svg><p>y</p>'; const kept = b; document.body.offsetHeight");
        let tables = |page: &PageSession| {
            let p = &page.host.page;
            let mut images: Vec<_> = p.pictures.images.iter().map(|(&n, &i)| (n, i)).collect();
            images.sort();
            (images, p.inline_svg_nodes.clone(), p.traits.viewport, p.traits.font_units)
        };
        for edit in [
            "const img = el('img'); img.src = 'a.png'; b.append(img)",
            "new Image().src = 'detached.png'",
            "b.firstChild.src = 'b.png'",
            "b.firstChild.width = 20",
            "const s = el('svg', 1); s.append(el('svg', 1)); b.prepend(s)",
            "const s = el('svg', 1), i = el('image', 1); i.setAttribute('href', 'c.png'); s.append(i); document.body.prepend(s)",
            "document.querySelector('image').setAttribute('href', 'd.png')",
            "a.append(el('svg', 1), el('img'))",
            "src.srcset = 'two.png'",
            "src.remove()",
            "const s = el('source'); s.srcset = 'three.png'; pic.prepend(s)",
            "pic.append(el('img')); pic.lastChild.src = 'late.png'",
            "s1.replaceWith(s2)",
            "const i = el('input'); i.src = 'e.png'; b.append(i)",
            "b.lastChild.type = 'image'",
            "b.lastChild.type = 'text'",
            "const v = el('video'); v.poster = 'p.png'; b.append(v)",
            "sr.prepend(el('svg', 1)); sr.append(el('svg', 1)); sr.children[2].after(el('svg', 1))",
            "const i = el('img'); i.src = 'shadow.png'; sr.append(i)",
            "sr.querySelector('svg').remove()",
            "a.style.width = '3em'",
            "a.append(Object.assign(el('img'), { src: 'f.png', style: 'width:5ch' }))",
            "a.style.width = '50vw'",
            "kept.remove()",
            "document.body.append(kept)",
            "pic.replaceChildren()",
        ] {
            let walks = page.host.page.reconcile_walks;
            assert_eq!(eval(&mut page, &format!("{{ {edit}; document.body.offsetHeight; }} 1")), "1", "{edit}");
            assert_eq!(page.host.page.reconcile_walks, walks, "{edit}: no walk");
            let found = tables(&page);
            page.host.page.generation = None;
            page.host.reconcile_dom();
            assert_eq!(found, tables(&page), "{edit}: a walk finds the same");
        }
        assert!(page.host.page.traits.viewport && page.host.page.traits.font_units, "units of inline styles are seen");
    }

    /// Components with a tree, a sheet and pictures of their own cost no walk over the page they
    /// come to, move in and leave, and leave the tables as a walk would. One that comes or goes
    /// restyles the page where it stands, unless it brings a frame.
    #[test]
    fn shadow_tree_changes_take_no_walk_and_agree_with_one() {
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), MockTransport::default());
        let html = format!("<!doctype html><div id=a>{}</div><div id=b></div>", "<p>text</p>".repeat(1000));
        page.handle_command(PageCommand::LoadHtml { base_url: "https://a.test/".into(), html }, &mut FixedTextMeasurer);
        eval(&mut page, "const sheet = css => Object.assign(document.createElement('style'), { textContent: css });
            const card = (css, ...inner) => {
                const host = document.createElement('div'), sr = host.attachShadow({ mode: 'open' });
                sr.innerHTML = '<em>x</em><img src=a.png><svg></svg>';
                sr.append(sheet(css), ...inner);
                return host;
            };
            const colour = host => getComputedStyle(host.shadowRoot.querySelector('em')).color;
            let one, two, outer; document.body.offsetHeight");
        let tables = |page: &PageSession| {
            let (p, shadow) = (&page.host.page, &page.host.shadow);
            let mut images: Vec<_> = p.pictures.images.iter().map(|(&n, &i)| (n, i)).collect();
            images.sort();
            let mut svgs = p.inline_svg_nodes.clone();
            svgs.sort();
            let mut sources: Vec<_> = shadow.shadow_style_sources[&p.doc].iter().map(|(&n, texts)| (n, texts.clone())).collect();
            sources.sort();
            let mut loads: Vec<_> = shadow.linked_specs.iter().map(|(&n, sheets)| (n, sheets.len())).collect();
            loads.sort();
            (images, svgs, sources, loads, page.host.frames.discovered.len(), p.traits.viewport)
        };
        for (edit, shown, local) in [
            ("one = card('em{color:rgb(1,1,1)}'); b.append(one); colour(one)", "rgb(1, 1, 1)", true),
            ("two = card('em{color:rgb(2,2,2)}'); outer = card('em{color:rgb(3,3,3)}', two); b.prepend(outer); \
                colour(two) + colour(outer)", "rgb(2, 2, 2)rgb(3, 3, 3)", true),
            ("a.append(outer); colour(two)", "rgb(2, 2, 2)", true),
            ("outer.shadowRoot.append(one); colour(one)", "rgb(1, 1, 1)", true),
            ("one.shadowRoot.append(document.createElement('iframe')); colour(one)", "rgb(1, 1, 1)", false),
            ("two.shadowRoot.append(sheet('em{color:rgb(4,4,4)}')); colour(two)", "rgb(4, 4, 4)", false),
            ("two.shadowRoot.lastChild.firstChild.data = 'em{color:rgb(5,5,5);width:1vw}'; colour(two)", "rgb(5, 5, 5)", false),
            ("two.shadowRoot.lastChild.remove(); colour(two)", "rgb(2, 2, 2)", false),
            ("two.shadowRoot.append(sheet('@import \"b.css\";')); 1", "1", false),
            ("two.remove(); colour(one)", "rgb(1, 1, 1)", false),
            ("two.shadowRoot.lastChild.remove(); two.shadowRoot.append(sheet('em{color:rgb(6,6,6)}')); 1", "1", true),
            ("b.append(two); colour(two)", "rgb(6, 6, 6)", true),
            ("outer.remove(); outer.shadowRoot.innerHTML = '<em>y</em>'; b.append(outer); colour(outer)", "rgb(0, 0, 0)", false),
            ("outer.remove(); colour(two)", "rgb(6, 6, 6)", true),
            ("b.replaceChildren(); 1", "1", true),
        ] {
            // What the last walk left to do is not this edit's.
            eval(&mut page, "document.body.offsetHeight");
            let (walks, full) = (page.host.page.reconcile_walks, page.host.page.full_restyles);
            assert_eq!(eval(&mut page, &format!("{{ {edit} }}")), shown, "{edit}");
            eval(&mut page, "document.body.offsetHeight");
            // The document a new frame comes with takes one.
            let for_frame = u64::from(edit.contains("iframe"));
            assert_eq!(page.host.page.reconcile_walks, walks + for_frame, "{edit}: no walk");
            if local { assert_eq!(page.host.page.full_restyles, full, "{edit}: restyled in full"); }
            let found = tables(&page);
            page.host.page.generation = None;
            page.host.reconcile_dom();
            assert_eq!(found, tables(&page), "{edit}: a walk finds the same");
        }
        let (p, shadow) = (&page.host.page, &page.host.shadow);
        assert!(p.pictures.images.is_empty() && p.inline_svg_nodes.is_empty() && shadow.shadow_style_sources[&p.doc].is_empty());
    }

    /// A component's style put before the others, or beside an adopted sheet, changes the order of
    /// the rules alone: every other sheet keeps the rules parsed for it.
    #[test]
    fn styles_put_in_front_reuse_every_parsed_sheet_and_keep_the_cascade() {
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), MockTransport::default());
        let styles: String = (0..60).map(|i| format!("<style>p{{width:{}px}} .c{i}{{color:red}}</style>", 100 + i)).collect();
        page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(),
            html: format!("<!doctype html><head>{styles}</head><p id=target></p>") }, &mut FixedTextMeasurer);
        let parsed = |page: &PageSession| page.host.page.sheets.roots.iter()
            .map(|&root| page.host.page.sheets.slots[root].sheet.clone().unwrap()).collect::<Vec<_>>();
        let before = parsed(&page);
        assert_eq!(eval(&mut page, "const width = () => getComputedStyle(target).width, add = (css, at) => { const s = document.createElement('style');
            s.textContent = css; document.head.insertBefore(s, at); return width() }; width()"), "159px");
        // First, in the middle and last, each against what the order says.
        assert_eq!(eval(&mut page, "add('p{width:1px;height:9px}', document.head.firstChild) + getComputedStyle(target).height"), "159px9px");
        assert_eq!(eval(&mut page, "add('p{width:2px;height:8px}', document.head.children[30]) + getComputedStyle(target).height"), "159px8px");
        assert_eq!(eval(&mut page, "add('p{width:3px}', null)"), "3px");
        let after = parsed(&page);
        assert_eq!(after.len(), 63);
        assert!(before.iter().all(|sheet| after.iter().any(|kept| Arc::ptr_eq(sheet, kept))), "no sheet is parsed again");
        // Adopted sheets stay behind whatever the document adds.
        assert_eq!(eval(&mut page, "const adopted = new CSSStyleSheet; adopted.replaceSync('p{width:4px}');
            document.adoptedStyleSheets = [adopted]; [width(), add('p{width:5px}', null), add('p{width:6px}', document.head.firstChild)].join()"),
            "4px,4px,4px");
        assert_eq!(eval(&mut page, "document.adoptedStyleSheets = []; width()"), "5px");
        let last = parsed(&page);
        assert!(after.iter().all(|sheet| last.iter().any(|kept| Arc::ptr_eq(sheet, kept))));
    }

    /// Shadow trees that load sheets: one that comes, changes or goes leaves the engines of the
    /// document and of the other trees alone.
    #[test]
    fn a_loading_shadow_tree_rebuilds_its_own_engine_only() {
        let mut transport = MockTransport::default();
        for (name, css) in [("a", "p{width:11px}"), ("b", "p{width:22px}"), ("late", "p{width:33px}")] {
            let mut response = makepad_web_net::RawHttpResponse::new(200, css.as_bytes().to_vec());
            response.headers.push(("Content-Type".into(), "text/css".into()));
            transport.insert("GET", &makepad_web_net::Url::parse(&format!("https://example.test/{name}.css")).unwrap(), response);
        }
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), transport);
        page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(),
            html: "<!doctype html><style>p{width:7px} @font-face{font-family:f;src:local(f)}</style><p id=target></p><div id=one></div><div id=two></div>".into() },
            &mut FixedTextMeasurer);
        let idle = |page: &mut PageSession| { page.poll_until_idle(&mut FixedTextMeasurer, std::time::Duration::from_secs(2)); };
        eval(&mut page, "const width = n => getComputedStyle(n.shadowRoot ? n.shadowRoot.querySelector('p') : n).width,
            load = (host, name) => { (host.shadowRoot ?? host.attachShadow({mode:'open'})).innerHTML = `<link rel=stylesheet href=${name}.css><p></p>` };
            load(one, 'a'); document.body.offsetHeight");
        idle(&mut page);
        assert_eq!(eval(&mut page, "[target, one].map(width).join()"), "7px,11px");
        let builds = page.host.page.engine_builds;
        let one = page.host.page.dom.get_element_by_id(page.host.page.doc, "one").and_then(|n| page.host.page.dom.shadow_root(n)).unwrap();
        let sheet = page.host.shadow.linked_sheets[&one][0].clone();
        let build = page.host.shadow.shadow_engines.build_of(&one);
        eval(&mut page, "load(two, 'b'); document.body.offsetHeight");
        idle(&mut page);
        assert_eq!(eval(&mut page, "[target, one, two].map(width).join()"), "7px,11px,22px");
        eval(&mut page, "load(two, 'late'); document.body.offsetHeight");
        idle(&mut page);
        assert_eq!(eval(&mut page, "[target, one, two].map(width).join()"), "7px,11px,33px");
        assert_eq!(eval(&mut page, "two.shadowRoot.querySelector('link').remove(); two.style.width = '44px'; [target, one, two].map(width).join()"), "7px,11px,44px");
        assert_eq!(page.host.page.engine_builds, builds, "the document's rules are what they were");
        assert!(Arc::ptr_eq(&sheet, &page.host.shadow.linked_sheets[&one][0]));
        assert!(Arc::ptr_eq(&build, &page.host.shadow.shadow_engines.build_of(&one)), "the other tree keeps its engine");
        // The document's own changes still reach it.
        assert_eq!(eval(&mut page, "document.querySelector('style').textContent = 'p{width:8px}'; [target, one].map(width).join()"), "8px,11px");
        assert!(page.host.page.engine_builds > builds);
    }

    /// What a shadow tree's sheet gave the document goes with it: its faces, the referrer of its
    /// URLs and its slot.
    #[test]
    fn a_shadow_sheet_that_goes_takes_its_faces_and_referrers_along() {
        let mut transport = MockTransport::default();
        let css = makepad_web_net::Url::parse("https://example.test/css/s.css").unwrap();
        let mut response = makepad_web_net::RawHttpResponse::new(200,
            b"@font-face{font-family:g;src:local(none)} p{width:11px} .unused{background:url(/i.png)}".to_vec());
        response.headers.push(("Content-Type".into(), "text/css".into()));
        transport.insert("GET", &css, response);
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), transport);
        page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(),
            html: "<!doctype html><p id=target></p><div id=one></div><div id=two></div>".into() }, &mut FixedTextMeasurer);
        let idle = |page: &mut PageSession| { page.poll_until_idle(&mut FixedTextMeasurer, std::time::Duration::from_secs(2)); };
        eval(&mut page, "var faces = [], link = host => host.shadowRoot.querySelector('link'), width = host => getComputedStyle(host.shadowRoot.querySelector('p')).width,
            load = host => { (host.shadowRoot ?? host.attachShadow({mode:'open'})).innerHTML = '<link rel=stylesheet href=/css/s.css><p></p>' },
            left = () => document.fonts.size + ':' + faces.filter(f => document.fonts.has(f)).length;
            load(one); load(two); document.body.offsetHeight");
        idle(&mut page);
        assert_eq!(eval(&mut page, "faces = [...document.fonts]; [width(one), width(two), left()].join()"), "11px,11px,2:2");
        let referrer = |page: &PageSession| page.host.page.sheet_url_referrers.get("https://example.test/i.png").cloned();
        assert_eq!(referrer(&page), Some(css.clone()));

        // Its media changes over and over: each time the sheet loads again, in a slot it gives back.
        let slots = page.host.page.sheets.slots.len();
        for i in 0..50 {
            let (media, width) = [("print", "284px"), ("all", "11px")][i % 2];
            assert_eq!(eval(&mut page, &format!("link(one).media = '{media}'; width(one)")), width);
        }
        assert_eq!(page.host.page.sheets.slots.len(), slots);

        // Nor do requests that fail keep theirs.
        for i in 0..5 {
            eval(&mut page, &format!("link(one).href = '/css/none{i}.css'; width(one)"));
            idle(&mut page);
        }
        eval(&mut page, "link(one).href = '/css/s.css'; width(one)");
        idle(&mut page);
        assert!(page.host.page.sheets.slots.len() <= slots);

        // Elements that go without a shadow tree cost no look at the referrers.
        let (scans, walks) = (page.host.page.sheet_url_referrers.scans, page.host.reap_full_walks);
        eval(&mut page, "document.body.insertAdjacentHTML('beforeend', '<i></i><i></i>'); document.querySelectorAll('i').length");
        let nodes = page.host.page.dom.node_count();
        eval(&mut page, "document.body.lastChild.remove(); document.body.lastChild.remove(); 0");
        page.collect_garbage();
        page.host.reap_detached_dom_force();
        assert!(page.host.reap_full_walks > walks && page.host.page.dom.node_count() < nodes, "they were freed");
        assert_eq!(page.host.page.sheet_url_referrers.scans, scans);

        // The link goes, then the host of the other tree.
        assert_eq!(eval(&mut page, "faces = [...document.fonts]; link(one).remove(); left()"), "1:1");
        assert_eq!(referrer(&page), Some(css), "the other tree still names it");
        assert_eq!(eval(&mut page, "two.remove(); left()"), "0:0");
        assert_eq!(referrer(&page), None);
        // The document asks for the same picture on its own account.
        eval(&mut page, "target.style.background = 'url(/i.png)'; target.offsetWidth");
        idle(&mut page);
        let asked: Vec<_> = page.host.page.image_keys.keys().filter(|key| key.1 == "https://example.test/i.png").collect();
        assert!(asked.len() == 1 && asked[0].3.is_empty(), "{asked:?}");
    }
}
