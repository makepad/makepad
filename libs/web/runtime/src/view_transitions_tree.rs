#![forbid(unsafe_code)]
//! The view transition tree (CSS View Transitions 1 §3, 2 §4): `::view-transition` with, for
//! every captured name, a group, its image pair, the old and new images and the groups nested
//! in it.
//!
//! The pseudo-elements are nodes of a small arena of their own, below a shadow root whose host
//! stands for the originating element, so nothing of the page's document sees them. They are
//! styled with the engine of its tree ([`crate::view_transitions_css::part_style`]), animated by
//! an [`AnimationEngine`] of their own and laid out as replaced and positioned boxes over the
//! viewport. The keyframes of the group morphs are the shadow tree's rules, so `@keyframes` of
//! the page are found after them.
//!
//! Cost per synchronized frame: one cascade per pseudo-element, and one small layout.
use crate::anim_runtime::AnimationEngine;
use crate::dom_adapter::DomElement;
use crate::shadow_engines::{EngineInputs, ShadowEngines};
use crate::tree_build::{layout_id, Styles};
use crate::view_transitions_capture::{append, placeholder, Capture, Image, Tables};
use crate::view_transitions_css::{part_style, Mark, Part, VARS};
use makepad_web_css::{css_escape, serialize_computed_property, ComputedStyle, Display, LengthOrAuto, LengthPercentage, ObjectViewBox, StyleEngine, ViewportCtx};
use makepad_web_dom::{Dom, Namespace, NodeId, ShadowMode};
use makepad_web_layout::{compute_layout, LayoutInputNode, PaintNode, PaintableTree};
use makepad_web_paint::{from_affine, homography, inv3, mul4, Mat4};
use makepad_web_types::{BorderRadii, DisplayItem, DisplayList, FixedTextMeasurer, FontSpec, ImageHandle, Point, Rect, Size};
use std::sync::Arc;

/// What a group takes from its element, old or new: its box, where it is, how far its padding box
/// is from its corner, and the computed values of [`PROPS`] and [`BORDER`].
#[derive(Clone, PartialEq)]
pub(crate) struct Look { pub size: Size, pub corner: Mat4, inset: Point, props: [String; 6], border: [String; 4] }

/// The properties a group copies, in the order of their `VARS`.
const PROPS: [&str; 6] = ["writing-mode", "direction", "text-orientation", "mix-blend-mode", "backdrop-filter", "color-scheme"];
const BACKDROP_FILTER: usize = 4;
/// The properties `::view-transition-group-children()` copies, in the order of their `VARS`.
const BORDER: [&str; 4] = ["border-width", "border-style", "border-radius", "corner-shape"];

impl Look {
    pub(crate) fn new(image: &Image, style: &ComputedStyle) -> Self {
        let value = |p| serialize_computed_property(style, None, None, Default::default(), p);
        let border = &style.box_style.border_width;
        Self {
            size: image.size(),
            corner: mul4(&image.matrix, &from_affine([1., 0., 0., 1., image.rect.x, image.rect.y])),
            inset: Point::new(border.left, border.top),
            props: PROPS.map(value),
            border: BORDER.map(value),
        }
    }

    /// `transform` from the padding box of `parent` (else the viewport) to this box, about its
    /// centre.
    fn transform(&self, parent: Option<&Look>) -> String {
        let m = match parent.and_then(|p| inverse(&mul4(&p.corner, &from_affine([1., 0., 0., 1., p.inset.x, p.inset.y])))) {
            Some(inverse) => mul4(&inverse, &self.corner),
            None => self.corner,
        };
        matrix_css(&about_centre(&m, self.size))
    }
}

/// `m`, which maps from a box's top left corner, for `transform-origin: 50% 50%`.
fn about_centre(m: &Mat4, size: Size) -> Mat4 {
    let (x, y) = (f64::from(size.width) / 2., f64::from(size.height) / 2.);
    let mut m = *m;
    for r in 0..4 { m[12 + r] += x * m[r] + y * m[4 + r]; }
    for c in 0..4 {
        m[4 * c] -= x * m[4 * c + 3];
        m[4 * c + 1] -= y * m[4 * c + 3];
    }
    m
}

/// The inverse of `m` for the plane `z = 0`.
pub(crate) fn inverse(m: &Mat4) -> Option<Mat4> {
    let [[a, b, c], [d, e, f], [g, h, i]] = inv3(homography(m))?;
    Some([a, d, 0., g, b, e, 0., h, 0., 0., 1., 0., c, f, 0., i])
}

fn matrix_css(m: &Mat4) -> String {
    let flat = [2, 3, 6, 7, 8, 9, 11, 14].iter().all(|&i| m[i] == 0.) && m[10] == 1. && m[15] == 1.;
    let values: Vec<f32> = if flat { [0, 1, 4, 5, 12, 13].iter().map(|&i| m[i] as f32).collect() } else { m.iter().map(|&v| v as f32).collect() };
    let values: Vec<String> = values.iter().map(|v| format!("{}", if *v == 0. { 0. } else { *v })).collect();
    format!("{}({})", if flat { "matrix" } else { "matrix3d" }, values.join(","))
}

/// One captured name.
pub(crate) struct Group {
    pub name: String,
    pub classes: String,
    /// The name of the group it is nested in.
    pub container: Option<String>,
    /// Whether what is nested in it stays inside the clip of its element.
    pub clips: bool,
    pub old: Option<(Image, Look)>,
    pub new: Option<(NodeId, Look)>,
}

impl Group {
    fn look(&self) -> Option<&Look> { self.new.as_ref().map(|n| &n.1).or(self.old.as_ref().map(|o| &o.1)) }
    /// What the groups nested in it are placed in, for one that has a new state and one that has not.
    fn look_around(&self, nested: &Group) -> Option<&Look> {
        if nested.new.is_some() { self.look() } else { self.old.as_ref().map(|o| &o.1).or(self.look()) }
    }
    fn keyframes_name(&self) -> String { format!("-ua-view-transition-group-anim-{}", self.name) }
    fn children_keyframes_name(&self) -> String { format!("-ua-view-transition-group-children-anim-{}", self.name) }
}

/// One pseudo-element of the tree.
struct Node { id: NodeId, parent: Option<usize>, mark: Mark, group: Option<usize> }

/// An animated tree, or the bare one of a transition whose update is still running.
pub(crate) struct View {
    pub dom: Dom,
    /// In tree order.
    nodes: Vec<Node>,
    pub groups: Vec<Group>,
    /// Whether the new state is captured: the tree has its user-agent values and animations.
    activated: bool,
    pub styles: Styles,
    pub base: Styles,
    pub anim: AnimationEngine,
    keyframes: ShadowEngines,
    tree: Option<PaintableTree>,
    /// What the styles came from: the originating element's style, which any restyle of it
    /// replaces, and the generation of the document.
    seen: Option<(Arc<ComputedStyle>, u64)>,
    /// The snapshot containing block: the viewport, or the padding box of the scope.
    area: Size,
    old_fonts: Vec<FontSpec>,
    old_text: String,
}

/// What the names made for `auto` and `match-element` begin with.
pub(crate) const GENERATED: &str = "-ua-element-";

/// A document of `size` that shows the placeholder of `document` and nothing else.
pub(crate) fn stand_in(document: NodeId, size: Size) -> PaintableTree {
    let style = ComputedStyle::default().anonymous_block();
    let mut shown = LayoutInputNode::element(u32::MAX >> 3, "div", style.clone(), Vec::new());
    if let LayoutInputNode::Element { replaced, .. } = &mut shown {
        (replaced.content, replaced.intrinsic_size) = (Some(makepad_web_layout::PaintContent::Image(placeholder(document))), Some(size));
    }
    compute_layout(&LayoutInputNode::element(u32::MAX >> 2, "div", style, vec![shown]), size, &mut FixedTextMeasurer)
}

/// The image of group `g` in the tree's display list.
fn picture(g: usize, new: bool) -> ImageHandle { ImageHandle(1 << 62 | (g as u64) << 1 | u64::from(new)) }

impl View {
    pub(crate) fn new(groups: Vec<Group>, old_fonts: Vec<FontSpec>, old_text: String, activated: bool, tag: u32) -> Self {
        let (mut dom, doc) = Dom::new_document();
        let host = dom.create_element(Namespace::Html, "div");
        let _ = dom.append_child(doc, host);
        let shadow = dom.attach_shadow(host, ShadowMode::Closed, false).expect("a div hosts a shadow tree");
        let mut view = Self {
            dom, nodes: Vec::new(), groups, activated, styles: Styles::default(), base: Styles::default(),
            anim: AnimationEngine::with_tag(tag), keyframes: ShadowEngines::default(), tree: None, seen: None, area: Size::ZERO, old_fonts, old_text,
        };
        let root = view.add(None, shadow, Part::Root, None, false);
        let parents: Vec<Option<usize>> = view.groups.iter().enumerate()
            .map(|(i, g)| view.groups.iter().position(|p| Some(&p.name) == g.container.as_ref()).filter(|&p| p != i)).collect();
        let top: Vec<usize> = (0..parents.len()).filter(|&i| parents[i].is_none()).collect();
        view.add_groups(root, &top, &parents);
        if activated {
            let css: String = (0..view.groups.len()).filter_map(|i| {
                let (g, parent) = (&view.groups[i], parents[i].map(|p| &view.groups[p]));
                let (old, _) = (&g.old.as_ref()?.1, g.new.as_ref()?);
                let parent = parent.and_then(|p| p.old.as_ref().map(|o| &o.1).or(p.look()));
                let [width, _, radius, shape] = &old.border;
                Some(format!("@keyframes {}{{from{{transform:{};width:{}px;height:{}px;backdrop-filter:{}}}}}\
                    @keyframes {}{{from{{border-width:{width};border-radius:{radius};corner-shape:{shape}}}}}", css_escape(&g.keyframes_name()),
                    old.transform(parent), old.size.width, old.size.height, old.props[BACKDROP_FILTER], css_escape(&g.children_keyframes_name())))
            }).collect();
            let mut engine = StyleEngine::new();
            engine.add_author_stylesheet(makepad_web_css::parse_stylesheet(&css));
            view.keyframes.insert(shadow, EngineInputs { doc, texts: vec![], adopted: vec![], hints: String::new() }, engine, true);
        }
        view
    }

    fn add(&mut self, parent: Option<usize>, above: NodeId, part: Part, group: Option<usize>, only: bool) -> usize {
        let id = self.dom.create_element(Namespace::Html, "div");
        let _ = self.dom.append_child(above, id);
        let (name, classes) = group.map_or_else(Default::default, |g| (self.groups[g].name.clone(), self.groups[g].classes.clone()));
        self.nodes.push(Node { id, parent, mark: Mark { part, name, classes, only }, group });
        self.nodes.len() - 1
    }

    fn add_groups(&mut self, above: usize, groups: &[usize], parents: &[Option<usize>]) {
        for &g in groups {
            let nested: Vec<usize> = (0..parents.len()).filter(|&i| parents[i] == Some(g)).collect();
            let group = self.add(Some(above), self.nodes[above].id, Part::Group, Some(g), groups.len() == 1);
            let pair = self.add(Some(group), self.nodes[group].id, Part::ImagePair, Some(g), nested.is_empty());
            let (old, new) = (self.groups[g].old.is_some(), self.groups[g].new.is_some());
            if old { self.add(Some(pair), self.nodes[pair].id, Part::Old, Some(g), !new); }
            if new { self.add(Some(pair), self.nodes[pair].id, Part::New, Some(g), !old); }
            if !nested.is_empty() {
                let children = self.add(Some(group), self.nodes[group].id, Part::GroupChildren, Some(g), false);
                self.add_groups(children, &nested, parents);
            }
        }
    }

    /// The group whose `::view-transition-group-children()` holds `node`'s group.
    fn container(&self, node: &Node) -> Option<&Group> {
        let children = &self.nodes[node.parent?];
        if children.mark.part != Part::GroupChildren { return None; }
        Some(&self.groups[children.group?])
    }

    /// The user-agent values of `node`.
    fn vars(&self, node: &Node) -> Vec<(&'static str, String)> {
        let Some(g) = node.group.filter(|_| self.activated).map(|g| &self.groups[g]) else { return Vec::new() };
        let both = g.old.is_some() && g.new.is_some();
        match node.mark.part {
            Part::Group => {
                let Some(look) = g.look() else { return Vec::new() };
                let mut out = vec![(VARS[0], format!("{}px", look.size.width)), (VARS[1], format!("{}px", look.size.height)),
                    (VARS[2], look.transform(self.container(node).and_then(|c| c.look_around(g))))];
                out.extend(VARS[3..9].iter().copied().zip(look.props.iter().cloned()));
                if both { out.push((VARS[9], css_escape(&g.keyframes_name()))); }
                out
            }
            Part::GroupChildren => {
                let Some(look) = g.look() else { return Vec::new() };
                let mut out: Vec<_> = VARS[11..15].iter().copied().zip(look.border.iter().cloned()).collect();
                if g.clips { out.push((VARS[15], "clip".into())); }
                if both { out.push((VARS[9], css_escape(&g.children_keyframes_name()))); }
                out
            }
            Part::ImagePair if both => vec![(VARS[10], "isolate".into())],
            Part::Old | Part::New => {
                let fade = if node.mark.part == Part::Old { "-ua-view-transition-fade-out" } else { "-ua-view-transition-fade-in" };
                vec![(VARS[9], if both { format!("{fade},-ua-mix-blend-mode-plus-lighter") } else { fade.into() })]
            }
            _ => Vec::new(),
        }
    }

    /// Styles the tree anew with the next synchronization.
    pub(crate) fn restyle(&mut self) { self.seen = None; }

    /// Takes the box and properties a live element has now.
    pub(crate) fn set_new_look(&mut self, g: usize, look: Look) {
        if let Some((_, old)) = &mut self.groups[g].new {
            if *old != look {
                *old = look;
                self.seen = None;
            }
        }
    }

    /// Gives the tree a snapshot containing block of `area`.
    pub(crate) fn resize(&mut self, area: Size) {
        if self.area != area { (self.area, self.tree) = (area, None); }
    }

    /// Styles, animates and lays out the tree for `now`. Returns whether what it shows may
    /// have changed.
    pub(crate) fn sync(&mut self, engine: &StyleEngine, origin: DomElement<'_>, origin_style: &Arc<ComputedStyle>, vp: ViewportCtx, now: f64, limit: usize) -> bool {
        let seen = (Arc::clone(origin_style), origin.dom.generation());
        let restyle = !self.seen.as_ref().is_some_and(|s| Arc::ptr_eq(&s.0, &seen.0) && s.1 == seen.1);
        let mut changed = restyle;
        if restyle {
            self.seen = Some(seen);
            let mut base = Styles::default();
            for i in 0..self.nodes.len() {
                let node = &self.nodes[i];
                let parent = node.parent.map_or(&**origin_style, |p| base.elements.get(&self.nodes[p].id).unwrap_or(&**origin_style));
                let mut style = part_style(engine, origin, &node.mark, parent, &self.vars(node), vp);
                if i == 0 && origin_style.box_style.display == Display::None { style.box_style.display = Display::None; }
                base.elements.insert(node.id, style);
            }
            if self.activated {
                crate::anim_patch::reconcile_styles(&self.dom, &mut self.anim, &mut self.base, &mut self.styles, base, engine,
                    &self.keyframes, vp, now, true, true, limit);
                // The map was replaced: what the last sample wrote into it is gone.
                if self.anim.has_effects() { self.anim.force_resample(); }
            } else {
                self.styles = base;
            }
        }
        if self.activated && (self.anim.has_effects() || restyle) && self.anim.needs_sample(now) {
            changed |= crate::anim_patch::sample_and_release(&self.dom, &mut self.anim, &mut self.base, &mut self.styles, engine, vp, now);
        }
        if changed || self.tree.is_none() {
            changed = true;
            let size = self.area;
            let mut around = ComputedStyle::default().anonymous_block();
            around.box_style.height = LengthOrAuto::Length(LengthPercentage::Px(size.height));
            let top = LayoutInputNode::element(u32::MAX >> 2, "div", around, vec![self.input(0)]);
            self.tree = Some(compute_layout(&top, size, &mut FixedTextMeasurer));
        }
        changed
    }

    fn input(&self, i: usize) -> LayoutInputNode {
        let node = &self.nodes[i];
        let children = (i + 1..self.nodes.len()).filter(|&c| self.nodes[c].parent == Some(i)).map(|c| self.input(c)).collect();
        let style = self.styles.elements.get(&node.id).cloned().unwrap_or_default();
        let mut input = LayoutInputNode::element(layout_id(node.id).0, "div", style, children);
        let source = node.group.and_then(|g| match node.mark.part {
            Part::Old => Some((g, false, self.groups[g].old.as_ref()?.0.size())),
            Part::New => Some((g, true, self.groups[g].new.as_ref()?.1.size)),
            _ => None,
        });
        if let (Some((g, new, size)), LayoutInputNode::Element { replaced, .. }) = (source, &mut input) {
            (replaced.content, replaced.intrinsic_size) = (Some(makepad_web_layout::PaintContent::Image(picture(g, new))), Some(size));
        }
        input
    }

    /// Whether an animation of the tree keeps the transition going: one that is running or paused,
    /// or that has events to deliver.
    pub(crate) fn has_active_animations(&self) -> bool {
        !self.anim.pending_events.is_empty() || !self.anim.newly_finished.is_empty()
            || self.anim.transitions.iter().any(|t| !t.canceled)
            || self.anim.animations.iter().any(|a| !a.canceled && (!a.finished || a.paused_at.is_some()))
            || self.anim.js_animations.iter().any(|a| !a.canceled && (!a.finished || a.paused))
    }

    pub(crate) fn find(&self, part: Part, name: &str) -> Option<NodeId> {
        self.nodes.iter().find(|n| n.mark.part == part && n.mark.name == name).map(|n| n.id)
    }

    /// The pseudo-element behind a node of the tree. A generated name is not given away.
    pub(crate) fn selector(&self, id: NodeId) -> Option<String> {
        self.nodes.iter().find(|n| n.id == id)
            .map(|n| n.mark.part.selector(if n.mark.name.starts_with(GENERATED) { "match-element" } else { &n.mark.name }))
    }

    pub(crate) fn style(&self, id: NodeId) -> Option<&ComputedStyle> { self.styles.elements.get(&id) }
    /// What the old images keep for the tree of the new state.
    pub(crate) fn into_old(self) -> (Vec<Group>, Vec<FontSpec>, String) { (self.groups, self.old_fonts, self.old_text) }

    /// Whether a box of the tree takes the input at `point`.
    pub(crate) fn covers(&self, point: Point) -> bool {
        let Some(mut tree) = self.tree.clone() else { return false };
        // The pseudo-elements take input outside the snapshot containing block too.
        const FAR: f32 = 65536.;
        (tree.viewport, tree.viewport_scroll) = (Size::new(2. * FAR, 2. * FAR), Point::new(-FAR, -FAR));
        makepad_web_paint::hit_test(&tree, Point::new(point.x + FAR, point.y + FAR))
            .is_some_and(|hit| self.nodes.iter().any(|n| layout_id(n.id) == hit.node))
    }

    /// The box of a node, once the tree is laid out.
    pub(crate) fn boxed(&self, id: NodeId) -> Option<&PaintNode> {
        self.tree.as_ref().filter(|_| self.activated)?.find(layout_id(id))
    }

    /// Adds a script animation of the pseudo-element `anim` names as its node.
    pub(crate) fn animate(&mut self, anim: crate::anim_runtime::JsAnimation, engine: &StyleEngine, vp: ViewportCtx, limit: usize) {
        let id = anim.id;
        self.anim.add_js_animation(anim, &self.dom, &self.base, &self.styles, engine, vp, limit);
        crate::anim_patch::seed_base_styles_in(&self.dom, &self.anim, &mut self.base, &self.styles, id);
    }

    /// Appends what the tree paints to `list`, in the coordinates of its snapshot containing
    /// block. `put` appends the items of an image, given the tables of the old ones.
    pub(crate) fn compose(&self, list: &mut DisplayList, live: &Capture, put: &dyn Fn(&mut DisplayList, &[DisplayItem], Option<Tables<'_>>)) {
        let Some(tree) = &self.tree else { return };
        let mut items = makepad_web_paint::build_display_list(tree, self.area).items.into_iter().peekable();
        while let Some(item) = items.next() {
            let DisplayItem::DrawImage { rect, image: ImageHandle(handle) } = item else {
                append(list, &[item], None, false, &mut |_, _| {});
                continue;
            };
            let g = (handle & !(1 << 62)) as usize >> 1;
            let Some(group) = self.groups.get(g) else { continue };
            let (image, tables) = if handle & 1 == 0 {
                (group.old.as_ref().map(|o| &o.0), Some((&self.old_fonts[..], &self.old_text[..])))
            } else {
                (group.new.as_ref().and_then(|n| live.images.get(&n.0)), None)
            };
            let Some(image) = image.filter(|i| i.rect.width > 0. && i.rect.height > 0.) else { continue };
            // A picture is cut at its content edge, but what an image of a transition paints may overflow.
            let cropped = match list.items.last() {
                Some(DisplayItem::PushClip { rect, .. }) => self.cropped(g, handle & 1 == 1, *rect),
                _ => false,
            };
            if cropped { list.items.pop(); }
            let (sx, sy) = (rect.width / image.rect.width, rect.height / image.rect.height);
            list.items.push(DisplayItem::PushTransform([sx, 0., 0., sy, rect.x - sx * image.rect.x, rect.y - sy * image.rect.y]));
            if image.clipped { list.items.push(DisplayItem::PushClip { rect: image.rect, radii: BorderRadii::ZERO }); }
            put(list, &image.items, tables);
            if image.clipped { list.items.push(DisplayItem::PopClip); }
            list.items.push(DisplayItem::PopTransform);
            if cropped { items.next_if(|i| matches!(i, DisplayItem::PopClip)); }
        }
    }

    /// Whether the clip at `rect` is the one of the painter at the content edge of an image whose
    /// box lets it show farther: without an overflow clip, or with a margin around it.
    fn cropped(&self, g: usize, new: bool, rect: Rect) -> bool {
        let part = if new { Part::New } else { Part::Old };
        let Some(boxed) = self.nodes.iter().find(|n| n.group == Some(g) && n.mark.part == part).and_then(|n| self.boxed(n.id)) else { return false };
        let style = &boxed.style.box_style;
        rect == boxed.content_rect() && match style.clip_axes() {
            (false, false) => style.object_view_box() != ObjectViewBox::None && !style.has_paint_containment(),
            (true, true) => !style.is_scroll_container() && style.overflow_clip_margin().1 > 0.,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(x: f32, y: f32, w: f32, h: f32, matrix: [f32; 6]) -> Image {
        Image { rect: Rect::new(x, y, w, h), matrix: from_affine(matrix), items: Vec::new(), clipped: false }
    }

    #[test]
    fn a_group_transform_is_about_the_centre_and_relative_to_its_container() {
        let style = ComputedStyle::default();
        let look = |i: Image| Look::new(&i, &style);
        let plain = look(image(30., 40., 20., 10., [1., 0., 0., 1., 0., -5.]));
        assert_eq!(plain.transform(None), "matrix(1,0,0,1,30,35)");
        // `scale(2)` about the box's own centre (20, 15) moves nothing but the size.
        let scaled = look(image(10., 10., 20., 10., [2., 0., 0., 2., -20., -15.]));
        assert_eq!(scaled.transform(None), "matrix(2,0,0,2,10,10)");
        let container = look(image(100., 50., 80., 80., [1., 0., 0., 1., 0., 0.]));
        let inner = look(image(110., 70., 20., 20., [1., 0., 0., 1., 0., 0.]));
        assert_eq!(inner.transform(Some(&container)), "matrix(1,0,0,1,10,20)");
    }

    #[test]
    fn the_tree_nests_groups_and_marks_only_children() {
        let style = ComputedStyle::default();
        let shot = || { let i = image(0., 0., 10., 10., [1., 0., 0., 1., 0., 0.]); let l = Look::new(&i, &style); (i, l) };
        let group = |name: &str, container: Option<&str>, old: bool, new: bool| Group {
            name: name.into(), classes: String::new(), container: container.map(str::to_owned), clips: false,
            old: old.then(shot), new: new.then(|| (NodeId(std::num::NonZeroU32::MIN), shot().1)),
        };
        let view = View::new(vec![group("a", None, true, true), group("b", Some("a"), true, false)], Vec::new(), String::new(), true, 7);
        let tree: Vec<String> = view.nodes.iter().map(|n| format!("{}{}", n.mark.part.selector(&n.mark.name), if n.mark.only { "!" } else { "" })).collect();
        assert_eq!(tree, ["::view-transition", "::view-transition-group(a)!", "::view-transition-image-pair(a)", "::view-transition-old(a)",
            "::view-transition-new(a)", "::view-transition-group-children(a)", "::view-transition-group(b)!",
            "::view-transition-image-pair(b)!", "::view-transition-old(b)!"]);
        assert_eq!(view.anim.id_tag(), 7);
        assert!(view.keyframes.values().all(|e| e.keyframes("-ua-view-transition-group-anim-a").is_some()
            && e.keyframes("-ua-view-transition-group-anim-b").is_none()));
    }
}
