#![forbid(unsafe_code)]
//! What the style sheets of a document say on paper: its rules as print media sees them, and
//! its `@page` rules (CSS Paged Media 3 §4-5), which the engine of a screen page never reads.

use super::super::page_reconcile::Source;
use super::super::{sheet_key, ExternalSheet};
use crate::js_host::WebHost;
use crate::tree_build::base_style_engine;
use makepad_web_css::media::MediaType;
use crate::paint_worklet_css::{cssom_rules, parse_inline_style};
use makepad_web_css::parser::{CssomRule, RuleContext, RuleKind};
use makepad_web_css::{
    eval_supports_str, parse_media_query_list, tokenize, CssRule, Declaration, MediaQueryList, MediaRule,
    RuleOriginKind, StyleEngine, Stylesheet, Token, ViewportCtx,
};
use makepad_web_net::Url;
use std::collections::HashMap;

/// `query` as a printed document reads it: its `print` types match, its `screen` types do not.
pub(super) fn print_query(query: &MediaQueryList) -> MediaQueryList {
    let mut query = query.clone();
    for q in &mut query.queries {
        q.media_type = match q.media_type {
            MediaType::Print => MediaType::All,
            MediaType::Screen => MediaType::Unknown,
            other => other,
        };
    }
    query
}

/// The rules of a sheet that count on paper. `vp` answers the media features: the page area.
fn print_rules(rules: &[CssRule], vp: &ViewportCtx) -> Vec<CssRule> {
    rules.iter().filter_map(|rule| {
        let mut rule = rule.clone();
        match &mut rule {
            CssRule::Media(m) => {
                if !print_query(&m.query).matches(vp) { return None; }
                *m = MediaRule { query: MediaQueryList { queries: Vec::new() }, rules: print_rules(&m.rules, vp) };
            }
            CssRule::Container(c) => c.rules = print_rules(&c.rules, vp),
            CssRule::Supports(s) => s.rules = print_rules(&s.rules, vp),
            CssRule::LayerBlock(l) => l.rules = print_rules(&l.rules, vp),
            CssRule::Scope(s) => s.rules = print_rules(&s.rules, vp),
            _ => {}
        }
        Some(rule)
    }).collect()
}

impl WebHost {
    /// The engine of the document's own sheets under print media.
    pub(super) fn print_engine(&self, vp: &ViewportCtx) -> StyleEngine {
        fn add(host: &WebHost, engine: &mut StyleEngine, index: usize, vp: &ViewportCtx) {
            let slot = &host.page.sheets.slots[index];
            if slot.media.as_ref().is_some_and(|q| !print_query(q).matches(vp)) { return; }
            for &import in &slot.imports { add(host, engine, import, vp); }
            if let Some(sheet) = &slot.sheet {
                engine.add_author_stylesheet(Stylesheet { rules: print_rules(&sheet.rules, vp) });
            }
        }
        let mut engine = base_style_engine(&self.page.hints);
        for &root in &self.page.sheets.roots { add(self, &mut engine, root, vp); }
        engine.adopt_registry(self.engine.registry(), true);
        engine.set_scroll_states(self.page.scroll_state.states.clone());
        for (i, &(_, id)) in self.shadow.document_adopted.iter().enumerate() {
            if let Some(sheet) = self.shadow.active_sheet(id) {
                let rules = print_rules(&sheet.parsed.rules, vp);
                engine.add_author_stylesheet_with_source(Stylesheet { rules }, RuleOriginKind::AdoptedStylesheet(i + 1));
            }
        }
        if let Some(faces) = self.font_face_sheet() { engine.add_author_stylesheet(faces); }
        engine
    }
}

/// The margin boxes of a page (§5) in painting order, with their default `text-align` and
/// `vertical-align`.
pub(super) const MARGIN_BOXES: [(&str, &str, &str); 16] = [
    ("top-left-corner", "right", "middle"), ("top-left", "left", "middle"), ("top-center", "center", "middle"),
    ("top-right", "right", "middle"), ("top-right-corner", "left", "middle"),
    ("right-top", "center", "top"), ("right-middle", "center", "middle"), ("right-bottom", "center", "bottom"),
    ("bottom-right-corner", "left", "middle"), ("bottom-right", "right", "middle"), ("bottom-center", "center", "middle"),
    ("bottom-left", "left", "middle"), ("bottom-left-corner", "right", "middle"),
    ("left-bottom", "center", "bottom"), ("left-middle", "center", "middle"), ("left-top", "center", "top"),
];

/// Whether a property applies to the page context, or with `margin_box` to a page-margin box
/// (§6): neither is an element that could be positioned, floated, transformed or made a flex box.
fn applies(name: &str, margin_box: bool) -> bool {
    const GROUPS: [&str; 24] = [
        "background", "block-size", "border", "box-sizing", "color", "counter", "direction", "font", "height", "inline-size",
        "letter-spacing", "line-height", "margin", "max", "min", "outline", "padding", "quotes", "text", "visibility",
        "white-space", "width", "word", "writing-mode",
    ];
    const MARGIN_BOX: [&str; 7] = ["content", "hyphens", "object", "overflow", "unicode-bidi", "vertical-align", "z-index"];
    let within = |group: &&str| name.strip_prefix(*group).is_some_and(|rest| rest.is_empty() || rest.starts_with('-'));
    name.starts_with("--") || GROUPS.iter().any(|g| within(&g)) || margin_box && MARGIN_BOX.iter().any(|g| within(&g))
}

/// A page in the list of pages, as `@page` selectors see it.
#[derive(Clone, Copy, Debug)]
pub(super) struct PageKey<'a> {
    pub index: usize,
    pub name: Option<&'a str>,
    /// Put in only so that the next page falls on the side it asks for.
    pub blank: bool,
    pub left: bool,
}

/// One selector of an `@page` rule: a page name and pseudo-classes.
#[derive(Debug, Default)]
struct PageSelector { name: Option<String>, first: bool, blank: bool, left: bool, right: bool }

impl PageSelector {
    fn parse(tokens: &[Token]) -> Self {
        let mut out = Self::default();
        for token in tokens {
            let Token::Ident(word) = token else { continue };
            // A name comes first, before any colon.
            if std::ptr::eq(token, &tokens[0]) { out.name = Some(word.to_string()); continue; }
            match word.as_str() {
                "first" => out.first = true,
                "blank" => out.blank = true,
                "left" => out.left = true,
                _ => out.right = true,
            }
        }
        out
    }

    /// The specificity (§4.5) with which it matches `page`.
    fn matches(&self, page: &PageKey<'_>) -> Option<(u8, u8, u8)> {
        let matched = self.name.as_deref().is_none_or(|n| page.name == Some(n)) && (!self.first || page.index == 0)
            && (!self.blank || page.blank) && (!self.left || page.left) && (!self.right || !page.left);
        let sum = |a: bool, b: bool| u8::from(a) + u8::from(b);
        matched.then(|| (u8::from(self.name.is_some()), sum(self.first, self.blank), sum(self.left, self.right)))
    }
}

struct PageRule {
    /// Empty matches every page.
    selectors: Vec<PageSelector>,
    /// Per nesting level its layer's place among its siblings, then `u32::MAX`, so that a
    /// level's own rules come after those of its layers (Cascade 5 §6.4).
    layer: Vec<u32>,
    page: Vec<Declaration>,
    boxes: Vec<(usize, Vec<Declaration>)>,
}

/// The declarations that apply to one page, in cascade order: later ones win.
pub(super) struct PageCascade {
    pub page: Vec<Declaration>,
    /// By index in [`MARGIN_BOXES`], in that order.
    pub boxes: Vec<(usize, Vec<Declaration>)>,
}

/// Every `@page` rule of the document that applies on paper, in order of appearance.
#[derive(Default)]
pub(super) struct PageRules { rules: Vec<PageRule> }

impl PageRules {
    /// Reads them from the texts of the sheets: one parse of each, and only in a document
    /// where one of them has an `@page`.
    pub(super) fn collect(host: &WebHost, vp: &ViewportCtx) -> Self {
        let page = &host.page;
        let roots = page.sheets.roots.iter().zip(&page.sheet_specs).filter_map(|(&root, spec)| {
            let slot = &page.sheets.slots[root];
            let on = slot.media.as_ref().is_none_or(|q| print_query(q).matches(vp)) && !spec.origin.is_some_and(|n| host.sheet_off(n));
            if !on { return None; }
            match &spec.source {
                Source::Inline(css) => Some((&**css, &page.base, false)),
                Source::Link(url) => {
                    let request = spec.origin.and_then(|n| page.dom.element_data(n)).and_then(crate::fetch_worker::ResourceFetchOverride::for_link);
                    host.external_sheet(spec.origin, &sheet_key(url, request.as_ref())).map(|s| (s.text.as_str(), &s.base, true))
                }
            }
        });
        let adopted = host.shadow.document_adopted.iter().filter_map(|&(_, id)| {
            let sheet = host.shadow.active_sheet(id)?;
            Some((sheet.raw_css.as_str(), sheet.base_url.as_ref().unwrap_or(&page.base), false))
        });
        let sheets: Vec<_> = roots.chain(adopted).collect();
        let names_pages = |css: &str| css.as_bytes().windows(5).any(|w| w.eq_ignore_ascii_case(b"@page"));
        if !sheets.iter().any(|s| names_pages(s.0)) && !page.sheet_cache.values().any(|s| names_pages(&s.text)) {
            return Self::default();
        }
        let mut walk = Walk { cache: &page.sheet_cache, vp, layers: HashMap::new(), anonymous: 0, open: Vec::new(), out: Vec::new() };
        for (css, base, external) in sheets { walk.rules(cssom_rules(css, RuleContext::Sheet, false), base, external, &[]); }
        Self { rules: walk.out }
    }

    pub(super) fn cascade(&self, page: &PageKey<'_>) -> PageCascade {
        let mut hits: Vec<_> = self.rules.iter().filter_map(|rule| {
            let best = rule.selectors.iter().filter_map(|s| s.matches(page)).max();
            Some((rule, if rule.selectors.is_empty() { (0, 0, 0) } else { best? }))
        }).collect();
        hits.sort_by(|a, b| (&a.0.layer, a.1).cmp(&(&b.0.layer, b.1)));
        // Important declarations win in the reverse order of their layers.
        let mut important = hits.clone();
        important.sort_by(|a, b| b.0.layer.cmp(&a.0.layer).then(a.1.cmp(&b.1)));
        let block = |of: &dyn Fn(&'_ PageRule) -> Vec<Declaration>| -> Vec<Declaration> {
            hits.iter().flat_map(|h| of(h.0)).filter(|d| !d.important)
                .chain(important.iter().flat_map(|h| of(h.0)).filter(|d| d.important)).collect()
        };
        PageCascade {
            page: block(&|rule| rule.page.clone()),
            boxes: (0..MARGIN_BOXES.len()).filter_map(|at| {
                let own = block(&|rule| rule.boxes.iter().filter(|b| b.0 == at).flat_map(|b| b.1.iter().cloned()).collect());
                (!own.is_empty()).then_some((at, own))
            }).collect(),
        }
    }
}

struct Walk<'a> {
    cache: &'a HashMap<String, std::sync::Arc<ExternalSheet>>,
    vp: &'a ViewportCtx,
    layers: HashMap<(Vec<u32>, String), u32>,
    anonymous: u32,
    /// The imported sheets being read, so imports cannot go in circles.
    open: Vec<String>,
    out: Vec<PageRule>,
}

impl Walk<'_> {
    /// The place of layer `name` (dotted; empty for an anonymous one) under `parent`.
    fn layer(&mut self, parent: &[u32], name: &str) -> Vec<u32> {
        let mut path = parent.to_vec();
        self.anonymous += u32::from(name.is_empty());
        let anonymous = format!("\u{0}{}", self.anonymous);
        for segment in if name.is_empty() { anonymous.as_str() } else { name }.split('.') {
            let siblings = self.layers.keys().filter(|(p, _)| *p == path).count() as u32;
            path.push(*self.layers.entry((path.clone(), segment.trim().to_owned())).or_insert(siblings));
        }
        path
    }

    /// Whether the media query `text` (with its at-keyword) matches on paper.
    fn media(&self, text: &str) -> bool { print_query(&parse_media_query_list(&tokenize(text))).matches(self.vp) }

    fn rules(&mut self, rules: Vec<CssomRule>, base: &Url, external: bool, layer: &[u32]) {
        for rule in rules {
            let condition = rule.prelude.split_once(|c: char| c.is_whitespace() || c == '(').map_or("", |(at, _)| &rule.prelude[at.len()..]);
            match rule.kind {
                RuleKind::LayerBlock(name) => {
                    let inner = self.layer(layer, &name);
                    self.rules(rule.children, base, external, &inner);
                }
                RuleKind::LayerStatement(names) => for name in names { self.layer(layer, &name); },
                RuleKind::Media if self.media(condition) => self.rules(rule.children, base, external, layer),
                RuleKind::Supports if eval_supports_str(condition.trim()) => self.rules(rule.children, base, external, layer),
                RuleKind::Import { layer: name, media } => {
                    if !self.media(&media.join(", ")) { continue; }
                    let inner = name.map_or_else(|| layer.to_vec(), |name| self.layer(layer, &name));
                    let target = tokenize(&rule.prelude).into_iter().find_map(|t| match t { Token::Url(u) | Token::String(u) => Some(u), _ => None });
                    let Some(key) = target.and_then(|u| Url::parse_with_base(&u, base).ok()).map(|u| sheet_key(&u, None)) else { continue };
                    let Some(sheet) = self.cache.get(&key).filter(|_| !self.open.contains(&key)) else { continue };
                    self.open.push(key);
                    self.rules(cssom_rules(&sheet.text, RuleContext::Sheet, false), &sheet.base, true, &inner);
                    self.open.pop();
                }
                RuleKind::Other if rule.prelude.starts_with("@page") => {
                    let declarations = |body: Option<&str>, margin_box: bool| {
                        // Line breaks are only in strings here, where a new one ends the string.
                        let mut out = parse_inline_style(&body.unwrap_or_default().replace('\n', "\\a "));
                        out.retain(|d| applies(&d.name, margin_box) || !margin_box && matches!(d.name.as_str(), "size" | "page-orientation"));
                        if external { out.iter_mut().for_each(|d| absolute_urls(&mut d.value, base)); }
                        out
                    };
                    let selectors = tokenize(&rule.prelude["@page".len()..]);
                    let list = selectors.split(|t| *t == Token::Comma).map(|part| {
                        let part: Vec<_> = part.iter().filter(|t| **t != Token::Whitespace).cloned().collect();
                        PageSelector::parse(&part)
                    });
                    self.out.push(PageRule {
                        selectors: if selectors.iter().all(|t| *t == Token::Whitespace) { Vec::new() } else { list.collect() },
                        layer: layer.iter().copied().chain([u32::MAX]).collect(),
                        page: declarations(rule.body.as_deref(), false),
                        boxes: rule.children.iter().filter_map(|child| {
                            let at = MARGIN_BOXES.iter().position(|b| child.prelude.strip_prefix('@') == Some(b.0))?;
                            Some((at, declarations(child.body.as_deref(), true)))
                        }).collect(),
                    });
                }
                _ => {}
            }
        }
    }
}

/// Resolves the URLs of an external sheet's value against the sheet.
fn absolute_urls(value: &mut [Token], base: &Url) {
    let mut in_url = false;
    for token in value {
        match token {
            Token::Url(raw) => if let Ok(url) = Url::parse_with_base(raw, base) { *raw = url.to_string().into(); },
            Token::String(raw) if in_url => if let Ok(url) = Url::parse_with_base(raw, base) { *raw = url.to_string().into(); },
            _ => {}
        }
        in_url = matches!(token, Token::Function(name) if name.eq_ignore_ascii_case("url") || name.eq_ignore_ascii_case("src"));
    }
}
