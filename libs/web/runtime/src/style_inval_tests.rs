//! Hover filters and attribute invalidation keys.
#![forbid(unsafe_code)]

use super::*;
use crate::{PageSession, RuntimeConfig};
use makepad_web_types::{FixedTextMeasurer, PageCommand, Size};

fn page(html: &str) -> PageSession {
    let config = RuntimeConfig { enable_js: false, ..RuntimeConfig::default() };
    let mut page = PageSession::new(Size::new(400., 300.), config);
    page.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    page
}

fn by_id(page: &PageSession, id: &str) -> NodeId {
    let dom = &page.host.page.dom;
    dom.descendants(page.host.page.doc).find(|&n| dom.get_attr(n, "id") == Some(id)).expect("element with id")
}

fn hover_filter(page: &PageSession) -> HoverFilter {
    HoverFilter::build(&page.host.page.sheets, &page.host.shadow)
}

#[test]
fn hover_filter_rejects_unkeyable_has_hover() {
    let p = page("<style>:has(.x:hover){color:red}</style><div class=x></div>");
    assert!(hover_filter(&p).has_nonlocal_hover);
}

#[test]
fn attr_invalidator_still_falls_back_on_unkeyed_not_has_sibling() {
    let p = page("<style>.a ~ :not(:has(.c)){color:red}</style>");
    assert!(AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow).has_nonlocal_selectors);
}

#[test]
fn attr_invalidator_handles_sibling_with_not_has_and_lhs_has_sibling() {
    let mut p = page("<style>.TQc1id .tsRboc ~ .tsRboc:not(:has(.yTFeqb)){background:red}
        .a:has(.c) + .b{background:red} .a:has(.c) + .b + .d{background:red}</style>
        <div class=TQc1id><div class=tsRboc></div><div class=tsRboc id=rhs><i id=y></i></div></div>
        <div class=a id=a><i id=c></i></div><div id=b class=b></div><div id=d class=d></div>");
    let [rhs, y, a, c, b, d] = ["rhs", "y", "a", "c", "b", "d"].map(|id| by_id(&p, id));
    let inv = AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
    assert!(!inv.has_nonlocal_selectors);
    for (node, class, expected) in [(y, "yTFeqb", vec![rhs]), (c, "c", vec![a, b, d])] {
        p.host.page.dom.set_attr(node, "class", class);
        let roots = inv.expand_roots(&p.host.page.dom, p.host.page.doc, &[node]).expect("local roots");
        assert_eq!(roots.iter().copied().collect::<HashSet<_>>(), expected.into_iter().collect());
        assert!(crate::hover_fast::apply_incremental_restyle(&mut p.host, &roots));
        let patched = p.host.styles.elements.clone();
        let red = makepad_web_types::Color::rgb(255, 0, 0);
        assert_ne!(patched[&rhs].box_style.paint.background_color, red);
        for sibling in [b, d] {
            assert_eq!(patched[&sibling].box_style.paint.background_color == red, node == c);
        }
        p.host.dirty.style = true;
        p.host.flush_layout(&mut FixedTextMeasurer);
        assert_eq!(patched, p.host.styles.elements, "targeted attribute change agrees with full cascade");
    }
}

#[test]
fn is_where_not_hover_extracts_outer_key_without_match_all() {
    let p = page("<style>.cdx-button:is(:hover,:focus){color:red} a:not(:hover){color:blue}</style>\
        <p id=p>text</p><span id=b class=cdx-button>button</span><a id=a href=#>link</a>");
    let f = hover_filter(&p);
    assert!(!f.self_keys.match_all, "an outer class keys the compound");
    assert!(!f.has_nonlocal_hover, ":is/:not around :hover stay local");
    assert!(f.self_keys.classes.contains("cdx-button") && f.self_keys.tags.contains("a"));
    let dom = &p.host.page.dom;
    assert_eq!(f.impact_of(dom, by_id(&p, "p")), HoverImpact::None, "a plain paragraph is skipped");
    assert_eq!(f.impact_of(dom, by_id(&p, "b")), HoverImpact::Subtree);
    assert_eq!(f.impact_of(dom, by_id(&p, "a")), HoverImpact::Subtree, ":not(:hover) still requires its outer `a`");
}

#[test]
fn sibling_combinator_scoped_to_trigger_key() {
    let p = page("<style>.cb:hover + .lbl{background:yellow} a:hover{color:red} .t:hover ~ .x{color:red}\
        .chain:hover + .y + .z{color:red}</style>\
        <a id=a href=#>link</a><div id=cb class=cb></div><div class=lbl></div><div id=t class=t></div><div id=c class=chain></div>");
    let f = hover_filter(&p);
    assert!(!f.next_sibling_keys.match_all && !f.self_keys.match_all);
    assert_eq!(f.next_sibling_keys.classes.iter().map(String::as_str).collect::<Vec<_>>(), ["cb"], "only the `+` trigger");
    assert!(f.next_sibling_keys.tags.is_empty(), "`a:hover` has no sibling combinator");
    let dom = &p.host.page.dom;
    assert_eq!(f.impact_of(dom, by_id(&p, "a")), HoverImpact::Subtree);
    assert_eq!(f.impact_of(dom, by_id(&p, "cb")), HoverImpact::NextSibling);
    assert_eq!(f.impact_of(dom, by_id(&p, "t")), HoverImpact::SubsequentSiblings, "`~` reaches every later sibling");
    assert_eq!(f.impact_of(dom, by_id(&p, "c")), HoverImpact::SubsequentSiblings, "a `+ +` chain reaches two siblings on");
}

#[test]
fn attr_only_hover_selector_uses_attr_key() {
    let p = page("<style>[role=\"button\"]:hover{color:red} [disabled]:hover{color:gray}</style>\
        <div id=btn role=button>b</div><div id=nav role=navigation>n</div><a id=a href=#>l</a>\
        <div id=up role=BUTTON>u</div><div id=dis disabled>d</div>");
    let f = hover_filter(&p);
    assert!(!f.self_keys.match_all, "attribute compounds have a key");
    let dom = &p.host.page.dom;
    assert_eq!(f.impact_of(dom, by_id(&p, "btn")), HoverImpact::Subtree);
    assert_eq!(f.impact_of(dom, by_id(&p, "nav")), HoverImpact::None);
    assert_eq!(f.impact_of(dom, by_id(&p, "a")), HoverImpact::None);
    assert_eq!(f.impact_of(dom, by_id(&p, "dis")), HoverImpact::Subtree, "a presence test keys by name");
    // `role` compares case-insensitively unless `s` is given: over-approximate either way.
    assert_eq!(f.impact_of(dom, by_id(&p, "up")), HoverImpact::Subtree);
}

#[test]
fn attr_invalidator_dual_key_handles_class_removal() {
    let mut html = String::from("<style>.a ~ .b{color:red} .open + .panel{display:block} li.active{font-weight:bold}</style>\
        <div id=x class=a></div><span></span><div id=b class=b></div><div id=o></div><div id=panel class=panel></div><ul id=ul>");
    for i in 0..32 {
        html.push_str(&format!("<li id=li{i}{}>item</li>", if i == 3 { " class=active" } else { "" }));
    }
    html.push_str("</ul>");
    let mut p = page(&html);
    let doc = p.host.page.doc;
    let (x, b, o, panel, li3) = (by_id(&p, "x"), by_id(&p, "b"), by_id(&p, "o"), by_id(&p, "panel"), by_id(&p, "li3"));
    p.host.page.dom.remove_attr(x, "class");
    p.host.page.dom.remove_attr(li3, "class");
    let inv = AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
    assert!(!inv.has_nonlocal_selectors);
    let dom = &p.host.page.dom;
    let roots = inv.expand_roots(dom, doc, &[x]).expect("local");
    assert_eq!(roots, [x, b], "the `~` target is found by its own class after `.a` is gone");
    assert_eq!(inv.expand_roots(dom, doc, &[o]).expect("local"), [o, panel], "a `+` target is the next element");
    assert_eq!(inv.expand_roots(dom, doc, &[li3]).expect("local"), [li3], "no sibling `li` is a target");
    let ul = by_id(&p, "ul");
    assert_eq!(inv.expand_roots(dom, doc, &[li3, ul]).expect("local"), [ul], "roots inside another root are dropped");
    let p = page("<style>.x:has(.y){color:red}</style><div id=x class=x><span id=c></span></div><div id=other></div>");
    let inv = AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
    assert!(!inv.has_nonlocal_selectors, "keyed `:has()` uses selective ancestor invalidation");
    assert_eq!(inv.expand_roots(&p.host.page.dom, p.host.page.doc, &[by_id(&p, "c")]).expect("local"), [by_id(&p, "x")],
        "mutating a descendant expands to the keyed `:has()` ancestor");
    assert_eq!(inv.expand_roots(&p.host.page.dom, p.host.page.doc, &[by_id(&p, "other")]).expect("local"), [by_id(&p, "other")],
        "mutating an unrelated node stays local");
    let p_univ = page("<style>:has(.y){color:red}</style><div id=x></div>");
    let inv_univ = AttrInvalidator::build(&p_univ.host.page.sheets, &p_univ.host.shadow);
    assert!(inv_univ.expand_roots(&p_univ.host.page.dom, p_univ.host.page.doc, &[by_id(&p_univ, "x")]).is_none(),
        "unkeyable `:has()` falls back to a full restyle");
    let p_complex = page("<style>.a:has(+ :is(.on ~ .b)){color:red}</style><div id=x></div>");
    let inv_complex = AttrInvalidator::build(&p_complex.host.page.sheets, &p_complex.host.shadow);
    assert!(inv_complex.expand_roots(&p_complex.host.page.dom, p_complex.host.page.doc, &[by_id(&p_complex, "x")]).is_none(),
        "`:has()` with combinators inside `:is()` falls back to a full restyle");
    let p_nested_has = page("<style>:is(.a:has(.on) + .b) + .c{color:rgb(255,0,0)}</style>\
        <div class=a><span id=t></span></div><div class=b></div><div id=c class=c></div>");
    let inv_nested = AttrInvalidator::build(&p_nested_has.host.page.sheets, &p_nested_has.host.shadow);
    assert!(inv_nested.has_nonlocal_selectors, "`:is(.a:has(.on) + .b) + .c` falls back cleanly");
    let p_nested_sib = page("<style>:is(.a + .b) + .c{color:rgb(0,128,0)}</style>\
        <div id=a></div><div class=b></div><div id=c class=c></div>");
    let inv_nested_sib = AttrInvalidator::build(&p_nested_sib.host.page.sheets, &p_nested_sib.host.shadow);
    assert!(inv_nested_sib.has_nonlocal_selectors, "`:is(.a + .b) + .c` falls back cleanly");
}

#[test]
fn attr_invalidator_direct_child_has_does_not_invalidate_html_on_deep_descendant_mutation() {
    let mut p = page("<html id=root><head><style>html:where(:has(>.srp)){background:red}</style></head>
        <body id=child><main><div><textarea id=deep></textarea></div></main></body></html>");
    let [root, child, deep] = ["root", "child", "deep"].map(|id| by_id(&p, id));
    let inv = AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
    check_class_change(&mut p, &inv, deep, "srp", &[deep], root, false);
    check_class_change(&mut p, &inv, child, "srp", &[root], root, true);
    check_class_change(&mut p, &inv, child, "", &[root], root, false);
}

#[test]
fn attr_invalidator_child_has_with_nested_combinator_still_walks_ancestors() {
    let mut p = page("<style>div:has(> .a .b){background:red}
        section:has(> :is(:not(:valid), :empty, :focus-within, :dir(rtl))){color:blue}</style>
        <div id=anchor><section id=section class=a><form><input id=b></form></section></div>");
    let [anchor, section, b] = ["anchor", "section", "b"].map(|id| by_id(&p, id));
    let inv = AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
    assert!(inv.has_parent_keys.is_empty());
    assert!(inv.has_ancestor_keys.matches(p.host.page.dom.element_data(section).unwrap()));
    p.host.page.dom.set_attr(b, "class", "b");
    assert_eq!(inv.expand_roots(&p.host.page.dom, p.host.page.doc, &[b]), Some(vec![anchor]));
}

// Exercise the selected subtrees, then independently cascade the whole document on the same DOM.
fn check_class_change(p: &mut PageSession, inv: &AttrInvalidator, node: NodeId, class: &str,
    expected_roots: &[NodeId], target: NodeId, expect_red: bool)
{
    p.host.page.dom.set_attr(node, "class", class);
    let roots = inv.expand_roots(&p.host.page.dom, p.host.page.doc, &[node]).expect("local roots");
    assert_eq!(roots.iter().copied().collect::<HashSet<_>>(), expected_roots.iter().copied().collect());
    assert!(crate::hover_fast::apply_incremental_restyle(&mut p.host, &roots));
    check_against_full(p, target, expect_red);
}

fn check_against_full(p: &mut PageSession, target: NodeId, expect_red: bool) {
    let patched = p.host.styles.elements.clone();
    assert_eq!(patched[&target].box_style.paint.background_color == makepad_web_types::Color::rgb(255, 0, 0), expect_red);
    p.host.dirty.style = true;
    p.host.flush_layout(&mut FixedTextMeasurer);
    assert_eq!(patched, p.host.styles.elements, "computed styles differ from the full cascade");
}

#[test]
fn attr_invalidator_not_with_ancestor_combinator_on_sibling_rule_stays_local_and_sound() {
    let mut p = page("<style>:not(.a > .b) ~ .c{background:red}</style>
        <div id=a class=a><div id=b class=b></div><div id=c class=c></div></div>");
    let [a, b, c] = ["a", "b", "c"].map(|id| by_id(&p, id));
    let inv = AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
    assert!(!inv.has_nonlocal_selectors);
    check_class_change(&mut p, &inv, a, "", &[a], c, true);
    check_class_change(&mut p, &inv, a, "a", &[a], c, false);
    check_class_change(&mut p, &inv, b, "", &[b, c], c, true);
    check_class_change(&mut p, &inv, c, "", &[c], c, false);
}

#[test]
fn attr_invalidator_not_with_inner_sibling_combinator_remains_sound() {
    let mut p = page("<style>:not(.x + .y) + .z{background:red}</style>
        <div id=x class=x></div><div class=y></div><div id=z class=z></div>");
    let [x, z] = ["x", "z"].map(|id| by_id(&p, id));
    let inv = AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
    assert!(inv.expand_roots(&p.host.page.dom, p.host.page.doc, &[x]).is_none());
    for (class, red) in [("", true), ("x", false)] {
        p.host.page.dom.set_attr(x, "class", class);
        p.host.flush_layout(&mut FixedTextMeasurer);
        check_against_full(&mut p, z, red);
    }
}

#[test]
fn attr_invalidator_serp_nested_sibling_keys_the_outer_subject() {
    let mut p = page(r#"<style>.Jd31eb ~ .bliT4d:not(:not(.Jd31eb, script, [style*="display:none"],
        [style*="display: none"]) ~ *) > .mF4Lff{background:red}</style>
        <div class=Jd31eb></div><div id=prev class=Jd31eb></div><div id=skip style="display:none"></div>
        <div class=bliT4d id=result><div class=mF4Lff id=text></div></div><div id=other></div>"#);
    let [prev, result, text, other] = ["prev", "result", "text", "other"].map(|id| by_id(&p, id));
    let inv = AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
    assert!(!inv.has_nonlocal_selectors && !inv.subseq_sibling_target_keys.match_all);
    check_class_change(&mut p, &inv, prev, "", &[prev, result], text, false);
    check_class_change(&mut p, &inv, prev, "Jd31eb", &[prev, result], text, true);
    check_class_change(&mut p, &inv, other, "unrelated", &[other], text, true);
}

#[test]
fn attr_invalidator_serp_unkeyed_has_uses_its_nearest_keyed_ancestor() {
    let mut p = page("<style>.OEFRze .eYq7id :has(.b1NYf), .B5aSS .tuBCJd > :has(+.UhEXwd){background:red}</style>
        <div class=OEFRze><section class=eYq7id id=desc><div id=a><i id=x></i></div></section></div>
        <div class=B5aSS><section class=tuBCJd id=sib><div id=b></div><i id=y></i></section></div><div id=other></div>");
    let [desc, a, x, sib, b, y, other] = ["desc", "a", "x", "sib", "b", "y", "other"].map(|id| by_id(&p, id));
    let inv = AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
    assert!(!inv.has_nonlocal_selectors && inv.has_parent_keys.is_empty() && inv.has_prev_sibling_keys.is_empty());
    for (node, class, root, target) in [(x, "b1NYf", desc, a), (y, "UhEXwd", sib, b)] {
        check_class_change(&mut p, &inv, node, class, &[root], target, true);
        check_class_change(&mut p, &inv, node, "", &[root], target, false);
    }
    check_class_change(&mut p, &inv, other, "b1NYf", &[other], a, false);
}

/// A page laid out once, so attribute changes can take the incremental path.
fn rendered(html: &str) -> PageSession {
    let mut p = page(html);
    p.devtools_set_perf_monitoring(true);
    p.host.flush_layout(&mut FixedTextMeasurer);
    assert!(p.host.has_rendered_once && !p.host.paint_tree.nodes.is_empty(), "laid out");
    p
}

/// Runs a frame with a fresh restyle count; includes a document-wide cascade when one ran.
fn frame(p: &mut PageSession) -> u32 {
    p.host.sub.devtools.frame_accum.style_dirty_count = 0;
    p.host.flush_layout(&mut FixedTextMeasurer);
    p.host.sub.devtools.frame_accum.style_dirty_count
}

fn items(n: usize, attrs: &str) -> String {
    (0..n).map(|i| format!("<i id=e{i} {attrs}>{i}</i>")).collect()
}

#[test]
fn container_markers_invalidate_only_their_readers() {
    let mut p = rendered(&format!("<!doctype html><html id=root><style>
        html[compact] #target, body[expanded] #target, main:has([playing]) #target,
        :lang(de) #target, main:read-write #target {{background:red}}
        </style><body id=body><main id=list><span id=status></span><i id=target>x</i>{}</main>", items(256, "")));
    let [root, body, list, status, target] = ["root", "body", "list", "status", "target"].map(|id| by_id(&p, id));
    for node in [root, body, list, status] {
        p.host.page.dom.set_attr(node, "animated", "");
    }
    assert_eq!(frame(&mut p), 0);
    check_against_full(&mut p, target, false);
    for (node, attr, value) in [(root, "compact", ""), (body, "expanded", ""), (status, "playing", ""),
        (root, "lang", "de"), (list, "contenteditable", "true")]
    {
        for add in [true, false] {
            if add { p.host.page.dom.set_attr(node, attr, value); } else { p.host.page.dom.remove_attr(node, attr); }
            let styled = frame(&mut p);
            if matches!(attr, "compact" | "expanded") { assert_eq!(styled, 1, "{attr}"); }
            check_against_full(&mut p, target, add);
        }
    }
}

#[test]
fn ancestor_keys_restyle_only_candidate_descendants() {
    let mut p = rendered(&format!("<!doctype html><style>
        .hot .target, [data-hot=yes] > section .target {{background:red}}
        .theme {{color:blue}} .theme .target {{background:red}}
        </style><main id=root><section><b class=target id=target>x</b></section>{}</main>", items(300, "")));
    let [root, target] = ["root", "target"].map(|id| by_id(&p, id));
    for (name, value, red) in [("class", "hot", true), ("class", "", false),
        ("data-hot", "yes", true), ("data-hot", "no", false)]
    {
        p.host.page.dom.set_attr(root, name, value);
        assert_eq!(frame(&mut p), 1, "{name}={value}");
        check_against_full(&mut p, target, red);
    }
    // This key is also read on the subject and changes inherited values.
    p.host.page.dom.set_attr(root, "class", "theme");
    assert!(frame(&mut p) > 300);
    check_against_full(&mut p, target, true);
}

#[test]
fn ancestor_keys_also_read_by_generated_content_restyle_the_owner() {
    for (name, selector, content, registration) in [
        ("data-state", "[data-state=new]", "attr(data-state)", ""),
        ("class", ".new", "attr(class)", ""),
        ("data-state", "[data-state=new]", "var(--caption)",
            "@property --caption{syntax:'*';inherits:false;initial-value:attr(data-state)}"),
    ] {
        let mut p = rendered(&format!("<!doctype html><style>{registration}
            main::before{{content:{content}}} {selector} b{{background:red}}
            </style><main id=root {name}=old><b id=target>x</b></main>"));
        let [root, target] = ["root", "target"].map(|id| by_id(&p, id));
        let old = p.host.styles.before[&root].box_style.misc.content.clone();
        let full = p.host.page.full_restyles;
        p.host.page.dom.set_attr(root, name, "new");
        frame(&mut p);
        assert_eq!(p.host.page.full_restyles, full, "{content}");
        let patched = p.host.styles.before.clone();
        assert_ne!(patched[&root].box_style.misc.content, old, "{content}");
        check_against_full(&mut p, target, true);
        assert_eq!(patched, p.host.styles.before, "{content}");
    }
}

#[test]
fn linked_shadow_sheet_tracks_only_the_attributes_its_content_reads() {
    use makepad_web_css::Content;
    use makepad_web_net::{MockTransport, RawHttpResponse, Url};
    let mut transport = MockTransport::default();
    let url = Url::parse("https://example.test/label.css").unwrap();
    let mut response = RawHttpResponse::new(200, b"span::before{content:attr(data-caption)}".to_vec());
    response.headers.push(("Content-Type".into(), "text/css".into()));
    transport.insert("GET", &url, response);
    let mut p = PageSession::with_transport(Size::new(400., 300.), RuntimeConfig::default(), transport);
    p.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(),
        html: "<!doctype html><div id=host><template shadowrootmode=open>
            <link rel=stylesheet href=label.css><span data-caption=old>text</span></template></div>".into()
    }, &mut FixedTextMeasurer);
    p.poll_until_idle(&mut FixedTextMeasurer, std::time::Duration::from_secs(1));
    let root = p.host.page.dom.shadow_root(by_id(&p, "host")).unwrap();
    let inv = AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
    let dom = &mut p.host.page.dom;
    let label = dom.descendants(root).find(|&n| dom.has_attr(n, "data-caption")).unwrap();
    assert_eq!(p.host.styles.before[&label].box_style.misc.content, Content::Text("old".into()));
    dom.set_attr(label, "data-other", "1");
    assert_eq!(inv.deps.diff(dom, label, dom.element_data(label).unwrap(), dom.element_snapshot(label).unwrap()), (None, false));
    dom.set_attr(label, "data-caption", "new");
    frame(&mut p);
    assert_eq!(p.host.styles.before[&label].box_style.misc.content, Content::Text("new".into()));
}

#[test]
fn structural_selectors_reach_inside_unchanged_siblings() {
    let mut p = rendered("<style>
        .card:has(+ .card:empty) b {background:red}
        .card:last-child b {color:blue}
        :is(.card + .card i) {color:green}
        </style><section id=list><div class=card><b id=label>label</b></div></section>");
    let (list, label) = (by_id(&p, "list"), by_id(&p, "label"));
    let card = p.host.page.dom.create_element(makepad_web_dom::Namespace::Html, "div");
    p.host.page.dom.set_attr(card, "class", "card");
    p.host.page.dom.append_child(list, card).unwrap();
    let restyles = p.host.page.full_restyles;
    frame(&mut p);
    assert_eq!(p.host.page.full_restyles, restyles);
    check_against_full(&mut p, label, true);
    p.host.page.dom.set_text_content(card, "content");
    frame(&mut p);
    check_against_full(&mut p, label, false);
}

#[test]
fn structural_selectors_are_local_to_possible_list_and_subject_keys() {
    let rules = "<!doctype html><style>
        .card:last-child b, .action + .card i, .card:has(+ .card) .badge,
        :has(> [role=dialog] .active) [data-dialog], :is(.action + .card .badge) {background:red}
        </style>";
    let p = rendered(&format!("{rules}<div id=list>
        <section><div class=card><b>Nested card</b></div></section><section></section>
        </div><div id=cards><section class=card><b>Card</b></section></div>
        <div id=dialogs><section><i data-dialog>Dialog</i></section></div>"));
    let inv = AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
    let crosses = |id| inv.structural_descendants.crosses(&p.host.page.dom, by_id(&p, id));
    assert!(!crosses("list"));
    assert!(crosses("cards"));
    assert!(crosses("dialogs"));
}

#[test]
fn a_new_child_and_attribute_edits_recheck_their_sibling_rules() {
    for selector in [".hot + .row b", ".row:has(+ .extra) b", ":is(.hot + .row b)", ":nth-last-child(2) b",
        "main:has(> .hot) b", ":has(> .extra) [data-label]"] {
        let mut p = rendered(&format!("<!doctype html><style>{selector} {{background:red}}</style>
            <main id=list><div id=first></div><div class=row><b id=label data-label>Label</b></div></main>"));
        let [list, first, label] = ["list", "first", "label"].map(|id| by_id(&p, id));
        let dom = &mut p.host.page.dom;
        let extra = dom.create_element(makepad_web_dom::Namespace::Html, "div");
        dom.set_attr(extra, "class", "extra");
        dom.append_child(list, extra).unwrap();
        dom.set_attr(first, "class", "hot");
        frame(&mut p);
        check_against_full(&mut p, label, true);
    }
}

#[test]
fn edits_below_a_relational_anchor_relayout_just_the_changed_boxes() {
    let mut p = rendered("<!doctype html><style>
        main:has(.on) + aside {background:red}
        </style><main><article><section id=a>old</section><section id=b>more</section></article>
        <article><b>unchanged</b></article></main><aside id=label></aside>");
    let [a, b, label] = ["a", "b", "label"].map(|id| by_id(&p, id));
    p.host.page.dom.set_text_content(a, "first");
    p.host.page.dom.set_text_content(b, "second");
    p.host.prepare_style_only();
    assert!(!p.host.dirty.layout);
    let roots: HashSet<_> = p.host.dirty.local_layout_roots.iter().copied().collect();
    assert_eq!(roots, HashSet::from([a, b]));
    frame(&mut p);
    check_against_full(&mut p, label, false);
    p.host.page.dom.set_attr(a, "class", "on");
    p.host.page.dom.set_text_content(b, "new");
    frame(&mut p);
    check_against_full(&mut p, label, true);
}

#[test]
fn functional_has_slotted_follows_changes_inside_an_assigned_element() {
    let mut p = rendered("<!doctype html><div><template shadowrootmode=open>
        <style>slot{display:block} slot:has-slotted(:empty),slot:has-slotted(:has(.live)){background:red}</style>
        <slot></slot></template><span id=light></span></div>");
    let light = by_id(&p, "light");
    let slot = p.host.page.dom.assigned_slot(light).unwrap();
    let child = p.host.page.dom.create_element(makepad_web_dom::Namespace::Html, "i");
    check_against_full(&mut p, slot, true);
    p.host.page.dom.append_child(light, child).unwrap();
    frame(&mut p);
    check_against_full(&mut p, slot, false);
    for (class, red) in [("live", true), ("", false)] {
        p.host.page.dom.set_attr(child, "class", class);
        frame(&mut p);
        check_against_full(&mut p, slot, red);
    }
    crate::dom_replace::detach(&mut p.host, child);
    frame(&mut p);
    check_against_full(&mut p, slot, true);
}

#[test]
fn queued_slot_and_light_tree_edits_keep_both_selector_origins() {
    let mut p = rendered("<!doctype html><style>#host:has(b) + aside{background:red}</style>
        <div id=host><template shadowrootmode=open><section><slot></slot></section></template>
        <div id=light></div></div><aside id=target>status</aside>");
    let [host, light, target] = ["host", "light", "target"].map(|id| by_id(&p, id));
    let dom = &mut p.host.page.dom;
    let wrapper = dom.first_child(dom.shadow_root(host).unwrap()).unwrap();
    assert!(crate::shadow_js::flat_ancestors(dom, light).any(|n| n == wrapper));
    let b = dom.create_element(makepad_web_dom::Namespace::Html, "b");
    let i = dom.create_element(makepad_web_dom::Namespace::Html, "i");
    dom.append_child(light, b).unwrap();
    p.host.reconcile_dom();
    assert!(p.host.dirty.tree_parents.contains(&light));
    p.host.page.dom.append_child(wrapper, i).unwrap();
    frame(&mut p);
    check_against_full(&mut p, target, true);
}

#[test]
fn edits_inside_a_list_can_restyle_descendants_of_an_untouched_row() {
    for selector in ["main:has(.on) b", "section:has(+ section .on) b", "main.hot b"] {
        let mut p = rendered(&format!("<!doctype html><style>{selector} {{background:red}}</style>
            <main id=list><section><b id=label>label</b></section>
            <section><i id=item></i><div id=a></div><div id=b></div></section></main>"));
        let [list, item, a, b, label] = ["list", "item", "a", "b", "label"].map(|id| by_id(&p, id));
        let dom = &mut p.host.page.dom;
        dom.set_text_content(a, "changed");
        dom.set_text_content(b, "changed again");
        dom.set_attr(item, "class", "on");
        dom.set_attr(list, "class", "hot");
        frame(&mut p);
        check_against_full(&mut p, label, true);
    }
}

#[test]
fn attributes_below_a_relational_anchor_preserve_selector_and_inheritance_changes() {
    for (selector, direct) in [
        ("main:has([data-on]) b", false),
        ("section:has(+ section [data-on]) b", false),
        ("section:has(+ section [data-on])", false),
        ("main.hot b", true),
    ] {
        let mut p = rendered(&format!("<!doctype html><style>
            main:has([data-on]){{padding:2px}} b{{background:currentColor}} {selector}{{color:red}}
            </style><main id=list><section><b id=label>label</b></section>
            <section><i id=item></i></section></main>"));
        let [list, item, label] = ["list", "item", "label"].map(|id| by_id(&p, id));
        if direct { p.host.page.dom.set_attr(list, "class", "hot"); }
        p.host.page.dom.set_attr(item, "data-on", "");
        frame(&mut p);
        check_against_full(&mut p, label, true);
    }
}

#[test]
fn queued_hover_reaches_descendants_despite_unrelated_dom_marks() {
    let mut p = rendered("<!doctype html><style>main:hover b{background:red}</style>
        <main id=list><section><b id=label>label</b></section><section id=other></section></main>");
    let [list, label, other] = ["list", "label", "other"].map(|id| by_id(&p, id));
    p.host.page.dom.set_attr(other, "data-unused", "");
    frame(&mut p);
    p.host.page.dom.set_pseudo_state_direct(list, makepad_web_dom::PseudoState::HOVER, true);
    p.host.dirty.pseudo_nodes.push(list);
    frame(&mut p);
    check_against_full(&mut p, label, true);
}

#[test]
fn wide_sibling_invalidation_keeps_both_directions_local() {
    let p = rendered(&format!("<style>.start ~ i {{color:red}} i:has(~ .end) {{color:blue}}</style>
        <div><i id=start></i>{}<i id=end></i></div><i id=outside></i>", "<i></i>".repeat(300)));
    let inv = AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
    let [start, end, outside] = ["start", "end", "outside"].map(|id| by_id(&p, id));
    for changed in [start, end] {
        let roots = inv.expand_roots(&p.host.page.dom, p.host.page.doc, &[changed]).unwrap();
        assert_eq!(roots.len(), 302);
        assert!(roots.contains(&start) && roots.contains(&end) && !roots.contains(&outside));
    }
}

#[test]
fn nonlocal_rules_only_reject_attributes_they_read() {
    let mut p = rendered("<style>
        .row:nth-child(2 of .watched) {background:red}
        .accent {color:green}
        </style><div><div id=a></div><div id=b class='row watched'></div></div>");
    let (a, b) = (by_id(&p, "a"), by_id(&p, "b"));
    let restyles = p.host.page.full_restyles;
    p.host.page.dom.set_attr(a, "class", "accent");
    frame(&mut p);
    p.host.page.dom.set_attr(b, "style", "height:24px");
    frame(&mut p);
    assert_eq!(p.host.page.full_restyles, restyles);
    p.host.page.dom.set_attr(a, "class", "accent watched");
    frame(&mut p);
    assert_eq!(p.host.page.full_restyles, restyles + 1);
    check_against_full(&mut p, b, true);
}

#[test]
fn attr_mutation_of_400_nodes_past_256_cliff_uses_snapshots_without_full_restyle() {
    let mut p = rendered(&format!("<style>.hovered{{background-color:rgb(255,0,0)}} .x + .x{{margin-left:1px}} #w{{color:rgb(1,2,3)}}</style>\
        <p id=w>w</p><div>{}</div>", items(400, "class=x data-ved=a")));
    let els: Vec<NodeId> = (0..400).map(|i| by_id(&p, &format!("e{i}"))).collect();
    // 400 writes of an attribute no selector names: past the DOM's 256-element list the
    // snapshots name every element, and the diff drops all of them.
    for (i, &e) in els.iter().enumerate() {
        p.host.page.dom.set_attr(e, "data-ved", &format!("b{i}"));
    }
    let dom = &p.host.page.dom;
    assert_eq!(dom.element_snapshot_count(), 400, "one snapshot per element, no cap");
    assert!(dom.dirty_attr_overflow_by_count(), "the list overflowed by its bound alone");
    assert_eq!(frame(&mut p), 0, "no element restyled");
    assert_eq!(p.host.page.dom.element_snapshot_count(), 0, "the restyle took the snapshots");

    // 390 more `data-ved` writes and `.hovered` on 10: the 10 restyle alone, as the full cascade.
    for (i, &e) in els.iter().enumerate() {
        if i % 40 == 0 {
            p.host.page.dom.set_attr(e, "class", "x hovered");
        } else {
            p.host.page.dom.set_attr(e, "data-ved", &format!("c{i}"));
        }
    }
    assert_eq!(frame(&mut p), 10, "only the elements whose class changed");
    check_against_full(&mut p, els[0], true);

    // The remaining class changes must produce the same styles however the batch is handled.
    for &e in &els {
        p.host.page.dom.set_attr(e, "class", "x hovered");
    }
    frame(&mut p);
    assert_eq!(p.host.page.dom.element_snapshot_count(), 0);
    check_against_full(&mut p, els[1], true);
}

#[test]
fn repeated_overflow_before_one_flush_queues_each_snapshot_once() {
    let batch = makepad_web_dom::MAX_DIRTY_ATTR_NODES + 1;
    let mut p = rendered(&format!("<main>{}</main>", "<i></i>".repeat(batch * 4)));
    let rows = p.host.page.dom.descendants(p.host.page.doc)
        .filter(|&n| p.host.page.dom.is_element(n, makepad_web_dom::Namespace::Html, "i")).collect::<Vec<_>>();
    for (i, chunk) in rows.chunks(batch).enumerate() {
        for &n in chunk { p.host.page.dom.set_attr(n, "data-count", "1"); }
        p.host.reconcile_dom();
        assert_eq!(p.host.dirty.attr_nodes.len(), batch * (i + 1));
    }
    assert_eq!(frame(&mut p), 0);
    assert_eq!(p.host.page.dom.element_snapshot_count(), 0);
}

#[test]
fn wide_text_and_attribute_batches_keep_local_roots_on_a_page_with_slots() {
    let rows = makepad_web_dom::MAX_DIRTY_TREE_PARENTS + 1;
    let mut p = rendered(&format!("<!doctype html><style>
        slot:has-slotted {{ color:green }} .hot {{background:red}}
        </style><main><div><template shadowrootmode=open><slot></slot></template><i id=label>w</i></div>
        <section id=rows>{}</section></main>", "<div>before</div>".repeat(rows)));
    let root = by_id(&p, "rows");
    let label = by_id(&p, "label");
    let restyles = p.host.page.full_restyles;
    let dom = &mut p.host.page.dom;
    for row in dom.children(root).collect::<Vec<_>>() {
        dom.set_attr(row, "data-count", "1");
        dom.set_text_content(row, "after");
    }
    dom.set_attr(label, "class", "hot");
    assert!(dom.dirty_attr_overflow_by_count());
    frame(&mut p);
    assert_eq!(p.host.page.full_restyles, restyles, "a known edit in every row need not recascade the page");
    assert_eq!(p.host.page.dom.element_snapshot_count(), 0);
    assert_eq!(p.host.page.dom.text_content(root), "after".repeat(rows));
    check_against_full(&mut p, label, true);
}

#[test]
fn sparse_and_dense_batches_match_full_geometry_and_pixels() {
    let html = format!("<style>body{{margin:0}} i{{display:inline-block;width:6px;height:7px}} \
        .on{{width:8px;background:red}}</style>{}", items(60, ""));
    let (mut current, mut reference) = (rendered(&html), rendered(&html));
    let leaves = |p: &PageSession| p.host.page.dom.descendants(p.host.page.doc)
        .filter(|&n| p.host.page.dom.is_element(n, makepad_web_dom::Namespace::Html, "i")).collect::<Vec<_>>();
    let (left, right) = (leaves(&current), leaves(&reference));
    assert_eq!((left.len(), right.len()), (60, 60));
    for (count, class) in [(1, "on"), (40, "on"), (32, ""), (60, "on")] {
        for (p, ids) in [(&mut current, &left), (&mut reference, &right)] {
            for &node in &ids[..count] {
                p.host.page.dom.set_attr(node, "class", class);
            }
        }
        let styled = frame(&mut current);
        if count == 1 { assert!(styled <= 4, "one changed leaf restyled {styled} elements"); }
        reference.invalidate_render_tree();
        frame(&mut reference);
        let rect = |p: &PageSession, id| p.paint_tree().bounding_client_rect(crate::tree_build::layout_id(id)).unwrap();
        assert_eq!(rect(&current, left[0]).width, if class == "on" { 8. } else { 6. });
        for (i, (&a, &b)) in left.iter().zip(&right).enumerate() {
            assert_eq!(rect(&current, a), rect(&reference, b), "{count} edits, leaf {i}");
        }
        current.host.build_frame_display_list();
        let pixels = makepad_web_paint::rasterize_display_list(current.display_list().unwrap(), &Default::default());
        let tree = reference.paint_tree();
        let full = makepad_web_paint::build_display_list(tree, tree.viewport);
        assert!(pixels.rgba == makepad_web_paint::rasterize_display_list(&full, &Default::default()).rgba,
            "{count} edits, class {class:?}");
    }
}

#[test]
fn snapshot_diff_only_invalidates_actually_changed_class_and_ignores_unused_data_attr() {
    let mut p = rendered("<style>.c3 + .sib{background-color:rgb(255,0,0)} .hovered{color:rgb(0,0,255)}
        [DATA-Used]{color:rgb(0,128,0)} .anchor:has(.deep){outline:1px solid} #sib, #anchor, #w{color:rgb(1,2,3)}</style>
        <div><div id=t class='c0 c1 c2 c3 c4 c5 c6 c7 c8 c9 c10 c11'></div><div id=sib class=sib></div></div>
        <div id=anchor class=anchor><i id=d></i></div><p id=w>w</p>");
    let [anchor, t, sib, d] = ["anchor", "t", "sib", "d"].map(|id| by_id(&p, id));
    let inv = AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
    let (doc, own) = (p.host.page.doc, Reach::SELF);
    let mut diff = |edit: &dyn Fn(&mut Dom)| -> (Option<Reach>, bool) {
        edit(&mut p.host.page.dom);
        let snap = p.host.page.dom.take_element_snapshots().into_iter().find(|s| s.node == t);
        let dom = &p.host.page.dom;
        snap.map_or((None, false), |s| inv.deps.diff(dom, t, dom.element_data(t).unwrap(), &s))
    };
    let with = |extra: &str| format!("c0 c1 c2 c3 c4 c5 c6 c7 c8 c9 c10 c11{extra}");
    // `.hovered` added: no sibling rule reads it, though `.c3 + .sib` matches through t.
    assert_eq!(diff(&|d| d.set_attr(t, "class", &with(" hovered"))), (Some(own), false));
    // An unchanged class written again, and a class no selector names, are no change at all.
    assert_eq!(diff(&|d| d.set_attr(t, "class", &with(" hovered"))), (None, false));
    assert_eq!(diff(&|d| d.set_attr(t, "class", &with(" hovered unused"))), (None, false));
    // `.c3` removed: the sibling rule's left-hand side changed.
    let c3_gone = with(" hovered unused").replace("c3 ", "");
    assert_eq!(diff(&|d| d.set_attr(t, "class", &c3_gone)), (Some(Reach { siblings: true, ..Reach::SELF }), false));
    // `.deep` reaches the `:has()` anchor above.
    assert_eq!(diff(&|d| d.set_attr(t, "class", &format!("{c3_gone} deep"))), (Some(Reach { has: true, ..Reach::SELF }), false));
    // `data-*`: unused is nothing; a case-insensitive `[DATA-Used]` reads presence, removal and "".
    assert_eq!(diff(&|d| d.set_attr(t, "data-ved", "1")), (None, false));
    assert_eq!(diff(&|d| d.set_attr(t, "data-used", "x")), (Some(own), false));
    assert_eq!(diff(&|d| d.set_attr(t, "data-used", "")), (Some(own), false), "`x` -> `` is a change");
    assert_eq!(diff(&|d| d.remove_attr(t, "data-used")), (Some(own), false), "removed is not ``");
    assert_eq!(diff(&|d| { d.set_attr(t, "data-used", "y"); d.remove_attr(t, "data-used"); }), (None, false),
        "added and removed in one turn is no change");
    // The element's own declarations; an attribute a hint or pseudo-class may read; state.
    assert_eq!(diff(&|d| d.set_attr(t, "style", "color:red")), (Some(own), false));
    assert_eq!(diff(&|d| d.set_attr(t, "title", "t")), (Some(Reach::ALL), false), "a UA rule reads `[title]`");
    assert_eq!(diff(&|d| d.set_attr(t, "width", "9")), (Some(Reach::ALL), true), "a hint, and the layout input");
    assert_eq!(diff(&|d| d.set_pseudo_state(t, makepad_web_dom::PseudoState::HOVER, true)), (Some(Reach::ALL), true));
    // The reach decides the roots: `.hovered` restyles t alone, `.c3` its `+` sibling too, and
    // a `:has()` key the anchors above (none above t; d's anchor wraps d).
    let dom = &p.host.page.dom;
    assert_eq!(inv.expand_reach(dom, doc, &[(t, own)]), Some(vec![t]));
    assert_eq!(inv.expand_reach(dom, doc, &[(t, Reach { siblings: true, ..Reach::SELF })]), Some(vec![t, sib]));
    assert_eq!(inv.expand_reach(dom, doc, &[(t, Reach { has: true, ..Reach::SELF })]), Some(vec![t]));
    assert_eq!(inv.expand_reach(dom, doc, &[(d, own)]), Some(vec![d]), "d's own change skips the `:has()` walk");
    assert_eq!(inv.expand_reach(dom, doc, &[(d, Reach { has: true, ..Reach::SELF })]), Some(vec![anchor]));
    // No UA rule reads a style-inert attribute, so author selectors alone decide them.
    let mut ua = DepKeys::default();
    fn scan(rules: &[CssRule], keys: &mut DepKeys) {
        for rule in rules {
            match rule {
                CssRule::Style(r) => r.selectors.selectors.iter().for_each(|s| keys.add_complex(s)),
                CssRule::Media(m) => scan(&m.rules, keys),
                CssRule::Supports(s) => scan(&s.rules, keys),
                CssRule::LayerBlock(l) => scan(&l.rules, keys),
                _ => {}
            }
        }
    }
    scan(&makepad_web_css::parse_stylesheet(makepad_web_css::ua::UA_STYLESHEET).rules, &mut ua);
    assert!(ua.attrs.contains("hidden") && !ua.attrs.iter().any(|a| is_style_inert_attr(dom.element_data(t).unwrap(), a)),
        "UA attributes: {:?}", ua.attrs);

    // Through a frame: `.hovered` on the element with 12 classes, and an unused `data-ved`,
    // restyle that element alone; its `.c3 + .sib` sibling and the rest stay.
    // Without the inline `color` set above, which would win over `.hovered`.
    p.host.page.dom.set_attr(t, "class", &with(""));
    p.host.page.dom.remove_attr(t, "style");
    p.host.flush_layout(&mut FixedTextMeasurer);
    p.host.page.dom.set_attr(t, "class", &with(" hovered"));
    p.host.page.dom.set_attr(t, "data-ved", "2");
    assert_eq!(frame(&mut p), 1, "t alone");
    check_against_full(&mut p, sib, true);
}

#[test]
fn snapshot_lifecycle_cleans_up_after_restyle_without_leaking() {
    let mut p = rendered(&format!("<style>.a{{background-color:rgb(255,0,0)}} .b{{background-color:rgb(0,0,255)}} #w{{color:rgb(1,2,3)}}</style>\
        <p id=w>w</p><table id=t><tr><td>c</td></tr></table><div>{}</div>", items(300, "class=a")));
    let (t, e0) = (by_id(&p, "t"), by_id(&p, "e0"));
    let els: Vec<NodeId> = (0..300).map(|i| by_id(&p, &format!("e{i}"))).collect();
    let count = |p: &PageSession| p.host.page.dom.element_snapshot_count();
    // Frame 1, incremental: the restyle takes the snapshot.
    p.host.page.dom.set_attr(e0, "class", "b");
    assert_eq!((frame(&mut p), count(&p)), (1, 0));
    check_against_full(&mut p, e0, false);
    // Frame 2, a full restyle chosen at reconciliation (a table hint): the snapshots go with it.
    p.host.page.dom.set_attr(e0, "class", "a");
    p.host.page.dom.set_attr(t, "border", "1");
    frame(&mut p);
    assert_eq!(count(&p), 0, "no snapshot left");
    check_against_full(&mut p, e0, true);
    // Frame 3: a queued restyle a full one replaces (here forced) leaves its snapshots behind,
    // with e0's baseline `a` from before this frame.
    for &e in &els[1..] {
        p.host.page.dom.set_attr(e, "data-ved", "1");
    }
    p.host.page.dom.set_attr(e0, "class", "b");
    p.host.reconcile_dom();
    assert_eq!(p.host.dirty.attr_nodes.len(), 300, "past the bound, queued from the snapshots");
    p.host.dirty.style = true;
    frame(&mut p);
    check_against_full(&mut p, e0, false);
    assert_eq!(count(&p), 300, "the replaced queue's snapshots are stale now");
    // Frame 4: e0 back to `a`. Its stale snapshot (`a`) would read as no change; the stale ones
    // are retired, and as re-touched elements lost their baseline the overflowed list no
    // longer counts as recoverable: a full restyle.
    p.host.page.dom.set_attr(e0, "class", "a");
    for &e in &els[1..] {
        p.host.page.dom.set_attr(e, "data-ved", "2");
    }
    assert!(p.host.page.dom.dirty_attr_overflow_by_count());
    p.host.page.dom.retire_stale_element_snapshots();
    assert!(!p.host.page.dom.dirty_attr_overflow_by_count() && count(&p) == 0, "stale baselines dropped, list not recoverable");
    frame(&mut p);
    assert_eq!(count(&p), 0);
    check_against_full(&mut p, e0, true);
    // Frame 5: the same, bounded: e0 without its baseline restyles as changed in every way.
    p.host.page.dom.set_attr(e0, "class", "b");
    p.host.reconcile_dom();
    p.host.dirty.style = true;
    frame(&mut p);
    p.host.page.dom.set_attr(e0, "class", "a");
    assert_eq!((frame(&mut p), count(&p)), (1, 0), "restyled from the bounded list, nothing left");
    check_against_full(&mut p, e0, true);
    // A change the caller restyles itself drains the DOM and, with nothing queued, the snapshots.
    p.host.page.dom.set_attr(e0, "class", "b");
    p.host.sync_dom_generation();
    assert_eq!(count(&p), 0);
}

#[test]
fn inline_svg_edits_update_the_picture_and_its_intrinsic_box_locally() {
    let markup = |width: u32, x: u32| format!("<!doctype html><style>
        #panel{{position:relative;overflow:hidden;height:50px}}
        svg{{display:block}} [x='12']{{fill:red}}</style>
        <div id=panel><svg id=icon width='{width}' height='20'><g><rect id=rect x='{x}' width='8' height='9'/></g></svg></div>
        <main>{}</main>", items(50, ""));
    let mut p = rendered(&markup(30, 2));
    let (svg, rect) = (by_id(&p, "icon"), by_id(&p, "rect"));
    let before = (p.host.page.full_restyles, p.host.page.work.boxes_laid_out);
    let original = p.host.page.svg_sources[&svg].clone();
    p.host.page.dom.set_attr(rect, "x", "12");
    frame(&mut p);
    assert_ne!(p.host.page.svg_sources[&svg], original);
    assert_eq!((p.host.page.full_restyles, p.host.page.work.boxes_laid_out), before);
    p.host.page.dom.set_attr(svg, "width", "65");
    frame(&mut p);
    let reference = rendered(&markup(65, 12));
    assert_eq!(p.host.page.svg_sources[&svg], reference.host.page.svg_sources[&by_id(&reference, "icon")]);
    let bounds = |page: &PageSession| page.host.paint_tree.find(crate::tree_build::layout_id(by_id(page, "icon"))).unwrap().border_box;
    assert_eq!(bounds(&p), bounds(&reference));
    assert_eq!(bounds(&p).width, 65.);
    assert_eq!(p.host.page.full_restyles, before.0);
}

#[test]
fn hidden_inline_svg_edits_republish_document_filters() {
    let mut p = rendered("<!doctype html><div style='display:none'>
        <svg id=defs><filter id=blur><feGaussianBlur id=g stdDeviation='1'/></filter></svg>
        </div><p style='filter:url(#blur)'>text</p>");
    let [svg, blur] = ["defs", "g"].map(|id| by_id(&p, id));
    assert!(!p.host.styles.elements.contains_key(&svg));
    let original = p.host.page.svg_sources[&svg].clone();
    p.host.events_out.clear();
    p.host.page.dom.set_attr(blur, "stdDeviation", "8");
    frame(&mut p);
    let updated = &p.host.page.svg_sources[&svg];
    assert_ne!(updated, &original);
    assert!(p.host.events_out.iter().any(|e| matches!(e,
        crate::RuntimeEvent::Resource(crate::ResourceOp::PutSvg { handle, source })
            if *handle == makepad_web_types::SvgHandle::DOC_DEFS && source.contains(updated.as_str()))));
}

#[test]
fn snapshot_diff_handles_attr_fn_svg_container_style_and_cover_loss() {
    // 1. Named stylesheet `attr(title)` only tracks `title`: 400 `data-ved` edits still skip restyle.
    let mut p = rendered(&format!(
        "<style>p::before{{content:attr(title)}} #w{{color:rgb(1,2,3)}}</style><p id=w title=hi>w</p><div>{}</div>",
        items(400, "data-ved=a")
    ));
    for i in 0..400 {
        p.host.page.dom.set_attr(by_id(&p, &format!("e{i}")), "data-ved", "b");
    }
    assert_eq!(frame(&mut p), 0);

    // 2. Inline `attr(id)`, escaped `at\74r(data-x)`, `@container style(...)`, and SVG `id` rename.
    let mut p2 = rendered(
        "<style>@container style(--k: 1){b{color:rgb(255,0,0)}}</style>\
        <div id=box style='width:attr(id px)'></div>\
        <div id=esc style='width:at\\74r(data-x px)'></div>\
        <div id=cq data-n=0 style='--k:attr(data-n)'><b>c</b></div>\
        <svg><defs><linearGradient id=g></linearGradient></defs></svg>"
    );
    let [bx, esc, cq] = ["box", "esc", "cq"].map(|id| by_id(&p2, id));
    let grad = p2.host.page.dom.descendants(p2.host.page.doc)
        .find(|&n| p2.host.page.dom.get_attr(n, "id") == Some("g")).unwrap();
    let inv = AttrInvalidator::build(&p2.host.page.sheets, &p2.host.shadow);
    let mut diff_node = |n: NodeId, edit: &dyn Fn(&mut Dom)| -> (Option<Reach>, bool) {
        edit(&mut p2.host.page.dom);
        let snap = p2.host.page.dom.take_element_snapshots().into_iter().find(|s| s.node == n).unwrap();
        let dom = &p2.host.page.dom;
        inv.deps.diff(dom, n, dom.element_data(n).unwrap(), &snap)
    };
    assert_eq!(diff_node(bx, &|d| d.set_attr(bx, "id", "20")), (Some(Reach::SELF), false));
    assert_eq!(diff_node(esc, &|d| d.set_attr(esc, "data-x", "12")), (Some(Reach::SELF), false));
    assert_eq!(diff_node(cq, &|d| d.set_attr(cq, "data-n", "1")), (Some(Reach::SELF), false));
    assert_eq!(diff_node(grad, &|d| d.set_attr(grad, "id", "other")), (Some(Reach::ALL), true));
    // End-to-end `@container style(--expected: attr(data-n number))` updates child color on frame.
    let mut p_cq = rendered(
        "<style>@container style(--expected: attr(data-n number)){b{color:rgb(255,0,0)}}</style>\
        <div id=host data-n=0 style='--expected: 1'><b id=child>c</b></div>"
    );
    let (host_cq, child_cq) = (by_id(&p_cq, "host"), by_id(&p_cq, "child"));
    p_cq.host.page.dom.set_attr(host_cq, "data-n", "1");
    assert!(frame(&mut p_cq) >= 1);
    assert_eq!(p_cq.host.styles.elements[&child_cq].inherited.color, makepad_web_types::Color::rgb(255, 0, 0));

    // 3. Clearing snapshots mid-cycle blocks `dirty_attr_overflow_by_count`; queued untracked node
    // stays covered even if an inert attribute is written before the frame.
    let mut p3 = rendered(&format!("<style>.on{{color:red}} #w{{color:rgb(1,2,3)}}</style><p id=w>w</p><div>{}</div>", items(265, "")));
    let e0 = by_id(&p3, "e0");
    p3.host.page.dom.set_attr(e0, "class", "on");
    p3.host.page.dom.clear_element_snapshots();
    for i in 1..265 {
        p3.host.page.dom.set_attr(by_id(&p3, &format!("e{i}")), "data-ved", "x");
    }
    assert!(!p3.host.page.dom.dirty_attr_overflow_by_count(), "cover lost before overflow");
    p3.host.flush_layout(&mut FixedTextMeasurer);
    // Bounded untracked path: clear snapshots before reconcile, then write `data-ved` before frame.
    p3.host.page.dom.set_attr(e0, "class", "");
    p3.host.page.dom.clear_element_snapshots();
    p3.host.reconcile_dom();
    p3.host.page.dom.set_attr(e0, "data-ved", "late");
    assert_eq!(frame(&mut p3), 1, "untracked queued node is not masked by later inert write");
    check_against_full(&mut p3, e0, false);
}

#[test]
fn unkeyed_has_keeps_unrelated_mutations_local_and_falls_back_when_key_changes() {
    let mut p = rendered(r#"<style>
        :has(> [data-flag] .channel-host) .target { background: rgb(255, 0, 0); }
        .playing { opacity: 0.5; }
    </style>
    <div id=wrap><div id=mid><span id=host></span></div><div id=target class=target>t</div></div>
    <div id=prog style="transform: scaleX(0.1)"></div>
    <video id=vid></video>"#);
    let [mid, host, target, prog, vid] = ["mid", "host", "target", "prog", "vid"].map(|id| by_id(&p, id));
    let inv = AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
    assert!(!inv.has_nonlocal_selectors, "plain unkeyed :has() does not mark whole doc nonlocal");
    assert!(inv.has_unkeyed_has);

    // Unrelated inline style, class, custom attribute, and <video> playback attrs stay local (1 node, no full restyle).
    p.host.page.dom.set_attr(prog, "style", "transform: scaleX(0.8)");
    assert_eq!(frame(&mut p), 1, "inline style update on progress bar stays local under unkeyed :has()");
    p.host.page.dom.set_attr(prog, "class", "playing");
    assert_eq!(frame(&mut p), 1, "unrelated class toggle stays local under unkeyed :has()");
    p.host.page.dom.set_attr(prog, "video-id", "abc123");
    assert_eq!(frame(&mut p), 0, "unused custom attr stays local under unkeyed :has()");
    p.host.page.dom.set_attr(vid, "controlslist", "nodownload");
    p.host.page.dom.set_attr(vid, "playsinline", "");
    assert!(frame(&mut p) <= 1, "non-layout <video> attrs do not force full restyle");

    // Mutating the attribute and class inside the unkeyed :has() triggers a sound full restyle.
    p.host.page.dom.set_attr(mid, "data-flag", "1");
    p.host.page.dom.set_attr(host, "class", "channel-host");
    assert!(frame(&mut p) > 1, "mutating keys inside unkeyed :has() falls back soundly");
    check_against_full(&mut p, target, true);

    p.host.page.dom.remove_attr(mid, "data-flag");
    assert!(frame(&mut p) > 1, "removing attr inside unkeyed :has() falls back soundly");
    check_against_full(&mut p, target, false);
}

#[test]
fn unkeyed_has_child_checks_the_required_branch_before_restyling() {
    let mut p = rendered(r#"<style>
        :has(> [role=dialog]:not([aria-hidden=true]) .item) .target { background: red }
        [aria-hidden=true] { opacity: 0.5 }
    </style>
    <div id=wrap><div id=dialog role=dialog><span class=item id=item></span></div>
        <div class=target id=target></div></div><div id=tip></div>"#);
    let [dialog, item, target, tip] = ["dialog", "item", "target", "tip"].map(|id| by_id(&p, id));
    p.host.page.dom.set_attr(tip, "aria-hidden", "true");
    assert_eq!(frame(&mut p), 1, "an unrelated attribute change stays local");
    check_against_full(&mut p, target, true);
    p.host.page.dom.set_text_content(tip, "0:12");
    assert!(frame(&mut p) <= 1, "adding text outside a matching branch stays local");
    check_against_full(&mut p, target, true);

    crate::dom_replace::detach(&mut p.host, item);
    frame(&mut p);
    check_against_full(&mut p, target, false);
    p.host.page.dom.append_child(dialog, item).unwrap();
    frame(&mut p);
    check_against_full(&mut p, target, true);
    p.host.page.dom.remove_attr(dialog, "role");
    crate::dom_replace::detach(&mut p.host, item);
    frame(&mut p);
    check_against_full(&mut p, target, false);
    p.host.page.dom.set_attr(dialog, "role", "dialog");
    p.host.page.dom.append_child(dialog, item).unwrap();
    frame(&mut p);
    check_against_full(&mut p, target, true);
    crate::dom_replace::detach(&mut p.host, dialog);
    frame(&mut p);
    check_against_full(&mut p, target, false);
}

#[test]
fn unkeyed_has_sibling_can_match_outside_the_changed_branch() {
    let mut p = rendered(r#"<style>
        :has(> .first + .next) .target { background: red }
    </style>
    <div><i class=first></i><i id=next></i><i class=target id=target></i></div>"#);
    let [next, target] = ["next", "target"].map(|id| by_id(&p, id));
    p.host.page.dom.set_attr(next, "class", "next");
    frame(&mut p);
    check_against_full(&mut p, target, true);
}

#[test]
fn unkeyed_has_covers_nested_anchors_and_their_siblings() {
    let mut p = rendered(&format!("<!doctype html><style>
        :has(> .branch .active) + .result b {{background:red}}
        </style><section id=top><div class=branch id=outer><div class=branch id=inner>
        <i id=item></i></div></div></section><div class=result id=result><b id=target>text</b></div>
        <aside>{}</aside>", items(100, "")));
    let [top, outer, inner, item, result, target] =
        ["top", "outer", "inner", "item", "result", "target"].map(|id| by_id(&p, id));
    let inv = AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
    let roots = inv.expand_roots(&p.host.page.dom, p.host.page.doc, &[item]).expect("bounded branch");
    assert_eq!(roots.into_iter().collect::<HashSet<_>>(), HashSet::from([top, result]));
    let verify = |p: &mut PageSession, red| {
        let before = p.host.page.full_restyles;
        assert!(frame(p) < 100, "the unrelated aside was restyled");
        assert_eq!(p.host.page.full_restyles, before);
        check_against_full(p, target, red);
    };
    p.host.page.dom.set_attr(item, "class", "active");
    verify(&mut p, true);
    p.host.page.dom.remove_attr(outer, "class");
    verify(&mut p, false);
    p.host.page.dom.set_attr(outer, "class", "branch");
    verify(&mut p, true);
    crate::dom_replace::detach(&mut p.host, item);
    verify(&mut p, false);
    p.host.page.dom.append_child(inner, item).unwrap();
    verify(&mut p, true);
    p.host.page.dom.remove_attr(outer, "class");
    crate::dom_replace::detach(&mut p.host, item);
    verify(&mut p, false);
}

#[test]
fn unkeyed_has_checks_old_key_values_before_widening() {
    let mut p = rendered("<!doctype html><style>
        :has(> .branch .active), :has(> #panel [id]), :has(> [role=dialog] .active) {background:red}
        </style><section id=wrap><div id=node role=menu><i class=active id=leaf></i></div></section>");
    let [wrap, node] = ["wrap", "node"].map(|id| by_id(&p, id));
    for (name, value) in [("role", "cell"), ("class", "active"), ("id", "other")] {
        p.host.page.dom.set_attr(node, name, value);
        assert!(frame(&mut p) <= 2, "{name} did not match a first child before or after the write");
        check_against_full(&mut p, wrap, false);
    }
    for (name, value) in [("role", "dialog"), ("class", "branch"), ("id", "panel")] {
        for (next, red) in [(value, true), ("other", false)] {
            let before = p.host.page.full_restyles;
            p.host.page.dom.set_attr(node, name, next);
            frame(&mut p);
            assert_eq!(p.host.page.full_restyles, before, "{name}={next}");
            check_against_full(&mut p, wrap, red);
        }
    }
}

#[test]
fn nonlocal_attribute_filter_preserves_explicit_and_pseudo_dependencies() {
    let mut p = rendered("<!doctype html><style>
        #target:nth-child(2 of [title]) {background:red}
        </style><section><i id=item></i><i id=target title=x>text</i></section>");
    let [item, target] = ["item", "target"].map(|id| by_id(&p, id));
    let before = p.host.page.full_restyles;
    p.host.page.dom.set_attr(item, "name", "first");
    frame(&mut p);
    assert_eq!(p.host.page.full_restyles, before);
    p.host.page.dom.set_attr(item, "title", "first");
    frame(&mut p);
    assert_eq!(p.host.page.full_restyles, before + 1);
    check_against_full(&mut p, target, true);

    let mut p = rendered("<!doctype html><style>
        #target:nth-child(2 of :lang(en)) {background:red}
        </style><section><i id=item lang=fr></i><i id=target lang=en>text</i></section>");
    let [item, target] = ["item", "target"].map(|id| by_id(&p, id));
    let before = p.host.page.full_restyles;
    p.host.page.dom.set_attr(item, "lang", "en");
    frame(&mut p);
    assert_eq!(p.host.page.full_restyles, before + 1);
    check_against_full(&mut p, target, true);
}

#[test]
fn unkeyed_has_qualified_child_key_reaches_past_a_nearer_branch() {
    let mut p = rendered("<!doctype html><style>
        :has(> .branch .active), :has(> :is([*|lang]) .active) {background:red}
        </style><section id=outer><div id=key><div class=branch><i id=item></i></div></div></section>");
    let [outer, key, item] = ["outer", "key", "item"].map(|id| by_id(&p, id));
    p.host.page.dom.set_attr(key, "xml:lang", "en");
    frame(&mut p);
    for (node, name, value, red) in [
        (item, "class", "active", true), (key, "xml:lang", "", false),
        (key, "xml:lang", "fr", true), (item, "class", "", false),
    ] {
        let before = p.host.page.full_restyles;
        if value.is_empty() { p.host.page.dom.remove_attr(node, name); }
        else { p.host.page.dom.set_attr(node, name, value); }
        frame(&mut p);
        assert_eq!(p.host.page.full_restyles, before + 1);
        check_against_full(&mut p, outer, red);
    }
}

#[test]
fn automatic_direction_rechecks_clean_descendants_when_css_direction_stays_put() {
    for (tag, attr) in [("main", "dir=Auto"), ("bdi", "")] {
        let mut p = rendered(&format!("<!doctype html><style>b:dir(rtl){{background:red}}</style>
            <{tag} id=box {attr} style='direction:ltr'><span id=row><b id=label>A</b></span></{tag}>"));
        let [container, row, label] = ["box", "row", "label"].map(|id| by_id(&p, id));
        let before = p.host.page.full_restyles;
        let dom = &mut p.host.page.dom;
        let rtl = dom.create_text("א");
        dom.insert_before(container, rtl, Some(row)).unwrap();
        frame(&mut p);
        assert_eq!(p.host.page.full_restyles, before);
        check_against_full(&mut p, label, true);
        crate::dom_replace::detach(&mut p.host, rtl);
        frame(&mut p);
        check_against_full(&mut p, label, false);
    }
}

#[test]
fn automatic_direction_text_edits_reach_the_owner_and_its_siblings() {
    let mut p = rendered("<!doctype html><style>main:dir(rtl) + aside{background:red}</style>
        <main dir=auto><span id=source>A</span><b>label</b></main><aside id=out></aside>");
    let [source, out] = ["source", "out"].map(|id| by_id(&p, id));
    let text = p.host.page.dom.first_child(source).unwrap();
    let before = p.host.page.full_restyles;
    p.host.page.dom.set_character_data(text, "א");
    frame(&mut p);
    assert_eq!(p.host.page.full_restyles, before);
    check_against_full(&mut p, out, true);
}

#[test]
fn direction_boundaries_change_which_text_the_ua_reads() {
    use makepad_web_css::Direction;
    let mut p = rendered("<!doctype html><main id=box dir=auto><span id=source>א</span><b>A</b></main>");
    let [container, source] = ["box", "source"].map(|id| by_id(&p, id));
    let dir = |p: &PageSession| p.host.styles.elements[&container].inherited.direction;
    assert_eq!(dir(&p), Direction::Rtl);
    p.host.page.dom.set_attr(source, "dir", "ltr");
    frame(&mut p);
    assert_eq!(dir(&p), Direction::Ltr);
    p.host.page.dom.remove_attr(source, "dir");
    frame(&mut p);
    assert_eq!(dir(&p), Direction::Rtl);
    let text = p.host.page.dom.first_child(source).unwrap();
    p.host.page.dom.set_character_data(text, "A");
    frame(&mut p);
    assert_eq!(dir(&p), Direction::Ltr);
}

#[test]
fn disabled_fieldset_restyles_controls_when_the_first_legend_changes() {
    let mut p = rendered("<!doctype html><style>input:disabled{background:red}</style>
        <fieldset id=group disabled><legend id=old><input id=control></legend></fieldset>");
    let [group, old, control] = ["group", "old", "control"].map(|id| by_id(&p, id));
    check_against_full(&mut p, control, false);
    let dom = &mut p.host.page.dom;
    let first = dom.create_element(makepad_web_dom::Namespace::Html, "legend");
    dom.insert_before(group, first, Some(old)).unwrap();
    frame(&mut p);
    check_against_full(&mut p, control, true);
    crate::dom_replace::detach(&mut p.host, first);
    frame(&mut p);
    check_against_full(&mut p, control, false);
}

#[test]
fn keyed_has_rechecks_indeterminate_radios_in_a_clean_branch() {
    let mut p = rendered("<!doctype html><style>
        .branch:has(input:indeterminate) b, .active {background:red}
        </style><form><section><div class=branch><input type=radio name=g><b id=label>x</b></div></section>
        <input type=radio name=g checked id=peer></form><div id=probe></div>");
    let [label, peer, probe] = ["label", "peer", "probe"].map(|id| by_id(&p, id));
    let before = p.host.page.full_restyles;
    p.host.page.dom.set_attr(probe, "class", "active");
    frame(&mut p);
    assert_eq!(p.host.page.full_restyles, before, "an unrelated class edit stays local");
    check_against_full(&mut p, probe, true);
    for (name, red) in [("h", true), ("g", false)] {
        p.host.page.dom.set_attr(peer, "name", name);
        frame(&mut p);
        check_against_full(&mut p, label, red);
    }
    crate::dom_replace::detach(&mut p.host, peer);
    frame(&mut p);
    check_against_full(&mut p, label, true);
}

#[test]
fn default_submit_button_tracks_a_peer_in_another_branch() {
    let mut p = rendered("<!doctype html><style>button:is(:default){background:red}</style>
        <form id=f><section id=card><button id=submit>Send</button></section></form>");
    let [form, card, submit] = ["f", "card", "submit"].map(|id| by_id(&p, id));
    check_against_full(&mut p, submit, true);
    let dom = &mut p.host.page.dom;
    let peer = dom.create_element(makepad_web_dom::Namespace::Html, "button");
    dom.insert_before(form, peer, Some(card)).unwrap();
    frame(&mut p);
    check_against_full(&mut p, submit, false);
    p.host.page.dom.set_attr(peer, "type", "button");
    frame(&mut p);
    check_against_full(&mut p, submit, true);
}

#[test]
fn unkeyed_has_radio_group_can_depend_on_a_peer_outside_the_branch() {
    let mut p = rendered("<!doctype html><style>
        :has(> .branch input:indeterminate) {background:red}
        </style><form><section id=outer><div class=branch><input type=radio name=g></div></section>
        <aside><input type=radio name=h checked id=peer></aside></form>");
    let [outer, peer] = ["outer", "peer"].map(|id| by_id(&p, id));
    check_against_full(&mut p, outer, true);
    p.host.page.dom.set_attr(peer, "name", "g");
    frame(&mut p);
    check_against_full(&mut p, outer, false);
    crate::dom_replace::detach(&mut p.host, peer);
    frame(&mut p);
    check_against_full(&mut p, outer, true);
}

#[test]
fn shadow_hints_survive_separate_dom_reconciliations_before_restyle() {
    let mut p = rendered("<!doctype html><main id=parent><div id=host>
        <template shadowrootmode=open><hr width=20></template></div></main>");
    let [parent, host] = ["parent", "host"].map(|id| by_id(&p, id));
    let dom = &p.host.page.dom;
    let root = dom.shadow_root(host).unwrap();
    let rule = dom.descendants(root).find(|&n| dom.is_element(n, makepad_web_dom::Namespace::Html, "hr")).unwrap();
    let width = |p: &PageSession| p.host.styles.elements[&rule].box_style.width.clone();
    assert_eq!(width(&p), makepad_web_css::LengthOrAuto::px(20.));
    crate::dom_replace::detach(&mut p.host, host);
    p.host.reconcile_dom();
    assert!(p.host.shadow.shadow_engines.inputs(&root).is_some(), "the previous engine is still cached");
    p.host.page.dom.set_attr(rule, "width", "70");
    p.host.reconcile_dom();
    p.host.page.dom.append_child(parent, host).unwrap();
    frame(&mut p);
    assert_eq!(width(&p), makepad_web_css::LengthOrAuto::px(70.));
}
