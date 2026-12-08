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
    let p = page("<style>.x:has(.y){color:red}</style><div id=x class=x></div>");
    let inv = AttrInvalidator::build(&p.host.page.sheets, &p.host.shadow);
    assert!(inv.expand_roots(&p.host.page.dom, p.host.page.doc, &[by_id(&p, "x")]).is_none(), ":has() needs a full restyle");
}
