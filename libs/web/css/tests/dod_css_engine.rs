#![forbid(unsafe_code)]
//! A Google-like page for the layered custom properties and the single-class bucket match:
//! 300 `:root` variables over 5,000 nodes styled by single-class rules, a one-variable inline
//! override on every tenth node. Checks the variables, the computed margins, paddings and
//! colours they and the combinator rules give, and the map sharing; prints `DOD1_BENCH`
//! timings (reported, never asserted).

use makepad_web_css::tokenizer::serialize;
use makepad_web_css::{
    parse_inline_style, parse_stylesheet, tokenize, AncestorBloom, ComputedStyle, CustomProperties, Declaration,
    LengthOrAuto, LengthPercentage, PseudoState, SelectorElement, StyleEngine, Token, ViewportCtx,
};
use std::collections::HashMap;
use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

const NODES: usize = 5000;
const ROOT_PROPS: usize = 300;
const CLASSES: usize = 200;

/// A heap-shaped tree: the children of `i` are `2i + 1` and `2i + 2`, about 12 levels deep.
#[derive(Clone, Copy)]
struct El<'a> {
    classes: &'a [String],
    i: usize,
}

impl El<'_> {
    fn at(self, i: usize) -> Option<Self> {
        (i < self.classes.len()).then_some(El { i, ..self })
    }
}

impl SelectorElement for El<'_> {
    fn local_name(&self) -> &str {
        if self.i == 0 { "html" } else { ["div", "span", "a", "li", "p"][self.i % 5] }
    }
    fn id(&self) -> Option<&str> { None }
    fn has_class(self, class: &str) -> bool { self.classes[self.i].split_ascii_whitespace().any(|c| c == class) }
    fn attr(&self, name: &str) -> Option<&str> { (name == "class").then(|| self.classes[self.i].as_str()) }
    fn parent_element(self) -> Option<Self> { (self.i > 0).then(|| El { i: (self.i - 1) / 2, ..self }) }
    fn prev_element_sibling(self) -> Option<Self> { (self.i > 0 && self.i % 2 == 0).then(|| El { i: self.i - 1, ..self }) }
    fn next_element_sibling(self) -> Option<Self> { if self.i % 2 == 1 { self.at(self.i + 1) } else { None } }
    fn first_element_child(self) -> Option<Self> { self.at(2 * self.i + 1) }
    fn is_empty(self) -> bool { self.first_element_child().is_none() }
    fn is_root(self) -> bool { self.i == 0 }
    fn pseudo_state(self) -> PseudoState { PseudoState::default() }
}

fn overrides(i: usize) -> bool {
    i % 10 == 5
}

/// Node `i` has class `c{class_of(i)}`: `i * 7 % CLASSES`, except a few nodes placed so the
/// combinator rules match (no linear formula puts `.c9` under `.c2` in this tree): `.c2 > .c9`
/// at node 3, `.c1 .c3` at nodes 10 and 21 (under node 4).
fn class_of(i: usize) -> usize {
    match i {
        1 => 2,
        3 => 9,
        4 => 1,
        10 | 21 => 3,
        _ => i * 7 % CLASSES,
    }
}

fn ancestors(i: usize) -> impl Iterator<Item = usize> {
    std::iter::successors(Some(i), |&n| (n > 0).then(|| (n - 1) / 2)).skip(1)
}

fn px(value: &str) -> f32 {
    value.strip_suffix("px").and_then(|n| n.parse().ok()).unwrap_or_else(|| panic!("{value}: not px"))
}

fn length_px(l: &LengthOrAuto) -> Option<f32> {
    match l {
        LengthOrAuto::Length(LengthPercentage::Px(v)) => Some(*v),
        _ => None,
    }
}

/// The value of `--p{j}` at node `i`: the nearest overriding ancestor-or-self (`1000 + n`px,
/// never a root value), else the root's.
fn expected(i: usize, j: usize) -> String {
    let mut n = i;
    loop {
        if overrides(n) && n % ROOT_PROPS == j {
            return format!("{}px", 1000 + n);
        }
        if n == 0 {
            return format!("{j}px");
        }
        n = (n - 1) / 2;
    }
}

fn style_pass(engine: &StyleEngine, classes: &[String], inline: &[Vec<Declaration>]) -> Vec<ComputedStyle> {
    let vp = ViewportCtx { width: 1280.0, height: 800.0, ..Default::default() };
    let mut styles: Vec<ComputedStyle> = Vec::with_capacity(NODES);
    let mut blooms = vec![AncestorBloom::EMPTY; NODES];
    for i in 0..NODES {
        let el = El { classes, i };
        let parent = (i > 0).then(|| (i - 1) / 2);
        if let Some(p) = parent {
            blooms[i] = blooms[p].with_element(El { classes, i: p });
        }
        let style = engine.compute_style_with_bloom(el, parent.map(|p| &styles[p]), &inline[i], vp, blooms[i]);
        styles.push(style);
    }
    styles
}

#[test]
fn dod1_custom_properties_and_single_class_rules_on_a_google_like_page() {
    let mut css = String::from(":root {");
    for j in 0..ROOT_PROPS {
        css += &format!(" --p{j}: {j}px;");
    }
    css += " }\n";
    for k in 0..CLASSES {
        css += &format!(".c{k} {{ margin-left: var(--p{k}); padding-top: 1px; color: rgb({k}, 0, 0) }}\n");
    }
    for k in 0..13 {
        css += &format!(".x{k} {{ padding-left: var(--p{}) }}\n", k + 100);
    }
    css += ".c1 .c3 { margin-top: 2px }\n.c2 > .c9 { margin-bottom: 3px }\n";
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(parse_stylesheet(&css));

    let classes: Vec<String> = (0..NODES)
        .map(|i| match i {
            0 => String::new(),
            i if i % 3 == 0 => format!("c{} x{}", class_of(i), i % 13),
            i => format!("c{}", class_of(i)),
        })
        .collect();
    let inline: Vec<Vec<Declaration>> = (0..NODES)
        .map(|i| if overrides(i) { parse_inline_style(&format!("--p{}: {}px", i % ROOT_PROPS, 1000 + i)) } else { Vec::new() })
        .collect();

    let mut pass_ms = Vec::new();
    let mut styles = Vec::new();
    for _ in 0..2 {
        let start = Instant::now();
        styles = style_pass(&engine, &classes, &inline);
        pass_ms.push(start.elapsed().as_secs_f64() * 1e3);
    }

    let override_count = (1..NODES).filter(|&i| overrides(i)).count();
    let mut shared = 0;
    for (i, style) in styles.iter().enumerate() {
        let custom = &style.custom_properties;
        assert_eq!(custom.len(), ROOT_PROPS, "node {i}: every root variable, once");
        for j in [i % ROOT_PROPS, class_of(i), 100 + i % 13] {
            let got = custom.get(&format!("--p{j}")).map(|t| serialize(t));
            assert_eq!(got.as_deref(), Some(expected(i, j).as_str()), "node {i}: --p{j}");
        }
        if i > 0 && Arc::ptr_eq(custom, &styles[(i - 1) / 2].custom_properties) {
            shared += 1;
        }
        if i > 0 && overrides(i) {
            assert_ne!(**custom, *styles[(i - 1) / 2].custom_properties, "node {i}: its override differs from the parent");
        }
    }
    assert_eq!(shared, NODES - 1 - override_count, "a node that declares no variable shares its parent's map");

    // The computed values the rules give: `.cN` (margin-left from `--pN`, colour), `.xN`
    // (padding-left from `--p(N + 100)`), `.c1 .c3` (margin-top) and `.c2 > .c9` (margin-bottom).
    let (mut overridden, mut padded, mut descendant, mut child) = (0, 0, 0, 0);
    for (i, style) in styles.iter().enumerate().skip(1) {
        let k = class_of(i);
        let margin_left = px(&expected(i, k));
        overridden += usize::from(margin_left >= 1000.0);
        assert_eq!(length_px(&style.box_style.margin.left), Some(margin_left), "node {i}: .c{k} margin-left: var(--p{k})");
        let c = style.inherited.color;
        assert_eq!((c.r, c.g, c.b, c.a), (k as u8, 0, 0, 255), "node {i}: .c{k} color");
        if i % 3 == 0 {
            let want = px(&expected(i, 100 + i % 13));
            padded += usize::from(want >= 1000.0);
            assert_eq!(style.box_style.padding.left, LengthPercentage::Px(want), "node {i}: .x{} padding-left", i % 13);
        }
        let in_c1 = k == 3 && ancestors(i).any(|n| n > 0 && class_of(n) == 1);
        descendant += usize::from(in_c1);
        let margin_top = length_px(&style.box_style.margin.top);
        assert_eq!(margin_top == Some(2.0), in_c1, "node {i}: .c1 .c3 margin-top ({margin_top:?})");
        let under_c2 = k == 9 && class_of((i - 1) / 2) == 2;
        child += usize::from(under_c2);
        let margin_bottom = length_px(&style.box_style.margin.bottom);
        assert_eq!(margin_bottom == Some(3.0), under_c2, "node {i}: .c2 > .c9 margin-bottom ({margin_bottom:?})");
    }
    assert!(overridden > 0 && padded > 0, "some margin-left ({overridden}) and padding-left ({padded}) read an overridden variable");
    assert!(descendant >= 2 && child >= 1, "the combinator rules match ({descendant} descendant, {child} child)");

    // The per-override cost the layers replace: a copy of the 300-entry map.
    let root = Arc::clone(&styles[0].custom_properties);
    let plain: HashMap<String, Arc<Vec<Token>>> = root.iter().map(|(k, v)| (k.to_string(), Arc::clone(v))).collect();
    let value = Arc::new(tokenize("1px"));
    let start = Instant::now();
    for i in 0..500 {
        let name: Arc<str> = Arc::from(format!("--p{}", i % ROOT_PROPS));
        black_box(CustomProperties::from_parent(Arc::clone(&root), vec![(name, Some(Arc::clone(&value)))]));
    }
    let layer_us = start.elapsed().as_secs_f64() * 1e6;
    let start = Instant::now();
    for i in 0..500 {
        let mut copy = plain.clone();
        copy.insert(format!("--p{}", i % ROOT_PROPS), Arc::clone(&value));
        black_box(copy);
    }
    let clone_us = start.elapsed().as_secs_f64() * 1e6;

    let best = pass_ms.iter().copied().fold(f64::INFINITY, f64::min);
    println!(
        "DOD1_BENCH nodes={NODES} root_props={ROOT_PROPS} class_rules={CLASSES} overrides={override_count} shared_custom={shared} \
         pass_ms={:.2},{:.2} best_ms={best:.2} per_node_us={:.2} layer_500_us={layer_us:.1} hashmap_clone_500_us={clone_us:.1}",
        pass_ms[0], pass_ms[1], best * 1e3 / NODES as f64,
    );
}
