//! Shadow DOM's script side: `attachShadow`, `ShadowRoot`, `HTMLSlotElement`
//! and `slotchange`, constructable `CSSStyleSheet` with `adoptedStyleSheets`,
//! and the per-shadow-root style engines the cascade matches shadow trees in.
//!
//! Cost: a style engine is rebuilt only for a shadow root whose `<style>`
//! texts or adopted sheets changed; slot signals cost one walk of the shadow
//! tree they are in.
use crate::events_js::{dispatch, LiveEvent};
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, field, method, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, NativeCallback, ObjId};
use makepad_web_css::{parse_stylesheet, CssRule, StyleEngine, Stylesheet};
use makepad_web_dom::{is_valid_shadow_host_tag, Namespace, NodeId, ShadowMode};
use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroU32;

/// A sheet made by `new CSSStyleSheet()`.
pub(crate) struct ConstructedSheet {
    pub raw_css: String,
    pub parsed: Stylesheet,
    pub generation: u64,
}

/// An adopted sheet: its wrapper, for the collector, and its id in `sheets`.
pub(crate) type AdoptedSheet = (ObjId, u64);

#[derive(Default)]
pub(crate) struct DocumentShadow {
    pub sheets: HashMap<u64, ConstructedSheet>,
    pub document_adopted: Vec<AdoptedSheet>,
    pub shadow_adopted: HashMap<NodeId, Vec<AdoptedSheet>>,
    /// Every connected shadow root and the texts of its `<style>` elements.
    pub shadow_style_sources: HashMap<NodeId, Vec<String>>,
    pub shadow_engines: HashMap<NodeId, StyleEngine>,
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
    /// What each engine in `shadow_engines` was built from.
    built: HashMap<NodeId, (Vec<String>, Vec<(u64, u64)>)>,
    next_generation: u64,
}

impl DocumentShadow {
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

    pub fn prune_nodes(&mut self, freed: &HashSet<NodeId>) {
        self.shadow_adopted.retain(|n, _| !freed.contains(n));
        self.shadow_style_sources.retain(|n, _| !freed.contains(n));
        self.shadow_engines.retain(|n, _| !freed.contains(n));
        self.built.retain(|n, _| !freed.contains(n));
        self.pending_slotchanges.retain(|n| !freed.contains(n));
        self.delivering.retain(|n| !freed.contains(n));
    }

    fn adopts(&self, id: u64) -> (bool, bool) {
        let doc = self.document_adopted.iter().any(|s| s.1 == id);
        (doc, self.shadow_adopted.values().flatten().any(|s| s.1 == id))
    }
}

impl WebHost {
    /// Rebuilds the engine of each connected shadow root whose inputs
    /// changed: the user-agent sheet, its `<style>` texts, then its adopted
    /// sheets, in that order.
    pub(crate) fn rebuild_shadow_engines(&mut self) {
        let shadow = &mut self.shadow;
        shadow.engines_dirty = false;
        let roots: Vec<NodeId> = shadow.shadow_style_sources.keys().copied().collect();
        shadow.shadow_engines.retain(|n, _| shadow.shadow_style_sources.contains_key(n));
        shadow.built.retain(|n, _| shadow.shadow_style_sources.contains_key(n));
        for sr in roots {
            let texts = shadow.shadow_style_sources[&sr].clone();
            let adopted: Vec<(u64, u64)> = shadow.shadow_adopted.get(&sr).into_iter().flatten()
                .filter_map(|&(_, id)| shadow.sheets.get(&id).map(|s| (id, s.generation))).collect();
            let inputs = (texts, adopted);
            if shadow.built.get(&sr) == Some(&inputs) && shadow.shadow_engines.contains_key(&sr) { continue; }
            let mut engine = StyleEngine::new();
            for css in &inputs.0 { engine.add_author_stylesheet(parse_stylesheet(css)); }
            for (id, _) in &inputs.1 {
                let sheet = &shadow.sheets[id];
                self.page.traits.scan(&sheet.raw_css);
                engine.add_author_stylesheet(sheet.parsed.clone());
            }
            shadow.shadow_engines.insert(sr, engine);
            shadow.built.insert(sr, inputs);
        }
    }
}

// ----- slot change signals -----

fn signal_slot(h: &mut WebHost, slot: NodeId) {
    if !h.shadow.pending_slotchanges.contains(&slot) { h.shadow.pending_slotchanges.push_back(slot); }
}

/// Signals the slot `node` is assigned to, if any. Called before a host's
/// child leaves and after one arrives or changes its `slot` attribute.
pub(crate) fn signal_for(h: &mut WebHost, node: NodeId) {
    if let Some(slot) = h.page.dom.assigned_slot(node) { signal_slot(h, slot); }
}

/// Signals the slots with assigned nodes in `root`'s subtree when it is in
/// a shadow tree: a slot coming or going changes their assignment.
pub(crate) fn signal_slots_in(h: &mut WebHost, root: NodeId) {
    let dom = &h.page.dom;
    if dom.shadow_host(dom.subtree_root(root)).is_none() { return; }
    let slots: Vec<NodeId> = std::iter::once(root).chain(dom.descendants(root))
        .filter(|&n| dom.is_element(n, Namespace::Html, "slot") && !dom.assigned_nodes(n, false).is_empty()).collect();
    for slot in slots { signal_slot(h, slot); }
}

/// Signals a slot whose `name` changed.
pub(crate) fn signal_renamed(h: &mut WebHost, slot: NodeId) {
    let dom = &h.page.dom;
    if dom.is_element(slot, Namespace::Html, "slot") && dom.shadow_host(dom.subtree_root(slot)).is_some() {
        signal_slot(h, slot);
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
            let mark = cx.root_mark();
            cx.root(target);
            cx.root(ev);
            let r = dispatch(cx, target, ev);
            cx.root_reset(mark);
            r?;
        }
    }
    Ok(())
}

// ----- constructable style sheets -----

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    match name {
        "CSSStyleSheet" => Some(|cx, _, _| {
            if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("CSSStyleSheet requires new")); }
            let fallback = with_host(cx, |_, h| Ok(h.protos["CSSStyleSheet"]))?;
            let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
            with_host(cx, |vm, h| {
                let id = h.fresh_id();
                h.shadow.sheets.insert(id, ConstructedSheet { raw_css: String::new(), parsed: Stylesheet::default(), generation: 0 });
                Ok(h.alloc_with_proto(vm, HostClass::ConstructedStyleSheet, proto, id, vec![]))
            })
        }),
        _ => None,
    }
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
    // Constructed sheets ignore `@import`, in `cssRules` too.
    let css = if parsed.rules.iter().any(|r| matches!(r, CssRule::Import(_))) {
        parsed.rules.retain(|r| !matches!(r, CssRule::Import(_)));
        let is_import = |r: &String| r.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("@import"));
        split_rules(&css).into_iter().filter(|r| !is_import(r)).collect::<Vec<_>>().join("\n")
    } else { css };
    h.page.traits.scan(&css);
    h.shadow.next_generation += 1;
    let generation = h.shadow.next_generation;
    if let Some(sheet) = h.shadow.sheets.get_mut(&id) { *sheet = ConstructedSheet { raw_css: css, parsed, generation }; }
    let (doc, shadow) = h.shadow.adopts(id);
    h.dirty.engine |= doc;
    h.shadow.engines_dirty |= shadow;
}

pub(crate) fn sheet_op(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let text = if matches!(op, "replace" | "replaceSync" | "insertRule") { Some(cx.to_string(arg(a, 0))?.to_string()) } else { None };
    let index = match op {
        "insertRule" => Some(if a.len() > 1 { cx.to_uint32(a[1])? } else { 0 }),
        "deleteRule" => Some(cx.to_uint32(arg(a, 0))?),
        _ => None,
    };
    let result = with_host(cx, |vm, h| {
        if h.try_id(vm, t, HostClass::CssStyleSheet).is_some() {
            return Err(h.dom_exception(vm, "NotAllowedError", "Only a constructed style sheet can be replaced"));
        }
        let id = h.receiver_id(vm, t, HostClass::ConstructedStyleSheet)?;
        let raw = h.shadow.sheets.get(&id).map(|s| s.raw_css.clone()).unwrap_or_default();
        let mut rules = split_rules(&raw);
        match op {
            "cssRules" => {
                let items = rules.iter().map(|r| {
                    let obj = vm.new_object();
                    vm.temp_roots.push(JsValue::from_obj(obj));
                    let text = vm.new_string(r);
                    field(vm, obj, "cssText", text);
                    JsValue::from_obj(obj)
                }).collect::<Vec<_>>();
                let array = JsValue::from_obj(vm.new_array(items.clone()));
                vm.temp_roots.truncate(vm.temp_roots.len() - items.len());
                return Ok(array);
            }
            "insertRule" | "deleteRule" => {
                let i = index.unwrap_or(0) as usize;
                if i > rules.len() || (op == "deleteRule" && i == rules.len()) {
                    return Err(h.dom_exception(vm, "IndexSizeError", "Rule index out of range"));
                }
                if op == "deleteRule" { rules.remove(i); } else {
                    let rule = text.clone().unwrap_or_default();
                    let parsed = parse_stylesheet(&rule);
                    if parsed.rules.len() != 1 || split_rules(&rule).len() != 1 || matches!(parsed.rules[0], CssRule::Import(_)) {
                        return Err(h.dom_exception(vm, "SyntaxError", "Failed to parse the rule"));
                    }
                    rules.insert(i, rule.trim().to_string());
                }
                set_sheet_text(h, id, rules.join("\n"));
                Ok(if op == "insertRule" { JsValue::number(i as f64) } else { JsValue::UNDEFINED })
            }
            _ => { set_sheet_text(h, id, text.unwrap_or_default()); Ok(JsValue::UNDEFINED) }
        }
    });
    if op != "replace" { return result; }
    let mark = cx.root_mark();
    if let Err(JsException::Thrown(e)) = result { cx.root(e); }
    let promise = Capability::new(cx).and_then(|cap| cap.settle(cx, result.map(|_| t)));
    cx.root_reset(mark);
    promise
}

// ----- adoptedStyleSheets -----

fn adopted_get(cx: &mut JsContext, t: JsValue) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let list = if n == h.page.doc { &h.shadow.document_adopted } else {
            h.shadow.shadow_adopted.get(&n).map_or(&[][..], |v| v)
        };
        let items = list.iter().map(|&(obj, _)| JsValue::from_obj(obj)).collect();
        Ok(JsValue::from_obj(vm.new_array(items)))
    })
}

fn adopted_set(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let n = with_host(cx, |vm, h| h.node(vm, t, HostClass::Node))?;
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
        let obj = v.as_obj().expect("host object");
        h.shadow.staging.push(obj);
        list.push((obj, id));
        Ok(())
    }));
    with_host(cx, |_, h| {
        h.shadow.staging.truncate(mark);
        read?;
        if n == h.page.doc { h.shadow.document_adopted = list; h.dirty.engine = true; }
        else if h.page.dom.node(n).is_some_and(|x| x.is_shadow_root()) {
            h.shadow.shadow_adopted.insert(n, list);
            h.shadow.engines_dirty = true;
        }
        h.dirty.style = true;
        Ok(JsValue::UNDEFINED)
    })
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
    let delegates = cx.get_named(init, "delegatesFocus")?;
    let delegates = cx.vm.truthy(delegates);
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let dom = &h.page.dom;
        if !dom.element_data(n).is_some_and(|e| is_valid_shadow_host_tag(e.ns, &e.tag)) {
            return Err(h.dom_exception(vm, "NotSupportedError", "This element does not support attachShadow"));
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
        let sr = h.page.dom.attach_shadow(n, mode, delegates)
            .map_err(|_| h.dom_exception(vm, "NotSupportedError", "attachShadow failed"))?;
        h.shadow.engines_dirty = true;
        h.dirty.style = true;
        Ok(h.wrap_node(vm, sr))
    })
}

fn get(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let dom = &h.page.dom;
        let open = |sr: NodeId| dom.shadow_mode(sr) == Some(ShadowMode::Open);
        let node = match key {
            "shadowRoot" => dom.shadow_root(n).filter(|&sr| open(sr)),
            "assignedSlot" => dom.assigned_slot(n).filter(|&s| open(dom.subtree_root(s))),
            "host" => dom.shadow_host(n),
            "activeElement" => h.input.focus.filter(|&f| f != n && dom.is_shadow_including_ancestor(n, f))
                .map(|f| dom.retarget(f, n)),
            "mode" => return Ok(vm.new_string(if open(n) { "open" } else { "closed" })),
            "delegatesFocus" => return Ok(JsValue::from_bool(dom.shadow_delegates_focus(n))),
            _ => return Ok(vm.new_string(dom.get_attr(n, key).unwrap_or(""))),
        };
        Ok(node.map_or(JsValue::NULL, |n| h.wrap_node(vm, n)))
    })
}

fn set_reflected(cx: &mut JsContext, t: JsValue, a: &[JsValue], key: &str) -> JsResult<JsValue> {
    let value = cx.to_string(arg(a, 0))?;
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        crate::custom_elements_js::set_attr(h, n, key, Some(&value));
        Ok(())
    })?;
    crate::custom_elements_js::mutated(cx, JsValue::UNDEFINED)
}

fn assigned(cx: &mut JsContext, t: JsValue, a: &[JsValue], elements: bool) -> JsResult<JsValue> {
    let opts = arg(a, 0);
    let flatten = if opts.is_object() { let v = cx.get_named(opts, "flatten")?; cx.vm.truthy(v) } else { false };
    with_host(cx, |vm, h| {
        let n = h.node(vm, t, HostClass::Node)?;
        let dom = &h.page.dom;
        let nodes: Vec<NodeId> = dom.assigned_nodes(n, flatten).into_iter()
            .filter(|&c| !elements || dom.element_data(c).is_some()).collect();
        let mark = vm.temp_roots.len();
        let items: Vec<JsValue> = nodes.into_iter().map(|c| { let w = h.wrap_node(vm, c); vm.temp_roots.push(w); w }).collect();
        let array = JsValue::from_obj(vm.new_array(items));
        vm.temp_roots.truncate(mark);
        Ok(array)
    })
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let el = h.protos["Element"];
    method(vm, el, "attachShadow", 1, attach_shadow);
    accessor(vm, el, "shadowRoot", Some(|cx, t, _| get(cx, t, "shadowRoot")), None);
    accessor(vm, el, "slot", Some(|cx, t, _| get(cx, t, "slot")), Some(|cx, t, a| set_reflected(cx, t, a, "slot")));
    for p in [el, h.protos["Text"]] {
        accessor(vm, p, "assignedSlot", Some(|cx, t, _| get(cx, t, "assignedSlot")), None);
    }
    let sr = h.protos["ShadowRoot"];
    for key in ["host", "mode", "delegatesFocus", "activeElement"] {
        let cb: NativeCallback = match key {
            "host" => |cx, t, _| get(cx, t, "host"),
            "mode" => |cx, t, _| get(cx, t, "mode"),
            "delegatesFocus" => |cx, t, _| get(cx, t, "delegatesFocus"),
            _ => |cx, t, _| get(cx, t, "activeElement"),
        };
        accessor(vm, sr, key, Some(cb), None);
    }
    for p in [sr, h.protos["Document"]] {
        accessor(vm, p, "adoptedStyleSheets", Some(|cx, t, _| adopted_get(cx, t)), Some(adopted_set));
    }
    let slot = h.protos["HTMLSlotElement"];
    accessor(vm, slot, "name", Some(|cx, t, _| get(cx, t, "name")), Some(|cx, t, a| set_reflected(cx, t, a, "name")));
    method(vm, slot, "assignedNodes", 0, |cx, t, a| assigned(cx, t, a, false));
    method(vm, slot, "assignedElements", 0, |cx, t, a| assigned(cx, t, a, true));
    let sheet = h.protos["CSSStyleSheet"];
    method(vm, sheet, "replaceSync", 1, |cx, t, a| sheet_op(cx, t, a, "replaceSync"));
    method(vm, sheet, "replace", 1, |cx, t, a| sheet_op(cx, t, a, "replace"));
    h.shadow.deliver_slotchange_cb = Some(vm.new_native_fn("deliverSlotChange", 0, deliver_slotchange, false));
}

/// The node id a host object of a DOM wrapper class names.
pub(crate) fn node_id(id: u64) -> NodeId {
    NodeId(NonZeroU32::new(id as u32).expect("DOM node id"))
}
