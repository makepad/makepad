#![forbid(unsafe_code)]
//! What a view transition captures of a laid-out document (CSS View Transitions 1 §5, 7): for
//! every named element its painted content as display items, its border box and the matrix that
//! puts it in the viewport, and what is left of the document without them.
//!
//! A capture is cut out of one display list. Each captured box gets an opacity no page has, so
//! the painter makes it a stacking context and brackets its content (its mask, clip and filter
//! inside, its transform and blending outside) in a `PushOpacity` that names it.
//!
//! Cost: one display list of the whole document and one walk over it.
use crate::cssom_view_js::bounding_rect;
use crate::elem_bindings::each_box_fragment;
use crate::tree_build::{dom_node, layout_id};
use crate::view_transitions_tree::inverse;
use makepad_web_css::{forms_stacking_context, ComputedStyle, Display, PropId};
use makepad_web_dom::{Dom, NodeId};
use makepad_web_layout::{LayoutNodeId, PaintContent, PaintableTree};
use makepad_web_paint::{from_affine, mul4, Mat4};
use makepad_web_types::{BorderRadii, Color, DisplayItem, DisplayList, FontSpec, ImageHandle, Point, Rect, Size};
use std::collections::HashMap;
use std::sync::Arc;

pub(crate) const IDENTITY: Mat4 = [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.];

/// One captured element.
pub(crate) struct Image {
    /// The border box in the coordinates of `items`.
    pub rect: Rect,
    /// From those coordinates to the snapshot containing block's: the viewport, or the padding
    /// box of the scope.
    pub matrix: Mat4,
    pub items: Vec<DisplayItem>,
    /// Whether only its box shows: the root's image is the viewport, an element's is all it paints.
    pub clipped: bool,
}

impl Image {
    pub(crate) fn size(&self) -> Size { Size::new(self.rect.width, self.rect.height) }
}

/// An element to cut out of the list of its document.
pub(crate) struct Cut {
    pub node: NodeId,
    /// The scope whose transition captures it, or the document; `None` for a scope that none does.
    pub captured_by: Option<NodeId>,
    /// Whether it is the scope of a transition, and what shows in its place.
    pub scope: Option<Shown>,
}

/// What a scope paints during its transition.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Shown {
    /// Itself: the transition has not begun.
    Page,
    /// Its old painting, while the update callback runs.
    Still,
    /// What no transition captures, then the pseudo-element tree.
    Tree,
}

/// Where a scope's tree goes.
pub(crate) struct Place {
    /// The boxes of the scope in the coordinates its content is painted in.
    pub border_box: Rect,
    pub padding_box: Rect,
    /// From those coordinates to the viewport's.
    pub matrix: Mat4,
}

/// The captured elements of one document state and the rest of its display list.
pub(crate) struct Capture {
    pub images: HashMap<NodeId, Image>,
    /// The captured elements, back to front.
    pub order: Vec<NodeId>,
    pub rest: Vec<DisplayItem>,
    /// The scopes, whose trees stand in the items as a [`placeholder`].
    pub places: HashMap<NodeId, Place>,
    pub viewport: Rect,
    /// The colour of the canvas, which no item paints.
    pub background: Color,
    pub fonts: Vec<FontSpec>,
    pub text_arena: String,
}

const PLACEHOLDER: u64 = 1 << 61;

/// Stands for what the transition of `scope`, an element or the document of a frame, draws.
pub(crate) fn placeholder(scope: NodeId) -> ImageHandle { ImageHandle(PLACEHOLDER | u64::from(scope.0.get())) }

/// The scope an image stands for.
fn place_of(image: ImageHandle) -> Option<NodeId> {
    if image.0 >> 32 != PLACEHOLDER >> 32 { return None; }
    std::num::NonZeroU32::new(image.0 as u32).map(NodeId)
}

/// `view-transition-name`, or another extra property of a box, when it is not the initial value.
pub(crate) fn extra(style: &ComputedStyle, prop: PropId) -> Option<&str> {
    style.box_style.ext.as_ref()?.extra(prop)
}

/// A value below 1 that no page style is likely to hold: the opacity that names box `k`.
fn tag(k: usize) -> f32 { f32::from_bits(0x3E9A_5A01 + 2 * k as u32) }

/// Cuts `cuts` out of `tree`, laid out from a document of `dom`; `root`, when it is given, is the
/// captured document element: everything the others leave. `framed`: the document is in a frame,
/// with a canvas that shows through where its root and body set no colour. The tree is unchanged
/// afterwards.
pub(crate) fn capture(
    dom: &Dom, tree: &mut PaintableTree, owners: &HashMap<LayoutNodeId, NodeId>, viewport: Size, framed: bool, cuts: Vec<Cut>, root: Option<NodeId>,
) -> Capture {
    let mut boxes: Vec<Boxed> = cuts.into_iter().filter_map(|cut| Some(Boxed { at: tree.index_of(layout_id(cut.node))?, cut, opacity: 1. })).collect();
    // An inline box is in pieces: one on each line, and the blocks that split it.
    let mut pieces: Vec<(usize, usize)> = Vec::new();
    let mut rects: Vec<Rect> = Vec::new();
    for (k, b) in boxes.iter().enumerate() {
        pieces.push((k, b.at));
        if tree.nodes[b.at].content != PaintContent::Inline {
            rects.push(tree.nodes[b.at].border_box);
            continue;
        }
        let mut parts = Vec::new();
        each_box_fragment(tree, dom, b.cut.node, |i, line| {
            parts.push(line.unwrap_or(tree.nodes[i].border_box));
            let own = tree.nodes[i].id == tree.nodes[b.at].id || tree.nodes[i].style.box_style.fx.opacity >= 1.;
            if own && !pieces.contains(&(k, i)) { pieces.push((k, i)); }
        });
        rects.push(if parts.is_empty() { tree.nodes[b.at].border_box } else { bounding_rect(&parts) });
    }
    pieces.retain(|&(k, i)| boxes.iter().enumerate().all(|(other, b)| other == k || b.at != i));
    let by_node: HashMap<NodeId, usize> = boxes.iter().map(|b| (b.cut.node, b.at)).collect();
    // An out-of-flow box whose containing block is outside the element it is cut out with still
    // paints with that element.
    let mut adopted = Vec::new();
    if !boxes.is_empty() {
        for at in tree.out_of_flow_nodes.clone() {
            let Some(node) = tree.nodes[at].id.and_then(|id| dom_node(id, owners)) else { continue };
            let within = std::iter::successors(Some(node), |&n| dom.parent(n).or_else(|| dom.shadow_host(n))).skip(1);
            let Some(holder) = within.filter_map(|n| by_node.get(&n).copied()).next() else { continue };
            let paints_in = |from: usize| std::iter::successors(Some(from), |&i| tree.nodes[i].stacking_parent().or(tree.nodes[i].parent))
                .any(|i| i == holder);
            if !paints_in(at) { adopted.push((at, tree.nodes[at].stacking_parent(), holder)); }
        }
    }
    for &(at, _, holder) in &adopted { tree.nodes[at].set_stacking_parent(Some(holder)); }
    let mut kept: Vec<(usize, Arc<ComputedStyle>)> = Vec::new();
    for &(k, at) in &pieces {
        kept.push((at, Arc::clone(&tree.nodes[at].style)));
        let fx = Arc::make_mut(&mut tree.nodes[at].style).box_style.fx_mut();
        if at == boxes[k].at { boxes[k].opacity = fx.opacity.max(0.); }
        fx.opacity = tag(k);
        // It goes on the element's group.
        if boxes[k].cut.captured_by.is_some() { fx.backdrop_filter = Default::default(); }
    }
    // The painter would put the clips around a box inside its group to spare the boxes adopted
    // above. One that is handed to the context it is in takes none.
    let mut handed = Vec::new();
    for &(_, _, holder) in &adopted {
        if tree.nodes[holder].stacking_parent().is_some() { continue; }
        let Some(context) = context_of(tree, holder) else { continue };
        tree.nodes[holder].set_stacking_parent(Some(context));
        handed.push(holder);
    }
    let mut list = makepad_web_paint::build_display_list(tree, viewport);
    // The bars of a frame are ink of the page around it.
    if framed { list.scrollbars.paint(Rect::new(0., 0., viewport.width, viewport.height), tree.content_size, tree.viewport_scroll, &mut list.items); }
    for at in handed { tree.nodes[at].set_stacking_parent(None); }
    for (at, style) in kept.into_iter().rev() { tree.nodes[at].style = style; }
    for (at, parent, _) in adopted { tree.nodes[at].set_stacking_parent(parent); }

    let scroll = tree.viewport_scroll;
    let scrolled = from_affine([1., 0., 0., 1., -scroll.x, -scroll.y]);
    let mut places: HashMap<NodeId, Place> = boxes.iter().filter(|b| b.cut.scope.is_some()).map(|b| {
        let (n, at) = (&tree.nodes[b.at], tree.nodes[b.at].border_box);
        let w = &n.style.box_style.border_width;
        let padding_box = Rect::new(at.x + w.left, at.y + w.top, (at.width - w.left - w.right).max(0.), (at.height - w.top - w.bottom).max(0.));
        (b.cut.node, Place { border_box: at, padding_box, matrix: scrolled })
    }).collect();
    // From the coordinates a scope's content is painted in to its padding box.
    let origin = |places: &HashMap<NodeId, Place>, scope: Option<NodeId>| scope.and_then(|s| places.get(&s))
        .map(|p| from_affine([1., 0., 0., 1., -p.padding_box.x, -p.padding_box.y]));
    let mut images: HashMap<NodeId, Image> = boxes.iter().zip(rects).filter(|(b, _)| b.cut.captured_by.is_some()).map(|(b, rect)| (b.cut.node, Image {
        rect, matrix: origin(&places, b.cut.captured_by).unwrap_or(scrolled), items: Vec::new(), clipped: false,
    })).collect();
    let mut open = HashMap::new();
    let (mut rest, found) = split(list.items, &boxes, &mut open, |k, matrix, items| {
        let cut = &boxes[k].cut;
        let image = images.get_mut(&cut.node).expect("an image per captured element");
        image.matrix = origin(&places, cut.captured_by).map_or(matrix, |m| mul4(&m, &matrix));
        image.items.extend(items);
    });
    for (node, matrix) in open { if let Some(place) = places.get_mut(&node) { place.matrix = matrix; } }
    // An element that paints nothing comes right after the one before it in the tree.
    let mut order: Vec<(usize, usize)> = Vec::new();
    let mut by_tree: Vec<usize> = (0..boxes.len()).filter(|&k| boxes[k].cut.captured_by.is_some()).collect();
    by_tree.sort_by_key(|&k| tree.nodes[boxes[k].at].tree_order);
    let mut last = 0;
    for k in by_tree {
        last = found[k].unwrap_or(last);
        order.push((last, k));
    }
    order.sort_by_key(|o| o.0);
    let mut order: Vec<NodeId> = order.into_iter().map(|(_, k)| boxes[k].cut.node).collect();
    let background = if framed && tree.canvas_background_node.is_none() { Color::TRANSPARENT } else { list.background };
    let rect = Rect::new(0., 0., viewport.width, viewport.height);
    if let Some(root) = root {
        rest.insert(0, DisplayItem::FillRect { rect, color: background, radii: BorderRadii::ZERO });
        images.insert(root, Image { rect, matrix: IDENTITY, items: std::mem::take(&mut rest), clipped: true });
        order.insert(0, root);
    }
    Capture { images, order, rest, places, viewport: rect, background, fonts: list.fonts, text_arena: list.text_arena }
}

/// The box of a [`Cut`] and the opacity its tag stands for.
struct Boxed { cut: Cut, at: usize, opacity: f32 }

/// The stacking context around box `at`, unless a scroll or a transform lies between the two.
fn context_of(tree: &PaintableTree, at: usize) -> Option<usize> {
    let mut i = tree.nodes[at].parent?;
    loop {
        let n = &tree.nodes[i];
        let in_flex = n.parent.is_some_and(|p| matches!(tree.nodes[p].style.box_style.display, Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid));
        if i == 0 || forms_stacking_context(&n.style, n.content == PaintContent::Inline, in_flex) { return (n.scroll_offset == Point::ZERO || i == 0).then_some(i); }
        if n.scroll_offset != Point::ZERO { return None; }
        i = n.stacking_parent().or(n.parent)?;
    }
}

/// Projects what is drawn with `m` into the plane `z = 0`, as an element flattens its content.
fn flat(m: &Mat4) -> Mat4 {
    let mut m = *m;
    for i in [2, 6, 14, 8, 9, 11] { m[i] = 0.; }
    m[10] = 1.;
    m
}

enum Scope { Page, Piece, Taken(usize, Vec<DisplayItem>) }

/// The matrices of the scopes of transform that are open, in the part of each cut scope element
/// they are in: first the page, then every open one.
struct Space(Vec<(Option<NodeId>, Vec<Mat4>)>);

impl Space {
    fn top(&self) -> &Mat4 { self.0.last().and_then(|part| part.1.last()).unwrap_or(&IDENTITY) }
    fn push(&mut self, m: Mat4) { if let Some(part) = self.0.last_mut() { part.1.push(m); } }
    fn pop(&mut self) { if let Some(part) = self.0.last_mut() { part.1.pop(); } }
    /// From here to the viewport, or to where the content of the open scope element `of` is painted.
    fn to(&self, of: Option<NodeId>) -> Mat4 {
        let from = self.0.iter().rposition(|part| part.0 == of).unwrap_or(0);
        self.0[from..].iter().filter_map(|part| part.1.last()).fold(IDENTITY, |m, next| mul4(&m, next))
    }
}

/// Takes every tagged bracket out of `items`, innermost first, and returns what is left and
/// where each first began. `opened` gets the matrix each scope element is painted with.
fn split(items: Vec<DisplayItem>, boxes: &[Boxed], opened: &mut HashMap<NodeId, Mat4>,
    mut take: impl FnMut(usize, Mat4, Vec<DisplayItem>)) -> (Vec<DisplayItem>, Vec<Option<usize>>) {
    let mut found = vec![None; boxes.len()];
    if boxes.is_empty() { return (items, found); }
    let tags: HashMap<u32, usize> = (0..boxes.len()).map(|k| (tag(k).to_bits(), k)).collect();
    let mut out = Vec::with_capacity(items.len());
    let mut space = Space(vec![(None, vec![IDENTITY])]);
    let mut scenes: Vec<Mat4> = Vec::new();
    // The cut box each open opacity scope belongs to, and what was open around it. A piece
    // inside another of the same box is in its group already.
    let mut scopes: Vec<Scope> = Vec::new();
    for (at, item) in items.into_iter().enumerate() {
        match &item {
            DisplayItem::PushTransform(m) => space.push(mul4(space.top(), &from_affine(*m))),
            DisplayItem::PushScroll { offset, .. } => space.push(mul4(space.top(), &from_affine([1., 0., 0., 1., -offset.x, -offset.y]))),
            DisplayItem::PushTransform3D(t) => space.push(mul4(&flat(space.top()), &t.matrix.map(f64::from))),
            // The planes of a scene nest, but each has its matrix from the scene.
            DisplayItem::PushScene3D => scenes.push(flat(space.top())),
            DisplayItem::PopScene3D => { scenes.pop(); }
            DisplayItem::BeginPlane3D(p) => space.push(mul4(scenes.last().unwrap_or(&IDENTITY), &p.matrix.map(f64::from))),
            DisplayItem::PopTransform | DisplayItem::PopScroll | DisplayItem::PopTransform3D | DisplayItem::EndPlane3D => space.pop(),
            DisplayItem::PushOpacity(value) => {
                let scope = match tags.get(&value.to_bits()) {
                    None => Scope::Page,
                    Some(&k) if scopes.iter().any(|s| matches!(s, Scope::Taken(open, ..) if *open == k)) => Scope::Piece,
                    Some(&k) => {
                        found[k].get_or_insert(at);
                        let cut = &boxes[k].cut;
                        if cut.scope.is_some() {
                            opened.insert(cut.node, space.to(None));
                            space.0.push((Some(cut.node), vec![IDENTITY]));
                        }
                        Scope::Taken(k, std::mem::take(&mut out))
                    }
                };
                let page = matches!(scope, Scope::Page);
                scopes.push(scope);
                if !page { continue; }
            }
            DisplayItem::PopOpacity => match scopes.pop() {
                Some(Scope::Taken(k, around)) => {
                    let (cut, opacity) = (&boxes[k].cut, boxes[k].opacity);
                    let mut inner = std::mem::replace(&mut out, around);
                    if opacity < 1. {
                        inner.insert(0, DisplayItem::PushOpacity(opacity));
                        inner.push(DisplayItem::PopOpacity);
                    }
                    let matrix = space.to(cut.captured_by.filter(|&scope| boxes.iter().any(|b| b.cut.node == scope)));
                    if cut.scope.is_some() { space.0.pop(); }
                    if cut.scope == Some(Shown::Still) { inner.clear(); }
                    // A box flattened to a line or a point shows nothing wherever its image goes.
                    if cut.captured_by.is_some() && inverse(&space.to(None)).is_none() { inner.clear(); }
                    let shows = cut.scope.is_some_and(|s| s != Shown::Page)
                        .then(|| DisplayItem::DrawImage { rect: Rect::ZERO, image: placeholder(cut.node) });
                    match cut.captured_by {
                        // Its tree is over its own image, and in that of another transition.
                        Some(by) if by == cut.node => { take(k, matrix, inner); out.extend(shows); }
                        Some(_) => { inner.extend(shows); take(k, matrix, inner); }
                        None => { out.extend(inner); out.extend(shows); }
                    }
                    continue;
                }
                Some(Scope::Piece) => continue,
                _ => {}
            },
            _ => {}
        }
        out.push(item);
    }
    (out, found)
}

/// The tables the items of another list name their fonts and text in.
pub(crate) type Tables<'a> = (&'a [FontSpec], &'a str);

/// Appends `items` to `list`, with `nested` putting what the [`placeholder`] of a scope stands
/// for. `from`: their tables, when not the list's own. `scrolls`: whether they are the live
/// content of the page, which scrolls on its own.
pub(crate) fn append(list: &mut DisplayList, items: &[DisplayItem], from: Option<Tables<'_>>, scrolls: bool, nested: &mut dyn FnMut(&mut DisplayList, NodeId)) {
    let mut ids: Vec<Option<makepad_web_types::FontTableId>> = vec![None; from.map_or(0, |t| t.0.len())];
    for item in items {
        let item = match item {
            DisplayItem::DrawImage { image, .. } if place_of(*image).is_some() => {
                if let Some(scope) = place_of(*image) { nested(list, scope); }
                continue;
            }
            DisplayItem::PushScroll { offset: Point { x, y }, .. } if !scrolls => DisplayItem::PushTransform([1., 0., 0., 1., -x, -y]),
            DisplayItem::PopScroll if !scrolls => DisplayItem::PopTransform,
            DisplayItem::TextRun { pos, max_width, span, font_id, color, decoration } if from.is_some() => {
                let Some((fonts, text)) = from else { continue };
                let Some(run) = text.get(span.start as usize..(span.start + span.len) as usize) else { continue };
                let Some(slot) = ids.get_mut(font_id.0 as usize) else { continue };
                let font_id = *slot.get_or_insert_with(|| list.intern_font(&fonts[font_id.0 as usize]));
                DisplayItem::TextRun { pos: *pos, max_width: *max_width, span: list.push_text_str(run), font_id, color: *color, decoration: decoration.clone() }
            }
            other => other.clone(),
        };
        list.items.push(item);
    }
}
