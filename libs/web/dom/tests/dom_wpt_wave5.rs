//! Wave 5 DOM conformance tests: foreign-content fragment parsing, namespace
//! attribute serialization, WHATWG DOM §2.9 relatedTarget retargeting and
//! clearTargets, atomic `replace_child` / `replace_all` / `move_before`, and
//! WHATWG DOM PR #1079 name and namespace validation.

#![forbid(unsafe_code)]

use makepad_web_dom::{
    compute_composed_event_path_with_related, is_valid_attribute_local_name, is_valid_doctype_name,
    is_valid_element_local_name, is_valid_namespace_prefix, validate_and_extract_attr_ns,
    validate_and_extract_element_ns, AttrNamespace, Dom, DomError, Event, EventDispatch, EventPhase,
    HtmlParser, ListenerId, ListenerOptions, MutationKind, MutationObserverInit, NameValidationError,
    Namespace, ObserverId, ShadowMode, XMLNS_NAMESPACE, XML_NAMESPACE,
};

#[test]
fn w5_foreign_fragment_does_not_break_out_to_html() {
    let (mut dom, _doc) = Dom::new_document();
    let frag = HtmlParser::parse_fragment(&mut dom, "svg", Namespace::Svg, "<p>hi</p><b>bold</b>");
    let children: Vec<_> = dom.children(frag).collect();
    assert_eq!(children.len(), 2);
    let p = dom.element_data(children[0]).unwrap();
    let b = dom.element_data(children[1]).unwrap();
    assert_eq!(p.ns, Namespace::Svg);
    assert_eq!(p.tag, "p");
    assert_eq!(b.ns, Namespace::Svg);
    assert_eq!(b.tag, "b");

    // In contrast, an HTML fragment containing `<svg><p>` DOES break out of `<svg>`.
    let html_frag = HtmlParser::parse_fragment(&mut dom, "div", Namespace::Html, "<svg><p>out</p></svg>");
    let kids: Vec<_> = dom.children(html_frag).collect();
    assert_eq!(kids.len(), 2);
    assert_eq!(dom.element_data(kids[0]).unwrap().ns, Namespace::Svg);
    assert_eq!(dom.element_data(kids[0]).unwrap().tag, "svg");
    assert_eq!(dom.element_data(kids[1]).unwrap().ns, Namespace::Html);
    assert_eq!(dom.element_data(kids[1]).unwrap().tag, "p");
}

#[test]
fn w5_serialize_namespace_attributes_without_double_prefix() {
    let (mut dom, _doc) = Dom::new_document();
    let el = dom.create_element(Namespace::Svg, "a");
    dom.set_attr_ns(el, AttrNamespace::XLink, "href", "https://example.com");
    dom.set_attr_ns(el, AttrNamespace::Xml, "lang", "en");
    dom.set_attr_ns(el, AttrNamespace::Xmlns, "xmlns", "http://www.w3.org/2000/svg");
    dom.set_attr_ns(el, AttrNamespace::Xmlns, "xlink", "http://www.w3.org/1999/xlink");
    assert_eq!(
        dom.serialize_html(el),
        "<a xlink:href=\"https://example.com\" xml:lang=\"en\" xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\"></a>"
    );

    // Parsed SVG attributes already carry their prefix and must not be double-prefixed.
    let (parsed_dom, doc) = HtmlParser::parse_document("<svg><a xlink:href=\"#x\" xml:lang=\"fr\"></a></svg>");
    let serialized = parsed_dom.serialize_html(doc);
    assert!(serialized.contains("xlink:href=\"#x\""));
    assert!(serialized.contains("xml:lang=\"fr\""));
    assert!(!serialized.contains("xlink:xlink:"));
    assert!(!serialized.contains("xml:xml:"));
}

#[test]
fn w5_replace_child_self_and_internal_mutation_records() {
    let (mut dom, doc) = Dom::new_document();
    let root = dom.create_element(Namespace::Html, "div");
    let a = dom.create_element(Namespace::Html, "span");
    let b = dom.create_element(Namespace::Html, "p");
    dom.append_child(doc, root).unwrap();
    dom.append_child(root, a).unwrap();
    dom.append_child(root, b).unwrap();

    let obs = ObserverId(1);
    dom.observe(obs, root, MutationObserverInit { child_list: true, ..Default::default() });

    // Self-replacement per WHATWG DOM §4.2.3: adopt detaches `a` (record 1),
    // then inserts `a` (record 2 with previous_sibling=None, next_sibling=Some(b)).
    dom.replace_child(root, a, a).unwrap();
    let recs = dom.take_mutation_records(obs);
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].kind, MutationKind::ChildList);
    assert_eq!(recs[0].removed_nodes, vec![a]);
    assert!(recs[0].added_nodes.is_empty());
    assert_eq!(recs[1].added_nodes, vec![a]);
    assert!(recs[1].removed_nodes.is_empty());
    assert_eq!(recs[1].previous_sibling, None);
    assert_eq!(recs[1].next_sibling, Some(b));

    // Internal replacement replaceChild(b, a): remove `b` (prev=Some(a)), then replace `a` with `b`.
    dom.replace_child(root, b, a).unwrap();
    let recs = dom.take_mutation_records(obs);
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].removed_nodes, vec![b]);
    assert_eq!(recs[0].previous_sibling, Some(a));
    assert!(recs[0].added_nodes.is_empty());
    assert_eq!(recs[1].removed_nodes, vec![a]);
    assert_eq!(recs[1].added_nodes, vec![b]);
    assert_eq!(dom.children(root).collect::<Vec<_>>(), vec![b]);
}

#[test]
fn w5_replace_with_transient_observers() {
    let (mut dom, doc) = Dom::new_document();
    let parent = dom.create_element(Namespace::Html, "div");
    let child = dom.create_element(Namespace::Html, "span");
    let extra = dom.create_element(Namespace::Html, "b");
    dom.append_child(doc, parent).unwrap();
    dom.append_child(parent, child).unwrap();

    let obs = ObserverId(7);
    dom.observe(
        obs,
        parent,
        MutationObserverInit { child_list: true, attributes: true, subtree: true, ..Default::default() },
    );

    dom.replace_all_with_transient(parent, None).unwrap();
    // Mutating the removed subtree must still be reported via transient observers.
    dom.set_attr(child, "data-k", "v");
    dom.append_child(child, extra).unwrap();
    let recs = dom.take_mutation_records(obs);
    assert_eq!(recs.len(), 3);
    assert_eq!(recs[0].kind, MutationKind::ChildList);
    assert_eq!(recs[0].removed_nodes, vec![child]);
    assert_eq!(recs[1].kind, MutationKind::Attributes);
    assert_eq!(recs[1].target, child);
    assert_eq!(recs[2].kind, MutationKind::ChildList);
    assert_eq!(recs[2].target, child);
    assert_eq!(recs[2].added_nodes, vec![extra]);

    dom.clear_transient_observers(obs);
    dom.set_attr(child, "data-k", "v2");
    assert!(dom.take_mutation_records(obs).is_empty());
}

#[test]
fn w5_move_before_preserves_state_and_validates_hierarchy() {
    let (mut dom, doc) = Dom::new_document();
    let root = dom.create_element(Namespace::Html, "div");
    let a = dom.create_element(Namespace::Html, "section");
    let b = dom.create_element(Namespace::Html, "section");
    let host = dom.create_element(Namespace::Html, "div");
    let shadow = dom.attach_shadow(host, ShadowMode::Open, false).unwrap();
    let inner = dom.create_element(Namespace::Html, "p");
    dom.append_child(doc, root).unwrap();
    dom.append_child(root, a).unwrap();
    dom.append_child(root, b).unwrap();
    dom.append_child(a, host).unwrap();
    dom.append_child(shadow, inner).unwrap();

    let obs = ObserverId(9);
    dom.observe(obs, root, MutationObserverInit { child_list: true, subtree: true, ..Default::default() });

    dom.move_before(b, host, None).unwrap();
    assert_eq!(dom.parent(host), Some(b));
    assert_eq!(dom.shadow_root(host), Some(shadow));
    assert_eq!(dom.children(shadow).collect::<Vec<_>>(), vec![inner]);
    let recs = dom.take_mutation_records(obs);
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].target, a);
    assert_eq!(recs[0].removed_nodes, vec![host]);
    assert_eq!(recs[1].target, b);
    assert_eq!(recs[1].added_nodes, vec![host]);

    // Disconnected node cannot move into connected parent.
    let detached = dom.create_element(Namespace::Html, "span");
    assert_eq!(dom.move_before(b, detached, None), Err(DomError::HierarchyRequest));
    // Ancestor cannot move into descendant.
    assert_eq!(dom.move_before(host, b, None), Err(DomError::HierarchyRequest));
}

#[test]
fn w5_related_target_retargeting_and_clear_targets() {
    let (mut dom, doc) = Dom::new_document();
    let html = dom.create_element(Namespace::Html, "html");
    let host = dom.create_element(Namespace::Html, "div");
    let light = dom.create_element(Namespace::Html, "input");
    let shadow = dom.attach_shadow(host, ShadowMode::Closed, false).unwrap();
    let shadow_input = dom.create_element(Namespace::Html, "input");
    let shadow_other = dom.create_element(Namespace::Html, "button");
    dom.append_child(doc, html).unwrap();
    dom.append_child(html, host).unwrap();
    dom.append_child(html, light).unwrap();
    dom.append_child(shadow, shadow_input).unwrap();
    dom.append_child(shadow, shadow_other).unwrap();

    // 1. Light target + shadow relatedTarget: retargeted to host throughout path.
    let mut ev = Event::new("focus", false, false);
    ev.related_target = Some(shadow_input);
    dom.add_event_listener(html, "focus", ListenerId(1), ListenerOptions { capture: true, ..Default::default() });
    dom.add_event_listener(light, "focus", ListenerId(2), ListenerOptions::default());
    let (mut d, _path) = EventDispatch::new_composed(&dom, light, &mut ev);
    let mut seen = Vec::new();
    while let Some(inv) = d.next(&mut dom, &mut ev) {
        seen.push((inv.listener.0, inv.phase, ev.target, ev.related_target));
    }
    assert_eq!(
        seen,
        vec![
            (1, EventPhase::Capturing, Some(light), Some(host)),
            (2, EventPhase::AtTarget, Some(light), Some(host)),
        ]
    );
    assert_eq!(ev.target, Some(light));
    assert_eq!(ev.related_target, Some(host));

    // 2. Shadow target + light relatedTarget: cleared to None post-dispatch.
    let mut ev2 = Event::new("focus", false, false);
    ev2.related_target = Some(light);
    let (mut d2, _) = EventDispatch::new_composed(&dom, shadow_input, &mut ev2);
    while d2.next(&mut dom, &mut ev2).is_some() {}
    assert_eq!(ev2.target, None);
    assert_eq!(ev2.related_target, None);

    // 3. Target = host, relatedTarget = shadow: early return with empty path & cleared targets.
    let mut ev3 = Event::new("heya", false, true);
    ev3.related_target = Some(shadow);
    let (mut d3, path3) = EventDispatch::new_composed(&dom, host, &mut ev3);
    assert!(path3.is_empty());
    assert!(d3.next(&mut dom, &mut ev3).is_none());
    assert_eq!(ev3.target, None);
    assert_eq!(ev3.related_target, None);

    // 4. Both target and relatedTarget inside same shadow tree: stops at shadow root even if composed.
    let path4 = compute_composed_event_path_with_related(&dom, shadow_input, Some(shadow_other), true);
    let nodes: Vec<_> = path4.iter().map(|s| s.node).collect();
    assert_eq!(nodes, vec![shadow_input, shadow]);
}

#[test]
fn w5_whatwg_dom_name_validation_pr1079() {
    assert!(is_valid_element_local_name("div"));
    assert!(is_valid_element_local_name("a=b"));
    assert!(is_valid_element_local_name("_foo:bar"));
    assert!(is_valid_element_local_name("smallEmoji🆖"));
    assert!(!is_valid_element_local_name(""));
    assert!(!is_valid_element_local_name("5div"));
    assert!(!is_valid_element_local_name("a b"));
    assert!(!is_valid_element_local_name("a>b"));
    assert!(!is_valid_element_local_name("a/b"));

    assert!(is_valid_attribute_local_name("data-x"));
    assert!(is_valid_attribute_local_name("5"));
    assert!(is_valid_attribute_local_name(":"));
    assert!(!is_valid_attribute_local_name(""));
    assert!(!is_valid_attribute_local_name("a=b"));
    assert!(!is_valid_attribute_local_name("a b"));

    assert!(is_valid_namespace_prefix("a=b"));
    assert!(!is_valid_namespace_prefix("a:b"));
    assert!(!is_valid_namespace_prefix(""));

    assert!(is_valid_doctype_name(""));
    assert!(is_valid_doctype_name("html"));
    assert!(!is_valid_doctype_name("html>"));
    assert!(!is_valid_doctype_name("ht ml"));

    assert_eq!(
        validate_and_extract_element_ns(Some(XML_NAMESPACE), "xml:foo"),
        Ok((Some(XML_NAMESPACE), Some("xml"), "foo"))
    );
    assert_eq!(
        validate_and_extract_element_ns(Some("https://example.com"), "xml:foo"),
        Err(NameValidationError::Namespace)
    );
    assert_eq!(
        validate_and_extract_element_ns(None, "p:foo"),
        Err(NameValidationError::Namespace)
    );
    assert_eq!(
        validate_and_extract_attr_ns(Some(XMLNS_NAMESPACE), "xmlns:x"),
        Ok((Some(XMLNS_NAMESPACE), Some("xmlns"), "x"))
    );
    assert_eq!(
        validate_and_extract_attr_ns(Some(XMLNS_NAMESPACE), "foo"),
        Err(NameValidationError::Namespace)
    );
    assert_eq!(
        validate_and_extract_attr_ns(Some("https://example.com"), "a:b:c"),
        Err(NameValidationError::InvalidCharacter)
    );
}
