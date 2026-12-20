#![forbid(unsafe_code)]

//! Wave 9 DOM & HTML5 parser WPT conformance tests:
//! - WHATWG HTML §4.12.1.1 steps 3 & 13: HTML `<script>` and SVG `<script>`
//!   (both open/close and self-closing) inside inert `<template>` clear
//!   `parser_inserted` while keeping `already_started = false` during document
//!   parsing, while fragment parsing preserves `already_started = true`, and
//!   Declarative Shadow DOM executes scripts unless nested inside an inert `<template>`.
//! - WHATWG DOM §4.2.3 `is_host_including_inclusive_ancestor` across parents,
//!   `<template>` content fragments, and `ShadowRoot` hosts, enforced uniformly
//!   by `insert_before`, `replace_child`, and `move_before`.
//! - WHATWG DOM §4.3.2 transient `MutationObserver` registration & clearing for
//!   `remove_child_with_transient`, `set_text_content_with_transient`, and
//!   `normalize_with_transient`.
//! - HTML5 parser & serializer edge cases (foster parenting in tables/templates/DSD,
//!   foreign content integration points, adoption agency, chunked streaming, and
//!   namespace-safe serialization).

use makepad_web_dom::{
    AttrNamespace, Dom, DomError, HtmlParser, HtmlSerializeOptions, MutationKind,
    MutationObserverInit, Namespace, NodeId, ObserverId, ParseStep, ShadowMode, ShadowRootOptions,
};

fn find_first_element(dom: &Dom, root: NodeId, ns: Namespace, tag: &str) -> Option<NodeId> {
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if dom.is_element(id, ns, tag) {
            return Some(id);
        }
        if let Some(shadow) = dom.shadow_root(id) {
            stack.push(shadow);
        }
        if let Some(content) = dom.template_content(id) {
            stack.push(content);
        }
        let mut kids: Vec<NodeId> = dom.children(id).collect();
        kids.reverse();
        stack.extend(kids);
    }
    None
}

fn parse_collecting_scripts(html: &str) -> (Dom, NodeId, Vec<NodeId>) {
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    parser.feed(html);
    parser.set_eof();
    let mut executed = Vec::new();
    loop {
        match parser.step(&mut dom) {
            ParseStep::ExecuteScript(script) => {
                executed.push(script);
                dom.set_script_flags(script, true, true);
                parser.script_done();
            }
            ParseStep::Done => break,
            ParseStep::NeedInput => panic!("parser requested input after finish()"),
        }
    }
    (dom, doc, executed)
}

#[test]
fn w9_inert_template_html_and_svg_scripts_clear_parser_inserted() {
    // 1. Document parse: HTML <script> and SVG <script> (normal & self-closing) inside
    //    inert <template> must NOT execute during parse, and must have
    //    parser_inserted == false && already_started == false so moving template.content
    //    into an active document will execute them (WHATWG HTML §4.12.1.1 steps 3 & 13).
    let html = concat!(
        "<!doctype html><body>",
        "<template id=t1>",
        "<script id=s_html>window.a = 1;</script>",
        "<svg><script id=s_svg>window.b = 2;</script><script id=s_svg_sc href='x.js'/></svg>",
        "</template>",
        "<script id=s_live>window.c = 3;</script>",
        "</body>"
    );
    let (dom, doc, executed) = parse_collecting_scripts(html);

    let s_live = find_first_element(&dom, doc, Namespace::Html, "script")
        .filter(|&n| dom.get_attr(n, "id") == Some("s_live"))
        .or_else(|| {
            dom.descendants(doc)
                .find(|&n| dom.get_attr(n, "id") == Some("s_live"))
        })
        .unwrap();
    assert_eq!(executed, vec![s_live], "only live script should execute during parse");

    let template = dom
        .descendants(doc)
        .find(|&n| dom.is_element(n, Namespace::Html, "template"))
        .unwrap();
    let content = dom.template_content(template).unwrap();

    let s_html = dom
        .descendants(content)
        .find(|&n| dom.get_attr(n, "id") == Some("s_html"))
        .unwrap();
    let e_html = dom.element_data(s_html).unwrap();
    assert!(!e_html.parser_inserted, "inert template HTML script must clear parser_inserted");
    assert!(!e_html.already_started, "inert template HTML script must NOT set already_started");

    let s_svg = dom
        .descendants(content)
        .find(|&n| dom.get_attr(n, "id") == Some("s_svg"))
        .unwrap();
    let e_svg = dom.element_data(s_svg).unwrap();
    assert!(!e_svg.parser_inserted, "inert template SVG script must clear parser_inserted");
    assert!(!e_svg.already_started, "inert template SVG script must NOT set already_started");

    let s_svg_sc = dom
        .descendants(content)
        .find(|&n| dom.get_attr(n, "id") == Some("s_svg_sc"))
        .unwrap();
    let e_svg_sc = dom.element_data(s_svg_sc).unwrap();
    assert!(
        !e_svg_sc.parser_inserted,
        "inert template self-closing SVG script must clear parser_inserted"
    );
    assert!(
        !e_svg_sc.already_started,
        "inert template self-closing SVG script must NOT set already_started"
    );
}

#[test]
fn w9_dsd_scripts_execute_unless_nested_in_inert_template_and_fragment_stays_started() {
    // 1. Declarative Shadow DOM script runs during parse; DSD nested inside an inert
    //    <template> stays inert and clears parser_inserted without marking already_started.
    let html = concat!(
        "<!doctype html><body>",
        "<div id=host1><template shadowrootmode=open><script id=dsd_live>1</script></template></div>",
        "<template id=outer><div id=host2><template shadowrootmode=open>",
        "<script id=dsd_inert>2</script>",
        "<svg><script id=dsd_svg_inert>3</script></svg>",
        "</template></div></template>",
        "</body>"
    );
    let (dom, doc, executed) = parse_collecting_scripts(html);
    assert_eq!(executed.len(), 1);
    assert_eq!(dom.get_attr(executed[0], "id"), Some("dsd_live"));

    let outer = dom
        .descendants(doc)
        .find(|&n| dom.get_attr(n, "id") == Some("outer"))
        .unwrap();
    let outer_content = dom.template_content(outer).unwrap();
    let dsd_inert = find_first_element(&dom, outer_content, Namespace::Html, "script").unwrap();
    assert_eq!(dom.get_attr(dsd_inert, "id"), Some("dsd_inert"));
    let e_inert = dom.element_data(dsd_inert).unwrap();
    assert!(!e_inert.parser_inserted);
    assert!(!e_inert.already_started);

    let dsd_svg = find_first_element(&dom, outer_content, Namespace::Svg, "script").unwrap();
    assert_eq!(dom.get_attr(dsd_svg, "id"), Some("dsd_svg_inert"));
    let e_svg = dom.element_data(dsd_svg).unwrap();
    assert!(!e_svg.parser_inserted);
    assert!(!e_svg.already_started);

    // 2. Fragment parsing (`innerHTML` / `template.innerHTML`): scripts MUST stay
    //    `already_started = true` even when inside a `<template>` in the fragment.
    let (mut frag_dom, _doc) = Dom::new_document();
    let frag = HtmlParser::parse_fragment(
        &mut frag_dom,
        "div",
        Namespace::Html,
        "<template><script id=frag_s>1</script><svg><script id=frag_svg>2</script></svg></template>",
    );
    let frag_s = find_first_element(&frag_dom, frag, Namespace::Html, "script").unwrap();
    assert!(
        frag_dom.element_data(frag_s).unwrap().already_started,
        "fragment-parsed HTML script inside <template> must stay already_started"
    );
    let frag_svg = find_first_element(&frag_dom, frag, Namespace::Svg, "script").unwrap();
    assert!(
        frag_dom.element_data(frag_svg).unwrap().already_started,
        "fragment-parsed SVG script inside <template> must stay already_started"
    );
}

#[test]
fn w9_host_including_inclusive_ancestor_and_cycle_rejection() {
    let (mut dom, doc) = Dom::new_document();
    let html = dom.create_element(Namespace::Html, "html");
    let body = dom.create_element(Namespace::Html, "body");
    let outer = dom.create_element(Namespace::Html, "div");
    let tmpl = dom.create_element(Namespace::Html, "template");
    let tmpl_content = dom.template_content(tmpl).unwrap();
    let inside_tmpl = dom.create_element(Namespace::Html, "section");
    let shadow_host = dom.create_element(Namespace::Html, "article");
    let shadow = dom.attach_shadow(shadow_host, ShadowMode::Open, false).unwrap();
    let deep = dom.create_element(Namespace::Html, "span");
    let sibling = dom.create_element(Namespace::Html, "p");

    dom.append_child(doc, html).unwrap();
    dom.append_child(html, body).unwrap();
    dom.append_child(body, outer).unwrap();
    dom.append_child(outer, tmpl).unwrap();
    dom.append_child(tmpl_content, inside_tmpl).unwrap();
    dom.append_child(inside_tmpl, shadow_host).unwrap();
    dom.append_child(shadow, deep).unwrap();
    dom.append_child(body, sibling).unwrap();

    // Host-including inclusive ancestor climbs parents, template content hosts, and shadow hosts.
    assert!(dom.is_host_including_inclusive_ancestor(deep, deep));
    assert!(dom.is_host_including_inclusive_ancestor(shadow, deep));
    assert!(dom.is_host_including_inclusive_ancestor(shadow_host, deep));
    assert!(dom.is_host_including_inclusive_ancestor(inside_tmpl, deep));
    assert!(dom.is_host_including_inclusive_ancestor(tmpl_content, deep));
    assert!(dom.is_host_including_inclusive_ancestor(tmpl, deep));
    assert!(dom.is_host_including_inclusive_ancestor(outer, deep));
    assert!(dom.is_host_including_inclusive_ancestor(doc, deep));
    assert!(!dom.is_host_including_inclusive_ancestor(sibling, deep));
    assert!(!dom.is_host_including_inclusive_ancestor(deep, outer));

    // Cycle rejection across template & shadow boundaries in insert_before, replace_child, move_before.
    assert_eq!(dom.append_child(deep, outer), Err(DomError::HierarchyRequest));
    assert_eq!(dom.append_child(deep, tmpl), Err(DomError::HierarchyRequest));
    assert_eq!(dom.append_child(deep, shadow_host), Err(DomError::HierarchyRequest));
    assert_eq!(dom.append_child(tmpl_content, outer), Err(DomError::HierarchyRequest));

    let placeholder = dom.create_element(Namespace::Html, "i");
    dom.append_child(deep, placeholder).unwrap();
    assert_eq!(
        dom.replace_child(deep, outer, placeholder),
        Err(DomError::HierarchyRequest)
    );
    assert_eq!(
        dom.replace_child(deep, tmpl, placeholder),
        Err(DomError::HierarchyRequest)
    );
    assert_eq!(
        dom.move_before(deep, shadow_host, Some(placeholder)),
        Err(DomError::HierarchyRequest)
    );
    assert_eq!(
        dom.move_before(deep, shadow, Some(placeholder)),
        Err(DomError::HierarchyRequest)
    );

    // Valid non-cyclic move_before inside the same shadow-including root succeeds.
    let shadow_b = dom.create_element(Namespace::Html, "b");
    dom.append_child(shadow, shadow_b).unwrap();
    dom.move_before(shadow, shadow_b, Some(deep)).unwrap();
    assert_eq!(dom.children(shadow).collect::<Vec<_>>(), vec![shadow_b, deep]);
}

#[test]
fn w9_transient_observers_on_remove_child_text_content_and_normalize() {
    let (mut dom, doc) = Dom::new_document();
    let root = dom.create_element(Namespace::Html, "div");
    let branch = dom.create_element(Namespace::Html, "section");
    let leaf = dom.create_element(Namespace::Html, "span");
    dom.append_child(doc, root).unwrap();
    dom.append_child(root, branch).unwrap();
    dom.append_child(branch, leaf).unwrap();

    let obs = ObserverId(10);
    dom.observe(
        obs,
        root,
        MutationObserverInit {
            child_list: true,
            attributes: true,
            character_data: true,
            subtree: true,
            ..Default::default()
        },
    );

    // 1. remove_child_with_transient attaches transient observer to detached branch.
    dom.remove_child_with_transient(root, branch).unwrap();
    dom.set_attr(leaf, "data-after", "1");
    let recs = dom.take_mutation_records(obs);
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].kind, MutationKind::ChildList);
    assert_eq!(recs[0].removed_nodes, vec![branch]);
    assert_eq!(recs[1].kind, MutationKind::Attributes);
    assert_eq!(recs[1].target, leaf);

    // After clearing transient observers, further mutations on detached branch are NOT observed.
    dom.clear_transient_observers(obs);
    dom.set_attr(leaf, "data-after", "2");
    assert!(dom.take_mutation_records(obs).is_empty());

    // 2. set_text_content_with_transient attaches transient observers to replaced children.
    let box_el = dom.create_element(Namespace::Html, "div");
    let removed_child = dom.create_element(Namespace::Html, "em");
    dom.append_child(root, box_el).unwrap();
    dom.append_child(box_el, removed_child).unwrap();
    let _ = dom.take_mutation_records(obs);

    dom.set_text_content_with_transient(box_el, "fresh");
    dom.set_attr(removed_child, "data-detached", "yes");
    let recs = dom.take_mutation_records(obs);
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].kind, MutationKind::ChildList);
    assert_eq!(recs[0].target, box_el);
    assert_eq!(recs[0].removed_nodes, vec![removed_child]);
    assert_eq!(recs[0].added_nodes.len(), 1);
    assert_eq!(recs[1].kind, MutationKind::Attributes);
    assert_eq!(recs[1].target, removed_child);
    dom.clear_transient_observers(obs);

    // 3. normalize_with_transient attaches transient observers to removed empty & merged text nodes.
    let holder = dom.create_element(Namespace::Html, "p");
    let empty_t = dom.create_text("");
    let t1 = dom.create_text("hel");
    let t2 = dom.create_text("lo");
    dom.append_child(root, holder).unwrap();
    dom.append_child(holder, empty_t).unwrap();
    dom.append_child(holder, t1).unwrap();
    dom.append_child(holder, t2).unwrap();
    let _ = dom.take_mutation_records(obs);

    dom.normalize_with_transient(holder);
    assert_eq!(dom.children(holder).collect::<Vec<_>>(), vec![t1]);
    assert_eq!(dom.character_data(t1), Some("hello"));
    // Mutating detached empty_t and t2 before clearing transient observers must still be observed.
    dom.set_character_data(empty_t, "revived-empty");
    dom.set_character_data(t2, "revived-merged");
    let recs = dom.take_mutation_records(obs);
    assert!(recs.iter().any(|r| r.kind == MutationKind::CharacterData && r.target == empty_t));
    assert!(recs.iter().any(|r| r.kind == MutationKind::CharacterData && r.target == t2));
    dom.clear_transient_observers(obs);
    dom.set_character_data(t2, "ignored-now");
    assert!(dom.take_mutation_records(obs).is_empty());
}

#[test]
fn w9_html5_parser_foster_foreign_chunked_and_serializer_matrix() {
    // 1. Chunked 1-byte streaming produces identical DOM serialization to single-chunk parse,
    //    including adoption agency, foster parenting, SVG camelCase, MathML, and entities.
    let samples = [
        "<!doctype html><table><tr><td>a</td></tr>bad<b>text</b></table>",
        "<!doctype html><b>1<i>2</b>3</i>",
        "<!doctype html><svg viewbox='0 0 10 10'><foreignObject><p>hi&amp;&nbsp;</p></foreignObject></svg>",
        "<!doctype html><math><mtext><div id=x>ok</div></mtext></math>",
        "<!doctype html><select><optgroup label=g><option>1<option>2<hr><option>3</select>",
        "<!doctype html><template><svg><lineargradient/></svg></template>",
    ];
    for sample in samples {
        let (whole_dom, whole_doc) = HtmlParser::parse_document(sample);
        let expected = whole_dom.serialize_html(whole_doc);

        let (mut chunk_dom, chunk_doc) = Dom::new_document();
        let mut parser = HtmlParser::new(chunk_doc);
        for ch in sample.chars() {
            let mut buf = [0u8; 4];
            parser.feed(ch.encode_utf8(&mut buf));
            let _ = parser.step(&mut chunk_dom);
        }
        parser.set_eof();
        while !matches!(parser.step(&mut chunk_dom), ParseStep::Done) {}
        assert_eq!(
            chunk_dom.serialize_html(chunk_doc),
            expected,
            "1-char streaming mismatch for: {sample}"
        );
    }

    // 2. HTML serialization options: rawtext <noscript> scripting flag, serializable shadow roots,
    //    and namespace attribute serialization without double prefixes.
    let (mut dom, doc) = Dom::new_document();
    let host = dom.create_element(Namespace::Html, "div");
    let noscript = dom.create_element(Namespace::Html, "noscript");
    let ns_text = dom.create_text("<p>&amp;</p>");
    dom.append_child(doc, host).unwrap();
    dom.append_child(host, noscript).unwrap();
    dom.append_child(noscript, ns_text).unwrap();
    dom.set_attr_ns(host, AttrNamespace::Xml, "lang", "en");
    dom.set_attr_ns(host, AttrNamespace::Xmlns, "xmlns", "http://www.w3.org/1999/xhtml");
    dom.set_attr_ns(host, AttrNamespace::XLink, "href", "#top");

    let shadow = dom
        .attach_shadow_with_options(
            host,
            ShadowRootOptions {
                delegates_focus: true,
                serializable: true,
                clonable: true,
                ..ShadowRootOptions::new(ShadowMode::Open)
            },
        )
        .unwrap();
    let inner = dom.create_element(Namespace::Html, "span");
    let inner_text = dom.create_text("shadow");
    dom.append_child(shadow, inner).unwrap();
    dom.append_child(inner, inner_text).unwrap();

    let with_script = dom.serialize_html_with_options(
        host,
        HtmlSerializeOptions {
            scripting: true,
            serializable_shadow_roots: true,
            shadow_roots: &[],
        },
    );
    assert!(with_script.contains("xml:lang=\"en\""));
    assert!(with_script.contains("xmlns=\"http://www.w3.org/1999/xhtml\""));
    assert!(with_script.contains("xlink:href=\"#top\""));
    assert!(with_script.contains("<noscript><p>&amp;</p></noscript>"));
    assert!(with_script.contains(
        "<template shadowrootmode=\"open\" shadowrootdelegatesfocus=\"\" shadowrootserializable=\"\" shadowrootclonable=\"\"><span>shadow</span></template>"
    ));

    let without_script = dom.serialize_html_with_options(
        host,
        HtmlSerializeOptions {
            scripting: false,
            serializable_shadow_roots: false,
            shadow_roots: &[],
        },
    );
    assert!(without_script.contains("<noscript>&lt;p&gt;&amp;amp;&lt;/p&gt;</noscript>"));
    assert!(!without_script.contains("shadowrootmode"));
}

/// Parses `markup` in small chunks, so markers and templates straddle them.
fn parsed_body(markup: &str) -> (Dom, NodeId) {
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    for chunk in markup.as_bytes().chunks(3) {
        parser.feed(std::str::from_utf8(chunk).unwrap());
        while matches!(parser.step(&mut dom), ParseStep::ExecuteScript(_)) {}
    }
    parser.set_eof();
    while parser.step(&mut dom) != ParseStep::Done {}
    let body = find_first_element(&dom, doc, Namespace::Html, "body").unwrap();
    (dom, body)
}

#[test]
fn template_for_patches_the_marked_place() {
    let cases = [
        ("<?start name=\"a\">Old<?end> rest", "<template for=a>New</template>", "New rest"),
        ("<?start name=\"a\">Old", "<template for=a></template>", ""),
        ("x <?marker name=\"a\"> y", "<template for=a><span>z</template>", "x <span>z</span> y"),
        // Ranges nest; the name on an `end` is ignored.
        ("<?start name=\"a\">1<?start name=\"b\">2<?end name=\"a\">3<?end>", "<template for=b>X</template>",
            "<?start name=\"a\"?>1X3<?end ?>"),
        // A patch may leave the next patch's marker behind.
        ("<?marker name=\"a\">!", "<template for=a>1<?marker name=\"a\"></template><template for=a>2</template>", "12!"),
        // Misnested content is fostered inside the target.
        ("<?marker name=\"a\">", "<template for=a><table><b>f</b></table></template>", "<b>f</b><table></table>"),
    ];
    for (place, patch, expected) in cases {
        let (dom, body) = parsed_body(&format!("<div>{place}</div>{patch}"));
        assert_eq!(dom.serialize_children(body), format!("<div>{expected}</div>"), "{place} {patch}");
    }
    // Without a matching marker, or for one in SVG, the template stays.
    for markup in [
        "<div><?marker name=\"b\"></div><template for=a>x</template>",
        "<svg><?marker name=\"a\"></svg><template for=a>x</template>",
    ] {
        let (dom, body) = parsed_body(markup);
        assert!(dom.serialize_children(body).ends_with("<template for=\"a\">x</template>"), "{markup}");
    }
}

#[test]
fn template_for_scripts_run_and_fragments_keep_to_themselves() {
    let (mut dom, doc) = Dom::new_document();
    let mut parser = HtmlParser::new(doc);
    parser.feed("<p><?marker name=\"a\"></p><template for=a><script>s</script></template>");
    parser.set_eof();
    assert!(matches!(parser.step(&mut dom), ParseStep::ExecuteScript(_)), "a patched-in script runs");
    while parser.step(&mut dom) != ParseStep::Done {}

    let fragment = HtmlParser::parse_fragment(
        &mut dom, "div", Namespace::Html, "<?marker name=\"a\"><template for=a>in</template>",
    );
    assert_eq!(dom.serialize_children(fragment), "in");
    // The fragment cannot reach a marker outside itself.
    let marker = HtmlParser::parse_fragment(&mut dom, "div", Namespace::Html, "<?marker name=\"c\">");
    let other = HtmlParser::parse_fragment(&mut dom, "div", Namespace::Html, "<template for=c>x</template>");
    assert_eq!(dom.serialize_children(marker), "<?marker name=\"c\"?>");
    assert_eq!(dom.serialize_children(other), "<template for=\"c\">x</template>");
}
