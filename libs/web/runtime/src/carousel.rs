#![forbid(unsafe_code)]
//! CSS Overflow 5 carousels, the box half: which elements generate a `::scroll-marker-group`,
//! `::scroll-marker`, `::column::scroll-marker` or `::scroll-button()` box, the computed style
//! of each with the state its trailing pseudo-classes test (`:target-current`, `:disabled`,
//! `:hover`, ...), its persistent layout id, and where the builder puts it: the group before
//! or after its scroll container (first or last child of the root for the viewport's), the
//! buttons right after the scroll container, and each marker built where its originating
//! element is, so its counters read as they do there.
//!
//! Cost: one flag test on a page whose CSS never names a carousel feature. Otherwise one walk
//! of the rendered elements per restyle, with one cascade per element for each carousel
//! pseudo-element the sheets have rules for, and per scroll container for its group.

use super::{element_node, flat_kids, is_replaced, Builder, Replacement, Styles};
use crate::dom_adapter::ScopedElement;
use crate::interaction::carousel_active::{self, CarouselState};
use crate::js_host::WebHost;
use makepad_web_css::{
    BoxStyle, ComputedStyle, ContainerEntry, ContainerScope, ContainerType, Content, Display, Overflow, Position, PseudoElemState, PseudoElement,
    ScrollMarkerGroupMode, ScrollMarkerGroupPos, StyleEngine, ViewportCtx,
};
use makepad_web_dom::{Dom, NodeId, MAX_TREE_DEPTH};
use makepad_web_layout::{LayoutInputNode, LayoutNodeId, PaintableTree, PaintNode};
use makepad_web_types::Rect;
use std::collections::HashMap;
use std::sync::OnceLock;

/// What the HTML user-agent sheet gives the carousel pseudo-elements, added as zero-specificity
/// hints in front of the author sheets until the shared UA sheet carries them: a group is a block
/// with layout containment and, in flow, size containment; a scroll button looks like a `<button>` and a
/// scroll marker like a link.
pub(crate) const CAROUSEL_UA_CSS: &str = "*::scroll-marker-group{display:block;contain:layout size !important}*::scroll-button(*){display:inline-block;box-sizing:border-box;font-size:13.333px;\
line-height:normal;text-align:center;text-transform:none;text-indent:0;white-space:normal;font-weight:normal;\
font-style:normal;cursor:default;padding:1px 6px;border:2px solid buttonborder;color:buttontext;\
background-color:buttonface}*::scroll-marker{color:linktext;text-decoration:underline;cursor:pointer}\
*::column::scroll-marker{color:linktext;text-decoration:underline;cursor:pointer}";

/// The parent style a marker computes against: it inherits from its originating element, but its
/// box is the group's child, so the group decides whether its `display` is blockified.
fn in_group<'s>(origin: &'s ComputedStyle, group: &ComputedStyle) -> std::borrow::Cow<'s, ComputedStyle> {
    let blockify = group.box_style.blockify_children;
    let id = makepad_web_css::PropId::Interactivity;
    let origin_interactivity = origin.inherited.ext.as_ref().and_then(|e| e.extra(id));
    let group_interactivity = group.inherited.ext.as_ref().and_then(|e| e.extra(id));
    if origin.box_style.blockify_children == blockify && origin_interactivity == group_interactivity {
        return std::borrow::Cow::Borrowed(origin);
    }
    let mut parent = origin.clone();
    parent.box_style.blockify_children = blockify;
    if origin_interactivity != group_interactivity {
        let ext = std::sync::Arc::make_mut(&mut parent.inherited).ext.get_or_insert_with(Default::default);
        std::sync::Arc::make_mut(ext).set_extra(id, group_interactivity.map(str::to_owned));
    }
    std::borrow::Cow::Owned(parent)
}

/// An out-of-flow `::scroll-marker-group` keeps the UA sheet's layout containment but not its
/// size containment, so it sizes to its markers.
fn out_of_flow_containment(group: &mut ComputedStyle) {
    let Some(ext) = group.box_style.ext.as_mut() else { return };
    let Some(contain) = ext.extra(makepad_web_css::PropId::Contain) else { return };
    let kept: Vec<&str> = contain.split_ascii_whitespace().filter(|w| !matches!(*w, "size" | "inline-size")).collect();
    let kept = if kept.is_empty() { "none".to_string() } else { kept.join(" ") };
    ext.set_extra(makepad_web_css::PropId::Contain, Some(kept));
}

/// The four buttons a scroll container can generate, in box order (CSS Overflow 5 §4.1).
pub(crate) const BUTTONS: [PseudoElement; 4] = [
    PseudoElement::ScrollButtonBlockStart,
    PseudoElement::ScrollButtonInlineStart,
    PseudoElement::ScrollButtonInlineEnd,
    PseudoElement::ScrollButtonBlockEnd,
];

/// A carousel pseudo-element, by what it stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CarouselTarget {
    /// The `::scroll-marker-group` of a scroll container.
    Group { scroller: NodeId },
    ElementMarker { scroller: NodeId, target: NodeId },
    ColumnMarker { scroller: NodeId, multicol: NodeId, column_idx: usize },
    ScrollButton { scroller: NodeId, dir: PseudoElement },
    /// A link of a `scroll-target-group: auto` element whose fragment names `target`.
    AnchorTarget { group: NodeId, anchor: NodeId, target: NodeId },
}

impl CarouselTarget {
    /// The scroll container (or, for an anchor, the `scroll-target-group` element) it serves.
    pub(crate) fn scroller(self) -> NodeId {
        match self {
            Self::Group { scroller } | Self::ElementMarker { scroller, .. } | Self::ColumnMarker { scroller, .. }
            | Self::ScrollButton { scroller, .. } => scroller,
            Self::AnchorTarget { group, .. } => group,
        }
    }

    /// The element that owns the box: events, `elementFromPoint` and `:hover` see it. A
    /// marker belongs to its originating item or multicol element.
    pub(crate) fn owner(self) -> NodeId {
        match self {
            Self::ElementMarker { target, .. } | Self::ColumnMarker { multicol: target, .. } => target,
            Self::AnchorTarget { anchor, .. } => anchor,
            other => other.scroller(),
        }
    }

    pub(crate) fn is_marker(self) -> bool {
        matches!(self, Self::ElementMarker { .. } | Self::ColumnMarker { .. })
    }
}

type SnapAlign = (crate::cssom_runtime::ScrollAlign, crate::cssom_runtime::ScrollAlign);

fn snap_align(style: &ComputedStyle) -> SnapAlign {
    use crate::cssom_runtime::ScrollAlign;
    let value = style.box_style.ext.as_ref().and_then(|e| e.extra(makepad_web_css::PropId::ScrollSnapAlign));
    let mut parts = value.unwrap_or("none").split_ascii_whitespace().map(|w| match w {
        "center" => ScrollAlign::Center, "end" => ScrollAlign::End, _ => ScrollAlign::Start,
    });
    let block = parts.next().unwrap_or_default();
    (block, parts.next().unwrap_or(block))
}

/// One generated box: its persistent layout id, what it is and its computed style.
#[derive(Clone, Debug)]
pub(crate) struct CarouselBox {
    pub id: LayoutNodeId,
    pub target: CarouselTarget,
    pub snap: SnapAlign,
    pub style: ComputedStyle,
}

/// The carousel boxes one element generates.
#[derive(Clone, Debug, Default)]
pub(crate) struct ScrollerBoxes {
    pub pos: ScrollMarkerGroupPos,
    pub mode: ScrollMarkerGroupMode,
    /// True for the root element, whose scroll container is the viewport.
    pub is_root: bool,
    /// True when the element is a scroll container (its buttons can enable).
    pub scrolls: bool,
    pub group: Option<CarouselBox>,
    /// The group's markers in tree order, including columns of nested multicol elements.
    pub markers: Vec<CarouselBox>,
    pub buttons: Vec<CarouselBox>,
    /// Column origins and counts seen during restyle. Layout may fragment them differently.
    pub columns_seen: Vec<(NodeId, usize)>,
}

/// The carousel boxes of a document, rebuilt with every restyle.
#[derive(Clone, Debug, Default)]
pub(crate) struct CarouselStyles {
    pub scrollers: HashMap<NodeId, ScrollerBoxes>,
    /// The keys of `scrollers` in tree order.
    pub order: Vec<NodeId>,
    /// A marker's originating element to its scroll container and index in its group.
    pub marker_of: HashMap<NodeId, (NodeId, usize)>,
    /// The `scroll-target-group: auto` elements, in tree order.
    pub target_groups: Vec<NodeId>,
    /// The DOM generation the boxes were computed for.
    pub dom_gen: u64,
}

impl CarouselStyles {
    pub(crate) fn is_empty(&self) -> bool {
        self.scrollers.is_empty() && self.target_groups.is_empty()
    }

    /// The box of `target`, when the document generates it.
    pub(crate) fn find(&self, target: CarouselTarget) -> Option<&CarouselBox> {
        let boxes = self.scrollers.get(&target.scroller())?;
        boxes.group.iter().chain(&boxes.markers).chain(&boxes.buttons).find(|b| b.target == target)
    }
}

/// True when a pseudo-element style generates a box: some `content` and a display.
pub(crate) fn generates(style: &ComputedStyle) -> bool {
    style.box_style.display != Display::None
        && (matches!(style.box_style.content, Content::Text(_) | Content::Items(_))
            || super::build_images::content_image(&style.box_style).is_some())
}

/// The style of a pseudo-element no rule matches: inherited from its originating element,
/// everything else initial, `display: inline`.
fn inherit_only(parent: &ComputedStyle) -> ComputedStyle {
    ComputedStyle {
        inherited: parent.inherited.clone(),
        box_style: BoxStyle { display: Display::Inline, ..BoxStyle::default() },
        custom_properties: parent.custom_properties.clone(),
    }
}

/// CSS Overflow 3 §3.2: the `body` whose overflow the viewport takes. Neither the root nor the
/// `body` may apply containment (as engines rule it), which layout does not check yet.
fn propagated_body(dom: &Dom, styles: &Styles, root: NodeId) -> Option<NodeId> {
    let rs = &styles.elements.get(&root)?.box_style;
    let visible = |bs: &BoxStyle| bs.overflow_x == Overflow::Visible && bs.overflow_y == Overflow::Visible;
    let uncontained = |bs: &BoxStyle| bs.container_type == ContainerType::Normal
        && bs.ext.as_deref().and_then(|e| e.extra(makepad_web_css::PropId::Contain)).is_none_or(|c| c == "none");
    if !dom.element_data(root)?.is_html("html") || rs.display == Display::None || !visible(rs) || !uncontained(rs) {
        return None;
    }
    let body = dom.children(root).find(|&c| dom.element_data(c).is_some_and(|e| e.is_html("body")))?;
    let bs = &styles.elements.get(&body)?.box_style;
    (!matches!(bs.display, Display::None | Display::Contents) && uncontained(bs) && !visible(bs)).then_some(body)
}

/// The nearest scroll container each kind of box below an element scrolls with: an in-flow
/// box its nearest scrolling ancestor, an absolutely positioned or fixed one the nearest above
/// its containing block (`None`: the viewport does not scroll a fixed box).
#[derive(Clone, Copy, Default)]
struct Scope {
    flow: Option<NodeId>,
    abs: Option<NodeId>,
    fixed: Option<NodeId>,
}

/// Ancestor query containers, outermost first. Only the document element may query its own size.
pub(crate) fn pseudo_containers(styles: &Styles, base: &Styles, dom: &Dom, doc: NodeId, node: NodeId, need_tree: bool) -> Vec<ContainerEntry> {
    if styles.containers.is_empty() {
        return Vec::new();
    }
    let mut entries = crate::style_patch::container_ancestors_in(styles, base, dom, node, need_tree);
    if Some(node) == dom.document_element(doc) {
        if let (Some(&size), Some(style)) = (styles.containers.get(&node), base.elements.get(&node).or_else(|| styles.elements.get(&node))) {
            let bs = &style.box_style;
            entries.push(ContainerEntry { names: bs.container_names.clone(), kind: bs.container_type, size,
                tree: need_tree.then(|| makepad_web_css::TreeCountCtx::for_element(ScopedElement::new(dom, node))) });
        }
    }
    entries
}

/// Column rectangles are in document coordinates, including those on anonymous fieldset content.
pub(crate) fn column_boxes_of<'a>(tree: &'a PaintableTree, n: &'a PaintNode) -> &'a [Rect] {
    if !n.column_boxes.is_empty() { return &n.column_boxes; }
    n.children.iter().map(|&i| &tree.nodes[i])
        .find(|c| c.id.is_none() && !c.column_boxes.is_empty())
        .map_or(&[], |c| c.column_boxes.as_slice())
}

fn specifies_columns(bs: &BoxStyle) -> bool {
    use makepad_web_css::PropId::{ColumnCount, ColumnWidth};
    bs.ext.as_deref().is_some_and(|e| [ColumnCount, ColumnWidth].iter().any(|id| e.extra(*id).is_some_and(|v| v != "auto")))
}

/// The walk that finds a document's carousel boxes.
struct Walk<'a> {
    dom: &'a Dom,
    styles: &'a Styles,
    base_styles: &'a Styles,
    doc: NodeId,
    engine: &'a StyleEngine,
    shadow: &'a crate::shadow_js::DocumentShadow,
    tree: &'a PaintableTree,
    vp: ViewportCtx,
    state: &'a mut CarouselState,
    ua: OnceLock<StyleEngine>,
    body: Option<NodeId>,
    markers: bool,
    columns: bool,
    buttons: bool,
    out: CarouselStyles,
}

impl Walk<'_> {
    fn pseudo_style(&self, node: NodeId, style: &ComputedStyle, pe: PseudoElement, state: PseudoElemState) -> Option<ComputedStyle> {
        let ua = self.ua.get_or_init(StyleEngine::new);
        let engine = crate::style_parallel::engine_for_node(self.dom, node, self.engine, &self.shadow.shadow_engines, ua);
        let cq = pseudo_containers(self.styles, self.base_styles, self.dom, self.doc, node, engine.has_dynamic_container_queries());
        engine.compute_pseudo_style_with_state(ScopedElement::new(self.dom, node), pe, style, self.vp, state, ContainerScope { ancestors: &cq })
    }

    fn visit(&mut self, node: NodeId, scope: Scope, depth: usize) {
        let (dom, styles) = (self.dom, self.styles);
        let (Some(data), Some(style)) = (dom.element_data(node), styles.elements.get(&node)) else { return };
        let bs = &style.box_style;
        if bs.display == Display::None {
            return;
        }
        let is_root = depth == 0;
        let nearest = match bs.position {
            Position::Absolute => scope.abs,
            Position::Fixed => scope.fixed,
            _ => scope.flow,
        };
        let scrolls = is_root || (bs.is_scroll_container() && Some(node) != self.body);
        if let Some(scroller) = nearest.filter(|s| !is_root && self.out.scrollers.get(s).is_some_and(|b| b.group.is_some())) {
            self.marker(node, style, scroller);
            if self.columns && !scrolls && specifies_columns(bs) {
                let own_columns = self.out.scrollers[&scroller].columns_seen.first().is_some_and(|&(_, count)| count > 0);
                let multicol_fieldset = dom.element_data(scroller).is_some_and(|el| el.is_html("fieldset"))
                    && styles.elements.get(&scroller).is_some_and(|s| specifies_columns(&s.box_style));
                if !own_columns && !multicol_fieldset {
                    self.column_markers(node, style, scroller);
                }
            }
        }
        if scrolls {
            self.scroller(node, style, is_root);
        }
        if self.buttons {
            self.scroll_buttons(node, style, scrolls, is_root);
        }
        if style.box_style.scroll_target_group() {
            self.out.target_groups.push(node);
        }
        if is_replaced(data) || depth >= MAX_TREE_DEPTH {
            return;
        }
        let flow = if scrolls { Some(node) } else { nearest };
        let fixed_cb = bs.establishes_abs_cb();
        let next = Scope {
            flow,
            abs: if is_root || fixed_cb || bs.position != Position::Static { flow } else { scope.abs },
            fixed: if is_root { None } else if fixed_cb { flow } else { scope.fixed },
        };
        for child in flat_kids(dom, node, data, self.shadow) {
            if dom.element_data(child).is_some() {
                self.visit(child, next, depth + 1);
            }
        }
    }

    fn entry(&mut self, node: NodeId, is_root: bool) -> &mut ScrollerBoxes {
        if !self.out.scrollers.contains_key(&node) {
            self.out.order.push(node);
        }
        self.out.scrollers.entry(node).or_insert_with(|| ScrollerBoxes { is_root, ..ScrollerBoxes::default() })
    }

    /// A scroll container's `::scroll-marker-group` and `::column::scroll-marker`s.
    fn scroller(&mut self, node: NodeId, style: &ComputedStyle, is_root: bool) {
        let (pos, mode) = style.box_style.scroll_marker_group();
        if pos == ScrollMarkerGroupPos::None {
            return;
        }
        let target = CarouselTarget::Group { scroller: node };
        let state = self.state.pseudo_state(target);
        let mut group = self.pseudo_style(node, style, PseudoElement::ScrollMarkerGroup, state).unwrap_or_else(|| inherit_only(style));
        if group.box_style.display == Display::None {
            return;
        }
        if matches!(group.box_style.position, Position::Absolute | Position::Fixed) {
            out_of_flow_containment(&mut group);
        }
        let id = self.state.id_for(target);
        let entry = self.entry(node, is_root);
        (entry.pos, entry.mode, entry.scrolls) = (pos, mode, true);
        entry.group = Some(CarouselBox { id, target, style: group, snap: Default::default() });
        if self.columns { self.column_markers(node, style, node); }
    }

    fn column_markers(&mut self, node: NodeId, style: &ComputedStyle, scroller: NodeId) {
        let count = self.tree.find(super::layout_id(node)).map_or(0, |n| column_boxes_of(self.tree, n).len());
        let boxes = self.out.scrollers.get_mut(&scroller).expect("existing marker group");
        boxes.columns_seen.push((node, count));
        if count == 0 { return; }
        let parent = in_group(style, &boxes.group.as_ref().expect("existing group style").style);
        let snap = self.pseudo_style(node, style, PseudoElement::Column, Default::default())
            .as_ref().map(snap_align).unwrap_or_default();
        let active = self.state.active_by_group.get(&scroller).copied().unwrap_or(0);
        for column_idx in 0..count {
            let target = CarouselTarget::ColumnMarker { scroller, multicol: node, column_idx };
            let state = self.state.marker_state(target, self.out.scrollers[&scroller].markers.len(), active);
            let Some(ms) = self.pseudo_style(node, &parent, PseudoElement::ColumnScrollMarker, state).filter(generates) else { continue };
            let id = self.state.id_for(target);
            self.out.scrollers.get_mut(&scroller).unwrap().markers.push(CarouselBox { id, target, style: ms, snap });
        }
    }

    /// `node`'s `::scroll-marker`, in the group of its nearest scroll container.
    fn marker(&mut self, node: NodeId, style: &ComputedStyle, scroller: NodeId) {
        if !self.markers {
            return;
        }
        let index = self.out.scrollers.get(&scroller).map_or(0, |b| b.markers.len());
        let target = CarouselTarget::ElementMarker { scroller, target: node };
        let active = self.state.active_by_group.get(&scroller).copied().unwrap_or(0);
        let state = self.state.marker_state(target, index, active);
        let group = self.out.scrollers.get(&scroller).and_then(|b| b.group.as_ref());
        let parent = group.map_or(std::borrow::Cow::Borrowed(style), |g| in_group(style, &g.style));
        let Some(ms) = self.pseudo_style(node, &parent, PseudoElement::ScrollMarker, state).filter(generates) else { return };
        let id = self.state.id_for(target);
        if let Some(boxes) = self.out.scrollers.get_mut(&scroller) {
            boxes.markers.push(CarouselBox { id, target, style: ms, snap: snap_align(style) });
            self.out.marker_of.insert(node, (scroller, index));
        }
    }

    /// The `::scroll-button()`s of `node`, disabled where it cannot scroll further.
    fn scroll_buttons(&mut self, node: NodeId, style: &ComputedStyle, scrolls: bool, is_root: bool) {
        for dir in BUTTONS {
            let target = CarouselTarget::ScrollButton { scroller: node, dir };
            let mut state = self.state.pseudo_state(target);
            state.disabled = !scrolls || carousel_active::button_disabled(self.tree, node, is_root, style, dir);
            let Some(bs) = self.pseudo_style(node, style, dir, state).filter(generates) else { continue };
            self.state.disabled.insert((node, dir), state.disabled);
            let id = self.state.id_for(target);
            let entry = self.entry(node, is_root);
            entry.scrolls = scrolls;
            entry.buttons.push(CarouselBox { id, target, style: bs, snap: Default::default() });
        }
    }

    /// Settles each group's active marker in range and restyles the markers whose
    /// `:target-*` state that moved.
    fn finish(mut self) -> CarouselStyles {
        let order = self.out.order.clone();
        for scroller in order {
            let count = self.out.scrollers.get(&scroller).map_or(0, |b| b.markers.len());
            if count == 0 {
                continue;
            }
            let stored = self.state.active_by_group.get(&scroller).copied().unwrap_or(0);
            let active = stored.min(count - 1);
            self.state.active_by_group.insert(scroller, active);
            if active == stored {
                continue;
            }
            let restyle: Vec<(usize, CarouselTarget)> =
                self.out.scrollers[&scroller].markers.iter().enumerate().map(|(i, b)| (i, b.target)).collect();
            let group = self.out.scrollers[&scroller].group.as_ref().map(|g| g.style.clone());
            for (i, target) in restyle {
                let (node, pe) = match target {
                    CarouselTarget::ElementMarker { target, .. } => (target, PseudoElement::ScrollMarker),
                    _ => (target.owner(), PseudoElement::ColumnScrollMarker),
                };
                let Some(origin) = self.styles.elements.get(&node) else { continue };
                let parent = group.as_ref().map_or(std::borrow::Cow::Borrowed(origin), |g| in_group(origin, g));
                let state = self.state.marker_state(target, i, active);
                if let Some(ms) = self.pseudo_style(node, &parent, pe, state) {
                    if let Some(b) = self.out.scrollers.get_mut(&scroller).and_then(|b| b.markers.get_mut(i)) {
                        b.style = ms;
                    }
                }
            }
        }
        self.out
    }
}

/// Recomputes the document's carousel boxes after a restyle (called from the end of every
/// `WebHost::restyle`). Nothing but a flag test on a page without carousel CSS.
pub(crate) fn restyle_carousels(host: &mut WebHost) {
    if !host.page.traits.carousel {
        if !host.page.pictures.carousel.is_empty() || host.input.carousel.has_groups() {
            host.page.pictures.carousel = CarouselStyles::default();
            host.dirty.style |= carousel_active::update_anchors(host);
            host.input.carousel.drop_boxes();
        }
        return;
    }
    let mut state = std::mem::take(&mut host.input.carousel);
    state.hit_map.clear();
    let engine = &host.engine;
    let has = |pe: PseudoElement| {
        engine.has_pseudo_rules(pe) || host.shadow.shadow_engines.values().any(|e| e.has_pseudo_rules(pe))
    };
    let (markers, columns) = (has(PseudoElement::ScrollMarker), has(PseudoElement::ColumnScrollMarker));
    let buttons = BUTTONS.iter().chain([PseudoElement::ScrollButtonAny].iter()).any(|&pe| has(pe));
    let root = host.page.dom.document_element(host.page.doc);
    let mut out = {
        let mut walk = Walk {
            dom: &host.page.dom, doc: host.page.doc, styles: &host.styles, base_styles: &host.base_styles,
            engine, shadow: &host.shadow, tree: &host.paint_tree,
            vp: host.media_ctx(), state: &mut state, ua: OnceLock::new(), body: None,
            markers, columns, buttons, out: CarouselStyles::default(),
        };
        if let Some(root) = root {
            walk.body = propagated_body(walk.dom, walk.styles, root);
            walk.visit(root, Scope::default(), 0);
        }
        walk.finish()
    };
    out.dom_gen = host.page.dom.generation();
    state.retain_for(&out);
    for b in out.scrollers.values().flat_map(|b| b.group.iter().chain(&b.markers).chain(&b.buttons)) {
        state.hit_map.insert(b.id, b.target);
    }
    state.needs_reconcile = true;
    host.page.pictures.carousel = out;
    host.input.carousel = state;
}

/// The picture URLs `style` names: background and mask layers and a `content` image.
fn style_urls(style: &ComputedStyle, out: &mut Vec<String>) {
    use makepad_web_css::BackgroundImage;
    let bs = &style.box_style;
    let layers = bs.background_images.iter().chain(bs.mask.iter().flat_map(|m| &m.images));
    out.extend(layers.filter_map(|i| if let BackgroundImage::Url(raw) = i { Some(raw.clone()) } else { None }));
    out.extend(super::build_images::content_image(bs).map(|s| s.url));
}

/// The `list-style-image` of an element style, unless `none`.
pub(crate) fn list_style_image(style: &ComputedStyle) -> Option<&str> {
    style.inherited.ext.as_deref()?.extra(makepad_web_css::PropId::ListStyleImage).filter(|v| !v.eq_ignore_ascii_case("none"))
}

/// Asks for the pictures that styles name outside the maps `register_background_images` reads:
/// list item markers' `list-style-image`, `::first-line` backgrounds and the carousel
/// pseudo-elements' images. Nothing on a page whose CSS names none of them.
pub(crate) fn request_list_style_images(host: &mut WebHost) {
    let carousel = &host.page.pictures.carousel;
    let check_styles = host.page.traits.extra_images || host.styles.has_extra_images;
    if !check_styles && carousel.is_empty() {
        return;
    }
    let mut raws = Vec::new();
    if check_styles {
        for style in host.styles.elements.values() {
            if style.box_style.display == Display::ListItem {
                if let Some(css) = list_style_image(style) {
                    raws.extend(super::build_images::image_list_sources(css).into_iter().flatten().map(|s| s.url));
                }
            }
            if let Some(line) = style.box_style.ext.as_deref().and_then(|e| e.first_line.as_deref()) {
                style_urls(line, &mut raws);
            }
        }
    }
    let boxes = carousel.scrollers.values().flat_map(|b| b.group.iter().chain(&b.markers).chain(&b.buttons));
    let mut unoriented = false;
    for b in boxes {
        style_urls(&b.style, &mut raws);
        unoriented |= b.style.inherited.image_orientation() == makepad_web_css::ImageOrientation::None;
    }
    for raw in raws {
        if raw.trim().is_empty() || host.page.pictures.background_urls.contains_key(&raw) {
            continue;
        }
        if let Ok(url) = makepad_web_net::Url::parse_with_base(&raw, &host.page.base) {
            let index = host.request_image(url);
            host.page.pictures.background_urls.insert(raw, index);
        }
    }
    if unoriented && !host.page.pictures.wants_unoriented {
        host.page.pictures.wants_unoriented = true;
        host.upload_unoriented_pictures();
    }
}

/// [`request_list_style_images`] scoped strictly to the updated `nodes` (O(|nodes|)),
/// without gating on `traits.extra_images` so inline styles authored on detached nodes
/// before insertion still request their `list-style-image` / `::first-line` URLs.
pub(crate) fn request_list_style_images_for(host: &mut WebHost, nodes: &[NodeId]) {
    let mut raws = Vec::new();
    for &n in nodes {
        let Some(style) = host.styles.elements.get(&n) else { continue };
        if style.box_style.display == Display::ListItem {
            if let Some(css) = list_style_image(style) {
                raws.extend(super::build_images::image_list_sources(css).into_iter().flatten().map(|s| s.url));
            }
        }
        if let Some(line) = style.box_style.ext.as_deref().and_then(|e| e.first_line.as_deref()) {
            style_urls(line, &mut raws);
        }
    }
    for raw in raws {
        if raw.trim().is_empty() || host.page.pictures.background_urls.contains_key(&raw) {
            continue;
        }
        host.page.traits.extra_images = true;
        if let Ok(url) = makepad_web_net::Url::parse_with_base(&raw, &host.page.base) {
            let index = host.request_image(url);
            host.page.pictures.background_urls.insert(raw, index);
        }
    }
}

/// The live style of a carousel pseudo-element of `node` (`getComputedStyle(el, "::scroll-*")`):
/// `which` names it the way a selector does, physical scroll buttons included.
pub(crate) fn carousel_pseudo_style(h: &WebHost, node: NodeId, which: PseudoElement) -> Option<ComputedStyle> {
    let carousel = &h.page.pictures.carousel;
    if carousel.dom_gen != h.page.dom.generation() {
        return None;
    }
    match which {
        PseudoElement::ScrollMarkerGroup => carousel.scrollers.get(&node)?.group.as_ref().map(|b| b.style.clone()),
        PseudoElement::ScrollMarker => {
            let &(scroller, index) = carousel.marker_of.get(&node)?;
            Some(carousel.scrollers.get(&scroller)?.markers.get(index)?.style.clone())
        }
        pe if pe.is_scroll_button() => {
            let boxes = carousel.scrollers.get(&node)?;
            let origin = h.styles.elements.get(&node)?;
            let (mode, dir) = (origin.inherited.writing_mode(), origin.inherited.direction);
            let edge = pe.scroll_button_edge(mode, dir)?;
            boxes.buttons.iter().find(|b| match b.target {
                CarouselTarget::ScrollButton { dir: d, .. } => d.scroll_button_edge(mode, dir) == Some(edge),
                _ => false,
            }).map(|b| b.style.clone())
        }
        _ => None,
    }
}

#[path = "carousel_build.rs"]
mod build;


#[cfg(test)]
#[path = "carousel_tests.rs"]
mod tests;
