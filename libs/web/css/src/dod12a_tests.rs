#![forbid(unsafe_code)]
//! Token-free prepared declarations against the token cascade, the user-agent rule index shared
//! by every engine, and the sibling-position cache for `:nth-*` and `:*-of-type`.

use crate::engine::Origin;
use crate::nth_cache::NthIndexCache;
use crate::prepared_fast::TOKENS_ONLY;
use crate::shorthand::{prepare_block, trim, Block, Prepared};
use crate::tokenizer::serialize;
use crate::{
    parse_inline_style, parse_selector_str, parse_stylesheet, ComputedStyle, ContainerScope, Declaration, PseudoState,
    SelectorElement, ShadowStyleCtx, StyleEngine, StyleScratch, ViewportCtx,
};
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::Arc;

struct Node {
    tag: &'static str,
    class: Option<&'static str>,
    modal: bool,
    parent: Option<usize>,
    children: Vec<usize>,
    /// Position among the parent's children.
    index: usize,
}

/// A document whose elements count the sibling steps matching takes, and report
/// `nth_cache_keys` while `keyed` is set: node and parent indices offset by `key_base`, so
/// documents with different bases have disjoint key spaces. `stray` (when nonzero) names a node
/// that claims another parent's list, breaking the keys' contract.
#[derive(Default)]
struct Tree {
    nodes: Vec<Node>,
    key_base: u64,
    steps: AtomicUsize,
    keyed: AtomicBool,
    generation: AtomicU64,
    stray: AtomicUsize,
}

impl Tree {
    fn add(&mut self, parent: Option<usize>, tag: &'static str, class: Option<&'static str>) -> usize {
        let at = self.nodes.len();
        let index = parent.map_or(0, |p| self.nodes[p].children.len());
        self.nodes.push(Node { tag, class, modal: false, parent, children: Vec::new(), index });
        if let Some(p) = parent {
            self.nodes[p].children.push(at);
        }
        at
    }

    fn el(&self, at: usize) -> El<'_> {
        El { tree: self, at }
    }

    /// The sibling steps taken since the last call.
    fn take_steps(&self) -> usize {
        self.steps.swap(0, Relaxed)
    }

    fn set_keyed(&self, keyed: bool) {
        self.keyed.store(keyed, Relaxed);
    }

    /// Moves the last child of `parent` to the front.
    fn rotate(&mut self, parent: usize) {
        self.nodes[parent].children.rotate_right(1);
        for (i, c) in self.nodes[parent].children.clone().into_iter().enumerate() {
            self.nodes[c].index = i;
        }
    }

    /// Every element in document order.
    fn preorder(&self) -> Vec<usize> {
        let mut out = Vec::new();
        let mut stack = vec![0];
        while let Some(at) = stack.pop() {
            out.push(at);
            stack.extend(self.nodes[at].children.iter().rev());
        }
        out
    }
}

#[derive(Clone, Copy)]
struct El<'a> {
    tree: &'a Tree,
    at: usize,
}

impl<'a> El<'a> {
    fn node(&self) -> &'a Node {
        &self.tree.nodes[self.at]
    }

    fn sibling(self, forward: bool) -> Option<Self> {
        self.tree.steps.fetch_add(1, Relaxed);
        let node = self.node();
        let index = if forward { node.index + 1 } else { node.index.checked_sub(1)? };
        let at = *self.tree.nodes[node.parent?].children.get(index)?;
        Some(El { tree: self.tree, at })
    }
}

impl SelectorElement for El<'_> {
    fn local_name(&self) -> &str { self.node().tag }
    fn id(&self) -> Option<&str> { None }
    fn has_class(self, class: &str) -> bool { self.node().class.is_some_and(|c| c.split_ascii_whitespace().any(|x| x == class)) }
    fn attr(&self, name: &str) -> Option<&str> { (name == "class").then_some(self.node().class).flatten() }
    fn parent_element(self) -> Option<Self> { self.node().parent.map(|at| El { tree: self.tree, at }) }
    fn prev_element_sibling(self) -> Option<Self> { self.sibling(false) }
    fn next_element_sibling(self) -> Option<Self> { self.sibling(true) }
    fn first_element_child(self) -> Option<Self> { self.node().children.first().map(|&at| El { tree: self.tree, at }) }
    fn is_empty(self) -> bool { self.node().children.is_empty() }
    fn is_root(self) -> bool { self.node().parent.is_none() }
    fn pseudo_state(self) -> PseudoState { PseudoState::default() }
    fn is_modal(self) -> bool { self.node().modal }
    fn nth_cache_keys(self) -> Option<(u64, u64, u64)> {
        let base = self.tree.key_base;
        let mut parent = self.node().parent.map_or(base + u64::from(u32::MAX), |p| base + p as u64);
        if self.at != 0 && self.at == self.tree.stray.load(Relaxed) {
            parent += 1;
        }
        self.tree.keyed.load(Relaxed).then(|| (base + self.at as u64, parent, self.tree.generation.load(Relaxed)))
    }
}

/// Runs `f` with every longhand prepared as tokens, as before token-free declarations.
fn tokens_only<T>(f: impl FnOnce() -> T) -> T {
    TOKENS_ONLY.with(|c| c.set(true));
    let out = f();
    TOKENS_ONLY.with(|c| c.set(false));
    out
}

/// An engine with `sheet` (and the user-agent sheet) prepared the fast way, and one with
/// everything kept as tokens.
fn engines(sheet: &str) -> (StyleEngine, StyleEngine) {
    let _ = crate::ua::ua_rules();
    let mut fast = StyleEngine::new();
    fast.add_author_stylesheet(parse_stylesheet(sheet));
    let tokens = tokens_only(|| {
        let mut e = StyleEngine::new();
        e.rules = StyleEngine::index_ua_sheet();
        e.add_author_stylesheet(parse_stylesheet(sheet));
        e
    });
    (fast, tokens)
}

fn token_free(p: &Prepared) -> bool {
    matches!(p, Prepared::Color(..) | Prepared::CssWide(..) | Prepared::Fast(..))
}

/// Token-free declarations and all declarations of each distinct block of `rules` from `origin`.
fn token_free_share<'a>(rules: impl Iterator<Item = &'a crate::engine::Rule>) -> (usize, usize) {
    let mut seen = HashSet::new();
    let (mut free, mut all) = (0, 0);
    for rule in rules {
        if seen.insert(Arc::as_ptr(&rule.block)) {
            let block: &Block = &rule.block;
            for p in block.normal.iter().chain(&block.important) {
                free += usize::from(token_free(p));
                all += 1;
            }
        }
    }
    (free, all)
}

/// Every keyword, length, number and colour the fast path keeps, and the CSS-wide keywords.
const FAST: &[&str] = &[
    "display: none", "display: contents", "display: block", "display: flow", "display: inline", "display: inline-block",
    "display: flow-root", "display: flex", "display: -webkit-flex", "display: inline-flex", "display: -webkit-inline-flex",
    "display: grid", "display: inline-grid", "display: table", "display: inline-table", "display: table-row-group",
    "display: table-header-group", "display: table-footer-group", "display: table-row", "display: table-cell",
    "display: table-caption", "display: table-column", "display: table-column-group", "display: list-item",
    "position: static", "position: relative", "position: absolute", "position: fixed", "position: sticky",
    "position: -webkit-sticky", "box-sizing: content-box", "box-sizing: border-box", "overflow-x: visible",
    "overflow-x: hidden", "overflow-y: scroll", "overflow-y: auto", "overflow: overlay", "overflow: clip", "overflow: hidden auto",
    "visibility: visible", "visibility: hidden", "visibility: collapse", "float: none", "float: left", "float: right",
    "clear: none", "clear: left", "clear: right", "clear: both", "text-align: start", "text-align: end", "text-align: left",
    "text-align: right", "text-align: center", "text-align: justify", "text-align: -webkit-center", "text-align: -moz-center",
    "text-align: -webkit-left", "text-align: -webkit-right", "flex-direction: row", "flex-direction: row-reverse",
    "flex-direction: column", "flex-direction: column-reverse", "flex-wrap: nowrap", "flex-wrap: wrap", "flex-wrap: wrap-reverse",
    "pointer-events: auto", "pointer-events: none", "pointer-events: visiblepainted", "pointer-events: visiblefill",
    "pointer-events: visiblestroke", "pointer-events: visible", "pointer-events: painted", "pointer-events: fill",
    "pointer-events: stroke", "pointer-events: all", "pointer-events: bounding-box", "font-style: normal", "font-style: italic",
    "font-weight: normal", "font-weight: bold", "font-weight: 1", "font-weight: 450.5", "font-weight: 1000", "opacity: 0",
    "opacity: 0.5", "opacity: 1.5", "opacity: -2", "opacity: 40%", "opacity: 250%", "z-index: auto", "z-index: 0",
    "z-index: -3", "z-index: 2147483646", "z-index: 2147483647", "z-index: 99999999999", "order: 0", "order: -1", "order: 7",
    "border-top-style: none", "border-right-style: hidden", "border-bottom-style: solid", "border-left-style: dashed",
    "border-top-style: dotted", "border-right-style: double", "border-bottom-style: groove", "border-left-style: ridge",
    "border-top-style: inset", "border-right-style: outset", "border-style: solid none", "width: auto", "width: 0", "width: 10px",
    "width: 12.5px", "width: 50%", "width: stretch", "width: -webkit-fill-available", "width: min-content",
    "width: max-content", "width: fit-content", "height: 0px", "min-width: 0", "min-height: 30%", "max-width: none",
    "max-height: 100px", "max-width: min-content", "flex-basis: content", "flex-basis: auto", "flex-basis: 0", "flex-basis: 25%",
    "margin-top: auto", "margin-right: 0", "margin-bottom: -10px", "margin-left: 5%", "margin: 0 auto", "margin: -1.5px -2%",
    "padding-top: 0", "padding-right: 4px", "padding-bottom: 10%", "padding: 1px 2px 3px 4px", "top: auto", "right: -4px",
    "bottom: 0", "left: 50%", "inset: 0", "border-top-width: thin", "border-right-width: medium", "border-bottom-width: thick",
    "border-left-width: 0", "border-top-width: 2.5px", "border-width: 0 3px", "row-gap: normal", "row-gap: 0", "column-gap: 8px",
    "column-gap: 10%", "gap: normal 4px", "flex-grow: 0", "flex-grow: 2.5", "flex-shrink: 1", "flex: 1 1 0", "flex: none",
    "white-space-collapse: collapse", "white-space-collapse: preserve", "white-space-collapse: discard",
    "white-space-collapse: preserve-breaks", "white-space-collapse: break-spaces", "text-wrap-mode: wrap",
    "text-wrap-mode: nowrap", "color: red", "color: #0a0", "color: #00AA00", "color: #0a08", "color: #00aA0080",
    "color: transparent", "color: White", "color: canvastext", "color: LinkText", "color: menu", "background-color: #FFF",
    "background-color: Canvas", "background-color: transparent", "border-top-color: blue", "border-color: #123456 red",
    "color: initial", "color: inherit", "color: unset", "color: revert", "color: revert-layer", "color: revert-rule",
    "display: inherit", "width: initial", "margin-top: inherit", "direction: inherit", "direction: initial",
    "writing-mode: inherit", "writing-mode: revert", "direction: revert-layer", "font-size: inherit", "box-shadow: inherit",
    "box-shadow: initial", "transition-behavior: inherit", "animation-composition: unset", "text-align: inherit",
    "flex-wrap: inherit", "font-style: inherit", "white-space-collapse: inherit", "background-color: inherit",
    "border-top-color: inherit", "overlay: inherit", "visibility: revert-rule", "all: unset", "all: inherit", "margin: inherit",
];

/// Values that keep (some of) their tokens: context, functions, case and sign the fast path declines.
const MIXED: &[&str] = &[
    "width: 1em", "width: 2rem", "width: 10vw", "width: calc(10px + 5%)", "width: -5px", "width: +5px", "margin-top: -0px",
    "margin-top: 1PX", "color: currentcolor", "color: light-dark(red, blue)", "display: -webkit-box", "display: Block",
    "display: block flow", "display: inline list-item", "float: inline-start", "clear: inline-end", "text-align: match-parent",
    "text-align: justify-all", "font-weight: bolder", "font-weight: lighter", "z-index: 1.5", "order: 2.5", "opacity: calc(1 / 2)",
    "color: INHERIT", "direction: rtl", "writing-mode: vertical-lr", "overlay: auto", "overlay: none", "border: 1px solid",
    "flex: 1", "white-space: nowrap", "white-space: pre", "white-space-trim: discard-before", "font-style: oblique 20deg",
    "flex-wrap: balance", "width: calc-size(auto, size)", "width: var(--w, 3px)", "margin-inline-start: 10px",
    "align-items: center", "justify-content: left", "padding: 1em 2%", "row-gap: calc(5px)",
];

/// Ext state the fast path must clear exactly as the token path does.
const PRE: &str = "display: -webkit-box; float: inline-start; clear: inline-end; text-align: justify-all; \
    font-style: oblique 10deg; flex-wrap: balance; width: calc-size(auto, size); height: calc-size(max-content, size); \
    flex-basis: calc-size(auto, size); white-space-collapse: preserve; text-wrap-mode: nowrap; border-top-color: currentcolor";
const PARENT: &str = "color: rgb(10, 20, 30); direction: rtl; writing-mode: vertical-rl; font-weight: 900; \
    font-style: oblique 20deg; text-align: justify-all; visibility: hidden; pointer-events: none; white-space: pre; \
    box-shadow: 1px 2px oklch(0.5 0.1 200); transition-behavior: allow-discrete; column-gap: 5px; display: -webkit-box; \
    flex-wrap: balance; width: calc-size(auto, size); border-top-color: currentcolor; background-color: color(display-p3 1 0 0)";

const SEARCH_PAGE: &str = r#"
@layer reset, base, theme;
@layer reset { *, *::before, *::after { box-sizing: border-box; margin: 0; padding: 0 } }
@layer base { body { font-family: Arial, sans-serif; font-size: 14px; line-height: 1.58; color: #202124; background-color: #fff }
  a { color: #1a0dab; text-decoration: none } }
@layer theme { .ft a, .ft p { color: revert-layer } }
:root { --bg: #f8f9fa; --gap: 12px; --radius: 8px }
.hdr { display: flex; position: sticky; top: 0; z-index: 126; align-items: center; height: 60px; padding: 0 20px;
  background: #FFF; border-bottom: 1px solid #ebebeb; box-shadow: 0 1px 6px rgba(32, 33, 36, .28) }
.logo { display: inline-block; width: 92px; height: 30px; margin-right: 32px; flex-shrink: 0 }
.search { display: flex; flex: 1 1 auto; max-width: 692px; min-height: 44px; border: 1px solid #dfe1e5; border-radius: 24px;
  overflow: hidden }
.q { flex-grow: 1; width: 100%; border-width: 0; border-style: none; outline: none; font-size: 16px;
  background-color: transparent; padding: 0 14px }
.main { display: block; position: relative; max-width: 652px; margin: 0 0 0 180px; padding-top: 20px; min-width: 0 }
.results { display: flex; flex-direction: column; row-gap: var(--gap); list-style-type: none }
.result { display: block; position: relative; margin-bottom: 30px; padding: 0; line-height: 1.58; text-align: left;
  visibility: visible; opacity: 1; float: none; clear: both }
.result:nth-child(odd) { border-left-width: 0; border-left-style: solid; border-left-color: transparent }
.result:nth-last-child(2) { margin-bottom: 0 }
.title { display: inline-block; font-size: 20px; line-height: 1.3; font-weight: normal; margin-bottom: 3px; padding-top: 5px;
  color: #1A0DAB; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; max-width: 100% }
.url { display: block; font-style: normal; font-size: 14px; color: #006621; white-space: nowrap; overflow-x: hidden }
.snippet { display: -webkit-box; -webkit-line-clamp: 2; -webkit-box-orient: vertical; overflow: hidden; color: #4d5156;
  word-wrap: break-word; max-width: 48em }
.ft { position: absolute; bottom: 0; left: 0; right: 0; width: 100%; height: auto; padding: 15px 30px; background: #f2f2f2;
  border-top: 1px solid #dadce0; text-align: center; font-size: 14px }
.ft p { display: inline-block; margin: 0 13px; color: #70757a; pointer-events: auto; cursor: pointer }
.ft p:first-of-type { margin-left: 0 }
.ft p:last-of-type { margin-right: 0 !important; display: revert }
.hidden { display: none !important }
dialog { inset: 0; z-index: 1000; width: fit-content; height: fit-content; margin: auto; border: none; padding: 1em;
  color: CanvasText; background-color: Canvas }
@media (max-width: 800px) { .main { margin-left: 16px; padding-left: 0; padding-right: 0 } .hdr { padding: 0 10px; flex-wrap: wrap } }
@media (prefers-color-scheme: dark) { body { color: #e8eaed; background-color: #202124 } }
.grid { display: grid; grid-template-columns: repeat(3, 1fr); column-gap: 16px; row-gap: normal; justify-content: space-between;
  align-items: start }
.btn { display: inline-flex; align-items: center; justify-content: center; min-width: 88px; height: 36px; padding: 0 16px;
  border: 0; border-radius: 4px; font-weight: 500; font-size: .875rem; letter-spacing: .0892857143em; text-transform: uppercase;
  color: #fff; background-color: #1a73e8; transition: background-color .2s; user-select: none; position: relative;
  overflow: visible; vertical-align: middle; flex-shrink: 0; order: 0 }
.chip { display: inline-flex; box-sizing: border-box; height: 32px; padding: 0 12px; border: 1px solid #DADCE0;
  border-radius: 16px; margin: 0 8px 0 0; white-space: nowrap; flex: none; font-style: italic; visibility: inherit;
  direction: inherit; color: inherit }
.chip:last-child { direction: rtl; margin-inline-start: 4px }
.reset { all: unset; display: revert }
"#;

/// html > body > header, main (results, grid), modal dialog, footer.
fn search_tree() -> Tree {
    let mut t = Tree::default();
    let html = t.add(None, "html", None);
    let body = t.add(Some(html), "body", None);
    let hdr = t.add(Some(body), "header", Some("hdr"));
    t.add(Some(hdr), "a", Some("logo"));
    let form = t.add(Some(hdr), "form", Some("search"));
    t.add(Some(form), "input", Some("q"));
    let main = t.add(Some(body), "div", Some("main"));
    let results = t.add(Some(main), "ul", Some("results"));
    for _ in 0..6 {
        let li = t.add(Some(results), "li", Some("result"));
        t.add(Some(li), "a", Some("title"));
        t.add(Some(li), "cite", Some("url"));
        t.add(Some(li), "span", Some("snippet"));
    }
    let grid = t.add(Some(main), "div", Some("grid"));
    for class in ["btn", "btn hidden", "btn", "chip", "chip", "reset"] {
        t.add(Some(grid), if class == "reset" { "span" } else { "button" }, Some(class));
    }
    let dialog = t.add(Some(body), "dialog", None);
    t.nodes[dialog].modal = true;
    let ft = t.add(Some(body), "footer", Some("ft"));
    for _ in 0..3 {
        t.add(Some(ft), "p", None);
    }
    t
}

/// Each element's style in document order, every parent computed first.
fn style_tree(engine: &StyleEngine, tree: &Tree, vp: ViewportCtx) -> Vec<ComputedStyle> {
    let order = tree.preorder();
    let mut styles: Vec<Option<ComputedStyle>> = vec![None; tree.nodes.len()];
    for &at in &order {
        let parent = tree.nodes[at].parent.and_then(|p| styles[p].as_ref());
        let style = engine.compute_style(tree.el(at), parent, &[], vp);
        styles[at] = Some(style);
    }
    order.into_iter().map(|at| styles[at].take().unwrap_or_default()).collect()
}

#[test]
fn prepared_fast_values_match_token_cascade_and_drop_tokens() {
    let size = std::mem::size_of::<Prepared>();
    eprintln!("size_of::<Prepared>() = {size} bytes (40 before: String + Arc + Option<Arc> in `Custom`)");
    assert!(size <= 24, "Prepared is {size} bytes");

    // Each fast case keeps no tokens and serializes back to its tokens; the mixed ones keep some.
    for case in FAST {
        let fast = prepare_block(&parse_inline_style(case));
        let tokens = tokens_only(|| prepare_block(&parse_inline_style(case)));
        assert!(!fast.normal.is_empty(), "{case} parses");
        assert_eq!(fast.normal.len(), tokens.normal.len(), "{case}: the same longhands");
        for (f, t) in fast.normal.iter().zip(&tokens.normal) {
            assert!(token_free(f) && f.tokens().is_empty(), "{case} keeps no tokens");
            assert_eq!(f.serialize_value(), serialize(trim(t.tokens())), "{case}: DevTools text");
        }
        assert_eq!(fast.flags, tokens.flags, "{case}: block flags");
    }
    for case in MIXED {
        let fast = prepare_block(&parse_inline_style(case));
        let tokens = tokens_only(|| prepare_block(&parse_inline_style(case)));
        // A shorthand may set some longhands the fast way (`white-space: pre`); a longhand keeps its tokens.
        assert!(fast.normal.len() > 1 || !token_free(&fast.normal[0]), "{case} keeps tokens");
        assert_eq!(fast.flags, tokens.flags, "{case}: block flags");
        for (f, t) in fast.normal.iter().zip(&tokens.normal) {
            assert_eq!(f.serialize_value(), serialize(trim(t.tokens())), "{case}: DevTools text");
        }
    }

    // Every case, normal and `!important`, over three element states: a root with nothing set,
    // and a child of a parent with ext-backed, right-to-left, vertical values (light and dark)
    // that carries ext state of its own for the fast path to clear.
    let (fast, tokens) = engines("");
    let mut tree = Tree::default();
    let html = tree.add(None, "html", None);
    let div = tree.add(Some(html), "div", None);
    let (html, div) = (tree.el(html), tree.el(div));
    let dark_parent = format!("{PARENT}; color-scheme: dark");
    let setups = [(None, "", false), (Some(PARENT), PRE, false), (Some(dark_parent.as_str()), PRE, true)];
    for (setup, (parent_css, pre, dark)) in setups.into_iter().enumerate() {
        let vp = ViewportCtx { dark_mode: dark, ..Default::default() };
        let parents = parent_css.map(|css| {
            let decls = parse_inline_style(css);
            (fast.compute_style(html, None, &decls, vp), tokens_only(|| tokens.compute_style(html, None, &decls, vp)))
        });
        if let Some((f, t)) = &parents {
            assert!(f == t, "setup {setup}: parent styles agree");
        }
        for case in FAST.iter().chain(MIXED) {
            let mut variants = vec![format!("{pre}; {case}")];
            if setup == 0 {
                variants.push(format!("{case} !important; all: initial"));
            }
            for css in variants {
                let decls = parse_inline_style(&css);
                let f = fast.compute_style(div, parents.as_ref().map(|p| &p.0), &decls, vp);
                let t = tokens_only(|| tokens.compute_style(div, parents.as_ref().map(|p| &p.1), &decls, vp));
                assert!(f == t, "setup {setup}: `{css}` computes as its tokens do");
            }
        }
    }

    // A search results page: layers with `revert-layer`, `revert`, `!important`, media, `var()`,
    // `:nth-*`, system colours in a modal dialog's UA `overlay: auto`, light and dark, wide and narrow.
    let (fast, tokens) = engines(SEARCH_PAGE);
    let tree = search_tree();
    for vp in [ViewportCtx::default(), ViewportCtx { width: 700.0, dark_mode: true, ..Default::default() }] {
        let f = style_tree(&fast, &tree, vp);
        let t = tokens_only(|| style_tree(&tokens, &tree, vp));
        for (i, (f, t)) in f.iter().zip(&t).enumerate() {
            assert!(f == t, "search page element {i} ({}) at {vp:?}", tree.nodes[tree.preorder()[i]].tag);
        }
        for at in tree.preorder() {
            let inspect = |e: &StyleEngine| e.inspect_matched_rules(tree.el(at), &[], vp, None, ShadowStyleCtx::default(), ContainerScope::EMPTY);
            assert_eq!(inspect(&fast), tokens_only(|| inspect(&tokens)), "DevTools rules of {}", tree.nodes[at].tag);
        }
    }

    let (ua_free, ua_all) = token_free_share(crate::ua::ua_rules().rules.iter());
    let (page_free, page_all) = token_free_share(fast.rules.rules.iter().filter(|r| r.origin == Origin::Author));
    let pct = |free: usize, all: usize| 100.0 * free as f64 / all.max(1) as f64;
    eprintln!("token-free declarations: UA sheet {ua_free}/{ua_all} ({:.1}%), search page {page_free}/{page_all} ({:.1}%)",
        pct(ua_free, ua_all), pct(page_free, page_all));
    assert!(pct(ua_free, ua_all) >= 50.0 && pct(page_free, page_all) >= 50.0, "most declarations keep no tokens");
}

/// html > body > h1, p, ul > li, table > tr > td, modal dialog, a.
fn ua_tree() -> Tree {
    let mut t = Tree::default();
    let html = t.add(None, "html", None);
    let body = t.add(Some(html), "body", None);
    for tag in ["h1", "p", "a", "b", "pre"] {
        t.add(Some(body), tag, None);
    }
    let ul = t.add(Some(body), "ul", None);
    t.add(Some(ul), "li", None);
    let table = t.add(Some(body), "table", None);
    let tr = t.add(Some(table), "tr", None);
    t.add(Some(tr), "td", None);
    let dialog = t.add(Some(body), "dialog", None);
    t.nodes[dialog].modal = true;
    t
}

#[test]
fn ua_stylesheet_parsed_once_and_shares_blocks() {
    let template = crate::ua::ua_rules();
    let mut engines: Vec<StyleEngine> = (0..3).map(|_| StyleEngine::new()).collect();
    let block_ptrs = |rules: &crate::RuleSet| rules.rules.iter().map(|r| Arc::as_ptr(&r.block) as usize).collect::<Vec<_>>();
    let other_thread = std::thread::spawn(move || block_ptrs(&StyleEngine::new().rules)).join().expect("engine on another thread");
    assert!(template.len() > 100, "the UA sheet has its rules");
    assert_eq!(crate::ua::UA_TEMPLATE_BUILDS.load(std::sync::atomic::Ordering::Relaxed), 1, "parsed once per process");
    assert_eq!(other_thread, block_ptrs(template), "another thread's engine shares the same blocks");
    for (k, e) in engines.iter().enumerate() {
        assert_eq!(e.rules.len(), template.len(), "engine {k}: every UA rule");
        for (i, (r, t)) in e.rules.rules.iter().zip(&template.rules).enumerate() {
            assert!(Arc::ptr_eq(&r.block, &t.block), "engine {k} rule {i}: shared block");
            assert!(r.selector == t.selector && r.order == t.order && r.origin == Origin::UserAgent, "engine {k} rule {i}");
        }
        assert_eq!(e.rules.rules_hot.len(), template.rules_hot.len(), "engine {k}: hot rows");
    }
    assert!(Arc::strong_count(&template.rules[0].block) > engines.len(), "each engine holds the template's block");

    // The same styles as an index built from a fresh parse of the sheet.
    let mut fresh = StyleEngine::new();
    fresh.rules = StyleEngine::index_ua_sheet();
    assert!(!Arc::ptr_eq(&fresh.rules.rules[0].block, &template.rules[0].block), "a fresh parse owns its blocks");
    let tree = ua_tree();
    let vp = ViewportCtx::default();
    let baseline = style_tree(&fresh, &tree, vp);
    for e in &engines {
        assert!(style_tree(e, &tree, vp) == baseline, "shared index styles as a fresh parse");
    }

    // An engine's author sheets, hints and reset touch neither the template nor other engines.
    engines[0].add_author_stylesheet(parse_stylesheet("h1 { color: red; display: inline } li { display: block } * { margin: 3px }"));
    engines[0].set_presentational_hints(parse_stylesheet("td { width: 5px }"));
    assert!(style_tree(&engines[0], &tree, vp) != baseline, "the author sheet applies");
    assert_eq!(template.len(), engines[1].rules.len(), "the template keeps only UA rules");
    assert!(style_tree(&engines[1], &tree, vp) == baseline, "other engines are untouched");
    engines[0].clear_author_sheets();
    assert_eq!(block_ptrs(&engines[0].rules), block_ptrs(template), "a reset engine shares the template again");
    assert!(style_tree(&engines[0], &tree, vp) == baseline, "and styles as before");

    // What sharing saves, interleaved: an engine from the shared index against parsing and
    // indexing the sheet again. Logged, not asserted: timings are no test.
    let (mut shared, mut parsed, rounds) = (std::time::Duration::ZERO, std::time::Duration::ZERO, 8u32);
    for _ in 0..rounds {
        let start = std::time::Instant::now();
        drop(std::hint::black_box(StyleEngine::new()));
        shared += start.elapsed();
        let start = std::time::Instant::now();
        drop(std::hint::black_box(StyleEngine::index_ua_sheet()));
        parsed += start.elapsed();
    }
    eprintln!("StyleEngine::new() from the shared UA index {:?}, a fresh UA parse and index {:?}: {:.0}x faster",
        shared / rounds, parsed / rounds, parsed.as_secs_f64() / shared.as_secs_f64().max(1e-9));
}

/// `lists` lists of `len` children under body, every third a `p`, the others `li`; and the lists.
fn list_tree(lists: usize, len: usize, key_base: u64) -> (Tree, Vec<usize>) {
    let mut t = Tree { key_base, ..Tree::default() };
    let html = t.add(None, "html", None);
    let body = t.add(Some(html), "body", None);
    let parents = (0..lists).map(|_| {
        let list = t.add(Some(body), "ul", None);
        for i in 0..len {
            t.add(Some(list), if i % 3 == 2 { "p" } else { "li" }, None);
        }
        list
    }).collect();
    (t, parents)
}

const NTH_SHEET: &str = "li:nth-child(3n+1) { z-index: 1 } :nth-last-child(2) { order: 2 }
    li:nth-of-type(2n) { flex-grow: 3 } p:nth-last-of-type(3) { opacity: 0.5 } li:first-of-type, li:last-of-type { flex-shrink: 4 }";

fn no_inline(_: El<'_>) -> Cow<'static, [Declaration]> {
    Cow::Borrowed(&[])
}

#[test]
fn nth_index_cache_accelerates_siblings_and_isolates_parents() {
    let mut tree = Tree::default();
    let html = tree.add(None, "html", None);
    let body = tree.add(Some(html), "body", None);
    let a = tree.add(Some(body), "ul", None);
    for i in 0..200 {
        tree.add(Some(a), if i % 3 == 2 { "p" } else { "li" }, None);
    }
    let b = tree.add(Some(body), "ol", None);
    for i in 0..50 {
        tree.add(Some(b), if i == 7 { "P" } else { "li" }, None);
    }
    let siblings = 250;
    let selectors = ["li:nth-child(3n+1)", ":nth-last-child(2)", "li:nth-of-type(2n)", "p:nth-last-of-type(3)",
        "li:first-of-type", "li:last-of-type", "p:only-of-type", "li:nth-child(odd):nth-last-child(-n+100)"];
    let selectors: Vec<_> = selectors.iter().map(|s| parse_selector_str(s).expect("selector").selectors.remove(0)).collect();
    let run = |tree: &Tree, mut cache: Option<&mut NthIndexCache>| {
        tree.take_steps();
        let mut out = Vec::new();
        for s in &selectors {
            for list in [a, b] {
                for &c in &tree.nodes[list].children {
                    out.push(s.matches_in_scope_cached(tree.el(c), None, cache.as_deref_mut()));
                }
            }
        }
        (out, tree.take_steps())
    };

    let (direct, direct_steps) = run(&tree, None);
    tree.set_keyed(true);
    let (uncached, keyed_steps) = run(&tree, None);
    assert_eq!((&uncached, keyed_steps), (&direct, direct_steps), "keys alone change nothing");
    let mut cache = NthIndexCache::default();
    let (cached, cold_steps) = run(&tree, Some(&mut cache));
    assert_eq!(cached, direct, "cached positions match walking");
    let (warm, warm_steps) = run(&tree, Some(&mut cache));
    assert_eq!(warm, direct);
    eprintln!("sibling steps for {} selectors over {siblings} siblings: walking {direct_steps}, cached cold {cold_steps}, warm {warm_steps}",
        selectors.len());
    assert!(cold_steps <= 16 * siblings, "O(n) to record each list once: {cold_steps}");
    assert!(direct_steps >= 20 * cold_steps, "O(n²) walking against O(n): {direct_steps} vs {cold_steps}");
    assert_eq!(warm_steps, 0, "O(1) per sibling once recorded");
    assert_eq!(cache.live_lists(), 2, "one list per parent");

    // `of S` counts its matches by walking, matching the siblings without the cache; a lone long
    // walk records nothing.
    let of = parse_selector_str(":nth-child(2 of li:nth-child(3n))").expect("selector").selectors.remove(0);
    for &c in &tree.nodes[a].children {
        let el = tree.el(c);
        assert_eq!(of.matches_in_scope_cached(el, None, Some(&mut cache)), of.matches(el), "of S");
    }
    let mut lone = NthIndexCache::default();
    let last = tree.el(*tree.nodes[a].children.last().expect("children"));
    assert_eq!(selectors[2].matches_in_scope_cached(last, None, Some(&mut lone)), selectors[2].matches(last));
    assert_eq!(lone.live_lists(), 0, "one long walk builds no table");

    // A parent's list never answers for another's, in either order.
    let mut isolated = NthIndexCache::default();
    for list in [b, a, b] {
        for &c in &tree.nodes[list].children {
            for s in &selectors {
                assert_eq!(s.matches_in_scope_cached(tree.el(c), None, Some(&mut isolated)), s.matches(tree.el(c)));
            }
        }
    }

    // A sibling claiming another parent's list breaks the keys' contract: that list is refused
    // and walked, the consistent one recorded.
    tree.stray.store(tree.nodes[a].children[100], Relaxed);
    let mut strays = NthIndexCache::default();
    assert_eq!(run(&tree, Some(&mut strays)).0, direct, "a list with a stray key answers by walking");
    assert_eq!(strays.live_lists(), 1, "only the consistent list is recorded");
    tree.stray.store(0, Relaxed);

    // A new generation replaces each list's table; the old answers would now be wrong. A
    // generation that comes back (0 -> 1 -> 0, against the contract) finds no old table either.
    tree.rotate(a);
    tree.generation.store(1, Relaxed);
    let (moved, _) = run(&tree, Some(&mut cache));
    assert_eq!(cache.live_lists(), 2, "each list's new table replaced its old one");
    tree.set_keyed(false);
    assert_eq!(moved, run(&tree, None).0, "a generation bump re-records the list");
    assert_ne!(moved, direct, "the move changed some answers");
    tree.rotate(a);
    tree.generation.store(0, Relaxed);
    tree.set_keyed(true);
    let (back, _) = run(&tree, Some(&mut cache));
    tree.set_keyed(false);
    assert_eq!(back, run(&tree, None).0, "a generation that comes back re-records the list");
    assert_ne!(back, direct, "the first table, recorded under that generation, would answer wrongly");

    // Through the cascade with one scratch: the list is recorded once and answers for every
    // sibling.
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(parse_stylesheet(NTH_SHEET));
    let vp = ViewportCtx::default();
    let styles = |tree: &Tree, list: usize, scratch: Option<&mut StyleScratch>| -> Vec<ComputedStyle> {
        let children = tree.nodes[list].children.clone();
        match scratch {
            Some(s) => children.iter().map(|&c| engine.compute_style_scoped_cq_bloom_with_scratch(tree.el(c), None, &[], vp, None,
                ShadowStyleCtx::default(), ContainerScope::EMPTY, None, s)).collect(),
            None => children.iter().map(|&c| engine.compute_style(tree.el(c), None, &[], vp)).collect(),
        }
    };
    tree.set_keyed(true);
    let mut scratch = StyleScratch::new();
    tree.take_steps();
    let first = styles(&tree, a, Some(&mut scratch));
    let scratch_steps = tree.take_steps();
    assert!(scratch.nth_cache.live_lists() >= 1, "the worker scratch keeps the list");
    assert!(scratch_steps <= 24 * 200, "the cascade walks each list O(1) times: {scratch_steps}");
    assert!(first == styles(&tree, a, None), "cached cascade styles as the uncached one");

    // A second document in its own key space shares the scratch. Its list has the first one's
    // index and generation; only the keys tell them apart.
    let (doc2, lists2) = list_tree(1, 120, 1 << 40);
    assert_eq!(lists2[0], a, "the same parent index in both documents");
    doc2.set_keyed(true);
    let second = styles(&doc2, lists2[0], Some(&mut scratch));
    assert!(scratch.nth_cache.live_lists() >= 2, "both documents' lists stay recorded");
    assert!(first == styles(&tree, a, Some(&mut scratch)), "the first document's list after the second's");
    doc2.set_keyed(false);
    assert!(second == styles(&doc2, lists2[0], None), "the second document styles as uncached");

    // `clear` keeps no element key or tag name; `reset` drops lists a DOM change left stale even
    // when the generation did not move.
    assert!(scratch.nth_cache.held_entries() > 0);
    scratch.nth_cache.clear();
    assert_eq!((scratch.nth_cache.live_lists(), scratch.nth_cache.held_entries()), (0, 0), "clear keeps nothing");
    styles(&tree, a, Some(&mut scratch));
    tree.rotate(a);
    scratch.reset();
    assert_eq!(scratch.nth_cache.live_lists(), 0, "reset forgets every list");
    let after = styles(&tree, a, Some(&mut scratch));
    tree.set_keyed(false);
    assert!(after == styles(&tree, a, None), "after reset the moved list is re-read");

    // Whole trees: sequential and parallel resolution keep one scratch across each sibling loop,
    // so keyed lists cost O(n) sibling steps instead of O(n²), with the same styles.
    let (wide, _) = list_tree(4, 100, 0);
    let resolve = |parallel: bool| {
        let roots = [wide.el(0)];
        let out = if parallel {
            engine.resolve_tree_parallel(&roots, vp, no_inline)
        } else {
            engine.resolve_tree_sequential(&roots, vp, no_inline)
        };
        let out: Vec<(usize, ComputedStyle)> = out.into_iter().map(|(e, s)| (e.at, s)).collect();
        (out, wide.take_steps())
    };
    let (walked, walked_steps) = resolve(false);
    wide.set_keyed(true);
    let (sequential, sequential_steps) = resolve(false);
    let (parallel, parallel_steps) = resolve(true);
    eprintln!("sibling steps resolving 4 lists of 100: walking {walked_steps}, sequential {sequential_steps}, parallel {parallel_steps}");
    assert_eq!(walked.len(), 406, "every element");
    assert!(sequential == walked && parallel == walked, "cached tree resolution styles as walking");
    assert!(sequential_steps * 10 < walked_steps && parallel_steps * 10 < walked_steps,
        "each sibling loop shares its scratch: {sequential_steps} and {parallel_steps} against {walked_steps}");
}
