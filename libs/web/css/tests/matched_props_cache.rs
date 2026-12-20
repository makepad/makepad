#![forbid(unsafe_code)]
//! The matched-properties cache answers exactly what the cascade computes, and answers most of a
//! repetitive page whose repeated elements have different parents.

use makepad_web_css::{
    parse_inline_style, parse_stylesheet, ComputedStyle, ContainerEntry, ContainerScope, Declaration, Display,
    MatchedPropertiesStats, PseudoElement, PseudoState, RuleSet, SelectorElement, ShadowStyleCtx, StyleEngine, StyleScratch,
    ViewportCtx,
};
use makepad_web_types::Size;
use std::sync::Arc;
use std::time::Instant;

struct Node {
    tag: String,
    classes: String,
    attrs: Vec<(String, String)>,
    inline: Vec<Declaration>,
    parent: Option<usize>,
    prev: Option<usize>,
    next: Option<usize>,
    first_child: Option<usize>,
    last_child: Option<usize>,
}

#[derive(Default)]
struct Dom {
    nodes: Vec<Node>,
}

impl Dom {
    fn add(&mut self, parent: Option<usize>, tag: &str, classes: &str, attrs: &[(&str, String)], inline: &str) -> usize {
        let idx = self.nodes.len();
        let prev = parent.and_then(|p| self.nodes[p].last_child);
        self.nodes.push(Node {
            tag: tag.to_owned(),
            classes: classes.to_owned(),
            attrs: attrs.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect(),
            inline: if inline.is_empty() { Vec::new() } else { parse_inline_style(inline) },
            parent,
            prev,
            next: None,
            first_child: None,
            last_child: None,
        });
        if let Some(prev) = prev {
            self.nodes[prev].next = Some(idx);
        }
        if let Some(p) = parent {
            self.nodes[p].first_child.get_or_insert(idx);
            self.nodes[p].last_child = Some(idx);
        }
        idx
    }

    fn attr(&self, idx: usize, name: &str) -> Option<&str> {
        self.nodes[idx].attrs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

#[derive(Clone, Copy)]
struct El<'a> {
    dom: &'a Dom,
    idx: usize,
}

impl<'a> El<'a> {
    fn at(self, idx: Option<usize>) -> Option<Self> {
        idx.map(|idx| El { dom: self.dom, idx })
    }

    fn node(&self) -> &'a Node {
        &self.dom.nodes[self.idx]
    }
}

impl SelectorElement for El<'_> {
    fn local_name(&self) -> &str {
        &self.node().tag
    }
    fn id(&self) -> Option<&str> {
        self.dom.attr(self.idx, "id")
    }
    fn has_class(self, class: &str) -> bool {
        self.node().classes.split_ascii_whitespace().any(|c| c == class)
    }
    fn attr(&self, name: &str) -> Option<&str> {
        match name {
            "class" => Some(self.node().classes.as_str()).filter(|c| !c.is_empty()),
            _ => self.dom.attr(self.idx, name),
        }
    }
    fn parent_element(self) -> Option<Self> {
        self.at(self.node().parent)
    }
    fn prev_element_sibling(self) -> Option<Self> {
        self.at(self.node().prev)
    }
    fn next_element_sibling(self) -> Option<Self> {
        self.at(self.node().next)
    }
    fn first_element_child(self) -> Option<Self> {
        self.at(self.node().first_child)
    }
    fn is_empty(self) -> bool {
        self.node().first_child.is_none()
    }
    fn is_root(self) -> bool {
        self.node().parent.is_none()
    }
    fn pseudo_state(self) -> PseudoState {
        PseudoState::default()
    }
    fn document_language(&self) -> Option<&str> {
        Some("en")
    }
}

/// An element's style and those of its `::before`, `::after` and `::marker`.
struct Styled {
    style: ComputedStyle,
    pseudos: [Option<ComputedStyle>; 3],
    /// The style shares its parent's inherited values and custom properties by pointer.
    shares_parent: (bool, bool),
}

struct Pass<'a> {
    engine: &'a StyleEngine,
    dom: &'a Dom,
    vp: ViewportCtx,
    /// Presentational hints by the `data-hints` of the nearest element that names a set.
    hints: [&'a RuleSet; 2],
}

impl Pass<'_> {
    /// Styles the whole tree top-down with one scratch, as a style worker does.
    fn run(&self, scratch: &mut StyleScratch) -> Vec<Styled> {
        let mut out = Vec::with_capacity(self.dom.nodes.len());
        self.walk(El { dom: self.dom, idx: 0 }, None, 0, &mut Vec::new(), scratch, &mut out);
        out
    }

    fn walk(&self, el: El<'_>, parent: Option<&ComputedStyle>, hint: usize, containers: &mut Vec<ContainerEntry>,
        scratch: &mut StyleScratch, out: &mut Vec<Styled>) {
        let node = el.node();
        let hint = match self.dom.attr(el.idx, "data-hints") {
            Some("b") => 1,
            Some(_) => 0,
            None => hint,
        };
        let style = self.engine.compute_style_scoped_cq_bloom_with_scratch(el, parent, &node.inline, self.vp,
            Some(self.hints[hint]), ShadowStyleCtx::default(), ContainerScope { ancestors: containers }, None, scratch);
        let own = style.box_style.is_size_container();
        if own {
            let width = self.dom.attr(el.idx, "data-size").and_then(|s| s.parse().ok()).unwrap_or(500.0);
            containers.push(ContainerEntry::new(&style, Some(Size { width, height: 200.0 }), None));
        }
        let pseudos = [PseudoElement::Before, PseudoElement::After, PseudoElement::Marker].map(|pe| {
            if pe == PseudoElement::Marker && style.box_style.display != Display::ListItem {
                return None;
            }
            self.engine.compute_pseudo_style_scoped_cq_bloom_with_scratch(el, pe, &style, self.vp,
                ShadowStyleCtx::default(), ContainerScope { ancestors: containers }, None, scratch)
        });
        let shares_parent = parent.map_or((false, false), |p| {
            (Arc::ptr_eq(&style.inherited, &p.inherited), Arc::ptr_eq(&style.custom_properties, &p.custom_properties))
        });
        let mut child = el.first_element_child();
        while let Some(c) = child {
            self.walk(c, Some(&style), hint, containers, scratch, out);
            child = c.next_element_sibling();
        }
        if own {
            containers.pop();
        }
        out.push(Styled { style, pseudos, shares_parent });
    }
}

fn custom_entries(style: &ComputedStyle) -> Vec<(String, String)> {
    let mut entries: Vec<_> = style.custom_properties.iter().map(|(k, v)| (k.to_string(), format!("{v:?}"))).collect();
    entries.sort();
    entries
}

/// Equal values, field for field; nested styles (`::first-letter`, `::first-line`) are compared
/// the same way rather than through their custom properties' iteration order.
fn assert_same(cached: &ComputedStyle, fresh: &ComputedStyle, what: &str) {
    assert!(cached == fresh, "{what}: the cached style differs from the cascade's");
    assert_eq!(format!("{:?}", cached.inherited), format!("{:?}", fresh.inherited), "{what}: inherited values");
    assert_eq!(custom_entries(cached), custom_entries(fresh), "{what}: custom properties");
    let strip = |s: &ComputedStyle| {
        let mut b = s.box_style.clone();
        b.first_letter = None;
        if let Some(ext) = b.ext.as_mut() {
            ext.first_line = None;
        }
        format!("{b:?}")
    };
    assert_eq!(strip(cached), strip(fresh), "{what}: box values");
    match (&cached.box_style.first_letter, &fresh.box_style.first_letter) {
        (Some(a), Some(b)) => assert_same(a, b, &format!("{what} ::first-letter")),
        (a, b) => assert_eq!(a.is_some(), b.is_some(), "{what}: ::first-letter"),
    }
    let line = |s: &ComputedStyle| s.box_style.ext.as_ref().and_then(|e| e.first_line.clone());
    match (line(cached), line(fresh)) {
        (Some(a), Some(b)) => assert_same(&a, &b, &format!("{what} ::first-line")),
        (a, b) => assert_eq!(a.is_some(), b.is_some(), "{what}: ::first-line"),
    }
}

fn assert_same_tree(cached: &[Styled], fresh: &[Styled], what: &str) {
    assert_eq!(cached.len(), fresh.len());
    for (i, (c, f)) in cached.iter().zip(fresh).enumerate() {
        let what = format!("{what}, element {i}");
        assert_same(&c.style, &f.style, &what);
        assert_eq!(c.shares_parent, f.shares_parent, "{what}: shares its parent's values as the cascade does");
        for (k, (cp, fp)) in c.pseudos.iter().zip(&f.pseudos).enumerate() {
            match (cp, fp) {
                (Some(cp), Some(fp)) => assert_same(cp, fp, &format!("{what}, pseudo {k}")),
                _ => assert_eq!(cp.is_some(), fp.is_some(), "{what}, pseudo {k}"),
            }
        }
    }
}

fn cascade_without_cache(pass: &Pass<'_>) -> Vec<Styled> {
    let mut scratch = StyleScratch::new();
    scratch.set_matched_properties_cache(false);
    let styled = pass.run(&mut scratch);
    assert_eq!(scratch.matched_properties_stats().hits, 0);
    styled
}

const TORTURE_SHEET: &str = r##"
    @layer base, theme;
    @property --accent { syntax: "<color>"; inherits: true; initial-value: rgb(1, 2, 3); }
    @property --gap { syntax: "<length>"; inherits: false; initial-value: 2px; }
    @function --double(--x <length>) returns <length> { result: calc(var(--x) * 2); }
    :root { --space: 4px; font-size: 18px; color: rgb(10, 20, 30); }
    body { margin: 0; font-family: sans-serif; }
    @layer base { .card { margin: 1em 0; padding: var(--space) calc(var(--space) * 2); border: 1px solid currentcolor; } }
    @layer theme { .card { border-color: var(--accent); } .card .link { color: revert-layer; } }
    .card.featured { --accent: rgb(200, 0, 0); font-size: 1.25rem; color: red !important; }
    .title { font-size: 1.2em; line-height: 1.4; }
    .title a { color: inherit; text-decoration: underline; }
    .title .url { font-size: smaller; margin-left: 1ex; padding: 0 1ch; }
    .snippet { width: 80%; --local: 3px; padding-left: var(--local); gap: var(--gap); }
    .snippet em { font-style: normal; background-color: color-mix(in srgb, currentcolor 20%, transparent); }
    .date { all: unset; display: inline-block; }
    .lh { line-height: 2; height: 3lh; }
    .tags { list-style: square; }
    .tags li { margin-left: --double(3px); }
    .tags li::marker { color: var(--accent); }
    .badge::before { content: "#" attr(data-rank); }
    .badge::after { content: "+"; color: unset; }
    p::first-letter { font-size: 2em; }
    [data-w] { width: attr(data-w px, 10px); }
    .vinherit { vertical-align: middle; }
    .vinherit.vtop { vertical-align: top; }
    .vinherit > span { vertical-align: inherit; }
    .flexrow { display: flex; }
    .item { display: inline; width: 5vw; }
    .cq { container-type: inline-size; }
    .inner { width: 50cqw; padding: 1cqi; }
    @container (min-width: 300px) { .inner span { color: blue; } }
    .sib li { order: sibling-index(); }
    :lang(fr) q { quotes: "«" "»"; }
    q::before { content: open-quote; }
    .legacy-center { justify-items: legacy center; }
    .legacy-left { justify-items: legacy left; }
    .legacy > .cell { justify-items: legacy; }
    @scope (.card) to (.snippet) { span { font-weight: 700; } }
    tr:nth-child(odd) td { background-color: #eee; }
    td { padding: 2px; }
    @media (min-width: 900px) { .card { max-width: 60vw; } }
    .navlink { color: light-dark(black, white); }
"##;

/// Cards whose same rules meet different element state: attributes read by `attr()`, a language,
/// a parent box read by `inherit`, blockifying parents, container sizes, tree counts, inline
/// styles and two presentational-hint sets with the same rule indices.
fn torture_dom(groups: usize) -> Dom {
    let mut dom = Dom::default();
    let html = dom.add(None, "html", "", &[], "");
    let body = dom.add(Some(html), "body", "page", &[], "");
    let header = dom.add(Some(body), "header", "top", &[], "");
    let nav = dom.add(Some(header), "nav", "", &[], "");
    for _ in 0..4 {
        dom.add(Some(nav), "a", "navlink", &[("href", "#".into())], "");
    }
    let main = dom.add(Some(body), "main", "", &[("id", "rso".into())], "");
    for g in 0..groups {
        let hints = if g % 2 == 0 { "a" } else { "b" };
        let section = dom.add(Some(main), "section", "group", &[("data-hints", hints.into())], "");
        let classes = if g % 5 == 0 { "card featured" } else { "card" };
        let inline = if g % 7 == 3 { "padding-top: 3px" } else { "" };
        let card = dom.add(Some(section), "div", classes, &[("data-rank", g.to_string())], inline);
        let title = dom.add(Some(card), "h3", "title", &[], "");
        let link = dom.add(Some(title), "a", "link", &[("href", "#".into())], "");
        dom.add(Some(link), "span", "url", &[], "");
        let snippet = dom.add(Some(card), "div", "snippet", &[], "");
        dom.add(Some(snippet), "span", "date", &[], "");
        dom.add(Some(snippet), "em", "", &[], "");
        dom.add(Some(snippet), "b", "lh", &[], "");
        let tags = dom.add(Some(card), "ul", "tags", &[], "");
        for _ in 0..3 {
            dom.add(Some(tags), "li", "tag", &[], "");
        }
        dom.add(Some(card), "span", "badge", &[("data-rank", g.to_string())], "");
        dom.add(Some(card), "p", "", &[], "");
        dom.add(Some(card), "div", "", &[("data-w", (10 * g).to_string())], "");
        let v = dom.add(Some(card), "div", if g % 2 == 0 { "vinherit" } else { "vinherit vtop" }, &[], "");
        dom.add(Some(v), "span", "", &[], "");
        let row = dom.add(Some(card), "div", if g % 2 == 0 { "flexrow" } else { "blockrow" }, &[], "");
        for _ in 0..2 {
            dom.add(Some(row), "span", "item", &[], "");
        }
        let cq = dom.add(Some(card), "div", "cq", &[("data-size", (200 + 50 * (g % 4)).to_string())], "");
        let inner = dom.add(Some(cq), "div", "inner", &[], "");
        dom.add(Some(inner), "span", "", &[], "");
        let sib = dom.add(Some(card), "ul", "sib", &[], "");
        for _ in 0..3 {
            dom.add(Some(sib), "li", "", &[], "");
        }
        let lang: Vec<(&str, String)> = if g % 3 == 0 { vec![("lang", "fr".into())] } else { Vec::new() };
        let p = dom.add(Some(card), "p", "", &lang, "");
        dom.add(Some(p), "q", "", &[], "");
        let legacy = dom.add(Some(card), "div", if g % 2 == 0 { "legacy legacy-center" } else { "legacy legacy-left" }, &[], "");
        dom.add(Some(legacy), "div", "cell", &[], "");
    }
    let table = dom.add(Some(body), "table", "data", &[], "");
    let tbody = dom.add(Some(table), "tbody", "", &[], "");
    for _ in 0..10 {
        let tr = dom.add(Some(tbody), "tr", "", &[], "");
        for _ in 0..3 {
            dom.add(Some(tr), "td", "", &[], "");
        }
    }
    dom
}

fn hint_sets() -> [RuleSet; 2] {
    // The same rule indices in both sets, with different declarations.
    [
        RuleSet::from_presentational_hints(parse_stylesheet("div { padding-right: 1px } span { color: rgb(1, 1, 1) }")),
        RuleSet::from_presentational_hints(parse_stylesheet("div { padding-right: 2px } span { color: rgb(2, 2, 2) }")),
    ]
}

#[test]
fn cached_styles_equal_the_cascade_bit_for_bit() {
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(parse_stylesheet(TORTURE_SHEET));
    let dom = torture_dom(24);
    let [a, b] = hint_sets();
    let mut scratch = StyleScratch::new();
    for (round, vp) in [(0, 1280.0), (1, 1280.0), (2, 640.0)] {
        let pass = Pass { engine: &engine, dom: &dom, vp: ViewportCtx { width: vp, height: 800.0, ..Default::default() }, hints: [&a, &b] };
        // The warm scratch carries its entries into the next round.
        let cached = pass.run(&mut scratch);
        assert_same_tree(&cached, &cascade_without_cache(&pass), &format!("round {round}"));
    }
    let stats = scratch.matched_properties_stats();
    assert!(stats.hits > stats.misses, "the cache answers most of a repetitive tree: {stats:?}");
    assert!(stats.uncacheable > 0, "attr(), tree counts, lang and inline styles stay uncached: {stats:?}");

    // A new sheet changes the engine's epoch: no style cached before it is answered again.
    engine.add_author_stylesheet(parse_stylesheet(".link, .item { color: rgb(9, 9, 9) } li::marker { content: '*' }"));
    let pass = Pass { engine: &engine, dom: &dom, vp: ViewportCtx { width: 1280.0, height: 800.0, ..Default::default() }, hints: [&a, &b] };
    let before = scratch.matched_properties_stats();
    let cached = pass.run(&mut scratch);
    assert_same_tree(&cached, &cascade_without_cache(&pass), "after a new sheet");
    let after = scratch.matched_properties_stats();
    assert!(after.misses > before.misses && after.hits > before.hits, "{before:?} -> {after:?}");
}

#[test]
fn parents_equal_only_in_value_do_not_share_styles() {
    // Each pair of parents compares equal (`-0.0 == 0.0`) but differs in sign; children read
    // their parent's custom properties, inherited values and box. `.q1` and `.q2` share their
    // inherited values and custom properties by pointer and differ only in their box.
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(parse_stylesheet(r#"
        .p1 { --z: 0%; --n: 0; letter-spacing: 0px; margin-left: 0px; }
        .p2 { --z: -0%; --n: -0; letter-spacing: -0px; margin-left: -0px; }
        .c { --k: 1; color: rgb(1, 2, 3); width: calc(1px / var(--n)); margin-left: inherit; }
        .q1 { margin-right: 0px; }
        .q2 { margin-right: -0px; }
        .d { margin-right: inherit; color: rgb(4, 5, 6); }
    "#));
    let mut dom = Dom::default();
    let html = dom.add(None, "html", "", &[], "");
    let body = dom.add(Some(html), "body", "", &[], "");
    for (class, child) in [("p1", "c"), ("p2", "c"), ("p1", "c"), ("p2", "c"), ("q1", "d"), ("q2", "d"), ("q1", "d"), ("q2", "d")] {
        let parent = dom.add(Some(body), "div", class, &[], "");
        dom.add(Some(parent), "span", child, &[], "");
    }
    let [a, b] = hint_sets();
    let pass = Pass { engine: &engine, dom: &dom, vp: ViewportCtx::default(), hints: [&a, &b] };
    let mut scratch = StyleScratch::new();
    let cached = pass.run(&mut scratch);
    assert_same_tree(&cached, &cascade_without_cache(&pass), "signed zeros");
}

/// One card per section: no repeated element shares its parent with another.
fn card_grid(sections: usize) -> Dom {
    let mut dom = Dom::default();
    let html = dom.add(None, "html", "", &[], "");
    let body = dom.add(Some(html), "body", "", &[], "");
    for s in 0..sections {
        let section = dom.add(Some(body), "section", if s % 2 == 0 { "row" } else { "row alt" }, &[], "");
        let card = dom.add(Some(section), "article", "card", &[], "");
        let title = dom.add(Some(card), "h2", "title", &[], "");
        dom.add(Some(title), "a", "permalink", &[("href", "#".into())], "");
        let body_ = dom.add(Some(card), "div", "body", &[], "");
        dom.add(Some(body_), "p", "text", &[], "");
        dom.add(Some(body_), "span", "badge", &[], "");
        let tags = dom.add(Some(card), "ul", "tags", &[], "");
        for _ in 0..3 {
            dom.add(Some(tags), "li", "", &[], "");
        }
    }
    dom
}

#[test]
fn repeated_cards_under_different_parents_hit() {
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(parse_stylesheet(r#"
        :root { --ink: #24292f; --pad: 8px; color: var(--ink); font: 16px/1.5 sans-serif; }
        .row { display: block; padding: var(--pad) 0; }
        .row.alt { background: #f6f8fa; }
        .card { border: 1px solid #d0d7de; border-radius: 6px; padding: var(--pad); }
        .title { font-size: 1.25em; margin: 0 0 .5em; }
        .permalink { color: #0969da; text-decoration: none; }
        .body { display: flex; gap: 4px; }
        .text { margin: 0; flex: 1; }
        .badge { padding: 0 6px; border-radius: 2em; background: #ddf4ff; }
        .tags { display: flex; list-style: none; padding: 0; }
        .tags li { margin-right: 4px; }
    "#));
    let dom = card_grid(100);
    assert!(dom.nodes.len() >= 1000, "{} elements", dom.nodes.len());
    let [a, b] = hint_sets();
    let pass = Pass { engine: &engine, dom: &dom, vp: ViewportCtx::default(), hints: [&a, &b] };
    let mut scratch = StyleScratch::new();
    let cached = pass.run(&mut scratch);
    assert_same_tree(&cached, &cascade_without_cache(&pass), "card grid");
    let stats = scratch.matched_properties_stats();
    let rate = stats.hits as f64 / (stats.hits + stats.misses + stats.uncacheable) as f64;
    assert!(rate >= 0.8, "hit rate {rate:.3}: {stats:?}");
}

/// A results page: `results` blocks of 22 elements, then a table of `rows` rows of 4 cells.
fn serp(results: usize, rows: usize) -> Dom {
    let mut dom = Dom::default();
    let html = dom.add(None, "html", "", &[], "");
    let body = dom.add(Some(html), "body", "", &[], "");
    let main = dom.add(Some(body), "div", "", &[("id", "main".into())], "");
    let rso = dom.add(Some(main), "div", "", &[("id", "rso".into())], "");
    for r in 0..results {
        let g = dom.add(Some(rso), "div", if r % 9 == 4 { "g ad" } else { "g" }, &[], "");
        let wrap = dom.add(Some(g), "div", "tF2Cxc", &[], "");
        let head = dom.add(Some(wrap), "div", "yuRUbf", &[], "");
        let a = dom.add(Some(head), "a", "", &[("href", "#".into())], "");
        dom.add(Some(a), "h3", "LC20lb", &[], "");
        let cite_box = dom.add(Some(a), "div", "byrV5b", &[], "");
        let cite = dom.add(Some(cite_box), "cite", "qLRx3b", &[], "");
        dom.add(Some(cite), "span", "dyjrff", &[], "");
        let snippet = dom.add(Some(wrap), "div", "VwiC3b", &[], "");
        dom.add(Some(snippet), "span", "MUxGbd", &[], "");
        dom.add(Some(snippet), "em", "", &[], "");
        dom.add(Some(snippet), "em", "", &[], "");
        let meta = dom.add(Some(wrap), "div", "fG8Fp", &[], "");
        dom.add(Some(meta), "span", "", &[], "");
        dom.add(Some(meta), "span", "", &[], "");
        let ul = dom.add(Some(wrap), "ul", "lists", &[], "");
        for _ in 0..3 {
            let li = dom.add(Some(ul), "li", "", &[], "");
            dom.add(Some(li), "a", "", &[("href", "#".into())], "");
        }
    }
    let table = dom.add(Some(main), "table", "data", &[], "");
    let tbody = dom.add(Some(table), "tbody", "", &[], "");
    for _ in 0..rows {
        let tr = dom.add(Some(tbody), "tr", "", &[], "");
        for c in 0..4 {
            dom.add(Some(tr), "td", if c == 0 { "key" } else { "" }, &[], "");
        }
    }
    dom
}

const SERP_SHEET: &str = r#"
    *, *::before, *::after { box-sizing: border-box; }
    :root { --text: #202124; --link: #1a0dab; --visited: #681da8; --muted: #4d5156; --pad: 12px; --radius: 8px;
            --gap: 6px; --font: arial, sans-serif; --size: 14px; --line: 1.58; }
    body { margin: 0; color: var(--text); font-family: var(--font); font-size: var(--size); line-height: var(--line); }
    #main { width: 652px; margin-left: 180px; }
    .g { margin: 0 0 30px; padding: 0; }
    .g.ad { border-left: 2px solid #fbbc04; padding-left: var(--pad); }
    .tF2Cxc { display: block; position: relative; }
    .yuRUbf { font-size: 20px; line-height: 1.3; }
    .yuRUbf a { color: var(--link); text-decoration: none; display: inline-block; }
    .LC20lb { margin: 0 0 3px; padding-top: 5px; font-weight: 400; font-size: 20px; }
    .byrV5b { display: flex; gap: var(--gap); }
    .qLRx3b { color: var(--muted); font-style: normal; font-size: 12px; }
    .dyjrff { color: #5f6368; }
    .VwiC3b { color: var(--muted); max-width: 48em; }
    .VwiC3b em { font-weight: bold; font-style: normal; color: #5f6368; }
    .MUxGbd { color: #70757a; }
    .fG8Fp { display: flex; gap: 4px; font-size: 12px; }
    .lists { list-style: none; margin: 4px 0 0; padding: 0; display: flex; gap: 12px; }
    .lists li a { color: var(--link); }
    .data { border-collapse: collapse; width: 100%; }
    .data td { padding: 4px 8px; border-bottom: 1px solid #ebebeb; }
    .data td.key { font-weight: 600; color: var(--muted); }
    .data tr:hover td { background: #f8f9fa; }
"#;

/// Styles `pass` with the cache off and on, each pass with a new scratch as a style pass's
/// workers do, the sides alternating (off on on off) so neither gains from running later; prints
/// the times and returns the cached side's counters.
fn bench(pass: &Pass<'_>, page: &str) -> MatchedPropertiesStats {
    let mut times = [Vec::new(), Vec::new()];
    let mut stats = Default::default();
    let mut last: [Option<Vec<Styled>>; 2] = [None, None];
    for on in [false, true, true, false] {
        let mut scratch = StyleScratch::new();
        scratch.set_matched_properties_cache(on);
        let start = Instant::now();
        let styled = pass.run(&mut scratch);
        times[usize::from(on)].push(start.elapsed().as_secs_f64() * 1000.0);
        if on {
            stats = scratch.matched_properties_stats();
        }
        last[usize::from(on)] = Some(styled);
    }
    let [Some(off), Some(on)] = &last else { unreachable!() };
    assert_same_tree(on, off, page);
    let mean = |t: &[f64]| t.iter().sum::<f64>() / t.len() as f64;
    let (off_ms, on_ms) = (mean(&times[0]), mean(&times[1]));
    eprintln!("MPC_BENCH page={page} n={} off_ms={off_ms:.3} on_ms={on_ms:.3} speedup={:.2}x hit_rate={:.4} {stats:?} off={:?} on={:?}",
        pass.dom.nodes.len(), off_ms / on_ms, hit_rate(stats), times[0], times[1]);
    stats
}

fn hit_rate(stats: MatchedPropertiesStats) -> f64 {
    stats.hits as f64 / (stats.hits + stats.misses + stats.uncacheable) as f64
}

#[test]
fn matched_properties_cache_speeds_up_a_large_repetitive_page() {
    let [a, b] = hint_sets();
    let vp = ViewportCtx { width: 1280.0, height: 800.0, ..Default::default() };
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(parse_stylesheet(SERP_SHEET));
    let dom = serp(180, 200);
    let stats = bench(&Pass { engine: &engine, dom: &dom, vp, hints: [&a, &b] }, "results");
    assert!(hit_rate(stats) >= 0.8, "{stats:?}");

    // A page without repetition, a rule per element: the elements all miss, and the cost of
    // keying and storing them shows.
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(parse_stylesheet(&(0..2000).map(|i| format!(".u{i} {{ padding-left: {i}px }}\n")).collect::<String>()));
    let mut dom = Dom::default();
    let html = dom.add(None, "html", "", &[], "");
    let body = dom.add(Some(html), "body", "", &[], "");
    for i in 0..2000 {
        dom.add(Some(body), "div", &format!("u{i}"), &[], "");
    }
    let stats = bench(&Pass { engine: &engine, dom: &dom, vp, hints: [&a, &b] }, "unique");
    assert!(stats.misses >= 2000, "{stats:?}");
}
