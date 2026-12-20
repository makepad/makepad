//! DOM-M7: shadow trees, declarative shadow DOM, slots and the flat tree,
//! composed event paths, and the node algorithms that clone, order and
//! normalize subtrees.

use makepad_web_dom::{
    composed_path_for, compute_composed_event_path, is_valid_shadow_host_tag, Dom, DomError, Event,
    EventDispatch, EventPhase, HtmlParser, ListenerId, ListenerOptions, MutationKind, MutationObserverInit,
    Namespace, NodeId, ObserverId, ShadowMode, DOCUMENT_POSITION_CONTAINED_BY, DOCUMENT_POSITION_CONTAINS,
    DOCUMENT_POSITION_DISCONNECTED, DOCUMENT_POSITION_FOLLOWING, DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC,
    DOCUMENT_POSITION_PRECEDING,
};

fn el(dom: &mut Dom, parent: NodeId, tag: &str) -> NodeId {
    let e = dom.create_element(Namespace::Html, tag);
    dom.append_child(parent, e).unwrap();
    e
}

fn text(dom: &mut Dom, parent: NodeId, data: &str) -> NodeId {
    let t = dom.create_text(data);
    dom.append_child(parent, t).unwrap();
    t
}

fn by_id(dom: &Dom, root: NodeId, id: &str) -> NodeId {
    dom.get_element_by_id(root, id).unwrap_or_else(|| panic!("no #{id}"))
}

/// A document holding `<html>`, and that element.
fn document() -> (Dom, NodeId, NodeId) {
    let (mut dom, doc) = Dom::new_document();
    let html = el(&mut dom, doc, "html");
    (dom, doc, html)
}

fn observe_all(dom: &mut Dom, target: NodeId) -> ObserverId {
    let init = MutationObserverInit { child_list: true, character_data: true, attributes: true, subtree: true, ..Default::default() };
    dom.observe(ObserverId(1), target, init);
    ObserverId(1)
}

#[test]
fn attach_shadow_allowlist_and_duplicate_rejection() {
    for (tag, ok) in [("span", true), ("x-y", true), ("my-el-2", true), ("a", false), ("input", false),
        ("x-Y", false), ("1-a", false), ("font-face", false), ("annotation-xml", false), ("xy", false)] {
        assert_eq!(is_valid_shadow_host_tag(Namespace::Html, tag), ok, "{tag}");
    }
    assert!(!is_valid_shadow_host_tag(Namespace::Svg, "div"), "only HTML elements host shadow trees");
    let (mut dom, _, html) = document();
    let host = el(&mut dom, html, "div");
    let shadow = dom.attach_shadow(host, ShadowMode::Closed, true).unwrap();
    assert_eq!(dom.shadow_root(host), Some(shadow));
    assert_eq!(dom.shadow_host(shadow), Some(host));
    assert_eq!(dom.shadow_mode(shadow), Some(ShadowMode::Closed));
    assert!(dom.shadow_delegates_focus(shadow));
    let node = dom.node(shadow).unwrap();
    assert!(node.is_shadow_root() && !node.is_fragment() && node.parent.is_none());
    assert_eq!(dom.attach_shadow(host, ShadowMode::Open, false), Err(DomError::HierarchyRequest), "second root");
    let input = el(&mut dom, html, "input");
    assert_eq!(dom.attach_shadow(input, ShadowMode::Open, false), Err(DomError::HierarchyRequest));
    let t = text(&mut dom, host, "x");
    assert_eq!(dom.attach_shadow(t, ShadowMode::Open, false), Err(DomError::HierarchyRequest));
    let custom = el(&mut dom, html, "x-card");
    let open = dom.attach_shadow(custom, ShadowMode::Open, false).unwrap();
    assert!(!dom.shadow_delegates_focus(open) && dom.shadow_mode(open) == Some(ShadowMode::Open));
    assert_eq!(dom.shadow_host(host), None, "an element is no shadow root");
}

#[test]
fn shadow_root_cannot_be_inserted_as_child_or_cycle() {
    let (mut dom, _, html) = document();
    let outer = el(&mut dom, html, "div");
    let host = el(&mut dom, outer, "div");
    let shadow = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
    let other = el(&mut dom, html, "div");
    // Per WHATWG DOM §4.2.3 & §4.8, ShadowRoot inherits from DocumentFragment:
    // inserting it into another element unpacks its children while the shadow
    // root itself stays parentless and attached to its host.
    let moved = el(&mut dom, shadow, "span");
    dom.append_child(other, shadow).unwrap();
    assert_eq!(dom.parent(shadow), None, "a shadow root itself never becomes a child");
    assert_eq!(dom.shadow_root(host), Some(shadow));
    assert_eq!(dom.children(shadow).count(), 0);
    assert_eq!(dom.children(other).collect::<Vec<_>>(), [moved]);
    assert_eq!(dom.append_child(shadow, shadow), Err(DomError::HierarchyRequest), "shadow root into itself");
    assert_eq!(dom.append_child(shadow, host), Err(DomError::HierarchyRequest), "host into its own shadow tree");
    assert_eq!(dom.append_child(shadow, outer), Err(DomError::HierarchyRequest), "host's ancestor into it");
    let inner = el(&mut dom, shadow, "p");
    assert_eq!(dom.append_child(inner, shadow), Err(DomError::HierarchyRequest), "shadow root into descendant");
    let frag = dom.create_fragment();
    let a = text(&mut dom, frag, "a");
    let b = text(&mut dom, frag, "b");
    dom.append_child(shadow, frag).unwrap();
    assert_eq!(dom.children(shadow).collect::<Vec<_>>(), [inner, a, b]);
    assert_eq!(dom.append_child(inner, outer), Err(DomError::HierarchyRequest), "cycle through the host");
    let doctype = dom.create_doctype("html", "", "");
    assert_eq!(dom.append_child(shadow, doctype), Err(DomError::HierarchyRequest));
    assert_eq!(dom.text_content(shadow), "ab");
}

#[test]
fn declarative_shadow_dom_open_closed_and_delegates_focus() {
    let (dom, doc) = HtmlParser::parse_document(concat!(
        "<body><div id=a><template shadowrootmode=\"open\"><p>in</p><slot></slot></template><span>light</span></div>",
        "<x-el id=b><template shadowrootmode=CLOSED shadowrootdelegatesfocus>s</template></x-el>",
        "<div id=c><template shadowrootmode=bogus>t</template></div>",
        "<button id=d><template shadowrootmode=open>x</template></button>",
        "<div id=e><template shadowrootmode=open>1</template><template shadowrootmode=open>2</template></div>",
        "<div id=f><template>plain</template></div></body>",
    ));
    let a = by_id(&dom, doc, "a");
    let sa = dom.shadow_root(a).expect("open declarative root");
    assert_eq!(dom.shadow_mode(sa), Some(ShadowMode::Open));
    assert!(!dom.shadow_delegates_focus(sa));
    assert_eq!(dom.serialize_children(sa), "<p>in</p><slot></slot>");
    assert_eq!(dom.serialize_children(a), "<span>light</span>", "the template is consumed");
    let b = by_id(&dom, doc, "b");
    let sb = dom.shadow_root(b).expect("closed declarative root");
    assert_eq!(dom.shadow_mode(sb), Some(ShadowMode::Closed));
    assert!(dom.shadow_delegates_focus(sb));
    assert_eq!(dom.text_content(sb), "s");
    for id in ["c", "d", "f"] {
        let n = by_id(&dom, doc, id);
        assert_eq!(dom.shadow_root(n), None, "#{id}");
        assert_eq!(dom.children(n).count(), 1, "#{id} keeps its template");
    }
    let e = by_id(&dom, doc, "e");
    assert_eq!(dom.text_content(dom.shadow_root(e).unwrap()), "1");
    let kept = dom.first_child(e).unwrap();
    assert_eq!(dom.text_content(dom.template_content(kept).unwrap()), "2", "a second root stays a template");

    let (mut dom, _) = Dom::new_document();
    let frag = HtmlParser::parse_fragment(&mut dom, "div", Namespace::Html, "<div><template shadowrootmode=open>x</template></div>");
    let div = dom.first_child(frag).unwrap();
    assert_eq!(dom.shadow_root(div), None, "no declarative roots in fragment parsing");
    assert_eq!(dom.children(div).count(), 1);
}

#[test]
fn is_connected_subtree_root_and_composed_root() {
    let (mut dom, doc, html) = document();
    let host = el(&mut dom, html, "div");
    let shadow = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
    let p = el(&mut dom, shadow, "p");
    dom.set_attr(p, "id", "inner");
    let t = text(&mut dom, p, "t");
    assert!(dom.is_connected(doc, p) && dom.is_connected(doc, t) && dom.is_connected(doc, shadow));
    assert_eq!(dom.subtree_root(t), shadow);
    assert_eq!(dom.composed_root(t), doc);
    assert!(dom.is_shadow_including_ancestor(doc, t) && dom.is_shadow_including_ancestor(host, t));
    assert!(!dom.is_shadow_including_ancestor(shadow, host));
    assert_eq!(dom.get_element_by_id(doc, "inner"), None, "a shadow tree is its own id scope");
    assert_eq!(dom.get_element_by_id(shadow, "inner"), Some(p));
    let template = el(&mut dom, shadow, "template");
    let content = dom.template_content(template).unwrap();
    let inert = el(&mut dom, content, "b");
    assert!(!dom.is_connected(doc, inert), "template contents are not connected");
    assert_eq!(dom.composed_root(inert), content);
    // Retargeting climbs out of shadow trees that do not hold the other node.
    let inner_host = el(&mut dom, shadow, "span");
    let shadow2 = dom.attach_shadow(inner_host, ShadowMode::Closed, false).unwrap();
    let q = el(&mut dom, shadow2, "i");
    assert_eq!(dom.retarget(p, host), host);
    assert_eq!(dom.retarget(p, t), p);
    assert_eq!(dom.retarget(q, doc), host);
    assert_eq!(dom.retarget(q, p), inner_host);
    assert_eq!(dom.retarget(q, q), q);
    dom.detach(host);
    assert!(!dom.is_connected(doc, p) && !dom.is_connected(doc, q));
    assert_eq!(dom.composed_root(q), host);
}

#[test]
fn nested_fallback_preserves_order_and_filters_non_slottable_nodes() {
    let (mut dom, _, html) = document();
    let host = el(&mut dom, html, "div");
    let shadow = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
    let outer = el(&mut dom, shadow, "slot");
    let left = text(&mut dom, outer, "left");
    let inner = el(&mut dom, outer, "slot");
    dom.set_attr(inner, "name", "inner");
    let fallback = el(&mut dom, inner, "i");
    let comment = dom.create_comment("hidden");
    dom.append_child(outer, comment).unwrap();
    let right = text(&mut dom, outer, "right");
    assert_eq!(dom.assigned_nodes(outer, true), [left, fallback, right]);
    assert_eq!(dom.flat_children(outer), [left, inner, comment, right]);
    let a = el(&mut dom, host, "b");
    let b = el(&mut dom, host, "em");
    assert_eq!(dom.assigned_nodes(outer, true), [a, b]);
    for n in [a, b] { dom.set_attr(n, "slot", "inner"); }
    assert!(dom.assigned_nodes(outer, false).is_empty());
    assert_eq!(dom.assigned_nodes(outer, true), [left, a, b, right]);
    assert_eq!(dom.flat_children(inner), [a, b]);
    assert!(dom.assigned_nodes(host, true).is_empty());
    assert!(dom.has_assigned_nodes(inner));
    assert!(!dom.has_assigned_nodes(outer));
    assert_eq!(dom.flat_tree_parent(a), Some(inner));
    assert_eq!(dom.flat_tree_parent(inner), Some(outer));
    assert_eq!(dom.flat_tree_parent(shadow), Some(host));
    dom.set_attr(a, "slot", "missing");
    assert_eq!(dom.flat_tree_parent(a), Some(host));
}

#[test]
fn slot_assignment_named_default_and_flatten() {
    let (mut dom, _, html) = document();
    let host = el(&mut dom, html, "div");
    let shadow = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
    let s_default = el(&mut dom, shadow, "slot");
    let s_x = el(&mut dom, shadow, "slot");
    dom.set_attr(s_x, "name", "x");
    let s_x2 = el(&mut dom, shadow, "slot");
    dom.set_attr(s_x2, "name", "x");
    let fallback = text(&mut dom, s_x2, "fb");
    let a = el(&mut dom, host, "span");
    dom.set_attr(a, "slot", "x");
    let t = text(&mut dom, host, "t");
    let b = el(&mut dom, host, "span");
    let c = el(&mut dom, host, "span");
    dom.set_attr(c, "slot", "missing");
    let d = el(&mut dom, host, "span");
    dom.set_attr(d, "slot", "x");
    let comment = dom.create_comment("c");
    dom.append_child(host, comment).unwrap();
    assert_eq!(dom.slot_name(s_x), "x");
    assert_eq!(dom.slot_name(s_default), "");
    for (n, slot) in [(a, Some(s_x)), (d, Some(s_x)), (t, Some(s_default)), (b, Some(s_default)), (c, None),
        (comment, None), (s_x, None)] {
        assert_eq!(dom.assigned_slot(n), slot);
    }
    assert_eq!(dom.assigned_nodes(s_x, false), [a, d], "first slot of a name takes them all");
    assert_eq!(dom.assigned_nodes(s_default, false), [t, b]);
    assert!(dom.assigned_nodes(s_x2, false).is_empty());
    assert_eq!(dom.assigned_nodes(s_x2, true), [fallback], "flattening falls back to the slot's children");
    // A slot assigned into a nested host's slot passes its own nodes on.
    let inner = el(&mut dom, shadow, "x-inner");
    let shadow2 = dom.attach_shadow(inner, ShadowMode::Open, false).unwrap();
    let s2 = el(&mut dom, shadow2, "slot");
    let forward = el(&mut dom, inner, "slot");
    dom.set_attr(forward, "name", "fwd");
    let e = el(&mut dom, host, "b");
    dom.set_attr(e, "slot", "fwd");
    assert_eq!(dom.assigned_nodes(s2, false), [forward]);
    assert_eq!(dom.assigned_nodes(s2, true), [e]);
    dom.set_attr(d, "slot", "");
    assert_eq!(dom.assigned_nodes(s_default, false), [t, b, d], "reassigned on attribute change");
    dom.remove_attr(s_x, "name");
    assert!(dom.assigned_nodes(s_x, false).is_empty(), "the first default slot wins");
    assert_eq!(dom.assigned_slot(a), Some(s_x2));
}

/// Adds a capturing and a bubbling listener to each node: listener `2*i`
/// captures on `nodes[i]`, `2*i+1` does not.
fn listen_all(dom: &mut Dom, nodes: &[NodeId]) {
    for (i, &n) in nodes.iter().enumerate() {
        for capture in [true, false] {
            let id = ListenerId(2 * i as u64 + u64::from(!capture));
            dom.add_event_listener(n, "click", id, ListenerOptions { capture, ..Default::default() });
        }
    }
}

/// Dispatches a composed-aware event and lists `(listener, phase, target)`.
fn dispatch(dom: &mut Dom, target: NodeId, composed: bool) -> (Vec<(u64, EventPhase, NodeId)>, Vec<NodeId>) {
    let mut event = Event::new("click", true, true);
    event.composed = composed;
    let (mut dispatch, path) = EventDispatch::new_composed(dom, target, &mut event);
    let mut calls = Vec::new();
    while let Some(inv) = dispatch.next(dom, &mut event) {
        assert_eq!(event.target, Some(inv.target));
        calls.push((inv.listener.0, inv.phase, inv.target));
    }
    (calls, path.iter().map(|s| s.node).collect())
}

#[test]
fn composed_event_path_retargeting_and_closed_shadow_hiding() {
    use EventPhase::{AtTarget, Bubbling, Capturing};
    let (mut dom, doc, html) = document();
    let host = el(&mut dom, html, "div");
    let shadow = dom.attach_shadow(host, ShadowMode::Closed, false).unwrap();
    let inner = el(&mut dom, shadow, "div");
    let btn = el(&mut dom, inner, "button");
    let slot = el(&mut dom, shadow, "slot");
    let light = el(&mut dom, host, "span");

    let path = compute_composed_event_path(&dom, btn, true);
    let steps: Vec<_> = path.iter().map(|s| (s.node, s.target, s.root_of_closed_tree)).collect();
    assert_eq!(steps, [(btn, btn, false), (inner, btn, false), (shadow, btn, true), (host, host, false),
        (html, host, false), (doc, host, false)]);
    assert_eq!(composed_path_for(&path, Some(btn)), [btn, inner, shadow, host, html, doc]);
    assert_eq!(composed_path_for(&path, Some(host)), [host, html, doc], "closed tree hidden from outside");
    assert_eq!(composed_path_for(&path, Some(html)), [host, html, doc]);
    assert!(composed_path_for(&path, None).is_empty(), "empty once dispatch is over");

    listen_all(&mut dom, &[doc, html, host, shadow, inner, btn]);
    let (calls, _) = dispatch(&mut dom, btn, true);
    assert_eq!(calls, [(0, Capturing, host), (2, Capturing, host), (4, AtTarget, host), (6, Capturing, btn),
        (8, Capturing, btn), (10, AtTarget, btn), (11, AtTarget, btn), (9, Bubbling, btn), (7, Bubbling, btn),
        (5, AtTarget, host), (3, Bubbling, host), (1, Bubbling, host)]);

    // A slotted light node passes through its slot in the closed tree,
    // which composedPath() hides from the light node's listeners.
    let path = compute_composed_event_path(&dom, light, false);
    let steps: Vec<_> = path.iter().map(|s| (s.node, s.target, s.slot_in_closed_tree)).collect();
    assert_eq!(steps, [(light, light, false), (slot, light, true), (shadow, light, false), (host, light, false),
        (html, light, false), (doc, light, false)]);
    assert_eq!(composed_path_for(&path, Some(light)), [light, host, html, doc]);
    assert_eq!(composed_path_for(&path, Some(slot)), [light, slot, shadow, host, html, doc]);
}

#[test]
fn nested_slots_retarget_only_on_leaving_the_targets_tree() {
    let (mut dom, doc, html) = document();
    let host = el(&mut dom, html, "div");
    let outer = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
    let container = el(&mut dom, outer, "div");
    let nested = dom.attach_shadow(container, ShadowMode::Closed, false).unwrap();
    let slot = el(&mut dom, nested, "slot");
    let target = el(&mut dom, container, "span");
    let peer = el(&mut dom, nested, "p");

    let short = compute_composed_event_path(&dom, target, false);
    assert_eq!(short.iter().map(|s| s.node).collect::<Vec<_>>(), [target, slot, nested, container, outer]);
    assert!(short.iter().all(|s| s.target == target));
    assert_eq!(composed_path_for(&short, Some(target)), [target, container, outer]);

    let mut event = Event::new("click", false, false);
    event.composed = true;
    event.related_target = Some(peer);
    let (_, path) = EventDispatch::new_composed(&dom, target, &mut event);
    assert_eq!(path.iter().map(|s| (s.node, s.related_target.unwrap())).collect::<Vec<_>>(),
        [(target, container), (slot, peer), (nested, peer), (container, container), (outer, container)]);
    assert!(path.iter().all(|s| s.target == target));

    listen_all(&mut dom, &[doc, host, outer, container, nested, slot, target]);
    event.related_target = None;
    let (mut dispatch, _) = EventDispatch::new_composed(&dom, target, &mut event);
    let mut calls = Vec::new();
    while let Some(call) = dispatch.next(&mut dom, &mut event) {
        calls.push(call.listener.0);
    }
    assert_eq!(calls, [0, 2, 4, 6, 8, 10, 12, 13, 3]);
    assert_eq!(event.target, Some(host));
}

#[test]
fn listener_snapshot_survives_removals_reinsertion_and_type_changes() {
    let (mut dom, _, target) = document();
    let plain = ListenerOptions::default();
    for id in 0..6 {
        let once = id == 0 || id == 3;
        dom.add_event_listener(target, "before", ListenerId(id), ListenerOptions { once, ..plain });
    }
    let mut event = Event::new("before", true, false);
    let mut dispatch = EventDispatch::new(&dom, target, &mut event);
    assert_eq!(dispatch.next(&mut dom, &mut event).unwrap().listener, ListenerId(0));
    assert!(!dom.remove_event_listener(target, "before", ListenerId(0), false));
    dom.remove_event_listener(target, "before", ListenerId(2), false);
    dom.add_event_listener(target, "before", ListenerId(2), plain);
    dom.add_event_listener(target, "after", ListenerId(6), plain);
    event.event_type = "after".to_string();
    let mut calls = Vec::new();
    while let Some(call) = dispatch.next(&mut dom, &mut event) {
        calls.push(call.listener.0);
    }
    assert_eq!(calls, [1, 3, 4, 5]);
    assert_eq!(dom.listener_ids(target), [1, 4, 5, 2, 6].map(ListenerId));
}

#[test]
fn non_composed_event_stops_at_shadow_boundary() {
    use EventPhase::{AtTarget, Bubbling, Capturing};
    let (mut dom, doc, html) = document();
    let host = el(&mut dom, html, "div");
    let shadow = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
    let btn = el(&mut dom, shadow, "button");
    assert!(!Event::new("x", true, false).composed, "events are not composed by default");
    listen_all(&mut dom, &[doc, host, shadow, btn]);
    let (calls, path) = dispatch(&mut dom, btn, false);
    assert_eq!(path, [btn, shadow]);
    assert_eq!(calls, [(4, Capturing, btn), (6, AtTarget, btn), (7, AtTarget, btn), (5, Bubbling, btn)]);
    // The plain dispatch keeps its path and reports the target on each call.
    let mut event = Event::new("click", false, false);
    let mut plain = EventDispatch::new(&dom, btn, &mut event);
    let mut seen = Vec::new();
    while let Some(inv) = plain.next(&mut dom, &mut event) {
        seen.push((inv.listener.0, inv.phase, inv.target));
    }
    assert_eq!(seen, [(4, Capturing, btn), (6, AtTarget, btn), (7, AtTarget, btn)]);
    // An event at the shadow root itself does not leave it either.
    let (calls, path) = dispatch(&mut dom, shadow, false);
    assert_eq!(path, [shadow]);
    assert_eq!(calls, [(4, AtTarget, shadow), (5, AtTarget, shadow)]);
}

#[test]
fn clone_node_shallow_deep_template_and_max_nodes_cap() {
    let (mut dom, doc, html) = document();
    let a = el(&mut dom, html, "div");
    dom.set_attr(a, "id", "a");
    dom.set_attr(a, "class", "x y");
    text(&mut dom, a, "hi");
    let template = el(&mut dom, a, "template");
    let content = dom.template_content(template).unwrap();
    let p = el(&mut dom, content, "p");
    text(&mut dom, p, "in");
    let form = el(&mut dom, html, "form");
    let input = el(&mut dom, a, "input");
    let state = dom.form_state_mut(input).unwrap();
    state.value = Some("v".into());
    state.owner = Some(form);
    let host = el(&mut dom, a, "span");
    dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
    dom.set_custom_defined(host, true);
    let observer = observe_all(&mut dom, doc);

    let shallow = dom.clone_node(a, false, usize::MAX).unwrap();
    assert_eq!(dom.serialize_html(shallow), "<div id=\"a\" class=\"x y\"></div>");
    assert!(dom.element_data(shallow).unwrap().has_class("y"));
    assert_eq!(dom.get_element_by_id(shallow, "a"), Some(shallow), "the copy's id is indexed");
    assert_eq!(dom.get_element_by_id(doc, "a"), Some(a));

    let before = dom.node_count();
    let deep = dom.clone_node(a, true, usize::MAX).unwrap();
    let cloned = dom.node_count() - before;
    assert_eq!(cloned, 8, "div, text, template + content, p, text, input, span");
    assert_eq!(dom.serialize_html(deep), dom.serialize_html(a));
    let t2 = dom.children(deep).nth(1).unwrap();
    assert_eq!(dom.serialize_children(dom.template_content(t2).unwrap()), "<p>in</p>");
    let input2 = dom.children(deep).nth(2).unwrap();
    let state2 = dom.element_data(input2).unwrap().form.clone().unwrap();
    assert_eq!((state2.value.as_deref(), state2.owner), (Some("v"), None), "value kept, form owner cleared");
    let host2 = dom.last_child(deep).unwrap();
    let data = dom.element_data(host2).unwrap();
    assert!(data.shadow_root.is_none() && !data.custom_defined);
    assert!(dom.take_mutation_records(observer).is_empty(), "cloning mutates no observed tree");

    let count = dom.node_count();
    assert_eq!(dom.clone_node(a, true, count + cloned - 1), Err(DomError::HierarchyRequest));
    assert_eq!(dom.node_count(), count, "a refused clone leaves nothing behind");
    assert_eq!(dom.get_element_by_id(doc, "a"), Some(a));
    assert!(dom.clone_node(a, true, count + cloned).is_ok());
    let shadow = dom.shadow_root(host).unwrap();
    assert_eq!(dom.clone_node(shadow, true, usize::MAX), Err(DomError::HierarchyRequest));

    let (mut dom, doc) = HtmlParser::parse_document("<p>q</p>");
    let copy = dom.clone_node(doc, true, usize::MAX).unwrap();
    assert!(dom.node(copy).unwrap().is_document());
    assert_eq!(dom.serialize_children(copy), dom.serialize_children(doc));
    assert_eq!(dom.quirks_mode(copy), dom.quirks_mode(doc));
}

#[test]
fn compare_document_position_all_relations() {
    let (mut dom, _, html) = document();
    let body = el(&mut dom, html, "body");
    let p1 = el(&mut dom, body, "p");
    let p2 = el(&mut dom, body, "p");
    let span = el(&mut dom, p2, "span");
    assert_eq!(dom.compare_document_position(p1, p1), 0);
    assert_eq!(dom.compare_document_position(body, span), DOCUMENT_POSITION_CONTAINED_BY | DOCUMENT_POSITION_FOLLOWING);
    assert_eq!(dom.compare_document_position(span, body), DOCUMENT_POSITION_CONTAINS | DOCUMENT_POSITION_PRECEDING);
    assert_eq!(dom.compare_document_position(p1, p2), DOCUMENT_POSITION_FOLLOWING);
    assert_eq!(dom.compare_document_position(p2, p1), DOCUMENT_POSITION_PRECEDING);
    assert_eq!(dom.compare_document_position(p1, span), DOCUMENT_POSITION_FOLLOWING);
    assert_eq!(dom.compare_document_position(span, p1), DOCUMENT_POSITION_PRECEDING);
    let detached = dom.create_element(Namespace::Html, "i");
    let shadow = dom.attach_shadow(p1, ShadowMode::Open, false).unwrap();
    let in_shadow = el(&mut dom, shadow, "b");
    for other in [detached, in_shadow] {
        let (ab, ba) = (dom.compare_document_position(p2, other), dom.compare_document_position(other, p2));
        let disconnected = DOCUMENT_POSITION_DISCONNECTED | DOCUMENT_POSITION_IMPLEMENTATION_SPECIFIC;
        assert_eq!((ab & disconnected, ba & disconnected), (disconnected, disconnected));
        let order = DOCUMENT_POSITION_FOLLOWING | DOCUMENT_POSITION_PRECEDING;
        assert!(ab & order != 0 && ba & order == order ^ (ab & order), "consistent, opposite orders");
    }
}

#[test]
fn normalize_merges_and_prunes_text_nodes_with_mutations() {
    let (mut dom, doc, html) = document();
    let div = el(&mut dom, html, "div");
    let t1 = text(&mut dom, div, "a");
    let t2 = text(&mut dom, div, "");
    let t3 = text(&mut dom, div, "b");
    let span = el(&mut dom, div, "span");
    let t4 = text(&mut dom, span, "");
    let t5 = text(&mut dom, span, "c");
    text(&mut dom, span, "d");
    let t7 = text(&mut dom, div, "e");
    let template = el(&mut dom, div, "template");
    let content = dom.template_content(template).unwrap();
    text(&mut dom, content, "x");
    text(&mut dom, content, "y");
    let host = el(&mut dom, div, "div");
    let shadow = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
    text(&mut dom, shadow, "s1");
    text(&mut dom, shadow, "s2");
    let observer = observe_all(&mut dom, doc);
    dom.normalize(div);
    assert_eq!(dom.children(div).collect::<Vec<_>>(), [t1, span, t7, template, host]);
    assert_eq!(dom.character_data(t1), Some("ab"));
    assert_eq!(dom.children(span).collect::<Vec<_>>(), [t5]);
    assert_eq!(dom.character_data(t5), Some("cd"));
    assert_eq!(dom.children(content).count(), 2, "template contents are another tree");
    assert_eq!(dom.children(shadow).count(), 2, "shadow trees are another tree");
    for n in [t2, t3, t4] {
        assert!(dom.node(n).is_some() && dom.parent(n).is_none(), "removed nodes are detached, not freed");
    }
    let records = dom.take_mutation_records(observer);
    assert!(records.iter().any(|r| r.kind == MutationKind::CharacterData && r.target == t1));
    assert!(records.iter().any(|r| r.kind == MutationKind::ChildList && r.target == div && r.removed_nodes == [t3]));
    assert!(records.iter().any(|r| r.kind == MutationKind::ChildList && r.target == span && r.removed_nodes == [t4]));
}

#[test]
fn document_listener_roots_follow_hosts_and_template_contents() {
    let (mut dom, doc, html) = document();
    let host = el(&mut dom, html, "div");
    let shadow = dom.attach_shadow(host, ShadowMode::Closed, false).unwrap();
    let template = el(&mut dom, shadow, "template");
    let content = dom.template_content(template).unwrap();
    let target = el(&mut dom, content, "p");
    for (node, id) in [(shadow, 1), (target, 2), (target, 3)] {
        dom.add_event_listener(node, "click", ListenerId(id), ListenerOptions::default());
    }
    let other = dom.create_document();
    for root in [doc, other] {
        let ids = |dom: &Dom| {
            let mut ids: Vec<_> = dom.listeners_in_document(root).map(|id| id.0).collect();
            ids.sort_unstable();
            ids
        };
        assert_eq!(ids(&dom), [1, 2, 3]);
        dom.refresh_in_document_cache(root);
        assert_eq!(ids(&dom), [1, 2, 3]);
        dom.detach(host);
        assert!(ids(&dom).is_empty());
        dom.append_child(other, host).unwrap();
    }
}

#[test]
fn free_subtree_reclaims_shadow_tree_and_id_index() {
    let (mut dom, doc, html) = document();
    let count = dom.node_count();
    let host = el(&mut dom, html, "div");
    let shadow = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
    let p = el(&mut dom, shadow, "p");
    dom.set_attr(p, "id", "inner");
    let template = el(&mut dom, shadow, "template");
    let content = dom.template_content(template).unwrap();
    el(&mut dom, content, "i");
    let nested = el(&mut dom, shadow, "span");
    let shadow2 = dom.attach_shadow(nested, ShadowMode::Closed, false).unwrap();
    text(&mut dom, shadow2, "deep");
    dom.add_event_listener(p, "click", ListenerId(1), ListenerOptions::default());
    dom.free_subtree(host);
    assert_eq!(dom.node_count(), count, "host, both shadow trees and the template content are freed");
    assert!(dom.node(shadow).is_none() && dom.node(shadow2).is_none());
    assert!(dom.nodes_with_listeners().is_empty());
    let fresh = el(&mut dom, html, "div");
    dom.set_attr(fresh, "id", "inner");
    assert_eq!(dom.get_element_by_id(doc, "inner"), Some(fresh), "the freed id left the index");
    // Freeing a shadow root alone leaves its host free to take a new one.
    let shadow3 = dom.attach_shadow(fresh, ShadowMode::Open, false).unwrap();
    dom.free_subtree(shadow3);
    assert_eq!(dom.shadow_root(fresh), None);
    assert!(dom.attach_shadow(fresh, ShadowMode::Open, false).is_ok());
}

#[test]
fn flat_children_projects_shadow_and_slots() {
    let (mut dom, _, html) = document();
    let host = el(&mut dom, html, "div");
    let a = el(&mut dom, host, "span");
    dom.set_attr(a, "slot", "x");
    let b = el(&mut dom, host, "span");
    let shadow = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
    let h1 = el(&mut dom, shadow, "h1");
    let sx = el(&mut dom, shadow, "slot");
    dom.set_attr(sx, "name", "x");
    let sd = el(&mut dom, shadow, "slot");
    let fallback = text(&mut dom, sd, "fb");
    assert_eq!(dom.flat_children(host), [h1, sx, sd], "a host shows its shadow tree");
    assert_eq!(dom.flat_children(sx), [a]);
    assert_eq!(dom.flat_children(sd), [b]);
    dom.detach(b);
    assert_eq!(dom.flat_children(sd), [fallback], "an empty slot shows its fallback");
    let t = text(&mut dom, a, "a");
    assert_eq!(dom.flat_children(a), [t]);
    let loose = el(&mut dom, html, "slot");
    let inside = el(&mut dom, loose, "i");
    assert_eq!(dom.flat_children(loose), [inside], "a slot outside a shadow tree is an ordinary element");
}
