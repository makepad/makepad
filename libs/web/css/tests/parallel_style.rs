#![forbid(unsafe_code)]

use makepad_web_css::{
    parse_inline_style, parse_selector_str, parse_stylesheet, AncestorBloom, ComputedStyle, Declaration,
    PseudoElement, PseudoState, SelectorElement, StyleEngine, StyleRequest, ViewportCtx,
    PARALLEL_STYLE_THRESHOLD,
};
use std::borrow::Cow;
use std::time::Instant;

struct Node {
    tag: String,
    id: Option<String>,
    classes: String,
    attrs: Vec<(String, String)>,
    inline: Vec<Declaration>,
    parent: Option<usize>,
    prev_sibling: Option<usize>,
    next_sibling: Option<usize>,
    first_child: Option<usize>,
    last_child: Option<usize>,
}

#[derive(Default)]
struct TestDom {
    nodes: Vec<Node>,
}

impl TestDom {
    fn add(
        &mut self,
        parent: Option<usize>,
        tag: &str,
        id: Option<&str>,
        classes: &str,
        attrs: &[(&str, &str)],
        inline_css: &str,
    ) -> usize {
        let idx = self.nodes.len();
        let prev_sibling = parent.and_then(|p| self.nodes[p].last_child);
        self.nodes.push(Node {
            tag: tag.to_owned(),
            id: id.map(str::to_owned),
            classes: classes.to_owned(),
            attrs: attrs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect(),
            inline: if inline_css.is_empty() { Vec::new() } else { parse_inline_style(inline_css) },
            parent,
            prev_sibling,
            next_sibling: None,
            first_child: None,
            last_child: None,
        });
        if let Some(prev) = prev_sibling {
            self.nodes[prev].next_sibling = Some(idx);
        }
        if let Some(p) = parent {
            if self.nodes[p].first_child.is_none() {
                self.nodes[p].first_child = Some(idx);
            }
            self.nodes[p].last_child = Some(idx);
        }
        idx
    }

    fn handle(&self, idx: usize) -> El<'_> {
        El { dom: self, idx }
    }
}

#[derive(Clone, Copy)]
struct El<'a> {
    dom: &'a TestDom,
    idx: usize,
}

impl std::fmt::Debug for El<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "El({})", self.idx)
    }
}

impl PartialEq for El<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.idx == other.idx && std::ptr::eq(self.dom, other.dom)
    }
}

impl Eq for El<'_> {}

fn vp(width: f32, height: f32) -> ViewportCtx {
    ViewportCtx { width, height, ..ViewportCtx::default() }
}

impl<'a> SelectorElement for El<'a> {
    fn local_name(&self) -> &str {
        &self.dom.nodes[self.idx].tag
    }

    fn id(&self) -> Option<&str> {
        self.dom.nodes[self.idx].id.as_deref()
    }

    fn has_class(self, class: &str) -> bool {
        self.dom.nodes[self.idx].classes.split_ascii_whitespace().any(|c| c == class)
    }

    fn attr(&self, name: &str) -> Option<&str> {
        if name == "class" {
            let c = &self.dom.nodes[self.idx].classes;
            return (!c.is_empty()).then_some(c.as_str());
        }
        if name == "id" {
            return self.dom.nodes[self.idx].id.as_deref();
        }
        self.dom.nodes[self.idx]
            .attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn parent_element(self) -> Option<Self> {
        self.dom.nodes[self.idx].parent.map(|idx| El { dom: self.dom, idx })
    }

    fn prev_element_sibling(self) -> Option<Self> {
        self.dom.nodes[self.idx].prev_sibling.map(|idx| El { dom: self.dom, idx })
    }

    fn next_element_sibling(self) -> Option<Self> {
        self.dom.nodes[self.idx].next_sibling.map(|idx| El { dom: self.dom, idx })
    }

    fn first_element_child(self) -> Option<Self> {
        self.dom.nodes[self.idx].first_child.map(|idx| El { dom: self.dom, idx })
    }

    fn is_empty(self) -> bool {
        self.dom.nodes[self.idx].first_child.is_none()
    }

    fn is_root(self) -> bool {
        self.dom.nodes[self.idx].parent.is_none()
    }

    fn pseudo_state(self) -> PseudoState {
        PseudoState::default()
    }
}

fn resolve_preorder_compute_style<'a>(
    engine: &StyleEngine,
    el: El<'a>,
    parent: Option<&ComputedStyle>,
    vp: ViewportCtx,
    out: &mut Vec<(El<'a>, ComputedStyle)>,
) {
    let style = engine.compute_style(el, parent, &el.dom.nodes[el.idx].inline, vp);
    let idx = out.len();
    out.push((el, style));
    let mut child = el.first_element_child();
    if child.is_some() {
        let pstyle = out[idx].1.clone();
        while let Some(c) = child {
            resolve_preorder_compute_style(engine, c, Some(&pstyle), vp, out);
            child = c.next_element_sibling();
        }
    }
}

#[test]
fn bloom_soundness_zero_false_negatives() {
    // Sibling-only combinators must NOT require sibling tags/classes on strict ancestors.
    let sib_sel = parse_selector_str("header.top + main#app > div.card > span.title").unwrap();
    let req = AncestorBloom::for_selector(&sib_sel.selectors[0]);
    let mut just_ancestors = AncestorBloom::EMPTY;
    just_ancestors.insert_tag("main");
    just_ancestors.insert_id("app");
    just_ancestors.insert_tag("div");
    just_ancestors.insert_class("card");
    assert!(just_ancestors.might_contain(req), "sibling compound header.top must not taint ancestor bloom");

    // Ancestor of a sibling IS still a strict ancestor of the subject (`section > header + main > span`).
    let anc_of_sib = parse_selector_str("section#outer > header + main > span").unwrap();
    let req_outer = AncestorBloom::for_selector(&anc_of_sib.selectors[0]);
    let mut with_section = AncestorBloom::EMPTY;
    with_section.insert_tag("section");
    with_section.insert_id("outer");
    with_section.insert_tag("main");
    assert!(with_section.might_contain(req_outer));

    // `:is()`, `:not()`, `:where()`, `:has()` must never cause false negatives.
    let pseudo_sel = parse_selector_str(":is(.a, .b) > :not(.x) span").unwrap();
    assert!(AncestorBloom::for_selector(&pseudo_sel.selectors[0]).is_empty());

    // End-to-end check on a DOM with mixed-case tags, sibling combinators, attrs, and pseudo-elements.
    let mut dom = TestDom::default();
    let html = dom.add(None, "HTML", None, "", &[], "");
    let body = dom.add(Some(html), "BODY", None, "theme-light", &[], "");
    let sec = dom.add(Some(body), "SECTION", Some("outer"), "wrap", &[], "");
    let _hdr = dom.add(Some(sec), "header", None, "top", &[], "");
    let main = dom.add(Some(sec), "main", Some("app"), "content", &[("data-role", "hero")], "");
    let card = dom.add(Some(main), "DIV", None, "card active", &[], "");
    let title = dom.add(Some(card), "span", Some("headline"), "title", &[("disabled", "")], "");

    let css = r#"
        section#outer > header.top + main#app > div.card > span.title { color: rgb(11, 22, 33); }
        :is(.wrap, .other) > main > div > span { font-size: 20px; }
        [data-role="hero"] { padding-left: 12px; }
        [disabled] { opacity: 0.5; }
        span.title::before { content: "hi"; color: rgb(1, 2, 3); }
        span.title::first-letter { font-weight: 700; }
        article.nope div.missing span.title { color: rgb(255, 0, 0); }
    "#;
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(parse_stylesheet(css));
    let vp = vp(1280.0, 720.0);

    let seq_plain = {
        let mut out = Vec::new();
        resolve_preorder_compute_style(&engine, dom.handle(html), None, vp, &mut out);
        out
    };
    let seq_bloom = engine.resolve_tree_sequential(&[dom.handle(html)], vp, |el| {
        Cow::Borrowed(&el.dom.nodes[el.idx].inline)
    });
    assert_eq!(seq_plain, seq_bloom);

    let title_style = &seq_bloom.iter().find(|(e, _)| e.idx == title).unwrap().1;
    assert_eq!(title_style.inherited.color, makepad_web_types::Color::rgb(11, 22, 33));
    assert_eq!(title_style.inherited.font_size, 20.0);
    assert_eq!(title_style.box_style.fx.opacity, 0.5);
    assert!(title_style.box_style.first_letter.is_some());
    assert!(engine.compute_pseudo_style(dom.handle(title), PseudoElement::Before, title_style, vp).is_some());
    assert!(engine.compute_pseudo_style(dom.handle(title), PseudoElement::After, title_style, vp).is_none());
}

#[test]
fn parallel_matches_sequential_bit_exact_all_shapes() {
    let css = r#"
        @layer base, theme;
        @layer base {
            :root { --accent: rgb(10, 80, 160); font-size: 16px; }
            li { padding-top: 2px; }
            .card > .label { color: var(--accent); }
        }
        @layer theme {
            @scope (.card) {
                .label { font-size: 1.25em; }
            }
            li:nth-child(odd) { margin-left: 4px; }
            .branch > .leaf { opacity: 0.75; }
            [data-hot="1"] { z-index: 3; }
        }
        @media (min-width: 800px) {
            section.panel > .card { width: 320px; }
        }
        .unreachable .deep .chain > span { color: rgb(255, 0, 0); }
    "#;
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(parse_stylesheet(css));
    let vp = vp(1024.0, 768.0);

    // Shape 1: Wide shallow list (400 items >= PARALLEL_STYLE_THRESHOLD).
    let mut wide = TestDom::default();
    let w_html = wide.add(None, "html", None, "", &[], "");
    let w_body = wide.add(Some(w_html), "body", None, "", &[], "");
    let w_ul = wide.add(Some(w_body), "ul", None, "list", &[], "");
    for i in 0..400 {
        let hot = if i % 7 == 0 { "1" } else { "0" };
        let inline = if i % 11 == 0 { "margin-top: 3px;" } else { "" };
        wide.add(Some(w_ul), "li", None, "item", &[("data-hot", hot)], inline);
    }
    let w_seq = engine.resolve_tree_sequential(&[wide.handle(w_html)], vp, |e| Cow::Borrowed(&e.dom.nodes[e.idx].inline));
    let w_par = engine.resolve_tree_parallel(&[wide.handle(w_html)], vp, |e| Cow::Borrowed(&e.dom.nodes[e.idx].inline));
    assert_eq!(w_seq.len(), 403);
    assert_eq!(w_seq, w_par, "wide tree parallel != sequential");

    // Shape 2: Document with [head, body -> 20 sections × 5 cards × 4 children].
    let mut doc = TestDom::default();
    let d_html = doc.add(None, "html", None, "", &[], "");
    let d_head = doc.add(Some(d_html), "head", None, "", &[], "");
    doc.add(Some(d_head), "meta", None, "", &[], "");
    doc.add(Some(d_head), "title", None, "", &[], "");
    let d_body = doc.add(Some(d_html), "body", None, "", &[], "");
    for s in 0..20 {
        let sec = doc.add(Some(d_body), "section", Some(&format!("s{s}")), "panel", &[], "");
        for c in 0..5 {
            let card = doc.add(Some(sec), "div", None, "card", &[], "");
            doc.add(Some(card), "span", None, "label", &[], "");
            doc.add(Some(card), "p", None, "desc", &[], if c == 0 { "line-height: 1.5;" } else { "" });
            doc.add(Some(card), "em", None, "tag", &[], "");
        }
    }
    let d_seq = engine.resolve_tree_sequential(&[doc.handle(d_html)], vp, |e| Cow::Borrowed(&e.dom.nodes[e.idx].inline));
    let d_par = engine.resolve_tree_parallel(&[doc.handle(d_html)], vp, |e| Cow::Borrowed(&e.dom.nodes[e.idx].inline));
    assert_eq!(d_seq, d_par, "deep document parallel != sequential");

    // Shape 3: Binary tree of depth 9 (511 nodes) testing recursive thread-budget split.
    let mut bin = TestDom::default();
    fn build_bin(dom: &mut TestDom, parent: Option<usize>, depth: usize) -> usize {
        let cls = if depth == 0 { "leaf" } else { "branch" };
        let id = dom.add(parent, "div", None, cls, &[], "");
        if depth > 0 {
            build_bin(dom, Some(id), depth - 1);
            build_bin(dom, Some(id), depth - 1);
        }
        id
    }
    let b_root = build_bin(&mut bin, None, 8);
    let b_seq = engine.resolve_tree_sequential(&[bin.handle(b_root)], vp, |e| Cow::Borrowed(&e.dom.nodes[e.idx].inline));
    let b_par = engine.resolve_tree_parallel(&[bin.handle(b_root)], vp, |e| Cow::Borrowed(&e.dom.nodes[e.idx].inline));
    assert_eq!(b_seq.len(), 511);
    assert_eq!(b_seq, b_par, "binary tree parallel != sequential");

    // Batch API parity on 400 sibling items.
    let parent_style = &w_seq[2].1;
    let bloom = AncestorBloom::from_ancestors(wide.handle(3));
    let reqs: Vec<StyleRequest<'_, El<'_>>> = (3..403)
        .map(|idx| StyleRequest {
            el: wide.handle(idx),
            parent: Some(parent_style),
            inline: &wide.nodes[idx].inline,
            ancestor_bloom: Some(bloom),
        })
        .collect();
    assert!(reqs.len() >= PARALLEL_STYLE_THRESHOLD);
    let batch_par = engine.compute_styles_parallel(&reqs, vp);
    let batch_seq: Vec<ComputedStyle> = reqs
        .iter()
        .map(|r| engine.compute_style(r.el, r.parent, r.inline, vp))
        .collect();
    assert_eq!(batch_seq, batch_par, "batch parallel != sequential");
}

#[test]
fn large_dom_5000_nodes_500_rules_benchmark() {
    // Construct a realistic 5,052-node DOM: html -> body -> 50 sections × 20 cards × 5 nodes.
    let mut dom = TestDom::default();
    let html = dom.add(None, "html", None, "no-js", &[], "");
    let body = dom.add(Some(html), "body", Some("root"), "app theme-light", &[], "");
    let mut leaf_indices = Vec::with_capacity(2000);
    for s in 0..50 {
        let sec = dom.add(
            Some(body),
            "section",
            Some(&format!("sec-{s}")),
            if s % 2 == 0 { "section featured" } else { "section regular" },
            &[("data-section", if s % 5 == 0 { "promo" } else { "feed" })],
            "",
        );
        for c in 0..20 {
            let card = dom.add(
                Some(sec),
                "div",
                None,
                if c % 4 == 0 { "card highlighted" } else { "card" },
                &[("data-kind", if c % 3 == 0 { "media" } else { "text" })],
                "",
            );
            dom.add(Some(card), "header", None, "card-head", &[], "");
            let title = dom.add(Some(card), "h3", None, "card-title", &[], "");
            let body_p = dom.add(Some(card), "p", None, "card-body", &[], "");
            dom.add(Some(card), "span", None, "badge", &[], "");
            if leaf_indices.len() < 2000 {
                leaf_indices.push(title);
                leaf_indices.push(body_p);
            }
        }
    }
    assert_eq!(dom.nodes.len(), 5052);

    // Construct a 500-rule stylesheet with realistic deep descendant/child/attr/pseudo rules.
    let mut css = String::with_capacity(32 * 1024);
    css.push_str(":root { --fg: rgb(22, 26, 32); --accent: rgb(25, 118, 210); font-size: 16px; }\n");
    css.push_str("body.app section.section > div.card { padding: 8px 12px; margin-bottom: 6px; }\n");
    css.push_str("body.app section.featured > div.card.highlighted > h3.card-title { color: var(--accent); font-size: 1.2em; }\n");
    css.push_str("section.section div.card > p.card-body { color: var(--fg); line-height: 1.4; }\n");
    css.push_str("div.card > span.badge { font-size: 12px; opacity: 0.85; }\n");
    css.push_str("[data-section=\"promo\"] > div.card { border-left: 2px solid rgb(25, 118, 210); }\n");
    css.push_str("[data-kind=\"media\"] > h3.card-title { font-weight: 700; }\n");
    for i in 0..493 {
        match i % 5 {
            0 => css.push_str(&format!(
                "main.absent-{i} > article.miss-{i} div.card > p.card-body {{ margin-top: {}px; }}\n",
                (i % 10) + 1
            )),
            1 => css.push_str(&format!(
                "aside#nav-{i} ul.menu-{i} li span.badge {{ padding-right: {}px; }}\n",
                (i % 8) + 1
            )),
            2 => css.push_str(&format!(
                "div.modal-{i} > section.dialog-{i} > h3.card-title {{ letter-spacing: 0.5px; }}\n"
            )),
            3 => css.push_str(&format!(
                "[data-widget=\"w{i}\"] > div.card {{ opacity: 0.9; }}\n"
            )),
            _ => css.push_str(&format!(
                "div.card::before {{ content: \"\"; }}\n"
            )),
        }
    }
    let sheet = parse_stylesheet(&css);
    assert!(sheet.rules.len() >= 500);
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(sheet);
    let vp = vp(1440.0, 900.0);

    // Warm up + verify 100% bit-exact parity across all 5,052 nodes.
    let mut plain_out = Vec::with_capacity(dom.nodes.len());
    resolve_preorder_compute_style(&engine, dom.handle(html), None, vp, &mut plain_out);
    let seq_out = engine.resolve_tree_sequential(&[dom.handle(html)], vp, |e| {
        Cow::Borrowed(&e.dom.nodes[e.idx].inline)
    });
    let par_out = engine.resolve_tree_parallel(&[dom.handle(html)], vp, |e| {
        Cow::Borrowed(&e.dom.nodes[e.idx].inline)
    });
    assert_eq!(plain_out.len(), 5052);
    assert_eq!(plain_out, seq_out, "incremental bloom sequential != plain compute_style");
    assert_eq!(seq_out, par_out, "parallel tree != sequential tree");

    // Measure 3 iterations each for clean timings.
    let iters = 3u32;
    let t0 = Instant::now();
    for _ in 0..iters {
        let mut out = Vec::with_capacity(dom.nodes.len());
        resolve_preorder_compute_style(&engine, dom.handle(html), None, vp, &mut out);
        assert_eq!(out.len(), 5052);
    }
    let plain_ms = t0.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);

    let t1 = Instant::now();
    for _ in 0..iters {
        let out = engine.resolve_tree_sequential(&[dom.handle(html)], vp, |e| {
            Cow::Borrowed(&e.dom.nodes[e.idx].inline)
        });
        assert_eq!(out.len(), 5052);
    }
    let seq_bloom_ms = t1.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);

    let t2 = Instant::now();
    for _ in 0..iters {
        let out = engine.resolve_tree_parallel(&[dom.handle(html)], vp, |e| {
            Cow::Borrowed(&e.dom.nodes[e.idx].inline)
        });
        assert_eq!(out.len(), 5052);
    }
    let par_ms = t2.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);

    // Also benchmark flat batch API on 2,000 elements.
    let sample_parent = &seq_out[3].1;
    let reqs: Vec<StyleRequest<'_, El<'_>>> = leaf_indices
        .iter()
        .map(|&idx| StyleRequest {
            el: dom.handle(idx),
            parent: Some(sample_parent),
            inline: &dom.nodes[idx].inline,
            ancestor_bloom: Some(AncestorBloom::from_ancestors(dom.handle(idx))),
        })
        .collect();
    let t3 = Instant::now();
    for _ in 0..iters {
        let res: Vec<ComputedStyle> = reqs
            .iter()
            .map(|r| engine.compute_style_with_bloom(r.el, r.parent, r.inline, vp, r.ancestor_bloom.unwrap()))
            .collect();
        assert_eq!(res.len(), reqs.len());
    }
    let batch_seq_ms = t3.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);

    let t4 = Instant::now();
    for _ in 0..iters {
        let res = engine.compute_styles_parallel(&reqs, vp);
        assert_eq!(res.len(), reqs.len());
    }
    let batch_par_ms = t4.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);

    let threads = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    // Measure 64-bit AncestorBloom O(1) rejection rate on the 493 non-matching deep descendant rules.
    let sample_leaf_bloom = AncestorBloom::from_ancestors(dom.handle(leaf_indices[0]));
    let mut non_matching_deep = 0usize;
    let mut bloom_rejected = 0usize;
    for i in 0..493 {
        if i % 5 <= 2 {
            let sel_str = match i % 5 {
                0 => format!("main.absent-{i} > article.miss-{i} div.card > p.card-body"),
                1 => format!("aside#nav-{i} ul.menu-{i} li span.badge"),
                _ => format!("div.modal-{i} > section.dialog-{i} > h3.card-title"),
            };
            let sel = parse_selector_str(&sel_str).unwrap();
            let req = AncestorBloom::for_selector(&sel.selectors[0]);
            non_matching_deep += 1;
            if !sample_leaf_bloom.might_contain(req) {
                bloom_rejected += 1;
            }
        }
    }
    let reject_pct = 100.0 * (bloom_rejected as f64) / (non_matching_deep.max(1) as f64);
    assert!(reject_pct >= 90.0, "expected >=90% O(1) bloom rejection, got {reject_pct:.1}%");
    eprintln!(
        "[bench 5052 nodes / 500 rules / {threads} threads] tree plain={plain_ms:.2}ms | tree seq+bloom={seq_bloom_ms:.2}ms | tree parallel={par_ms:.2}ms (speedup {:.2}x vs plain, {:.2}x vs seq+bloom) | batch-2000 seq={batch_seq_ms:.2}ms par={batch_par_ms:.2}ms ({:.2}x) | bloom O(1) reject={bloom_rejected}/{non_matching_deep} ({reject_pct:.1}%)",
        plain_ms / par_ms.max(1e-6),
        seq_bloom_ms / par_ms.max(1e-6),
        batch_seq_ms / batch_par_ms.max(1e-6),
    );
}

#[test]
fn scratch_reuse_matches_fresh_cascade_across_1000_elements() {
    use makepad_web_css::{ContainerScope, Direction, RuleSet, StyleScratch, WritingMode};
    let mut dom = TestDom::default();
    let root = dom.add(None, "section", None, "scope", &[], "");
    let mut e = StyleEngine::new();
    e.add_author_stylesheet(parse_stylesheet(r#"
        @layer base, theme;
        @layer base { .active { font-size: 19px !important } }
        @layer theme { .active { font-size: 11px !important } }
        @scope (.scope) { .active { --dir:rtl; direction:var(--dir); writing-mode:vertical-rl; color:var(--ink) } }
    "#));
    let hints = RuleSet::from_presentational_hints(parse_stylesheet(".hint { opacity: .25 }"));
    let vp = vp(800., 600.);
    let parent = e.compute_style(dom.handle(root), None, &parse_inline_style("--ink:blue"), vp);
    let bloom = AncestorBloom::from_ancestors(dom.handle(root)).with_element(dom.handle(root));
    let mut scratch = StyleScratch::new();
    let inline = parse_inline_style("--ink:red");
    for i in 0..1000 {
        let active = i % 2 == 0;
        let hinted = i % 3 == 0;
        let classes = match (active, hinted) {
            (true, true) => "active active hint", (true, false) => "active",
            (false, true) => "hint", (false, false) => "",
        };
        let idx = dom.add(Some(root), "span", None, classes, &[], "");
        let el = dom.handle(idx);
        let decls = if i % 4 == 0 { inline.as_slice() } else { &[] };
        let compute = |bloom, scratch: &mut StyleScratch| e.compute_style_scoped_cq_bloom_with_scratch(
            el, Some(&parent), decls, vp, Some(&hints), Default::default(), ContainerScope::EMPTY, bloom, scratch);
        let actual = compute(Some(&bloom), &mut scratch);
        assert_eq!(actual, compute(None, &mut StyleScratch::new()), "element {i}");
        assert_eq!(actual.box_style.fx.opacity, if hinted { 0.25 } else { 1.0 }, "hint {i}");
        assert_eq!(actual.inherited.font_size, if active { 19. } else { parent.inherited.font_size });
        assert_eq!(actual.inherited.direction == Direction::Rtl, active);
        assert_eq!(actual.inherited.writing_mode() == WritingMode::VerticalRl, active);
        if active {
            let rgb = if decls.is_empty() { (0, 0, 255) } else { (255, 0, 0) };
            assert_eq!(actual.inherited.color, makepad_web_types::Color::rgb(rgb.0, rgb.1, rgb.2));
        }
    }
}
