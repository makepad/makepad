#![forbid(unsafe_code)]

//! Wave 7 DOM & HTML5 parser WPT conformance tests:
//! ShadowRoot-as-DocumentFragment mutations, manual slot assignment, clonable &
//! serializable shadow roots, start-tag Declarative Shadow DOM with live scripts,
//! incremental BOM & split CRLF handling, event dispatch target/re-add/relatedTarget
//! invariants, disconnected `compareDocumentPosition` consistency, and UTF-16
//! XML/DOM name validation.

use makepad_web_dom::tokenizer::{Token, Tokenizer};
use makepad_web_dom::{
    composed_path_for, compute_composed_event_path_with_related,
    is_valid_attribute_local_name_utf16, is_valid_doctype_name_utf16,
    is_valid_element_local_name_utf16, is_valid_namespace_prefix_utf16,
    is_valid_processing_instruction_utf16, is_valid_xml_name_utf16, AttrNamespace, Dom, DomError,
    Event, EventDispatch, HtmlParser, HtmlSerializeOptions, ListenerId, ListenerOptions,
    MutationKind, MutationObserverInit, Namespace, ObserverId, ParseStep, QuirksMode, ShadowMode,
    ShadowRootOptions, SlotAssignmentMode,
};

#[test]
fn w7_shadow_root_as_document_fragment_insert_replace_and_transient() {
    let (mut dom, doc) = Dom::new_document();
    let html = dom.create_element(Namespace::Html, "html");
    let host = dom.create_element(Namespace::Html, "div");
    let target = dom.create_element(Namespace::Html, "section");
    let shadow = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
    let a = dom.create_element(Namespace::Html, "span");
    let b = dom.create_element(Namespace::Html, "em");
    dom.append_child(doc, html).unwrap();
    dom.append_child(html, host).unwrap();
    dom.append_child(html, target).unwrap();
    dom.append_child(shadow, a).unwrap();
    dom.append_child(shadow, b).unwrap();

    // Inserting a ShadowRoot into another container unpacks its children
    // like DocumentFragment while keeping the ShadowRoot parentless.
    let obs = ObserverId(1);
    dom.observe(obs, shadow, MutationObserverInit { child_list: true, ..Default::default() });
    dom.observe(obs, target, MutationObserverInit { child_list: true, ..Default::default() });
    dom.append_child(target, shadow).unwrap();
    assert_eq!(dom.parent(shadow), None);
    assert_eq!(dom.shadow_host(shadow), Some(host));
    assert!(dom.children(shadow).next().is_none());
    assert_eq!(dom.children(target).collect::<Vec<_>>(), vec![a, b]);
    let recs = dom.take_mutation_records(obs);
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].target, shadow);
    assert_eq!(recs[0].removed_nodes, vec![a, b]);
    assert_eq!(recs[1].target, target);
    assert_eq!(recs[1].added_nodes, vec![a, b]);

    // Replacing a child with a ShadowRoot unpacks its children.
    let c = dom.create_element(Namespace::Html, "b");
    dom.append_child(shadow, c).unwrap();
    let old = dom.replace_child(target, shadow, a).unwrap();
    assert_eq!(old, a);
    assert_eq!(dom.children(target).collect::<Vec<_>>(), vec![c, b]);
    assert!(dom.children(shadow).next().is_none());

    // Host-including ancestor cycle checks still reject inserting shadow into its own subtree.
    let inner = dom.create_element(Namespace::Html, "p");
    dom.append_child(shadow, inner).unwrap();
    assert_eq!(dom.append_child(inner, shadow), Err(DomError::HierarchyRequest));
    assert_eq!(dom.append_child(shadow, shadow), Err(DomError::HierarchyRequest));
    assert_eq!(dom.append_child(inner, host), Err(DomError::HierarchyRequest));

    // Document fragment validation applies to ShadowRoot (cannot insert Text into Document).
    let (mut doc2_dom, doc2) = Dom::new_document();
    let h2 = doc2_dom.create_element(Namespace::Html, "div");
    let sr2 = doc2_dom.attach_shadow(h2, ShadowMode::Open, false).unwrap();
    let t = doc2_dom.create_text("hello");
    doc2_dom.append_child(sr2, t).unwrap();
    assert_eq!(doc2_dom.append_child(doc2, sr2), Err(DomError::HierarchyRequest));
    doc2_dom.remove_child(sr2, t).unwrap();
    let e1 = doc2_dom.create_element(Namespace::Html, "html");
    doc2_dom.append_child(sr2, e1).unwrap();
    doc2_dom.append_child(doc2, sr2).unwrap();
    assert_eq!(doc2_dom.children(doc2).collect::<Vec<_>>(), vec![e1]);

    // insert_before_with_transient and move_before_with_transient attach transient observers
    // and deduplicate repeated registrations.
    let obs2 = ObserverId(2);
    dom.observe(
        obs2,
        target,
        MutationObserverInit { child_list: true, attributes: true, subtree: true, ..Default::default() },
    );
    let outside = dom.create_element(Namespace::Html, "article");
    dom.append_child(html, outside).unwrap();
    dom.insert_before_with_transient(outside, b, None).unwrap();
    dom.set_attr(b, "data-after", "1");
    let recs = dom.take_mutation_records(obs2);
    assert!(recs.iter().any(|r| r.kind == MutationKind::Attributes && r.target == b));
    dom.clear_transient_observers(obs2);

    dom.move_before_with_transient(outside, c, None).unwrap();
    dom.set_attr(c, "data-moved", "1");
    let recs = dom.take_mutation_records(obs2);
    assert_eq!(
        recs.iter().filter(|r| r.kind == MutationKind::Attributes && r.target == c).count(),
        1
    );
}

#[test]
fn w7_manual_slot_assignment_and_namespaced_attrs() {
    let (mut dom, _doc) = Dom::new_document();
    let host = dom.create_element(Namespace::Html, "div");
    let shadow = dom
        .attach_shadow_with_options(
            host,
            ShadowRootOptions {
                mode: ShadowMode::Open,
                delegates_focus: false,
                slot_assignment: SlotAssignmentMode::Manual,
                clonable: false,
                serializable: false,
            },
        )
        .unwrap();
    assert_eq!(dom.shadow_slot_assignment(shadow), Some(SlotAssignmentMode::Manual));

    let slot1 = dom.create_element(Namespace::Html, "slot");
    let slot2 = dom.create_element(Namespace::Html, "slot");
    dom.append_child(shadow, slot1).unwrap();
    dom.append_child(shadow, slot2).unwrap();

    let a = dom.create_element(Namespace::Html, "span");
    let b = dom.create_element(Namespace::Html, "em");
    let comment = dom.create_comment("not slottable");
    let stray = dom.create_element(Namespace::Html, "b");
    dom.append_child(host, a).unwrap();
    dom.append_child(host, b).unwrap();
    dom.append_child(host, comment).unwrap();

    // Manual mode ignores name/slot attributes until assign_slot() is called.
    dom.set_attr(slot1, "name", "x");
    dom.set_attr(a, "slot", "x");
    assert_eq!(dom.assigned_slot(a), None);
    assert!(dom.assigned_nodes(slot1, false).is_empty());

    // Assign preserves caller order, ignores duplicates & non-slottables, filters non-children.
    dom.assign_slot(slot1, &[b, comment, a, b, stray]);
    assert_eq!(dom.assigned_slot(b), Some(slot1));
    assert_eq!(dom.assigned_slot(a), Some(slot1));
    assert_eq!(dom.assigned_slot(stray), None);
    assert_eq!(dom.assigned_nodes(slot1, false), vec![b, a]);
    assert!(dom.has_assigned_nodes(slot1));
    assert!(!dom.has_assigned_nodes(slot2));
    assert_eq!(dom.flat_tree_parent(b), Some(slot1));
    assert_eq!(dom.flat_children(host), vec![slot1, slot2]);
    assert_eq!(dom.flat_children(slot1), vec![b, a]);

    // Reassigning `a` to `slot2` removes it from `slot1`.
    dom.assign_slot(slot2, &[a]);
    assert_eq!(dom.assigned_slot(a), Some(slot2));
    assert_eq!(dom.assigned_nodes(slot1, false), vec![b]);
    assert_eq!(dom.assigned_nodes(slot2, false), vec![a]);
    assert_eq!(dom.flat_children(slot1), vec![b]);
    assert_eq!(dom.flat_children(slot2), vec![a]);

    // Removing a child from host stops exposing it in slot assignment without panicking.
    dom.remove_child(host, b).unwrap();
    assert_eq!(dom.assigned_slot(b), None);
    assert!(dom.assigned_nodes(slot1, false).is_empty());
    dom.free_subtree(b);

    // Named mode ignores namespaced `name` / `slot` attributes.
    let named_host = dom.create_element(Namespace::Html, "div");
    let named_sr = dom.attach_shadow(named_host, ShadowMode::Open, false).unwrap();
    let named_slot = dom.create_element(Namespace::Html, "slot");
    dom.set_attr_ns(named_slot, AttrNamespace::Xml, "name", "ns");
    dom.append_child(named_sr, named_slot).unwrap();
    let child = dom.create_element(Namespace::Html, "p");
    dom.set_attr_ns(child, AttrNamespace::XLink, "slot", "ns");
    dom.append_child(named_host, child).unwrap();
    assert_eq!(dom.slot_name(named_slot), "");
    assert_eq!(dom.assigned_slot(child), Some(named_slot));
}

#[test]
fn w7_clonable_and_serializable_shadow_roots_and_noscript() {
    let (mut dom, _doc) = Dom::new_document();
    let host = dom.create_element(Namespace::Html, "div");
    let shadow = dom
        .attach_shadow_with_options(
            host,
            ShadowRootOptions {
                mode: ShadowMode::Closed,
                delegates_focus: true,
                slot_assignment: SlotAssignmentMode::Manual,
                clonable: true,
                serializable: true,
            },
        )
        .unwrap();
    let inner = dom.create_element(Namespace::Html, "span");
    let inner_txt = dom.create_text("shadow");
    dom.append_child(inner, inner_txt).unwrap();
    dom.append_child(shadow, inner).unwrap();
    let light = dom.create_element(Namespace::Html, "p");
    dom.append_child(host, light).unwrap();

    // Shallow clone STILL clones a `clonable: true` shadow root and its full subtree.
    let shallow = dom.clone_node(host, false, 100).unwrap();
    assert!(dom.children(shallow).next().is_none());
    let cloned_sr = dom.shadow_root(shallow).expect("clonable shadow root cloned");
    assert_eq!(dom.shadow_options(cloned_sr), dom.shadow_options(shadow));
    assert_eq!(dom.serialize_children(cloned_sr), "<span>shadow</span>");

    // Non-clonable shadow root is NOT cloned even on deep clone.
    let host2 = dom.create_element(Namespace::Html, "div");
    let sr2 = dom.attach_shadow(host2, ShadowMode::Open, false).unwrap();
    let p2 = dom.create_element(Namespace::Html, "b");
    dom.append_child(sr2, p2).unwrap();
    let deep2 = dom.clone_node(host2, true, 100).unwrap();
    assert_eq!(dom.shadow_root(deep2), None);

    // Budget cap rolls back cleanly when cloning a clonable shadow root exceeds `max_nodes`.
    let before = dom.node_count();
    assert_eq!(dom.clone_node(host, false, before + 2), Err(DomError::HierarchyRequest));
    assert_eq!(dom.node_count(), before);

    // Serialization with `serializable_shadow_roots: true` emits declarative <template> first.
    let opts = HtmlSerializeOptions {
        scripting: true,
        serializable_shadow_roots: true,
        shadow_roots: &[],
    };
    let expected_tmpl = concat!(
        "<template shadowrootmode=\"closed\" shadowrootdelegatesfocus=\"\" ",
        "shadowrootserializable=\"\" shadowrootclonable=\"\" ",
        "shadowrootslotassignment=\"manual\"><span>shadow</span></template><p></p>"
    );
    assert_eq!(dom.serialize_children_with_options(host, opts), expected_tmpl);
    assert_eq!(
        dom.serialize_html_with_options(host, opts),
        format!("<div>{expected_tmpl}</div>")
    );
    // Default innerHTML omits shadow root.
    assert_eq!(dom.serialize_children(host), "<p></p>");
    // Non-serializable shadow root omitted unless explicitly listed in `shadow_roots`.
    assert_eq!(dom.serialize_children_with_options(host2, opts), "");
    assert_eq!(
        dom.serialize_children_with_options(
            host2,
            HtmlSerializeOptions { scripting: true, serializable_shadow_roots: false, shadow_roots: &[sr2] }
        ),
        "<template shadowrootmode=\"open\"><b></b></template>"
    );

    // `<noscript>` text escaping depends on `scripting` option.
    let noscript = dom.create_element(Namespace::Html, "noscript");
    let raw = dom.create_text("<a>&");
    dom.append_child(noscript, raw).unwrap();
    assert_eq!(dom.serialize_html(noscript), "<noscript><a>&</noscript>");
    assert_eq!(
        dom.serialize_html_with_options(
            noscript,
            HtmlSerializeOptions { scripting: false, serializable_shadow_roots: false, shadow_roots: &[] }
        ),
        "<noscript>&lt;a&gt;&amp;</noscript>"
    );
}

#[test]
fn w7_compare_document_position_consistent_disconnected_order() {
    let (mut dom, _doc) = Dom::new_document();
    let root_a = dom.create_element(Namespace::Html, "div");
    let root_b = dom.create_element(Namespace::Html, "div");
    // Allocate a child of A *after* root_b so `child_a > root_b > root_a`.
    let child_a = dom.create_element(Namespace::Html, "span");
    let child_b = dom.create_element(Namespace::Html, "span");
    dom.append_child(root_a, child_a).unwrap();
    dom.append_child(root_b, child_b).unwrap();

    let dir_roots = dom.compare_document_position(root_a, root_b);
    assert_eq!(dom.compare_document_position(child_a, root_b), dir_roots);
    assert_eq!(dom.compare_document_position(root_a, child_b), dir_roots);
    assert_eq!(dom.compare_document_position(child_a, child_b), dir_roots);
    assert_ne!(dom.compare_document_position(root_b, child_a), dir_roots);
}

#[test]
fn w7_declarative_shadow_dom_start_tag_scripts_options_and_fragments() {
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    parser.feed(concat!(
        "<!DOCTYPE html><div id=h>",
        "<template shadowrootmode=open shadowrootdelegatesfocus ",
        "shadowrootslotassignment=manual shadowrootclonable shadowrootserializable>",
        "<script>live()</script>",
        "<svg><script>svgLive()</script></svg>",
        "<template><script>inert()</script></template>",
        "<slot></slot>",
        "</template>",
        "<template shadowrootmode=closed>ignored duplicate</template>",
        "</div>",
        "<section id=unclosed><template shadowrootmode=closed><p>eof"
    ));
    parser.set_eof();

    let mut executed = Vec::new();
    loop {
        match parser.step(&mut dom) {
            ParseStep::Done => break,
            ParseStep::NeedInput => panic!("unexpected NeedInput after set_eof"),
            ParseStep::ExecuteScript(s) => {
                executed.push(dom.text_content(s));
                parser.script_done();
            }
        }
    }
    assert_eq!(executed, vec!["live()", "svgLive()"]);

    let host = dom.get_element_by_id(doc, "h").unwrap();
    let sr = dom.shadow_root(host).expect("DSD attached");
    assert_eq!(
        dom.shadow_options(sr),
        Some(ShadowRootOptions {
            mode: ShadowMode::Open,
            delegates_focus: true,
            slot_assignment: SlotAssignmentMode::Manual,
            clonable: true,
            serializable: true,
        })
    );
    // Duplicate DSD fell back to an ordinary <template> light child of host.
    let light_children: Vec<_> = dom.children(host).collect();
    assert_eq!(light_children.len(), 1);
    assert!(dom.is_element(light_children[0], Namespace::Html, "template"));

    // Unclosed DSD at EOF still attached and freed its placeholder cleanly.
    let unclosed = dom.get_element_by_id(doc, "unclosed").unwrap();
    let unclosed_sr = dom.shadow_root(unclosed).expect("unclosed DSD attached");
    assert_eq!(dom.shadow_mode(unclosed_sr), Some(ShadowMode::Closed));
    assert_eq!(dom.serialize_children(unclosed_sr), "<p>eof</p>");

    // Fragment parsing: `parse_fragment` keeps <template> inert; `parse_fragment_with_declarative_shadow_roots` attaches it.
    let frag_safe = HtmlParser::parse_fragment(
        &mut dom,
        "div",
        Namespace::Html,
        "<div id=f1><template shadowrootmode=open><span>hi</span></template></div>",
    );
    let f1 = dom.children(frag_safe).next().unwrap();
    assert_eq!(dom.shadow_root(f1), None);

    let frag_unsafe = HtmlParser::parse_fragment_with_declarative_shadow_roots(
        &mut dom,
        "div",
        Namespace::Html,
        "<div id=f2><template shadowrootmode=open shadowrootslotassignment=manual><slot></slot></template></div>",
        None,
    )
    .expect("bounded parse succeeds");
    let f2 = dom.children(frag_unsafe).next().unwrap();
    let f2_sr = dom.shadow_root(f2).expect("setHTMLUnsafe DSD attached");
    assert_eq!(dom.shadow_slot_assignment(f2_sr), Some(SlotAssignmentMode::Manual));
}

#[test]
fn w7_incremental_bom_split_crlf_write_and_script_comment() {
    // Incremental feed strips a single leading BOM so DOCTYPE stays in NoQuirks mode.
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    parser.feed("");
    parser.feed("\u{feff}<!DOCTYPE html><p>ok</p>");
    parser.set_eof();
    assert_eq!(parser.step(&mut dom), ParseStep::Done);
    assert_eq!(dom.quirks_mode(doc), QuirksMode::NoQuirks);
    assert_eq!(dom.text_content(dom.document_element(doc).unwrap()), "ok");

    // Second BOM is preserved; fragment BOM is preserved.
    let (mut dom2, doc2) = HtmlParser::parse_document("\u{feff}\u{feff}hi");
    assert_eq!(dom2.text_content(dom2.document_element(doc2).unwrap()), "\u{feff}hi");
    let frag = HtmlParser::parse_fragment(&mut dom2, "div", Namespace::Html, "\u{feff}hi");
    assert_eq!(dom2.text_content(frag), "\u{feff}hi");

    // CR + LF split across consecutive `insert_at_cursor` calls collapses to a single LF.
    let mut tkz = Tokenizer::new();
    tkz.push_insertion_point();
    tkz.insert_at_cursor("a\r");
    tkz.insert_at_cursor("\nb");
    tkz.pop_insertion_point();
    tkz.set_eof();
    let mut text = String::new();
    while let Some(tok) = tkz.next_token() {
        match tok {
            Token::Text(s) | Token::Whitespace(s) => text.push_str(&s),
            Token::Eof => break,
            _ => {}
        }
    }
    assert_eq!(text, "a\nb");

    // `<!--comment-->` inside `<script>` stays in ScriptData state (does not break out to HTML Data).
    let (dom3, doc3) = HtmlParser::parse_document(
        "<!DOCTYPE html><script>var s = '<!--test-->'; var x = 1 < 2;</script><p>after</p>",
    );
    let scripts: Vec<_> = dom3
        .descendants(doc3)
        .filter(|&n| dom3.is_element(n, Namespace::Html, "script"))
        .collect();
    assert_eq!(scripts.len(), 1);
    assert_eq!(
        dom3.text_content(scripts[0]),
        "var s = '<!--test-->'; var x = 1 < 2;"
    );
}

#[test]
fn w7_event_dispatch_target_updates_stop_propagation_related_target_and_readd() {
    let (mut dom, doc) = Dom::new_document();
    let html = dom.create_element(Namespace::Html, "html");
    let host = dom.create_element(Namespace::Html, "div");
    let shadow = dom.attach_shadow(host, ShadowMode::Closed, false).unwrap();
    let inner = dom.create_element(Namespace::Html, "button");
    dom.append_child(doc, html).unwrap();
    dom.append_child(html, host).unwrap();
    dom.append_child(shadow, inner).unwrap();

    // 1. Even with 0 listeners on outer nodes, composed dispatch finishes with host as final_target
    //    (not leaking `inner`) and non-composed shadow dispatch clears target to None.
    let mut ev_comp = Event::new("ping", true, false);
    ev_comp.composed = true;
    let (mut d1, _) = EventDispatch::new_composed(&dom, inner, &mut ev_comp);
    while d1.next(&mut dom, &mut ev_comp).is_some() {}
    assert_eq!(ev_comp.target, Some(host));

    let mut ev_non = Event::new("ping", true, false);
    dom.add_event_listener(inner, "ping", ListenerId(1), ListenerOptions::default());
    let (mut d2, _) = EventDispatch::new_composed(&dom, inner, &mut ev_non);
    let inv = d2.next(&mut dom, &mut ev_non).unwrap();
    assert_eq!(inv.current_target, inner);
    assert_eq!(ev_non.target, Some(inner));
    ev_non.stop_propagation();
    assert!(d2.next(&mut dom, &mut ev_non).is_none());
    assert_eq!(ev_non.target, None);

    // 2. Composed event stopped inside shadow tree still restores outer `final_target` (`host`) post-dispatch.
    let mut ev_stop = Event::new("ping", true, false);
    ev_stop.composed = true;
    let (mut d3, _) = EventDispatch::new_composed(&dom, inner, &mut ev_stop);
    let inv = d3.next(&mut dom, &mut ev_stop).unwrap();
    assert_eq!(inv.current_target, inner);
    ev_stop.stop_propagation();
    assert!(d3.next(&mut dom, &mut ev_stop).is_none());
    assert_eq!(ev_stop.target, Some(host));

    // 3. `compute_composed_event_path_with_related` stops leaving shadow tree when `target == raw_rt`
    //    (WHATWG DOM §2.9 step 5.9).
    let path_same = compute_composed_event_path_with_related(&dom, inner, Some(inner), true);
    let nodes: Vec<_> = path_same.iter().map(|s| s.node).collect();
    assert_eq!(nodes, vec![inner, shadow]);

    // 4. `composed_path_for` returns empty for a node not in the path.
    assert!(composed_path_for(&path_same, Some(html)).is_empty());

    // 5. Removing and re-adding an identical listener during dispatch does NOT fire in the same turn.
    let box_el = dom.create_element(Namespace::Html, "div");
    dom.append_child(html, box_el).unwrap();
    dom.add_event_listener(box_el, "go", ListenerId(10), ListenerOptions::default());
    dom.add_event_listener(box_el, "go", ListenerId(11), ListenerOptions::default());
    let mut ev_readd = Event::new("go", false, false);
    let mut d4 = EventDispatch::new(&dom, box_el, &mut ev_readd);
    let mut fired = Vec::new();
    while let Some(inv) = d4.next(&mut dom, &mut ev_readd) {
        fired.push(inv.listener);
        if inv.listener == ListenerId(10) {
            dom.remove_event_listener(box_el, "go", ListenerId(11), false);
            dom.add_event_listener(box_el, "go", ListenerId(11), ListenerOptions::default());
        }
    }
    assert_eq!(fired, vec![ListenerId(10)]);
}

#[test]
fn w7_utf16_name_and_processing_instruction_validation() {
    // Lone surrogates MUST be rejected (not lossily mapped to valid U+FFFD).
    assert!(!is_valid_xml_name_utf16(&[0xD800]));
    assert!(!is_valid_xml_name_utf16(&[0xDC00]));
    assert!(!is_valid_xml_name_utf16(&[0xDFFF]));
    assert!(!is_valid_xml_name_utf16(&[b'A' as u16, 0xD800]));
    assert!(!is_valid_processing_instruction_utf16(&[0xD800], &[b'x' as u16]));

    // U+FFFD itself is a valid XML NameStartChar; valid surrogate pairs in U+10000..=U+EFFFF are valid.
    assert!(is_valid_xml_name_utf16(&[0xFFFD]));
    assert!(is_valid_processing_instruction_utf16(&[0xFFFD], &[b'x' as u16]));
    assert!(is_valid_xml_name_utf16(&[0xD800, 0xDC00])); // U+10000
    assert!(is_valid_xml_name_utf16(&[0xD83D, 0xDE00])); // U+1F600
    assert!(is_valid_xml_name_utf16(&[0xDB7F, 0xDFFF])); // U+EFFFF

    // Surrogate pairs above U+EFFFF are invalid XML Names.
    assert!(!is_valid_xml_name_utf16(&[0xDB80, 0xDC00])); // U+F0000
    assert!(!is_valid_xml_name_utf16(&[0xDBFF, 0xDFFF])); // U+10FFFF

    // `?>` in UTF-16 PI data is rejected.
    assert!(!is_valid_processing_instruction_utf16(
        &[b'A' as u16],
        &[b'x' as u16, b'?' as u16, b'>' as u16]
    ));

    // PR #1079 UTF-16 helpers.
    let to_u16 = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
    assert!(is_valid_element_local_name_utf16(&to_u16("div")));
    assert!(is_valid_element_local_name_utf16(&to_u16("a=b")));
    assert!(!is_valid_element_local_name_utf16(&to_u16("5div")));
    assert!(is_valid_namespace_prefix_utf16(&to_u16("=")));
    assert!(!is_valid_attribute_local_name_utf16(&to_u16("=")));
    assert!(is_valid_attribute_local_name_utf16(&to_u16("data-x")));
    assert!(is_valid_doctype_name_utf16(&to_u16("")));
    assert!(!is_valid_doctype_name_utf16(&to_u16("html>")));

    // Non-XML names distinguish ASCII delimiters from all other code units.
    for unit in [0x80, 0xD800, 0xDC00, 0xFFFD, 0xFFFF] {
        assert!(is_valid_element_local_name_utf16(&[unit]));
        assert!(is_valid_attribute_local_name_utf16(&[unit]));
        assert!(is_valid_namespace_prefix_utf16(&[unit]));
        assert!(is_valid_doctype_name_utf16(&[unit]));
    }
    for ch in ('\0'..='\u{7f}').chain(['é', '海', '😀']) {
        for name in [ch.to_string(), format!("a{ch}"), format!("_{ch}")] {
            let units = to_u16(&name);
            assert_eq!(makepad_web_dom::is_valid_element_local_name(&name), is_valid_element_local_name_utf16(&units));
            assert_eq!(makepad_web_dom::is_valid_attribute_local_name(&name), is_valid_attribute_local_name_utf16(&units));
            assert_eq!(makepad_web_dom::is_valid_namespace_prefix(&name), is_valid_namespace_prefix_utf16(&units));
            assert_eq!(makepad_web_dom::is_valid_doctype_name(&name), is_valid_doctype_name_utf16(&units));
        }
    }
}

#[test]
fn document_edits_validate_the_resulting_root_and_doctype_before_detaching() {
    let (mut dom, doc) = Dom::new_document();
    let comment = dom.create_comment("one");
    let doctype = dom.create_doctype("html", "", "");
    let root = dom.create_element(Namespace::Html, "html");
    let tail = dom.create_comment("two");
    for child in [comment, doctype, root, tail] { dom.append_child(doc, child).unwrap(); }
    let fragment = dom.create_fragment();
    let new_root = dom.create_element(Namespace::Html, "html");
    dom.append_child(fragment, new_root).unwrap();
    let observer = ObserverId(1);
    dom.observe(observer, doc, MutationObserverInit { child_list: true, ..Default::default() });
    let generation = dom.generation();
    assert_eq!(dom.insert_before(doc, fragment, Some(doctype)), Err(DomError::HierarchyRequest));
    assert_eq!(dom.replace_child(doc, fragment, comment), Err(DomError::HierarchyRequest));
    assert_eq!(dom.move_before(doc, root, Some(doctype)), Err(DomError::HierarchyRequest));
    assert_eq!(dom.insert_before(doc, fragment, Some(new_root)), Err(DomError::NotFound));
    assert_eq!(dom.generation(), generation);
    assert_eq!(dom.first_child(fragment), Some(new_root));
    assert!(dom.take_mutation_records(observer).is_empty());

    dom.move_before(doc, root, None).unwrap();
    assert_eq!(dom.replace_child(doc, fragment, root), Ok(root));
    assert_eq!(dom.children(doc).collect::<Vec<_>>(), [comment, doctype, tail, new_root]);
    let records = dom.take_mutation_records(observer);
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].removed_nodes, [root]);
    assert_eq!(records[0].previous_sibling, Some(doctype));
    assert_eq!(records[0].next_sibling, Some(tail));
    assert_eq!(records[1].added_nodes, [root]);
    assert_eq!(records[2].removed_nodes, [root]);
    assert_eq!(records[2].added_nodes, [new_root]);
    assert_eq!(records[2].previous_sibling, Some(tail));

    let text = dom.create_text("x");
    dom.append_child(fragment, text).unwrap();
    assert_eq!(dom.replace_all(doc, Some(fragment)), Err(DomError::HierarchyRequest));
    assert_eq!(dom.parent(text), Some(fragment));
    dom.replace_all(doc, Some(new_root)).unwrap();
    assert_eq!(dom.children(doc).collect::<Vec<_>>(), [new_root]);
}

#[test]
fn w7_doctype_identifiers_across_input_boundaries() {
    use makepad_web_dom::tokenizer::Doctype;

    for (tail, public, system, force_quirks) in [
        (" PUBLIC 'a' \"s\">", Some("a"), Some("s"), false),
        (" public\"b\0c\">", Some("b\u{fffd}c"), None, false),
        (" PUBLIC'' 'z>", Some(""), Some("z"), true),
        (" PUBLIC 'x'  >", Some("x"), None, false),
        (" PUBLIC 'x' junk>", Some("x"), None, true),
        (" SYSTEM>", None, None, true),
        (" SYSTEM'foo' junk>", None, Some("foo"), false),
        (" SYSTEM \"x\0y\"", None, Some("x\u{fffd}y"), true),
    ] {
        let expected = Token::Doctype(Doctype {
            name: Some("html".into()),
            public_id: public.map(str::to_owned),
            system_id: system.map(str::to_owned),
            force_quirks,
        });
        let input = format!("<!doctype HTML{tail}");
        for split in 0..=input.len() {
            let mut t = Tokenizer::new();
            t.feed(&input[..split]);
            let token = t.next_token();
            t.feed(&input[split..]);
            t.set_eof();
            assert_eq!(token.or_else(|| t.next_token()).as_ref(), Some(&expected), "{tail} at {split}");
            assert_eq!(t.next_token(), Some(Token::Eof));
        }
    }
}

#[test]
fn w7_double_escaped_script_with_dashes_and_nulls() {
    use makepad_web_dom::tokenizer::{State, Tag};

    let body = "<!--x--<ScRiPt>-x--\0-</sCriPt>-y--\0-->";
    let input = format!("{body}</script>");
    for split in 0..=input.len() {
        let mut t = Tokenizer::new();
        t.feed("<script>");
        assert_eq!(t.next_token(), Some(Token::StartTag(Tag::named("script"))));
        t.set_state(State::ScriptData);
        let mut text = String::new();
        for part in [&input[..split], &input[split..]] {
            t.feed(part);
            while let Some(token) = t.next_token() {
                match token {
                    Token::Text(run) => text.push_str(&run),
                    Token::EndTag(tag) => {
                        assert_eq!(tag, Tag::named("script"));
                        assert_eq!(text, body.replace('\0', "\u{fffd}"));
                    }
                    other => panic!("unexpected {other:?} at {split}"),
                }
            }
        }
        assert_eq!(t.state(), State::Data, "at {split}");
    }
}
