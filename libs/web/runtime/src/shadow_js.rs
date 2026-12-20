#![forbid(unsafe_code)]
//! Shadow DOM's script side: `attachShadow`, `ShadowRoot`, `getHTML`,
//! `HTMLSlotElement` and `slotchange`, constructable `CSSStyleSheet` with the
//! observable `adoptedStyleSheets` array, and the per-shadow-root style
//! engines the cascade matches shadow trees in.
//!
//! Cost: a style engine is built only for a shadow root whose `<style>` texts
//! or adopted sheets changed to ones no other tree has ([`ShadowEngines`]);
//! slot signals cost one walk of the shadow tree they are in.
use crate::events_js::{dispatch, LiveEvent};
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, method, node_receiver, node_parts, with_dom_node, host_parts, with_host, HostClass, WebHost};
use crate::shadow_engines::{EngineInputs, ShadowEngines};
use crate::tree_build::presentational_hint_css;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, NativeCallback, ObjId};
use crate::view_transitions_css::parse_stylesheet;
use makepad_web_css::{CssRule, FastSet, StyleEngine, Stylesheet};
use makepad_web_dom::{is_valid_shadow_host_tag, Dom, HtmlSerializeOptions, Namespace, NodeId, ShadowMode, ShadowRootOptions, SlotAssignmentMode};
use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroU32;
use std::sync::Arc;

/// A sheet made by `new CSSStyleSheet()`.
pub(crate) struct ConstructedSheet {
    pub disabled: bool,
    pub raw_css: String,
    pub parsed: Stylesheet,
    pub base_url: Option<makepad_web_net::Url>,
    pub generation: u64,
    /// The sheet of an `@import` rule: it keeps its own imports and cannot be replaced.
    pub imported: bool,
    /// The document of the window that made the sheet; only its trees may adopt it.
    pub document: NodeId,
}

/// An adopted sheet: its wrapper, for the collector, and its id in `sheets`.
pub(crate) type AdoptedSheet = (ObjId, u64);

/// One sheet element of a shadow tree that loads sheets: a `<style>`'s text, or the absolute
/// address a `<link>` names.
#[derive(Clone, PartialEq)]
pub(crate) enum ShadowSheetSource { Style(Arc<str>), Link(String) }

#[derive(Clone, PartialEq)]
pub(crate) struct ShadowSheet { pub owner: NodeId, pub source: ShadowSheetSource, pub media: Option<String> }

#[derive(Default)]
pub(crate) struct DocumentShadow {
    pub sheets: HashMap<u64, ConstructedSheet>,
    /// CSSOM flags live with the owner, independently of its JS wrapper.
    pub disabled_sheets: HashSet<NodeId>,
    /// Alternate and other-set sheets that script has explicitly enabled.
    pub enabled_sheets: HashSet<NodeId>,
    pub shadow_sheets_changed: bool,
    pub document_adopted: Vec<AdoptedSheet>,
    /// The lists of the shadow roots, and of the documents in frames.
    pub shadow_adopted: HashMap<NodeId, Vec<AdoptedSheet>>,
    /// For each document, every connected shadow root in it and the texts of its `<style>` elements.
    pub shadow_style_sources: HashMap<NodeId, HashMap<NodeId, Vec<String>>>,
    /// The documents where a tree took other rules than it was styled with: they restyle in full.
    restyle_docs: HashSet<NodeId>,
    /// The documents with a new engine, which still lacks what the document's own holds.
    built_docs: HashSet<NodeId>,
    /// The roots with a `<link rel=stylesheet>` or an `@import`: their sheet elements in order,
    /// and the sheets loaded for them, which the engine takes in place of the texts.
    pub(crate) linked_specs: HashMap<NodeId, Vec<ShadowSheet>>,
    pub(crate) linked_sheets: HashMap<NodeId, Vec<Arc<Stylesheet>>>,
    pub shadow_engines: ShadowEngines,
    pub engines_dirty: bool,
    pub pending_slotchanges: VecDeque<NodeId>,
    pub slotchange_queued: bool,
    pub deliver_slotchange_cb: Option<ObjId>,
    /// The slots of the `slotchange` batch being delivered, pinned until
    /// their turn.
    delivering: VecDeque<NodeId>,
    /// Sheets an `adoptedStyleSheets` assignment has read from its iterable
    /// so far: traced, as the iterator may run script and collect.
    staging: Vec<ObjId>,
    next_generation: u64,
    /// Roots attached before their host was a constructed custom element: its internals hide them.
    pub attached_early: HashSet<NodeId>,
}

impl DocumentShadow {
    fn signal_slot(&mut self, slot: NodeId) {
        if !self.pending_slotchanges.contains(&slot) { self.pending_slotchanges.push_back(slot); }
    }

    pub(crate) fn set_linked_sheets(&mut self, sheets: HashMap<NodeId, Vec<Arc<Stylesheet>>>) {
        for &root in self.linked_sheets.keys().chain(sheets.keys()) {
            if let Some(inputs) = self.shadow_engines.inputs(&root) { self.restyle_docs.insert(inputs.doc); }
            self.shadow_engines.remove(&root);
        }
        self.linked_sheets = sheets;
        self.engines_dirty = true;
    }

    /// Takes the `<style>` texts of the shadow trees in `doc`: all of them, an empty list too.
    pub(crate) fn set_style_sources(&mut self, doc: NodeId, sources: HashMap<NodeId, Vec<String>>) {
        if self.shadow_style_sources.get(&doc).map_or(sources.is_empty(), |old| *old == sources) { return; }
        self.shadow_style_sources.insert(doc, sources);
        self.engines_dirty = true;
    }

    /// The `<style>` texts of the connected shadow root `root`.
    pub(crate) fn style_texts(&self, root: NodeId) -> &[String] {
        self.shadow_style_sources.values().find_map(|trees| trees.get(&root)).map_or(&[], |texts| texts)
    }

    /// Gives the shadow trees of `doc` the custom properties registered in its `engine`.
    pub(crate) fn adopt_registry(&mut self, doc: NodeId, engine: &StyleEngine) {
        for tree in self.shadow_engines.of_doc_mut(doc) { tree.adopt_registry(engine.registry(), false); }
    }

    pub fn active_sheet(&self, id: u64) -> Option<&ConstructedSheet> {
        self.sheets.get(&id).filter(|s| !s.disabled)
    }

    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        // Shadow roots' adopted sheets are traced through their roots
        // (`WebHost::mark_node`), so detached cycles collect.
        for &(obj, _) in &self.document_adopted { tr.mark_obj(obj); }
        if let Some(cb) = self.deliver_slotchange_cb { tr.mark_obj(cb); }
        for &obj in &self.staging { tr.mark_obj(obj); }
    }

    /// Only slots waiting for `slotchange` are pinned: a detached shadow
    /// root with adopted sheets must stay collectable.
    pub fn pin_nodes(&self, pin: &mut impl FnMut(NodeId)) {
        for &n in self.pending_slotchanges.iter().chain(&self.delivering) { pin(n); }
    }

    pub fn prune_nodes(&mut self, freed: &FastSet<NodeId>) {
        self.linked_specs.retain(|n, _| !freed.contains(n));
        self.linked_sheets.retain(|n, _| !freed.contains(n));
        self.disabled_sheets.retain(|n| !freed.contains(n));
        self.enabled_sheets.retain(|n| !freed.contains(n));
        self.shadow_adopted.retain(|n, _| !freed.contains(n));
        self.shadow_style_sources.retain(|doc, trees| {
            trees.retain(|n, _| !freed.contains(n));
            !freed.contains(doc)
        });
        self.restyle_docs.retain(|n| !freed.contains(n));
        self.built_docs.retain(|n| !freed.contains(n));
        self.shadow_engines.retain(|n| !freed.contains(n));
        self.attached_early.retain(|n| !freed.contains(n));
        self.pending_slotchanges.retain(|n| !freed.contains(n));
        self.delivering.retain(|n| !freed.contains(n));
    }
}

/// Next flat-tree ancestor of `cur` (crossing assigned `<slot>`s and shadow hosts).
pub(crate) fn flat_tree_parent(dom: &Dom, _: &DocumentShadow, cur: NodeId) -> Option<NodeId> {
    dom.flat_tree_parent(cur)
}

/// The flat-tree ancestors of `node`, the shadow roots and the document among them. A child of
/// a host that no slot takes counts as the host's.
pub(crate) fn flat_ancestors(dom: &Dom, node: NodeId) -> impl Iterator<Item = NodeId> + '_ {
    std::iter::successors(dom.flat_tree_parent(node), |&n| dom.flat_tree_parent(n))
}

/// The element `node` renders in: `None` for a document's root element, and for what the flat
/// tree leaves out: a host's child no slot takes, and a slot's own children while it has others.
pub(crate) fn flat_parent_element(dom: &Dom, node: NodeId) -> Option<NodeId> {
    if let Some(slot) = dom.assigned_slot(node) { return Some(slot); }
    let parent = dom.parent(node)?;
    if let Some(host) = dom.shadow_host(parent) { return Some(host); }
    let data = dom.element_data(parent)?;
    let left_out = data.shadow_root.is_some() || dom.has_assigned_nodes(parent);
    (!left_out).then_some(parent)
}

impl WebHost {
    /// Brings the presentational attribute rules of the shadow trees in `doc` up to date.
    pub(crate) fn sync_shadow_hints(&mut self, doc: NodeId) {
        let shadow = &mut self.shadow;
        for &sr in shadow.shadow_style_sources.get(&doc).into_iter().flat_map(HashMap::keys) {
            let Some(inputs) = shadow.shadow_engines.inputs(&sr) else { continue };
            if inputs.hints == presentational_hint_css(&self.page.dom, sr) { continue; }
            shadow.shadow_engines.remove(&sr);
            shadow.restyle_docs.insert(doc);
            shadow.engines_dirty = true;
        }
    }

    /// The constructed sheet `id` changed: the trees that adopt it take other engines.
    pub(crate) fn adopted_sheet_changed(&mut self, id: u64) {
        let shadow = &mut self.shadow;
        shadow.next_generation += 1;
        if let Some(sheet) = shadow.sheets.get_mut(&id) { sheet.generation = shadow.next_generation; }
        self.dirty.engine |= shadow.document_adopted.iter().any(|s| s.1 == id);
        for (&tree, adopted) in &shadow.shadow_adopted {
            if !adopted.iter().any(|s| s.1 == id) { continue; }
            match self.frames.frame_of_doc(tree).and_then(|f| self.frames.by_iframe.get_mut(&f)) {
                Some(frame) => frame.render.dirty_engine = true,
                None => shadow.engines_dirty = true,
            }
        }
    }

    /// Brings the shadow engines up to date. A document restyles in full where a tree took other
    /// rules than it was styled with; a tree that just came is styled with its host. Gives whether
    /// the page has a new engine. O(1) when no input changed.
    pub(crate) fn sync_shadow_engines(&mut self) -> bool {
        if !self.shadow.engines_dirty { return false; }
        self.rebuild_shadow_engines();
        for doc in std::mem::take(&mut self.shadow.restyle_docs) {
            if doc == self.page.doc {
                self.dirty.style = true;
            } else if let Some(frame) = self.frames.by_doc.get(&doc).and_then(|f| self.frames.by_iframe.get_mut(f)) {
                frame.render.dirty_style = true;
            }
        }
        let mut page_built = false;
        for doc in std::mem::take(&mut self.shadow.built_docs) {
            if doc == self.page.doc {
                page_built = true;
            } else if let Some(frame) = self.frames.by_doc.get(&doc).and_then(|f| self.frames.by_iframe.get_mut(f)) {
                frame.render.view.paint_cache.invalidate_hover_filter();
                self.shadow.adopt_registry(doc, &frame.render.style_engine);
            }
        }
        if page_built { self.equip_shadow_engines(); }
        page_built
    }

    /// Hands what the page's engine holds for every tree to the engines of its shadow trees.
    pub(crate) fn equip_shadow_engines(&mut self) {
        self.paint_cache.invalidate_hover_filter();
        // Registered custom properties are the document's, in every shadow tree too.
        self.sync_font_unit_table();
        self.shadow.adopt_registry(self.page.doc, &self.engine);
        for engine in self.shadow.shadow_engines.values_mut() {
            engine.set_scroll_states(self.page.scroll_state.states.clone());
        }
    }

    /// Gives each connected shadow root whose inputs changed the engine another tree has for
    /// them, or a new one: the user-agent sheet, its `<style>` texts, then its adopted sheets,
    /// in that order.
    pub(crate) fn rebuild_shadow_engines(&mut self) {
        let shadow = &mut self.shadow;
        shadow.engines_dirty = false;
        let roots: Vec<(NodeId, NodeId)> = shadow.shadow_style_sources.iter()
            .flat_map(|(&doc, trees)| trees.keys().map(move |&sr| (doc, sr))).collect();
        let connected: HashSet<NodeId> = roots.iter().map(|&(_, sr)| sr).collect();
        let mut fonts_changed = shadow.shadow_engines.iter()
            .any(|(n, e)| !e.font_faces().is_empty() && !connected.contains(&n));
        shadow.shadow_engines.retain(|n| connected.contains(n));
        for (doc, sr) in roots {
            let texts = &shadow.shadow_style_sources[&doc][&sr];
            let adopted: Vec<(u64, u64)> = shadow.shadow_adopted.get(&sr).into_iter().flatten()
                .filter_map(|&(_, id)| shadow.active_sheet(id).map(|s| (id, s.generation))).collect();
            let old = shadow.shadow_engines.inputs(&sr);
            let same_sheets = old.filter(|i| i.doc == doc && i.texts == *texts && i.adopted == adopted);
            // A host can disconnect and reconnect across DOM reconciliations
            // without a style update. Its engine survived, but edits made
            // while detached marked only the tree, not the document's hints.
            if same_sheets.is_some() && self.page.dom.dirty_bits(sr) == 0 { continue; }
            let hints = presentational_hint_css(&self.page.dom, sr);
            if same_sheets.is_some_and(|i| i.hints == hints) { continue; }
            if old.is_some() { shadow.restyle_docs.insert(doc); }
            fonts_changed |= shadow.shadow_engines.get(&sr).is_some_and(|e| !e.font_faces().is_empty());
            let mut inputs = EngineInputs { doc, texts: texts.clone(), adopted, hints };
            let linked = shadow.linked_sheets.get(&sr);
            if linked.is_none() {
                match shadow.shadow_engines.share(sr, inputs) {
                    Ok(()) => continue,
                    Err(unshared) => inputs = unshared,
                }
            }
            shadow.built_docs.insert(doc);
            let mut frame = self.frames.by_doc.get(&doc).and_then(|f| self.frames.by_iframe.get_mut(f));
            if let Some(frame) = &mut frame {
                for css in &inputs.texts { frame.render.view.scan_shadow_css(css); }
            }
            let mut engine = StyleEngine::new();
            crate::view_transitions_css::add_ua_rules(&mut engine);
            let mut sheets: Vec<_> = match linked {
                Some(linked) => linked.iter().map(|sheet| (**sheet).clone()).collect(),
                None => inputs.texts.iter().map(|css| parse_stylesheet(css)).collect(),
            };
            for (id, _) in &inputs.adopted {
                let sheet = &shadow.sheets[id];
                match &mut frame {
                    Some(frame) => frame.render.view.scan_shadow_css(&sheet.raw_css),
                    None => self.page.traits.scan(&sheet.raw_css),
                }
                sheets.push(sheet.parsed.clone());
            }
            // Its `@font-face` families are the tree's own (CSS Scoping §3.5).
            let own = makepad_web_css::scope_font_families(&mut sheets, u64::from(sr.0.get())) || linked.is_some();
            for sheet in sheets { engine.add_author_stylesheet(sheet); }
            fonts_changed |= !engine.font_faces().is_empty();
            if !inputs.hints.is_empty() { engine.set_presentational_hints(parse_stylesheet(&inputs.hints)); }
            shadow.shadow_engines.insert(sr, inputs, engine, own);
        }
        shadow.shadow_engines.retain(|_| true);
        if fonts_changed {
            self.fonts.css_viewport = None;
            self.sync_css_faces();
        }
    }
}

// ----- slot change signals -----

/// Signals the slot `node` is assigned to, if any. Called before a host's
/// child leaves and after one arrives or changes its `slot` attribute.
pub(crate) fn signal_for(h: &mut WebHost, node: NodeId) {
    if let Some(slot) = h.page.dom.assigned_slot(node) { h.shadow.signal_slot(slot); }
}

/// Signals the slots with assigned nodes in `root`'s subtree when it is in
/// a shadow tree: a slot coming or going changes their assignment.
pub(crate) fn signal_slots_in(h: &mut WebHost, root: NodeId) {
    let dom = &h.page.dom;
    if dom.shadow_host(dom.subtree_root(root)).is_none() { return; }
    for node in std::iter::once(root).chain(dom.descendants(root)) {
        if dom.has_assigned_nodes(node) { h.shadow.signal_slot(node); }
    }
}

/// Signals a `<slot>` whose fallback children changed while it has no assigned nodes.
pub(crate) fn signal_slot_if_empty(h: &mut WebHost, node: NodeId) {
    let dom = &h.page.dom;
    if dom.is_element(node, Namespace::Html, "slot") && !dom.has_assigned_nodes(node) {
        h.shadow.signal_slot(node);
    }
}

/// Signals a slot whose `name` changed.
pub(crate) fn signal_renamed(h: &mut WebHost, slot: NodeId) {
    let dom = &h.page.dom;
    if dom.is_element(slot, Namespace::Html, "slot") && dom.shadow_host(dom.subtree_root(slot)).is_some() {
        h.shadow.signal_slot(slot);
    }
}

/// Queues the `slotchange` delivery microtask once for all pending slots.
pub(crate) fn schedule_slotchange(cx: &mut JsContext) -> JsResult<()> {
    let call = with_host(cx, |_, h| {
        if h.shadow.pending_slotchanges.is_empty() || h.shadow.slotchange_queued { return Ok(None); }
        let (Some(i), Some(cb)) = (h.intrinsics, h.shadow.deliver_slotchange_cb) else { return Ok(None) };
        h.shadow.slotchange_queued = true;
        Ok(Some((i.queue_microtask, cb)))
    })?;
    if let Some((queue, cb)) = call {
        cx.call(JsValue::from_obj(queue), JsValue::UNDEFINED, &[JsValue::from_obj(cb)])?;
    }
    Ok(())
}

fn deliver_slotchange(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |_, h| {
        h.shadow.slotchange_queued = false;
        let batch = std::mem::take(&mut h.shadow.pending_slotchanges);
        h.shadow.delivering.extend(batch);
        Ok(())
    })?;
    let result = deliver_batch(cx);
    with_host(cx, |_, h| { h.shadow.delivering.clear(); Ok(()) })?;
    result.map(|_| JsValue::UNDEFINED)
}

fn deliver_batch(cx: &mut JsContext) -> JsResult<()> {
    while let Some(slot) = with_host(cx, |_, h| Ok(h.shadow.delivering.pop_front()))? {
        let pair = with_host(cx, |vm, h| {
            if h.page.dom.node(slot).is_none() { return Ok(None); }
            let target = h.wrap_node(vm, slot);
            vm.temp_roots.push(target);
            let (_, ev) = h.new_event(vm, "Event", LiveEvent::new("slotchange", true, false, JsValue::NULL));
            vm.temp_roots.pop();
            Ok(Some((target, ev)))
        })?;
        if let Some((target, ev)) = pair {
            dispatch(cx, target, ev)?;
        }
    }
    Ok(())
}

// ----- constructable style sheets -----

pub(crate) fn new_style_sheet(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("CSSStyleSheet requires new")); }
    let opts = arg(a, 0);
    let disabled = if opts.is_object() {
        let v = cx.get_named(opts, "disabled")?;
        cx.vm.truthy(v)
    } else { false };
    let base_raw = if opts.is_object() {
        let v = cx.get_named(opts, "baseURL")?;
        if v.is_undefined() { None } else { Some(cx.to_string(v)?.to_string()) }
    } else { None };
    // A MediaList converts to its text.
    let media = if opts.is_object() {
        let v = cx.get_named(opts, "media")?;
        if v.is_undefined() { None } else { Some(cx.to_string(v)?.to_string()) }
    } else { None };
    let fallback = with_host(cx, |vm, h| Ok(h.proto(vm, "CSSStyleSheet")))?;
    let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
    let sheet = with_host(cx, |vm, h| {
        let base_url = match base_raw.as_deref().map(|raw| makepad_web_net::Url::parse_with_base(raw, &h.page.base)) {
            Some(Ok(url)) => Some(url),
            Some(Err(_)) => return Err(h.dom_exception(vm, "NotAllowedError", "The baseURL is not a valid URL")),
            None => None,
        };
        let id = h.fresh_id();
        let document = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
        h.shadow.sheets.insert(id, ConstructedSheet {
            disabled, raw_css: String::new(), parsed: Stylesheet::default(), base_url, generation: 0, imported: false, document,
        });
        Ok(h.alloc_with_proto(vm, HostClass::ConstructedStyleSheet, proto, id, vec![]))
    })?;
    if let Some(media) = media.filter(|m| !m.is_empty()) {
        cx.root(sheet);
        let list = cx.get_named(sheet, "media")?;
        cx.root(list);
        let text = cx.vm.new_string(&media);
        let key = cx.vm.atoms.intern("mediaText");
        cx.set_v(list, key, text)?;
    }
    Ok(sheet)
}

/// The top-level rules of a style sheet text, each as written.
fn split_rules(css: &str) -> Vec<String> {
    let (mut out, mut start, mut depth, mut quote, mut chars) = (Vec::new(), 0, 0usize, None, css.char_indices().peekable());
    while let Some((i, c)) = chars.next() {
        match (quote, c) {
            (Some(q), '\\') if q != '*' => { chars.next(); }
            (Some('*'), '*') if chars.peek().is_some_and(|&(_, n)| n == '/') => { chars.next(); quote = None; }
            (Some(q), c) if q == c && q != '*' => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '/') if chars.peek().is_some_and(|&(_, n)| n == '*') => { chars.next(); quote = Some('*'); }
            (None, '{') => depth += 1,
            (None, '}') | (None, ';') if depth <= 1 => {
                if c == '}' { depth = 0; }
                if depth == 0 {
                    let rule = css[start..=i].trim();
                    if !rule.is_empty() && rule != ";" { out.push(rule.to_string()); }
                    start = i + 1;
                }
            }
            (None, '}') => depth -= 1,
            _ => {}
        }
    }
    out
}

fn set_sheet_text(h: &mut WebHost, id: u64, css: String) {
    let mut parsed = parse_stylesheet(&css);
    let base_url = h.shadow.sheets.get(&id).and_then(|s| s.base_url.clone());
    // Constructed sheets ignore `@import`, in `cssRules` too.
    let css = if parsed.rules.iter().any(|r| matches!(r, CssRule::Import(_))) {
        parsed.rules.retain(|r| !matches!(r, CssRule::Import(_)));
        let is_import = |r: &String| r.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("@import"));
        split_rules(&css).into_iter().filter(|r| !is_import(r)).collect::<Vec<_>>().join("\n")
    } else { css };
    if let Some(ref base) = base_url {
        parsed.rebase_urls(&mut |raw| makepad_web_net::Url::parse_with_base(raw, base).ok().map(|u| u.to_string()));
    }
    h.page.traits.scan(&css);
    if let Some(sheet) = h.shadow.sheets.get_mut(&id) {
        (sheet.raw_css, sheet.parsed) = (css, parsed);
    }
    h.adopted_sheet_changed(id);
}

fn replace_sheet(cx: &mut JsContext, t: JsValue, a: &[JsValue], promised: bool) -> JsResult<JsValue> {
    let text = if a.is_empty() { Err(cx.vm.type_error("replace requires 1 argument")) } else {
        cx.to_string(a[0]).map(|s| s.to_string())
    };
    let result = text.and_then(|text| with_host(cx, |vm, h| {
        if h.try_id(vm, t, HostClass::CssStyleSheet).is_some() {
            return Err(h.dom_exception(vm, "NotAllowedError", "Only a constructed style sheet can be replaced"));
        }
        let id = h.receiver_id(vm, t, HostClass::ConstructedStyleSheet)?;
        if h.shadow.sheets.get(&id).is_some_and(|s| s.imported) {
            return Err(h.dom_exception(vm, "NotAllowedError", "Only a constructed style sheet can be replaced"));
        }
        set_sheet_text(h, id, text);
        Ok(JsValue::UNDEFINED)
    }));
    if !promised { return result; }
    cx.with_temp_roots(|cx| Capability::from_result(cx, result.map(|_| t)))
}

// ----- adoptedStyleSheets -----

/// `adoptedStyleSheets` is one observable array per document or shadow root:
/// each change to it assigns the whole list, which validates it.
const ADOPTED_ARRAY: &str = r##"(function (write) {
"use strict";
const arrays = new WeakMap();
const index = k => typeof k === "string" && /^(0|[1-9][0-9]*)$/.test(k);
// Items are defined, never assigned: an inherited setter must not see the list.
const define = Reflect.defineProperty, has = Object.hasOwn;
const put = (t, k, value) => define(t, k, { __proto__: null, value, writable: true, enumerable: true, configurable: true });
return function (node, items) {
  let entry = arrays.get(node);
  if (!entry) {
    const list = [];
    // A method such as splice() leaves holes between its steps: they adopt nothing.
    const commit = next => write.call(node, next.filter(() => true));
    // The handler inherits nothing: a trap looked up on it must not reach page code.
    const observed = k => index(k) || k === "length";
    const assign = (t, k, v) => {
      const next = t.slice(); next[k] = v; commit(next);
      return index(k) ? put(t, k, v) : Reflect.set(t, k, v);
    };
    const proxy = new Proxy(list, {
      __proto__: null,
      set(t, k, v, r) { return observed(k) ? assign(t, k, v) : Reflect.set(t, k, v); },
      defineProperty(t, k, d) {
        if (!observed(k)) return define(t, k, d);
        // An item and `length` keep the attributes they have in an array.
        const other = (name, value) => has(d, name) && d[name] !== value;
        if (has(d, "get") || has(d, "set") || other("configurable", index(k)) || other("enumerable", index(k))
            || other("writable", true)) return false;
        return !has(d, "value") || assign(t, k, d.value);
      },
      deleteProperty(t, k) {
        if (index(k)) { const next = t.slice(); delete next[k]; commit(next); }
        return Reflect.deleteProperty(t, k);
      },
    });
    arrays.set(node, entry = { list, proxy });
  }
  entry.list.length = 0;
  for (let i = 0; i < items.length; i++) put(entry.list, i, items[i]);
  return entry.proxy;
};
})"##;

/// The realm's cached [`ADOPTED_ARRAY`] instance.
const ADOPTED_HOOK: &str = "AdoptedStyleSheetsArray";

fn adopted_array(cx: &mut JsContext) -> JsResult<ObjId> {
    let (doc, cached) = with_host(cx, |vm, h| {
        let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
        Ok((doc, h.frames.frame_protos.get(&(doc, ADOPTED_HOOK)).copied()))
    })?;
    if let Some(cached) = cached { return Ok(cached); }
    let install = crate::cache_js::compile_function(cx, ADOPTED_ARRAY, "adopted-style-sheets")?;
    let write = cx.vm.new_native_fn("adoptStyleSheets", 1, adopted_set, false);
    let made = cx.call(JsValue::from_obj(install), JsValue::UNDEFINED, &[JsValue::from_obj(write)])?;
    let made = made.as_obj().ok_or_else(|| cx.vm.type_error("adoptedStyleSheets is unavailable"))?;
    with_host(cx, |_, h| { h.frames.frame_protos.insert((doc, ADOPTED_HOOK), made); Ok(()) })?;
    Ok(made)
}

fn adopted_get(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    let items = with_dom_node(cx, t, |vm, h, n| {
        let list = if n == h.page.doc { &h.shadow.document_adopted } else {
            h.shadow.shadow_adopted.get(&n).map_or(&[][..], |v| v)
        };
        let items = list.iter().map(|&(obj, _)| JsValue::from_obj(obj)).collect();
        Ok(JsValue::from_obj(vm.new_array(items)))
    })?;
    let mark = cx.root_mark();
    cx.root(items);
    let array = adopted_array(cx).and_then(|f| cx.call(JsValue::from_obj(f), JsValue::UNDEFINED, &[t, items]));
    cx.root_reset(mark);
    array
}

fn adopted_set(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let n = node_receiver(cx, t)?;
    let mut list: Vec<AdoptedSheet> = Vec::new();
    // `for_each_iterable` drops its roots after each item: the sheets read
    // so far stay traced through `staging` until `list` is stored.
    let mark = with_host(cx, |_, h| Ok(h.shadow.staging.len()))?;
    let read = crate::web_apis::for_each_iterable(cx, arg(a, 0), |cx, v| with_host(cx, |vm, h| {
        let Some(id) = h.try_id(vm, v, HostClass::ConstructedStyleSheet) else {
            return Err(if h.try_id(vm, v, HostClass::CssStyleSheet).is_some() {
                h.dom_exception(vm, "NotAllowedError", "Only constructed style sheets can be adopted")
            } else { vm.type_error("adoptedStyleSheets takes CSSStyleSheet objects") });
        };
        if list.len() >= h.config.max_adopted_stylesheets {
            return Err(h.dom_exception(vm, "QuotaExceededError", "Too many adopted style sheets"));
        }
        if !h.may_adopt_sheet(n, id) {
            return Err(h.dom_exception(vm, "NotAllowedError", "The style sheet was not constructed in this document"));
        }
        let obj = v.as_obj().expect("host object");
        h.shadow.staging.push(obj);
        list.push((obj, id));
        Ok(())
    }));
    let (_, h) = host_parts(cx)?;
    h.shadow.staging.truncate(mark);
    read?;
    if n == h.page.doc {
        h.shadow.document_adopted = list;
        (h.dirty.engine, h.dirty.style) = (true, true);
    } else if h.page.dom.node(n).is_some_and(|x| x.is_shadow_root()) {
        h.shadow.shadow_adopted.insert(n, list);
        h.shadow.engines_dirty = true;
    } else if let Some(iframe) = h.frames.by_doc.get(&n) {
        h.shadow.shadow_adopted.insert(n, list);
        if let Some(frame) = h.frames.by_iframe.get_mut(iframe) { frame.render.dirty_engine = true; }
    }
    Ok(JsValue::UNDEFINED)
}

/// The `adoptedStyleSheets` setter: an array a page already holds follows the assignment.
fn adopted_assign(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    adopted_set(cx, t, a)?;
    let held = with_host(cx, |vm, h| {
        let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
        Ok(h.frames.frame_protos.contains_key(&(doc, ADOPTED_HOOK)))
    })?;
    if held { adopted_get(cx, t)?; }
    Ok(JsValue::UNDEFINED)
}

// ----- elements, shadow roots and slots -----

fn attach_shadow(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let init = arg(a, 0);
    if !init.is_object() { return Err(cx.vm.type_error("attachShadow requires an init dictionary")); }
    let mode = cx.get_named(init, "mode")?;
    let mode = match &*cx.to_string(mode)? {
        "open" => ShadowMode::Open,
        "closed" => ShadowMode::Closed,
        _ => return Err(cx.vm.type_error("attachShadow mode must be 'open' or 'closed'")),
    };
    let mut flag = |key| { let v = cx.get_named(init, key)?; Ok::<_, JsException>(cx.vm.truthy(v)) };
    let (clonable, delegates, serializable) = (flag("clonable")?, flag("delegatesFocus")?, flag("serializable")?);
    let slot_assign_raw = cx.get_named(init, "slotAssignment")?;
    let manual = if slot_assign_raw.is_undefined() {
        false
    } else {
        match &*cx.to_string(slot_assign_raw)? {
            "named" => false,
            "manual" => true,
            _ => return Err(cx.vm.type_error("attachShadow slotAssignment must be 'named' or 'manual'")),
        }
    };
    crate::dom_bindings::maybe_reap_dom(cx, 1)?;
    let (vm, h, n) = node_parts(cx, t)?;
    let dom = &h.page.dom;
    if !dom.element_data(n).is_some_and(|e| is_valid_shadow_host_tag(e.ns, &e.tag)) {
        return Err(h.dom_exception(vm, "NotSupportedError", "This element does not support attachShadow"));
    }
    if h.element_definition(n).is_some_and(|d| d.shadow_disabled) {
        return Err(h.dom_exception(vm, "NotSupportedError", "This element's definition disables shadow"));
    }
    if dom.shadow_root(n).is_some() {
        return Err(h.dom_exception(vm, "NotSupportedError", "The element already hosts a shadow tree"));
    }
    let (mut depth, mut root) = (0usize, dom.subtree_root(n));
    while let Some(host) = dom.shadow_host(root) {
        depth += 1;
        root = dom.subtree_root(host);
    }
    if depth >= h.config.max_shadow_depth { return Err(vm.range_error("Shadow tree nesting limit exceeded")); }
    if dom.node_count() >= h.config.max_dom_nodes { return Err(vm.range_error("DOM node limit exceeded")); }
    let slot_assignment = if manual { SlotAssignmentMode::Manual } else { SlotAssignmentMode::Named };
    let options = ShadowRootOptions { mode, delegates_focus: delegates, slot_assignment, clonable, serializable };
    let sr = h.page.dom.attach_shadow_with_options(n, options)
        .map_err(|_| h.dom_exception(vm, "NotSupportedError", "attachShadow failed"))?;
    if !h.page.dom.element_data(n).is_some_and(|e| e.custom_defined) { h.shadow.attached_early.insert(sr); }
    // The DOM marks the host's document, whose next styling reads the new tree's sheets.
    Ok(h.wrap_node(vm, sr))
}

fn get(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h, n) = node_parts(cx, t)?;
    let dom = &h.page.dom;
    let open = |sr: NodeId| dom.shadow_mode(sr) == Some(ShadowMode::Open);
    let node = match key {
        "shadowRoot" => dom.shadow_root(n).filter(|&sr| open(sr)),
        "assignedSlot" => {
            dom.assigned_slot(n).filter(|&s| open(dom.subtree_root(s)))
        }
        "host" => dom.shadow_host(n),
        "activeElement" => h.input.focus.filter(|&f| f != n && dom.is_shadow_including_ancestor(n, f))
            .map(|f| dom.retarget(f, n)),
        "mode" => return Ok(vm.new_string(if open(n) { "open" } else { "closed" })),
        "slotAssignment" => return Ok(vm.new_string(
            if dom.shadow_slot_assignment(n) == Some(SlotAssignmentMode::Manual) { "manual" } else { "named" })),
        "delegatesFocus" => return Ok(JsValue::from_bool(dom.shadow_delegates_focus(n))),
        "clonable" => return Ok(JsValue::from_bool(dom.shadow_clonable(n))),
        "serializable" => return Ok(JsValue::from_bool(dom.shadow_serializable(n))),
        _ => return Ok(vm.new_string(dom.get_attr(n, key).unwrap_or(""))),
    };
    Ok(node.map_or(JsValue::NULL, |n| h.wrap_node(vm, n)))
}

/// `getHTML({ serializableShadowRoots, shadowRoots })` of an element or a shadow root.
fn get_html(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let options = arg(a, 0);
    let (mut serializable, mut given) = (false, JsValue::UNDEFINED);
    if options.is_object() {
        let v = cx.get_named(options, "serializableShadowRoots")?;
        serializable = cx.vm.truthy(v);
        given = cx.get_named(options, "shadowRoots")?;
    } else if !options.is_nullish() {
        return Err(cx.vm.type_error("getHTML options must be an object"));
    }
    let mut roots = Vec::new();
    if !given.is_undefined() {
        cx.root(given);
        crate::web_apis::for_each_iterable(cx, given, |cx, v| with_dom_node(cx, v, |vm, h, n| {
            if h.page.dom.shadow_mode(n).is_none() { return Err(vm.type_error("shadowRoots takes ShadowRoot objects")); }
            roots.push(n);
            Ok(())
        }))?;
    }
    let (vm, h, n) = node_parts(cx, t)?;
    let options = HtmlSerializeOptions { scripting: true, serializable_shadow_roots: serializable, shadow_roots: &roots };
    Ok(vm.new_string(&h.page.dom.serialize_children_with_options(n, options)))
}

fn set_reflected(cx: &mut JsContext, t: JsValue, a: &[JsValue], key: &str) -> JsResult<JsValue> {
    let value = cx.to_string(arg(a, 0))?;
    with_dom_node(cx, t, |_, h, n| {
        crate::custom_elements_js::set_attr(h, n, key, Some(&value));
        Ok(())
    })?;
    crate::custom_elements_js::mutated(cx, JsValue::UNDEFINED)
}

fn slot_assign(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    with_dom_node(cx, t, |vm, h, slot| {
        if !h.page.dom.is_element(slot, Namespace::Html, "slot") {
            return Err(vm.type_error("Illegal invocation"));
        }
        let mut nodes = Vec::new();
        for &v in a {
            let n = h.node(vm, v, HostClass::Node)?;
            if h.page.dom.node(n).is_some_and(|nd| nd.is_element() || nd.is_text()) && !nodes.contains(&n) {
                nodes.push(n);
            }
        }
        // Slots that lose a node to this one change too.
        let losers: Vec<NodeId> = nodes.iter().filter_map(|&n| {
            let sr = h.page.dom.shadow_root(h.page.dom.parent(n)?)?;
            let manual = h.page.dom.shadow_slot_assignment(sr) == Some(SlotAssignmentMode::Manual);
            let from = if manual { h.page.dom.assigned_slot(n) } else { None };
            from.filter(|&s| s != slot)
        }).collect();
        h.page.dom.assign_slot(slot, &nodes);
        for other in losers { h.shadow.signal_slot(other); }
        crate::interaction::refresh_focus_within(h);
        h.dirty.style = true;
        h.dirty.layout = true;
        h.shadow.signal_slot(slot);
        Ok(JsValue::UNDEFINED)
    })?;
    schedule_slotchange(cx)?;
    Ok(JsValue::UNDEFINED)
}

fn assigned(cx: &mut JsContext, t: JsValue, a: &[JsValue], elements: bool) -> JsResult<JsValue> {
    let opts = arg(a, 0);
    let flatten = if opts.is_object() { let v = cx.get_named(opts, "flatten")?; cx.vm.truthy(v) } else { false };
    let (vm, h, n) = node_parts(cx, t)?;
    let dom = &h.page.dom;
    let nodes: Vec<NodeId> = dom.assigned_nodes(n, flatten).into_iter()
        .filter(|&c| !elements || dom.element_data(c).is_some()).collect();
    let mark = vm.temp_roots.len();
    let items: Vec<JsValue> = nodes.into_iter().map(|c| { let w = h.wrap_node(vm, c); vm.temp_roots.push(w); w }).collect();
    let array = JsValue::from_obj(vm.new_array(items));
    vm.temp_roots.truncate(mark);
    Ok(array)
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let el = h.bootstrap_root_proto("Element");
    method(vm, el, "attachShadow", 1, attach_shadow);
    method(vm, el, "getHTML", 0, get_html);
    accessor(vm, el, "shadowRoot", Some(|cx, t, _| get(cx, t, "shadowRoot")), None);
    accessor(vm, el, "slot", Some(|cx, t, _| get(cx, t, "slot")), Some(|cx, t, a| set_reflected(cx, t, a, "slot")));
    for p in [el, h.bootstrap_root_proto("Text")] {
        accessor(vm, p, "assignedSlot", Some(|cx, t, _| get(cx, t, "assignedSlot")), None);
    }
    let sr = h.bootstrap_root_proto("ShadowRoot");
    method(vm, sr, "getHTML", 0, get_html);
    for key in ["host", "mode", "delegatesFocus", "activeElement", "slotAssignment", "clonable", "serializable"] {
        let cb: NativeCallback = match key {
            "host" => |cx, t, _| get(cx, t, "host"),
            "mode" => |cx, t, _| get(cx, t, "mode"),
            "delegatesFocus" => |cx, t, _| get(cx, t, "delegatesFocus"),
            "slotAssignment" => |cx, t, _| get(cx, t, "slotAssignment"),
            "clonable" => |cx, t, _| get(cx, t, "clonable"),
            "serializable" => |cx, t, _| get(cx, t, "serializable"),
            _ => |cx, t, _| get(cx, t, "activeElement"),
        };
        accessor(vm, sr, key, Some(cb), None);
    }
    crate::events_js::event_handlers!(vm, sr; "slotchange");
    accessor(vm, sr, "fullscreenElement", Some(|cx, t, _| with_dom_node(cx, t, |vm, h, root| {
        // The fullscreen element retargeted to this tree, if it is in it.
        let found = h.media.fullscreen_element.map(|n| h.page.dom.retarget(n, root))
            .filter(|&n| h.page.dom.subtree_root(n) == root);
        Ok(found.map_or(JsValue::NULL, |n| h.wrap_node(vm, n)))
    })), Some(|cx, t, _| {
        node_receiver(cx, t)?;
        Ok(JsValue::UNDEFINED)
    }));
    for p in [sr, h.bootstrap_root_proto("Document")] {
        accessor(vm, p, "adoptedStyleSheets", Some(|cx, t, _| adopted_get(cx, t)), Some(adopted_assign));
    }
    let slot = h.bootstrap_root_proto("HTMLSlotElement");
    accessor(vm, slot, "name", Some(|cx, t, _| get(cx, t, "name")), Some(|cx, t, a| set_reflected(cx, t, a, "name")));
    method(vm, slot, "assignedNodes", 0, |cx, t, a| assigned(cx, t, a, false));
    method(vm, slot, "assignedElements", 0, |cx, t, a| assigned(cx, t, a, true));
    method(vm, slot, "assign", 0, slot_assign);
    let sheet = h.bootstrap_root_proto("CSSStyleSheet");
    method(vm, sheet, "replaceSync", 1, |cx, t, a| replace_sheet(cx, t, a, false));
    method(vm, sheet, "replace", 1, |cx, t, a| replace_sheet(cx, t, a, true));
    h.shadow.deliver_slotchange_cb = Some(vm.new_native_fn("deliverSlotChange", 0, deliver_slotchange, false));
}

/// The node id a host object of a DOM wrapper class names.
pub(crate) fn node_id(id: u64) -> NodeId {
    NodeId(NonZeroU32::new(id as u32).expect("DOM node id"))
}
