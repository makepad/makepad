//! Wave 3 DOM conformance tests: event dispatch stopPropagation at target,
//! SVG `<script>` execution/fragment semantics, `<dialog>` as a special element,
//! `<form>` fragment parsing context, custom element PCENChar validation, and
//! namespaced attribute indexing isolation.

use makepad_web_dom::{
    AttrNamespace, Dom, DomError, Event, EventDispatch, EventPhase, HtmlParser, ListenerId,
    ListenerOptions, Namespace, NodeId, ParseStep, ShadowMode, is_valid_shadow_host_tag,
};

fn find_el(dom: &Dom, root: NodeId, tag: &str) -> Option<NodeId> {
    dom.descendants(root)
        .find(|&n| dom.element_data(n).is_some_and(|e| e.tag == tag))
}

#[test]
fn stop_propagation_during_at_target_capture_cancels_at_target_bubble() {
    let (mut dom, doc) = Dom::new_document();
    let html = dom.create_element(Namespace::Html, "html");
    let body = dom.create_element(Namespace::Html, "body");
    let target = dom.create_element(Namespace::Html, "div");
    dom.append_child(doc, html).unwrap();
    dom.append_child(html, body).unwrap();
    dom.append_child(body, target).unwrap();

    // Two capture listeners and one bubble listener on target, plus bubble on body.
    dom.add_event_listener(
        target,
        "click",
        ListenerId(1),
        ListenerOptions { capture: true, ..Default::default() },
    );
    dom.add_event_listener(
        target,
        "click",
        ListenerId(2),
        ListenerOptions { capture: true, ..Default::default() },
    );
    dom.add_event_listener(
        target,
        "click",
        ListenerId(3),
        ListenerOptions { capture: false, ..Default::default() },
    );
    dom.add_event_listener(
        body,
        "click",
        ListenerId(4),
        ListenerOptions { capture: false, ..Default::default() },
    );

    // EventDispatch::new: stopPropagation in capture listener 1 allows capture
    // listener 2 on the same target/phase, then cancels at-target bubble 3 and body 4.
    let mut ev = Event::new("click", true, true);
    let mut dispatch = EventDispatch::new(&dom, target, &mut ev);
    let mut ran = Vec::new();
    while let Some(inv) = dispatch.next(&mut dom, &mut ev) {
        ran.push((inv.listener, inv.phase));
        if inv.listener == ListenerId(1) {
            ev.stop_propagation();
        }
    }
    assert_eq!(
        ran,
        vec![
            (ListenerId(1), EventPhase::AtTarget),
            (ListenerId(2), EventPhase::AtTarget),
        ]
    );

    // EventDispatch::new_composed: same semantics across composed paths.
    let mut ev2 = Event::new("click", true, true);
    ev2.composed = true;
    let (mut dispatch2, _path) = EventDispatch::new_composed(&dom, target, &mut ev2);
    let mut ran2 = Vec::new();
    while let Some(inv) = dispatch2.next(&mut dom, &mut ev2) {
        ran2.push((inv.listener, inv.phase));
        if inv.listener == ListenerId(1) {
            ev2.stop_propagation();
        }
    }
    assert_eq!(
        ran2,
        vec![
            (ListenerId(1), EventPhase::AtTarget),
            (ListenerId(2), EventPhase::AtTarget),
        ]
    );

    // stopImmediatePropagation stops even remaining capture listeners on the same target.
    let mut ev3 = Event::new("click", true, true);
    let mut dispatch3 = EventDispatch::new(&dom, target, &mut ev3);
    let mut ran3 = Vec::new();
    while let Some(inv) = dispatch3.next(&mut dom, &mut ev3) {
        ran3.push(inv.listener);
        if inv.listener == ListenerId(1) {
            ev3.stop_immediate_propagation();
        }
    }
    assert_eq!(ran3, vec![ListenerId(1)]);
}

#[test]
fn svg_script_document_and_fragment_flags() {
    // Document parsing: SVG <script> sets parser_inserted=true, already_started=false,
    // and pauses with ParseStep::ExecuteScript on both </script> and self-closing <script/>.
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    parser.feed("<!DOCTYPE html><svg><script>a()</script><script href=\"b.js\"/></svg>");
    parser.set_eof();
    let mut scripts = Vec::new();
    loop {
        match parser.step(&mut dom) {
            ParseStep::ExecuteScript(id) => scripts.push(id),
            ParseStep::Done => break,
            ParseStep::NeedInput => panic!("unexpected NeedInput after EOF"),
        }
    }
    assert_eq!(scripts.len(), 2, "both normal and self-closing SVG scripts must pause");
    for &id in &scripts {
        let el = dom.element_data(id).unwrap();
        assert_eq!(el.ns, Namespace::Svg);
        assert_eq!(el.tag, "script");
        assert!(el.parser_inserted);
        assert!(!el.already_started);
    }

    // Fragment parsing: SVG <script> sets parser_inserted=true, already_started=true,
    // and never pauses for execution.
    let (mut dom, _doc) = Dom::new_document();
    let frag = HtmlParser::parse_fragment(
        &mut dom,
        "div",
        Namespace::Html,
        "<svg><script>bad()</script><script/></svg>",
    );
    let svg_scripts: Vec<_> = dom
        .descendants(frag)
        .filter(|&n| {
            dom.element_data(n)
                .is_some_and(|e| e.ns == Namespace::Svg && e.tag == "script")
        })
        .collect();
    assert_eq!(svg_scripts.len(), 2);
    for id in svg_scripts {
        let el = dom.element_data(id).unwrap();
        assert!(el.parser_inserted);
        assert!(el.already_started, "fragment-parsed SVG script must be marked already_started");
    }

    // Template parsing: SVG <script> inside <template> does NOT pause for execution.
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    parser.feed("<!DOCTYPE html><template><svg><script>inert()</script></svg></template>");
    parser.set_eof();
    let mut paused = 0;
    loop {
        match parser.step(&mut dom) {
            ParseStep::ExecuteScript(_) => paused += 1,
            ParseStep::Done => break,
            ParseStep::NeedInput => panic!("unexpected NeedInput"),
        }
    }
    assert_eq!(paused, 0, "SVG script inside <template> must not pause for execution");

    // Empty `href` or `xlink:href` on SVG `<script>` must mark already_started and NOT pause
    // (SVG 2 §15.2 / HTML §4.12.1.1 step 26), whereas non-empty `href` overrides empty `xlink:href`.
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    parser.feed(
        "<!DOCTYPE html><svg>\
         <script xlink:href=\"\">bad()</script>\
         <script href=\"\" xlink:href=\"ok.js\">bad()</script>\
         <script href=\"ok.js\" xlink:href=\"\"></script>\
         </svg>",
    );
    parser.set_eof();
    let mut ran = Vec::new();
    loop {
        match parser.step(&mut dom) {
            ParseStep::ExecuteScript(id) => ran.push(id),
            ParseStep::Done => break,
            ParseStep::NeedInput => panic!("unexpected NeedInput"),
        }
    }
    assert_eq!(ran.len(), 1, "only the script with non-empty href should pause");
    assert_eq!(dom.get_attr(ran[0], "href"), Some("ok.js"));
}

#[test]
fn dialog_is_a_special_element() {
    // 1. Adoption agency stops at <dialog> as a furthest-block boundary:
    // <b><dialog>x</b></dialog> -> <b></b><dialog><b>x</b></dialog> (dialog stays outside <b>).
    let (dom, doc) = HtmlParser::parse_document("<!DOCTYPE html><b><dialog>x</b></dialog>");
    let body = find_el(&dom, doc, "body").unwrap();
    assert_eq!(dom.serialize_children(body), "<b></b><dialog><b>x</b></dialog>");

    // 2. <li> inside <dialog> does not implicitly close an outer <li> because <dialog>
    // is a special element that stops the "in body" <li> scan.
    let (dom, doc) = HtmlParser::parse_document("<!DOCTYPE html><ul><li>a<dialog><li>b</dialog></ul>");
    let body = find_el(&dom, doc, "body").unwrap();
    assert_eq!(
        dom.serialize_children(body),
        "<ul><li>a<dialog><li>b</li></dialog></li></ul>"
    );

    // 3. "Any other end tag" stops walking when it hits <dialog> as a special element,
    // so </span> does not pop <dialog> off the open stack.
    let (dom, doc) = HtmlParser::parse_document("<!DOCTYPE html><span><dialog>x</span>y</dialog>");
    let body = find_el(&dom, doc, "body").unwrap();
    assert_eq!(
        dom.serialize_children(body),
        "<span><dialog>xy</dialog></span>"
    );
}

#[test]
fn form_fragment_context_prevents_nested_form() {
    let (mut dom, _doc) = Dom::new_document();
    let frag = HtmlParser::parse_fragment(
        &mut dom,
        "form",
        Namespace::Html,
        "<form><p>inside</p></form>",
    );
    assert_eq!(dom.serialize_children(frag), "<p>inside</p>");

    // A stray </form> is ignored when no <form> is on the stack of open elements
    // (only the form element pointer is set for the context), so a following <form>
    // is still suppressed by the context form pointer.
    let frag2 = HtmlParser::parse_fragment(
        &mut dom,
        "form",
        Namespace::Html,
        "<p>a</p><form><input></form>",
    );
    assert_eq!(dom.serialize_children(frag2), "<p>a</p><input>");
}

#[test]
fn custom_element_pcen_char_validation() {
    for valid in [
        "my-element",
        "x-0",
        "a-b.c_d",
        "x-é",
        "a-\u{00B7}",
        "a-\u{200C}",
        "a-\u{3001}",
        "a-\u{10000}",
    ] {
        assert!(
            is_valid_shadow_host_tag(Namespace::Html, valid),
            "expected valid custom element name: {valid:?}"
        );
    }

    for invalid in [
        "a-B",          // uppercase ASCII
        "a-b:c",        // colon not in PCENChar
        "a-!",          // punctuation not in PCENChar
        "a-b c",        // space
        "a-\u{00D7}",   // multiplication sign excluded
        "a-\u{00F7}",   // division sign excluded
        "a-\u{037E}",   // Greek question mark excluded
        "a-\u{3000}",   // ideographic space excluded
        "a-\u{FFFE}",   // noncharacter excluded
        "annotation-xml",
        "font-face",
        "-leading-hyphen",
        "nohyphen",
    ] {
        assert!(
            !is_valid_shadow_host_tag(Namespace::Html, invalid),
            "expected invalid custom element name: {invalid:?}"
        );
    }

    let (mut dom, _doc) = Dom::new_document();
    let bad = dom.create_element(Namespace::Html, "a-b:c");
    assert_eq!(
        dom.attach_shadow(bad, ShadowMode::Open, false),
        Err(DomError::HierarchyRequest)
    );
    let good = dom.create_element(Namespace::Html, "x-é");
    assert!(dom.attach_shadow(good, ShadowMode::Open, false).is_ok());
}

#[test]
fn namespaced_id_and_class_attrs_do_not_clobber_unprefixed_indexes() {
    let (mut dom, doc) = Dom::new_document();
    let html = dom.create_element(Namespace::Html, "html");
    let el = dom.create_element(Namespace::Svg, "g");
    dom.append_child(doc, html).unwrap();
    dom.append_child(html, el).unwrap();

    // Setting namespaced id/class first must not populate id_index or classes.
    dom.set_attr_ns(el, AttrNamespace::Xml, "id", "xml-only");
    dom.set_attr_ns(el, AttrNamespace::XLink, "class", "xlink-only");
    assert_eq!(dom.get_element_by_id(doc, "xml-only"), None);
    assert!(dom.element_data(el).unwrap().classes.is_empty());

    // Setting unprefixed id/class populates indexes while keeping namespaced attrs separate.
    dom.set_attr(el, "id", "real-id");
    dom.set_attr(el, "class", "alpha beta");
    assert_eq!(dom.get_element_by_id(doc, "real-id"), Some(el));
    assert_eq!(dom.element_data(el).unwrap().classes, vec!["alpha", "beta"]);

    // Updating the namespaced attrs must not disturb unprefixed id_index or classes.
    dom.set_attr_ns(el, AttrNamespace::Xml, "id", "xml-updated");
    dom.set_attr_ns(el, AttrNamespace::XLink, "class", "xlink-updated");
    assert_eq!(dom.get_element_by_id(doc, "real-id"), Some(el));
    assert_eq!(dom.get_element_by_id(doc, "xml-updated"), None);
    assert_eq!(dom.element_data(el).unwrap().classes, vec!["alpha", "beta"]);

    // Removing the first matching attr (namespaced Xml "id" and XLink "class")
    // must NOT clear id_index or classes belonging to the unprefixed attrs.
    dom.remove_attr(el, "id");
    dom.remove_attr(el, "class");
    assert_eq!(dom.get_element_by_id(doc, "real-id"), Some(el));
    assert_eq!(dom.element_data(el).unwrap().classes, vec!["alpha", "beta"]);

    // Removing again now removes the unprefixed attrs and clears indexes.
    dom.remove_attr(el, "id");
    dom.remove_attr(el, "class");
    assert_eq!(dom.get_element_by_id(doc, "real-id"), None);
    assert!(dom.element_data(el).unwrap().classes.is_empty());
}
