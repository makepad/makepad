use makepad_web_dom::{
    AttrNamespace, Dom, DomError, HtmlParser, MutationKind, MutationObserverInit, Namespace, ObserverId, QuirksMode,
};

#[test]
fn parse_document_strips_single_leading_utf8_bom() {
    let html = "\u{feff}<!DOCTYPE html><html><head><title>T</title></head><body><p>ok</p></body></html>";
    let (dom, doc) = HtmlParser::parse_document(html);
    assert_eq!(dom.quirks_mode(doc), QuirksMode::NoQuirks);
    let root = dom.document_element(doc).expect("html element");
    assert!(dom.is_element(root, Namespace::Html, "html"));
    let body = dom
        .children(root)
        .find(|&c| dom.is_element(c, Namespace::Html, "body"))
        .expect("body");
    let first = dom.first_child(body).expect("p");
    assert!(dom.is_element(first, Namespace::Html, "p"));
    assert_eq!(dom.text_content(first), "ok");

    // A second U+FEFF after the first is preserved as text, not stripped.
    let (dom2, doc2) = HtmlParser::parse_document("\u{feff}\u{feff}<!DOCTYPE html><p>x</p>");
    assert_eq!(dom2.quirks_mode(doc2), QuirksMode::Quirks);
}

#[test]
fn set_text_content_and_replace_all_emit_single_atomic_child_list_record() {
    let (mut dom, doc) = Dom::new_document();
    let div = dom.create_element(Namespace::Html, "div");
    let old_a = dom.create_text("old-a");
    let old_b = dom.create_element(Namespace::Html, "span");
    dom.append_child(doc, div).unwrap();
    dom.append_child(div, old_a).unwrap();
    dom.append_child(div, old_b).unwrap();

    let obs = ObserverId(1);
    dom.observe(
        obs,
        div,
        MutationObserverInit { child_list: true, ..Default::default() },
    );

    // Replacing existing children with non-empty text emits exactly 1 record.
    dom.set_text_content(div, "hello");
    let records = dom.take_mutation_records(obs);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].kind, MutationKind::ChildList);
    assert_eq!(records[0].target, div);
    assert_eq!(records[0].removed_nodes, vec![old_a, old_b]);
    assert_eq!(records[0].added_nodes.len(), 1);
    assert_eq!(dom.text_content(div), "hello");

    // Setting textContent to the same value still replaces atomically in 1 record.
    let prev_text = records[0].added_nodes[0];
    dom.set_text_content(div, "hello");
    let records = dom.take_mutation_records(obs);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].removed_nodes, vec![prev_text]);
    assert_eq!(records[0].added_nodes.len(), 1);
    assert_ne!(records[0].added_nodes[0], prev_text);

    // Clearing to empty emits 1 removal record; clearing when already empty emits 0.
    let cur_text = records[0].added_nodes[0];
    dom.set_text_content(div, "");
    let records = dom.take_mutation_records(obs);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].removed_nodes, vec![cur_text]);
    assert!(records[0].added_nodes.is_empty());

    dom.set_text_content(div, "");
    assert!(dom.take_mutation_records(obs).is_empty());

    // Self-replacement via replace_all emits 1 record.
    let only = dom.create_element(Namespace::Html, "b");
    dom.append_child(div, only).unwrap();
    let _ = dom.take_mutation_records(obs);
    dom.replace_all(div, Some(only)).unwrap();
    let records = dom.take_mutation_records(obs);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].removed_nodes, vec![only]);
    assert_eq!(records[0].added_nodes, vec![only]);
}

#[test]
fn replace_child_atomic_records_and_document_validation() {
    let (mut dom, doc) = Dom::new_document();
    let div = dom.create_element(Namespace::Html, "div");
    let a = dom.create_element(Namespace::Html, "a");
    let b = dom.create_element(Namespace::Html, "b");
    let c = dom.create_element(Namespace::Html, "c");
    dom.append_child(doc, div).unwrap();
    dom.append_child(div, a).unwrap();
    dom.append_child(div, b).unwrap();

    let obs = ObserverId(2);
    dom.observe(
        obs,
        div,
        MutationObserverInit { child_list: true, ..Default::default() },
    );

    // Simple replacement: 1 record with removed=[a], added=[c], next=Some(b).
    assert_eq!(dom.replace_child(div, c, a), Ok(a));
    let records = dom.take_mutation_records(obs);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].removed_nodes, vec![a]);
    assert_eq!(records[0].added_nodes, vec![c]);
    assert_eq!(records[0].previous_sibling, None);
    assert_eq!(records[0].next_sibling, Some(b));

    // Internal replacement: replacing c with existing sibling b -> 2 records (detach b with prev=Some(c), then replace c with b).
    assert_eq!(dom.replace_child(div, b, c), Ok(c));
    let records = dom.take_mutation_records(obs);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].removed_nodes, vec![b]);
    assert!(records[0].added_nodes.is_empty());
    assert_eq!(records[0].previous_sibling, Some(c));
    assert_eq!(records[1].removed_nodes, vec![c]);
    assert_eq!(records[1].added_nodes, vec![b]);
    assert_eq!(dom.children(div).collect::<Vec<_>>(), vec![b]);

    // Self replacement: replacing b with itself -> 2 records (detach b, then insert b).
    assert_eq!(dom.replace_child(div, b, b), Ok(b));
    let records = dom.take_mutation_records(obs);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].removed_nodes, vec![b]);
    assert!(records[0].added_nodes.is_empty());
    assert!(records[1].removed_nodes.is_empty());
    assert_eq!(records[1].added_nodes, vec![b]);

    // Replacing document root element with another element succeeds.
    let new_root = dom.create_element(Namespace::Html, "html");
    assert_eq!(dom.replace_child(doc, new_root, div), Ok(div));
    assert_eq!(dom.document_element(doc), Some(new_root));

    // Replacing document root element with text fails with HierarchyRequest.
    let txt = dom.create_text("nope");
    assert_eq!(dom.replace_child(doc, txt, new_root), Err(DomError::HierarchyRequest));
}

#[test]
fn transient_mutation_observers_lifecycle_and_reobserve() {
    let (mut dom, doc) = Dom::new_document();
    let parent = dom.create_element(Namespace::Html, "div");
    let child = dom.create_element(Namespace::Html, "section");
    let grandchild = dom.create_element(Namespace::Html, "p");
    dom.append_child(doc, parent).unwrap();
    dom.append_child(parent, child).unwrap();

    let obs = ObserverId(10);
    dom.observe(
        obs,
        parent,
        MutationObserverInit { child_list: true, attributes: true, subtree: true, ..Default::default() },
    );

    // Detach with transient observers: subsequent mutations inside removed `child` are observed.
    dom.detach_with_transient(child);
    dom.append_child(child, grandchild).unwrap();
    dom.set_attr(grandchild, "data-x", "1");

    let records = dom.take_mutation_records(obs);
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].target, parent);
    assert_eq!(records[0].removed_nodes, vec![child]);
    assert_eq!(records[1].target, child);
    assert_eq!(records[1].added_nodes, vec![grandchild]);
    assert_eq!(records[2].target, grandchild);
    assert_eq!(records[2].attribute_name.as_deref(), Some("data-x"));

    // After delivery, clearing transient observers stops observing the detached subtree.
    dom.clear_transient_observers(obs);
    dom.set_attr(grandchild, "data-x", "2");
    assert!(dom.take_mutation_records(obs).is_empty());

    // Re-observing the source target cancels transient registrations sourced from it.
    dom.append_child(parent, child).unwrap();
    let _ = dom.take_mutation_records(obs);
    dom.detach_with_transient(child);
    let _ = dom.take_mutation_records(obs);
    dom.observe(
        obs,
        parent,
        MutationObserverInit { child_list: true, attributes: true, subtree: true, ..Default::default() },
    );
    dom.set_attr(grandchild, "data-x", "3");
    assert!(dom.take_mutation_records(obs).is_empty());
}

#[test]
fn namespaced_id_not_indexed_on_clone_and_filtered_from_mutation_filter() {
    let (mut dom, doc) = Dom::new_document();
    let svg = dom.create_element(Namespace::Svg, "svg");
    dom.append_child(doc, svg).unwrap();
    dom.set_attr_ns(svg, AttrNamespace::Xml, "id", "xml-only");
    assert_eq!(dom.element_data(svg).unwrap().id(), None);
    assert_eq!(dom.element_data(svg).unwrap().attr_ns(AttrNamespace::Xml, "id"), Some("xml-only"));
    assert_eq!(dom.get_element_by_id(doc, "xml-only"), None);

    // Cloning an element with only xml:id must not index it into id_index.
    let cloned = dom.clone_node(svg, true, 100).unwrap();
    dom.append_child(svg, cloned).unwrap();
    assert_eq!(dom.get_element_by_id(doc, "xml-only"), None);

    // attributeFilter ignores non-null namespace attributes per WHATWG DOM §4.3.1.
    let obs = ObserverId(20);
    dom.observe(
        obs,
        svg,
        MutationObserverInit {
            attributes: true,
            attribute_filter: Some(vec!["href".into()]),
            ..Default::default()
        },
    );
    dom.set_attr_ns(svg, AttrNamespace::XLink, "href", "#a");
    assert!(dom.take_mutation_records(obs).is_empty());
    dom.set_attr(svg, "href", "#b");
    let records = dom.take_mutation_records(obs);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].attribute_name.as_deref(), Some("href"));
    assert_eq!(records[0].attribute_namespace, None);

    // remove_attr_ns removes only the matching (ns, name) attribute.
    dom.remove_attr_ns(svg, AttrNamespace::XLink, "href");
    assert_eq!(dom.element_data(svg).unwrap().attr_ns(AttrNamespace::XLink, "href"), None);
    assert_eq!(dom.element_data(svg).unwrap().attr_ns(AttrNamespace::None, "href"), Some("#b"));
}
