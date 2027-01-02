#![forbid(unsafe_code)]
use crate::fetch_worker::{NavFetchJob, ResourceKind};
use crate::js_host::{HostAction, WebHost};
use crate::relayout_local::SizeQuery;
use crate::session::{about_blank, ResizeDamage};
use crate::session_ext::CorsSetting;
use crate::style_parallel::{compute_styles_with_table_hints, SizeChange};
use crate::tree_build::{build_layout_input, layout_id, presentational_hints, BuildContext, TableHints, ContainerBox, CssTraits, ImageState, Pictures, Sheets};
use makepad_compact_str::CompactStr;
use makepad_web_css::{BackgroundImage, Display, FastMap, RuleOriginKind, Stylesheet, ViewportCtx};
use makepad_web_dom::{Dom, HtmlParser, Namespace, NodeId};
use makepad_web_layout::{compute_layout_reusing, LayoutFragCache, LayoutNodeId, LayoutProfile, LayoutWork, PaintableTree, PrevLayout, Reuse};
use makepad_web_net::{
    compute_referrer, CrossOriginEmbedderPolicy, CrossOriginOpenerPolicy, CrossOriginResourcePolicy,
    CspFrameAncestors, NetTiming, Origin, ReferrerPolicy, Url, XFrameOptions,
};
use makepad_web_types::{FixedTextMeasurer, FontMetrics, FontSpec, Point, Size, TextMeasurer};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

#[path = "page_reconcile.rs"]
mod page_reconcile;
#[path = "page_fe_image.rs"]
pub(crate) mod fe_image;
#[path = "page_css_urls.rs"]
pub(crate) mod css_urls;
#[path = "page_frame_view.rs"]
pub(crate) mod frame_view;
#[path = "print.rs"]
pub(crate) mod print;
use page_reconcile::{ParsedSheet, SheetSpec};
pub(crate) use page_reconcile::{sheet_key, ExternalSheet};

/// The `scroll-state()` of containers, read after layout and after scrolling once every snap
/// container is at rest; a state that changed restyles the document.
mod scroll_state {
    use crate::dom_adapter::DomElement;
    use crate::js_host::WebHost;
    use crate::tree_build::dom_node;
    use makepad_web_css::{scroll_state_key, ScrollState, EDGE_BOTTOM, EDGE_LEFT, EDGE_RIGHT, EDGE_TOP};
    use makepad_web_layout::LayoutNodeId;
    use makepad_web_types::Point;
    use std::collections::HashMap;
    use std::sync::Arc;

    /// Restyles one flush may run for states that change each other; what is still
    /// moving after that is read again by the next flush.
    pub(super) const PASSES: usize = 3;

    #[derive(Default)]
    pub(crate) struct Tracking {
        /// The boxes whose state follows scrolling, and what each snap container is snapped to.
        pub(crate) snapping: crate::scroll_snap::Snapping,
        pub(crate) anchoring: crate::scroll_anchor::Anchoring,
        /// The states the style engines answer queries from.
        pub(crate) states: Arc<HashMap<u64, ScrollState>>,
        /// Where each scroll-state container was last scrolled to, and which way it got there.
        seen: HashMap<LayoutNodeId, (Point, u8)>,
    }

    impl WebHost {
        /// Snaps and reads the scroll states; true when a restyle is now due.
        pub(super) fn sync_scroll_state(&mut self, laid_out: bool) -> bool {
            if laid_out { self.follow_anchors(); }
            self.sync_snapping(laid_out);
            let tracking = &mut self.page.scroll_state;
            if tracking.snapping.watch.containers.is_empty() && tracking.states.is_empty() { return false; }
            let watch = std::mem::take(&mut tracking.snapping.watch);
            let mut states = HashMap::new();
            for &id in &watch.containers {
                let Some(node) = dom_node(id, &self.owners) else { continue };
                if self.page.dom.element_data(node).is_none() { continue; }
                let Some(index) = self.paint_tree.index_of(id) else { continue };
                let mut state = self.paint_tree.scroll_state(&watch, id);
                let at = if index == 0 { self.paint_tree.viewport_scroll } else { self.paint_tree.nodes[index].scroll_offset };
                let seen = self.page.scroll_state.seen.entry(id).or_insert((at, 0));
                let (dx, dy) = (at.x - seen.0.x, at.y - seen.0.y);
                // Each axis keeps its direction until it is scrolled again.
                for (delta, back, forth) in [(dx, EDGE_LEFT, EDGE_RIGHT), (dy, EDGE_TOP, EDGE_BOTTOM)] {
                    if delta != 0.0 {
                        seen.1 = seen.1 & !(back | forth) | if delta < 0.0 { back } else { forth };
                    }
                }
                seen.0 = at;
                state.scrolled = seen.1;
                if state != ScrollState::default() {
                    states.insert(scroll_state_key(DomElement::scoped(&self.page.dom, node)), state);
                }
            }
            self.page.scroll_state.snapping.watch = watch;
            if *self.page.scroll_state.states == states {
                return false;
            }
            let states = Arc::new(states);
            self.page.scroll_state.states = states.clone();
            self.engine.set_scroll_states(states.clone());
            for engine in self.shadow.shadow_engines.values_mut() {
                engine.set_scroll_states(states.clone());
            }
            self.dirty.style = true;
            true
        }

        /// Takes the current offset of `port` as where its `scrolled` direction is measured
        /// from: the move that led there was absolute (CSS Conditional 5 §6.3).
        pub(crate) fn rebase_scrolled(&mut self, port: Option<LayoutNodeId>) {
            let tree = &self.paint_tree;
            let found = match port {
                Some(id) => tree.find(id).map(|n| (id, n.scroll_offset)),
                None => tree.nodes.first().and_then(|n| n.id).map(|id| (id, tree.viewport_scroll)),
            };
            let Some((id, at)) = found else { return };
            self.page.scroll_state.seen.entry(id).or_insert((at, 0)).0 = at;
        }

        /// [`Self::rebase_scrolled`] when `from` was already where the direction was measured
        /// from: the snap that follows a scroll is no more relative than the scroll was.
        pub(crate) fn rebase_scrolled_from(&mut self, port: Option<LayoutNodeId>, from: Point) {
            let container = port.or_else(|| self.paint_tree.nodes.first().and_then(|n| n.id));
            if container.and_then(|id| self.page.scroll_state.seen.get(&id)).is_some_and(|s| s.0 == from) { self.rebase_scrolled(port); }
        }
    }
}

/// A form submission asked for by script (`form.submit()`, `requestSubmit()`,
/// `click()`), carried out once the script's turn is over.
pub(crate) struct PendingFormSubmit {
    pub form: NodeId,
    pub submitter: Option<NodeId>,
    pub entries: crate::form_entries::EntryList,
    /// Whether the call came from inside a user event, read when it was made.
    pub user_activated: bool,
}

impl PendingFormSubmit {
    /// Plans this submission, in place of an earlier one of the same form.
    pub(crate) fn plan(self, pending: &mut Vec<Self>) {
        pending.retain(|other| other.form != self.form);
        pending.push(self);
    }
}

/// What the response of a document says about the document it makes.
#[derive(Default)]
pub(crate) struct DocMeta {
    pub nav_timing: Option<(NetTiming, u8)>,
    pub referrer: Option<String>,
    pub referrer_policy: ReferrerPolicy,
    pub charset_name: &'static str,
    /// An `application/xhtml+xml` response: the XML parser reads it.
    pub xhtml: bool,
    /// The language the HTTP `Content-Language` header gives the document.
    pub content_language: Option<String>,
    pub last_modified: Option<f64>,
    pub x_frame_options: XFrameOptions,
    pub frame_ancestors: CspFrameAncestors,
    pub coop: CrossOriginOpenerPolicy,
    pub coep: CrossOriginEmbedderPolicy,
    pub corp: Option<CrossOriginResourcePolicy>,
    pub csp: crate::doc_policy::Csp,
    /// What the response's `Origin-Agent-Cluster` asks for.
    pub origin_agent_cluster: Option<bool>,
}

impl DocMeta {
    /// `document.referrer` from the referring URL and policy, the policy of the
    /// response's last valid `Referrer-Policy`, and the document decoder's encoding.
    pub(crate) fn from_response(headers: &[(CompactStr, CompactStr)], charset: crate::charset::Charset, content_type: Option<&str>,
        referrer: Option<&Url>, referring_policy: ReferrerPolicy, url: &Url) -> Self {
        let referrer_policy = headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("referrer-policy"))
            .filter_map(|(_, v)| ReferrerPolicy::parse_header(v)).last().unwrap_or_default();
        let charset_name = charset.name();
        let xhtml = content_type.and_then(|ct| ct.split(';').next())
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/xhtml+xml"));
        Self { xhtml, nav_timing: None, referrer: referrer.and_then(|r| compute_referrer(r, url, referring_policy)), referrer_policy, charset_name,
            content_language: headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-language"))
                .and_then(|(_, v)| crate::dom_adapter::single_language(v)),
            last_modified: headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("last-modified"))
                .and_then(|(_, v)| crate::documents::last_modified(v)),
            x_frame_options: XFrameOptions::from_headers(headers),
            frame_ancestors: CspFrameAncestors::from_headers(headers),
            coop: CrossOriginOpenerPolicy::from_headers(headers, url),
            coep: CrossOriginEmbedderPolicy::from_headers(headers, url),
            corp: CrossOriginResourcePolicy::from_headers(headers),
            csp: crate::doc_policy::Csp::from_headers(headers, url),
            origin_agent_cluster: crate::doc_policy::origin_agent_cluster(headers),
        }
    }
}

/// Network durations and page-clock offsets for this document's navigation.
#[derive(Clone, Copy, Default)]
pub(crate) struct NavTimingMarks {
    pub navigation_start_ms: f64,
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

/// Parser script waiting for a script-blocking style sheet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StyleBlocked { Inline((NodeId, String)), External(u64) }

/// Metadata paired with the current paint tree. Changes accumulate across
/// style-only reads until the next layout consumes them.
pub(crate) struct LayoutReuse {
    pub(crate) cache: LayoutFragCache,
    pub(crate) dirty: HashSet<LayoutNodeId>,
}

/// The document being shown and everything read out of it.
pub(crate) struct Page {
    pub timing: NavTimingMarks,
    pub dom: Dom,
    pub(crate) collection_lists: std::cell::RefCell<crate::collections_js::CollectionLists>,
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
    /// Parser-created styles and stylesheet links that may still block scripts.
    pub parser_sheets: HashSet<NodeId>,
    /// A link can begin blocking only before the body is present. Once
    /// captured, each expectation may be satisfied or canceled, never rearmed.
    pub expected_elements: Option<Vec<(NodeId, String)>>,
    pub render_scripts: HashSet<NodeId>,
    /// True during the parser's own reconciliation before a script.
    pub parser_sheet_turn: bool,
    pub style_blocked: Option<StyleBlocked>,
    /// The external script prepared directly by the parser, excluding document.write.
    pub parser_sheet_script: Option<u64>,
    /// The markup is a navigation's, wherever its response came from: its scripts run in time
    /// slices. Markup a command hands over is parsed when the command returns.
    pub parser_yields: bool,
    pub defer_queue: VecDeque<crate::modules_js::DeferItem>,
    pub async_scripts: HashMap<u64, NodeId>,
    pub ordered_scripts: VecDeque<crate::modules_js::DeferItem>,
    pub written_scripts: VecDeque<crate::scripts::ScriptOptions>,
    pub pending_writes: HashMap<NodeId, String>,
    pub draining_ordered: bool,
    pub non_force_async: HashSet<NodeId>,
    pub script_sources: HashMap<u64, Result<crate::scripts::ExternalScript, String>>,
    pub script_integrity: HashMap<u64, String>,
    pub script_charset: HashMap<u64, String>,
    pub blocking_script: Option<NodeId>,
    pub dom_tasks: VecDeque<crate::events_extra::DomTask>,
    pub doc_write_depth: u8,
    pub doc_write_bytes: usize,
    pub write_truncated: bool,
    pub dom_content_loaded: bool,
    pub generation: Option<u64>,
    /// Existing slots are stale. A pure append only extends `sheet_specs`.
    pub sheets_changed: bool,
    /// The table presentational hints, rebuilt when a mutation touched a hint attribute.
    pub(crate) table_hints: Option<TableHints>,
    /// Full reconciliation walks so far (the O(1) skips are not counted).
    pub reconcile_walks: u64,
    sheet_specs: Vec<SheetSpec>,
    /// Roots already added to the document engine, including empty slots for pending links.
    indexed_roots: usize,
    #[cfg(test)]
    engine_builds: usize,
    #[cfg(test)]
    pub(crate) full_restyles: usize,
    #[cfg(test)]
    pub(crate) full_layouts: usize,
    scope_roots: Vec<(NodeId, Vec<i32>)>,
    pub sheet_cache: HashMap<String, std::sync::Arc<page_reconcile::ExternalSheet>>,
    pub preferred_sheet_set: Option<String>,
    /// Only texts still present in this document, scoped to the current base URL.
    inline_sheets: HashMap<std::sync::Arc<str>, ParsedSheet>,
    pub(crate) requested_css: HashSet<String>,
    pub(crate) image_urls: HashMap<String, usize>,
    /// Keys this document acquired through its CSS picture scan.
    style_pictures: HashSet<String>,
    /// Picture entries by `(initiator origin, URL, CORS mode, request modifiers)`: one fetch
    /// per distinct request.
    pub(crate) image_keys: HashMap<(String, String, u8, String), usize>,
    pub(crate) sheet_url_referrers: UrlReferrers,
    /// The registered properties whose URLs the loaded sheets resolve.
    pub(crate) registered_urls: HashSet<String>,
    /// The cache key of each URL's one in-flight style sheet load: every completion answers
    /// exactly the request it was made for.
    pub(crate) sheet_inflight: HashMap<String, String>,
    /// Style sheet loads of a URL with other request modifiers, waiting for its in-flight one.
    pub(crate) sheet_queue: HashMap<String, VecDeque<page_reconcile::SheetLoad>>,
    /// The document and CORS mode each picture entry is fetched for.
    pub(crate) image_meta: HashMap<usize, (NodeId, CorsSetting)>,
    /// Scroll-state containers and snap targets, and what was last read from them.
    pub(crate) scroll_state: scroll_state::Tracking,
    pub svg_sources: HashMap<NodeId, String>,
    /// Published SVG sources whose `<feImage>` pictures are still loading, as written.
    pub fe_image_pending: HashMap<makepad_web_types::SvgHandle, String>,
    pub inline_svg_nodes: Vec<NodeId>,
    /// The external documents that inline SVG `<use>` elements name, by URL without fragment.
    pub(crate) svg_use_docs: HashMap<String, crate::svg_embed::UseDocument>,
    /// `document.referrer`.
    pub referrer: Option<String>,
    pub referrer_policy: ReferrerPolicy,
    pub coop: CrossOriginOpenerPolicy,
    pub coep: CrossOriginEmbedderPolicy,
    pub charset_name: &'static str,
    /// HTTP `Content-Language` and the `<meta http-equiv>` pragma's language, which wins
    /// (HTML §3.2.6.2): the document language for `:lang()` and the content language.
    pub content_language: Option<String>,
    pub meta_content_language: Option<String>,
    pub pending_form_submits: Vec<PendingFormSubmit>,
    /// Links script clicked that go somewhere other than the top window's own place.
    pub pending_link_clicks: Vec<NodeId>,
    pub pending_refresh: Option<Url>,
    pub meta_refresh_checked: bool,
    /// The `<meta http-equiv="content-security-policy">` elements whose policy is in force: one
    /// counts once it is in the head, and stays when removed.
    pub csp_metas: HashSet<NodeId>,
    /// The markup the document was parsed from, for the DevTools Sources panel.
    pub raw_document_html: Option<std::sync::Arc<str>>,
    pub(crate) local_layout_boxes: std::cell::Cell<usize>,
    pub(crate) layout_work: std::cell::Cell<LayoutWork>,
    pub(crate) work: crate::RenderWorkStats,
    pub(crate) layout_reuse: Option<LayoutReuse>,
    last_layout_passes: usize,
    warned_container_limit: bool,
}

/// The external style sheet each absolute URL a sheet names came from: its referrer.
#[derive(Default)]
pub(crate) struct UrlReferrers {
    /// Those of the document's own sheets, which come first.
    pub document: HashMap<String, Url>,
    /// Those of the shadow trees' sheets, by tree: they go when the tree loads others.
    trees: HashMap<String, BTreeMap<NodeId, Url>>,
    /// How often `drop_trees` went through them.
    #[cfg(test)]
    pub scans: usize,
}

impl UrlReferrers {
    pub fn get(&self, url: &str) -> Option<&Url> {
        self.document.get(url).or_else(|| self.trees.get(url)?.values().next())
    }

    /// Takes `own`, what the sheets of the shadow tree at `root` name.
    pub fn add_tree(&mut self, root: NodeId, own: HashMap<String, Url>) {
        for (url, referrer) in own { self.trees.entry(url).or_default().insert(root, referrer); }
    }

    /// Forgets what the sheets of these shadow trees named. Costs a look at each URL a tree names,
    /// unless there are no `roots`.
    pub fn drop_trees<'a>(&mut self, roots: impl Iterator<Item = &'a NodeId> + Clone) {
        if roots.clone().next().is_none() { return; }
        #[cfg(test)]
        { self.scans += 1; }
        self.trees.retain(|_, by_tree| {
            for root in roots.clone() { by_tree.remove(root); }
            !by_tree.is_empty()
        });
    }
}

impl Page {
    /// Nothing of the last layout is a start for the next one.
    pub(crate) fn forget_layout(&mut self) {
        self.layout_reuse = None;
    }

    pub(crate) fn note_layout_changes(&mut self, nodes: impl Iterator<Item = NodeId>) {
        if let Some(reuse) = &mut self.layout_reuse {
            reuse.dirty.extend(nodes.map(layout_id));
        }
    }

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
            collection_lists: Default::default(),
            origin: url.origin(),
            is_file: url.scheme() == "file",
            base,
            url,
            hints,
            sheets: Sheets::default(),
            traits: CssTraits::default(),
            pictures: Pictures::default(),
            parser_sheets: HashSet::new(), parser_sheet_turn: false, style_blocked: None, parser_sheet_script: None, parser_yields: false,
            expected_elements: None, render_scripts: HashSet::new(),
            parser: None, parser_blocked_on: None, blocking_script: None, dom_tasks: VecDeque::new(),
            defer_queue: VecDeque::new(), async_scripts: HashMap::new(), ordered_scripts: VecDeque::new(), written_scripts: VecDeque::new(), pending_writes: HashMap::new(), draining_ordered: false, non_force_async: HashSet::new(), script_sources: HashMap::new(), script_integrity: HashMap::new(), script_charset: HashMap::new(),
            doc_write_depth: 0, doc_write_bytes: 0, write_truncated: false, dom_content_loaded: false,
            generation: None, sheets_changed: true, table_hints: None, reconcile_walks: 0, sheet_specs: vec![], scope_roots: vec![], sheet_cache: HashMap::new(), preferred_sheet_set: None,
            indexed_roots: 0, inline_sheets: HashMap::new(),
            #[cfg(test)]
            engine_builds: 0,
            #[cfg(test)]
            full_restyles: 0,
            #[cfg(test)]
            full_layouts: 0,
            requested_css: HashSet::new(), style_pictures: HashSet::new(), image_urls: HashMap::new(), image_keys: HashMap::new(), sheet_url_referrers: UrlReferrers::default(), registered_urls: HashSet::new(), sheet_inflight: HashMap::new(), sheet_queue: HashMap::new(), image_meta: HashMap::new(), scroll_state: Default::default(), svg_sources: HashMap::new(), fe_image_pending: HashMap::new(), inline_svg_nodes: Vec::new(), svg_use_docs: HashMap::new(),
            referrer: None, referrer_policy: ReferrerPolicy::default(),
            coop: CrossOriginOpenerPolicy::default(), coep: CrossOriginEmbedderPolicy::default(),
            charset_name: "UTF-8",
            content_language: None, meta_content_language: None,
            pending_form_submits: Vec::new(), pending_link_clicks: Vec::new(), pending_refresh: None, meta_refresh_checked: false,
            csp_metas: HashSet::new(),
            local_layout_boxes: Default::default(), layout_work: Default::default(), work: Default::default(),
            raw_document_html: None, layout_reuse: None, last_layout_passes: 0, warned_container_limit: false,
            dom,
            doc,
        }
    }

    pub(crate) fn blank() -> Self {
        let (dom, doc) = Dom::new_document();
        Page::new(dom, doc, about_blank())
    }

    /// True when this top-level document satisfies cross-origin isolation
    /// (trustworthy origin + `COOP: same-origin` + `COEP: require-corp | credentialless`).
    pub(crate) fn cross_origin_isolated(&self) -> bool {
        self.coop == CrossOriginOpenerPolicy::SameOrigin
            && self.coep.is_isolated()
            && (makepad_web_net::is_potentially_trustworthy(&self.url) || self.is_file)
    }

    /// The document language (HTML §3.2.6.2): the pragma's, else the HTTP header's.
    pub(crate) fn document_language(&self) -> Option<&str> {
        self.meta_content_language.as_deref().or(self.content_language.as_deref())
    }

    /// Syncs the effective document language directly onto the document node in `self.dom`.
    pub(crate) fn sync_document_language(&mut self) {
        let lang = self.document_language().map(str::to_owned);
        self.dom.set_document_language(self.doc, lang.as_deref());
    }
}

impl crate::PageSession {
    /// Number of layout passes in the most recent frame or synchronous script layout flush.
    pub fn last_layout_passes(&self) -> usize { self.host.page.last_layout_passes }

    pub fn render_work(&self) -> crate::RenderWorkStats {
        let page = &self.host.page;
        crate::RenderWorkStats { boxes_laid_out: page.work.boxes_laid_out + page.local_layout_boxes.get(), ..page.work }
    }

    /// Cumulative formatting work of the top document's regular and local layouts.
    /// A local layout includes its synthetic wrapper. The in-flow count excludes
    /// wrappers, since they are not document boxes. Worklet layouts are separate.
    pub fn layout_work(&self) -> LayoutWork { self.host.page.layout_work.get() }

    /// Request a full cascade and layout of every document at the next render opportunity.
    #[doc(hidden)]
    pub fn invalidate_render_tree(&mut self) {
        self.host.dirty.style = true;
        for frame in self.host.frames.by_iframe.values_mut() {
            frame.render.dirty_style = true;
            frame.render.dirty_layout = true;
        }
    }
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
        self.page.coop = meta.coop;
        self.page.coep = meta.coep;
        if !meta.charset_name.is_empty() { self.page.charset_name = meta.charset_name; }
        if meta.xhtml {
            self.documents.xml.insert(self.page.doc);
            self.documents.types.insert(self.page.doc, "application/xhtml+xml".into());
        }
        let secure = makepad_web_net::is_potentially_trustworthy(&self.page.url) || self.page.is_file;
        let policy = crate::doc_policy::DocPolicy::new(secure, meta.origin_agent_cluster, meta.csp);
        if !policy.sandbox_flags(None).allows("allow-same-origin") {
            self.page.origin = makepad_web_net::Origin::opaque();
        }
        if let Some(client) = &mut self.config.storage_client {
            client.restrict_to_document(self.config.profile_id.0, &self.page.origin, self.config.embedded_document);
        }
        self.documents.policies.insert(self.page.doc, policy);
        self.settle_agent_cluster(self.page.doc);
        if let Some(at) = meta.last_modified { self.documents.last_modified.insert(self.page.doc, at); }
        self.page.content_language = meta.content_language;
        self.page.sync_document_language();
        self.worker.set_document_context(Some(self.page.url.clone()), meta.referrer_policy, meta.coep);
    }

    /// The `Cross-Origin-Embedder-Policy` active on `doc` (root page or child iframe).
    pub(crate) fn document_coep(&self, doc: NodeId) -> CrossOriginEmbedderPolicy {
        if doc == self.page.doc {
            return self.page.coep;
        }
        self.frames
            .frame_of_doc(doc)
            .and_then(|iframe| self.frames.by_iframe.get(&iframe))
            .map_or(self.page.coep, |f| f.coep)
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
        self.request_image_with(doc, url, cors, Default::default())
    }

    /// The document and CORS mode a queued resource load is made for; `None` drops the load
    /// of a frame style sheet whose document is gone.
    pub(crate) fn resource_initiator(&self, kind: ResourceKind) -> Option<(NodeId, CorsSetting)> {
        match kind {
            ResourceKind::Image { key, .. } =>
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
            allow_file: self.opens_local_files(doc), ..NavFetchJob::browser(url)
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
        crate::paint_worklet::enter(self);
        let timed = self.sub.devtools.start();
        let mut previous = self.page.layout_reuse.take();
        let built = self.with_tagged_filters(|h| build_layout_input(
            h.page.doc,
            BuildContext {
                dom: &h.page.dom,
                styles: &h.styles,
                url: h.active_doc_url(),
                pictures: &h.page.pictures,
                shadow: &h.shadow,
                selected: &h.attrs.option_selected,
                focus: h.input.focus,
                caret: h.input.caret,
                measurer: &mut *measurer,
            },
            previous.as_mut().map(|p| (&h.paint_tree, &mut p.dirty)),
        ));
        self.sub.devtools.lap(timed, |p| &mut p.layout_build_us);
        // Record the formatting contexts actually laid out, including probes.
        let mut profile = (self.sub.devtools.recording && self.frame_view.is_none()).then(LayoutProfile::default);
        self.paint_tree = match &built.root {
            Some(root) if crate::layout_worklet::active(self) => crate::layout_worklet::compute(self, root, measurer, profile.as_mut()),
            Some(root) => {
                // Layout propagates the changed inputs up the actual box ancestry
                // and checks viewport, root font and constraints before reusing.
                let prev = previous.as_ref().map(|p| PrevLayout {
                    tree: &self.paint_tree, cache: &p.cache, dirty_nodes: &p.dirty,
                });
                let (tree, cache, work) = compute_layout_reusing(root, self.viewport, measurer, prev, Reuse::Blocks, profile.as_mut());
                self.record_layout_work(work);
                self.page.layout_reuse = Some(LayoutReuse { cache, dirty: HashSet::new() });
                tree
            }
            None => {
                let mut empty = PaintableTree::default();
                empty.viewport = self.viewport;
                empty
            }
        };
        self.page.work.boxes_laid_out += self.paint_tree.nodes.len();
        self.owners = built.owners;
        self.pseudo_boxes = built.pseudo_boxes;
        self.dirty.detached_owners.clear();
        self.dirty.dead_paint_nodes = 0;
        self.dirty.vertical_shift_edits = 0;
        self.dirty.next_pseudo_id = self.owners.keys().map(|id| id.0).max()
            .map_or(crate::tree_build::PSEUDO_ID_BASE, |m| m.saturating_add(1));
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
        #[cfg(test)]
        { self.page.full_layouts += 1; }
        loop {
            self.layout_pass(measurer);
            self.page.last_layout_passes += 1;
            if self.styles.containers.is_empty() { break; }
            let mut changed = Vec::new();
            for (&node, previous) in &mut self.styles.containers {
                let container = ContainerBox::of(&self.paint_tree, node);
                if container_queries_moved(&self.paint_tree, node, previous, &container) { changed.push(node); }
                *previous = container;
            }
            if changed.is_empty() { break; }
            // Only descendants can read these sizes. Re-resolve their rules
            // against the measured boxes. A size change that crosses no query
            // boundary and changes no used units needs no further layout.
            let resize = if self.frame_view.is_none() && !crate::layout_worklet::active(self) {
                let roots = crate::hover_fast::minimal_roots(&self.page.dom, changed);
                let timed = self.sub.devtools.start();
                let stable = crate::style_restyle::update_container_sizes(self, &roots);
                self.sub.devtools.lap(timed, |p| &mut p.style_recalc_us);
                if stable { break; }
                Some(SizeChange::Containers(roots.into_iter().collect()))
            } else { None };
            if self.page.last_layout_passes >= self.styles.max_container_depth + 2 {
                if !self.page.warned_container_limit {
                    self.console(2, "Container queries did not converge within the nesting-depth bound".into());
                    self.page.warned_container_limit = true;
                }
                break;
            }
            // Intermediate query results belong to the same style change.
            self.restyle_from(self.clock.anim_now(), false, resize);
        }
        // Each pass starts a box at its `scroll-initial-target`. Whether that still holds is for
        // `resnap`, which knows what was scrolled since.
        let started: Vec<LayoutNodeId> = self.paint_tree.nodes.iter()
            .filter(|n| n.scroll_offset != Point::ZERO).filter_map(|n| n.id).collect();
        for id in started { self.paint_tree.set_scroll_offset(id, Point::ZERO); }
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
        if self.frame_view.is_some() {
            self.paint_cache.invalidate_layout();
            return;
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

/// Whether a query or container unit can read the change of a query container laid out as
/// `node` from `old` to `new`: its `position-try-fallbacks` option, or its size on an axis its
/// containment gives it. The other axis no query reads (`inline-size` containers answer no
/// block-axis query, and container units take each axis from a container that contains it), so
/// an `inline-size` list that grows taller restyles nothing.
fn container_queries_moved(tree: &PaintableTree, node: NodeId, old: &ContainerBox, new: &ContainerBox) -> bool {
    use makepad_web_css::ContainerType;
    if old.fallback != new.fallback {
        return true;
    }
    let Some(n) = tree.find(layout_id(node)) else { return old != new };
    let vertical = n.style.inherited.writing_mode().is_vertical();
    let (width, height) = match n.style.box_style.fx.container_type {
        ContainerType::Size => (true, true),
        ContainerType::InlineSize => (!vertical, vertical),
        ContainerType::Normal => (false, false),
    };
    match (old.size, new.size) {
        (Some(a), Some(b)) => width && a.width != b.width || height && a.height != b.height,
        (a, b) => a.is_some() != b.is_some(),
    }
}

#[derive(Clone, PartialEq, Eq)]
struct MeasureKey {
    families: makepad_web_types::text::FontFamilies,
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

/// Takes eight bytes a step: text is measured by the word, over and over.
#[inline]
fn hash_measure(font: &FontSpec, text: Option<&str>) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |v: u64| h = (h.rotate_left(5) ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    mix(u64::from(font.size_px.to_bits()) << 32 | u64::from(font.weight) << 1 | u64::from(font.italic));
    mix(u64::from(font.letter_spacing.to_bits()) << 32 | u64::from(font.word_spacing.to_bits()));
    for s in font.families.iter().map(|f| &**f).chain(text) {
        let mut words = s.as_bytes().chunks_exact(8);
        for word in &mut words { mix(u64::from_le_bytes(word.try_into().expect("eight bytes"))); }
        mix(words.remainder().iter().fold(s.len() as u64, |v, &b| v << 8 | u64::from(b)));
    }
    mix(u64::from(text.is_some()));
    h ^ h >> 32
}

#[derive(Clone, Copy)]
enum Measure { Metrics(FontMetrics), Width(f32) }

/// Two-generation borrowed-lookup text measurement cache (zero allocation on hits).
#[derive(Default)]
pub(crate) struct TextMeasureCache {
    current: FastMap<u64, (MeasureKey, Measure)>,
    prev: FastMap<u64, (MeasureKey, Measure)>,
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
/// Embedders without a resident site measurer can only measure cache
/// misses exactly when the software renderer's faces are available.
struct ScriptMeasurer<'a> {
    site: Option<crate::site_host::SiteMeasurer>,
    cache: &'a mut TextMeasureCache,
    approximate: bool,
    software: Option<makepad_web_paint::SoftwareTextMeasurer>,
}
impl TextMeasurer for ScriptMeasurer<'_> {
    fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
        if let Some(site) = &mut self.site { return site.measure_width(font, text); }
        if let Some(software) = &mut self.software { return software.measure_width(font, text); }
        if let Some(Measure::Width(w)) = self.cache.lookup(font, Some(text)) { return w; }
        self.approximate = true;
        if makepad_web_paint::is_ahem_font(font) {
            FixedTextMeasurer.measure_width(font, text)
        } else {
            makepad_web_paint::AhemTextMeasurer.measure_width(font, text)
        }
    }
    fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
        if let Some(site) = &mut self.site { return site.font_metrics(font); }
        if let Some(software) = &mut self.software { return software.font_metrics(font); }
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
            let hints = presentational_hints(&self.page.dom, self.page.doc);
            if self.page.hints != hints {
                self.page.hints = hints;
                if !self.dirty.engine {
                    self.engine.set_presentational_hints(self.page.hints.clone());
                }
            }
            self.sync_shadow_hints(self.page.doc);
        }
        let mut rebuilt = false;
        if std::mem::take(&mut self.dirty.engine) {
            let timed = self.sub.devtools.start();
            #[cfg(test)]
            { self.page.engine_builds += 1; }
            let mut engine = self.page.sheets.engine(&self.page.hints);
            // `CSS.registerProperty` registrations outlive the sheets and win over `@property`.
            engine.adopt_registry(self.engine.registry(), true);
            engine.adopt_inline_cache(&self.engine);
            engine.set_scroll_states(self.page.scroll_state.states.clone());
            self.devtools_engine_replaced(&mut engine);
            self.sync_css_faces();
            self.engine = engine;
            for (i, &(_, id)) in self.shadow.document_adopted.iter().enumerate() {
                if let Some(sheet) = self.shadow.active_sheet(id) {
                    self.engine.add_author_stylesheet_with_source(sheet.parsed.clone(), RuleOriginKind::AdoptedStylesheet(i + 1));
                }
            }
            if let Some(faces) = self.font_face_sheet() { self.engine.add_author_stylesheet(faces); }
            self.page.indexed_roots = self.page.sheets.roots.len();
            self.sub.devtools.lap(timed, |p| &mut p.style_engine_us);
            (self.dirty.style, rebuilt) = (true, true);
        } else if self.page.indexed_roots < self.page.sheets.roots.len() {
            let timed = self.sub.devtools.start();
            for &root in &self.page.sheets.roots[self.page.indexed_roots..] {
                self.page.sheets.add_to(&mut self.engine, root);
            }
            crate::devtools_inspect::label_sheet_tail(&mut self.engine, &self.page.sheets, &self.page.dom, self.page.indexed_roots);
            self.page.indexed_roots = self.page.sheets.roots.len();
            self.sync_css_faces();
            self.sub.devtools.lap(timed, |p| &mut p.style_engine_us);
            (self.dirty.style, rebuilt) = (true, true);
        }
        if rebuilt && self.sync_registered_urls() { return self.update_animated_styles(); }
        let shadows_changed = self.sync_shadow_engines();
        if rebuilt {
            crate::dom_adapter::bind_link_locations(&mut self.engine, &self.page.base);
            self.equip_shadow_engines();
        } else if !shadows_changed && self.page.traits.font_units && !self.engine.has_font_units() && self.fonts.has_unit_metrics() {
            if self.sync_font_unit_table() {
                self.dirty.style = true;
            }
        }
        self.restyle_queued();
        let now = self.clock.anim_now();
        let root_restyled = std::mem::take(&mut self.dirty.style);
        if root_restyled {
            // This cascade already sees the new viewport. A style-only
            // read can leave layout pending through another script read.
            self.dirty.resize = ResizeDamage::None;
            self.restyle(now, true);
            self.dirty.layout = true;
        } else if let ResizeDamage::Cascade(from) = self.dirty.resize {
            self.dirty.resize = ResizeDamage::Layout;
            self.restyle_from(now, true, Some(SizeChange::Viewport(from)));
        } else if self.animations.needs_sample(now) {
            self.sample_in_place(now);
        }
        self.update_frame_animated_styles(now);
    }

    /// Samples the animations of the document in view. Where they only repaint, or change what waits
    /// for its own layout, the laid-out tree takes it in place; else a layout is due.
    pub(crate) fn sample_in_place(&mut self, now: f64) {
        // The page's own inline SVGs, which the engine of a frame does not style.
        let svgs = self.frame_view.is_none() && !self.page.inline_svg_nodes.is_empty();
        let prev_animated = if svgs { self.animations.animated_nodes.clone() } else { Default::default() };
        if crate::anim_patch::sample_animations_incremental(self, now) == crate::anim_patch::AnimSampleOutcome::NeedsLayout {
            self.dirty.layout = true;
            if svgs { crate::svg_embed::sync_inline_svgs_for_animations(self, &prev_animated); }
        }
    }

    /// Restyles the queued changes of the document in view, or leaves `dirty.style` set when
    /// only a full restyle is exact.
    pub(crate) fn restyle_queued(&mut self) {
        if !(self.dirty.attr_nodes.is_empty() && self.dirty.tree_parents.is_empty() && self.dirty.pseudo_nodes.is_empty()) {
            self.animations.forget_declared();
        }
        // New text may need a face nothing has used yet; a full restyle looks itself.
        // A replaced text label is queued for layout alone. Only structural
        // changes can introduce new text anywhere below a queued node.
        let changed = self.dirty.tree_parents.clone();
        if !self.dirty.style && (!self.dirty.attr_nodes.is_empty() || !self.dirty.tree_parents.is_empty()) {
            crate::relayout_local::try_fast_attr_restyle(self);
        }
        if !self.dirty.style && (!changed.is_empty() || !self.dirty.local_layout_roots.is_empty()) {
            self.sync_fonts_of_text(&changed);
        }
        if !self.dirty.style && !self.dirty.pseudo_nodes.is_empty() {
            crate::hover_fast::drain_pseudo_nodes(self);
        }
    }

    pub(crate) fn restyle(&mut self, now: f64, new_change: bool) {
        self.restyle_from(now, new_change, None);
    }

    fn restyle_from(&mut self, now: f64, new_change: bool, resize: Option<SizeChange>) {
        let resize = resize.filter(|_| self.frame_view.is_none() && self.has_rendered_once
            && !crate::interaction::focus_within_is_stale(self));
        if resize.is_none() || self.dirty.layout || self.dirty.has_layout_approx() {
            self.page.forget_layout();
        } else {
            self.page.note_layout_changes(self.dirty.local_layout_roots.iter().copied());
        }
        #[cfg(test)]
        { self.page.full_restyles += 1; }
        let timed = self.sub.devtools.start();
        if self.frame_view.is_none() || self.input.focus.is_some_and(|n| self.page.dom.composed_root(n) == self.page.doc) {
            crate::interaction::refresh_focus_within(self);
        }
        if self.frames.by_iframe.is_empty() {
            self.page.dom.clear_all_dirty_bits();
        } else {
            // Another document's marks and snapshots wait for its own restyle.
            crate::relayout_local::clear_dirty_branches(&mut self.page.dom, vec![self.page.doc]);
            self.drop_element_snapshots();
        }
        self.dirty.attr_nodes.clear();
        self.dirty.attr_layout_input.clear();
        self.dirty.tree_parents.clear();
        self.dirty.pseudo_nodes.clear();
        self.dirty.local_layout_roots.clear();
        self.dirty.approx_roots.clear();
        let vp = self.media_ctx();
        // Mutations a turn kept from reconciliation still count.
        if self.page.table_hints.is_none() || self.page.dom.dirty_flags().contains(makepad_web_dom::DomDirtyFlags::TABLE_HINT) {
            self.page.table_hints = Some(TableHints::of(&self.page.dom, self.page.doc));
        }
        crate::layout_worklet::prepare_styles(self);
        let hints = &self.page.table_hints.as_ref().expect("table hints computed above").rules;
        let resize = resize.map(|change| crate::style_parallel::SizeStyles::new(self, change));
        let mut base = compute_styles_with_table_hints(&self.page.dom, self.page.doc, &self.engine, &self.shadow,
            vp, &self.styles.containers, hints, self.media.top_layer_set(), resize.as_ref());
        let reused = resize.map_or(0, |pass| pass.reused.get());
        if self.dpi != 1. {
            for map in [&mut base.elements, &mut base.before, &mut base.after, &mut base.marker] {
                map.rewrite_shared(has_image_set, |style| select_image_set(style, self.dpi), false);
            }
        }
        if self.frame_view.is_some() { self.resolve_frame_pictures(&mut base); }
        if self.page.layout_reuse.is_some() {
            // The resize pass retains the old Arc for unchanged styles.
            // Include the owners of changed and removed generated boxes.
            for (prev, next) in [(&self.styles.elements, &base.elements), (&self.styles.before, &base.before),
                (&self.styles.after, &base.after), (&self.styles.marker, &base.marker)] {
                self.page.note_layout_changes(prev.iter_arcs().filter_map(|(id, style)| {
                    (!next.get_arc(&id).is_some_and(|s| std::sync::Arc::ptr_eq(s, style))).then_some(id)
                }));
                self.page.note_layout_changes(next.keys().filter(|id| !prev.contains_key(id)));
            }
        }
        let old = &self.styles.elements;
        self.page.scroll_state.anchoring.note_flow(base.elements.iter().filter_map(|(n, new)| Some((n, old.get(&n)?, new))));
        crate::anim_patch::reconcile_styles(
            &self.page.dom,
            &mut self.animations,
            &mut self.base_styles,
            &mut self.styles,
            base,
            &self.engine,
            &self.shadow.shadow_engines,
            vp,
            now,
            new_change,
            self.has_rendered_once,
            self.config.max_animations,
        );
        if self.frame_view.is_none() { self.register_background_images(); }
        self.sync_document_fonts();
        // Replacing the style map removes sampled overrides even at the same timestamp.
        if self.animations.has_effects() || self.animations.needs_sample(now) {
            self.page.note_layout_changes(self.base_styles.elements.keys());
            self.sample_animations(now);
        }
        let published = self.events_out.len();
        if self.frame_view.is_none() { crate::svg_embed::sync_inline_svgs(self); }
        fe_image::publish_fe_images(self, published);
        self.sub.devtools.lap(timed, |p| &mut p.style_recalc_us);
        if timed.is_some() {
            let count = &mut self.sub.devtools.frame_accum.style_dirty_count;
            *count = count.saturating_add(self.styles.elements.len().saturating_sub(reused) as u32);
        }
    }

    fn sample_animations(&mut self, now: f64) -> bool {
        let vp = self.media_ctx();
        crate::anim_patch::sample_and_release(
            &self.page.dom,
            &mut self.animations,
            &mut self.base_styles,
            &mut self.styles,
            &self.engine,
            vp,
            now,
        )
    }

    /// Resolve style without consuming any pending layout work.
    pub(crate) fn prepare_style_only(&mut self) {
        self.update_animated_styles();
        self.forget_lost_auto();
        self.reveal_used_contents();
    }

    /// Brings styles up to date; `Some(full)` when a layout is due, `full` false when
    /// only the subtrees an incremental restyle stashed need one.
    fn prepare_layout(&mut self) -> Option<bool> {
        self.hold_anchors_for_restyle();
        self.prepare_style_only();
        if self.frame_view.is_none() { crate::media_js::release_unused_images(self); }
        if std::mem::take(&mut self.dirty.layout) {
            self.dirty.resize = ResizeDamage::None;
            Some(true)
        } else if matches!(self.dirty.resize, ResizeDamage::Layout) {
            Some(true)
        } else {
            (!self.dirty.local_layout_roots.is_empty()).then_some(false)
        }
    }

    /// A full layout, or the stashed subtrees in place when that is exact.
    /// Returns `None` when a full layout ran, or `Some(spliced_dom_roots)` when local splice ran.
    pub(crate) fn run_layout(&mut self, full: bool, measurer: &mut dyn TextMeasurer) -> Option<Vec<NodeId>> {
        self.before_layout();
        let resize = matches!(std::mem::take(&mut self.dirty.resize), ResizeDamage::Layout);
        if full && !resize || self.dirty.layout_approx_full {
            // Unbounded invalidations include font loads and the authoritative
            // rerun after an approximate script measurement.
            self.page.layout_reuse = None;
        }
        if !full || resize { self.page.note_layout_changes(self.dirty.local_layout_roots.iter().copied()); }
        // A newly rendered container needs a first measurement and query
        // resolution. Unchanged formatting contexts elsewhere can still reuse.
        let measure = || self.animations.first_rendered.iter().any(|&(n, _)| self.styles.containers.contains_key(&n));
        if !full && !crate::layout_worklet::active(self) && !measure() {
            if self.splice_block_children(measurer).is_some() {
                self.animations.first_rendered.clear();
                return Some(std::mem::take(&mut self.dirty.local_layout_roots));
            }
            if let Some(spliced) = self.layout_stashed_roots(measurer) {
                self.animations.first_rendered.clear();
                return Some(spliced);
            }
        }
        self.layout(measurer);
        self.animations.first_rendered.clear();
        None
    }

    pub(crate) fn ensure_layout_for_js(&mut self) {
        self.flush_for_read(None, SizeQuery::Outer);
    }

    /// A local result is valid only for this size read. None uses the document's tree.
    pub(crate) fn ensure_box_size_for_js(&mut self, node: NodeId, query: SizeQuery) -> Option<Box<PaintableTree>> {
        self.flush_for_read(Some(node), query)
    }

    /// Whether `n` has no CSS box and the pending layout gives it none, which CSSOM View answers
    /// without one: it is in no active document, or `display: none` holds it (`display: contents`
    /// on `n` itself). Scripts ask this of hidden or not yet attached parts while they build the
    /// rest of the document. Resolves styles, keeping the layout pending. False for a box the
    /// last layout gave it, and for the root and `<body>`, which answer for the viewport.
    pub(crate) fn lays_out_no_box(&mut self, n: NodeId) -> bool {
        if self.paint_tree.index_of(layout_id(n)).is_some() { return false; }
        let doc = self.page.dom.composed_root(n);
        if doc != self.page.doc { return !self.is_in_active_doc(n); }
        if self.page.dom.document_element(doc) == Some(n) || self.page.dom.element_data(n).is_some_and(|e| e.is_html("body")) {
            return false;
        }
        self.hold_anchors_for_restyle();
        self.prepare_style_only();
        let mut hidden = false;
        for a in std::iter::once(n).chain(crate::shadow_js::flat_ancestors(&self.page.dom, n)) {
            let Some(s) = self.styles.elements.get(&a) else { continue };
            // An ancestor query can change display once layout resolves its size.
            if a != n && (s.box_style.is_query_container() || self.styles.containers.contains_key(&a)) { return false; }
            hidden |= s.box_style.display == Display::None || a == n && s.box_style.display == Display::Contents;
        }
        hidden
    }

    fn flush_for_read(&mut self, outer_box: Option<NodeId>, query: SizeQuery) -> Option<Box<PaintableTree>> {
        let mut measured = None;
        for _ in 0..scroll_state::PASSES {
            let laid_out = self.flush_once_for_read(outer_box, &mut measured, query);
            if !self.sync_scroll_state(laid_out) { break; }
            measured = None;
        }
        measured
    }

    fn script_measurer<'a>(&self, cache: &'a mut TextMeasureCache) -> ScriptMeasurer<'a> {
        let software = self.fonts.software.clone().map(|fonts| makepad_web_paint::SoftwareTextMeasurer { fonts });
        ScriptMeasurer { site: self.site_measurer.clone(), cache, approximate: false, software }
    }

    /// Whether a layout ran.
    fn flush_once_for_read(&mut self, outer_box: Option<NodeId>, measured: &mut Option<Box<PaintableTree>>, query: SizeQuery) -> bool {
        // Script read geometry after a change: the restyle and layout it forces are timed as such.
        let forced = self.sub.devtools.start();
        let layout = self.prepare_layout();
        let dirty_frames = self.has_dirty_subframe_layout();
        if layout.is_none() && !dirty_frames { return false; }
        let mut cache = std::mem::take(&mut self.text_cache);
        let mut measurer = self.script_measurer(&mut cache);
        if let Some(node) = outer_box.filter(|_| layout == Some(false) && !dirty_frames) {
            if let Some(answer) = self.box_size_read(node, &mut measurer, query) {
                if let crate::relayout_local::BoxSizeRead::Measured(tree) = answer {
                    *measured = Some(tree);
                    self.sub.devtools.forced_layout(forced);
                }
                self.text_cache = cache;
                return false;
            }
        }
        let mut ran_full = false;
        if let Some(full) = layout {
            let spliced = self.run_layout(full, &mut measurer);
            ran_full = spliced.is_none();
            // A retained tree can now contain newly measured rows. Its
            // provisional metrics cannot answer the authoritative pass.
            if measurer.approximate { self.page.layout_reuse = None; }
            self.dirty.note_measures(spliced, measurer.approximate);
        }
        if !ran_full && (dirty_frames || self.has_revealed_subframe()) {
            self.layout_subframes(&mut measurer);
            self.paint_cache.invalidate_paint();
            self.paint_cache.moved_geometry();
        }
        self.settle_frame_measures(measurer.approximate);
        if !self.styles.elements.is_empty() { self.has_rendered_once = true; }
        self.dirty.paint = true;
        self.text_cache = cache;
        self.sub.devtools.forced_layout(forced);
        layout.is_some()
    }

    /// The advances of `texts` in `font`, measured as layout does for script.
    pub(crate) fn measure_widths(&mut self, font: &FontSpec, texts: &[String]) -> Vec<f32> {
        self.with_measurer(|_, measurer| {
            texts.iter().map(|text| if text.is_empty() { 0.0 } else { measurer.measure_width(font, text) }).collect()
        })
    }

    /// Runs `f` with the measurer layout uses for script.
    pub(crate) fn with_measurer<R>(&mut self, f: impl FnOnce(&WebHost, &mut dyn TextMeasurer) -> R) -> R {
        let mut cache = std::mem::take(&mut self.text_cache);
        let out = f(self, &mut self.script_measurer(&mut cache));
        self.text_cache = cache;
        out
    }

    pub(crate) fn flush_layout(&mut self, inner: &mut dyn TextMeasurer) -> bool {
        let mut changed = false;
        for _ in 0..scroll_state::PASSES {
            let (flushed, laid_out) = self.flush_layout_once(inner);
            changed |= flushed;
            if !self.sync_scroll_state(laid_out) { break; }
        }
        changed
    }

    /// Whether anything was flushed, and whether a layout ran.
    fn flush_layout_once(&mut self, inner: &mut dyn TextMeasurer) -> (bool, bool) {
        let layout = self.prepare_layout();
        self.relayout_approximate_frames();
        let dirty_frames = self.has_dirty_subframe_layout();
        if layout.is_none() && !self.dirty.has_layout_approx() && !dirty_frames { return (false, false); }
        let mut cache = std::mem::take(&mut self.text_cache);
        // The site measurer already has its own generation-aware caches.
        let mut recording = RecordingMeasurer { cache: &mut cache, inner };
        let measurer: &mut dyn TextMeasurer = if self.site_measurer.is_some() { recording.inner } else { &mut recording };
        let mut ran_full = false;
        if layout.is_some() || self.dirty.has_layout_approx() {
            let full = self.dirty.requeue_approximate(layout == Some(true), &self.paint_tree);
            ran_full = (full || !self.dirty.local_layout_roots.is_empty()) && self.run_layout(full, measurer).is_none();
        }
        if !ran_full && (dirty_frames || self.has_revealed_subframe()) {
            self.layout_subframes(measurer);
            self.paint_cache.invalidate_paint();
            self.paint_cache.moved_geometry();
        }
        self.settle_frame_measures(false);
        self.has_rendered_once = true;
        self.text_cache = cache;
        self.dirty.paint = true;
        crate::media_js::refresh_auto_sized_images(self);
        (true, layout.is_some())
    }

    fn register_background_images(&mut self) {
        self.tag_modified_images();
        let mut previous = std::mem::take(&mut self.page.style_pictures);
        let mut current = HashSet::new();
        let wanted = self.with_tagged_filters(|h| {
            let styles = &h.styles;
            scan_images(&h.page, styles.elements.values().chain(styles.before.values()).chain(styles.after.values()).chain(styles.marker.values()),
                |key| { if let Some(raw) = previous.take(key) { current.insert(raw); } })
        });
        let page = &mut self.page;
        // A child document can also reference an absolute CSS key.
        if self.frames.by_iframe.is_empty() {
            for raw in previous {
                if let Some(idx) = page.pictures.background_urls.remove(&raw) { self.media.released_images.insert(idx); }
            }
        }
        else { current.extend(previous); }
        page.style_pictures = current;
        self.request_background_images(wanted);
        let styles = &self.styles;
        self.page.pictures.wants_unoriented |= styles.elements.values().chain(styles.before.values()).chain(styles.after.values())
            .any(|s| s.inherited.image_orientation() == makepad_web_css::ImageOrientation::None);
        self.upload_unoriented_pictures();
    }

    /// [`Self::register_background_images`] for the element and pseudo styles of `nodes` alone.
    pub(crate) fn register_background_images_for(&mut self, nodes: &[NodeId]) {
        let (s, base, in_frame) = (&mut self.styles, &self.page.base, self.frame_view.is_some());
        for map in [&mut s.elements, &mut s.before, &mut s.after, &mut s.marker] {
            for n in nodes {
                // Read-only first: a style shared with other elements is copied only to change it.
                if self.dpi != 1. && map.get(n).is_some_and(has_image_set) {
                    if let Some(style) = map.get_mut(n) { select_image_set(style, self.dpi); }
                }
                if in_frame {
                    if map.get(n).is_some_and(css_urls::needs_tag_style_absolute) {
                        map.get_mut(n).map(|style| css_urls::tag_style_absolute(style, base));
                    }
                } else if map.get(n).is_some_and(css_urls::needs_tag_style) {
                    map.get_mut(n).map(css_urls::tag_style);
                }
            }
        }
        if self.defer_frame_pictures(nodes) { return; }
        let wanted = self.with_tagged_filters(|h| {
            let s = &h.styles;
            wanted_images(
                &h.page,
                nodes.iter().filter_map(|n| s.elements.get(n))
                    .chain(nodes.iter().filter_map(|n| s.before.get(n)))
                    .chain(nodes.iter().filter_map(|n| s.after.get(n)))
                    .chain(nodes.iter().filter_map(|n| s.marker.get(n))),
            )
        });
        self.request_background_images(wanted);
        let s = &self.styles;
        if nodes.iter().filter_map(|n| s.elements.get(n))
            .chain(nodes.iter().filter_map(|n| s.before.get(n)))
            .chain(nodes.iter().filter_map(|n| s.after.get(n)))
            .any(|st| st.inherited.image_orientation() == makepad_web_css::ImageOrientation::None)
        {
            self.page.pictures.wants_unoriented = true;
            self.upload_unoriented_pictures();
        }
    }

    fn request_background_images(&mut self, wanted: Vec<(String, Url)>) {
        for (raw, url) in wanted {
            if self.page.pictures.background_urls.contains_key(&raw) { continue; }
            let spec = css_urls::untag(&raw).1;
            let index = self.request_css_image(url, spec.as_ref());
            self.page.style_pictures.insert(raw.clone());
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
        let todo: Vec<_> = pictures.exif.keys().filter(|i| !pictures.unoriented.contains_key(i)).copied().collect();
        for idx in todo {
            let Some((width, height, rgba)) = crate::media_js::stored_rgba(pictures, idx) else { continue };
            let handle = makepad_web_types::ImageHandle(self.worker.handle());
            // Decoding the original source again would reapply its orientation.
            let encoded = makepad_image_decode::encode_qoi_rgba(width, height, &rgba).expect("validated picture");
            let op = crate::media_js::raster_upload(handle, width, height, rgba.into(), encoded.into());
            self.events_out.push(crate::RuntimeEvent::Resource(op));
            pictures.unoriented.insert(idx, handle);
            self.dirty.layout = true;
        }
    }
}

fn has_image_set(style: &makepad_web_css::ComputedStyle) -> bool {
    style.box_style.ext.as_deref().and_then(|e| e.extra(makepad_web_css::PropId::BackgroundImage))
        .is_some_and(|css| css.contains("image-set("))
}

/// Pick a used background candidate with the same MIME and resolution
/// parsing as the layout engine. Preserve its density for intrinsic sizing.
fn select_image_set(style: &mut makepad_web_css::ComputedStyle, dpi: f32) {
    use makepad_web_css::{PropId, tokenizer::{serialize, tokenize, Token}};
    use crate::tree_build::build_images::image_list_sources;
    let bs = &mut style.box_style;
    let Some(css) = bs.ext.as_deref().and_then(|e| e.extra(PropId::BackgroundImage)) else { return };
    let tokens = tokenize(css);
    let mut used = Vec::new();
    let (mut depth, mut layer, mut option, mut start) = (0usize, 0usize, 0usize, 0usize);
    let mut set = false;
    let mut set_start = 0;
    let mut best = None::<(f32, String, String)>;
    for (i, token) in tokens.iter().enumerate() {
        if set && depth == 1 && matches!(token, Token::Comma | Token::RightParen) {
            let text = serialize(&tokens[option..i]);
            let single = format!("image-set({text})");
            if let Some(source) = image_list_sources(&single).into_iter().next().flatten() {
                let d = source.density;
                if best.as_ref().is_none_or(|(b, _, _)| if *b < dpi { d > *b } else { d >= dpi && d < *b }) {
                    best = Some((d, source.url, single));
                }
            }
            option = i + 1;
            if matches!(token, Token::RightParen) {
                if let Some((_, url, single)) = best.take() {
                    used.extend_from_slice(&tokens[start..set_start]);
                    used.extend(tokenize(&single));
                    start = i + 1;
                    if let Some(image) = bs.paint_mut().background_images.get_mut(layer) {
                        *image = BackgroundImage::Url(url);
                    }
                }
                set = false;
            }
        }
        match token {
            Token::Function(name) if depth == 0 && name.ends_with("image-set") => {
                set = true;
                set_start = i;
                option = i + 1;
                depth += 1;
            }
            Token::Function(_) | Token::LeftParen => depth += 1,
            Token::RightParen => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => layer += 1,
            _ => {}
        }
    }
    if start > 0 {
        used.extend_from_slice(&tokens[start..]);
        if let Some(ext) = bs.ext.as_mut() { ext.set_extra(PropId::BackgroundImage, Some(serialize(&used))); }
    }
}

/// The image URLs `styles` name that the page has not requested yet. A `::first-letter`
/// or `::first-line` style rides on its block's box style.
fn wanted_images<'a>(page: &Page, styles: impl Iterator<Item = &'a makepad_web_css::ComputedStyle>) -> Vec<(String, Url)> {
    scan_images(page, styles, |_| {})
}

fn scan_images<'a>(page: &Page, styles: impl Iterator<Item = &'a makepad_web_css::ComputedStyle>, mut used: impl FnMut(&str)) -> Vec<(String, Url)> {
    let mut wanted: Vec<(String, Url)> = Vec::new();
    let pseudos = |s: &'a makepad_web_css::ComputedStyle| s.box_style.first_letter.as_deref()
        .into_iter().chain(s.box_style.ext.as_deref().and_then(|e| e.first_line.as_deref()));
    for style in styles.flat_map(|s| std::iter::once(s).chain(pseudos(s))) {
        let bs = &style.box_style;
        let mut extra: Vec<String> = crate::tree_build::build_images::content_image(bs).map(|s| s.url).into_iter().collect();
        extra.extend(crate::tree_build::build_images::background_fallbacks(bs).into_iter().flatten().flatten().flat_map(|f| f.urls));
        extra.extend(crate::tree_build::build_images::remote_document_urls(bs));
        // CSS Shapes 1 §3.2: an image a float takes its shape from is fetched with anonymous CORS.
        let shape = bs.ext.as_deref().and_then(|e| e.extra(makepad_web_css::PropId::ShapeOutside)).filter(|css| css.contains("url("));
        extra.extend(shape.into_iter().flat_map(crate::tree_build::build_images::image_list_sources).flatten()
            .map(|source| css_urls::tagged_key(&source.url, "cross-origin(anonymous)")));
        let urls = bs.paint.background_images.iter().chain(bs.fx.mask.iter().flat_map(|mask| &mask.images))
            .filter_map(|image| if let BackgroundImage::Url(raw) = image { Some(raw) } else { None });
        for raw in urls.chain(extra.iter()) {
            if raw.trim().is_empty() { continue; }
            if page.pictures.background_urls.contains_key(raw) { used(raw); continue; }
            if let Ok(url) = Url::parse_with_base(&css_urls::untag(raw).0, &page.base) {
                wanted.push((raw.clone(), url));
            }
        }
    }
    wanted
}

#[cfg(test)]
#[path = "page_layout_tests.rs"]
mod layout_tests;

#[cfg(test)]
#[path = "forced_flush_tests.rs"]
mod forced_flush_tests;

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

    #[test]
    fn w2c_network_raster_keeps_intrinsic_size_and_restores_bounded_upload() {
        use crate::ResourceOp;
        let mut transport = MockTransport::default();
        let base = Url::parse("https://example.test/").unwrap();
        let mut html = "<!doctype html>".to_owned();
        for n in 1..=12 {
            let path = format!("p{n}.qoi");
            let pixels = [n, 64, 32, 255].repeat(640 * 480);
            let bytes = makepad_image_decode::encode_qoi_rgba(640, 480, &pixels).unwrap();
            let mut r = RawHttpResponse::new(200, bytes);
            r.headers.push(("Content-Type".into(), "image/qoi".into()));
            transport.insert("GET", &Url::parse_with_base(&path, &base).unwrap(), r);
            html.push_str(&format!("<img src='{path}'>"));
        }
        let mut page = PageSession::with_transport(Size::new(512., 300.), RuntimeConfig::default(), transport);
        let mut events = page.handle_command(PageCommand::LoadHtml { base_url: base.to_string(), html }, &mut FixedTextMeasurer);
        events.extend(page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2)));
        let mut uploads = std::collections::HashSet::new();
        for event in events {
            if let RuntimeEvent::Resource(ResourceOp::PutImageEncoded { handle, width, height, rgba: Some(px), encoded, max_dim }) = event {
                assert!(uploads.insert(handle));
                assert_eq!((width, height, max_dim), (512, 384, 512));
                assert_eq!(&encoded[4..12], &[0, 0, 2, 128, 0, 0, 1, 224], "retain the 640x480 source");
                let restored = makepad_image_decode::decode_bounded(&encoded, max_dim, &crate::fetch_worker::IMAGE_LIMITS).unwrap();
                assert!(restored.frames[0] == *px && px[3] == 255);
            }
        }
        assert_eq!(uploads.len(), 12);
        assert!(page.display_list().unwrap().items.iter().any(|item| matches!(item,
            makepad_web_types::DisplayItem::DrawImage { rect, image, .. } if uploads.contains(image) && rect.width == 640. && rect.height == 480.)));
    }

    #[test]
    fn w2c_canvas_and_texture_share_the_restored_p3_color() {
        // The 2x3 green fixture with a Display P3 cICP chunk.
        let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAADCAIAAAA2iEnWAAAABGNJQ1AMDQABbgPj7wAAAA9JREFUeJxjYGhgACEUCgAflQMBMMpvQQAAAABJRU5ErkJggg==";
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), MockTransport::default());
        let html = format!("<img id=photo src='{png}'>");
        let events = page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(), html }, &mut FixedTextMeasurer);
        let img = crate::hover_fast::tests::by_id(&page, "photo");
        let index = page.host.media.node_image[&img];
        let canvas = &page.host.page.pictures.raster_rgba[&index].2;
        let (upload, source) = events.into_iter().find_map(|e| match e {
            RuntimeEvent::Resource(crate::ResourceOp::PutImageEncoded { rgba: Some(px), encoded, .. }) => Some((px, encoded)),
            _ => None,
        }).unwrap();
        let restored = makepad_image_decode::decode_bounded(&source, 3, &crate::fetch_worker::IMAGE_LIMITS).unwrap();
        assert!(upload[1] > 128);
        assert_eq!(**canvas, *upload);
        assert!(std::sync::Arc::ptr_eq(canvas, &upload));
        assert_eq!(restored.frames[0], *upload);
    }

    #[test]
    fn network_images_keep_animation_and_wide_samples_with_bounded_srgb() {
        use crate::ResourceOp;
        let base = Url::parse("https://example.test/").unwrap();
        let png = makepad_base64::base64_decode(b"iVBORw0KGgoAAAANSUhEUgAAAAIAAAADCAIAAAA2iEnWAAAABGNJQ1AMDQABbgPj7wAAAA9JREFUeJxjYGhgACEUCgAflQMBMMpvQQAAAABJRU5ErkJggg==").unwrap();
        let mut gif = b"GIF89a\x01\0\x01\0\x80\0\0\xff\0\0\0\0\xff".to_vec();
        for i in 0..=crate::fetch_worker::IMAGE_LIMITS.max_frames {
            gif.extend_from_slice(b"\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02");
            gif.extend([if i % 2 == 0 { 0x44 } else { 0x4c }, 1, 0]);
        }
        gif.push(0x3b);
        let mut transport = MockTransport::default();
        for (path, data) in [("wide.png", &png), ("long.gif", &gif)] {
            transport.insert("GET", &Url::parse_with_base(path, &base).unwrap(), RawHttpResponse::new(200, data.clone()));
        }
        let mut page = PageSession::with_transport(Size::new(2., 2.), RuntimeConfig::default(), transport);
        let html = "<img id=photo src='wide.png'><img src='long.gif'>".into();
        let mut events = page.handle_command(PageCommand::LoadHtml { base_url: base.to_string(), html }, &mut FixedTextMeasurer);
        events.extend(page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2)));
        let mut seen = (false, false);
        for e in events {
            let RuntimeEvent::Resource(ResourceOp::PutImageEncoded { rgba: Some(px), encoded, width, height, .. }) = e else { continue };
            if *encoded == png {
                assert_eq!((width, height), (1, 2));
                let expected = makepad_image_decode::decode_bounded(&png, 2, &crate::fetch_worker::IMAGE_LIMITS).unwrap();
                assert_eq!(expected.frames[0], *px);
                assert!(px[1] > 128);
                let img = crate::hover_fast::tests::by_id(&page, "photo");
                let wide = crate::webcodecs_js::wide_picture(&page.host, img, width, height, &px, false).unwrap();
                assert_eq!(wide.rgba[1], 128. / 255.);
                seen.0 = true;
            } else if *encoded == gif {
                assert_eq!(px.as_slice(), [255, 0, 0, 255]);
                seen.1 = true;
            }
        }
        assert_eq!(seen, (true, true));
        let result = page.handle_command(PageCommand::EvalJs { id: 1, source: r#"
            const c = document.createElement('canvas').getContext('2d');
            const img = document.getElementById('photo');
            c.drawImage(img, 0, 0);
            c.drawImage(img, 1, 2, 1, 1, 3, 0, 1, 1);
            const at = (x, y) => c.getImageData(x, y, 1, 1).data[3];
            const checks = [img.naturalWidth, img.naturalHeight, at(1,2), at(3,0)];
            c.clearRect(0, 0, 4, 4);
            c.fillStyle = c.createPattern(img, 'no-repeat');
            c.fillRect(0, 0, 4, 4);
            checks.concat(at(1,2), at(2,2)).join()
        "#.into() }, &mut FixedTextMeasurer);
        assert!(result.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. })
            if value == "2,3,255,255,255,0")));
    }

    #[test]
    fn w2c_shared_image_retires_only_after_last_use() {
        use crate::ResourceOp;
        let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAADCAIAAAA2iEnWAAAAD0lEQVR4nGNgaGAAIRQKAB+VAwEwym9BAAAAAElFTkSuQmCC";
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), MockTransport::default());
        let html = format!(r#"<body style="background-image:url({png})"><img id=i src="{png}">"#);
        let events = page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(), html }, &mut FixedTextMeasurer);
        let uploads: Vec<_> = events.into_iter().filter_map(|e| match e {
            RuntimeEvent::Resource(ResourceOp::PutImageEncoded { handle, rgba: Some(px), encoded, max_dim, .. }) => {
                assert!(encoded.starts_with(b"\x89PNG") && px.len() == 24 && max_dim == 3);
                Some(handle)
            }
            _ => None,
        }).collect();
        assert_eq!(uploads.len(), 1);
        let mut change = |source: &str| {
            let mut events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
            page.invalidate_render_tree();
            events.extend(page.poll(&mut FixedTextMeasurer));
            events.into_iter().filter(|e| matches!(e, RuntimeEvent::Resource(ResourceOp::RemoveImage { handle }) if *handle == uploads[0])).count()
        };
        assert_eq!(change("i.removeAttribute('src')"), 0);
        assert_eq!(change("document.body.style.backgroundImage='none'"), 1);
        assert_eq!(change("void 0"), 0);
    }

    #[test]
    fn w2c_image_set_and_srcset_follow_dpi() {
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), MockTransport::default());
        let a = "data:image/svg+xml,%3Csvg%20width='4'%20height='2'/%3E";
        let b = "data:image/svg+xml,%3Csvg%20width='8'%20height='4'/%3E";
        let html = format!(r#"<!doctype html><style>body{{background-image:image-set(url("{a}") 1x, url("{b}") 2x)}}</style>
            <body><img id="photo" srcset="{a} 1x, {b} 2x"></body>"#);
        page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(), html }, &mut FixedTextMeasurer);
        let img = crate::hover_fast::tests::by_id(&page, "photo");
        for (dpi, expected) in [(1., a), (2., b), (1., a)] {
            page.resize(300., 200., dpi);
            page.poll(&mut FixedTextMeasurer);
            let host = &page.host;
            let index = host.media.node_image[&img];
            assert_eq!(host.page.image_urls.get(expected), Some(&index));
            assert!(host.styles.elements.values().any(|s| s.box_style.paint.background_images.iter()
                .any(|image| matches!(image, super::BackgroundImage::Url(url) if url == expected))), "background at {dpi}");
        }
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
