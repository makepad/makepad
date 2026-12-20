#![forbid(unsafe_code)]
//! SVG `<foreignObject>`: its HTML content laid out as a small document of the element's
//! size and drawn into the SVG. Also SVG `<image>`: an uploaded picture or an SVG `data:` URL
//! fitted into the element's rectangle.
//!
//! The content is the markup the parser kept verbatim; it is styled by the UA sheet and the
//! SVG document's `<style>` text (where the embedding page also puts the rules that match the
//! content), laid out at the `foreignObject`'s user-space `width × height`, painted to a display
//! list and replayed into this raster under the SVG's current transform moved to `(x, y)`,
//! clipped to the element's rectangle. Replaying into the raster itself keeps the content as
//! sharp as the SVG's scale (page `zoom` included) and inside the node's own `filter`,
//! `clip-path`, `mask` and `opacity` layer.
//!
//! Cost: one style, layout and paint pass over the content per draw, O(content nodes) plus the
//! pixels its items cover.

use super::super::{Frame, Raster};
use makepad_svg::parse::{parse_svg_with, SvgParseOptions};
use makepad_svg::filter::decode_data_svg_url;
use makepad_svg::resolve::SvgBudget;
use makepad_svg::values::{PreserveAspectRatio, SvgLen};
use makepad_svg::xml::{parse_xml_arena, XmlArena};
use makepad_web_css::{
    mul_affine, parse_inline_style, parse_stylesheet, ComputedStyle, Display, LengthOrAuto, PseudoState, SelectorElement,
    StyleEngine, ViewportCtx,
};
use makepad_web_layout::{compute_layout, LayoutInputNode};
use makepad_web_types::{BorderRadii, DisplayItem, DisplayList, ImageHandle, Rect, Size, TextMeasurer};

/// The `href` prefix of a picture the page fetched and uploaded for an SVG element.
const IMAGE_HANDLE_HREF: &str = "makepad-image-handle:";

/// Where a picture of natural size `iw × ih` lands in `rect` under `par`.
fn fit(rect: Rect, iw: f32, ih: f32, par: PreserveAspectRatio) -> Rect {
    match par {
        PreserveAspectRatio::None => rect,
        PreserveAspectRatio::Align { x, y, slice } => {
            let (sx, sy) = (rect.width / iw, rect.height / ih);
            let s = if slice { sx.max(sy) } else { sx.min(sy) };
            let (w, h) = (iw * s, ih * s);
            Rect::new(rect.x + x.factor() * (rect.width - w), rect.y + y.factor() * (rect.height - h), w, h)
        }
    }
}

/// Content nested deeper than this is not drawn, which keeps the recursive tree build bounded.
const MAX_CONTENT_DEPTH: usize = 64;

/// Elements whose content is never rendered as boxes.
fn is_unrendered(tag: &str) -> bool {
    matches!(tag, "style" | "script" | "head" | "title" | "link" | "meta" | "template" | "svg")
}

/// An element of the content's arena, for selector matching. The wrapper root is no element:
/// the content's top-level elements have no parent element.
#[derive(Clone, Copy)]
struct ContentEl<'a> {
    arena: &'a XmlArena,
    idx: usize,
}

impl<'a> ContentEl<'a> {
    fn at(self, idx: usize) -> Self {
        Self { arena: self.arena, idx }
    }

    fn siblings(self) -> &'a [usize] {
        match self.arena.nodes[self.idx].parent {
            Some(p) => &self.arena.nodes[p].children,
            None => &[],
        }
    }
}

impl SelectorElement for ContentEl<'_> {
    fn local_name(&self) -> &str {
        &self.arena.nodes[self.idx].tag
    }
    fn id(&self) -> Option<&str> {
        self.arena.nodes[self.idx].attr("id")
    }
    fn has_class(self, class: &str) -> bool {
        self.arena.nodes[self.idx].attr("class").is_some_and(|c| c.split_ascii_whitespace().any(|c| c == class))
    }
    fn attr(&self, name: &str) -> Option<&str> {
        self.arena.nodes[self.idx].attr(&name.to_ascii_lowercase())
    }
    fn parent_element(self) -> Option<Self> {
        let p = self.arena.nodes[self.idx].parent?;
        (Some(p) != self.arena.root).then(|| self.at(p))
    }
    fn prev_element_sibling(self) -> Option<Self> {
        self.arena.nodes[self.idx].prev_sibling.map(|i| self.at(i))
    }
    fn next_element_sibling(self) -> Option<Self> {
        let sib = self.siblings();
        let pos = sib.iter().position(|&i| i == self.idx)?;
        sib.get(pos + 1).map(|&i| self.at(i))
    }
    fn first_element_child(self) -> Option<Self> {
        self.arena.nodes[self.idx].children.first().map(|&i| self.at(i))
    }
    fn is_empty(self) -> bool {
        let n = &self.arena.nodes[self.idx];
        n.children.is_empty() && n.text.is_empty()
    }
    fn is_root(self) -> bool {
        false
    }
    fn pseudo_state(self) -> PseudoState {
        PseudoState::default()
    }
}

struct Builder<'a> {
    arena: &'a XmlArena,
    engine: StyleEngine,
    vp: ViewportCtx,
    next_id: u32,
}

impl Builder<'_> {
    fn id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }

    /// The layout nodes of the children of arena node `idx`, styled under `parent`. An
    /// element's text comes before its child elements: the arena keeps no finer order.
    fn children(&mut self, idx: usize, parent: &ComputedStyle, depth: usize) -> Vec<LayoutInputNode> {
        let arena = self.arena;
        let node = &arena.nodes[idx];
        let mut out = Vec::new();
        if !node.text.trim().is_empty() {
            let id = self.id();
            out.push(LayoutInputNode::text(id, &node.text));
        }
        if depth >= MAX_CONTENT_DEPTH {
            return out;
        }
        for &c in &node.children {
            let el = &arena.nodes[c];
            if is_unrendered(&el.tag) {
                continue;
            }
            let inline = el.attr("style").map(parse_inline_style).unwrap_or_default();
            let style = self.engine.compute_style(ContentEl { arena, idx: c }, Some(parent), &inline, self.vp);
            if style.box_style.display == Display::None {
                continue;
            }
            let kids = self.children(c, &style, depth + 1);
            let id = self.id();
            out.push(LayoutInputNode::element(id, &el.tag, style, kids));
        }
        out
    }
}

impl Raster<'_> {
    /// Draws `<image>` in the user-space rectangle `rect`, clipped to it: the picture the page
    /// uploaded for `href` (`makepad-image-handle:<n>`) or the SVG document of a `data:` URL,
    /// placed by `par`. Other sources draw nothing until the page hands them over.
    pub(in super::super) fn draw_svg_image(&mut self, rect: Rect, href: &str, par: PreserveAspectRatio,
        budget: &mut SvgBudget, measurer: &mut dyn TextMeasurer) {
        if !(rect.width > 0.0 && rect.height > 0.0) || self.hidden > 0 {
            return;
        }
        let res = self.res;
        let picture = href.strip_prefix(IMAGE_HANDLE_HREF).and_then(|n| n.parse().ok()).and_then(|n| res.images.get(&ImageHandle(n)));
        let data = if picture.is_none() { decode_data_svg_url(href) } else { None };
        if picture.is_none() && data.is_none() {
            return;
        }
        let (saved_clip, depth) = (self.clip.clone(), self.frames.len());
        self.item(&DisplayList::default(), &DisplayItem::PushClip { rect, radii: BorderRadii::ZERO });
        if let Some(fb) = picture.filter(|fb| fb.width > 0 && fb.height > 0) {
            self.picture(fit(rect, fb.width as f32, fb.height as f32, par), Some(fb));
        } else if let Some((src, _)) = data {
            let key = format!("data-image:{}", budget.active_ids.len());
            if budget.push_ref(&key) {
                if let Ok(mut ext) = parse_svg_with(&src, &SvgParseOptions::web()) {
                    match (ext.width_len, ext.height_len) {
                        (Some(SvgLen::Px(iw)), Some(SvgLen::Px(ih))) if iw > 0.0 && ih > 0.0 => {
                            ext.preserve_aspect_ratio = PreserveAspectRatio::None;
                            self.render_svg_viewport(&ext, fit(rect, iw, ih, par), false, budget, measurer);
                        }
                        _ => {
                            ext.preserve_aspect_ratio = par;
                            self.render_svg_viewport(&ext, rect, false, budget, measurer);
                        }
                    }
                }
                budget.pop_ref();
            }
        }
        while self.frames.len() > depth {
            let kind = self.frames.last().map(Frame::kind).expect("an open frame");
            self.pop(kind);
        }
        self.clip = saved_clip;
    }

    /// Draws the content of `<foreignObject>` element `markup` in the user-space rectangle
    /// `rect`, styled by the SVG document's style text `css`, clipped to `rect` when `clip`.
    pub(in super::super) fn draw_foreign_object(&mut self, rect: Rect, markup: &str, css: &str, clip: bool, measurer: &mut dyn TextMeasurer) {
        if !(rect.width > 0.0 && rect.height > 0.0) || markup.trim().is_empty() || self.hidden > 0 {
            return;
        }
        // `markup` is the whole element, so selectors through `foreignObject` match its content.
        let arena = parse_xml_arena(&format!("<svg>{markup}</svg>"), usize::MAX);
        let Some(root) = arena.root.and_then(|svg| arena.nodes[svg].children.first().copied()) else { return };
        let mut engine = StyleEngine::new();
        if !css.trim().is_empty() {
            engine.add_author_stylesheet(parse_stylesheet(css));
        }
        let mut wrapper = ComputedStyle::default();
        wrapper.box_style.display = Display::Block;
        wrapper.box_style.width = LengthOrAuto::px(rect.width);
        wrapper.box_style.height = LengthOrAuto::px(rect.height);
        let vp = ViewportCtx { width: rect.width, height: rect.height, ..ViewportCtx::default() };
        let mut b = Builder { arena: &arena, engine, vp, next_id: 0 };
        let children = b.children(root, &wrapper, 0);
        if children.is_empty() {
            return;
        }
        let tree = compute_layout(&LayoutInputNode::element(0, "div", wrapper, children), Size::new(rect.width, rect.height), measurer);
        let list = crate::build_display_list(&tree, Size::new(rect.width, rect.height));
        let (saved_xf, saved_clip, depth) = (self.transform, self.clip.clone(), self.frames.len());
        self.transform = mul_affine(self.transform, [1.0, 0.0, 0.0, 1.0, rect.x, rect.y]);
        if clip {
            self.item(&list, &DisplayItem::PushClip { rect: Rect::new(0.0, 0.0, rect.width, rect.height), radii: BorderRadii::ZERO });
        }
        for item in &list.items {
            self.item(&list, item);
        }
        while self.frames.len() > depth {
            let kind = self.frames.last().map(Frame::kind).expect("an open frame");
            self.pop(kind);
        }
        (self.transform, self.clip) = (saved_xf, saved_clip);
    }
}
