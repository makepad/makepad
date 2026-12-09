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
        assert_ne!(patched[&rhs].box_style.background_color, red);
        for sibling in [b, d] {
            assert_eq!(patched[&sibling].box_style.background_color == red, node == c);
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
    assert_eq!(patched[&target].box_style.background_color == makepad_web_types::Color::rgb(255, 0, 0), expect_red);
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
    p.host.flush_layout(&mut FixedTextMeasurer);
    assert!(p.host.has_rendered_once && !p.host.paint_tree.nodes.is_empty(), "laid out");
    p
}

/// `node`'s inherited style, which only a restyle reaching `node` replaces.
fn witness(p: &PageSession, node: NodeId) -> std::sync::Arc<makepad_web_css::InheritedStyle> {
    p.host.styles.elements[&node].inherited.clone()
}

fn restyled(p: &PageSession, node: NodeId, before: &std::sync::Arc<makepad_web_css::InheritedStyle>) -> bool {
    !std::sync::Arc::ptr_eq(&p.host.styles.elements[&node].inherited, before)
}

/// Runs a frame with a fresh restyle count; returns the elements the incremental paths restyled.
fn frame(p: &mut PageSession) -> u32 {
    p.host.sub.devtools.frame_accum.style_dirty_count = 0;
    p.host.flush_layout(&mut FixedTextMeasurer);
    p.host.sub.devtools.frame_accum.style_dirty_count
}

fn items(n: usize, attrs: &str) -> String {
    (0..n).map(|i| format!("<i id=e{i} {attrs}>{i}</i>")).collect()
}

#[test]
fn attr_mutation_of_400_nodes_past_256_cliff_uses_snapshots_without_full_restyle() {
    let mut p = rendered(&format!("<style>.hovered{{background-color:rgb(255,0,0)}} .x + .x{{margin-left:1px}} #w{{color:rgb(1,2,3)}}</style>\
        <p id=w>w</p><div>{}</div>", items(400, "class=x data-ved=a")));
    let els: Vec<NodeId> = (0..400).map(|i| by_id(&p, &format!("e{i}"))).collect();
    let w = by_id(&p, "w");
    let before = witness(&p, w);
    // 400 writes of an attribute no selector names: past the DOM's 256-element list the
    // snapshots name every element, and the diff drops all of them.
    for (i, &e) in els.iter().enumerate() {
        p.host.page.dom.set_attr(e, "data-ved", &format!("b{i}"));
    }
    let dom = &p.host.page.dom;
    assert_eq!(dom.element_snapshot_count(), 400, "one snapshot per element, no cap");
    assert!(dom.dirty_attr_overflow_by_count(), "the list overflowed by its bound alone");
    assert_eq!(frame(&mut p), 0, "no element restyled");
    assert!(!restyled(&p, w, &before), "no full-document restyle");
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
    assert!(!restyled(&p, w, &before), "still no full-document restyle");
    check_against_full(&mut p, els[0], true);

    // Past half the document with a change a selector reads: one clean full restyle.
    let before = witness(&p, w);
    for &e in &els {
        p.host.page.dom.set_attr(e, "class", "x hovered");
    }
    frame(&mut p);
    assert!(restyled(&p, w, &before), "`.hovered` on 390 more of 406 elements: full restyle");
    assert_eq!(p.host.page.dom.element_snapshot_count(), 0);
    check_against_full(&mut p, els[1], true);

    // The ratio itself: below the bound of one incremental restyle, past half the elements.
    let mut p = rendered(&format!("<style>.on{{background-color:rgb(255,0,0)}} #w{{color:rgb(1,2,3)}}</style><p id=w>w</p>{}", items(60, "")));
    let (w, e0) = (by_id(&p, "w"), by_id(&p, "e0"));
    assert_eq!((SNAPSHOT_FULL_RESTYLE_RATIO_NUM, SNAPSHOT_FULL_RESTYLE_RATIO_DEN), (1, 2));
    assert!(past_full_restyle_ratio(&p.host.page.dom, 40) && !past_full_restyle_ratio(&p.host.page.dom, 32),
        "65 elements: 40 changed is past half, 32 is not");
    let before = witness(&p, w);
    for i in 0..40 {
        let e = by_id(&p, &format!("e{i}"));
        p.host.page.dom.set_attr(e, "class", "on");
    }
    frame(&mut p);
    assert!(restyled(&p, w, &before), "40 of 65 elements: full restyle, though 40 fit one incremental pass");
    check_against_full(&mut p, e0, true);
}

#[test]
fn snapshot_diff_only_invalidates_actually_changed_class_and_ignores_unused_data_attr() {
    // Witnesses carry an inherited property of their own, so any restyle replaces it.
    let mut p = rendered("<style>.c3 + .sib{background-color:rgb(255,0,0)} .hovered{color:rgb(0,0,255)}
        [DATA-Used]{color:rgb(0,128,0)} .anchor:has(.deep){outline:1px solid} #sib, #anchor, #w{color:rgb(1,2,3)}</style>
        <div><div id=t class='c0 c1 c2 c3 c4 c5 c6 c7 c8 c9 c10 c11'></div><div id=sib class=sib></div></div>
        <div id=anchor class=anchor><i id=d></i></div><p id=w>w</p>");
    let [anchor, t, sib, d, w] = ["anchor", "t", "sib", "d", "w"].map(|id| by_id(&p, id));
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
    assert_eq!(diff(&|d| d.set_attr(t, "class", &c3_gone)), (Some(Reach { siblings: true, has: false }), false));
    // `.deep` reaches the `:has()` anchor above.
    assert_eq!(diff(&|d| d.set_attr(t, "class", &format!("{c3_gone} deep"))), (Some(Reach { siblings: false, has: true }), false));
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
    assert_eq!(inv.expand_reach(dom, doc, &[(t, Reach { siblings: true, has: false })]), Some(vec![t, sib]));
    assert_eq!(inv.expand_reach(dom, doc, &[(t, Reach { siblings: false, has: true })]), Some(vec![t]));
    assert_eq!(inv.expand_reach(dom, doc, &[(d, own)]), Some(vec![d]), "d's own change skips the `:has()` walk");
    assert_eq!(inv.expand_reach(dom, doc, &[(d, Reach { siblings: false, has: true })]), Some(vec![anchor]));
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
    assert!(ua.attrs.contains("hidden") && !ua.attrs.iter().any(|a| is_style_inert_attr(a)), "UA attributes: {:?}", ua.attrs);

    // Through a frame: `.hovered` on the element with 12 classes, and an unused `data-ved`,
    // restyle that element alone; its `.c3 + .sib` sibling and the rest stay.
    // Without the inline `color` set above, which would win over `.hovered`.
    p.host.page.dom.set_attr(t, "class", &with(""));
    p.host.page.dom.remove_attr(t, "style");
    p.host.flush_layout(&mut FixedTextMeasurer);
    let [before_sib, before_anchor, before_w] = [sib, anchor, w].map(|n| witness(&p, n));
    p.host.page.dom.set_attr(t, "class", &with(" hovered"));
    p.host.page.dom.set_attr(t, "data-ved", "2");
    assert_eq!(frame(&mut p), 1, "t alone");
    assert!(!restyled(&p, sib, &before_sib) && !restyled(&p, anchor, &before_anchor) && !restyled(&p, w, &before_w));
    check_against_full(&mut p, sib, true);
}

#[test]
fn snapshot_lifecycle_cleans_up_after_restyle_without_leaking() {
    let mut p = rendered(&format!("<style>.a{{background-color:rgb(255,0,0)}} .b{{background-color:rgb(0,0,255)}} #w{{color:rgb(1,2,3)}}</style>\
        <p id=w>w</p><table id=t><tr><td>c</td></tr></table><div>{}</div>", items(300, "class=a")));
    let (w, t, e0) = (by_id(&p, "w"), by_id(&p, "t"), by_id(&p, "e0"));
    let els: Vec<NodeId> = (0..300).map(|i| by_id(&p, &format!("e{i}"))).collect();
    let count = |p: &PageSession| p.host.page.dom.element_snapshot_count();
    // Frame 1, incremental: the restyle takes the snapshot.
    p.host.page.dom.set_attr(e0, "class", "b");
    assert_eq!((frame(&mut p), count(&p)), (1, 0));
    check_against_full(&mut p, e0, false);
    // Frame 2, a full restyle chosen at reconciliation (a table hint): the snapshots go with it.
    let before = witness(&p, w);
    p.host.page.dom.set_attr(e0, "class", "a");
    p.host.page.dom.set_attr(t, "border", "1");
    frame(&mut p);
    assert!(restyled(&p, w, &before), "a full restyle");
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
fn snapshot_diff_handles_attr_fn_svg_container_style_and_cover_loss() {
    // 1. Named stylesheet `attr(title)` only tracks `title`: 400 `data-ved` edits still skip restyle.
    let mut p = rendered(&format!(
        "<style>p::before{{content:attr(title)}} #w{{color:rgb(1,2,3)}}</style><p id=w title=hi>w</p><div>{}</div>",
        items(400, "data-ved=a")
    ));
    let w = by_id(&p, "w");
    let before = witness(&p, w);
    for i in 0..400 {
        p.host.page.dom.set_attr(by_id(&p, &format!("e{i}")), "data-ved", "b");
    }
    assert_eq!(frame(&mut p), 0);
    assert!(!restyled(&p, w, &before));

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
