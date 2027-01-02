#![forbid(unsafe_code)]
//! The view transitions of the shown documents, between their lifecycle
//! (`crate::view_transitions_js`) and their pseudo-element trees (`crate::view_transitions_tree`):
//! which elements they capture, their frames, and what input and script meet of their
//! pseudo-elements.
//!
//! A transition has a scope: a document, or an element that is not a document element. Its tree
//! lies over what the scope still paints itself, inside the transform of the scope and the clips
//! around it. [`WebHost::vt_shoot`] cuts each document that shows a transition into pieces, once
//! for every frame that repaints it. An animation tick alone styles and lays out the
//! pseudo-elements and puts the same pieces at their new places ([`Stage`]).
//!
//! Functions that work on one document want it in the page's place ([`WebHost::vt_in`]).
//!
//! Cost: a page without a transition pays one test of an empty map per frame.
use crate::anim_runtime::{AnimationEngine, JsAnimation};
use crate::dom_adapter::DomElement;
use crate::js_host::{AnimOwner, WebHost};
use crate::session::{Events, PageSession};
use crate::tree_build::{dom_node, layout_id};
use crate::view_transitions_capture::{append, capture, extra, Capture, Cut, Image, Shown, Tables};
use crate::view_transitions_css::{parse_pseudo, part_style, Mark, Part};
use crate::view_transitions_js::VtState;
use crate::view_transitions_tree::{inverse, stand_in, Group, Look, View, GENERATED};
use makepad_js::JsValue;
use makepad_web_css::{serialize_computed_property, ComputedStyle, Display, PointerEvents, PropId, StyleEngine, ViewportCtx, Visibility};
use makepad_web_dom::NodeId;
use makepad_web_layout::{PaintContent, PaintNode};
use makepad_web_paint::{from_affine, homography, mul4};
use makepad_web_types::{BorderRadii, Color, DisplayItem, DisplayList, Point, Rect, Size};
use std::collections::HashSet;
use std::sync::Arc;

/// The pseudo-element codes of `getComputedStyle()` from here up index [`Seen`].
pub(crate) const PSEUDO_CODES: u64 = 1000;

/// The view transition pseudo-elements `getComputedStyle()` was asked for, by code.
pub(crate) type Seen = Vec<(Part, String)>;

/// What the transition of one scope captured.
pub(crate) struct Drawing {
    pub view: View,
    pub document: NodeId,
    /// The originating element.
    root: NodeId,
    /// The viewport both states are captured in.
    viewport: Size,
    /// The old painting of the scope, while the update callback runs. The page has none: it
    /// keeps the frame on screen.
    still: Option<Still>,
    /// Whether the new state is captured, so that the tree is on screen.
    drawn: bool,
    /// Whether the tree looks different from the last frame.
    repaint: bool,
}

/// A painting with its tables. `rect`: where the scope was in its coordinates.
struct Still { rect: Rect, list: DisplayList }

impl Drawing {
    /// Whether it is the page's, whose frame on screen stays until the new state is captured.
    pub(crate) fn holds_page(&self) -> bool { self.shown() == Shown::Page }

    fn shown(&self) -> Shown {
        if self.drawn { Shown::Tree } else if self.still.is_some() { Shown::Still } else { Shown::Page }
    }

    /// The elements it captured in the new state.
    pub(crate) fn captured(&self) -> impl Iterator<Item = NodeId> + '_ { self.view.groups.iter().filter_map(|g| Some(g.new.as_ref()?.0)) }
}

/// An element with a `view-transition-name`.
struct Named { node: NodeId, name: String, classes: String, container: Option<String>, clips: bool }

/// Why a transition cannot go on: the message of its `InvalidStateError`.
pub(crate) type Stop = &'static str;
const DUPLICATE: Stop = "Transition was aborted because of duplicate 'view-transition-name' values";
const RESIZED: Stop = "Transition was aborted because the viewport changed size";
const GONE: Stop = "Transition was aborted because a captured element is no longer rendered";
const TAKEN: Stop = "Transition was aborted because another transition captures one of its elements";
const UNFIT: Stop = "Transition was aborted because its element cannot be a transition's scope";

/// The cut of `node` in `cuts`, made when there is none.
fn cut(cuts: &mut Vec<Cut>, node: NodeId) -> &mut Cut {
    let at = cuts.iter().position(|c| c.node == node).unwrap_or_else(|| {
        cuts.push(Cut { node, captured_by: None, scope: None });
        cuts.len() - 1
    });
    &mut cuts[at]
}

/// Puts frames together from the pieces of the documents and the trees of their transitions.
struct Stage<'a> {
    st: &'a VtState,
    /// A capture that `st` does not hold.
    taken: Option<(NodeId, &'a Capture)>,
    /// The document whose capture gave the list its tables.
    base: Option<NodeId>,
}

impl<'a> Stage<'a> {
    fn capture(&self, document: NodeId) -> Option<&'a Capture> {
        match self.taken {
            Some((of, capture)) if of == document => Some(capture),
            _ => self.st.lives.get(&document),
        }
    }

    /// Appends items of the capture of `document`, or of a list with `tables`.
    fn items(&self, list: &mut DisplayList, items: &[DisplayItem], document: NodeId, live: &Capture, tables: Option<Tables<'_>>, scrolls: bool) {
        let own = || (self.base != Some(document)).then_some((&live.fonts[..], &live.text_arena[..]));
        append(list, items, tables.or_else(own), scrolls, &mut |list, scope| self.scope(list, scope));
    }

    /// Appends what stands at the placeholder of `scope`.
    fn scope(&self, list: &mut DisplayList, scope: NodeId) {
        let Some(d) = self.st.drawings.get(&scope).filter(|d| d.document != scope) else { return self.document(list, scope) };
        let Some(live) = self.capture(d.document) else { return };
        let Some(place) = live.places.get(&scope) else { return };
        let (x, y) = d.still.as_ref().map_or((place.padding_box.x, place.padding_box.y), |s| (place.border_box.x - s.rect.x, place.border_box.y - s.rect.y));
        list.items.push(DisplayItem::PushTransform([1., 0., 0., 1., x, y]));
        self.drawing(list, d, live);
        list.items.push(DisplayItem::PopTransform);
    }

    /// Appends a document that shows transitions, its own or those in it.
    fn document(&self, list: &mut DisplayList, document: NodeId) {
        let Some(live) = self.capture(document) else { return };
        let drawing = self.st.drawings.get(&document);
        if drawing.is_none_or(|d| d.still.is_none()) {
            if self.base != Some(document) && live.background.a > 0 && !drawing.is_some_and(|d| live.images.contains_key(&d.root)) {
                list.items.push(DisplayItem::FillRect { rect: live.viewport, color: live.background, radii: BorderRadii::ZERO });
            }
            self.items(list, &live.rest, document, live, None, self.base == Some(document));
        }
        if let Some(d) = drawing { self.drawing(list, d, live); }
    }

    fn drawing(&self, list: &mut DisplayList, d: &Drawing, live: &Capture) {
        if let Some(Still { list: still, .. }) = &d.still {
            self.items(list, &still.items, d.document, live, Some((&still.fonts, &still.text_arena)), false);
        } else if d.drawn {
            d.view.compose(list, live, &|list, items, tables| self.items(list, items, d.document, live, tables, false));
        }
    }
}

impl WebHost {
    /// Runs `f` with `document`, the page's or that of a frame, in the page's place.
    pub(crate) fn vt_in<R>(&mut self, document: NodeId, f: impl FnOnce(&mut WebHost) -> R) -> Option<R> {
        if document == self.page.doc { return Some(f(self)); }
        if self.frame_view.is_some() { return None; }
        let iframe = self.frames.frame_of_doc(document)?;
        self.with_frame_view(iframe, f)
    }

    /// The scope whose transition `node` originates: its document for a document element.
    pub(crate) fn vt_scope(&self, node: NodeId) -> NodeId {
        let document = self.owner_document(node);
        if self.page.dom.document_element(document) == Some(node) { document } else { node }
    }

    /// The originating element of the transitions of `scope`.
    pub(crate) fn vt_origin(&self, scope: NodeId) -> Option<NodeId> {
        if self.page.dom.node(scope).is_some_and(|n| n.is_document()) { self.page.dom.document_element(scope) } else { Some(scope) }
    }

    /// Why element `scope` cannot originate a transition of `document` now.
    pub(crate) fn vt_unfit(&self, document: NodeId, scope: NodeId) -> Option<Stop> {
        if scope == document { return None; }
        let dom = &self.page.dom;
        if !dom.is_connected(document, scope) || dom.document_element(document) == Some(scope) { return Some(UNFIT); }
        if document != self.page.doc || self.paint_tree.nodes.is_empty() { return None; }
        // Layout containment has to apply to it.
        let fit = self.paint_tree.find(layout_id(scope)).is_some_and(|n| n.content != PaintContent::Inline
            && !matches!(n.style.box_style.display, Display::Contents | Display::TableRow | Display::TableRowGroup | Display::TableHeaderGroup
                | Display::TableFooterGroup | Display::TableColumn | Display::TableColumnGroup));
        (!fit).then_some(UNFIT)
    }

    /// Contains the layout of element `scope` while its transition runs, with `Some(size)` its
    /// size too, or neither any more.
    pub(crate) fn vt_contain(&mut self, scope: NodeId, contained: Option<Option<Size>>) {
        let document = self.owner_document(scope);
        if scope == document { return; }
        let scopes = &mut self.page.pictures.transition_scopes;
        let before = match contained { Some(held) => scopes.insert(scope, held), None => scopes.remove(&scope) };
        if before != contained { self.vt_in(document, |h| h.dirty.layout = true); }
    }

    /// Whether `node` keeps the names in it from the transitions around it.
    fn vt_is_scope(&self, node: NodeId) -> bool {
        self.sub.view_transitions.active.contains_key(&node) || PropId::from_name("view-transition-scope")
            .is_some_and(|prop| self.styles.elements.get(&node).is_some_and(|s| extra(s, prop) == Some("all")))
    }

    /// The elements that take part in a transition of `scope`, in tree order.
    fn vt_named(&self, scope: NodeId) -> Result<Vec<Named>, Stop> {
        let dom = &self.page.dom;
        let up = |node: NodeId| std::iter::successors(Some(node), |&n| dom.parent(n).or_else(|| dom.shadow_host(n)));
        let origin = self.vt_origin(scope);
        let mut found: Vec<(u32, NodeId, String)> = Vec::new();
        for (node, style) in self.styles.elements.iter() {
            let Some(name) = extra(style, PropId::ViewTransitionName).filter(|name| *name != "none") else { continue };
            // The name a scope has by default is for its own transition.
            if name == "root" && node != scope && self.sub.view_transitions.active.contains_key(&node) { continue; }
            let Some(at) = self.paint_tree.index_of(layout_id(node)) else { continue };
            let pn = &self.paint_tree.nodes[at];
            // An element in fragments is not captured. Names are scoped to the tree whose rules
            // give them: the document's reach into a shadow tree through `::part()` alone.
            let tree = dom.subtree_root(node);
            let foreign = tree != dom.subtree_root(scope) && dom.node(tree).is_some_and(|n| n.is_shadow_root()) && !dom.has_attr(node, "part");
            if pn.fragment_count > 1 || foreign { continue; }
            let inside = up(node).take_while(|&n| n != scope).all(|n| Some(n) == origin || !self.vt_is_scope(n));
            if !inside || scope != self.page.doc && !up(node).any(|n| n == scope) { continue; }
            let name = match name {
                "auto" | "match-element" => match dom.get_attr(node, "id").filter(|id| name == "auto" && !id.is_empty()) {
                    Some(id) => format!("{GENERATED}id-{id}"),
                    None => format!("{GENERATED}{}", node.0),
                },
                name => unescaped(name),
            };
            found.push((pn.tree_order, node, name));
        }
        found.sort_by_key(|f| f.0);
        let mut names = HashSet::new();
        if !found.iter().all(|f| names.insert(f.2.as_str())) { return Err(DUPLICATE); }
        let value = |node: NodeId, prop| self.styles.elements.get(&node).and_then(|s| extra(s, prop));
        // What is in a scope that clips stays in its group: nothing else would clip it.
        let clips = |node: NodeId| node == scope && value(node, PropId::ViewTransitionGroup) == Some("contain")
            && self.styles.elements.get(&node).is_some_and(|s| s.box_style.clip_axes() != (false, false));
        Ok(found.iter().map(|(_, node, name)| {
            let above = || up(*node).skip(1).filter_map(|n| found.iter().find(|f| f.1 == n));
            // Any value but `normal` makes an element contain what is in it. A scope has `contain`
            // by default, which is for one that clips.
            let containing = || above().find(|f| match value(f.1, PropId::ViewTransitionGroup) {
                None | Some("normal") => false,
                Some("contain") if f.1 == scope => clips(scope),
                Some(_) => true,
            });
            let container = match value(*node, PropId::ViewTransitionGroup) {
                None | Some("normal" | "contain") => containing(),
                Some("nearest") => above().next(),
                Some(wanted) => { let wanted = unescaped(wanted); above().find(|f| f.2 == wanted) }
            };
            Named {
                node: *node, name: name.clone(), container: container.map(|f| f.2.clone()), clips: clips(*node),
                classes: value(*node, PropId::ViewTransitionClass).filter(|c| *c != "none").map(unescaped).unwrap_or_default(),
            }
        }).collect())
    }

    /// The cuts of the transitions that show in the document, and its root if one captures it.
    fn vt_cuts(&self) -> (Vec<Cut>, Option<NodeId>) {
        let (mut cuts, mut root) = (Vec::new(), None);
        for (&scope, d) in self.sub.view_transitions.drawings.iter().filter(|(_, d)| d.document == self.page.doc) {
            self.vt_cut(&mut cuts, &mut root, scope, d.shown(), d.captured());
        }
        (cuts, root)
    }

    /// Adds the cuts of the transition of `scope`, which captures `elements`.
    fn vt_cut(&self, cuts: &mut Vec<Cut>, root: &mut Option<NodeId>, scope: NodeId, shown: Shown, elements: impl Iterator<Item = NodeId>) {
        let document = scope == self.page.doc;
        if !document { cut(cuts, scope).scope = Some(shown); }
        for node in elements {
            if document && self.vt_origin(scope) == Some(node) { *root = Some(node); } else { cut(cuts, node).captured_by = Some(scope); }
        }
    }

    fn vt_capture(&mut self, (cuts, root): (Vec<Cut>, Option<NodeId>)) -> Capture {
        // A frame that shows transitions is put together from its own capture.
        let framed: Vec<_> = self.sub.view_transitions.lives.keys().filter_map(|&document| {
            let iframe = self.frames.frame_of_doc(document).filter(|&f| document != self.page.doc && self.owner_document(f) == self.page.doc)?;
            let size = self.frames.by_iframe.get(&iframe)?.render.styled_size?;
            Some((layout_id(iframe), stand_in(document, size)))
        }).collect();
        let framed: Vec<_> = framed.into_iter().filter_map(|(id, tree)| {
            let shown = self.paint_tree.subframes.get_mut(&id)?;
            Some((id, std::mem::replace(shown, Arc::new(tree))))
        }).collect();
        let taken = capture(&self.page.dom, &mut self.paint_tree, &self.owners, self.viewport, self.frame_view.is_some(), cuts, root);
        self.paint_tree.subframes.extend(framed);
        taken
    }

    fn vt_look(&self, capture: &Capture, node: NodeId) -> Option<Look> {
        Some(Look::new(capture.images.get(&node)?, self.styles.elements.get(&node)?))
    }

    /// What `scope` paints now.
    fn vt_still(&mut self, scope: NodeId) -> Option<Still> {
        let document = self.page.doc;
        let mut cuts = self.vt_cuts();
        if scope != document { cut(&mut cuts.0, scope).captured_by = Some(document); }
        let taken = self.vt_capture(cuts);
        let stage = Stage { st: &self.sub.view_transitions, taken: Some((document, &taken)), base: None };
        let mut list = DisplayList::new(self.viewport, self.viewport, Color::TRANSPARENT);
        if scope == document {
            stage.document(&mut list, document);
            return Some(Still { rect: taken.viewport, list });
        }
        let image = taken.images.get(&scope)?;
        stage.items(&mut list, &image.items, document, &taken, None, false);
        Some(Still { rect: image.rect, list })
    }

    /// Captures the old state of `scope`, in the document. The bare tree it makes is what the
    /// update callback can style.
    pub(crate) fn vt_capture_old(&mut self, scope: NodeId) -> Result<(), Stop> {
        let document = self.page.doc;
        if let Some(stop) = self.vt_unfit(document, scope) { return Err(stop); }
        let Some(root) = self.vt_origin(scope).filter(|_| !self.paint_tree.nodes.is_empty()) else { return Ok(()) };
        let named = self.vt_named(scope)?;
        if self.sub.view_transitions.drawings.values().any(|d| d.captured().any(|n| named.iter().any(|f| f.node == n))) { return Err(TAKEN); }
        let still = if scope == self.top_doc() { None } else { self.vt_still(scope) };
        let (mut cuts, mut whole) = self.vt_cuts();
        self.vt_cut(&mut cuts, &mut whole, scope, Shown::Page, named.iter().map(|n| n.node));
        let taken = self.vt_capture((cuts, whole));
        // The images keep what shows in them of other transitions now.
        let stage = Stage { st: &self.sub.view_transitions, taken: Some((document, &taken)), base: None };
        let mut list = DisplayList::new(self.viewport, self.viewport, Color::TRANSPARENT);
        let mut groups = Vec::new();
        for node in &taken.order {
            let Some(n) = named.iter().find(|n| n.node == *node) else { continue };
            let Some(look) = self.vt_look(&taken, *node) else { continue };
            let Some(image) = taken.images.get(node) else { continue };
            stage.items(&mut list, &image.items, document, &taken, None, false);
            let image = Image { items: std::mem::take(&mut list.items), ..*image };
            groups.push(Group { name: n.name.clone(), classes: n.classes.clone(), container: n.container.clone(), clips: n.clips, old: Some((image, look)), new: None });
        }
        let tag = self.alloc_anim_engine_tag();
        let view = View::new(groups, list.fonts, list.text_arena, false, tag);
        let drawing = Drawing { view, document, root, viewport: self.viewport, still, drawn: false, repaint: false };
        let st = &mut self.sub.view_transitions;
        st.drawings.insert(scope, Box::new(drawing));
        st.stale = true;
        let size = self.paint_tree.find(layout_id(scope)).map(|n| Size::new(n.content_box.width, n.content_box.height));
        self.vt_contain(scope, Some(size));
        Ok(())
    }

    /// Captures the new state of `scope`, in the document, and starts the animations of its tree.
    pub(crate) fn vt_activate(&mut self, scope: NodeId) -> Result<(), Stop> {
        let Some(drawing) = self.sub.view_transitions.drawings.remove(&scope) else { return Ok(()) };
        self.sub.view_transitions.stale = true;
        let Drawing { view, root, viewport, .. } = *drawing;
        let document = self.page.doc;
        if scope == document && viewport != self.viewport { return Err(RESIZED); }
        if self.vt_origin(scope) != Some(root) { return Err(GONE); }
        if let Some(stop) = self.vt_unfit(document, scope) { return Err(stop); }
        let named = self.vt_named(scope)?;
        let (mut cuts, mut whole) = self.vt_cuts();
        self.vt_cut(&mut cuts, &mut whole, scope, Shown::Tree, named.iter().map(|n| n.node));
        let live = self.vt_capture((cuts, whole));
        let (mut groups, fonts, text) = view.into_old();
        for &node in &live.order {
            let Some(n) = named.iter().find(|n| n.node == node) else { continue };
            let Some(look) = self.vt_look(&live, node) else { continue };
            let at = groups.iter().position(|g| g.name == n.name).unwrap_or_else(|| {
                groups.push(Group { name: n.name.clone(), classes: String::new(), container: None, clips: false, old: None, new: None });
                groups.len() - 1
            });
            let g = &mut groups[at];
            (g.classes, g.container, g.clips, g.new) = (n.classes.clone(), n.container.clone(), n.clips, Some((node, look)));
        }
        let tag = self.alloc_anim_engine_tag();
        let mut view = View::new(groups, fonts, text, true, tag);
        view.resize(live.places.get(&scope).map_or(self.viewport, |p| Size::new(p.padding_box.width, p.padding_box.height)));
        self.sub.view_transitions.drawings.insert(scope, Box::new(Drawing { view, document, root, viewport, still: None, drawn: true, repaint: true }));
        self.vt_sync_scope(scope);
        Ok(())
    }

    /// Why the transition of `scope`, in the document, cannot go on. `repainted`: whether boxes
    /// may have changed since it was last asked.
    pub(crate) fn vt_check(&self, scope: NodeId, repainted: bool) -> Result<(), Stop> {
        let Some(d) = self.sub.view_transitions.drawings.get(&scope) else { return Ok(()) };
        if scope == self.page.doc && d.viewport != self.viewport { return Err(RESIZED); }
        if self.vt_origin(scope) != Some(d.root) { return Err(GONE); }
        if !repainted || !d.drawn { return Ok(()); }
        if let Some(stop) = self.vt_unfit(self.page.doc, scope) { return Err(stop); }
        let tree = &self.paint_tree;
        let rendered = |n: NodeId| tree.index_of(layout_id(n)).is_some_and(|at| tree.nodes[at].fragment_count <= 1
            && std::iter::successors(tree.nodes[at].parent, |&i| tree.nodes[i].parent).all(|i| !tree.nodes[i].style.box_style.skips_contents()));
        if d.captured().all(|n| self.page.dom.is_connected(self.page.doc, n) && rendered(n)) { Ok(()) } else { Err(GONE) }
    }

    /// Cuts every document that shows a transition into its pieces, when the last ones are stale.
    pub(crate) fn vt_shoot(&mut self) {
        let st = &mut self.sub.view_transitions;
        if !std::mem::take(&mut st.stale) { return; }
        let mut shown: Vec<NodeId> = st.drawings.values().filter(|d| d.shown() != Shown::Page).map(|d| d.document).collect();
        // The documents around one are put together too.
        let mut at = 0;
        while let Some(&document) = shown.get(at) {
            let around = self.frames.frame_of_doc(document).filter(|_| document != self.page.doc).map(|f| self.owner_document(f));
            shown.extend(around.filter(|d| !shown.contains(d)));
            at += 1;
        }
        shown.sort_by_key(|&d| std::cmp::Reverse(self.frame_depth(d)));
        shown.dedup();
        self.sub.view_transitions.lives.retain(|d, _| shown.contains(d));
        for document in shown {
            let live = self.vt_in(document, |h| {
                let live = h.vt_capture(h.vt_cuts());
                h.vt_take_looks(&live);
                live
            });
            if let Some(live) = live { self.sub.view_transitions.lives.insert(document, live); }
        }
    }

    /// Gives the trees of the document what their live elements look like in `live`.
    fn vt_take_looks(&mut self, live: &Capture) {
        let mut drawings = std::mem::take(&mut self.sub.view_transitions.drawings);
        for (scope, d) in drawings.iter_mut().filter(|(_, d)| d.drawn && d.document == self.page.doc) {
            for g in 0..d.view.groups.len() {
                let Some(node) = d.view.groups[g].new.as_ref().map(|n| n.0) else { continue };
                if let Some(look) = self.vt_look(live, node) { d.view.set_new_look(g, look); }
            }
            d.view.resize(live.places.get(scope).map_or(self.viewport, |p| Size::new(p.padding_box.width, p.padding_box.height)));
        }
        self.sub.view_transitions.drawings = drawings;
    }

    /// The style engine of the tree `origin` is in.
    fn vt_style_engine(&self, origin: NodeId) -> &StyleEngine {
        self.shadow.shadow_engines.get(&self.page.dom.subtree_root(origin)).unwrap_or(&self.engine)
    }

    /// Runs `f` on the tree of the transition of `scope` with what styles it.
    pub(crate) fn vt_with<R>(&mut self, scope: NodeId, f: impl FnOnce(&mut View, &StyleEngine, ViewportCtx) -> R) -> Option<R> {
        let document = self.sub.view_transitions.drawings.get(&scope)?.document;
        self.vt_in(document, |h| {
            let mut drawing = h.sub.view_transitions.drawings.remove(&scope)?;
            let out = f(&mut drawing.view, h.vt_style_engine(drawing.root), h.media_ctx());
            h.sub.view_transitions.drawings.insert(scope, drawing);
            Some(out)
        })?
    }

    /// Brings the pseudo-elements up to date with the styles of the documents and the clock.
    pub(crate) fn vt_sync(&mut self) {
        if self.sub.view_transitions.drawings.is_empty() { return; }
        let all: Vec<(NodeId, NodeId)> = self.sub.view_transitions.drawings.iter().map(|(&scope, d)| (scope, d.document)).collect();
        for (scope, document) in all { self.vt_in(document, |h| h.vt_sync_scope(scope)); }
    }

    fn vt_sync_scope(&mut self, scope: NodeId) {
        let Some(mut drawing) = self.sub.view_transitions.drawings.remove(&scope) else { return };
        if let Some(style) = self.styles.elements.get_arc(&drawing.root) {
            let origin = DomElement::new(&self.page.dom, drawing.root).with_top_layer(self.media.top_layer_set());
            if !drawing.drawn { drawing.view.resize(self.viewport); }
            let changed = drawing.view.sync(self.vt_style_engine(drawing.root), origin, style, self.media_ctx(), self.clock.anim_now(), self.config.max_animations);
            drawing.repaint |= changed;
        }
        self.sub.view_transitions.drawings.insert(scope, drawing);
    }

    /// Whether an animation keeps the transition of `scope` going.
    pub(crate) fn vt_animates(&self, scope: NodeId) -> bool {
        self.sub.view_transitions.drawings.get(&scope).is_some_and(|d| d.view.has_active_animations())
    }

    /// Asks for a frame when a tree on screen changed.
    pub(crate) fn vt_mark_paint(&mut self) {
        for d in self.sub.view_transitions.drawings.values_mut() { self.dirty.paint |= std::mem::take(&mut d.repaint) && d.drawn; }
    }

    /// The list of a frame in which a transition shows.
    pub(crate) fn vt_frame_list(&self) -> Option<DisplayList> {
        let (st, document) = (&self.sub.view_transitions, self.page.doc);
        let live = st.lives.get(&document)?;
        // A captured root leaves nothing under the tree but the base colour of the canvas.
        let covered = st.drawings.get(&document).is_some_and(|d| live.images.contains_key(&d.root));
        let mut list = DisplayList::new(self.viewport, self.paint_tree.content_size, if covered { Color::WHITE } else { live.background });
        list.scrollbars = makepad_web_paint::root_scrollbars(&self.paint_tree, self.viewport);
        (list.fonts, list.text_arena) = (live.fonts.clone(), live.text_arena.clone());
        Stage { st, taken: None, base: Some(document) }.document(&mut list, document);
        Some(list)
    }

    // ----- input -----

    /// What the input at `point` of the viewport of `document`, the page's or that of a frame,
    /// meets when a transition of it is on: the originating element, where its tree covers the
    /// point or the update holds the frames. What a transition captures is not there for input.
    pub(crate) fn vt_hit(&self, document: NodeId, point: Point) -> Option<Option<NodeId>> {
        if self.sub.view_transitions.drawings.is_empty() { return None; }
        if self.sub.view_transitions.drawings.get(&document).is_some_and(|d| !d.drawn) { return Some(self.page.dom.document_element(document)); }
        let (tree, owners) = match self.frames.frame_of_doc(document).and_then(|f| self.frames.by_iframe.get(&f)) {
            Some(frame) if document != self.page.doc => (&*frame.render.paint_tree, &frame.render.owners),
            _ => (&self.paint_tree, &self.owners),
        };
        let live = self.sub.view_transitions.lives.get(&document)?;
        let mut covering: Vec<(NodeId, Point)> = Vec::new();
        for (&scope, d) in self.sub.view_transitions.drawings.iter().filter(|(_, d)| d.drawn && d.document == document) {
            if scope == document {
                if d.view.covers(point) { return Some(Some(d.root)); }
                continue;
            }
            let Some(place) = live.places.get(&scope) else { continue };
            let to_view = mul4(&place.matrix, &from_affine([1., 0., 0., 1., place.padding_box.x, place.padding_box.y]));
            let Some(at) = inverse(&to_view).and_then(|m| projected(&m, point)) else { continue };
            if d.view.covers(at) { covering.push((scope, Point::new(at.x + place.padding_box.x, at.y + place.padding_box.y))); }
        }
        let taken: HashSet<NodeId> = self.sub.view_transitions.drawings.values().filter(|d| d.document == document).flat_map(|d| d.captured()).collect();
        let mut probe = tree.clone();
        let inert = |n: &mut PaintNode| {
            if n.style.inherited.pointer_events != PointerEvents::None { Arc::make_mut(&mut Arc::make_mut(&mut n.style).inherited).pointer_events = PointerEvents::None; }
        };
        let mut inside = vec![false; probe.nodes.len()];
        for i in 0..probe.nodes.len() {
            let n = &mut probe.nodes[i];
            inside[i] = n.parent.is_some_and(|p| inside[p]) || n.id.and_then(|id| dom_node(id, owners)).is_some_and(|n| taken.contains(&n));
            if inside[i] { inert(n); }
        }
        // Where its tree covers the point a scope takes it, over all of its own content.
        for (scope, at) in covering {
            let Some(i) = probe.index_of(layout_id(scope)) else { continue };
            for j in i..probe.nodes.len() {
                if std::iter::successors(Some(j), |&p| probe.nodes[p].parent).any(|p| p == i) { inert(&mut probe.nodes[j]); }
            }
            cover(&mut probe.nodes[i], at);
        }
        Some(makepad_web_paint::hit_test(&probe, point).and_then(|hit| dom_node(hit.node, owners)))
    }

    // ----- computed styles -----

    /// The code of a view transition pseudo-element for `getComputedStyle()`.
    pub(crate) fn vt_pseudo_code(&mut self, text: &str) -> Option<u64> {
        let pseudo = parse_pseudo(text)?;
        let seen = &mut self.sub.view_transitions.seen;
        let at = seen.iter().position(|s| *s == pseudo).unwrap_or_else(|| { seen.push(pseudo); seen.len() - 1 });
        Some(PSEUDO_CODES + at as u64)
    }

    /// The pseudo-element of the transition of `origin` that `pseudo` names, as its scope and its
    /// node there: `None` when the text names none, `Some(None)` when it is not generated.
    pub(crate) fn vt_pseudo(&self, origin: NodeId, pseudo: &str) -> Option<Option<(NodeId, NodeId)>> {
        let (part, name) = parse_pseudo(pseudo)?;
        Some(self.vt_find(origin, part, &name).filter(|found| self.sub.view_transitions.drawings.get(&found.0).is_some_and(|d| d.drawn)))
    }

    fn vt_find(&self, origin: NodeId, part: Part, name: &str) -> Option<(NodeId, NodeId)> {
        if self.sub.view_transitions.drawings.is_empty() { return None; }
        let scope = self.vt_scope(origin);
        Some((scope, self.sub.view_transitions.drawings.get(&scope)?.view.find(part, name)?))
    }

    /// The box of a pseudo-element found by [`Self::vt_pseudo`], in the coordinates of its
    /// snapshot containing block.
    pub(crate) fn vt_box(&self, (scope, node): (NodeId, NodeId)) -> Option<&PaintNode> {
        self.sub.view_transitions.drawings.get(&scope)?.view.boxed(node)
    }

    /// A computed value of a pseudo-element with a code from [`Self::vt_pseudo_code`]. Without a
    /// transition that has it, the rules that name it still apply.
    pub(crate) fn vt_computed(&mut self, n: NodeId, code: u64, key: &str) -> Option<String> {
        let (part, name) = self.sub.view_transitions.seen.get((code - PSEUDO_CODES) as usize)?.clone();
        self.prepare_style_only();
        let document = self.owner_document(n);
        if document != self.page.doc {
            let iframe = self.frames.frame_of_doc(document)?;
            self.ensure_frame_styled(iframe);
        }
        self.vt_in(document, |h| {
            h.vt_sync_scope(h.vt_scope(n));
            if let Some(found) = h.vt_find(n, part, &name) {
                let boxed = h.vt_box(found);
                let style = h.sub.view_transitions.drawings.get(&found.0)?.view.style(found.1)?;
                return Some(serialize_computed_property(style, boxed.map(|b| b.border_box), boxed.map(|b| b.content_box), h.viewport, key));
            }
            let chain: &[Part] = match part {
                Part::Root => &[],
                Part::Group => &[Part::Root],
                Part::ImagePair | Part::GroupChildren => &[Part::Root, Part::Group],
                Part::Old | Part::New => &[Part::Root, Part::Group, Part::ImagePair],
            };
            let mut style: ComputedStyle = h.styles.elements.get(&n)?.clone();
            for &part in chain.iter().chain([&part]) {
                let mark = Mark { part, name: name.clone(), classes: String::new(), only: false };
                style = part_style(h.vt_style_engine(n), DomElement::new(&h.page.dom, n), &mark, &style, &[], h.media_ctx());
            }
            Some(serialize_computed_property(&style, None, None, h.viewport, key))
        })?
    }

    // ----- animations -----

    /// The scope whose tree the animations with ids of `tag` run on.
    pub(crate) fn vt_anim_scope(&self, tag: u32) -> Option<NodeId> {
        self.sub.view_transitions.drawings.iter().find(|(_, d)| d.view.anim.id_tag() == tag).map(|(&scope, _)| scope)
    }

    pub(crate) fn vt_engine(&self, scope: NodeId) -> Option<&AnimationEngine> { Some(&self.sub.view_transitions.drawings.get(&scope)?.view.anim) }
    pub(crate) fn vt_engine_mut(&mut self, scope: NodeId) -> Option<&mut AnimationEngine> { Some(&mut self.sub.view_transitions.drawings.get_mut(&scope)?.view.anim) }
    pub(crate) fn vt_engines_mut(&mut self) -> impl Iterator<Item = &mut AnimationEngine> { self.sub.view_transitions.drawings.values_mut().map(|d| &mut d.view.anim) }

    /// The styles of the tree of `scope` without and with its animations.
    pub(crate) fn vt_styles(&self, scope: NodeId) -> Option<(&crate::tree_build::Styles, &crate::tree_build::Styles)> {
        let view = &self.sub.view_transitions.drawings.get(&scope)?.view;
        Some((&view.base, &view.styles))
    }

    /// The element and pseudo-element a node of the tree of `owner` stands for.
    pub(crate) fn vt_target(&self, owner: AnimOwner, node: NodeId) -> Option<(NodeId, String)> {
        let AnimOwner::ViewTransition(scope) = owner else { return None };
        let drawing = self.sub.view_transitions.drawings.get(&scope)?;
        Some((drawing.root, drawing.view.selector(node)?))
    }

    pub(crate) fn vt_animate(&mut self, scope: NodeId, anim: JsAnimation, push_ready: bool) {
        let (id, limit) = (anim.id, self.config.max_animations);
        self.vt_with(scope, |view, engine, vp| {
            view.animate(anim, engine, vp, limit);
            if push_ready { view.anim.pending_ready.push(id); }
        });
        self.vt_sync();
    }

    /// The animations on pseudo-elements that `getAnimations({ subtree: true })` of `target`, or
    /// `getAnimations()` of `document`, lists: by scope, in tree order.
    pub(crate) fn vt_animation_ids(&mut self, document: NodeId, target: Option<NodeId>, subtree: bool) -> Vec<(NodeId, u64)> {
        if !subtree || self.sub.view_transitions.drawings.is_empty() { return Vec::new(); }
        self.vt_sync();
        let now = self.clock.anim_now();
        let dom = &self.page.dom;
        let within = |root: NodeId| target.is_none_or(|t| std::iter::successors(Some(root), |&n| dom.parent(n).or_else(|| dom.shadow_host(n))).any(|n| n == t));
        let mut found: Vec<(NodeId, &Drawing)> = self.sub.view_transitions.drawings.iter()
            .filter(|(_, d)| d.document == document && within(d.root)).map(|(&scope, d)| (scope, &**d)).collect();
        found.sort_by(|a, b| if dom.compare_document_position(a.1.root, b.1.root) & 2 != 0 { std::cmp::Ordering::Greater } else { std::cmp::Ordering::Less });
        found.into_iter().flat_map(|(scope, d)| d.view.anim.all_ids(None, true, &d.view.dom, now).into_iter().map(move |id| (scope, id))).collect()
    }
}

/// The containment a view transition gives the used style of the element it runs on (CSS View
/// Transitions 2): of its layout, and of its content size while that is `held`.
pub(crate) fn contain_scope(used: &mut ComputedStyle, held: Option<Size>) {
    let ext = used.box_style.ext.get_or_insert_with(Default::default);
    let own = ext.extra(PropId::Contain).filter(|c| *c != "none").unwrap_or_default().to_owned();
    ext.set_extra(PropId::Contain, Some(format!("{own} layout{}", if held.is_some() { " size" } else { "" })));
    let Some(size) = held else { return };
    let zoom = used.inherited.effective_zoom();
    for (axis, px) in [(PropId::ContainIntrinsicWidth, size.width), (PropId::ContainIntrinsicHeight, size.height)] {
        ext.set_extra(axis, Some(format!("{}px", f64::from(px) / zoom)));
    }
}

/// `point` mapped by `m` in the plane `z = 0`.
fn projected(m: &makepad_web_paint::Mat4, point: Point) -> Option<Point> {
    let h = homography(m);
    let [x, y, w] = h.map(|r| r[0] * f64::from(point.x) + r[1] * f64::from(point.y) + r[2]);
    (w > 0.).then(|| Point::new((x / w) as f32, (y / w) as f32))
}

/// Grows the box of `n` about its centre until it takes the input at `at`.
fn cover(n: &mut PaintNode, at: Point) {
    let b = n.border_box;
    let (x, y) = (b.x + b.width / 2., b.y + b.height / 2.);
    // Far enough from the corners for any radius.
    let (w, h) = (2. * (at.x - x).abs() + 1., 2. * (at.y - y).abs() + 1.);
    n.border_box = Rect::new(x - w, y - h, 2. * w, 2. * h);
    let inherited = Arc::make_mut(&mut Arc::make_mut(&mut n.style).inherited);
    (inherited.pointer_events, inherited.visibility) = (PointerEvents::Auto, Visibility::Visible);
}

/// The identifiers of a serialized property value, without their escapes.
fn unescaped(value: &str) -> String {
    if !value.contains('\\') { return value.to_owned(); }
    let idents: Vec<_> = makepad_web_css::tokenize(value).into_iter().filter_map(|t| match t {
        makepad_web_css::Token::Ident(name) => Some(name),
        _ => None,
    }).collect();
    idents.join(" ")
}

impl PageSession {
    /// Fires the animation events of the trees at their originating elements.
    pub(crate) fn step_view_transition_events(&mut self, events: &mut Events) {
        let mut due = Vec::new();
        for d in self.host.sub.view_transitions.drawings.values_mut() {
            for e in std::mem::take(&mut d.view.anim.pending_events) {
                if let Some(pseudo_element) = d.view.selector(e.node) { due.push((d.root, pseudo_element, e)); }
            }
        }
        let doc = self.document;
        for (root, pseudo_element, e) in due {
            let class = if e.kind.name().starts_with("transition") { "TransitionEvent" } else { "AnimationEvent" };
            let motion = crate::events_js::MotionFields {
                pseudo_element: pseudo_element.into(), name: e.name, elapsed_time: e.elapsed_secs, animation: JsValue::NULL, animation_id: Some(e.animation_id),
            };
            self.fire_node(root, e.kind.name(), class, true, false, crate::events_js::EventInit { motion: Some(motion), ..Default::default() }, events);
            if self.document != doc { break; }
        }
    }
}
