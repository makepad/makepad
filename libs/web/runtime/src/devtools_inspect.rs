#![forbid(unsafe_code)]
//! The Elements panel's views of the page: a flat DOM snapshot in document order
//! (descending into the documents of `<iframe>`s), one element's computed styles with its
//! box model, the highlight boxes of the element under a point, the rules that matched an
//! element, and the two ways the panel changes the page: its inline style and `$0`.
//!
//! Cost: the snapshot walks at most `max_nodes` elements plus the text children it
//! previews; `devtools_node_styles` serializes a fixed list of properties for one node; a
//! highlight is one hit test and four property reads; matched rules run one element's
//! cascade. The readers neither restyle nor lay out: they report the last rendered frame.

use crate::dom_adapter::ScopedElement;
use crate::js_host::{with_host, WebHost};
use crate::tree_build::{layout_id, list_hint, Sheets};
use crate::{PageSession, RuntimeEvent};
use makepad_js::vm::Vm;
use makepad_js::{JsValue, PropFlags};
use makepad_web_css::{
    parse_inline_style, serialize_computed_property_with_grid, ComputedStyle, ContainerEntry, ContainerScope,
    RuleOriginKind, ShadowStyleCtx, StyleEngine, ViewportCtx,
};
use makepad_web_dom::{Dom, NodeData, NodeId};
use makepad_web_layout::PaintableTree;
use makepad_web_types::{EdgeSizes, Point, Rect, Size, TextMeasurer};
use std::num::NonZeroU32;

/// One element of the snapshot; `depth` is its nesting below the top document element,
/// counting each `<iframe>` boundary as one level.
#[derive(Clone, Debug, PartialEq)]
pub struct DevToolsDomNode {
    pub node_id: u32,
    /// Parent row in the snapshot, including the iframe that owns a document root.
    pub parent_id: Option<u32>,
    pub depth: u16,
    pub tag: String,
    pub id_attr: String,
    pub classes: String,
    /// The first 12 attributes in DOM order, with up to 96 characters per value.
    pub attrs: Vec<(String, String)>,
    /// The element's own text children, whitespace collapsed, at most 80 characters.
    pub text_preview: String,
    /// Element children; an `<iframe>` counts its document's root element.
    pub child_count: u32,
    pub is_iframe: bool,
    pub has_shadow_root: bool,
}

/// Highlight overlay boxes in the top-level viewport's CSS pixels.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DevToolsHighlightGeometry {
    pub node_id: u32,
    pub tag: String,
    pub id_attr: String,
    pub classes: String,
    /// All boxes already adjusted for scroll, transforms, and ancestor iframe offsets.
    pub margin_box: Rect,
    pub border_box: Rect,
    pub padding_box: Rect,
    pub content_box: Rect,
    pub margin: EdgeSizes,
    pub border: EdgeSizes,
    pub padding: EdgeSizes,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DevToolsMatchedStyles {
    pub inline_attr: String,
    pub inline_decls: Vec<makepad_web_css::MatchedDecl>,
    pub rules: Vec<makepad_web_css::MatchedRuleInfo>,
}

/// One computed property, serialized as `getComputedStyle` reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct DevToolsStyleEntry {
    pub name: &'static str,
    pub value: String,
}

/// The element's boxes in its own document's coordinates (an element inside an
/// `<iframe>` is relative to that frame's viewport) and the edges between them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DevToolsBoxModel {
    pub border_box: Rect,
    pub padding_box: Rect,
    pub content_box: Rect,
    pub margin: EdgeSizes,
    pub padding: EdgeSizes,
    pub border: EdgeSizes,
}

/// The DOM as it stands; `doc_id` names the navigation that installed the document and
/// `dom_generation` changes with every mutation, so a panel knows when to refresh.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DevToolsDomSnapshot {
    pub doc_id: u64,
    pub dom_generation: u64,
    pub nodes: Vec<DevToolsDomNode>,
}

/// The properties the Computed pane lists, in the order it shows them.
const STYLE_PROPERTIES: [&str; 40] = [
    "display", "position", "box-sizing", "width", "height", "top", "right", "bottom", "left",
    "margin-top", "margin-right", "margin-bottom", "margin-left",
    "padding-top", "padding-right", "padding-bottom", "padding-left",
    "border-top-width", "border-right-width", "border-bottom-width", "border-left-width",
    "color", "background-color", "font-family", "font-size", "font-weight", "font-style", "line-height",
    "text-align", "white-space", "overflow-x", "overflow-y", "opacity", "visibility", "z-index",
    "transform", "flex-direction", "justify-content", "align-items", "gap",
];

const PREVIEW_CHARS: usize = 80;

fn preview(dom: &makepad_web_dom::Dom, node: NodeId) -> String {
    let mut text = String::new();
    for child in dom.children(node) {
        if let Some(NodeData::Text(t)) = dom.node(child).map(|n| &n.data) {
            for word in t.split_ascii_whitespace() {
                if !text.is_empty() { text.push(' '); }
                text.push_str(word);
            }
        }
        if text.chars().count() > PREVIEW_CHARS { break; }
    }
    match text.char_indices().nth(PREVIEW_CHARS) {
        Some((cut, _)) => { text.truncate(cut); text.push('…'); text }
        None => text,
    }
}

fn px(value: &str) -> f32 {
    value.strip_suffix("px").and_then(|v| v.parse().ok()).unwrap_or(0.0)
}

/// `rect` moved in by `edges` on each side (out, for negative ones), never below zero size.
fn inset(rect: Rect, edges: EdgeSizes, sign: f32) -> Rect {
    let (top, right, bottom, left) = (edges.top * sign, edges.right * sign, edges.bottom * sign, edges.left * sign);
    Rect::new(rect.x + left, rect.y + top, (rect.width - left - right).max(0.0), (rect.height - top - bottom).max(0.0))
}

/// The source of each author sheet of an engine made from `sheets`, in the order
/// `Sheets::engine` adds them: the presentational hints, then every root with its imports
/// ahead of it. `<style>` elements count from one.
fn sheet_origins(sheets: &Sheets, dom: &Dom) -> Vec<RuleOriginKind> {
    fn visit(sheets: &Sheets, index: usize, own: Option<RuleOriginKind>, out: &mut Vec<RuleOriginKind>) {
        let slot = &sheets.slots[index];
        for &import in &slot.imports { visit(sheets, import, None, out); }
        if slot.sheet.is_some() {
            out.push(own.unwrap_or_else(|| RuleOriginKind::ExternalStylesheet(slot.base.to_string())));
        }
    }
    let mut out = vec![RuleOriginKind::PresentationalHint];
    let mut tags = 0;
    for &root in &sheets.roots {
        let tag = sheets.slots[root].origin.is_some_and(|n| dom.element_data(n).is_some_and(|e| e.tag == "style"));
        tags += usize::from(tag);
        visit(sheets, root, tag.then_some(RuleOriginKind::InlineStyleTag(tags)), &mut out);
    }
    out
}

/// Names the sheets of `engine`, just made from `sheets`. O(sheets).
pub(crate) fn label_sheets(engine: &mut StyleEngine, sheets: &Sheets, dom: &Dom) {
    for (ordinal, origin) in sheet_origins(sheets, dom).into_iter().enumerate() {
        engine.set_sheet_source(ordinal, origin);
    }
}

/// Defines the console variable `$0` (`which` 0) or `$_` (1) on the realm's global object,
/// not enumerable. A global of that name the page made itself is left alone.
pub(crate) fn bind_console_var(vm: &mut Vm, h: &mut WebHost, which: usize, value: JsValue) {
    let (global, key) = (vm.global, vm.atoms.intern(["$0", "$_"][which]));
    if !h.sub.devtools.console_vars[which] && vm.get_own(global, key).is_some() { return; }
    vm.define_value(global, key, value, PropFlags::HIDDEN);
    h.sub.devtools.console_vars[which] = true;
}

impl PageSession {
    /// The document's elements in tree order, at most `max_nodes` of them. The children
    /// of an active `<iframe>` are its document's elements, one level deeper.
    pub fn devtools_dom_snapshot(&self, max_nodes: usize) -> DevToolsDomSnapshot {
        let h = &self.host;
        let dom = &h.page.dom;
        let mut snapshot = DevToolsDomSnapshot { doc_id: self.nav_id.0, dom_generation: dom.generation(), nodes: Vec::new() };
        // Reverse-order stack so pops come out in tree order.
        let mut stack: Vec<_> = dom.document_element(h.page.doc).map(|root| (root, None, 0u16)).into_iter().collect();
        while let Some((node, parent_id, depth)) = stack.pop() {
            if snapshot.nodes.len() >= max_nodes { break; }
            let Some(el) = dom.element_data(node) else { continue };
            let child_doc = h.frames.by_iframe.get(&node).filter(|f| f.active).map(|f| f.doc);
            let children: Vec<NodeId> = match child_doc {
                Some(doc) => dom.document_element(doc).into_iter().collect(),
                None => dom.children(node).filter(|&c| dom.element_data(c).is_some()).collect(),
            };
            snapshot.nodes.push(DevToolsDomNode {
                node_id: node.0.get(),
                parent_id,
                depth,
                tag: el.tag.clone(),
                id_attr: el.id().unwrap_or("").to_string(),
                classes: el.classes.join(" "),
                attrs: el.attrs.iter().take(12)
                    .map(|attr| (attr.name.clone(), attr.value.chars().take(96).collect()))
                    .collect(),
                text_preview: preview(dom, node),
                child_count: children.len() as u32,
                is_iframe: el.tag == "iframe",
                has_shadow_root: el.shadow_root.is_some(),
            });
            stack.extend(children.into_iter().rev().map(|c| (c, Some(node.0.get()), depth.saturating_add(1))));
        }
        snapshot
    }

    /// The computed styles of element `node_id` and, when it has a box, its box model.
    /// An unknown, removed or never-styled node gives no entries.
    pub fn devtools_node_styles(&self, node_id: u32) -> (Vec<DevToolsStyleEntry>, Option<DevToolsBoxModel>) {
        let Some(node) = NonZeroU32::new(node_id).map(NodeId) else { return (Vec::new(), None) };
        let Some((style, tree, viewport)) = self.devtools_style_source(node) else { return (Vec::new(), None) };
        let layout = tree.find(layout_id(node));
        let cb = layout
            .and_then(|l| l.parent)
            .map_or(viewport, |p| Size::new(tree.nodes[p].content_box.width, tree.nodes[p].content_box.height));
        let grid = layout.and_then(|l| l.grid_tracks.as_ref().map(|(c, r)| (c.as_slice(), r.as_slice())));
        let entries: Vec<DevToolsStyleEntry> = STYLE_PROPERTIES.iter().map(|&name| DevToolsStyleEntry {
            name,
            value: serialize_computed_property_with_grid(style, layout.map(|l| l.border_box), layout.map(|l| l.content_box), cb, grid, name),
        }).collect();
        let value = |name: &str| entries.iter().find(|e| e.name == name).map_or(0.0, |e| px(&e.value));
        let boxes = layout.map(|l| DevToolsBoxModel {
            border_box: l.border_box,
            padding_box: l.padding_box,
            content_box: l.content_box,
            margin: EdgeSizes { top: value("margin-top"), right: value("margin-right"), bottom: value("margin-bottom"), left: value("margin-left") },
            padding: EdgeSizes {
                top: l.content_box.y - l.padding_box.y,
                right: l.padding_box.right() - l.content_box.right(),
                bottom: l.padding_box.bottom() - l.content_box.bottom(),
                left: l.content_box.x - l.padding_box.x,
            },
            border: EdgeSizes {
                top: l.padding_box.y - l.border_box.y,
                right: l.border_box.right() - l.padding_box.right(),
                bottom: l.border_box.bottom() - l.padding_box.bottom(),
                left: l.padding_box.x - l.border_box.x,
            },
        });
        (entries, boxes)
    }

    /// The element under `viewport_point`, through nested `<iframe>`s, with its highlight
    /// boxes. It only reads: no hover state changes and no event fires.
    pub fn devtools_hit_test(&mut self, viewport_point: Point) -> Option<DevToolsHighlightGeometry> {
        let hit = self.deep_hit_test(viewport_point)?;
        self.devtools_highlight_geometry(hit.node.0.get())
    }

    /// The boxes of element `node_id` in the top-level viewport's CSS pixels: its border box
    /// as scrolled and transformed, moved by the content box of every `<iframe>` around it,
    /// and the other three boxes from its edges. `None` for a node without a box.
    pub fn devtools_highlight_geometry(&self, node_id: u32) -> Option<DevToolsHighlightGeometry> {
        let node = NonZeroU32::new(node_id).map(NodeId)?;
        let (style, tree, viewport) = self.devtools_style_source(node)?;
        let layout = tree.find(layout_id(node))?;
        let mut border_box = tree.bounding_client_rect(layout_id(node))?;
        let mut frame = self.node_frame(node);
        for _ in 0..=crate::frames::MAX_IFRAME_DEPTH {
            let Some(iframe) = frame else { break };
            frame = self.node_frame(iframe);
            let holder: &PaintableTree = match frame {
                None => &self.host.paint_tree,
                Some(outer) => &self.host.frames.by_iframe.get(&outer)?.render.paint_tree,
            };
            let (outer, boxed) = (holder.bounding_client_rect(layout_id(iframe))?, holder.find(layout_id(iframe))?);
            border_box.x += outer.x + boxed.content_box.x - boxed.border_box.x;
            border_box.y += outer.y + boxed.content_box.y - boxed.border_box.y;
        }
        let cb = layout.parent.map_or(viewport, |p| Size::new(tree.nodes[p].content_box.width, tree.nodes[p].content_box.height));
        let grid = layout.grid_tracks.as_ref().map(|(c, r)| (c.as_slice(), r.as_slice()));
        let side = |name: &str| px(&serialize_computed_property_with_grid(style, Some(layout.border_box), Some(layout.content_box), cb, grid, name));
        let margin = EdgeSizes { top: side("margin-top"), right: side("margin-right"), bottom: side("margin-bottom"), left: side("margin-left") };
        let (b, p, c) = (layout.border_box, layout.padding_box, layout.content_box);
        let border = EdgeSizes { top: p.y - b.y, right: b.right() - p.right(), bottom: b.bottom() - p.bottom(), left: p.x - b.x };
        let padding = EdgeSizes { top: c.y - p.y, right: p.right() - c.right(), bottom: p.bottom() - c.bottom(), left: c.x - p.x };
        let padding_box = inset(border_box, border, 1.0);
        let el = self.host.page.dom.element_data(node)?;
        Some(DevToolsHighlightGeometry {
            node_id,
            tag: el.tag.clone(),
            id_attr: el.id().unwrap_or("").to_string(),
            classes: el.classes.join(" "),
            margin_box: inset(border_box, margin, -1.0),
            border_box,
            padding_box,
            content_box: inset(padding_box, padding, 1.0),
            margin,
            border,
            padding,
        })
    }

    /// The `style` attribute's declarations and the rules that match element `node_id`,
    /// highest cascade precedence first, each declaration saying whether another one beat
    /// it. One cascade for one element; rules inside a shadow tree's sheets keep the
    /// number of their sheet as their origin.
    pub fn devtools_matched_rules(&self, node_id: u32) -> DevToolsMatchedStyles {
        let h = &self.host;
        let dom = &h.page.dom;
        let Some((node, data)) = NonZeroU32::new(node_id).map(NodeId).and_then(|n| Some((n, dom.element_data(n)?))) else {
            return DevToolsMatchedStyles::default();
        };
        let inline_attr = data.attr("style").unwrap_or("").to_string();
        let inline = parse_inline_style(&inline_attr);
        let frame = self.node_frame(node).and_then(|f| h.frames.by_iframe.get(&f));
        let (doc_engine, styles, vp) = match frame {
            Some(f) => {
                let size = f.render.paint_tree.viewport;
                (&f.render.style_engine, &f.render.styles, ViewportCtx { width: size.width, height: size.height, ..h.media_ctx() })
            }
            None => (&h.engine, &h.styles, h.media_ctx()),
        };
        // A node of a shadow tree is matched in that tree's engine.
        let root = dom.subtree_root(node);
        let in_shadow = dom.shadow_host(root).is_some();
        let bare = StyleEngine::new();
        let engine = if in_shadow { h.shadow.shadow_engines.get(&root).unwrap_or(&bare) } else { doc_engine };
        let host_engine = data.shadow_root.and_then(|sr| h.shadow.shadow_engines.get(&sr));
        let manual = dom.parent(node).and_then(|p| dom.shadow_root(p)).is_some_and(|sr| h.shadow.manual_roots.contains(&sr));
        let slot = if manual { h.shadow.manual_assigned_slot(dom, node) } else { dom.assigned_slot(node) };
        let slot_engine = slot.and_then(|slot| h.shadow.shadow_engines.get(&dom.subtree_root(slot)).zip(Some(slot)));
        let top_layer = h.media.top_layer_set();
        let ctx = ShadowStyleCtx {
            parts: &[],
            host_engine: host_engine.map(|e| (e, ScopedElement::shadow_host(dom, node).with_top_layer(top_layer))),
            slotted_engine: slot_engine.map(|(e, slot)| (e, ScopedElement::new(dom, slot).with_top_layer(top_layer))),
        };
        // The query containers around the element, nearest last, at their last laid-out size.
        let mut ancestors = Vec::new();
        let mut at = dom.parent(node);
        let need_tree = engine.has_dynamic_container_queries();
        while let Some(n) = at {
            if let (Some(&size), Some(style)) = (styles.containers.get(&n), styles.elements.get(&n)) {
                ancestors.push(ContainerEntry { names: style.box_style.container_names.clone(), kind: style.box_style.container_type, size,
                    tree: need_tree.then(|| makepad_web_css::TreeCountCtx::for_element(ScopedElement::new(dom, n))) });
            }
            at = dom.parent(n).or_else(|| dom.shadow_host(n));
        }
        ancestors.reverse();
        let list = list_hint(data);
        let hints = list.as_ref().or(if frame.is_none() { h.page.table_hints.as_ref() } else { None });
        let (inline_decls, mut rules) = engine.inspect_matched_rules(
            ScopedElement::new(dom, node).with_top_layer(top_layer), &inline, vp, hints, ctx, ContainerScope { ancestors: &ancestors });
        // A frame's engine was made without sheet names: its sheets are numbered in order.
        if let Some(f) = frame.filter(|_| !in_shadow) {
            use crate::frame_render::FrameSheetSource;
            let mut origins = vec![RuleOriginKind::PresentationalHint];
            let mut tags = 0;
            for (spec, slot) in f.render.sheet_specs.iter().zip(&f.render.sheets.slots) {
                let origin = match &spec.source {
                    FrameSheetSource::Inline(_) => { tags += 1; RuleOriginKind::InlineStyleTag(tags) }
                    FrameSheetSource::Link(href) => RuleOriginKind::ExternalStylesheet(href.clone()),
                };
                if slot.sheet.is_some() { origins.push(origin); }
            }
            for rule in &mut rules {
                if let RuleOriginKind::InlineStyleTag(ordinal) = rule.origin {
                    if let Some(origin) = origins.get(ordinal) { rule.origin = origin.clone(); }
                }
            }
        }
        DevToolsMatchedStyles { inline_attr, inline_decls, rules }
    }

    /// Writes element `node_id`'s `style` attribute (an empty text removes it) as script
    /// would, then restyles, lays out and paints in the same turn: the returned events
    /// hold the new frame. An unknown node changes nothing.
    pub fn devtools_set_inline_style_attr(
        &mut self,
        node_id: u32,
        css_text: &str,
        measurer: &mut dyn TextMeasurer,
    ) -> Vec<RuntimeEvent> {
        let mut events = Vec::new();
        let node = NonZeroU32::new(node_id).map(NodeId).filter(|&n| self.host.page.dom.element_data(n).is_some());
        let Some(node) = node else { return events };
        self.host.clock.refresh_anim();
        let css = css_text.trim();
        crate::custom_elements_js::set_attr(&mut self.host, node, "style", (!css.is_empty()).then_some(css));
        self.host.dirty.style = true;
        let frame = self.node_frame(node);
        if let Some(frame) = frame.and_then(|f| self.host.frames.by_iframe.get_mut(&f)) {
            frame.render.dirty_style = true;
            self.host.dirty.layout = true;
        }
        self.settle(measurer, &mut events);
        self.devtools_end_turn();
        events
    }

    /// The element the console's `$0` names from the next evaluation on; `None` makes it
    /// `undefined`.
    pub fn devtools_set_inspected_node(&mut self, node_id: Option<u32>) {
        self.host.sub.devtools.inspected = node_id.and_then(NonZeroU32::new).map(NodeId);
    }

    /// The element `$0` names, while it is still in its document.
    pub fn devtools_inspected_node(&self) -> Option<u32> {
        let node = self.host.sub.devtools.inspected?;
        let dom = &self.host.page.dom;
        dom.element_data(node)?;
        dom.is_connected(self.host.owner_document(node), node).then(|| node.0.get())
    }

    /// Before a console evaluation: `$0` becomes the inspected element, or `undefined` once
    /// it left its document. Nothing happens in a realm where no element was ever inspected.
    pub(crate) fn devtools_bind_inspected(&mut self) {
        let dt = &self.host.sub.devtools;
        if dt.inspected.is_none() && !dt.console_vars[0] { return; }
        let node = self.devtools_inspected_node().and_then(NonZeroU32::new).map(NodeId);
        let Some(js) = &mut self.js else { return };
        let _ = js.with_context(Some(&mut self.host), |cx| with_host(cx, |vm, h| {
            let value = node.map_or(JsValue::UNDEFINED, |n| h.wrap_node(vm, n));
            bind_console_var(vm, h, 0, value);
            Ok(())
        }));
    }

    /// Where `node`'s style and boxes live: the page's own, or the rendering of the
    /// `<iframe>` whose document holds it, with that document's viewport size.
    fn devtools_style_source(&self, node: NodeId) -> Option<(&ComputedStyle, &PaintableTree, Size)> {
        let h = &self.host;
        h.page.dom.element_data(node)?;
        match self.node_frame(node) {
            None if h.page.dom.is_connected(h.page.doc, node) => Some((h.styles.elements.get(&node)?, &h.paint_tree, h.viewport)),
            None => None,
            Some(iframe) => {
                let render = &h.frames.by_iframe.get(&iframe)?.render;
                let viewport = render.paint_tree.viewport;
                Some((render.styles.elements.get(&node)?, &render.paint_tree, viewport))
            }
        }
    }
}
