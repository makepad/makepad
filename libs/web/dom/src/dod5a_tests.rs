//! The DOD-5a guards: atom interning and the per-slot SoA arrays, element
//! snapshots past the old 128-node cliff, arena shrinking after bulk frees,
//! and the no-namespace lookup of plain attribute names.

#![forbid(unsafe_code)]

use std::fmt::Write;

use crate::atom::{AtomId, DomAtomTable};
use crate::node::{Node, NodeData};
use crate::node_dirty::{DIRTY_ATTR, DIRTY_DESCENDANTS, DIRTY_PSEUDO, DIRTY_SELF, DIRTY_TEXT};
use crate::{
    AttrNamespace, Dom, HtmlParser, Namespace, NodeId, PseudoState, ShadowMode, ShadowRootOptions, SlotAssignmentMode,
    MAX_DIRTY_ATTR_NODES,
};

/// The SoA arrays match the arena slot for slot.
fn check_soa(dom: &Dom, what: &str) {
    assert_eq!(dom.soa.tag_atoms.len(), dom.nodes.len(), "{what}: tag_atoms length");
    assert_eq!(dom.soa.dirty_bits.len(), dom.nodes.len(), "{what}: dirty_bits length");
    for (i, slot) in dom.nodes.iter().enumerate() {
        let atom = dom.soa.tag_atoms[i];
        match slot {
            Some(Node { data: NodeData::Element(e), .. }) => {
                assert_eq!(e.tag, dom.resolve_atom(atom), "{what}: slot {i} tag atom")
            }
            Some(_) => assert_eq!(atom, AtomId::NONE, "{what}: slot {i} is no element"),
            None => assert_eq!((atom, dom.soa.dirty_bits[i]), (AtomId::NONE, 0), "{what}: free slot {i}"),
        }
    }
}

#[test]
fn dom_atom_table_interns_and_tracks_soa_tag_atoms() {
    let mut t = DomAtomTable::new();
    let seeded = t.len();
    assert!(seeded >= 150, "seeded with the common tags and attributes: {seeded}");
    let div = t.lookup("div").expect("div is seeded");
    assert!(!div.is_none() && div.index() > 0);
    assert_eq!(t.intern("div"), div, "a seed interns to itself");
    assert_eq!((t.resolve(div), t.len()), ("div", seeded));
    for name in ["linearGradient", "h6", "aria-label", "data-ved", "viewBox", "xlink:href", "colspan"] {
        assert_eq!(t.resolve(t.lookup(name).expect(name)), name);
    }
    assert_eq!(DomAtomTable::new().lookup("div"), Some(div), "seeds have the same atom in every table");
    assert_eq!((t.resolve(AtomId::NONE), t.resolve(AtomId(u32::MAX))), ("", ""), "NONE and unknown ids");
    assert_eq!(t.lookup(""), None);
    let empty = t.intern("");
    assert!(!empty.is_none(), "interning \"\" never yields NONE");
    assert_eq!((t.lookup(""), t.resolve(empty)), (Some(empty), ""));
    // Many rehashes: every atom stays unique, dense and resolvable.
    let names: Vec<String> = (0..5000).map(|i| format!("x-el-{i}")).collect();
    let ids: Vec<AtomId> = names.iter().map(|n| t.intern(n)).collect();
    assert_eq!(t.len(), seeded + 1 + names.len());
    assert!(ids.windows(2).all(|w| w[0].0 + 1 == w[1].0), "dense ids");
    for (name, &id) in names.iter().zip(&ids) {
        assert_eq!((t.resolve(id), t.lookup(name)), (name.as_str(), Some(id)));
    }
    let grown = t.capacity_bytes();
    assert!(t.live_bytes() <= grown);
    t.reset_and_shrink();
    let reset = t.capacity_bytes();
    assert_eq!((t.len(), t.lookup("x-el-7"), t.lookup("div")), (seeded, None, Some(div)), "reset re-seeds");
    assert_eq!(reset, t.live_bytes(), "a reset table is exact size");
    assert!(reset * 8 < grown, "reset returns memory: {reset} B vs {grown} B");
    t.clear_and_shrink();
    assert!(t.is_empty() && t.lookup("div").is_none());
    assert!(t.capacity_bytes() <= 16, "a cleared table holds only NONE: {} B", t.capacity_bytes());
    assert_eq!(t.intern("div"), AtomId(1));

    // The arena's per-slot arrays follow creation, linking, mutation and freeing.
    let (mut dom, doc) = Dom::new_document();
    let el = |dom: &mut Dom, tag: &str| dom.create_element(Namespace::Html, tag);
    let (html, body, div, custom) = (el(&mut dom, "html"), el(&mut dom, "body"), el(&mut dom, "div"), el(&mut dom, "x-widget"));
    let text = dom.create_text("hi");
    assert_eq!(dom.tag_atom(div), dom.lookup_atom("div").unwrap());
    assert_eq!(dom.resolve_atom(dom.tag_atom(custom)), "x-widget", "a custom tag is interned");
    assert_eq!((dom.tag_atom(doc), dom.tag_atom(text)), (AtomId::NONE, AtomId::NONE));
    assert!([doc, html, body, div, custom, text].iter().all(|&n| dom.dirty_bits(n) == 0), "new nodes are clean");
    check_soa(&dom, "created");
    for (parent, child) in [(doc, html), (html, body), (body, div), (div, custom), (custom, text)] {
        dom.append_child(parent, child).unwrap();
    }
    for n in [html, body, div, custom] {
        assert_eq!(dom.dirty_bits(n), DIRTY_SELF | DIRTY_DESCENDANTS, "inserted with a dirty child");
    }
    assert_eq!(dom.dirty_bits(text), DIRTY_SELF);
    dom.clear_all_dirty_bits();
    let bits = |dom: &Dom| [doc, html, body, div, custom, text].map(|n| dom.dirty_bits(n));
    assert_eq!(bits(&dom), [0; 6]);
    dom.set_attr(div, "class", "a");
    let up = DIRTY_DESCENDANTS;
    assert_eq!(bits(&dom), [up, up, up, DIRTY_SELF | DIRTY_ATTR, 0, 0], "attribute: self and ancestors");
    assert!(dom.has_dirty_descendants(body) && !dom.has_dirty_descendants(div));
    dom.clear_all_dirty_bits();
    dom.set_pseudo_state(custom, PseudoState::HOVER, true);
    assert_eq!(bits(&dom), [up, up, up, up, DIRTY_SELF | DIRTY_PSEUDO, 0], "pseudo state");
    dom.clear_all_dirty_bits();
    dom.set_pseudo_state(custom, PseudoState::HOVER, true);
    assert_eq!(bits(&dom), [0; 6], "an unchanged state marks nothing");
    dom.set_pseudo_state_direct(custom, PseudoState::ACTIVE, true);
    assert_eq!(bits(&dom), [0; 6], "the direct path stays unmarked");
    dom.set_character_data(text, "yo");
    assert_eq!(bits(&dom), [up, up, up, up, DIRTY_TEXT | up, DIRTY_SELF | DIRTY_TEXT], "text: node and parent");
    dom.clear_all_dirty_bits();
    let shadow = dom.attach_shadow(div, ShadowMode::Open, false).unwrap();
    let inner = el(&mut dom, "p");
    dom.append_child(shadow, inner).unwrap();
    dom.clear_all_dirty_bits();
    dom.set_attr(inner, "title", "t");
    assert_eq!(dom.dirty_bits(shadow), up);
    assert_eq!(bits(&dom), [up, up, up, up, 0, 0], "a shadow tree marks its host's ancestors");
    dom.clear_all_dirty_bits();
    dom.remove_child(body, div).unwrap();
    assert_eq!(bits(&dom)[..3], [up, up, DIRTY_SELF], "removal marks the old parent");
    check_soa(&dom, "mutated");
    // Freeing clears the slots; reuse sets the new tag and clean bits.
    let (custom_slot, text_slot) = (custom.index(), text.index());
    dom.free_subtree(div);
    assert_eq!((dom.tag_atom(custom), dom.dirty_bits(custom)), (AtomId::NONE, 0));
    check_soa(&dom, "freed");
    let span = el(&mut dom, "span");
    let reused_text = dom.create_text("t");
    assert!([custom_slot, text_slot, div.index(), shadow.index(), inner.index()].contains(&span.index()), "slot reuse");
    assert!(dom.free.len() < 5 && dom.node(reused_text).is_some());
    assert_eq!((dom.resolve_atom(dom.tag_atom(span)), dom.dirty_bits(span)), ("span", 0));
    assert_eq!(dom.tag_atom(reused_text), AtomId::NONE);
    check_soa(&dom, "reused");
    // Freeing keeps every atom; a rebuild keeps the seeds and the live tags only.
    let live_custom = el(&mut dom, "x-live");
    dom.append_child(body, live_custom).unwrap();
    let caller = dom.intern_atom("x-caller-name");
    assert_eq!(dom.resolve_atom(caller), "x-caller-name");
    assert!(dom.lookup_atom("x-widget").is_some(), "a freed element's tag stays interned");
    let before = dom.atom_table().len();
    dom.rebuild_tag_atoms();
    assert_eq!((dom.lookup_atom("x-widget"), dom.lookup_atom("x-caller-name")), (None, None), "dead names dropped");
    assert_eq!(dom.atom_table().len(), seeded + 1, "the seeds and x-live, from {before}");
    assert_eq!(dom.lookup_atom("div"), DomAtomTable::new().lookup("div"), "seeds keep their atoms");
    assert_eq!(dom.resolve_atom(dom.tag_atom(live_custom)), "x-live");
    check_soa(&dom, "rebuilt atoms");
}

#[test]
fn dom_element_snapshot_captures_pre_mutation_state_past_128_nodes() {
    const N: usize = 400;
    assert!(MAX_DIRTY_ATTR_NODES > 128 && N > MAX_DIRTY_ATTR_NODES);
    let mut html = String::from("<!doctype html><body>");
    for i in 0..N {
        write!(html, "<div id=e{i} class='item c{i}' data-k=v{i}>t</div>").unwrap();
    }
    let (mut dom, doc) = HtmlParser::parse_document(&html);
    assert_eq!(dom.element_snapshot_count(), 0, "parsing records no snapshots");
    assert_eq!(dom.take_dirty().attr_nodes, None, "parsing overflows the attribute list");
    let els: Vec<NodeId> = (0..N).map(|i| dom.get_element_by_id(doc, &format!("e{i}")).unwrap()).collect();
    for &el in els.iter().step_by(3) {
        dom.set_pseudo_state_direct(el, PseudoState::VISITED, true);
    }
    assert_eq!(dom.element_snapshot_count(), 0, "the direct pseudo path records nothing");
    for (i, &el) in els.iter().enumerate() {
        dom.set_attr(el, "class", "moved");
        dom.set_attr(el, "class", &format!("again{i}"));
        dom.set_attr(el, "id", &format!("n{i}"));
        dom.set_attr(el, "data-k", "w");
        dom.set_attr(el, "data-new", "1");
        dom.remove_attr(el, "data-new");
        dom.set_pseudo_state(el, PseudoState::HOVER, true);
        dom.set_pseudo_state(el, PseudoState::CHECKED, true);
    }
    assert_eq!(dom.element_snapshot_count(), N, "one snapshot per element, no cap");
    let delta = dom.take_dirty();
    assert_eq!(delta.attr_nodes, None, "the dirty list overflows past MAX_DIRTY_ATTR_NODES, the snapshots do not");
    assert_eq!(dom.element_snapshot_count(), N, "take_dirty leaves the snapshots of its own cycle");
    let old_k = dom.element_snapshot(els[399]).unwrap().old_attr(AttrNamespace::None, "data-k");
    assert_eq!(old_k, Some(Some("v399")));
    let snaps = dom.take_element_snapshots();
    assert_eq!(snaps.len(), N);
    for (i, s) in snaps.iter().enumerate() {
        assert_eq!(s.node, els[i], "first-mutation order");
        assert_eq!(s.id.as_deref(), Some(format!("e{i}").as_str()), "old id of {i}");
        assert_eq!(s.classes, ["item".to_string(), format!("c{i}")], "old classes of {i}");
        let pseudo = if i % 3 == 0 { PseudoState::VISITED } else { PseudoState::default() };
        assert_eq!(s.pseudo, pseudo, "old pseudo state of {i}");
        let attrs = [("class", Some(format!("item c{i}").into())), ("id", Some(format!("e{i}").into())), ("data-k", Some(format!("v{i}").into())), ("data-new", None)];
        let attrs: Vec<_> = attrs.into_iter().map(|(n, v)| (AttrNamespace::None, n.into(), v)).collect();
        assert_eq!(s.attrs, attrs, "first pre-mutation attribute values of {i}");
        let now = dom.element_data(els[i]).unwrap();
        assert!(now.has_class(&format!("again{i}")) && now.pseudo.contains(PseudoState::HOVER));
    }
    assert_eq!(dom.element_snapshot_count(), 0, "take clears the store");
    assert!(dom.take_element_snapshots().is_empty());
    // After a take, the next mutation records the state of then.
    dom.set_attr(els[0], "class", "later");
    let s = dom.element_snapshot(els[0]).unwrap();
    assert_eq!((s.id.as_deref(), s.classes.as_slice()), (Some("n0"), ["again0".into()].as_slice()));
    // Detached elements record nothing; a freed element drops its snapshot.
    let loose = dom.create_element(Namespace::Html, "div");
    dom.set_attr(loose, "class", "x");
    dom.set_pseudo_state(loose, PseudoState::HOVER, true);
    assert!(dom.element_snapshot(loose).is_none());
    dom.free_subtree(els[0]);
    assert_eq!(dom.element_snapshot_count(), 0, "a freed element's snapshot goes with it");
    // Fragment parsing (innerHTML scaffolding) leaves pending snapshots intact.
    dom.set_attr(els[1], "class", "z");
    let frag = HtmlParser::parse_fragment_with_declarative_shadow_roots(
        &mut dom, "div", Namespace::Html, "<p class=a id=q>x</p><div><template shadowrootmode=open><b class=s>i</b></template></div>", None)
        .unwrap();
    assert!(dom.first_child(frag).is_some());
    assert_eq!(dom.element_snapshot_count(), 1);
    assert_eq!(dom.element_snapshot(els[1]).unwrap().classes, ["again1".to_string()]);
    assert_eq!(dom.take_element_snapshots().len(), 1);
    // The dirty list holds MAX_DIRTY_ATTR_NODES (past the old 128 cliff) before it overflows.
    dom.take_dirty();
    for &el in &els[1..=MAX_DIRTY_ATTR_NODES] {
        dom.set_attr(el, "data-k", "x");
    }
    let full = dom.take_dirty().attr_nodes.map(|n| n.len());
    assert_eq!((full, dom.element_snapshot_count()), (Some(MAX_DIRTY_ATTR_NODES), MAX_DIRTY_ATTR_NODES));
}

#[test]
fn dom_element_snapshots_without_a_consumer_last_one_dirty_cycle() {
    let (mut dom, doc) = Dom::new_document();
    let body = dom.create_element(Namespace::Html, "body");
    dom.append_child(doc, body).unwrap();
    let els: Vec<NodeId> = (0..40)
        .map(|_| {
            let e = dom.create_element(Namespace::Html, "div");
            dom.append_child(body, e).unwrap();
            e
        })
        .collect();
    let (a, b, c) = (els[0], els[1], els[2]);
    dom.take_dirty();
    // Frame 1: the take that ends it keeps its snapshots for a consumer.
    dom.set_attr(a, "class", "x");
    dom.set_attr(b, "data-k", "1");
    dom.take_dirty();
    assert_eq!(dom.element_snapshot_count(), 2, "a frame's own take_dirty keeps its snapshots");
    // Frame 2: nobody took frame 1's snapshots, so the next take drops them.
    dom.set_attr(a, "data-n", "2");
    dom.set_attr(c, "class", "z");
    assert_eq!(dom.element_snapshot(a).unwrap().attrs.len(), 2, "a's frame-1 snapshot is extended, not retaken");
    dom.take_dirty();
    assert_eq!(dom.element_snapshot_count(), 1, "frame 1's unconsumed snapshots are dropped");
    assert!(dom.element_snapshot(a).is_none() && dom.element_snapshot(b).is_none());
    assert!(dom.element_snapshot(c).is_some(), "frame 2's stay one more cycle");
    // Churn on one element over many frames holds at most two frames of history.
    for i in 0..64 {
        let name = format!("data-x{i}");
        dom.set_attr(a, &name, "v");
        dom.remove_attr(a, &name);
        dom.take_dirty();
        let held = dom.element_snapshot(a).map_or(0, |s| s.attrs.len());
        assert!(held <= 2 && dom.element_snapshot_count() <= 2, "frame {i}: {held} attributes held");
    }
    dom.take_dirty();
    dom.take_dirty();
    assert_eq!((dom.element_snapshot_count(), dom.element_snapshots.entry_slots()), (0, 0), "idle frames empty the store");
    // A consumer owns the snapshots: take_dirty no longer drops them.
    assert!(dom.take_element_snapshots().is_empty());
    for &e in &els {
        dom.set_attr(e, "class", "on");
    }
    dom.take_dirty();
    dom.take_dirty();
    assert_eq!(dom.element_snapshot_count(), els.len(), "kept until the consumer takes them");
    // Freed elements leave tombstones until the arena shrink compacts them.
    for &e in &els[10..] {
        dom.free_subtree(e);
    }
    assert_eq!((dom.element_snapshot_count(), dom.element_snapshots.entry_slots()), (10, 40));
    dom.shrink_arena_if_sparse();
    assert_eq!(dom.element_snapshots.entry_slots(), 10, "tombstones compacted");
    let order: Vec<NodeId> = dom.take_element_snapshots().iter().map(|s| s.node).collect();
    assert_eq!(order, els[..10].to_vec(), "first-mutation order survives compaction");
}

#[test]
fn dom_free_template_content_leaves_no_dangling_link_on_its_live_host() {
    let (mut dom, doc) = Dom::new_document();
    let (html, body, keep) = (
        dom.create_element(Namespace::Html, "html"),
        dom.create_element(Namespace::Html, "body"),
        dom.create_element(Namespace::Html, "p"),
    );
    for (parent, child) in [(doc, html), (html, body), (body, keep)] {
        dom.append_child(parent, child).unwrap();
    }
    let template = |dom: &mut Dom| {
        let tpl = dom.create_element(Namespace::Html, "template");
        let content = dom.template_content(tpl).unwrap();
        let inner = dom.create_element(Namespace::Html, "i");
        dom.append_child(content, inner).unwrap();
        dom.append_child(body, tpl).unwrap();
        (tpl, content)
    };
    // The content's slots truncated away: freeing the host must not index past the arena.
    let (tpl_a, content_a) = template(&mut dom);
    dom.clear_all_dirty_bits();
    dom.free_subtree(content_a);
    assert_eq!(dom.template_content(tpl_a), None, "the live host drops its content link");
    assert_eq!(dom.dirty_bits(tpl_a) & DIRTY_SELF, DIRTY_SELF, "and is marked dirty");
    assert!(dom.has_dirty_descendants(body));
    dom.shrink_arena_if_sparse();
    assert_eq!(dom.slot_count(), content_a.index(), "the content's slots are truncated");
    dom.free_subtree(tpl_a);
    // The content's slot reused by a live node: freeing the host frees the host only.
    let (tpl_b, content_b) = template(&mut dom);
    dom.free_subtree(content_b);
    dom.shrink_arena_if_sparse();
    let reused = dom.create_element(Namespace::Html, "em");
    assert_eq!(reused.index(), content_b.index(), "a live node takes the content's slot");
    dom.append_child(body, reused).unwrap();
    dom.free_subtree(tpl_b);
    assert!(dom.node(tpl_b).is_none());
    assert_eq!(dom.children(body).collect::<Vec<_>>(), [keep, reused], "the reusing node survives");
    check_soa(&dom, "template content freed");
}

#[test]
fn dom_arena_shrinks_nodes_free_and_id_index_after_bulk_detach_and_reap() {
    let (mut dom, doc) = Dom::new_document();
    let root = dom.create_element(Namespace::Html, "html");
    dom.append_child(doc, root).unwrap();
    // A small trailing free: below every automatic threshold, so only the
    // explicit call truncates it.
    let small = dom.create_element(Namespace::Html, "ul");
    for i in 0..8 {
        let li = dom.create_element(Namespace::Html, "li");
        dom.set_attr(li, "id", &format!("s{i}"));
        dom.append_child(small, li).unwrap();
    }
    dom.append_child(root, small).unwrap();
    let before = dom.slot_count();
    dom.free_subtree(small);
    assert_eq!((dom.slot_count(), dom.free.len()), (before, 9), "no automatic shrink for 9 slots");
    dom.shrink_arena_if_sparse();
    assert_eq!((dom.slot_count(), dom.free.len()), (before - 9, 0), "explicit call truncates the tail");
    check_soa(&dom, "explicit shrink");

    // keep_a, a middle block, keep_b, then a large tail with manual slots.
    let block = |dom: &mut Dom, name: &str, n: usize| {
        let parent = dom.create_element(Namespace::Html, "div");
        dom.set_attr(parent, "id", name);
        for i in 0..n {
            let child = dom.create_element(Namespace::Html, "p");
            dom.set_attr(child, "id", &format!("{name}-{i}"));
            dom.append_child(parent, child).unwrap();
        }
        dom.append_child(root, parent).unwrap();
        parent
    };
    let keep_a = block(&mut dom, "a", 100);
    let middle = block(&mut dom, "m", 300);
    let keep_b = block(&mut dom, "b", 50);
    let tail = block(&mut dom, "t", 1600);
    let host = dom.create_element(Namespace::Html, "div");
    dom.append_child(tail, host).unwrap();
    let options = ShadowRootOptions { slot_assignment: SlotAssignmentMode::Manual, ..ShadowRootOptions::new(ShadowMode::Open) };
    let shadow = dom.attach_shadow_with_options(host, options).unwrap();
    for _ in 0..300 {
        let (slot, item) = (dom.create_element(Namespace::Html, "slot"), dom.create_element(Namespace::Html, "i"));
        dom.append_child(shadow, slot).unwrap();
        dom.append_child(host, item).unwrap();
        dom.assign_slot(slot, &[item]);
    }
    assert!(dom.slot_count() > 2600 && dom.id_index.len() > 2050 && dom.manual_slots.len() == 300);
    dom.refresh_in_document_cache(doc);
    let (live_before, ids_cap, nodes_cap) = (dom.node_count(), dom.id_index.capacity(), dom.nodes.capacity());
    let middle_slots = (middle.index(), dom.last_child(middle).unwrap().index());

    // A middle block: freed in bulk, but its slots are holes, not a tail.
    let slots = dom.slot_count();
    dom.free_subtree(middle);
    assert_eq!((dom.slot_count(), dom.free.len()), (slots, 301), "holes stay in the free list");
    // The tail: the automatic shrink truncates it and the middle holes stay.
    dom.free_subtree(tail);
    let len = dom.slot_count();
    assert_eq!(len, dom.last_child(keep_b).unwrap().index() + 1, "truncated to the last live slot");
    assert_eq!(dom.free.len(), 301, "only the middle holes are left free");
    assert!(dom.free.iter().all(|id| id.index() < len && dom.node(*id).is_none()));
    // The tail: its div and 1600 children, the host, 300 slottables, the shadow root and 300 slots.
    assert_eq!(dom.node_count(), live_before - 301 - 2203, "live count");
    assert!(dom.nodes.capacity() < nodes_cap / 2, "nodes capacity {} vs {nodes_cap}", dom.nodes.capacity());
    assert!(dom.free.capacity() <= 4 * 301, "free capacity {}", dom.free.capacity());
    assert!(dom.in_doc.marks_len() <= len, "in-document marks truncated");
    assert!(dom.id_index.capacity() < ids_cap / 2, "id_index capacity {} vs {ids_cap}", dom.id_index.capacity());
    assert_eq!(dom.id_index.len(), 2 + 100 + 50, "the ids of live elements only");
    assert!(dom.id_index.values().all(|v| !v.is_empty()));
    assert!(dom.manual_slots.is_empty() && dom.manual_slots.capacity() < 256 && dom.manual_slot_of.capacity() < 256);
    check_soa(&dom, "bulk free");
    // Live nodes are intact.
    for (name, n) in [("a", 100), ("b", 50)] {
        let parent = dom.get_element_by_id(doc, name).unwrap();
        assert_eq!(dom.children(parent).count(), n);
        assert_eq!(dom.get_element_by_id(doc, &format!("{name}-{}", n - 1)), dom.last_child(parent));
    }
    assert_eq!(dom.get_element_by_id(doc, "t-0"), None);
    assert!(dom.is_connected(doc, keep_a) && dom.is_in_document(doc, keep_b));
    // New allocations reuse the holes first, then grow the arena again.
    let mut made = Vec::new();
    for i in 0..400 {
        let p = dom.create_element(Namespace::Html, "em");
        dom.set_attr(p, "id", &format!("new-{i}"));
        dom.append_child(keep_b, p).unwrap();
        made.push(p);
    }
    assert!(made[..301].iter().all(|p| (middle_slots.0..=middle_slots.1).contains(&p.index())), "holes reused");
    assert!(made[301..].iter().all(|p| p.index() >= len), "then the arena grows");
    assert_eq!((dom.free.len(), dom.get_element_by_id(doc, "new-399")), (0, made.last().copied()));
    assert!(dom.is_connected(doc, made[399]));
    check_soa(&dom, "regrown");
}

#[test]
fn dom_attr_class_respects_plain_namespace() {
    let (mut dom, doc) = Dom::new_document();
    let svg = dom.create_element(Namespace::Svg, "svg");
    dom.append_child(doc, svg).unwrap();
    dom.set_attr_ns(svg, AttrNamespace::XLink, "class", "xl");
    dom.set_attr_ns(svg, AttrNamespace::Xml, "id", "xmlid");
    dom.set_attr_ns(svg, AttrNamespace::XLink, "xlink:href", "#t");
    dom.set_attr_ns(svg, AttrNamespace::Xml, "xml:lang", "nl");
    dom.set_attr_ns(svg, AttrNamespace::Xmlns, "xmlns", "http://www.w3.org/2000/svg");
    let e = dom.element_data(svg).unwrap();
    assert_eq!((e.attr("class"), dom.get_attr(svg, "class"), dom.has_attr(svg, "class")), (None, None, false));
    assert_eq!((e.attr("id"), e.id(), e.classes.len()), (None, None, 0), "namespaced id/class are not the plain ones");
    assert_eq!(e.attr_any_ns("class"), Some("xl"));
    assert_eq!((e.attr("xlink:href"), e.attr("xml:lang")), (Some("#t"), Some("nl")), "prefixed names match in their namespace");
    assert_eq!(e.attr("xmlns"), Some("http://www.w3.org/2000/svg"), "xmlns is the qualified name of a namespace declaration");
    dom.set_attr(svg, "class", "plain a");
    dom.set_attr(svg, "id", "pid");
    let e = dom.element_data(svg).unwrap();
    assert_eq!((e.attr("class"), dom.get_attr(svg, "class")), (Some("plain a"), Some("plain a")));
    assert_eq!((e.attr("id"), e.attr_ns(AttrNamespace::Xml, "id")), (Some("pid"), Some("xmlid")));
    assert_eq!((e.attr_ns(AttrNamespace::XLink, "class"), e.attr("xlink:href")), (Some("xl"), Some("#t")));
    assert!(e.has_class("plain") && !e.has_class("xl"));
    assert_eq!((dom.get_element_by_id(doc, "pid"), dom.get_element_by_id(doc, "xmlid")), (Some(svg), None));
    // The parser's foreign attributes read the same way.
    let (parsed, pdoc) = HtmlParser::parse_document("<svg><a xlink:href='#x' class=c></a></svg>");
    let a = parsed.descendants(pdoc).find(|&n| parsed.is_element(n, Namespace::Svg, "a")).unwrap();
    assert_eq!((parsed.get_attr(a, "xlink:href"), parsed.get_attr(a, "class"), parsed.get_attr(a, "href")), (Some("#x"), Some("c"), None));
    // An element stripped of every attribute keeps no attribute or class storage.
    dom.remove_attr(svg, "class");
    assert_eq!(dom.get_attr(svg, "class"), Some("plain a"), "remove_attr takes the first qualified match (XLink)");
    for (ns, name) in [(AttrNamespace::None, "class"), (AttrNamespace::None, "id"), (AttrNamespace::Xml, "id")] {
        dom.remove_attr_ns(svg, ns, name);
    }
    for name in ["xlink:href", "xml:lang", "xmlns"] {
        dom.remove_attr(svg, name);
    }
    let e = dom.element_data(svg).unwrap();
    assert_eq!((e.attrs.capacity(), e.classes.capacity()), (0, 0), "emptied lists return their memory");
    assert_eq!(dom.get_element_by_id(doc, "pid"), None);
}
