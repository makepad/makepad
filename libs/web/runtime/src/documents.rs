#![forbid(unsafe_code)]
//! Document type, ownership of detached roots, and XML node kinds over the shared arena.
use crate::doc_policy::has_token;
use crate::dom_bindings::reserve;
use crate::js_host::{accessor, arg, method, node_parts, with_dom_node, host_parts, with_host, HostClass, WebHost, WrapperKind};
use crate::js_host::{CachedPromise, Capability};
use crate::scripts::ReadyState;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, RealmId};
use makepad_web_css::{FastMap, FastSet};
use makepad_web_dom::{
    Dom, Namespace, NodeData, NodeHandle, NodeId, HTML_NAMESPACE as HTML, MATHML_NAMESPACE, SVG_NAMESPACE as SVG,
};
use makepad_web_net::{Origin, Url};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};

pub(crate) enum XmlStep {
    /// Append the node, still without children, to the parent.
    Insert(NodeId, NodeId),
    /// The script element is complete.
    Run(NodeId),
}

/// Why a former parser no longer accepts writes. Only an explicit open
/// can start a new input stream after the document leaves its frame.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParserStop { Aborted, Detached }

/// One `streamHTMLUnsafe` writable: a parser inserting into `target`.
pub(crate) struct HtmlStream {
    pub parser: makepad_web_dom::HtmlParser,
    pub holder: NodeId,
    pub context: NodeId,
    pub target: NodeId,
    pub run_scripts: bool,
}

#[derive(Default)]
pub(crate) struct Documents {
    pub xml: HashSet<NodeId>,
    pub xml_documents: HashSet<NodeId>,
    pub types: HashMap<NodeId, String>,
    pub urls: HashMap<NodeId, Url>,
    pub about_bases: HashMap<NodeId, Url>,
    cloned_bases: HashMap<NodeId, Url>,
    pub instructions: HashMap<NodeId, String>,
    pub cdata: HashSet<NodeId>,
    /// Only prefixes and namespaces the arena cannot represent.
    pub names: HashMap<NodeId, (String, Option<String>)>,
    pub(crate) owners: FastMap<NodeId, NodeId>,
    pub template_docs: HashMap<NodeId, NodeId>,
    /// The realm each document's wrappers come from. Filled when a document is
    /// made or first wrapped; the page's own document is always realm 0.
    pub realms: FastMap<NodeId, RealmId>,
    /// The creation realm of adopted nodes whose document no longer tells it.
    pub node_realms: FastMap<NodeId, RealmId>,
    pub open_parsers: HashMap<NodeId, makepad_web_dom::HtmlParser>,
    pub(crate) ready_promises: HashMap<NodeId, [Option<CachedPromise>; 3]>,
    /// Opening a document during DOMContentLoaded leaves that dispatch
    /// responsible for resolving the previous contentLoaded promise.
    pub(crate) firing_content_loaded: Vec<(Option<NodeId>, Option<Capability>)>,
    /// The `defer` scripts written into each open document: they run once it is closed.
    pub(crate) written_deferred: HashMap<NodeId, Vec<crate::scripts::ScriptOptions>>,
    /// The open `streamHTMLUnsafe` writables, by the id their sink holds.
    pub html_streams: HashMap<u32, HtmlStream>,
    pub next_html_stream: u32,
    /// Exact UTF-16 code units for CharacterData nodes containing unpaired surrogates.
    pub utf16_cdata: HashMap<NodeId, Vec<u16>>,
    /// The origins of documents whose address does not tell them: blocked and isolated ones, and
    /// those that took the address of another.
    pub given_origins: HashMap<NodeId, Origin>,
    /// Opaque fallback identities survive repeated reads and attribute changes
    /// only for this occupant of the slot, including while detached.
    opaque_origins: std::cell::RefCell<HashMap<NodeHandle, Origin>>,
    /// The policies of each document shown in a window.
    pub policies: HashMap<NodeId, crate::doc_policy::DocPolicy>,
    /// Whether each origin shown in a browsing context group is origin-keyed there, for as long
    /// as the group lives.
    pub(crate) agent_keys: HashMap<(Option<NodeId>, Origin), bool>,
    /// When the `Last-Modified` of each document's response says it changed, in epoch milliseconds.
    pub last_modified: HashMap<NodeId, f64>,
    /// What each XML parser has still to do, in document order.
    pub xml_steps: HashMap<NodeId, VecDeque<XmlStep>>,
    pub stopped_parsers: HashMap<NodeId, ParserStop>,
}
/// The time a `Last-Modified` header names, in epoch milliseconds.
pub(crate) fn last_modified(value: &str) -> Option<f64> {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let [_, day, month, year, time, "GMT"] = value.split_ascii_whitespace().collect::<Vec<_>>()[..] else { return None };
    let month = MONTHS.iter().position(|m| *m == month)? + 1;
    crate::form_build::value_to_number("datetime-local", &format!("{year}-{month:02}-{day:0>2}T{time}"))
}

/// `document.lastModified`: `MM/DD/YYYY hh:mm:ss` in local time, now where the response names none.
pub(crate) fn last_modified_text(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    let (at, date) = with_dom_node(cx, t, |vm, h, doc| {
        let at = h.documents.last_modified.get(&doc).copied().unwrap_or_else(|| h.clock.date_now());
        Ok((at, JsValue::from_obj(vm.alloc_date(at))))
    })?;
    cx.root(date);
    let name = cx.vm.atoms.intern("getTimezoneOffset");
    let offset = cx.get_v(date, name)?;
    let west = cx.call(offset, date, &[])?;
    let local = at - cx.to_number(west)? * 60_000.;
    let text = crate::form_build::number_to_value("datetime-local", (local / 1000.).floor() * 1000.).unwrap_or_default();
    let (date, time) = text.split_once('T').unwrap_or_default();
    let mut date = date.split('-');
    let [year, month, day] = std::array::from_fn(|_| date.next().unwrap_or_default());
    // Whole minutes come without their seconds.
    let seconds = if time.len() == 5 { ":00" } else { "" };
    Ok(cx.vm.new_string(&format!("{month}/{day}/{year} {time}{seconds}")))
}

impl Documents {
    pub(crate) fn create_element(
        &mut self, dom: &mut Dom, uri: &str, prefix: Option<&str>, local: &str,
    ) -> NodeId {
        let ns = match uri {
            HTML => Namespace::Html,
            MATHML_NAMESPACE => Namespace::MathMl,
            _ => Namespace::Svg,
        };
        let node = dom.create_element(ns, local);
        if prefix.is_some() || uri != ns.uri() {
            self.names.insert(node, (uri.to_owned(), prefix.map(str::to_owned)));
        }
        node
    }

    pub fn mime(&self, n: NodeId) -> &str {
        self.types
            .get(&n)
            .map(String::as_str)
            .unwrap_or(if self.xml.contains(&n) {
                "application/xml"
            } else {
                "text/html"
            })
    }
    pub fn prune(&mut self, freed: &FastSet<NodeId>) {
        self.xml.retain(|n| !freed.contains(n));
        self.xml_documents.retain(|n| !freed.contains(n));
        self.types.retain(|n, _| !freed.contains(n));
        self.urls.retain(|n, _| !freed.contains(n));
        self.realms.retain(|n, _| !freed.contains(n));
        self.node_realms.retain(|n, _| !freed.contains(n));
        self.about_bases.retain(|n, _| !freed.contains(n));
        self.cloned_bases.retain(|n, _| !freed.contains(n));
        self.open_parsers.retain(|n, _| !freed.contains(n));
        self.xml_steps.retain(|n, _| !freed.contains(n));
        self.stopped_parsers.retain(|n, _| !freed.contains(n));
        self.ready_promises.retain(|n, _| !freed.contains(n));
        self.written_deferred.retain(|n, _| !freed.contains(n));
        self.html_streams.retain(|_, s| !freed.contains(&s.target));
        self.utf16_cdata.retain(|n, _| !freed.contains(n));
        self.given_origins.retain(|n, _| !freed.contains(n));
        self.opaque_origins.get_mut().retain(|handle, _| !freed.contains(&handle.id));
        self.policies.retain(|n, _| !freed.contains(n));
        self.last_modified.retain(|n, _| !freed.contains(n));
        self.instructions.retain(|n, _| !freed.contains(n));
        self.names.retain(|n, _| !freed.contains(n));
        self.cdata.retain(|n| !freed.contains(n));
        self.template_docs
            .retain(|doc, t| !freed.contains(doc) && !freed.contains(t));
        self.owners.retain(|n, _| !freed.contains(n));
    }
}

#[derive(Clone, Copy)]
pub(crate) enum DocumentPhase { Parsed, ContentLoaded, Loaded }

impl Documents {
    pub(crate) fn reset_readiness(&mut self, doc: NodeId) {
        let mut old = self.ready_promises.remove(&doc).unwrap_or_default();
        if let Some(entry) = self.firing_content_loaded.iter_mut().rev().find(|e| e.0 == Some(doc)) {
            *entry = (None, old[DocumentPhase::ContentLoaded as usize].as_mut().and_then(CachedPromise::take_resolvers));
        }
    }

    fn ready_resolver(&mut self, doc: NodeId, phase: DocumentPhase) -> Option<Capability> {
        self.ready_promises.get_mut(&doc)?[phase as usize].as_mut()?.take_resolvers()
    }
}

impl WebHost {
    pub(crate) fn document_readiness(&self, doc: NodeId) -> ReadyState {
        if self.documents.open_parsers.contains_key(&doc) { return ReadyState::Loading; }
        if doc == self.page.doc { self.ready_state } else { self.frames.doc_ready_state(doc).unwrap_or(ReadyState::Complete) }
    }

    fn reached_phase(&self, doc: NodeId, phase: DocumentPhase) -> bool {
        match self.document_readiness(doc) {
            ReadyState::Complete => true,
            ReadyState::Loading => false,
            ReadyState::Interactive => match phase {
                DocumentPhase::Parsed => true,
                DocumentPhase::Loaded => false,
                DocumentPhase::ContentLoaded => {
                    let fired = if doc == self.page.doc { self.page.dom_content_loaded } else {
                        self.frames.frame_of_doc(doc).is_some_and(|f| self.frames.by_iframe[&f].dcl_fired)
                    };
                    fired && !self.documents.firing_content_loaded.iter().any(|e| e.0 == Some(doc))
                }
            },
        }
    }
}

pub(crate) fn ready_promise(cx: &mut JsContext, t: JsValue, phase: DocumentPhase) -> JsResult<JsValue> {
    let doc = match with_host(cx, |vm, h| h.document_receiver(vm, t)) {
        Ok(doc) => doc,
        Err(e) => return Capability::from_result(cx, Err(e)),
    };
    if let Some(p) = host_parts(cx)?.1.documents.ready_promises.get(&doc).and_then(|row| row[phase as usize]) {
        return Ok(p.value());
    }
    crate::js_host::in_receiver_realm(cx, t, |cx| {
        let promise = CachedPromise::new(cx)?;
        let h = host_parts(cx)?.1;
        h.documents.ready_promises.entry(doc).or_default()[phase as usize] = Some(promise);
        if h.reached_phase(doc, phase) { resolve_ready(cx, doc, phase)?; }
        Ok(promise.value())
    })
}

pub(crate) fn resolve_ready(cx: &mut JsContext, doc: NodeId, phase: DocumentPhase) -> JsResult<()> {
    if let Some(cap) = host_parts(cx)?.1.documents.ready_resolver(doc, phase) {
        cap.root(cx);
        cap.settle(cx, Ok(JsValue::UNDEFINED))?;
    }
    Ok(())
}

impl crate::PageSession {
    /// Parsed and loaded resolve before readystatechange. Its checkpoint
    /// runs the promise reactions after the event listeners.
    pub(crate) fn fire_readiness_change(&mut self, doc: NodeId, phase: DocumentPhase, events: &mut crate::session::Events) {
        if self.host.documents.ready_promises.contains_key(&doc) {
            self.invoke_callback(|cx| resolve_ready(cx, doc, phase));
        }
        self.fire_node(doc, "readystatechange", "Event", false, false, Default::default(), events);
    }

    pub(crate) fn fire_content_loaded(&mut self, doc: NodeId, events: &mut crate::session::Events) {
        let page = self.document;
        self.host.documents.firing_content_loaded.push((Some(doc), None));
        self.fire_node(doc, "DOMContentLoaded", "Event", true, false, Default::default(), events);
        if self.document != page { return; }
        let (current, previous) = self.host.documents.firing_content_loaded.pop().unwrap();
        let resolver = previous.or_else(|| self.host.documents.ready_resolver(current?, DocumentPhase::ContentLoaded));
        if let Some(cap) = resolver {
            self.run_js_task(events, |cx| {
                cap.root(cx);
                cap.settle(cx, Ok(JsValue::UNDEFINED))
            });
        }
    }

    /// Resolve a live document's origin for the browser. A stale handle
    /// must never observe the origin of the document that replaced it.
    pub fn document_origin(&self, document: NodeHandle) -> Option<Origin> {
        let doc = self.host.page.dom.resolve(document)?;
        self.host.is_active_doc(doc).then(|| self.host.document_origin(doc))
    }
}

impl WebHost {
    pub(crate) fn element_namespace(&self, n: NodeId, ns: Namespace) -> (&str, Option<&str>) {
        match self.documents.names.get(&n) {
            Some((uri, prefix)) => (uri, prefix.as_deref()),
            None => (ns.uri(), None),
        }
    }

    /// Whether element `n` is in the namespace its kind `ns` stands for, not one script created
    /// it in that the DOM has no kind for.
    pub(crate) fn known_namespace(&self, n: NodeId, ns: Namespace) -> bool {
        self.documents.names.get(&n).is_none_or(|(uri, _)| uri == ns.uri())
    }

    pub(crate) fn serialize_xml(&self, n: NodeId, children_only: bool) -> String {
        self.page.dom.serialize_xml(n, children_only, &self.documents.instructions, &|el| {
            self.page.dom.element_data(el).is_some_and(|e| self.element_namespace(el, e.ns).0 == HTML)
        })
    }

    pub(crate) fn document_url_ref(&self, doc: NodeId) -> Option<&Url> {
        if doc == self.page.doc { Some(&self.page.url) } else { self.documents.urls.get(&doc) }
    }

    pub(crate) fn document_url(&self, doc: NodeId) -> Url {
        self.document_url_ref(doc).cloned().unwrap_or_else(|| Url::parse("about:blank").unwrap())
    }

    /// Find the source of an inherited origin, checking every ancestor for sandboxing
    /// and disconnection even after finding the nearest non-about document.
    fn origin_document(&self, mut doc: NodeId) -> Option<NodeId> {
        if doc != self.page.doc && self.csp_sandbox(self.page.doc).is_some_and(|list| !has_token(list, "allow-same-origin")) {
            return None;
        }
        let (start, mut source) = (doc, None);
        let mut depth = 0;
        while doc != self.page.doc {
            depth += 1;
            if depth > crate::frames::MAX_IFRAME_DEPTH + 1 { return None; }
            let iframe = self.frames.frame_of_doc(doc)?;
            let frame = &self.frames.by_iframe[&iframe];
            if frame.doc != doc || self.sandboxes_without(iframe, "allow-same-origin") { return None; }
            let blank = frame.url.scheme() == "about" && matches!(frame.url.path(), "blank" | "srcdoc");
            if !blank || doc != start && self.documents.given_origins.contains_key(&doc) {
                source.get_or_insert(doc);
            }
            // A hosted popup is a top-level document. Its frame marker has no DOM
            // parent, and its origin already accounts for the opener's sandbox.
            if self.frames.popups.contains_key(&iframe) {
                return source.filter(|_| frame.active && matches!(self.documents.given_origins.get(&doc), Some(Origin::Tuple { .. })));
            }
            doc = self.page.dom.composed_root(iframe);
        }
        Some(source.unwrap_or(doc))
    }

    /// Whether sandboxing without `allow-same-origin` applies at or above `doc`.
    pub(crate) fn in_opaque_sandbox(&self, mut doc: NodeId) -> bool {
        for _ in 0..=crate::frames::MAX_IFRAME_DEPTH + 1 {
            if self.csp_sandbox(doc).is_some_and(|list| !has_token(list, "allow-same-origin")) { return true; }
            let Some(iframe) = self.frames.frame_of_doc(doc) else { return false };
            if self.sandboxes_without(iframe, "allow-same-origin") { return true; }
            doc = match self.frames.popups.get(&iframe) {
                Some(popup) => match self.popup_sandbox_source(popup) { Some(source) => source, None => return false },
                None => self.page.dom.composed_root(iframe),
            };
        }
        false
    }

    pub(crate) fn opaque_document_origin(&self, doc: NodeId) -> Origin {
        let Some(handle) = self.page.dom.handle(doc) else { return Origin::opaque() };
        self.documents.opaque_origins.borrow_mut().entry(handle).or_insert_with(Origin::opaque).clone()
    }

    pub(crate) fn document_origin(&self, doc: NodeId) -> Origin {
        if let Some(origin) = self.documents.given_origins.get(&doc) {
            return origin.clone();
        }
        match self.origin_document(doc) {
            Some(id) if id == self.page.doc => self.page.origin.clone(),
            Some(id) if id != doc && self.documents.given_origins.contains_key(&id) => self.documents.given_origins[&id].clone(),
            Some(id) => match self.document_url(id).origin() {
                Origin::Opaque(_) => self.opaque_document_origin(id),
                tuple => tuple,
            },
            None => self.opaque_document_origin(doc),
        }
    }

    pub(crate) fn document_referrer_url(&self, doc: NodeId) -> Option<Url> {
        let id = self.origin_document(doc)?;
        if id == self.page.doc && matches!(self.page.origin, Origin::Opaque(_)) { return None; }
        Some(self.document_url(id))
    }

    pub(crate) fn document_base(&self, doc: NodeId) -> Url {
        let url = self.document_url(doc);
        let fallback = self
            .documents
            .about_bases
            .get(&doc)
            .cloned()
            .unwrap_or_else(|| url.clone());
        let dom = &self.page.dom;
        let href = dom.descendants(doc).find_map(|n| {
            dom.element_data(n)
                .filter(|el| el.is_html("base"))
                .and_then(|el| Some((n, el.attr("href")?)))
        });
        if let Some((n, href)) = href {
            if let Ok(parsed) = Url::parse_with_base(href, &fallback) {
                if !matches!(parsed.scheme(), "data" | "javascript") && self.csp_allows_base(doc, n, &parsed) {
                    return parsed;
                }
            }
            return fallback;
        }
        self.documents
            .cloned_bases
            .get(&doc)
            .cloned()
            .unwrap_or(fallback)
    }

    /// The encoding of `doc`, which its URL queries and forms are written in.
    pub(crate) fn document_charset(&self, doc: NodeId) -> crate::charset::Charset {
        let name = if doc == self.page.doc { self.page.charset_name } else { self.frames.doc_charset(doc).unwrap_or("UTF-8") };
        crate::charset::from_label(name).unwrap_or(crate::charset::Charset::Utf8)
    }

    pub(crate) fn owner_document(&self, n: NodeId) -> NodeId {
        let n = self
            .attrs
            .nodes
            .get(&n)
            .and_then(|a| a.element)
            .unwrap_or(n);
        let root = self.page.dom.composed_root(n);
        if let Some(NodeData::Fragment { host: Some(host) }) =
            self.page.dom.node(root).map(|v| &v.data)
        {
            if let Some(&adopted) = self.documents.owners.get(&root) {
                return adopted;
            }
            let owner = self.owner_document(*host);
            return self
                .documents
                .template_docs
                .get(&owner)
                .copied()
                .unwrap_or(owner);
        }
        if self.page.dom.node(root).is_some_and(|v| v.is_document()) {
            root
        } else {
            self.documents
                .owners
                .get(&root)
                .copied()
                .unwrap_or(self.page.doc)
        }
    }
    pub(crate) fn template_document(&mut self, vm: &mut Vm, doc: NodeId) -> JsResult<()> {
        if !self.documents.template_docs.contains_key(&doc) {
            reserve(vm, self, 1)?;
            let inert = self.page.dom.create_document();
            self.documents.realms.insert(inert, self.doc_realm_id(doc));
            self.documents.template_docs.insert(doc, inert);
            self.documents.template_docs.insert(inert, inert);
            if self.documents.xml.contains(&doc) {
                self.documents.xml.insert(inert);
                let mime = self.documents.mime(doc).to_string();
                self.documents.types.insert(inert, mime);
            }
            self.detached_roots.insert(inert);
            self.bump_reap_epoch();
        }
        Ok(())
    }
    pub(crate) fn set_owner_explicit(&mut self, n: NodeId, doc: NodeId) {
        self.documents.owners.insert(n, doc);
        self.bump_reap_epoch();
    }
    pub(crate) fn set_owner(&mut self, n: NodeId, doc: NodeId) {
        if doc == self.page.doc || n == doc {
            self.documents.owners.remove(&n);
        } else {
            self.documents.owners.insert(n, doc);
        }
        self.bump_reap_epoch();
    }
    /// Remember a newly allocated root until it is attached or collected.
    pub(crate) fn own_detached(&mut self, n: NodeId, doc: NodeId) {
        self.set_owner(n, doc);
        self.detached_roots.insert(n);
    }
    /// Before nodes move between documents of two windows: a node not yet
    /// wrapped still takes the realm it was made in.
    pub(crate) fn keep_creation_realms(&mut self, root: NodeId, from: NodeId, to: NodeId) {
        let realm = self.doc_realm_id(from);
        if realm == self.doc_realm_id(to) { return; }
        for n in crate::custom_elements_js::shadow_including(&self.page.dom, root) {
            if self.wrapper(n, WrapperKind::Node).is_none() {
                self.documents.node_realms.entry(n).or_insert(realm);
            }
        }
    }
    pub(crate) fn document_receiver(&self, vm: &mut Vm, t: JsValue) -> JsResult<NodeId> {
        let n = self.node(vm, t, HostClass::Node)?;
        if self.page.dom.node(n).is_some_and(|v| v.is_document()) {
            Ok(n)
        } else {
            Err(vm.type_error("Expected Document"))
        }
    }
    pub(crate) fn copy_node_info(&mut self, n: NodeId, copy: NodeId) {
        let mut stack = vec![(n, copy)];
        while let Some((n, copy)) = stack.pop() {
            if let Some(mut attr) = self.attrs.nodes.get(&n).cloned() {
                attr.value = self.attr_value(&attr).into();
                attr.element = None;
                self.attrs.nodes.insert(copy, attr);
            }
            if self.documents.cdata.contains(&n) {
                self.documents.cdata.insert(copy);
            }
            if self.page.dom.node(n).is_some_and(|node| node.is_document()) {
                let url = self.document_url(n);
                self.documents.urls.insert(copy, url);
                self.documents.realms.insert(copy, self.doc_realm_id(n));
                if let Some(about_base) = self.documents.about_bases.get(&n).cloned() {
                    self.documents.about_bases.insert(copy, about_base);
                }
                let is_deep = self.page.dom.first_child(copy).is_some();
                if !is_deep || !self.documents.about_bases.contains_key(&copy) {
                    let base = self.document_base(n);
                    self.documents.cloned_bases.insert(copy, base);
                }
            }
            if self.documents.xml.contains(&n) {
                self.documents.xml.insert(copy);
            }
            if self.documents.xml_documents.contains(&n) {
                self.documents.xml_documents.insert(copy);
            }
            if let Some(v) = self.documents.types.get(&n).cloned() {
                self.documents.types.insert(copy, v);
            }
            if let Some(v) = self.documents.instructions.get(&n).cloned() {
                self.documents.instructions.insert(copy, v);
            }
            if let Some(v) = self.documents.names.get(&n).cloned() {
                self.documents.names.insert(copy, v);
            }
            self.attrs.copy_for_clone(n, copy);
            stack.extend(self.page.dom.children(n).zip(self.page.dom.children(copy)));
            stack.extend(
                self.page
                    .dom
                    .template_content(n)
                    .zip(self.page.dom.template_content(copy)),
            );
        }
    }
}

/// Entity text an XML document may grow by beyond twice its own size.
const ENTITY_GROWTH: usize = 16 << 20;

/// `src` with what the XML parser cannot read itself replaced: the internal
/// subset of the DOCTYPE is taken out, references to the entities it declares
/// are expanded (one level), and the XHTML DTDs' named references become
/// numeric ones. Comments, CDATA sections and instructions stay as they are.
pub(crate) fn xml_resolve_entities(src: &str) -> Cow<'_, str> {
    let Some(start) = src.find("<!DOCTYPE") else { return Cow::Borrowed(src) };
    let after = |from: usize, end: &str| src[from..].find(end).map_or(src.len(), |at| from + at + end.len());
    // The end of the DOCTYPE and the span of its `[...]`.
    let (mut at, mut quote, mut open, mut subset) = (start, None, None, None);
    let end = loop {
        let Some(c) = src[at..].chars().next() else { return Cow::Borrowed(src) };
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '<') if open.is_some() && src[at..].starts_with("<!--") => { at = after(at + 4, "-->"); continue; }
            (None, '[') if open.is_none() => open = Some(at),
            (None, ']') => subset = open.map(|from| from..at + 1),
            (None, '>') if open.is_none() || subset.is_some() => break at + 1,
            _ => {}
        }
        at += c.len_utf8();
    };
    let mut declared: HashMap<&str, &str> = HashMap::new();
    let mut rest = subset.clone().map_or("", |s| &src[s]);
    while let Some(found) = rest.find("<!") {
        rest = &rest[found..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = comment.split_once("-->").map_or("", |c| c.1);
            continue;
        }
        let entity = rest.strip_prefix("<!ENTITY");
        rest = &rest[2..];
        let Some(entity) = entity else { continue };
        let Some((name, value)) = entity.trim_start().split_once(|c: char| c.is_ascii_whitespace()) else { continue };
        let value = value.trim_start();
        let Some(q) = value.chars().next().filter(|c| matches!(c, '"' | '\'')) else { continue };
        if let Some((value, after)) = value[1..].split_once(q) {
            // The first declaration of a name binds.
            declared.entry(name).or_insert(value);
            rest = after;
        }
    }
    let xhtml = src[start..subset.as_ref().map_or(end, |s| s.start)].contains("-//W3C//DTD XHTML");
    let mut out = String::with_capacity(src.len());
    match subset {
        Some(s) => { out.push_str(&src[..s.start]); out.push_str(&src[s.end..end]); }
        None => out.push_str(&src[..end]),
    }
    let limit = src.len().saturating_mul(2).saturating_add(ENTITY_GROWTH);
    let mut named: HashMap<&str, Option<String>> = HashMap::new();
    let mut at = end;
    while let Some(found) = src[at..].find(['<', '&']) {
        out.push_str(&src[at..at + found]);
        at += found;
        let rest = &src[at..];
        let skip = [("<!--", "-->"), ("<![CDATA[", "]]>"), ("<?", "?>")].into_iter()
            .find(|(open, _)| rest.starts_with(open));
        let next = if let Some((open, close)) = skip {
            let next = after(at + open.len(), close);
            out.push_str(&src[at..next]);
            next
        } else if let Some((name, _)) = rest.strip_prefix('&').and_then(|r| r.split_once(';'))
            .filter(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-:".contains(&b)))
        {
            let next = at + name.len() + 2;
            let builtin = matches!(name, "lt" | "gt" | "amp" | "quot" | "apos");
            let declared = declared.get(name).filter(|v| !builtin && out.len() + v.len() <= limit);
            let value = match declared {
                Some(&value) => Some(value),
                None if xhtml && !builtin => named.entry(name)
                    .or_insert_with(|| html_reference(&src[at + 1..next]))
                    .as_deref(),
                None => None,
            };
            out.push_str(value.unwrap_or(&src[at..next]));
            next
        } else {
            out.push_str(&rest[..1]);
            at + 1
        };
        at = next;
    }
    out.push_str(&src[at..]);
    Cow::Owned(out)
}

/// Use the HTML tokenizer's longest match, including its legacy prefixes.
/// Emit the unmatched suffix as numeric references along with the decoded text.
fn html_reference(spelling: &str) -> Option<String> {
    use std::fmt::Write;
    let (len, value) = makepad_web_dom::entities::match_entity_prefix_bytes(spelling.as_bytes())?;
    let mut numeric = String::new();
    for c in value.chars().chain(spelling[len..].chars()) {
        write!(numeric, "&#{};", c as u32).unwrap();
    }
    Some(numeric)
}

pub(crate) fn element_ns(vm: &mut Vm, h: &mut WebHost, ns: &str, name: &str) -> JsResult<NodeId> {
    let ns_opt = (!ns.is_empty()).then_some(ns);
    let (prefix, local) = name.split_once(':').map_or((None, name), |(p, l)| (Some(p), l));
    if !makepad_web_dom::is_valid_element_local_name(local)
        || prefix.is_some_and(|p| !makepad_web_dom::is_valid_namespace_prefix(p))
    {
        return Err(h.dom_exception(vm, "InvalidCharacterError", "Invalid qualified name"));
    }
    if prefix.is_some() && ns_opt.is_none()
        || prefix == Some("xml") && ns_opt != Some(makepad_web_dom::XML_NAMESPACE)
        || (name == "xmlns" || prefix == Some("xmlns")) != (ns_opt == Some(makepad_web_dom::XMLNS_NAMESPACE))
    {
        return Err(h.dom_exception(vm, "NamespaceError", "Invalid namespace for qualified name"));
    }
    let ns = ns_opt.unwrap_or("");
    reserve(
        vm,
        h,
        if ns == HTML && local == "template" {
            2
        } else {
            1
        },
    )?;
    Ok(h.documents.create_element(&mut h.page.dom, ns, prefix, local))
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let d = h.bootstrap_root_proto("Document");
    accessor(
        vm,
        d,
        "implementation",
        Some(|cx, t, _| {
            let (vm, h) = host_parts(cx)?;
            let doc = h.document_receiver(vm, t)?;
            let target = h.unwrap_proxy_target(vm, t, HostClass::Node);
            let cached = crate::js_host::internal(vm, target, 0);
            if cached.is_object() {
                return Ok(cached);
            }
            let value = h.alloc(
                vm,
                HostClass::DomImplementation,
                u64::from(doc.0.get()),
                vec![t],
            );
            if let Some(internal) = vm.host_internal_mut(target.as_obj().unwrap()) {
                internal.push(value);
            }
            Ok(value)
        }),
        None,
    );
    method(vm, d, "createCDATASection", 1, |cx, t, a| {
        character(cx, t, a, false)
    });
    method(vm, d, "createProcessingInstruction", 2, |cx, t, a| {
        character(cx, t, a, true)
    });
    accessor(
        vm,
        h.bootstrap_root_proto("ProcessingInstruction"),
        "target",
        Some(|cx, t, _| {
            let (vm, h, n) = node_parts(cx, t)?;
            let s = h
                .documents
                .instructions
                .get(&n)
                .ok_or_else(|| vm.type_error("Expected ProcessingInstruction"))?;
            Ok(vm.new_string(s))
        }),
        None,
    );
    for (key, cb) in [
        (
            "name",
            (|cx, t, _| doctype_field(cx, t, "name")) as makepad_js::NativeCallback,
        ),
        ("publicId", |cx, t, _| doctype_field(cx, t, "publicId")),
        ("systemId", |cx, t, _| doctype_field(cx, t, "systemId")),
    ] {
        accessor(vm, h.bootstrap_root_proto("DocumentType"), key, Some(cb), None);
    }
    let imp = h.bootstrap_root_proto("DOMImplementation");
    method(vm, imp, "createDocumentType", 3, |cx, t, a| {
        factory(cx, t, a, "doctype")
    });
    method(vm, imp, "createHTMLDocument", 0, |cx, t, a| {
        factory(cx, t, a, "html")
    });
    method(vm, imp, "createDocument", 2, |cx, t, a| {
        factory(cx, t, a, "xml")
    });
    method(vm, imp, "hasFeature", 0, |cx, t, _| {
        with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::DomImplementation))?;
        Ok(JsValue::TRUE)
    });
}

fn doctype_field(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    let NodeData::Doctype(d) = &h.page.dom.node(n).unwrap().data else {
        return Err(vm.type_error("Expected DocumentType"));
    };
    Ok(vm.new_string(match key {
        "name" => &d.name,
        "publicId" => &d.public_id,
        _ => &d.system_id,
    }))
}

pub(crate) fn new_instruction(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("ProcessingInstruction requires new")); }
    crate::dom_bindings::require_args(cx, a, 1)?;
    let (doc, fallback) = with_host(cx, |vm, h| {
        let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
        Ok((h.wrap_node(vm, doc), h.proto(vm, "ProcessingInstruction")))
    })?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
    let data = a.get(1).copied().filter(|v| !v.is_undefined()).unwrap_or_else(|| cx.vm.new_string(""));
    let node = character(cx, doc, &[a[0], data], true)?;
    cx.vm.set_object_proto(node.as_obj().unwrap(), Some(proto));
    Ok(node)
}

fn character(cx: &mut JsContext, t: JsValue, a: &[JsValue], pi: bool) -> JsResult<JsValue> {
    if a.len() < 1 + usize::from(pi) {
        return Err(cx.vm.type_error("Missing node data"));
    }
    let first = cx.to_string(a[0])?;
    let has_unpaired_surrogate = if pi && first.contains('\u{FFFD}') {
        let units = crate::character_data::js_val_to_utf16(cx, a[0], &first)?;
        std::char::decode_utf16(units).any(|r| r.is_err())
    } else {
        false
    };
    let data = if pi {
        cx.to_string(a[1])?
    } else {
        first.clone()
    };
    crate::dom_bindings::maybe_reap_dom(cx, 1)?;
    let (vm, h) = host_parts(cx)?;
    let doc = h.document_receiver(vm, t)?;
    reserve(vm, h, 1)?;
    let n = if pi {
        if has_unpaired_surrogate || !makepad_web_dom::is_valid_processing_instruction(&first, &data) {
            return Err(h.dom_exception(
                vm,
                "InvalidCharacterError",
                "Invalid processing instruction",
            ));
        }
        let n = h.page.dom.create_comment(&data);
        h.documents.instructions.insert(n, first.to_string());
        // `<template for>` finds script-made markers as it finds parsed ones.
        h.page.dom.set_marker_target(n, &first);
        n
    } else {
        if !h.documents.xml.contains(&doc) {
            return Err(h.dom_exception(
                vm,
                "NotSupportedError",
                "CDATA requires an XML document",
            ));
        }
        if data.contains("]]>") {
            return Err(h.dom_exception(
                vm,
                "InvalidCharacterError",
                "CDATA contains its closing delimiter",
            ));
        }
        let n = h.page.dom.create_text(&data);
        h.documents.cdata.insert(n);
        n
    };
    h.own_detached(n, doc);
    Ok(h.wrap_node(vm, n))
}

fn factory(cx: &mut JsContext, t: JsValue, a: &[JsValue], kind: &str) -> JsResult<JsValue> {
    let owner = with_host(cx, |vm, h| {
        h.receiver_id(vm, t, HostClass::DomImplementation)
            .map(crate::shadow_js::node_id)
    })?;
    let required = match kind {
        "xml" => 2,
        "doctype" => 3,
        _ => 0,
    };
    if a.len() < required {
        return Err(cx.vm.type_error("Missing DOMImplementation argument"));
    }
    let mut strings = Vec::new();
    for (idx, &v) in a.iter().take(match kind {
        "html" => 1,
        "xml" => 2,
        _ => 3,
    }).enumerate() {
        strings.push(if kind == "xml" && ((idx == 0 && v.is_nullish()) || (idx == 1 && v.is_null())) {
            String::new()
        } else {
            cx.to_string(v)?.to_string()
        });
    }
    crate::dom_bindings::maybe_reap_dom(cx, 8)?;
    let (vm, h) = host_parts(cx)?;
    reserve(
        vm,
        h,
        if kind == "html" {
            5 + usize::from(!strings.is_empty()) * 2
        } else if kind == "xml" {
            2
        } else {
            1
        },
    )?;
    let n = match kind {
        "doctype" => {
            if !makepad_web_dom::is_valid_doctype_name(&strings[0]) {
                return Err(h.dom_exception(
                    vm,
                    "InvalidCharacterError",
                    "Invalid document type name",
                ));
            }
            let n = h
                .page
                .dom
                .create_doctype(&strings[0], &strings[1], &strings[2]);
            h.set_owner(n, owner);
            n
        }
        "xml" => {
            let doctype = if arg(a, 2).is_nullish() {
                None
            } else {
                let n = h.node(vm, a[2], HostClass::Node)?;
                if !matches!(h.page.dom.node(n).unwrap().data, NodeData::Doctype(_)) {
                    return Err(vm.type_error("Expected DocumentType"));
                }
                Some(n)
            };
            let root = if strings[1].is_empty() {
                None
            } else {
                Some(element_ns(vm, h, &strings[0], &strings[1])?)
            };
            let doc = h.page.dom.create_document();
            h.documents.xml.insert(doc);
            h.documents.xml_documents.insert(doc);
            if let Some(mime) = match strings[0].as_str() {
                HTML => Some("application/xhtml+xml"),
                SVG => Some("image/svg+xml"),
                _ => None,
            } {
                h.documents.types.insert(doc, mime.into());
            }
            if let Some(n) = doctype {
                crate::dom_bindings::insert(vm, h, doc, n, None)?;
            }
            if let Some(n) = root {
                h.page.dom.append_child(doc, n).unwrap();
            }
            doc
        }
        _ => {
            let dom = &mut h.page.dom;
            let doc = dom.create_document();
            let dt = dom.create_doctype("html", "", "");
            let html = dom.create_element(Namespace::Html, "html");
            let head = dom.create_element(Namespace::Html, "head");
            let body = dom.create_element(Namespace::Html, "body");
            for (p, c) in [(doc, dt), (doc, html), (html, head), (html, body)] {
                dom.append_child(p, c).unwrap();
            }
            if let Some(title) = strings.first().filter(|_| !arg(a, 0).is_undefined()) {
                let el = dom.create_element(Namespace::Html, "title");
                let text = dom.create_text(title);
                dom.append_child(head, el).unwrap();
                dom.append_child(el, text).unwrap();
            }
            doc
        }
    };
    // A new document belongs to the realm of the `DOMImplementation`'s document.
    if kind != "doctype" {
        h.documents.realms.insert(n, h.doc_realm_id(owner));
    }
    h.detached_roots.insert(n);
    Ok(h.wrap_node(vm, n))
}

#[cfg(test)]
mod tests {
    use super::xml_resolve_entities as resolve;

    #[test]
    fn xml_entities_resolve_outside_literal_text() {
        let plain = "<a>&nbsp;</a>";
        assert_eq!(resolve(plain), plain, "no DOCTYPE, no change");
        let page = "<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.1//EN\" \"x.dtd\" [<!-- ]> --><!ENTITY e \"<b>]></b>\">]>\
            <a t=\"&eacute;&lt;&nope;\">&e;<!--&e;--><![CDATA[&e;]]><?p &e;?>&&e</a>";
        assert_eq!(resolve(page), "<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.1//EN\" \"x.dtd\" >\
            <a t=\"&#233;&lt;&nope;\"><b>]></b><!--&e;--><![CDATA[&e;]]><?p &e;?>&&e</a>");
        assert_eq!(resolve("<!DOCTYPE a><a>&nbsp;</a>"), "<!DOCTYPE a><a>&nbsp;</a>", "only the XHTML DTDs name these");
        let xhtml = "<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.1//EN\" \"x.dtd\">";
        let source = format!("{xhtml}<p>&NotEqualTilde;&notit;&bogus;&lt;&notit;</p>");
        assert_eq!(resolve(&source), format!(
            "{xhtml}<p>&#8770;&#824;&#172;&#105;&#116;&#59;&bogus;&lt;&#172;&#105;&#116;&#59;</p>"
        ));
        for cut in ["<!DOCTYPE", "<!DOCTYPE a [<!ENTITY x \"", "<!DOCTYPE a [<!--", "<!DOCTYPE a><a><!--&"] {
            let _ = resolve(cut);
        }
    }
}
