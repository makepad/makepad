#![forbid(unsafe_code)]

use makepad_web_dom::{
    Dom, HtmlParser, MutationObserverInit, Namespace::Html, NodeHandle, NodeId, NodeReserveError,
    ObserverId, ShadowMode,
};

#[test]
fn recycled_slot_rejects_every_previous_lifetime() {
    assert_eq!(std::mem::size_of::<Option<NodeId>>(), 4);
    let (mut dom, _) = Dom::new_document();
    let a = dom.create_element(Html, "a");
    let guard = dom.create_text("keep the hole interior");
    let mut stale = Vec::new();
    for _ in 0..32 {
        let handle_a = dom.handle(a).unwrap();
        stale.push(handle_a);
        dom.free_subtree(a);
        assert_eq!(dom.handle(a), None);
        let b = dom.create_element(Html, "b");
        assert_eq!(b, a);
        let handle_b = dom.handle(b).unwrap();
        assert!(handle_b.gen > handle_a.gen);
        assert_eq!(dom.resolve(handle_a), None);
        assert_eq!(dom.resolve(handle_b), Some(b));
        assert!(stale.iter().all(|&old| dom.resolve(old).is_none()));
    }
    assert!(dom.handle(guard).is_some());
}

#[test]
fn truncated_tail_keeps_its_generation() {
    let (mut dom, _) = Dom::new_document();
    let tail = dom.create_comment("before");
    let old = dom.handle(tail).unwrap();
    dom.free_subtree(tail);
    dom.shrink_arena_if_sparse();
    assert_eq!(dom.slot_count(), tail.index());
    assert_eq!(dom.resolve(old), None);
    let replacement = dom.create_text("after");
    assert_eq!(replacement, tail);
    assert_eq!(dom.resolve(old), None);
    assert_eq!(dom.resolve(dom.handle(replacement).unwrap()), Some(replacement));
}

#[test]
fn identical_slots_in_different_arenas_never_alias() {
    let (left, a) = Dom::new_document();
    let (right, b) = Dom::new_document();
    assert_eq!(a, b);
    let h = left.handle(a).unwrap();
    assert_eq!(h.gen, right.handle(b).unwrap().gen);
    assert_eq!(right.resolve(h), None);
    assert_eq!(left.resolve(NodeHandle { doc_incarnation: h.doc_incarnation ^ (1 << 60), ..h }), None);
    assert_eq!(left.resolve(NodeHandle { gen: u32::MAX, ..h }), None);
}

#[test]
fn detached_and_adopted_nodes_keep_their_handles_until_freed() {
    let (mut dom, doc) = Dom::new_document();
    let node = dom.create_element(Html, "div");
    dom.append_child(doc, node).unwrap();
    let handle = dom.handle(node).unwrap();
    dom.remove_child(doc, node).unwrap();
    dom.shrink_arena_if_sparse();
    assert_eq!(dom.resolve(handle), Some(node));
    let other_doc = dom.create_document();
    dom.append_child(other_doc, node).unwrap();
    assert_eq!(dom.resolve(handle), Some(node));
    dom.free_subtree(other_doc);
    assert_eq!(dom.resolve(handle), None);
}

#[test]
fn quarter_million_nodes_fit_and_policy_failure_is_atomic() {
    let (mut dom, doc) = Dom::new_document();
    let root = dom.create_element(Html, "div");
    dom.append_child(doc, root).unwrap();
    let count = 250_000;
    let limit = dom.node_count() + count;
    dom.try_reserve_nodes(count, Some(limit)).unwrap();
    for _ in 0..count {
        let child = dom.create_text("");
        dom.append_child(root, child).unwrap();
    }
    assert_eq!(dom.node_count(), limit);
    assert_eq!(dom.children(root).count(), count);
    let last = dom.handle(dom.last_child(root).unwrap()).unwrap();
    assert!(matches!(dom.try_reserve_nodes(1, Some(limit)), Err(NodeReserveError::Limit)));
    assert!(matches!(dom.try_reserve_nodes(usize::MAX, None), Err(NodeReserveError::Limit)));
    assert_eq!(dom.resolve(last), dom.last_child(root));
    assert_eq!(dom.node_count(), limit);
}

#[test]
fn slot_assignments_follow_light_and_shadow_tree_edits_while_detached() {
    let (mut dom, _) = Dom::new_document();
    let host = dom.create_element(Html, "div");
    let root = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
    let first = dom.create_element(Html, "slot");
    let second = dom.create_element(Html, "slot");
    let wrap = dom.create_element(Html, "span");
    dom.append_child(root, wrap).unwrap();
    dom.append_child(wrap, first).unwrap();
    dom.append_child(root, second).unwrap();
    let child = dom.create_element(Html, "i");
    let text = dom.create_text("default");
    dom.append_child(host, child).unwrap();
    assert_eq!(dom.assigned_slot(child), Some(first));
    dom.append_child(host, text).unwrap();
    assert_eq!(dom.assigned_nodes(first, false), [child, text]);
    dom.set_attr(child, "slot", "name");
    assert_eq!(dom.assigned_nodes(first, false), [text]);
    assert_eq!(dom.assigned_slot(child), None);
    dom.set_attr(second, "name", "name");
    assert_eq!(dom.assigned_slot(child), Some(second));
    dom.remove_attr(child, "slot");
    dom.remove_attr(second, "name");
    dom.insert_before(root, second, Some(wrap)).unwrap();
    assert_eq!(dom.assigned_nodes(second, false), [child, text]);
    dom.detach(second);
    assert_eq!(dom.assigned_slot(child), Some(first));
    dom.free_subtree(child);
    let replacement = dom.create_element(Html, "b");
    assert_eq!(replacement, child);
    assert_eq!(dom.assigned_nodes(first, false), [text]);
    dom.detach(wrap);
    assert_eq!(dom.assigned_slot(text), None);
    dom.append_child(root, wrap).unwrap();
    assert_eq!(dom.flat_children(first), [text]);
}

#[test]
fn upgrades_skip_unrelated_mutations_and_preserve_shadow_including_order() {
    let (mut dom, doc) = Dom::new_document();
    let host = dom.create_element(Html, "x-host");
    dom.append_child(doc, host).unwrap();
    let root = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
    let light = dom.create_element(Html, "x-item");
    let shadow = dom.create_element(Html, "x-item");
    dom.append_child(host, light).unwrap();
    dom.append_child(root, shadow).unwrap();
    assert_eq!(dom.custom_element_candidates(doc), [host, shadow, light]);
    let generation = dom.custom_element_generation();
    dom.set_attr(light, "class", "other");
    let sibling = dom.create_element(Html, "span");
    dom.append_child(host, sibling).unwrap();
    assert_eq!(dom.custom_element_generation(), generation);
    dom.set_custom_defined(host, true);
    assert_ne!(dom.custom_element_generation(), generation);
    dom.detach(light);
    assert_eq!(dom.custom_element_candidates(doc), [shadow]);
    assert_eq!(dom.custom_element_candidates(light), [light]);
    dom.free_subtree(root);
    assert!(dom.custom_element_candidates(doc).is_empty());
    let frag = HtmlParser::parse_fragment(&mut dom, "div", Html, "<template><x-inert></x-inert></template><x-new>");
    let parsed = dom.last_child(frag).unwrap();
    assert_eq!(dom.custom_element_candidates(frag), [parsed]);
    dom.append_child(host, frag).unwrap();
    assert_eq!(dom.custom_element_candidates(doc), [parsed]);
    dom.set_custom_defined(parsed, true);
    assert!(dom.custom_element_candidates(doc).is_empty());
    dom.set_custom_defined(parsed, false);
    assert_eq!(dom.custom_element_candidates(doc), [parsed]);
}

#[test]
fn fragment_replacement_preserves_transient_observers_without_retargeting_recycled_nodes() {
    let (mut dom, doc) = Dom::new_document();
    let root = dom.create_element(Html, "div");
    dom.append_child(doc, root).unwrap();
    let old = HtmlParser::parse_fragment(&mut dom, "div", Html, &"<i></i>".repeat(512));
    dom.append_child(root, old).unwrap();
    let first = dom.first_child(root).unwrap();
    let last = dom.last_child(root).unwrap();
    let obs = ObserverId(1);
    dom.observe(obs, root, MutationObserverInit {
        child_list: true, subtree: true, attributes: true, ..Default::default()
    });
    let new = HtmlParser::parse_fragment(&mut dom, "div", Html, &"<b></b>".repeat(512));
    assert!(dom.take_mutation_records(obs).is_empty());
    dom.replace_all_with_transient(root, Some(new)).unwrap();
    dom.set_attr(first, "data-x", "live");
    dom.set_attr(last, "data-x", "doomed");
    dom.free_subtree(last);
    assert_eq!(dom.create_element(Html, "u"), last);
    let records = dom.take_mutation_records(obs);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].added_nodes.len(), 512);
    assert_eq!(records[0].removed_nodes.len(), 511);
    assert_eq!(records[1].target, first);
}
