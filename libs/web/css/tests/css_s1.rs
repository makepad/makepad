#![forbid(unsafe_code)]
use makepad_web_css::tokenizer::serialize;
use makepad_web_css::{
    parse_color_str, parse_inline_style, parse_selector_str, parse_stylesheet, BackgroundImage, BoxSizing,
    ComputedStyle, Content, Display, LengthOrAuto, LengthPercentage, LineHeight, Overflow, PseudoElement,
    PseudoState, SelectorElement, ShadowStyleCtx, Specificity, StyleEngine, ViewportCtx, NAMED_COLORS,
};
use makepad_web_types::{BorderStyle, Color, EdgeSizes};

#[derive(Default)]
struct NodeData {
    tag: String,
    attrs: Vec<(String, String)>,
    parent: Option<usize>,
    children: Vec<usize>,
    state: PseudoState,
    /// Hosts a shadow tree.
    host: bool,
}

/// A tiny element tree standing in for the DOM.
#[derive(Default)]
struct Doc {
    nodes: Vec<NodeData>,
}

impl Doc {
    fn add(&mut self, parent: Option<usize>, tag: &str, attrs: &[(&str, &str)]) -> usize {
        let i = self.nodes.len();
        self.nodes.push(NodeData {
            tag: tag.to_string(),
            attrs: attrs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            parent,
            ..NodeData::default()
        });
        if let Some(p) = parent {
            self.nodes[p].children.push(i);
        }
        i
    }

    fn el(&self, i: usize) -> TestNode<'_> {
        TestNode { doc: self, i }
    }
}

#[derive(Clone, Copy)]
struct TestNode<'a> {
    doc: &'a Doc,
    i: usize,
}

impl<'a> TestNode<'a> {
    fn sibling(self, delta: isize) -> Option<Self> {
        let parent = self.doc.nodes[self.i].parent?;
        let siblings = &self.doc.nodes[parent].children;
        let at = siblings.iter().position(|&c| c == self.i)? as isize + delta;
        let i = *siblings.get(usize::try_from(at).ok()?)?;
        Some(TestNode { doc: self.doc, i })
    }
}

impl<'a> SelectorElement for TestNode<'a> {
    fn local_name(&self) -> &str {
        &self.doc.nodes[self.i].tag
    }
    fn id(&self) -> Option<&str> {
        self.attr("id")
    }
    fn has_class(self, class: &str) -> bool {
        self.attr("class").is_some_and(|c| c.split_ascii_whitespace().any(|x| x == class))
    }
    fn attr(&self, name: &str) -> Option<&str> {
        self.doc.nodes[self.i].attrs.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
    fn parent_element(self) -> Option<Self> {
        self.doc.nodes[self.i].parent.map(|i| TestNode { doc: self.doc, i })
    }
    fn prev_element_sibling(self) -> Option<Self> {
        self.sibling(-1)
    }
    fn next_element_sibling(self) -> Option<Self> {
        self.sibling(1)
    }
    fn first_element_child(self) -> Option<Self> {
        self.doc.nodes[self.i].children.first().map(|&i| TestNode { doc: self.doc, i })
    }
    fn is_empty(self) -> bool {
        self.doc.nodes[self.i].children.is_empty()
    }
    fn is_root(self) -> bool {
        self.doc.nodes[self.i].parent.is_none()
    }
    fn pseudo_state(self) -> PseudoState {
        self.doc.nodes[self.i].state
    }
    fn matches_shadow_host(&self) -> bool {
        self.doc.nodes[self.i].host
    }
}

/// Computes the style of node `i`, computing its ancestors first. `inline`
/// is the node's own `style` attribute.
fn style_of(engine: &StyleEngine, doc: &Doc, i: usize, inline: &str, vp: ViewportCtx) -> ComputedStyle {
    let parent = doc.nodes[i].parent.map(|p| style_of(engine, doc, p, "", vp));
    engine.compute_style(doc.el(i), parent.as_ref(), &parse_inline_style(inline), vp)
}

fn engine(css: &str) -> StyleEngine {
    let mut e = StyleEngine::new();
    e.add_author_stylesheet(parse_stylesheet(css));
    e
}

fn px(v: f32) -> LengthOrAuto {
    LengthOrAuto::px(v)
}

const RED: Color = Color::rgb(255, 0, 0);
const BLUE: Color = Color::rgb(0, 0, 255);
const LIME: Color = Color::rgb(0, 255, 0);
const GREEN: Color = Color::rgb(0, 128, 0);

#[test]
fn ua_controls_have_field_backgrounds_and_a_focus_ring() {
    let mut doc = Doc::default();
    let root = doc.add(None, "div", &[]);
    let field = doc.add(Some(root), "input", &[("type", "text")]);
    let quiet = doc.add(Some(root), "input", &[("class", "quiet")]);
    let button = doc.add(Some(root), "button", &[]);
    let check = doc.add(Some(root), "input", &[("type", "CHECKBOX")]);
    let tab = doc.add(Some(root), "div", &[("tabindex", "0")]);
    let e = engine(".quiet { outline: none } input { border-color: red }");
    let bs = |doc: &Doc, i| style_of(&e, doc, i, "", ViewportCtx::default()).box_style;
    let face = Color::rgb(0xef, 0xef, 0xef);
    assert_eq!([bs(&doc, field).paint.background_color, bs(&doc, button).paint.background_color, bs(&doc, check).paint.background_color],
        [Color::WHITE, face, Color::TRANSPARENT], "field, buttonface, and none behind a checkbox");
    assert!(!bs(&doc, button).paint.author_face, "the user agent's own background leaves the native face on");
    let b = bs(&doc, field);
    assert_eq!((b.paint.outline_width, b.paint.outline_auto), (0.0, false), "no ring without focus");
    for i in [root, field, quiet, button, tab] {
        doc.nodes[i].state.focus = true;
    }
    assert_eq!(bs(&doc, button).paint.outline_width, 0.0, "focus alone, as from a click, draws no ring");
    assert_eq!(bs(&doc, tab).paint.outline_width, 0.0);
    for i in [root, field, quiet, button, tab] {
        doc.nodes[i].state.focus_visible = true;
    }
    let b = bs(&doc, field);
    assert!(b.paint.author_face, "an author border takes the native face, and its focus edge, off the field");
    assert_eq!((b.paint.outline_width, b.paint.outline_style, b.paint.outline_auto, b.paint.outline_color), (2.0, BorderStyle::Solid, true, Color::rgb(0x1a, 0x73, 0xe8)),
        "so the user agent's ring shows its focus");
    assert!(bs(&doc, button).paint.outline_auto, "a button takes the same rule");
    let b = bs(&doc, quiet);
    assert_eq!((b.paint.outline_width, b.paint.outline_auto), (0.0, false), "an author's `outline: none` wins over it");
    assert!(bs(&doc, tab).paint.outline_auto);
    assert_eq!(bs(&doc, root).paint.outline_width, 0.0, "a plain container has no focus ring");
}

#[test]
fn table_group_rules_collapse_and_yield_to_author_borders() {
    let mut doc = Doc::default();
    let table = doc.add(None, "table", &[("rules", "GROUPS")]);
    let group = doc.add(Some(table), "tbody", &[]);
    let framed = doc.add(None, "table", &[("border", ""), ("rules", "all")]);
    let body = doc.add(Some(framed), "tbody", &[]);
    let row = doc.add(Some(body), "tr", &[]);
    let cell = doc.add(Some(row), "td", &[]);
    let e = engine("tbody { border-bottom-width:5px }");
    let style = |i| style_of(&e, &doc, i, "", ViewportCtx::default());
    let read = |i, key| makepad_web_css::serialize_computed_property(&style(i), None, None, Default::default(), key);
    assert_eq!(read(table, "border-collapse"), "collapse");
    assert_eq!(read(table, "border-top-style"), "hidden");
    assert_eq!(read(group, "border-top-width"), "1px");
    assert_eq!(read(group, "border-bottom-width"), "5px");
    assert_eq!(read(group, "border-right-style"), "none");
    assert_eq!(read(framed, "border-left-style"), "outset");
    assert_eq!(read(framed, "border-left-width"), "1px");
    assert_eq!(read(cell, "border-left-style"), "solid");
    assert_eq!(read(cell, "border-left-color"), "rgb(128, 128, 128)");
}

#[test]
fn specificity_and_important_cascade() {
    let mut doc = Doc::default();
    let html = doc.add(None, "html", &[]);
    let body = doc.add(Some(html), "body", &[]);
    let p = doc.add(Some(body), "p", &[("id", "y"), ("class", "x")]);
    let span = doc.add(Some(p), "span", &[]);
    let vp = ViewportCtx::default();
    let color = |css: &str, inline: &str| style_of(&engine(css), &doc, p, inline, vp).inherited.color;

    assert_eq!(color("p{color:red} .x{color:green} #y{color:blue}", ""), BLUE, "id beats class beats type");
    assert_eq!(color("#y{color:blue} .x{color:green} p{color:red}", ""), BLUE, "specificity beats source order");
    assert_eq!(color(".x{color:green} .x{color:red}", ""), RED, "later rule wins at equal specificity");
    assert_eq!(color("p.x{color:green} .x{color:red}", ""), GREEN, "(0,1,1) beats a later (0,1,0)");
    assert_eq!(color("p{color:red !important} #y{color:blue}", ""), RED, "important beats specificity");
    assert_eq!(color("#y{color:blue}", "color: lime"), LIME, "inline beats any selector");
    assert_eq!(color("#y{color:blue !important}", "color: lime"), BLUE, "author important beats inline");
    assert_eq!(color("#y{color:blue !important}", "color: lime !important"), LIME, "inline important wins");
    assert_eq!(color("p{color:red; color:bogus}", ""), RED, "an invalid value does not override");

    // The UA sheet is the lowest origin.
    let ua = style_of(&StyleEngine::new(), &doc, p, "", vp);
    assert_eq!(ua.box_style.display, Display::Block, "UA: p is a block");
    assert_eq!(ua.box_style.margin.top, px(16.0), "UA: p has a 1em margin");
    let author = style_of(&engine("p{display:inline; margin:0}"), &doc, p, "", vp);
    assert_eq!(author.box_style.display, Display::Inline, "author beats UA");
    assert_eq!(author.box_style.margin.top, px(0.0), "author margin beats UA margin");

    // Inheritance, `inherit` and `initial`.
    let e = engine("#y{color:blue; border:1px solid; background-color:red} span{background-color:inherit}");
    let ps = style_of(&e, &doc, p, "", vp);
    let ss = style_of(&e, &doc, span, "", vp);
    assert_eq!(ps.box_style.paint.border_color[0], BLUE, "border colour defaults to currentcolor");
    assert_eq!(ss.inherited.color, BLUE, "color inherits");
    assert_eq!(ss.box_style.border_width, EdgeSizes::ZERO, "border does not inherit");
    assert_eq!(ss.box_style.paint.background_color, RED, "inherit copies the parent's value");
    let shared = e.compute_style(doc.el(span), Some(&ps), &[], vp);
    assert!(std::sync::Arc::ptr_eq(&ps.inherited, &shared.inherited), "unchanged inherited style is shared");
    let init = style_of(&engine("#y{color:blue} span{color:initial}"), &doc, span, "", vp);
    assert_eq!(init.inherited.color, Color::BLACK, "initial resets an inherited property");
}

#[test]
fn basic_control_parts_follow_the_live_state_and_author_cascade() {
    use makepad_web_css::ua::ControlParts;
    let mut doc = Doc::default();
    let html = doc.add(None, "html", &[]);
    let meter = doc.add(Some(html), "meter", &[("value", "1"), ("low", "2"), ("high", "6"), ("max", "8"), ("optimum", "8")]);
    let progress = doc.add(Some(html), "progress", &[]);
    let checkbox = doc.add(Some(html), "input", &[("type", "checkbox")]);
    let engine = engine("meter:optimum::slider-fill { background-color: blue }
        meter.custom::slider-fill { width: 100% }
        input:checked::checkmark { content: 'on' }");
    let parts = |doc: &Doc, i| {
        let b = style_of(&engine, doc, i, "appearance:base", Default::default()).box_style;
        b.ext.unwrap().control_parts.unwrap()
    };
    let slider = |doc: &Doc, i| {
        let generated = parts(doc, i);
        let ControlParts::Slider { fill, .. } = generated.as_ref() else { panic!("missing slider") };
        (fill.box_style.width.resolve(80.).unwrap(), fill.box_style.paint.background_color)
    };
    assert_eq!(slider(&doc, progress).0, 0.);
    assert_eq!(slider(&doc, meter), (10., Color::rgb(255, 0, 0)));
    doc.nodes[meter].attrs[0].1 = "2".into();
    assert_eq!(slider(&doc, meter), (20., Color::rgb(255, 165, 0)));
    doc.nodes[meter].attrs[0].1 = "6".into();
    assert_eq!(slider(&doc, meter), (60., Color::rgb(0, 0, 255)));
    doc.nodes[meter].attrs.push(("class".into(), "custom".into()));
    let generated = parts(&doc, meter);
    let ControlParts::Slider { fill, .. } = generated.as_ref() else { panic!("missing slider") };
    assert_eq!(fill.box_style.width.resolve(80.), Some(80.));
    assert_eq!(fill.box_style.fx.transform, [
        makepad_web_css::TransformOp::Translate(LengthPercentage::Percent(-25.), LengthPercentage::ZERO),
    ]);
    doc.nodes[checkbox].state.checked = true;
    let generated = parts(&doc, checkbox);
    let ControlParts::Checkmark(mark) = generated.as_ref() else { panic!("missing checkmark") };
    assert_eq!(mark.box_style.misc.content, Content::Text("on".into()));
}

#[test]
fn navigation_locations_compare_live_links_independently_of_history() {
    use makepad_web_css::navigation::Location;
    let mut doc = Doc::default();
    let html = doc.add(None, "html", &[]);
    let link = doc.add(Some(html), "a", &[("href", "/team/docs/a")]);
    let mut engine = engine(r#":is(:link-to(--Docs)) { width: 41px }
        :link-to(url("/team/docs/a")) { height: 13px }"#);
    engine.add_author_stylesheet(parse_stylesheet(r#"@location --Docs { pathname: "/*/docs/:name"; }"#));
    engine.set_link_matcher(|href, location| match location {
        Location::Pattern(path) => path.matches_path("/index", href),
        Location::Url(spec) => href == spec.url,
        Location::Named(_) => unreachable!(),
    });
    let sizes = |doc: &Doc| {
        let b = style_of(&engine, doc, link, "", Default::default()).box_style;
        (b.width, b.height)
    };
    assert_eq!(sizes(&doc), (LengthOrAuto::Auto, LengthOrAuto::Auto));
    doc.nodes[link].state.link = true;
    assert_eq!(sizes(&doc), (px(41.), px(13.)));
    doc.nodes[link].state = PseudoState { visited: true, ..Default::default() };
    doc.nodes[link].attrs[0].1 = "/team/draft/docs/b".into();
    assert_eq!(sizes(&doc), (px(41.), LengthOrAuto::Auto));
    for href in ["/team/docs/", "/team/docs/b/c"] {
        doc.nodes[link].attrs[0].1 = href.into();
        assert_eq!(sizes(&doc), (LengthOrAuto::Auto, LengthOrAuto::Auto));
    }
}

#[test]
fn combinators_and_nth_child_not_is_where() {
    let mut doc = Doc::default();
    let html = doc.add(None, "html", &[]);
    let body = doc.add(Some(html), "body", &[]);
    let div = doc.add(Some(body), "div", &[("id", "main")]);
    let ul = doc.add(Some(div), "ul", &[("class", "list")]);
    let li1 = doc.add(Some(ul), "li", &[("class", "a")]);
    let li2 = doc.add(Some(ul), "li", &[("class", "b")]);
    let li3 = doc.add(Some(ul), "li", &[("class", "c a")]);
    let li4 = doc.add(Some(ul), "li", &[]);
    let li5 = doc.add(Some(ul), "li", &[("class", "e")]);
    let p = doc.add(Some(div), "p", &[]);
    let a = doc.add(
        Some(p),
        "a",
        &[("href", "https://x.org/a.png"), ("data-k", "one two"), ("lang", "en-US")],
    );
    doc.nodes[li2].state.hover = true;
    doc.nodes[li4].state.focus = true;
    doc.nodes[a].state.link = true;

    let m = |sel: &str, i: usize| StyleEngine::matches_selector_list(sel, doc.el(i)).unwrap();
    let all = [li1, li2, li3, li4, li5];
    // The items of `all` a selector matches, as 1-based positions.
    let which = |sel: &str| -> Vec<usize> {
        all.iter().enumerate().filter(|(_, &i)| m(sel, i)).map(|(n, _)| n + 1).collect()
    };

    // Combinators.
    assert!(m("ul > li", li1) && m("div li", li1) && m("html li", li1), "child and descendant");
    assert!(!m("body > li", li1) && !m("div > li", li1), "child needs the direct parent");
    assert_eq!(which("li + li"), [2, 3, 4, 5], "next sibling");
    assert_eq!(which("li.b ~ li"), [3, 4, 5], "subsequent sibling");
    assert_eq!(which("li.c ~ li.b"), [] as [usize; 0], "sibling combinators look backwards only");
    assert_eq!(which("#main > ul.list > li.a + li ~ li.e"), [5], "a chain of all four");

    // Structural pseudo-classes.
    assert_eq!(which(":first-child"), [1]);
    assert_eq!(which(":last-child"), [5]);
    assert_eq!(which("li:nth-child(2n+1)"), [1, 3, 5]);
    assert_eq!(which("li:nth-child(odd)"), [1, 3, 5]);
    assert_eq!(which("li:nth-child(even)"), [2, 4]);
    assert_eq!(which("li:nth-child(-n+2)"), [1, 2]);
    assert_eq!(which("li:nth-child(3)"), [3]);
    assert_eq!(which("li:nth-child(n+4)"), [4, 5]);
    assert_eq!(which("li:nth-last-child(2)"), [4]);
    assert_eq!(which("li:nth-child(2 of .a)"), [3]);
    assert_eq!(which("li:nth-of-type(3n)"), [3]);
    assert!(m("p:first-of-type", p) && m("p:only-of-type", p) && m("p:last-child", p));
    assert!(!m("p:first-child", p) && m("ul:first-child", ul));
    assert!(m(":root", html) && !m(":root", body));
    assert!(m("li:empty", li1) && !m("ul:empty", ul));

    // :not, :is, :where.
    assert_eq!(which("li:not(.a)"), [2, 4, 5]);
    assert_eq!(which("li:not(.a, .b)"), [4, 5]);
    assert_eq!(which(":is(.a, .b)"), [1, 2, 3]);
    assert_eq!(which(":where(ul, ol) > li:is(.e, .c)"), [3, 5]);
    assert_eq!(which("ul:is(.list) li:not(:first-child):not(:last-child)"), [2, 3, 4]);

    // Attributes.
    for sel in [
        "[href]",
        "a[href^='https']",
        "[href$=\".png\"]",
        "[href*='x.org']",
        "[data-k~='two']",
        "[lang|='en']",
        "[lang='EN-us' i]",
        // HTML §4.16.2: `lang` is one of the attributes whose values select ASCII case-insensitively.
        "[lang='EN-us']",
    ] {
        assert!(m(sel, a), "{sel} must match");
    }
    for sel in ["[data-k~='TWO']", "[lang='EN-us' s]", "a[href='nope']", "[data-k~='tw']", "[title]", "[lang|='e']"] {
        assert!(!m(sel, a), "{sel} must not match");
    }

    // Dynamic state.
    assert_eq!(which("li:hover"), [2]);
    assert_eq!(which("li:focus"), [4]);
    assert!(m("ul:focus-within", ul) && !m("p:focus-within", p));
    assert!(m("a:link", a) && m(":any-link", a) && !m("a:visited", a) && !m("a:checked", a));

    // Errors.
    assert!(StyleEngine::matches_selector_list("li >", doc.el(li1)).is_err());
    assert!(StyleEngine::matches_selector_list("li:nth-child(foo)", doc.el(li1)).is_err());

    // Specificity: :where adds none, :is and :not add their argument's.
    let vp = ViewportCtx::default();
    let color = |css: &str| style_of(&engine(css), &doc, li1, "", vp).inherited.color;
    assert_eq!(color(":where(.a){color:red} li{color:blue}"), BLUE, ":where has zero specificity");
    assert_eq!(color(":is(.a){color:red} li{color:blue}"), RED, ":is takes its argument's specificity");
    assert_eq!(color("li:not(#nope){color:red} .a{color:blue}"), RED, ":not takes its argument's specificity");
    assert_eq!(color("ul > li:nth-child(1){color:red} li{color:blue}"), RED, "rules are found through their bucket");
}

#[test]
fn shorthand_expansion_margin_border_flex() {
    let mut doc = Doc::default();
    let div = doc.add(None, "div", &[]);
    let vp = ViewportCtx::default();
    let e = StyleEngine::new();
    let s = |inline: &str| style_of(&e, &doc, div, inline, vp).box_style;
    let lp = LengthPercentage::Px;

    let b = s("margin: 1px 2px 3px; padding: 5px 10px");
    assert_eq!((b.margin.top, b.margin.right, b.margin.bottom, b.margin.left), (px(1.0), px(2.0), px(3.0), px(2.0)));
    assert_eq!((b.padding.top, b.padding.right, b.padding.bottom, b.padding.left), (lp(5.0), lp(10.0), lp(5.0), lp(10.0)));
    let b = s("margin: 0 auto");
    assert_eq!((b.margin.top, b.margin.left, b.margin.right), (px(0.0), LengthOrAuto::Auto, LengthOrAuto::Auto));
    let b = s("margin: 4px; margin-left: 9px; inset: 1px 2px");
    assert_eq!((b.margin.top, b.margin.left), (px(4.0), px(9.0)), "a longhand after its shorthand");
    assert_eq!((b.pos.inset.top.clone(), b.pos.inset.right.clone(), b.pos.inset.bottom.clone(), b.pos.inset.left.clone()), (px(1.0), px(2.0), px(1.0), px(2.0)));

    let b = s("border: 2px solid red");
    assert_eq!(b.border_width, EdgeSizes::all(2.0));
    assert_eq!(b.paint.border_style, [BorderStyle::Solid; 4]);
    assert_eq!(b.paint.border_color, [RED; 4]);
    let b = s("border: 2px solid red; border-left: 4px dashed #00f");
    assert_eq!((b.border_width.top, b.border_width.left), (2.0, 4.0));
    assert_eq!((b.paint.border_style[0], b.paint.border_style[3]), (BorderStyle::Solid, BorderStyle::Dashed));
    assert_eq!((b.paint.border_color[0], b.paint.border_color[3]), (RED, BLUE));
    assert_eq!(s("border: 3px none").border_width, EdgeSizes::ZERO, "no style, no width");
    assert_eq!(s("border: solid").border_width, EdgeSizes::all(3.0), "medium is 3px");
    let b = s("border-style: solid; border-width: 1px 2px 3px 4px; border-color: red blue");
    assert_eq!(b.border_width, EdgeSizes { top: 1.0, right: 2.0, bottom: 3.0, left: 4.0 });
    assert_eq!(b.paint.border_color, [RED, BLUE, RED, BLUE]);
    assert_eq!(s("border-radius: 4px 8px").paint.border_radius, [lp(4.0), lp(8.0), lp(4.0), lp(8.0)]);
    assert_eq!(s("border-radius: 50% / 10px").paint.border_radius[2], LengthPercentage::Percent(50.0));

    let flex = |inline: &str| {
        let b = s(inline);
        (b.limits.flex_grow, b.limits.flex_shrink, b.limits.flex_basis.clone())
    };
    let zero_pct = LengthOrAuto::Length(LengthPercentage::Percent(0.0));
    assert_eq!(flex("flex: 1"), (1.0, 1.0, zero_pct.clone()), "an omitted basis is 0%");
    assert_eq!(flex("flex: none"), (0.0, 0.0, LengthOrAuto::Auto));
    assert_eq!(flex("flex: auto"), (1.0, 1.0, LengthOrAuto::Auto));
    assert_eq!(flex("flex: 2 3 10px"), (2.0, 3.0, px(10.0)));
    assert_eq!(flex("flex: 0 0 25%"), (0.0, 0.0, LengthOrAuto::Length(LengthPercentage::Percent(25.0))));
    assert_eq!(flex("flex: 30px"), (1.0, 1.0, px(30.0)));
    assert_eq!(flex("-webkit-flex: 4"), (4.0, 1.0, zero_pct), "a vendor prefix maps to the property");
    assert_eq!(flex(""), (0.0, 1.0, LengthOrAuto::Auto), "initial flex values");
    let b = s("gap: 4px 8px");
    assert_eq!((b.limits.row_gap.clone(), b.limits.column_gap.clone()), (lp(4.0), lp(8.0)));
    let b = s("gap: 6px; flex-flow: column wrap");
    assert_eq!((b.limits.row_gap.clone(), b.limits.column_gap.clone()), (lp(6.0), lp(6.0)));
    assert!(!b.flex_direction.is_row() && b.flex_wrap == makepad_web_css::FlexWrap::Wrap);

    let b = s("background: #fff url(x.png) no-repeat center");
    assert_eq!(b.paint.background_color, Color::WHITE);
    assert_eq!(b.paint.background_images, [BackgroundImage::Url("x.png".into())]);
    let b = s("background-color: red; background: none");
    assert_eq!(b.paint.background_color, Color::TRANSPARENT, "the shorthand resets what it omits");
    match &s("background: linear-gradient(to right, red, blue 50%, lime)").paint.background_images[..] {
        [BackgroundImage::Gradient(g)] => {
            assert!(matches!(g.shape, makepad_web_css::GradientShape::Linear { angle_deg } if (angle_deg - 90.0).abs() < 1e-3));
            let fill = g.resolve(makepad_web_types::Size::new(100.0, 10.0));
            let got: Vec<(f32, Color)> = fill.stops.iter().map(|s| (s.offset, s.color)).collect();
            assert_eq!(got, [(0.0, RED), (0.5, BLUE), (1.0, LIME)]);
        }
        other => panic!("expected a gradient, got {other:?}"),
    }

    let f = style_of(&e, &doc, div, "font: italic bold 20px/1.5 \"Helvetica Neue\", Arial, sans-serif", vp);
    assert!(f.inherited.font_italic && f.inherited.font_weight == 700);
    assert_eq!(f.inherited.font_size, 20.0);
    assert_eq!(f.inherited.line_height, LineHeight::Number(1.5));
    assert_eq!(f.inherited.font().family_names().collect::<Vec<_>>(), ["Helvetica Neue", "Arial", "sans-serif"]);

    let b = s("overflow: hidden");
    assert_eq!((b.overflow_x, b.overflow_y), (Overflow::Hidden, Overflow::Hidden));
    let b = s("overflow-x: hidden");
    assert_eq!(b.overflow_y, Overflow::Auto, "visible beside a clipped axis computes to auto");
    let b = s("text-decoration: underline red; -webkit-box-sizing: border-box");
    assert!(b.paint.text_decoration_line.underline && b.paint.text_decoration_color == Some(RED));
    assert_eq!(b.limits.box_sizing, BoxSizing::BorderBox);
    let b = s("text-decoration: underline wavy red 2px; text-decoration: bogus; text-decoration: ''");
    assert!(
        b.paint.text_decoration_line.underline && b.paint.text_decoration_color == Some(RED),
        "an unrecognized text-decoration is dropped; style and thickness are not unrecognized"
    );
    for unsupported in [
        "radial-gradient(circle 10px 20px, red, blue)",
        "conic-gradient(from 10px, red, blue)",
        "-webkit-gradient(linear, left top, left bottom, from(red), to(blue))",
        "url(x.png) wobble",
    ] {
        let b = s(&format!("background: red; background: {unsupported}"));
        assert_eq!(b.paint.background_color, RED, "{unsupported}: the fallback colour stays");
        assert!(b.paint.background_images.is_empty(), "{unsupported}");
    }
    let b = s("background: red; background: url(x.png) repeat-x fixed left 10px top / cover padding-box, blue");
    assert_eq!(b.paint.background_color, Color::rgb(0, 0, 255));
    assert_eq!(b.paint.background_images, [BackgroundImage::Url("x.png".into()), BackgroundImage::None]);
    let b = s("box-shadow: 1px 2px 3px 4px rgba(0,0,0,0.5), inset 0 0 5px red");
    assert_eq!(b.paint.box_shadow.len(), 2);
    assert_eq!((b.paint.box_shadow[0].offset_x, b.paint.box_shadow[0].offset_y, b.paint.box_shadow[0].blur, b.paint.box_shadow[0].spread), (1.0, 2.0, 3.0, 4.0));
    assert_eq!(b.paint.box_shadow[0].color, Color::rgba(0, 0, 0, 128));
    assert!(b.paint.box_shadow[1].inset && b.paint.box_shadow[1].color == RED && b.paint.box_shadow[1].blur == 5.0);
}

#[test]
fn custom_properties_and_calc() {
    let mut doc = Doc::default();
    let html = doc.add(None, "html", &[]);
    let boxed = doc.add(Some(html), "div", &[("class", "box")]);
    let kid = doc.add(Some(boxed), "div", &[("class", "kid")]);
    let vp = ViewportCtx { width: 1000.0, height: 600.0, dpi: 1.0, dark_mode: false };
    let e = engine(
        ":root { --w: 100px; --pad: calc(var(--w) / 4); --a: var(--b); --b: var(--a);
                 --c: var(--nope, 7px); font-size: 20px }
         .box { width: calc(var(--w) * 2 + 10%); padding-left: var(--pad); height: var(--a, 3px);
                margin-left: var(--c); min-width: 2em; max-width: 50vw; margin-top: 1.5rem;
                --w: 50px }
         .kid { width: var(--w); height: min(10px, 2em, 5vh); margin-top: clamp(1px, 100px, 30px);
                margin-left: max(1px, 2px); padding-top: calc(100% - 20px);
                padding-right: var(--undefined); padding-bottom: calc(1px + );
                border-top: var(--bw, 2px) solid red; line-height: calc(1 + 0.5);
                max-width: min(50%, 300px); font-size: 0.5em; min-height: 2em }",
    );
    let b = style_of(&e, &doc, boxed, "", vp);
    let k = style_of(&e, &doc, kid, "", vp);
    let custom = |s: &ComputedStyle, name: &str| s.custom_properties.get(name).map(|t| serialize(t));

    // var(): inheritance, override, fallback and the cycle guard.
    assert_eq!(custom(&b, "--w").as_deref(), Some("50px"), "the element's own declaration wins");
    assert_eq!(custom(&k, "--w").as_deref(), Some("50px"), "custom properties inherit");
    assert_eq!(custom(&b, "--c").as_deref(), Some("7px"), "fallback inside a custom property");
    assert_eq!(custom(&b, "--a"), None, "a cycle leaves no value");
    assert_eq!(custom(&b, "--b"), None, "every property on the cycle is invalid");
    assert_eq!(b.box_style.height, px(3.0), "a cyclic reference takes the fallback");
    assert_eq!(b.box_style.margin.left, px(7.0));
    assert_eq!(b.box_style.padding.left, LengthPercentage::Px(25.0), "--pad was substituted where it was declared");
    assert_eq!(k.box_style.width, px(50.0));
    assert_eq!(k.box_style.padding.right, LengthPercentage::Px(0.0), "an undefined var() drops the declaration");
    assert_eq!(k.box_style.border_width.top, 2.0, "var() inside a shorthand");

    // Each level doubles the value: 31 levels would be 2^31 tokens. A value that grows too
    // long is invalid at computed-value time, and its readers take their fallback.
    let mut doubling = String::from("div { --v0: 1px;");
    for i in 0..31 {
        doubling.push_str(&format!("--v{}: var(--v{i}) var(--v{i});", i + 1));
    }
    doubling.push_str("width: var(--v31, 9px); height: var(--v4, 9px) }");
    let blown = style_of(&engine(&doubling), &doc, boxed, "", vp);
    assert_eq!(custom(&blown, "--v3").as_deref(), Some("1px 1px 1px 1px 1px 1px 1px 1px"), "short values still double");
    assert_eq!(custom(&blown, "--v31"), None, "an exponential value has no computed value");
    assert_eq!(blown.box_style.width, px(9.0), "its reader takes the fallback");
    assert_eq!(blown.box_style.height, LengthOrAuto::Auto, "a present value that does not parse is unset, not the fallback");

    // calc(): mixed px and %, units, min/max/clamp.
    let width = match &b.box_style.width {
        LengthOrAuto::Length(l) => l.clone(),
        _ => panic!("width must be a length"),
    };
    assert!(width.has_percent());
    assert_eq!(width.resolve(500.0), 150.0, "calc(50px * 2 + 10%) of 500");
    assert_eq!(k.box_style.padding.top.resolve(200.0), 180.0, "calc(100% - 20px) of 200");
    assert_eq!(k.box_style.padding.bottom, LengthPercentage::Px(0.0), "a malformed calc() is dropped");
    assert_eq!(b.box_style.limits.min_width, px(40.0), "2em of a 20px font");
    assert_eq!(b.box_style.limits.max_width, px(500.0), "50vw of 1000");
    assert_eq!(b.box_style.margin.top, px(30.0), "1.5rem of a 20px root");
    assert_eq!(k.box_style.height, px(10.0), "min(10px, 2em, 5vh)");
    assert_eq!(k.box_style.margin.top, px(30.0), "clamp(1px, 100px, 30px)");
    assert_eq!(k.box_style.margin.left, px(2.0), "max(1px, 2px)");
    assert_eq!(k.inherited.line_height, LineHeight::Number(1.5), "calc() of plain numbers");
    assert_eq!(k.box_style.limits.max_width.resolve(1000.0), Some(300.0), "min(50%, 300px) of 1000");
    assert_eq!(k.box_style.limits.max_width.resolve(400.0), Some(200.0), "min(50%, 300px) of 400");
    assert_eq!(k.inherited.font_size, 10.0, "font-size em is of the parent's font size");
    assert_eq!(k.box_style.limits.min_height, px(20.0), "other em lengths are of the element's own font size");
}

#[test]
fn color_parsing_hex_rgb_hsl_named() {
    let c = |s: &str| parse_color_str(s);
    assert_eq!(c("#f00"), Some(RED));
    assert_eq!(c("#f008"), Some(Color::rgba(255, 0, 0, 0x88)));
    assert_eq!(c("#ff0000"), Some(RED));
    assert_eq!(c("#FF000080"), Some(Color::rgba(255, 0, 0, 128)));
    assert_eq!(c("rgb(255, 0, 0)"), Some(RED));
    assert_eq!(c("rgb(100% 0% 0% / 40%)"), Some(Color::rgba(255, 0, 0, 102)));
    assert_eq!(c("rgba(0,0,255,0.5)"), Some(Color::rgba(0, 0, 255, 128)));
    assert_eq!(c("rgb(300, -5, 12.6)"), Some(Color::rgb(255, 0, 13)), "channels clamp and round");
    assert_eq!(c("hsl(120, 100%, 50%)"), Some(LIME));
    assert_eq!(c("hsl(240deg 100% 50%)"), Some(BLUE));
    assert_eq!(c("hsl(0.5turn 100% 50%)"), Some(Color::rgb(0, 255, 255)));
    assert_eq!(c("hsla(0, 100%, 50%, 0.25)"), Some(Color::rgba(255, 0, 0, 64)));
    assert_eq!(c("hsl(0, 0%, 50%)"), Some(Color::rgb(128, 128, 128)));
    assert_eq!(c("hsl(-120, 100%, 25%)"), Some(Color::rgb(0, 0, 128)), "a negative hue wraps");
    assert_eq!(c("rebeccapurple"), Some(Color::rgb(102, 51, 153)));
    assert_eq!(c("CornflowerBlue"), Some(Color::rgb(100, 149, 237)));
    assert_eq!(c("RED"), Some(RED));
    assert_eq!(c("transparent"), Some(Color::TRANSPARENT));
    for bad in ["nope", "#ggg", "#12345", "rgb(1,2)", "hsl(1)", "red blue", ""] {
        assert_eq!(c(bad), None, "{bad:?} is not a colour");
    }

    assert_eq!(NAMED_COLORS.len(), 148, "the CSS named colours");
    assert!(NAMED_COLORS.windows(2).all(|w| w[0].0 < w[1].0), "sorted for binary search");
    assert!(NAMED_COLORS.iter().all(|(name, _)| c(name).is_some()), "every name resolves");

    // currentcolor follows the element's own colour.
    let mut doc = Doc::default();
    let div = doc.add(None, "div", &[]);
    let s = style_of(
        &StyleEngine::new(),
        &doc,
        div,
        "border: 1px solid; background-color: currentcolor; color: teal; box-shadow: 0 0 2px",
        ViewportCtx::default(),
    );
    let teal = Color::rgb(0, 128, 128);
    assert_eq!(s.box_style.paint.border_color, [teal; 4]);
    assert_eq!(s.box_style.paint.background_color, teal);
    assert_eq!(s.box_style.paint.box_shadow[0].color, teal);
}

#[test]
fn media_query_viewport_and_dark_mode() {
    let mut doc = Doc::default();
    let div = doc.add(None, "div", &[("class", "a")]);
    let e = engine(
        ".a { color: black }
         @media (min-width: 600px) { .a { color: red } }
         @media (max-width: 599px) { .a { color: blue } }
         @media (prefers-color-scheme: dark) { .a { background-color: black } }
         @media screen and (min-width: 400px) and (max-width: 800px) { .a { width: 1px } }
         @media print { .a { height: 1px } }
         @media not all and (min-width: 600px) { .a { min-height: 3px } }
         @media (width >= 700px) { .a { max-width: 9px } }
         @media (min-width: 600px) { @media (orientation: landscape) { .a { min-width: 4px } } }
         @media (bogus-feature: 1) { .a { z-index: 5 } }
         @media not (bogus-feature: 1) { .a { z-index: 6 } }
         @media (min-width: 600px), print { .a { opacity: 0.5 } }
         @media (min-width: 40em) and (min-resolution: 2dppx) { .a { order: 2 } }
         @supports (display: flex) { .a { flex-grow: 3 } }
         @supports (bogus: 1) { .a { flex-shrink: 7 } }
         @media (400px <= width <= 800px) { .a { padding-left: 2px } }
         @media (800px >= width > 400px) { .a { padding-right: 2px } }
         @media (300px < width > 200px) { .a { padding-top: 9px } }",
    );
    let wide = style_of(&e, &doc, div, "", ViewportCtx { width: 1000.0, height: 700.0, dpi: 2.0, dark_mode: false });
    let narrow = style_of(&e, &doc, div, "", ViewportCtx { width: 500.0, height: 800.0, dpi: 1.0, dark_mode: true });

    assert_eq!((wide.inherited.color, narrow.inherited.color), (RED, BLUE), "min-width / max-width");
    assert_eq!(wide.box_style.paint.background_color, Color::TRANSPARENT, "light scheme");
    assert_eq!(narrow.box_style.paint.background_color, Color::BLACK, "prefers-color-scheme: dark");
    assert_eq!((wide.box_style.width.clone(), narrow.box_style.width.clone()), (LengthOrAuto::Auto, px(1.0)), "screen and a width range");
    assert_eq!((wide.box_style.height.clone(), narrow.box_style.height.clone()), (LengthOrAuto::Auto, LengthOrAuto::Auto), "print never matches");
    assert_eq!((wide.box_style.limits.min_height.clone(), narrow.box_style.limits.min_height.clone()), (LengthOrAuto::Auto, px(3.0)), "a negated query");
    assert_eq!((wide.box_style.limits.max_width.clone(), narrow.box_style.limits.max_width.clone()), (px(9.0), LengthOrAuto::Auto), "range syntax");
    assert_eq!((wide.box_style.limits.min_width.clone(), narrow.box_style.limits.min_width.clone()), (px(4.0), LengthOrAuto::Auto), "nested @media");
    assert_eq!((wide.box_style.pos.z_index, narrow.box_style.pos.z_index), (None, None), "an unknown feature is false even when negated");
    assert_eq!((wide.box_style.fx.opacity, narrow.box_style.fx.opacity), (0.5, 1.0), "a query list matches when any query does");
    assert_eq!((wide.box_style.pos.order, narrow.box_style.pos.order), (2, 0), "em widths and resolution");
    assert_eq!((wide.box_style.limits.flex_grow, wide.box_style.limits.flex_shrink), (3.0, 1.0), "@supports keeps known properties only");
    let pad = |s: &ComputedStyle| [s.box_style.padding.left.clone(), s.box_style.padding.right.clone(), s.box_style.padding.top.clone()];
    let (zero, two) = (LengthPercentage::Px(0.0), LengthPercentage::Px(2.0));
    assert_eq!(pad(&narrow), [two.clone(), two, zero.clone()], "double-sided ranges; mixed < and > is invalid");
    assert_eq!(pad(&wide), [zero.clone(), zero.clone(), zero], "double-sided ranges exclude a wider viewport");
}

#[test]
fn nesting_overflow_clip_outline_and_background_layers() {
    let mut doc = Doc::default();
    let root = doc.add(None, "html", &[]);
    let card = doc.add(Some(root), "div", &[("class", "card dark")]);
    let title = doc.add(Some(card), "h1", &[("class", "t")]);
    let link = doc.add(Some(card), "a", &[]);
    let e = engine(
        ".card {
           color: rgb(1, 1, 1);
           & .t { color: rgb(2, 2, 2) }
           > a { color: rgb(3, 3, 3) }
           .dark& { width: 7px }
           @media (min-width: 1px) { & .t { height: 5px } min-height: 4px }
           opacity: 0.5;
         }
         .card .t { color: rgb(9, 9, 9) }
         h1.t { z-index: 1 }
         .card { h1.t { z-index: 2 } }",
    );
    let vp = ViewportCtx::default();
    let c = style_of(&e, &doc, card, "", vp);
    let t = style_of(&e, &doc, title, "", vp);
    let a = style_of(&e, &doc, link, "", vp);
    assert_eq!(c.inherited.color, Color::rgb(1, 1, 1));
    assert_eq!(t.inherited.color, Color::rgb(9, 9, 9), "`& .t` has the specificity of `.card .t` and an earlier place");
    assert_eq!(a.inherited.color, Color::rgb(3, 3, 3), "a relative `> a`");
    assert_eq!(c.box_style.width, px(7.0), "`.dark&` compounds with the parent");
    assert_eq!((t.box_style.height.clone(), c.box_style.limits.min_height.clone()), (px(5.0), px(4.0)), "nested @media, with bare declarations");
    assert_eq!(c.box_style.fx.opacity, 0.5, "a declaration after nested rules still applies");
    assert_eq!(t.box_style.pos.z_index, Some(2), "`:is(.card) h1.t` outranks `h1.t`");

    let s = |inline: &str| style_of(&e, &doc, root, inline, vp).box_style;
    let b = s("overflow-x: clip");
    assert_eq!((b.overflow_x, b.overflow_y), (Overflow::Clip, Overflow::Visible), "visible beside clip stays visible");
    assert!(!b.is_scroll_container() && b.clips_overflow() && b.clip_axes() == (true, false));
    let b = s("overflow-x: clip; overflow-y: scroll");
    assert_eq!((b.overflow_x, b.overflow_y), (Overflow::Clip, Overflow::Scroll), "clip beside a scroller stays clip (CSSWG #5572)");
    let b = s("overflow-inline: hidden");
    assert_eq!((b.overflow_x, b.overflow_y), (Overflow::Hidden, Overflow::Auto), "a logical alias");

    let b = s("color: rgb(0, 0, 255); outline: dashed 4px; outline-offset: -2px");
    assert_eq!((b.paint.outline_width, b.paint.outline_style, b.paint.outline_color, b.paint.outline_offset), (4.0, BorderStyle::Dashed, BLUE, -2.0));
    let b = s("outline-width: 6px");
    assert_eq!(b.paint.outline_width, 0.0, "no outline without a style");
    let b = s("border-inline: 3px solid red; border-block-width: 1px");
    assert_eq!(b.border_width, EdgeSizes { top: 0.0, right: 3.0, bottom: 0.0, left: 3.0 }, "block sides have no style");
    assert_eq!((b.paint.border_color[1], b.paint.border_color[3]), (RED, RED));

    let b = s("background: linear-gradient(red, blue) 0 0 / 50px 25% no-repeat content-box, url(a.png) right 10px bottom 5px repeat-x green");
    assert_eq!(b.paint.background_images.len(), 2);
    assert_eq!(b.paint.background_color, GREEN);
    assert_eq!(b.paint.background_sizes[0], makepad_web_css::BackgroundSize::Explicit(px(50.0), LengthOrAuto::Length(LengthPercentage::Percent(25.0))));
    assert_eq!(b.paint.background_repeats[1], makepad_web_css::BackgroundRepeat { x: makepad_web_css::RepeatAxis::Repeat, y: makepad_web_css::RepeatAxis::NoRepeat });
    assert_eq!((b.paint.background_origins[0], b.paint.background_clips[0]), (makepad_web_css::BackgroundClip::ContentBox, makepad_web_css::BackgroundClip::ContentBox));
    assert_eq!(b.paint.background_positions[1].x.resolve(100.0), 90.0, "`right 10px` is calc(100% - 10px)");
    assert_eq!(b.paint.background_positions[1].y.resolve(100.0), 95.0);
    let b = s("padding-left: calc(0px - 4px); z-index: calc(1.5); grid-column-start: a");
    assert_eq!((b.padding.left.resolve(0.0), b.pos.z_index), (0.0, Some(2)), "negative calc() clamps; calc() integers round");
    let line = b.grid.grid_column_start.clone();
    assert_eq!(line, makepad_web_css::GridLine::Named(makepad_web_css::LineName::new("a"), 0), "line names are reference counted");
}

/// A document with a shadow host `<x-card class=big>` holding a light
/// `<span class=item>`, and a `<slot name=a>` standing in for its shadow
/// tree's slot. Returns (doc, host, item, slot).
fn shadow_doc() -> (Doc, usize, usize, usize) {
    let mut doc = Doc::default();
    let html = doc.add(None, "html", &[]);
    let host = doc.add(Some(html), "x-card", &[("class", "big")]);
    doc.nodes[host].host = true;
    let item = doc.add(Some(host), "span", &[("class", "item")]);
    let slot = doc.add(None, "slot", &[("name", "a")]);
    (doc, host, item, slot)
}

fn spec(sel: &str) -> Specificity {
    parse_selector_str(sel).unwrap_or_else(|e| panic!("{sel}: {e}")).selectors[0].specificity
}

#[test]
fn shadow_host_and_host_function_matching() {
    let (doc, host, item, _) = shadow_doc();
    let matches = |sel: &str, i: usize| parse_selector_str(sel).unwrap().matches(doc.el(i));
    assert!(matches(":host", host) && !matches(":host", item), ":host matches only the host");
    assert!(matches(":host(.big)", host) && matches(":host( x-card.big )", host));
    assert!(!matches(":host(.small)", host) && !matches(":host(.item)", item));
    assert!(matches(":host .item", item), ":host as an ancestor compound");
    assert_eq!(spec(":host"), Specificity(0, 1, 0));
    assert_eq!(spec(":host(.big)"), Specificity(0, 2, 0));
    assert_eq!(spec(":host(x-card.big)"), Specificity(0, 2, 1));
    let sel = parse_selector_str(":host::before").unwrap();
    assert_eq!(sel.selectors[0].pseudo_element, Some(PseudoElement::Before));
    for bad in [":host(.a .b)", ":host(.a, .b)", ":host(::before)", ":host()", ":host(.a > .b)"] {
        assert!(parse_selector_str(bad).is_err(), "{bad:?} must not parse");
    }
    // `:host` rules live in their own bucket: only the scoped cascade of
    // the tree the element hosts reads them.
    let vp = ViewportCtx::default();
    let shadow = engine(":host{color:red} :host(.big){background-color:blue} div{color:lime}");
    let outer = StyleEngine::new();
    let plain = shadow.compute_style(doc.el(host), None, &[], vp);
    assert_ne!(plain.inherited.color, RED, ":host never matches in the element's own tree");
    let ctx = ShadowStyleCtx { parts: &[], host_engine: Some((&shadow, doc.el(host))), slotted_engine: None };
    let scoped = outer.compute_style_scoped(doc.el(host), None, &[], vp, None, ctx);
    assert_eq!((scoped.inherited.color, scoped.box_style.paint.background_color), (RED, BLUE));
    let ctx = ShadowStyleCtx { parts: &[], host_engine: Some((&shadow, doc.el(item))), slotted_engine: None };
    let not_host = outer.compute_style_scoped(doc.el(item), None, &[], vp, None, ctx);
    assert_ne!(not_host.inherited.color, LIME, "the hosted tree's other rules never reach the host");
}

#[test]
fn shadow_slotted_matching_and_specificity() {
    let (doc, host, item, slot) = shadow_doc();
    let sel = |s: &str| parse_selector_str(s).unwrap().selectors.remove(0);
    let slotted = sel("::slotted(.item)");
    assert!(!slotted.matches(doc.el(item)), "a ::slotted() selector matches no element alone");
    assert!(slotted.matches_slotted(doc.el(item), doc.el(slot)));
    assert!(!slotted.matches_slotted(doc.el(host), doc.el(slot)));
    assert!(sel("slot[name=a]::slotted(span)").matches_slotted(doc.el(item), doc.el(slot)));
    assert!(!sel("slot[name=b]::slotted(span)").matches_slotted(doc.el(item), doc.el(slot)));
    assert!(!sel("p").matches_slotted(doc.el(item), doc.el(slot)), "only ::slotted() selectors");
    assert_eq!(spec("::slotted(.item)"), Specificity(0, 1, 1));
    assert_eq!(spec("::slotted(span.item)"), Specificity(0, 1, 2));
    assert_eq!(spec("slot[name=a]::slotted(*)"), Specificity(0, 1, 2));
    assert_eq!(spec("::slotted(.item)::before"), Specificity(0, 1, 2));
    assert_eq!(sel("::slotted(.item)::before").pseudo_element, Some(PseudoElement::Before));
    for bad in ["::slotted(.a .b)", "::slotted(.a)::slotted(.b)", "::slotted(.a).b", "::slotted(.a):hover",
        "::slotted(.a) span", "::slotted()", "::slotted(::before)", "::slotted(.a, .b)", "::before::slotted(.a)"] {
        assert!(parse_selector_str(bad).is_err(), "{bad:?} must not parse");
    }
    let vp = ViewportCtx::default();
    let shadow = engine("::slotted(.item){color:red} ::slotted(.item)::before{content:'x'} .item{color:lime}");
    let outer = StyleEngine::new();
    let plain = outer.compute_style(doc.el(item), None, &[], vp);
    assert_ne!(plain.inherited.color, RED);
    let ctx = || ShadowStyleCtx { parts: &[], host_engine: None, slotted_engine: Some((&shadow, doc.el(slot))) };
    let scoped = outer.compute_style_scoped(doc.el(item), None, &[], vp, None, ctx());
    assert_eq!(scoped.inherited.color, RED, "::slotted() rules reach the slotted element");
    let before = outer.compute_pseudo_style_scoped(doc.el(item), PseudoElement::Before, &scoped, vp, ctx());
    assert_eq!(before.map(|s| s.box_style.misc.content.clone()), Some(Content::Text("x".into())));
    assert!(outer.compute_pseudo_style(doc.el(item), PseudoElement::Before, &scoped, vp).is_none());
}

#[test]
fn host_and_slotted_functions_search_the_enclosing_tree_before_the_document() {
    let (doc, host, item, slot) = shadow_doc();
    let document = engine("@function --length() { result: 1px; }");
    let mut outer = engine("
        @function --length() { --local: --leaf(); result: var(--local); }
        @function --leaf() { result: 30px; }");
    let mut shadow = engine("
        @function --leaf() { result: 20px; }
        :host { --size: --length(); padding-left: var(--size); padding-top: --leaf(); }
        ::slotted(.item) { padding-left: --length(); padding-top: --leaf(); }");
    outer.adopt_registry(document.registry(), false);
    shadow.adopt_registry(document.registry(), false);
    for (node, ctx) in [
        (host, ShadowStyleCtx { parts: &[], host_engine: Some((&shadow, doc.el(host))), slotted_engine: None }),
        (item, ShadowStyleCtx { parts: &[], host_engine: None, slotted_engine: Some((&shadow, doc.el(slot))) }),
    ] {
        let style = outer.compute_style_scoped(doc.el(node), None, &[], Default::default(), None, ctx);
        assert_eq!(style.box_style.padding.left, LengthPercentage::Px(30.0));
        assert_eq!(style.box_style.padding.top, LengthPercentage::Px(20.0));
    }
}

#[test]
fn css_scoping_l1_cascade_outer_vs_host_important() {
    let (doc, host, item, slot) = shadow_doc();
    let vp = ViewportCtx::default();
    // The element's own tree, the tree it hosts, the tree it is slotted into.
    let run = |el: usize, outer: &str, hosted: &str, slotting: &str, inline: &str| {
        let (outer, hosted, slotting) = (engine(outer), engine(hosted), engine(slotting));
        let ctx = ShadowStyleCtx { parts: &[],
            host_engine: Some((&hosted, doc.el(el))),
            slotted_engine: Some((&slotting, doc.el(slot))),
        };
        let style = outer.compute_style_scoped(doc.el(el), None, &parse_inline_style(inline), vp, None, ctx);
        (style.inherited.color, style.box_style.display)
    };
    let color =
        |el, outer: &str, hosted: &str, slotting: &str, inline: &str| run(el, outer, hosted, slotting, inline).0;
    assert_eq!(color(host, "x-card{color:blue}", ":host{color:red}", "", ""), BLUE, "outer normal beats :host");
    assert_eq!(run(host, "", ":host{display:block}", "", "").1, Display::Block, ":host beats the UA");
    assert_eq!(color(host, "x-card{color:blue !important}", ":host{color:red !important}", "", ""), RED,
        ":host !important beats outer !important");
    assert_eq!(color(host, "", ":host{color:red !important}", "", "color:lime !important"), RED,
        ":host !important beats inline !important");
    assert_eq!(color(host, "", ":host(.big){color:green} :host{color:red}", "", ""), GREEN,
        "specificity orders :host rules");
    assert_eq!(color(item, ".item{color:blue}", "", "::slotted(.item){color:red}", ""), BLUE,
        "outer normal beats ::slotted()");
    assert_eq!(color(item, "", "", "::slotted(.item){color:red}", "color:lime"), LIME, "inline beats ::slotted()");
    assert_eq!(color(item, ".item{color:blue !important}", "", "::slotted(.item){color:red !important}",
        "color:lime !important"), RED, "::slotted() !important beats outer and inline !important");
    // An element both hosting a tree and slotted into another.
    let both = |hosted: &str, slotting: &str| color(host, "", hosted, slotting, "");
    assert_eq!(both(":host{color:red}", "::slotted(x-card){color:blue}"), BLUE, "::slotted() beats :host");
    assert_eq!(both(":host{color:red !important}", "::slotted(x-card){color:blue !important}"), RED,
        ":host !important beats ::slotted() !important");
}

#[test]
fn defined_pseudo_class_matching() {
    let (mut doc, host, item, _) = shadow_doc();
    doc.nodes[host].state.undefined = true;
    let matches = |doc: &Doc, sel: &str, i: usize| parse_selector_str(sel).unwrap().matches(doc.el(i));
    assert!(!matches(&doc, ":defined", host) && matches(&doc, ":not(:defined)", host));
    assert!(matches(&doc, ":defined", item), "elements are defined by default");
    assert_eq!(spec(":defined"), Specificity(0, 1, 0));
    let css = "x-card:not(:defined){display:none}";
    assert_eq!(style_of(&engine(css), &doc, host, "", ViewportCtx::default()).box_style.display, Display::None);
    doc.nodes[host].state.undefined = false;
    assert_ne!(style_of(&engine(css), &doc, host, "", ViewportCtx::default()).box_style.display, Display::None);
}

#[test]
fn slot_ua_display_contents() {
    // A slot always has a parent: the document root is blockified (Display 3 §2.7).
    let mut doc = Doc::default();
    let html = doc.add(None, "html", &[]);
    let slot = doc.add(Some(html), "slot", &[("name", "a")]);
    let engine = StyleEngine::new();
    let root = engine.compute_style(doc.el(html), None, &[], ViewportCtx::default());
    let style = engine.compute_style(doc.el(slot), Some(&root), &[], ViewportCtx::default());
    assert_eq!(style.box_style.display, Display::Contents);
}

#[test]
fn pseudo_early_out_matches_full_cascade() {
    use makepad_web_css::{AncestorBloom, ContainerScope, StyleScratch};
    use PseudoElement::{After, Before, Marker};
    let (doc, host, item, slot) = shadow_doc();
    let vp = ViewportCtx::default();
    let parent = ComputedStyle::default();
    let content = "content:'generated'; color:red";
    let reference = engine("").compute_style(doc.el(item), Some(&parent), &parse_inline_style(content), vp);
    let mut scratch = StyleScratch::new();
    for (selector, matches) in [("", false), (".missing", false), ("*", true), (".big > .item", true)] {
        let css = if selector.is_empty() { String::new() } else {
            format!("{selector}::before,{selector}::after,{selector}::marker{{{content}}}")
        };
        let e = engine(&css);
        let bloom = AncestorBloom::from_ancestors(doc.el(item));
        for pseudo in [Before, After, Marker] {
            let got = e.compute_pseudo_style_scoped_cq_bloom_with_scratch(doc.el(item), pseudo, &parent,
                vp, Default::default(), ContainerScope::EMPTY, Some(&bloom), &mut scratch);
            assert_eq!(got.as_ref(), matches.then_some(&reference), "{selector:?} {pseudo:?}");
        }
    }
    let outer = engine("");
    let inner = engine(":host::before { color:red } :host::marker { color:blue }
                        slot::slotted(.item)::marker { color:lime } :host::first-letter { color:red }");
    let hosted = || ShadowStyleCtx { parts: &[], host_engine: Some((&inner, doc.el(host))), slotted_engine: None };
    for (pseudo, expected) in [(Before, RED), (Marker, BLUE)] {
        let got = outer.compute_pseudo_style_scoped(doc.el(host), pseudo, &parent, vp, hosted()).unwrap();
        assert_eq!(got.inherited.color, expected, "host-only {pseudo:?}");
    }
    let first = outer.compute_style_scoped(doc.el(host), Some(&parent), &[], vp, None, hosted());
    assert_eq!(first.box_style.first_letter.unwrap().inherited.color, RED);
    let slotted = ShadowStyleCtx { parts: &[], host_engine: None, slotted_engine: Some((&inner, doc.el(slot))) };
    let got = outer.compute_pseudo_style_scoped(doc.el(item), Marker, &parent, vp, slotted).unwrap();
    assert_eq!(got.inherited.color, LIME, "slot-only marker");
    let mut pseudos = engine("span::placeholder,span::selection,span::backdrop,span::first-line { color:red }");
    for pseudo in [PseudoElement::Placeholder, PseudoElement::Selection, PseudoElement::Backdrop, PseudoElement::FirstLine] {
        assert!(pseudos.has_pseudo_rules(pseudo), "{pseudo:?} is indexed");
        assert_eq!(pseudos.compute_pseudo_style(doc.el(item), pseudo, &parent, vp).unwrap().inherited.color, RED);
    }
    // A highlight's rules cascade under its own name.
    let highlights = engine("span::target-text { color:red } span::spelling-error { color:blue }");
    for (pseudo, color) in [(PseudoElement::TargetText, RED), (PseudoElement::SpellingError, BLUE)] {
        assert_eq!(highlights.compute_pseudo_style(doc.el(item), pseudo, &parent, vp).unwrap().inherited.color, color);
    }
    assert!(!highlights.has_pseudo_rules(PseudoElement::GrammarError));
    assert!(pseudos.any_author_selector(|s| s.pseudo_element == Some(PseudoElement::Backdrop)));
    pseudos.clear_author_sheets();
    assert!(!pseudos.any_author_selector(|s| s.pseudo_element.is_some()), "sheet reset drops author pseudo selectors");
    for pseudo in [PseudoElement::Placeholder, PseudoElement::Selection, PseudoElement::FirstLine] {
        assert!(!pseudos.has_pseudo_rules(pseudo), "sheet reset drops author-only {pseudo:?} bit");
    }
    // Both origins style ::backdrop. Only the UA defaults survive.
    assert!(pseudos.has_pseudo_rules(PseudoElement::Backdrop));
    let backdrop = |e: &StyleEngine| e.compute_pseudo_style(doc.el(item), PseudoElement::Backdrop, &parent, vp).unwrap();
    assert_eq!(backdrop(&pseudos), backdrop(&outer));
    assert!(pseudos.has_pseudo_rules(Before), "UA quote pseudo rules survive reset");
}

#[test]
fn attr_tag_bucketing_matches_untagged_and_tagged_selectors() {
    let mut doc = Doc::default();
    let root = doc.add(None, "main", &[]);
    let e = engine("[data-state] { color: red } input[type=text] { opacity: .25 }
                    button[disabled] { opacity: .5 } [*|disabled] { font-weight: 700 }");
    let vp = ViewportCtx::default();
    for (tag, attrs, red, opacity, weight) in [
        ("INPUT", vec![("type", "TEXT"), ("data-state", "")], true, 0.25, 400),
        ("input", vec![("type", "radio")], false, 1.0, 400),
        ("button", vec![("disabled", "")], false, 0.5, 700),
        ("div", vec![("disabled", ""), ("data-state", ""), ("type", "text")], true, 1.0, 700),
    ] {
        let i = doc.add(Some(root), tag, &attrs);
        let style = style_of(&e, &doc, i, "", vp);
        assert_eq!((style.inherited.color == RED, style.box_style.fx.opacity, style.inherited.font_weight),
            (red, opacity, weight), "{tag} {attrs:?}");
    }
}

#[test]
fn media_cache_updates_on_viewport_change() {
    use makepad_web_css::{ContainerScope, StyleScratch};
    let mut doc = Doc::default();
    let el = doc.add(None, "span", &[]);
    let mut e = engine("");
    let mut css = String::new();
    for width in 1..=69 {
        css.push_str(&format!("@media (min-width:{width}px) {{ span {{ font-size:{width}px }} }}"));
    }
    css.push_str("@media (min-width:60px) { @media (prefers-color-scheme:dark) { span { color: red } } }
                  @media (min-width:60px) { span { opacity:.5 } }");
    e.add_author_stylesheet(parse_stylesheet(&css));
    let mut scratch = StyleScratch::new();
    let mut style = |engine: &StyleEngine, width, dark_mode| engine.compute_style_scoped_cq_bloom_with_scratch(
        doc.el(el), None, &[], ViewportCtx { width, dark_mode, ..Default::default() }, None,
        Default::default(), ContainerScope::EMPTY, None, &mut scratch);
    for (width, dark) in [(70., true), (63., true), (50., true), (68., false), (70., true)] {
        let s = style(&e, width, dark);
        assert_eq!(s.inherited.font_size, width.min(69.), "width {width}");
        assert_eq!(s.inherited.color == RED, width >= 60. && dark);
        assert_eq!(s.box_style.fx.opacity, if width >= 60. { 0.5 } else { 1.0 });
    }
    e.add_author_stylesheet(parse_stylesheet("@media (min-width:70px) { span { color:lime } }"));
    assert_eq!(style(&e, 70., true).inherited.color, LIME, "new chain in a cached viewport");
    e.clear_author_stylesheets();
    e.add_author_stylesheet(parse_stylesheet("@media (max-width:1px) { span { color:red } }"));
    assert_ne!(style(&e, 70., true).inherited.color, RED, "new sheet reusing an old ID");
}

#[test]
fn ahem_precompute_matches_declared_font_face_ranges() {
    let mut doc = Doc::default();
    let el = doc.add(None, "span", &[]);
    let mut e = engine(r#"
        @font-face { font-family: Fixture; src:url(FONTS/AHEM.woff); font-weight:100 700 }
        @font-face { font-family: Fixture; src:local(Other); font-weight:600 900 }
        @font-face { font-family: Alternative; src:local(aHeM) }
    "#);
    let ahem = |e: &StyleEngine, families: &str, weight| style_of(e, &doc, el,
        &format!("font-family:{families};font-weight:{weight}"), ViewportCtx::default()).inherited.root_font_ahem;
    for (families, weight, expected) in [
        ("fixture", 400, true), ("FIXTURE", 600, false), ("fixture", 950, false),
        ("unknown, Alternative", 400, true), ("serif, Ahem", 400, false),
        ("Fixture, Ahem", 800, false), ("aHeM", 400, true),
    ] {
        assert_eq!(ahem(&e, families, weight), expected, "{families} {weight}");
    }
    e.clear_author_stylesheets();
    assert!(!ahem(&e, "Fixture", 400), "stylesheet reset removes the alias");
}

/// Resolved values of the lists that repeat over the background layers. An unset list, one set to
/// its initial value and `initial` are one computed value.
#[test]
fn background_layer_lists_serialize_and_compare_by_computed_value() {
    let (engine, mut doc) = (StyleEngine::new(), Doc::default());
    let root = doc.add(None, "div", &[]);
    let vp = ViewportCtx::default();
    let style = |inline: &str| style_of(&engine, &doc, root, inline, vp);
    let read = |inline: &str| ["size", "position", "position-x", "position-y", "repeat", "origin", "clip"].map(|name| {
        makepad_web_css::serialize_computed_property(&style(inline), None, None, Default::default(), &format!("background-{name}"))
    });
    let unset = ["auto", "0% 0%", "0%", "0%", "repeat", "padding-box", "border-box"];
    for inline in ["", "color: red; border: 1px solid red", "background: green",
        "background-size: auto; background-position: 0% 0%; background-repeat: repeat; background-origin: padding-box; background-clip: border-box",
        "background-image: url(a.png), url(b.png)"] {
        assert_eq!(read(inline), unset, "{inline}");
    }
    let layers = "background-image: url(a.png), url(b.png), url(c.png); background-size: cover, 10px auto; \
        background-position: left 5px top 25%, 0 0; background-repeat: no-repeat, repeat, space round; \
        background-origin: border-box, content-box; background-clip: padding-box, border-box";
    assert_eq!(read(layers), ["cover, 10px auto", "5px 25%, 0px 0px", "5px, 0px", "25%, 0px", "no-repeat, repeat, space round",
        "border-box, content-box", "padding-box, border-box"]);
    let repeated = read("background-size: auto, auto; background-clip: border-box, border-box");
    assert_eq!(repeated[0], "auto, auto", "two equal size layers stay two");
    assert_eq!(repeated[6], "border-box, border-box", "two equal clip layers stay two");
    let shorthand = |inline: &str| makepad_web_css::serialize_computed_property(&style(inline), None, None, Default::default(), "background");
    assert_eq!(shorthand("background: green"), "rgb(0, 128, 0) none repeat scroll 0% 0% / auto padding-box border-box");
    assert_eq!(shorthand("background-image: url(a.png), url(b.png)"), "", "lists of unequal length have no shorthand");
    let lists = |inline: &str| {
        let p = style(inline).box_style.paint;
        (p.background_sizes.clone(), p.background_positions.clone(), p.background_repeats.clone(), p.background_origins.clone(), p.background_clips.clone())
    };
    for initial in ["background: green", "background-size: auto auto", "background-position: left top; background-clip: initial"] {
        assert_eq!(lists(""), lists(initial), "{initial}");
    }
    assert_ne!(lists(""), lists("background-size: auto, auto"));
}
