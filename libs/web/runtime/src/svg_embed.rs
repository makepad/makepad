//! Inline `<svg>` stylesheet forwarding and `<embed>` / `<object>` / `<video poster>`
//! picture-resource wiring.
//!
//! Inline `<svg>` elements get a stable `SvgHandle` per DOM `NodeId` (updated in place
//! on restyle/animation, and reclaimed via `ResourceOp::RemoveSvg` on disconnect).
//! Stylesheet `RulePool`s are built once per sync pass (per document / shadow root),
//! and animation ticks skip unchanged SVGs whose subtrees have no animated nodes.

use crate::dom_adapter::ScopedElement;
use crate::fetch_worker::measure_svg;
use crate::js_host::WebHost;
pub use crate::svg_embed_props::SvgIntrinsic;
pub(crate) use crate::svg_embed_props::{
    embed_image_url, is_picture_element, is_svg_presentation_prop, validate_svg_presentation_prop,
};
use crate::tree_build::Sheets;
use crate::{ResourceOp, RuntimeEvent};
use makepad_web_css::tokenizer::{block_end, serialize};
use makepad_web_css::{
    parse_inline_style, parse_stylesheet, ComplexSelector, CssRule, CustomProperties, Declaration,
    SelectorElement, SelectorList, Specificity, Stylesheet, Token, ViewportCtx,
};
use makepad_web_dom::{NodeData, NodeId};
use makepad_web_types::{Size, SvgHandle};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const INLINE_SVG_HANDLE_BIT: u64 = 1 << 63;

fn is_root_svg_prop(name: &str) -> bool {
    matches!(
        name,
        "color" | "visibility" | "overflow" | "overflow-x" | "overflow-y"
            | "fill" | "fill-opacity" | "fill-rule"
            | "stroke" | "stroke-width" | "stroke-opacity" | "stroke-linecap"
            | "stroke-linejoin" | "stroke-miterlimit" | "stroke-dasharray" | "stroke-dashoffset"
    )
}

#[derive(Clone, Copy)]
enum RuleOrigin { DocNode(NodeId), Adopted, AlwaysBefore }

struct ScopeCond { start: Option<SelectorList>, end: Option<SelectorList> }

struct FlatRule<'a> {
    selector: &'a ComplexSelector,
    decls: &'a [Declaration],
    layer_name: Option<String>,
    order: usize,
    origin: RuleOrigin,
    scopes: Vec<usize>,
}

struct RulePool<'a> {
    rules: Vec<FlatRule<'a>>,
    scopes: Vec<ScopeCond>,
    layer_order: Vec<String>,
    anon_counter: usize,
}

impl<'a> RulePool<'a> {
    fn new() -> Self { Self { rules: Vec::new(), scopes: Vec::new(), layer_order: Vec::new(), anon_counter: 0 } }

    fn record_layer(&mut self, name: &str) {
        if !self.layer_order.iter().any(|l| l == name) { self.layer_order.push(name.to_owned()); }
    }

    fn layer_rank(&self, name: Option<&str>) -> usize {
        name.and_then(|n| self.layer_order.iter().position(|l| l == n)).unwrap_or(usize::MAX)
    }

    fn collect(&mut self, rules: &'a [CssRule], vp: &ViewportCtx, layer_prefix: Option<&str>, scopes: &mut Vec<usize>, origin: RuleOrigin) {
        for rule in rules {
            match rule {
                CssRule::Style(st) if !st.declarations.is_empty() => {
                    for sel in &st.selectors.selectors {
                        if sel.pseudo_element.is_some() || sel.slotted.is_some() { continue; }
                        let order = self.rules.len();
                        self.rules.push(FlatRule {
                            selector: sel, decls: &st.declarations, layer_name: layer_prefix.map(str::to_owned),
                            order, origin, scopes: scopes.clone(),
                        });
                    }
                }
                CssRule::Media(m) if m.query.matches(vp) => self.collect(&m.rules, vp, layer_prefix, scopes, origin),
                CssRule::Supports(s) if s.supported => self.collect(&s.rules, vp, layer_prefix, scopes, origin),
                CssRule::LayerStatement(ls) => {
                    for segs in &ls.names {
                        if let Some(full) = join_layer(layer_prefix, segs) { self.record_layer(&full); }
                    }
                }
                CssRule::LayerBlock(lb) => {
                    let next_layer = if lb.name.is_empty() {
                        self.anon_counter += 1;
                        let anon = format!("__anon_{}", self.anon_counter);
                        layer_prefix.map_or(anon.clone(), |p| format!("{p}.{anon}"))
                    } else { join_layer(layer_prefix, &lb.name).unwrap_or_default() };
                    self.record_layer(&next_layer);
                    self.collect(&lb.rules, vp, Some(&next_layer), scopes, origin);
                }
                CssRule::Scope(sc) => {
                    let idx = self.scopes.len();
                    self.scopes.push(ScopeCond { start: sc.start.clone(), end: sc.end.clone() });
                    scopes.push(idx);
                    self.collect(&sc.rules, vp, layer_prefix, scopes, origin);
                    scopes.pop();
                }
                _ => {}
            }
        }
    }
}

fn join_layer(prefix: Option<&str>, segs: &[String]) -> Option<String> {
    if segs.is_empty() { return None; }
    let joined = segs.join(".");
    Some(prefix.map_or(joined.clone(), |p| format!("{p}.{joined}")))
}

fn matches_scopes(pool: &RulePool<'_>, scope_ids: &[usize], el: ScopedElement<'_>) -> bool {
    for &sid in scope_ids {
        let sc = &pool.scopes[sid];
        let (mut cur, mut found) = (Some(el), false);
        while let Some(cand) = cur {
            if sc.start.as_ref().is_none_or(|s| s.matches(cand)) { found = true; break; }
            if sc.end.as_ref().is_some_and(|e| e.matches(cand)) { return false; }
            cur = cand.parent_element();
        }
        if !found { return false; }
    }
    true
}

fn collect_doc_sheets<'a>(sheets: &'a Sheets, vp: &ViewportCtx, out: &mut Vec<(&'a Stylesheet, RuleOrigin)>) {
    fn visit<'a>(sheets: &'a Sheets, idx: usize, vp: &ViewportCtx, origin: RuleOrigin, out: &mut Vec<(&'a Stylesheet, RuleOrigin)>) {
        let slot = &sheets.slots[idx];
        if slot.media.as_ref().is_some_and(|q| !q.matches(vp)) { return; }
        for &child in &slot.imports { visit(sheets, child, vp, origin, out); }
        if let Some(sheet) = &slot.sheet { out.push((sheet, origin)); }
    }
    for &root in &sheets.roots {
        let origin = sheets.slots[root].origin.map_or(RuleOrigin::AlwaysBefore, RuleOrigin::DocNode);
        visit(sheets, root, vp, origin, out);
    }
}

fn resolve_var_tokens(tokens: &[Token], props: &CustomProperties, depth: u8) -> Vec<Token> {
    if depth >= 8 || !tokens.iter().any(|t| matches!(t, Token::Function(n) if n.eq_ignore_ascii_case("var"))) {
        return tokens.to_vec();
    }
    let (mut out, mut i) = (Vec::with_capacity(tokens.len()), 0);
    while i < tokens.len() {
        if let Token::Function(name) = &tokens[i] {
            if name.eq_ignore_ascii_case("var") {
                let end = block_end(tokens, i);
                let inner = &tokens[i + 1..end];
                let mut pos = 0;
                while pos < inner.len() && inner[pos] == Token::Whitespace { pos += 1; }
                if let Some(Token::Ident(var_name)) = inner.get(pos) {
                    if var_name.starts_with("--") {
                        let fb = inner[pos + 1..].iter().position(|t| *t == Token::Comma).map(|c| &inner[pos + 2 + c..]);
                        if let Some(val) = props.get(var_name) { out.extend(resolve_var_tokens(val, props, depth + 1)); }
                        else if let Some(fb) = fb { out.extend(resolve_var_tokens(fb, props, depth + 1)); }
                        i = (end + 1).min(tokens.len());
                        continue;
                    }
                }
            }
        }
        out.push(tokens[i].clone());
        i += 1;
    }
    out
}

struct MatchedDecl {
    important: bool, layer_rank: usize, spec: Specificity, rule_order: usize,
    decl_order: usize, after_svg: bool, name: String, value: String,
}

struct ElemStylePatch {
    synth_class: Option<String>,
    animated_decls: Vec<(String, String)>,
    important_decls: Vec<(String, String)>,
}

/// Synchronizes every connected inline `<svg>` element's `PutSvg` payload, reusing its
/// stable `SvgHandle` on updates and emitting `ResourceOp::RemoveSvg` on disconnect.
pub(crate) fn sync_inline_svgs(host: &mut WebHost) {
    let nodes = host.page.inline_svg_nodes.clone();
    if nodes.is_empty() {
        let defs_gone = host.page.svg_sources.values().any(|s| has_referable_defs(s));
        if !host.page.pictures.svgs.is_empty() {
            let mut removed: Vec<SvgHandle> = host.page.pictures.svgs.drain().map(|(_, (h, _))| h).collect();
            removed.sort_unstable_by_key(|h| h.0);
            for handle in removed { host.events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveSvg { handle })); }
            (host.dirty.layout, host.dirty.paint) = (true, true);
        }
        host.page.svg_sources.clear();
        if defs_gone { sync_doc_defs(host); }
        return;
    }
    let live: HashSet<NodeId> = nodes.iter().copied().collect();
    let mut removed: Vec<SvgHandle> = Vec::new();
    host.page.pictures.svgs.retain(|n, (handle, _)| if live.contains(n) { true } else { removed.push(*handle); false });
    let mut defs_changed = false;
    host.page.svg_sources.retain(|n, s| live.contains(n) || { defs_changed |= has_referable_defs(s); false });
    let mut updated = !removed.is_empty();
    removed.sort_unstable_by_key(|h| h.0);
    for handle in removed { host.events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveSvg { handle })); }
    let (changed, defs) = sync_svg_node_list(host, &nodes);
    updated |= changed;
    if defs || defs_changed { sync_doc_defs(host); }
    if updated { (host.dirty.layout, host.dirty.paint) = (true, true); }
}

/// True when an inline `<svg>` holds a resource that an HTML element can name with `url(#id)`.
fn has_referable_defs(source: &str) -> bool {
    let b = source.as_bytes();
    ["<filter", "<clippath", "<mask"].iter().any(|tag| b.windows(tag.len()).any(|w| w.eq_ignore_ascii_case(tag.as_bytes())))
}

/// Publishes the document's `<defs>` picture (`SvgHandle::DOC_DEFS`): the inline SVGs that hold
/// filters, clip paths or masks, in one document, so `filter`, `clip-path` and `mask` on HTML
/// boxes resolve `url(#id)` in it. The SVG parser keeps the last of two equal ids, so the
/// sources go in reverse tree order and the first in the document wins, as `getElementById`.
/// Runs only when such a source changed. Cost: one concatenation and one parse of those SVGs.
fn sync_doc_defs(host: &mut WebHost) {
    let mut source = String::from("<svg xmlns=\"http://www.w3.org/2000/svg\">");
    let mut any = false;
    for node in host.page.inline_svg_nodes.iter().rev() {
        if let Some(s) = host.page.svg_sources.get(node).filter(|s| has_referable_defs(s)) {
            source.push_str(s);
            any = true;
        }
    }
    source.push_str("</svg>");
    let handle = SvgHandle::DOC_DEFS;
    host.events_out.push(RuntimeEvent::Resource(if any { ResourceOp::PutSvg { handle, source } } else { ResourceOp::RemoveSvg { handle } }));
    (host.dirty.layout, host.dirty.paint) = (true, true);
}

/// Fast-path inline SVG sync for animation ticks: skips SVGs whose subtrees have no
/// currently or previously animated nodes (including propagated `color`/`font-size`/`--*`).
pub(crate) fn sync_inline_svgs_for_animations(host: &mut WebHost, prev_animated: &HashSet<NodeId>) {
    let cur = &host.animations.animated_nodes;
    if cur.is_empty() && prev_animated.is_empty() { return; }
    let dom = &host.page.dom;
    let affected: Vec<NodeId> = host.page.inline_svg_nodes.iter().copied().filter(|&svg_node| {
        std::iter::once(svg_node).chain(dom.descendants(svg_node)).any(|n| cur.contains(&n) || prev_animated.contains(&n))
    }).collect();
    if affected.is_empty() { return; }
    let (changed, defs) = sync_svg_node_list(host, &affected);
    if defs { sync_doc_defs(host); }
    if changed { (host.dirty.layout, host.dirty.paint) = (true, true); }
}

/// Returns whether any source changed, and whether a changed one held referable `<defs>`.
fn sync_svg_node_list(host: &mut WebHost, targets: &[NodeId]) -> (bool, bool) {
    if targets.is_empty() { return (false, false); }
    let vp = host.media_ctx();
    let (mut doc_targets, mut shadow_groups): (Vec<NodeId>, HashMap<NodeId, Vec<NodeId>>) = (Vec::new(), HashMap::new());
    for &svg_node in targets {
        let root = host.page.dom.subtree_root(svg_node);
        if host.page.dom.shadow_host(root).is_some() { shadow_groups.entry(root).or_default().push(svg_node); }
        else { doc_targets.push(svg_node); }
    }
    let mut built: Vec<(NodeId, String)> = Vec::with_capacity(targets.len());
    if !doc_targets.is_empty() {
        let mut sheets: Vec<(&Stylesheet, RuleOrigin)> = Vec::new();
        collect_doc_sheets(&host.page.sheets, &vp, &mut sheets);
        for &(_, id) in &host.shadow.document_adopted {
            if let Some(sheet) = host.shadow.sheets.get(&id) { sheets.push((&sheet.parsed, RuleOrigin::Adopted)); }
        }
        let (mut pool, mut scopes) = (RulePool::new(), Vec::new());
        for (sheet, origin) in &sheets { pool.collect(&sheet.rules, &vp, None, &mut scopes, *origin); }
        for svg_node in doc_targets { built.push((svg_node, build_inline_svg_source_with_pool(host, svg_node, &pool))); }
    }
    for (root, group) in shadow_groups {
        let owned: Vec<Stylesheet> = host.shadow.shadow_style_sources.get(&root)
            .map(|texts| texts.iter().map(|css| parse_stylesheet(css)).collect()).unwrap_or_default();
        let (mut pool, mut scopes) = (RulePool::new(), Vec::new());
        for sheet in &owned { pool.collect(&sheet.rules, &vp, None, &mut scopes, RuleOrigin::AlwaysBefore); }
        if let Some(adopted) = host.shadow.shadow_adopted.get(&root) {
            for &(_, id) in adopted {
                if let Some(sheet) = host.shadow.sheets.get(&id) {
                    pool.collect(&sheet.parsed.rules, &vp, None, &mut scopes, RuleOrigin::Adopted);
                }
            }
        }
        for svg_node in group { built.push((svg_node, build_inline_svg_source_with_pool(host, svg_node, &pool))); }
    }
    let (mut updated, mut defs) = (false, false);
    for (svg_node, source) in built {
        let old = host.page.svg_sources.get(&svg_node);
        if old != Some(&source) {
            defs |= has_referable_defs(&source) || old.is_some_and(|s| has_referable_defs(s));
            if let Ok((w, h)) = measure_svg(&source) {
                let handle = match host.page.pictures.svgs.get(&svg_node) {
                    Some(&(existing, _)) => existing,
                    None => { host.next_id += 1; SvgHandle(INLINE_SVG_HANDLE_BIT | host.next_id) }
                };
                host.events_out.push(RuntimeEvent::Resource(ResourceOp::PutSvg { handle, source: source.clone() }));
                host.page.pictures.svgs.insert(svg_node, (handle, Size::new(w, h)));
            } else if let Some((old_handle, _)) = host.page.pictures.svgs.remove(&svg_node) {
                host.events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveSvg { handle: old_handle }));
            }
            host.page.svg_sources.insert(svg_node, source);
            updated = true;
        }
    }
    (updated, defs)
}

fn build_inline_svg_source_with_pool(host: &WebHost, svg_node: NodeId, pool: &RulePool<'_>) -> String {
    let dom = &host.page.dom;
    let inherited_color = host.styles.elements.get(&svg_node).map(|s| s.inherited.color).filter(|c| *c != makepad_web_types::Color::BLACK);
    let base_custom = host.styles.elements.get(&svg_node).map(|s| (*s.custom_properties).clone()).unwrap_or_default();
    let has_ns = std::iter::once(svg_node).chain(dom.descendants(svg_node)).any(|n| host.attrs.ns_attrs.contains_key(&n));
    let has_anim = std::iter::once(svg_node).chain(dom.descendants(svg_node)).any(|n| !host.animations.animated_props_for(n).is_empty());
    if pool.rules.is_empty() && inherited_color.is_none() && !has_ns && !has_anim {
        return dom.serialize_html(svg_node);
    }
    let mut patches: HashMap<NodeId, ElemStylePatch> = HashMap::new();
    let (mut before_css, mut after_css, mut synth_idx) = (String::new(), String::new(), 0usize);
    let (mut custom_map, mut origin_after): (HashMap<NodeId, CustomProperties>, HashMap<NodeId, bool>) = (HashMap::new(), HashMap::new());

    for el in std::iter::once(svg_node).chain(dom.descendants(svg_node)) {
        let Some(data) = dom.element_data(el) else { continue };
        if data.tag.eq_ignore_ascii_case("style") { continue; }
        let (is_root, scoped) = (el == svg_node, ScopedElement::new(dom, el));
        let mut custom = if is_root { base_custom.clone() } else {
            dom.parent(el).and_then(|p| custom_map.get(&p)).cloned().unwrap_or_else(|| base_custom.clone())
        };
        let mut matched: Vec<MatchedDecl> = Vec::new();
        for rule in &pool.rules {
            if !rule.selector.matches(scoped) || (!rule.scopes.is_empty() && !matches_scopes(pool, &rule.scopes, scoped)) { continue; }
            let layer_rank = pool.layer_rank(rule.layer_name.as_deref());
            let after_svg = match rule.origin {
                RuleOrigin::Adopted => true,
                RuleOrigin::AlwaysBefore => false,
                RuleOrigin::DocNode(o) => *origin_after.entry(o).or_insert_with(|| dom.precedes(svg_node, o)),
            };
            for (decl_order, d) in rule.decls.iter().enumerate() {
                if d.name.starts_with("--") { custom.insert(d.name.clone(), Arc::new(d.value.clone())); continue; }
                if is_root && !is_root_svg_prop(&d.name) { continue; }
                let resolved = resolve_var_tokens(&d.value, &custom, 0);
                matched.push(MatchedDecl {
                    important: d.important, layer_rank, spec: rule.selector.specificity,
                    rule_order: rule.order, decl_order, after_svg,
                    name: d.name.clone(), value: serialize(&resolved).trim().to_owned(),
                });
            }
        }
        if let Some(inline) = data.attr("style") {
            for d in parse_inline_style(inline) {
                if d.name.starts_with("--") { custom.insert(d.name, Arc::new(d.value)); }
            }
        }
        custom_map.insert(el, custom);

        let (mut normal_before, mut normal_after, mut important_list) = (Vec::new(), Vec::new(), Vec::new());
        for m in &matched {
            if m.value.is_empty() { continue; }
            if m.important { important_list.push(m); } else if m.after_svg { normal_after.push(m); } else { normal_before.push(m); }
        }
        normal_before.sort_by_key(|m| (m.layer_rank, m.spec, m.rule_order, m.decl_order));
        normal_after.sort_by_key(|m| (m.layer_rank, m.spec, m.rule_order, m.decl_order));
        important_list.sort_by_key(|m| (std::cmp::Reverse(m.layer_rank), m.spec, m.rule_order, m.decl_order));

        let seed_color = if is_root {
            inherited_color.and_then(|c| {
                let explicit = matched.iter().any(|m| m.name == "color") || data.attr("color").is_some()
                    || data.attr("style").is_some_and(|s| parse_inline_style(s).iter().any(|d| d.name == "color"));
                (!explicit).then(|| format!("rgba({}, {}, {}, {})", c.r, c.g, c.b, f32::from(c.a) / 255.0))
            })
        } else { None };

        let synth_class = if !normal_before.is_empty() || !normal_after.is_empty() || seed_color.is_some() {
            let cls = format!("__ms{}_{synth_idx}", svg_node.0);
            synth_idx += 1;
            if seed_color.is_some() || !normal_before.is_empty() {
                before_css.push('.'); before_css.push_str(&cls); before_css.push('{');
                if let Some(c) = seed_color { before_css.push_str("color:"); before_css.push_str(&c); before_css.push(';'); }
                for m in &normal_before { before_css.push_str(&m.name); before_css.push(':'); before_css.push_str(&m.value); before_css.push(';'); }
                before_css.push('}');
            }
            if !normal_after.is_empty() {
                after_css.push('.'); after_css.push_str(&cls); after_css.push('{');
                for m in &normal_after { after_css.push_str(&m.name); after_css.push(':'); after_css.push_str(&m.value); after_css.push(';'); }
                after_css.push('}');
            }
            Some(cls)
        } else { None };

        let mut animated_decls: Vec<(String, String)> = Vec::new();
        let anim_props = host.animations.animated_props_for(el);
        if !anim_props.is_empty() {
            if let Some(st) = host.styles.elements.get(&el) {
                for prop in anim_props {
                    if is_root && !is_root_svg_prop(prop) { continue; }
                    let val = makepad_web_css::serialize_computed_property(st, None, None, host.viewport, prop);
                    if !val.is_empty() { animated_decls.push((prop.to_owned(), val)); }
                }
            }
        }
        let important_decls: Vec<(String, String)> = important_list.into_iter().map(|m| (m.name.clone(), m.value.clone())).collect();
        if synth_class.is_some() || !animated_decls.is_empty() || !important_decls.is_empty() {
            patches.insert(el, ElemStylePatch { synth_class, animated_decls, important_decls });
        }
    }
    let mut out = String::new();
    serialize_svg_node(host, svg_node, svg_node, &patches, &before_css, &after_css, &mut out);
    out
}

fn serialize_svg_node(
    host: &WebHost, node: NodeId, svg_root: NodeId,
    patches: &HashMap<NodeId, ElemStylePatch>, before_css: &str, after_css: &str, out: &mut String,
) {
    let dom = &host.page.dom;
    let Some(nd) = dom.node(node) else { return };
    match &nd.data {
        NodeData::Text(t) => {
            let in_style = dom.parent(node).and_then(|p| dom.element_data(p)).is_some_and(|e| e.tag.eq_ignore_ascii_case("style"));
            if in_style { out.push_str(t); } else { push_escaped(out, t, false); }
        }
        NodeData::Comment(c) => { out.push_str("<!--"); out.push_str(c); out.push_str("-->"); }
        NodeData::Element(el) => {
            out.push('<'); out.push_str(&el.tag);
            let patch = patches.get(&node);
            let (mut wrote_class, mut wrote_style) = (false, false);
            for (_, _, _, qname, val) in &host.attrs.snapshot(dom, node) {
                out.push(' '); out.push_str(qname); out.push_str("=\"");
                if qname.eq_ignore_ascii_case("class") {
                    wrote_class = true;
                    push_escaped(out, val, true);
                    if let Some(cls) = patch.and_then(|p| p.synth_class.as_deref()) {
                        if !val.is_empty() { out.push(' '); }
                        out.push_str(cls);
                    }
                } else if qname.eq_ignore_ascii_case("style") {
                    wrote_style = true;
                    let merged = merge_inline_with_overrides(val, patch.map_or(&[], |p| &p.animated_decls), patch.map_or(&[], |p| &p.important_decls));
                    push_escaped(out, &merged, true);
                } else { push_escaped(out, val, true); }
                out.push('"');
            }
            if !wrote_class {
                if let Some(cls) = patch.and_then(|p| p.synth_class.as_deref()) {
                    out.push_str(" class=\""); out.push_str(cls); out.push('"');
                }
            }
            if !wrote_style {
                if let Some(p) = patch.filter(|p| !p.animated_decls.is_empty() || !p.important_decls.is_empty()) {
                    let merged = merge_inline_with_overrides("", &p.animated_decls, &p.important_decls);
                    out.push_str(" style=\""); push_escaped(out, &merged, true); out.push('"');
                }
            }
            out.push('>');
            if node == svg_root && !before_css.is_empty() {
                out.push_str("<style>"); push_safe_style_text(out, before_css); out.push_str("</style>");
            }
            for child in dom.children(node) { serialize_svg_node(host, child, svg_root, patches, before_css, after_css, out); }
            if node == svg_root && !after_css.is_empty() {
                out.push_str("<style>"); push_safe_style_text(out, after_css); out.push_str("</style>");
            }
            out.push_str("</"); out.push_str(&el.tag); out.push('>');
        }
        _ => {}
    }
}

fn merge_inline_with_overrides(inline: &str, animated_decls: &[(String, String)], important_decls: &[(String, String)]) -> String {
    if animated_decls.is_empty() && important_decls.is_empty() { return inline.to_owned(); }
    let (mut normal, mut important) = (Vec::new(), Vec::new());
    for d in parse_inline_style(inline) {
        let s = format!("{}: {}", d.name, serialize(&d.value).trim());
        if d.important { important.push(s); } else { normal.push(s); }
    }
    for (k, v) in animated_decls { normal.push(format!("{k}: {v}")); }
    for (k, v) in important_decls { normal.push(format!("{k}: {v}")); }
    normal.extend(important);
    normal.join("; ")
}

fn push_safe_style_text(out: &mut String, css: &str) {
    let bytes = css.as_bytes();
    let (mut start, mut i) = (0, 0);
    while i + 7 <= bytes.len() {
        if bytes[i] == b'<' && bytes[i + 1] == b'/' && bytes[i + 2..i + 7].eq_ignore_ascii_case(b"style") {
            out.push_str(&css[start..i]); out.push_str("<\\/style"); i += 7; start = i;
        } else { i += 1; }
    }
    out.push_str(&css[start..]);
}

fn push_escaped(out: &mut String, s: &str, attr: bool) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"), '<' => out.push_str("&lt;"), '>' => out.push_str("&gt;"),
            '"' if attr => out.push_str("&quot;"), _ => out.push(ch),
        }
    }
}
