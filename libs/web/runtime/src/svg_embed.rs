#![forbid(unsafe_code)]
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
    extract_subject_keys, parse_inline_style, parse_stylesheet, AncestorBloom, ComplexSelector, CssRule,
    CustomProperties, Declaration, MediaQueryList, SelectorElement, SelectorList, Specificity, Stylesheet, SubjectKey,
    Token, ViewportCtx,
};
use makepad_web_dom::{Namespace, NodeData, NodeId};
use makepad_web_types::{Size, SvgHandle};
use std::borrow::Cow;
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

struct FlatRule {
    selector: ComplexSelector,
    decls: Arc<[Declaration]>,
    layer_name: Option<String>,
    layer_rank: usize,
    order: usize,
    origin: RuleOrigin,
    scopes: Vec<usize>,
    media_chain: Option<usize>,
    ancestor_bloom: AncestorBloom,
}

/// Cached, subject-bucketed & ancestor-bloom-filtered rule index for inline `<svg>` style forwarding.
/// Viewport media queries are evaluated lazily at sync time so the index survives viewport resizes
/// and only rebuilds when stylesheets change.
pub(crate) struct SvgRuleIndex {
    rules: Vec<FlatRule>,
    scopes: Vec<ScopeCond>,
    layer_order: Vec<String>,
    media_chains: Vec<Vec<MediaQueryList>>,
    anon_counter: usize,
    by_id: HashMap<String, Vec<usize>>,
    by_class: HashMap<String, Vec<usize>>,
    by_tag: HashMap<String, Vec<usize>>,
    by_attr_tag: HashMap<String, Vec<(String, usize)>>,
    by_attr_any_map: HashMap<String, Vec<usize>>,
    root: Vec<usize>,
    universal: Vec<usize>,
}

impl SvgRuleIndex {
    fn new() -> Self {
        Self {
            rules: Vec::new(),
            scopes: Vec::new(),
            layer_order: Vec::new(),
            media_chains: Vec::new(),
            anon_counter: 0,
            by_id: HashMap::new(),
            by_class: HashMap::new(),
            by_tag: HashMap::new(),
            by_attr_tag: HashMap::new(),
            by_attr_any_map: HashMap::new(),
            root: Vec::new(),
            universal: Vec::new(),
        }
    }

    fn record_layer(&mut self, name: &str) {
        if !self.layer_order.iter().any(|l| l == name) { self.layer_order.push(name.to_owned()); }
    }

    fn finalize(&mut self) {
        let ranks: HashMap<&str, usize> = self.layer_order.iter().enumerate().map(|(i, s)| (s.as_str(), i)).collect();
        for rule in &mut self.rules {
            rule.layer_rank = rule.layer_name.as_deref().and_then(|n| ranks.get(n).copied()).unwrap_or(usize::MAX);
        }
        let mut keys = Vec::new();
        for (idx, rule) in self.rules.iter().enumerate() {
            keys.clear();
            let subject = &rule.selector.compounds[0].simples;
            if !extract_subject_keys(subject, &mut keys) {
                self.universal.push(idx);
                continue;
            }
            for key in keys.drain(..) {
                match key {
                    SubjectKey::Id(id) => self.by_id.entry(id.to_ascii_lowercase()).or_default().push(idx),
                    SubjectKey::Class(cls) => self.by_class.entry(cls.to_ascii_lowercase()).or_default().push(idx),
                    SubjectKey::Attr(attr, Some(tag)) => self.by_attr_tag.entry(tag).or_default().push((attr, idx)),
                    SubjectKey::Attr(attr, None) => self.by_attr_any_map.entry(attr).or_default().push(idx),
                    SubjectKey::Tag(tag) => self.by_tag.entry(tag).or_default().push(idx),
                    SubjectKey::Root => self.root.push(idx),
                }
            }
        }
    }

    fn eval_media(&self, vp: &ViewportCtx) -> Vec<bool> {
        self.media_chains.iter().map(|chain| chain.iter().all(|q| q.matches(vp))).collect()
    }

    fn candidates_for(&self, scoped: ScopedElement<'_>, data: &makepad_web_dom::ElementData, out: &mut Vec<usize>) {
        out.clear();
        if !self.by_id.is_empty() {
            if let Some(id) = data.id() {
                let key = if id.bytes().any(|b| b.is_ascii_uppercase()) {
                    Cow::Owned(id.to_ascii_lowercase())
                } else {
                    Cow::Borrowed(id)
                };
                if let Some(indices) = self.by_id.get(key.as_ref()) {
                    out.extend_from_slice(indices);
                }
            }
        }
        if !self.by_class.is_empty() {
            for cls in &data.classes {
                let key = if cls.bytes().any(|b| b.is_ascii_uppercase()) {
                    Cow::Owned(cls.to_ascii_lowercase())
                } else {
                    Cow::Borrowed(cls.as_str())
                };
                if let Some(indices) = self.by_class.get(key.as_ref()) {
                    out.extend_from_slice(indices);
                }
            }
        }
        let tag = if data.tag.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(data.tag.to_ascii_lowercase())
        } else {
            Cow::Borrowed(data.tag.as_str())
        };
        if let Some(indices) = self.by_tag.get(tag.as_ref()) {
            out.extend_from_slice(indices);
        }
        if let Some(tagged) = self.by_attr_tag.get(tag.as_ref()) {
            for group in tagged.chunk_by(|a, b| a.0 == b.0) {
                if scoped.attr_any_ns(&group[0].0).is_some() {
                    for &(_, idx) in group { out.push(idx); }
                }
            }
        }
        if !self.by_attr_any_map.is_empty() {
            for attr in &data.attrs {
                let name = if attr.name.bytes().any(|b| b.is_ascii_uppercase()) {
                    Cow::Owned(attr.name.to_ascii_lowercase())
                } else {
                    Cow::Borrowed(attr.name.as_str())
                };
                if let Some(indices) = self.by_attr_any_map.get(name.as_ref()) {
                    out.extend_from_slice(indices);
                }
            }
        }
        if !self.root.is_empty() && scoped.is_root() {
            out.extend_from_slice(&self.root);
        }
        if !self.universal.is_empty() {
            out.extend_from_slice(&self.universal);
        }
        // Sort by original rule order (rule.order == index) and deduplicate before resolving
        // custom properties (`var()`) so declaration order matches linear scanning exactly.
        out.sort_unstable();
        out.dedup();
    }

    fn intern_media(&mut self, stack: &[MediaQueryList]) -> Option<usize> {
        if stack.is_empty() {
            return None;
        }
        let idx = self.media_chains.len();
        self.media_chains.push(stack.to_vec());
        Some(idx)
    }

    fn collect(
        &mut self,
        rules: &[CssRule],
        layer_prefix: Option<&str>,
        scopes: &mut Vec<usize>,
        media_stack: &mut Vec<MediaQueryList>,
        media_chain: Option<usize>,
        origin: RuleOrigin,
    ) {
        for rule in rules {
            match rule {
                CssRule::Style(st) if !st.declarations.is_empty() => {
                    let decls: Arc<[Declaration]> = Arc::from(st.declarations.as_slice());
                    for sel in &st.selectors.selectors {
                        if sel.pseudo_element.is_some() || sel.slotted.is_some() { continue; }
                        let order = self.rules.len();
                        let ancestor_bloom = AncestorBloom::for_selector(sel);
                        self.rules.push(FlatRule {
                            selector: sel.clone(),
                            decls: Arc::clone(&decls),
                            layer_name: layer_prefix.map(str::to_owned),
                            layer_rank: usize::MAX,
                            order,
                            origin,
                            scopes: scopes.clone(),
                            media_chain,
                            ancestor_bloom,
                        });
                    }
                }
                CssRule::Media(m) => {
                    media_stack.push(m.query.clone());
                    let next_media = self.intern_media(media_stack);
                    self.collect(&m.rules, layer_prefix, scopes, media_stack, next_media, origin);
                    media_stack.pop();
                }
                CssRule::Supports(s) if s.supported => {
                    self.collect(&s.rules, layer_prefix, scopes, media_stack, media_chain, origin);
                }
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
                    self.collect(&lb.rules, Some(&next_layer), scopes, media_stack, media_chain, origin);
                }
                CssRule::Scope(sc) => {
                    let idx = self.scopes.len();
                    self.scopes.push(ScopeCond { start: sc.start.clone(), end: sc.end.clone() });
                    scopes.push(idx);
                    self.collect(&sc.rules, layer_prefix, scopes, media_stack, media_chain, origin);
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

fn matches_scopes(index: &SvgRuleIndex, scope_ids: &[usize], el: ScopedElement<'_>) -> bool {
    for &sid in scope_ids {
        let sc = &index.scopes[sid];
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

fn collect_doc_sheets<'a>(sheets: &'a Sheets, out: &mut Vec<(&'a Stylesheet, Option<&'a MediaQueryList>, RuleOrigin)>) {
    fn visit<'a>(
        sheets: &'a Sheets,
        idx: usize,
        origin: RuleOrigin,
        out: &mut Vec<(&'a Stylesheet, Option<&'a MediaQueryList>, RuleOrigin)>,
    ) {
        let slot = &sheets.slots[idx];
        let media = slot.media.as_ref();
        for &child in &slot.imports { visit(sheets, child, origin, out); }
        if let Some(sheet) = &slot.sheet { out.push((sheet, media, origin)); }
    }
    for &root in &sheets.roots {
        let origin = sheets.slots[root].origin.map_or(RuleOrigin::AlwaysBefore, RuleOrigin::DocNode);
        visit(sheets, root, origin, out);
    }
}

fn build_doc_svg_index(host: &WebHost) -> SvgRuleIndex {
    let mut index = SvgRuleIndex::new();
    let mut sheets = Vec::new();
    collect_doc_sheets(&host.page.sheets, &mut sheets);
    for &(_, id) in &host.shadow.document_adopted {
        if let Some(sheet) = host.shadow.sheets.get(&id) {
            sheets.push((&sheet.parsed, None, RuleOrigin::Adopted));
        }
    }
    let (mut scopes, mut media_stack) = (Vec::new(), Vec::new());
    for (sheet, slot_media, origin) in sheets {
        let media_chain = if let Some(q) = slot_media {
            media_stack.push(q.clone());
            index.intern_media(&media_stack)
        } else {
            None
        };
        index.collect(&sheet.rules, None, &mut scopes, &mut media_stack, media_chain, origin);
        if slot_media.is_some() {
            media_stack.pop();
        }
    }
    index.finalize();
    index
}

fn build_shadow_svg_index(host: &WebHost, root: NodeId) -> SvgRuleIndex {
    let mut index = SvgRuleIndex::new();
    let owned: Vec<Stylesheet> = host.shadow.shadow_style_sources.get(&root)
        .map(|texts| texts.iter().map(|css| parse_stylesheet(css)).collect()).unwrap_or_default();
    let (mut scopes, mut media_stack) = (Vec::new(), Vec::new());
    for sheet in &owned {
        index.collect(&sheet.rules, None, &mut scopes, &mut media_stack, None, RuleOrigin::AlwaysBefore);
    }
    if let Some(adopted) = host.shadow.shadow_adopted.get(&root) {
        for &(_, id) in adopted {
            if let Some(sheet) = host.shadow.sheets.get(&id) {
                index.collect(&sheet.parsed.rules, None, &mut scopes, &mut media_stack, None, RuleOrigin::Adopted);
            }
        }
    }
    index.finalize();
    index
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
    crate::tree_build::carousel::restyle_carousels(host);
    crate::tree_build::carousel::request_list_style_images(host);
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
    let cur_defs: Vec<NodeId> = host.page.inline_svg_nodes.iter().copied()
        .filter(|n| host.page.svg_sources.get(n).is_some_and(|s| has_referable_defs(s)))
        .collect();
    if defs || defs_changed || cur_defs != host.paint_cache.doc_defs_order { sync_doc_defs(host); }
    if updated { (host.dirty.layout, host.dirty.paint) = (true, true); }
}

/// Incrementally synchronizes only the inline `<svg>` nodes touched by a local
/// structural restyle, plus reclaims any SVG handles that disconnected from
/// `host.page.inline_svg_nodes`. Does NOT set `host.dirty.layout = true`.
pub(crate) fn sync_inline_svgs_incremental(host: &mut WebHost, svgs: &[NodeId]) {
    let mut defs_changed = false;
    if !host.page.pictures.svgs.is_empty() || !host.page.svg_sources.is_empty() {
        let live: HashSet<NodeId> = host.page.inline_svg_nodes.iter().copied().collect();
        let mut removed: Vec<SvgHandle> = Vec::new();
        host.page.pictures.svgs.retain(|n, (handle, _)| if live.contains(n) { true } else { removed.push(*handle); false });
        host.page.svg_sources.retain(|n, s| live.contains(n) || { defs_changed |= has_referable_defs(s); false });
        removed.sort_unstable_by_key(|h| h.0);
        for handle in removed { host.events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveSvg { handle })); }
    }
    let mut to_sync: Vec<NodeId> = svgs.to_vec();
    for &n in &host.page.inline_svg_nodes {
        if !host.page.svg_sources.contains_key(&n) && !to_sync.contains(&n) {
            to_sync.push(n);
        }
    }
    let (changed, defs) = if to_sync.is_empty() { (false, false) } else { sync_svg_node_list(host, &to_sync) };
    let cur_defs: Vec<NodeId> = host.page.inline_svg_nodes.iter().copied()
        .filter(|n| host.page.svg_sources.get(n).is_some_and(|s| has_referable_defs(s)))
        .collect();
    if defs || defs_changed || cur_defs != host.paint_cache.doc_defs_order {
        sync_doc_defs(host);
    }
    if changed { host.dirty.paint = true; }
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
    let mut order = Vec::new();
    for &node in host.page.inline_svg_nodes.iter().rev() {
        if let Some(s) = host.page.svg_sources.get(&node).filter(|s| has_referable_defs(s)) {
            source.push_str(s);
            order.push(node);
        }
    }
    order.reverse();
    let any = !order.is_empty();
    host.paint_cache.doc_defs_order = order;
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
    let mut candidates = Vec::new();
    if !doc_targets.is_empty() {
        if host.paint_cache.svg_doc_index.is_none() {
            host.paint_cache.svg_doc_index = Some(build_doc_svg_index(host));
        }
        let index = host.paint_cache.svg_doc_index.as_ref().expect("doc svg index built");
        let media_active = index.eval_media(&vp);
        for svg_node in doc_targets {
            built.push((svg_node, build_inline_svg_source_with_index(host, svg_node, index, &media_active, &mut candidates)));
        }
    }
    for (root, group) in shadow_groups {
        if !host.paint_cache.svg_shadow_indices.contains_key(&root) {
            let built_idx = build_shadow_svg_index(host, root);
            host.paint_cache.svg_shadow_indices.insert(root, built_idx);
        }
        let index = host.paint_cache.svg_shadow_indices.get(&root).expect("shadow svg index built");
        let media_active = index.eval_media(&vp);
        for svg_node in group {
            built.push((svg_node, build_inline_svg_source_with_index(host, svg_node, index, &media_active, &mut candidates)));
        }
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

struct SvgWalkCtx<'a> {
    host: &'a WebHost,
    svg_node: NodeId,
    index: &'a SvgRuleIndex,
    media_active: &'a [bool],
    inherited_color: Option<makepad_web_types::Color>,
    patches: HashMap<NodeId, ElemStylePatch>,
    before_css: String,
    after_css: String,
    synth_idx: usize,
    origin_after: HashMap<NodeId, bool>,
    any_needs_walk: bool,
    candidates: &'a mut Vec<usize>,
}

fn node_needs_xml_walk(host: &WebHost, n: NodeId) -> bool {
    host.attrs.ns_attrs.contains_key(&n)
        || !host.animations.animated_props_for(n).is_empty()
        || host.page.dom.element_data(n).is_some_and(|e| {
            e.ns == Namespace::Html
                && matches!(
                    e.tag.as_str(),
                    "area" | "base" | "br" | "col" | "embed" | "hr" | "img" | "input" | "link" | "meta"
                        | "source" | "track" | "wbr"
                )
        })
}

fn visit_svg_subtree(
    ctx: &mut SvgWalkCtx<'_>,
    el: NodeId,
    bloom: AncestorBloom,
    parent_custom: &Arc<CustomProperties>,
) {
    let dom = &ctx.host.page.dom;
    let Some(data) = dom.element_data(el) else { return };
    if node_needs_xml_walk(ctx.host, el) {
        ctx.any_needs_walk = true;
    }
    if data.tag.eq_ignore_ascii_case("style") {
        return;
    }
    let is_root = el == ctx.svg_node;
    let scoped = ScopedElement::new(dom, el);
    let mut custom = Arc::clone(parent_custom);
    let mut matched: Vec<MatchedDecl> = Vec::new();
    if !ctx.index.rules.is_empty() {
        ctx.index.candidates_for(scoped, data, ctx.candidates);
        for &idx in ctx.candidates.iter() {
            let rule = &ctx.index.rules[idx];
            if rule.media_chain.is_some_and(|m| !ctx.media_active[m]) {
                continue;
            }
            if !rule.ancestor_bloom.is_empty() && !bloom.might_contain(rule.ancestor_bloom) {
                continue;
            }
            if !rule.selector.matches(scoped)
                || (!rule.scopes.is_empty() && !matches_scopes(ctx.index, &rule.scopes, scoped))
            {
                continue;
            }
            let after_svg = match rule.origin {
                RuleOrigin::Adopted => true,
                RuleOrigin::AlwaysBefore => false,
                RuleOrigin::DocNode(o) => *ctx.origin_after.entry(o).or_insert_with(|| dom.precedes(ctx.svg_node, o)),
            };
            for (decl_order, d) in rule.decls.iter().enumerate() {
                if d.name.starts_with("--") {
                    Arc::make_mut(&mut custom).insert(d.name.clone(), Arc::new(d.value.clone()));
                    continue;
                }
                if is_root && !is_root_svg_prop(&d.name) { continue; }
                let resolved = resolve_var_tokens(&d.value, &custom, 0);
                matched.push(MatchedDecl {
                    important: d.important, layer_rank: rule.layer_rank, spec: rule.selector.specificity,
                    rule_order: rule.order, decl_order, after_svg,
                    name: d.name.clone(), value: serialize(&resolved).trim().to_owned(),
                });
            }
        }
    }
    if let Some(inline) = data.attr("style") {
        if inline.contains("--") {
            for d in parse_inline_style(inline) {
                if d.name.starts_with("--") {
                    Arc::make_mut(&mut custom).insert(d.name, Arc::new(d.value));
                }
            }
        }
    }

    let (mut normal_before, mut normal_after, mut important_list) = (Vec::new(), Vec::new(), Vec::new());
    for m in &matched {
        if m.value.is_empty() { continue; }
        if m.important { important_list.push(m); } else if m.after_svg { normal_after.push(m); } else { normal_before.push(m); }
    }
    normal_before.sort_by_key(|m| (m.layer_rank, m.spec, m.rule_order, m.decl_order));
    normal_after.sort_by_key(|m| (m.layer_rank, m.spec, m.rule_order, m.decl_order));
    important_list.sort_by_key(|m| (std::cmp::Reverse(m.layer_rank), m.spec, m.rule_order, m.decl_order));

    let seed_color = if is_root {
        ctx.inherited_color.and_then(|c| {
            let explicit = matched.iter().any(|m| m.name == "color") || data.attr("color").is_some()
                || data.attr("style").is_some_and(|s| parse_inline_style(s).iter().any(|d| d.name == "color"));
            (!explicit).then(|| format!("rgba({}, {}, {}, {})", c.r, c.g, c.b, f32::from(c.a) / 255.0))
        })
    } else { None };

    let synth_class = if !normal_before.is_empty() || !normal_after.is_empty() || seed_color.is_some() {
        let cls = format!("__ms{}_{}", ctx.svg_node.0, ctx.synth_idx);
        ctx.synth_idx += 1;
        if seed_color.is_some() || !normal_before.is_empty() {
            ctx.before_css.push('.'); ctx.before_css.push_str(&cls); ctx.before_css.push('{');
            if let Some(c) = seed_color { ctx.before_css.push_str("color:"); ctx.before_css.push_str(&c); ctx.before_css.push(';'); }
            for m in &normal_before { ctx.before_css.push_str(&m.name); ctx.before_css.push(':'); ctx.before_css.push_str(&m.value); ctx.before_css.push(';'); }
            ctx.before_css.push('}');
        }
        if !normal_after.is_empty() {
            ctx.after_css.push('.'); ctx.after_css.push_str(&cls); ctx.after_css.push('{');
            for m in &normal_after { ctx.after_css.push_str(&m.name); ctx.after_css.push(':'); ctx.after_css.push_str(&m.value); ctx.after_css.push(';'); }
            ctx.after_css.push('}');
        }
        Some(cls)
    } else { None };

    let mut animated_decls: Vec<(String, String)> = Vec::new();
    let anim_props = ctx.host.animations.animated_props_for(el);
    if !anim_props.is_empty() {
        if let Some(st) = ctx.host.styles.elements.get(&el) {
            for prop in anim_props {
                if is_root && !is_root_svg_prop(prop) { continue; }
                let val = makepad_web_css::serialize_computed_property(st, None, None, ctx.host.viewport, prop);
                if !val.is_empty() { animated_decls.push((prop.to_owned(), val)); }
            }
        }
    }
    let important_decls: Vec<(String, String)> = important_list.into_iter().map(|m| (m.name.clone(), m.value.clone())).collect();
    if synth_class.is_some() || !animated_decls.is_empty() || !important_decls.is_empty() {
        ctx.patches.insert(el, ElemStylePatch { synth_class, animated_decls, important_decls });
    }

    let child_bloom = bloom.with_element(scoped);
    let mut child = dom.first_child(el);
    while let Some(c) = child {
        if dom.element_data(c).is_some() {
            visit_svg_subtree(ctx, c, child_bloom, &custom);
        }
        child = dom.next_sibling(c);
    }
}

fn build_inline_svg_source_with_index(
    host: &WebHost,
    svg_node: NodeId,
    index: &SvgRuleIndex,
    media_active: &[bool],
    candidates: &mut Vec<usize>,
) -> String {
    let dom = &host.page.dom;
    let inherited_color = host.styles.elements.get(&svg_node).map(|s| s.inherited.color).filter(|c| *c != makepad_web_types::Color::BLACK);
    let base_custom = host.styles.elements.get(&svg_node)
        .map(|s| Arc::clone(&s.custom_properties))
        .unwrap_or_else(|| Arc::new(CustomProperties::default()));
    let root_bloom = AncestorBloom::from_ancestors(ScopedElement::new(dom, svg_node));
    let mut ctx = SvgWalkCtx {
        host,
        svg_node,
        index,
        media_active,
        inherited_color,
        patches: HashMap::new(),
        before_css: String::new(),
        after_css: String::new(),
        synth_idx: 0,
        origin_after: HashMap::new(),
        any_needs_walk: false,
        candidates,
    };
    visit_svg_subtree(&mut ctx, svg_node, root_bloom, &base_custom);
    if ctx.patches.is_empty() && ctx.before_css.is_empty() && ctx.after_css.is_empty() && !ctx.any_needs_walk {
        return dom.serialize_html(svg_node);
    }
    let mut out = String::new();
    serialize_svg_node(host, svg_node, svg_node, &ctx.patches, &ctx.before_css, &ctx.after_css, &mut out);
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

#[cfg(test)]
mod tests {
    use crate::{PageSession, RuntimeConfig};
    use makepad_web_types::{FixedTextMeasurer, PageCommand, Size};

    #[test]
    fn svg_rule_index_preserves_var_order_and_ancestor_bloom() {
        let html = r#"<!doctype html><style>
            .tone { --ink: #123456; }
            .theme svg #p { fill: var(--ink); }
        </style><body class="theme"><svg id="s" width="16" height="16"><path id="p" class="tone" d="M0 0h10v10z"/></svg></body>"#;
        let mut p = PageSession::new(Size::new(200., 200.), RuntimeConfig::default());
        p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
        let svg_node = p.host.page.dom.get_element_by_id(p.host.page.doc, "s").expect("svg");
        let src = p.host.page.svg_sources.get(&svg_node).expect("synced svg source");
        assert!(src.contains("#123456"), "bucketed SvgRuleIndex resolves earlier --ink var() before #p fill: {src}");
    }
}
