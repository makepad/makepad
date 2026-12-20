#![forbid(unsafe_code)]
//! The page box (CSS Paged Media 3 §3, §7): its size, margins and orientation, the page area
//! inside it, and what it paints itself.

use super::cascade::{PageCascade, PageKey, PageRules};
use super::flow::Flow;
use super::laid::Laid;
use super::{important, Boxes};
use crate::tree_build::Pictures;
use makepad_web_css::{
    BackgroundClip, BoxSizing, ComputedStyle, Declaration, Display, Edges, EffectsGroup, LengthOrAuto, LengthPercentage, Position, SizeLimits, Token,
};
use makepad_web_layout::LayoutInputNode;
use makepad_web_types::{BorderRadii, DisplayItem, DisplayList, EdgeSizes, Point, Rect, Size, TextMeasurer};

/// How a finished page is turned (§7.2 `page-orientation`).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Turn { Upright, Left, Right }

/// The page box of one page.
pub(super) struct Frame {
    /// The declarations and the computed style of the page context.
    pub declarations: Vec<Declaration>,
    pub style: ComputedStyle,
    pub margin_boxes: Vec<(usize, Vec<Declaration>)>,
    pub size: Size,
    pub margin: EdgeSizes,
    padding: EdgeSizes,
    /// The page area, in the page box.
    pub area: Rect,
    turn: Turn,
}

/// The margins, the content and the whole of a page box along one axis (§3.3.2).
fn axis(sheet: f32, content: Option<f32>, start: Option<f32>, end: Option<f32>, edges: f32) -> (f32, f32, f32, f32) {
    // A page has to hold something, or the content would never end.
    const LEAST: f32 = 1.0;
    let Some(content) = content else {
        let (start, end) = (start.unwrap_or(0.0), end.unwrap_or(0.0));
        return (start, end, (sheet - start - end - edges).max(LEAST), sheet);
    };
    let content = content.max(LEAST);
    let spare = sheet - content - edges;
    let (start, end) = match (start, end) {
        (None, None) => (spare / 2.0, spare / 2.0),
        (None, Some(end)) => (spare - end, end),
        (Some(start), None) => (start, spare - start),
        // Nothing gives way, so the page box is as large as they ask.
        (Some(start), Some(end)) => return (start, end, content, start + content + end + edges),
    };
    (start, end, content, sheet)
}

/// The size `size` gives the page box (§3.1), `default` when it leaves it to the printer.
fn sheet_size(value: &[Token], default: Size, boxes: &Boxes, style: &ComputedStyle) -> Option<Size> {
    const MM: f32 = 96.0 / 25.4;
    const IN: f32 = 96.0;
    let words: Vec<_> = value.iter().filter(|t| **t != Token::Whitespace).collect();
    if words.iter().all(|t| matches!(t, Token::Ident(_))) {
        let (mut size, mut wide) = (None, None);
        for token in words {
            let Token::Ident(word) = token else { continue };
            size = Some(match word.to_ascii_lowercase().as_str() {
                "auto" => default,
                "portrait" => { wide = Some(false); continue; }
                "landscape" => { wide = Some(true); continue; }
                "a5" => Size::new(148.0 * MM, 210.0 * MM),
                "a4" => Size::new(210.0 * MM, 297.0 * MM),
                "a3" => Size::new(297.0 * MM, 420.0 * MM),
                "b5" => Size::new(176.0 * MM, 250.0 * MM),
                "b4" => Size::new(250.0 * MM, 353.0 * MM),
                "jis-b5" => Size::new(182.0 * MM, 257.0 * MM),
                "jis-b4" => Size::new(257.0 * MM, 364.0 * MM),
                "letter" => Size::new(8.5 * IN, 11.0 * IN),
                "legal" => Size::new(8.5 * IN, 14.0 * IN),
                "ledger" => Size::new(11.0 * IN, 17.0 * IN),
                _ => return None,
            });
        }
        let size = size.unwrap_or(default);
        return Some(match wide {
            Some(wide) if wide != (size.width > size.height) => Size::new(size.height, size.width),
            _ => size,
        });
    }
    // Lengths are in the units of the page context, as a width and a height of it would be.
    let (mut lengths, mut depth) = (vec![Vec::new()], 0);
    for token in value {
        match token {
            Token::Percentage(_) => return None,
            Token::Function(_) | Token::LeftParen => depth += 1,
            Token::RightParen => depth -= 1,
            Token::Whitespace if depth == 0 => {
                if lengths.last().is_some_and(|l| !l.is_empty()) { lengths.push(Vec::new()); }
                continue;
            }
            _ => {}
        }
        lengths.last_mut()?.push(token.clone());
    }
    lengths.retain(|l| !l.is_empty());
    let width = lengths.first()?;
    let height = lengths.get(1).unwrap_or(width);
    let set = |name: &str, value: &Vec<Token>| Declaration { name: name.into(), value: value.clone(), important: false, raw: None };
    let probe = boxes.cascade(&[set("width", width), set("height", height)], Some(style));
    let size = Size::new(probe.box_style.width.resolve(0.0)?, probe.box_style.height.resolve(0.0)?);
    Some(if size.width > 0.0 && size.height > 0.0 { size } else { default })
}

/// The last declaration of `name` that `read` can use. An important one comes after the others.
fn descriptor<T>(declarations: &[Declaration], name: &str, read: impl Fn(&[Token]) -> Option<T>) -> Option<T> {
    declarations.iter().rev().filter(|d| d.name == name).find_map(|d| read(&d.value))
}

impl Frame {
    /// The box of page `key`. `defaults` are the printer's own: the paper and its margins.
    pub(super) fn new(rules: &PageRules, key: &PageKey<'_>, defaults: (Size, &[Declaration]), boxes: &Boxes) -> Self {
        let PageCascade { page, boxes: margin_boxes } = rules.cascade(key);
        // To an element, `size` is its width and height.
        let (descriptors, declarations): (Vec<_>, Vec<_>) = defaults.1.iter().cloned().chain(page)
            .partition(|d| matches!(d.name.as_str(), "size" | "page-orientation"));
        let style = boxes.page(&declarations);
        let sheet = descriptor(&descriptors, "size", |value| sheet_size(value, defaults.0, boxes, &style)).unwrap_or(defaults.0);
        let turn = descriptor(&descriptors, "page-orientation", |value| value.iter().find_map(|t| match t {
            Token::Ident(word) if word.eq_ignore_ascii_case("rotate-left") => Some(Turn::Left),
            Token::Ident(word) if word.eq_ignore_ascii_case("rotate-right") => Some(Turn::Right),
            Token::Ident(word) if word.eq_ignore_ascii_case("upright") => Some(Turn::Upright),
            _ => None,
        })).unwrap_or(Turn::Upright);
        let bs = &style.box_style;
        let (border, padding) = (bs.border_width, resolve_edges(&bs.padding, sheet));
        let limits = &bs.limits;
        let solve = |base: f32, size: &LengthOrAuto, least: &LengthOrAuto, most: &LengthOrAuto, start: &LengthOrAuto, end: &LengthOrAuto, edges: f32| {
            let content = |l: &LengthOrAuto| l.resolve(base).map(|v| if limits.box_sizing == BoxSizing::BorderBox { (v - edges).max(0.0) } else { v });
            let (start, end) = (start.resolve(base), end.resolve(base));
            let solved = axis(base, content(size), start, end, edges);
            let kept = solved.2.min(content(most).unwrap_or(f32::INFINITY)).max(content(least).unwrap_or(0.0));
            if kept == solved.2 { solved } else { axis(base, Some(kept), start, end, edges) }
        };
        let (left, right, width, whole_width) = solve(sheet.width, &bs.width, &limits.min_width, &limits.max_width,
            &bs.margin.left, &bs.margin.right, border.horizontal() + padding.horizontal());
        let (top, bottom, height, whole_height) = solve(sheet.height, &bs.height, &limits.min_height, &limits.max_height,
            &bs.margin.top, &bs.margin.bottom, border.vertical() + padding.vertical());
        Frame {
            size: Size::new(whole_width, whole_height),
            margin: EdgeSizes { top, right, bottom, left },
            padding,
            area: Rect::new(left + border.left + padding.left, top + border.top + padding.top, width, height),
            declarations, margin_boxes, turn, style,
        }
    }

    pub(super) fn area_size(&self) -> Size { Size::new(self.area.width, self.area.height) }

    /// The page's own background, which covers all of it, margins included (§3.2).
    pub(super) fn background(&self, boxes: &Boxes, pictures: &Pictures) -> Option<LayoutInputNode> {
        let bs = &self.style.box_style;
        if bs.paint.background_color.a == 0 && !bs.has_background_image() { return None; }
        let (m, b, p) = (self.margin, bs.border_width, self.padding);
        // It is positioned in the box `background-origin` names: that is the padding box here.
        let sum = |a: EdgeSizes, b: EdgeSizes| EdgeSizes { top: a.top + b.top, right: a.right + b.right, bottom: a.bottom + b.bottom, left: a.left + b.left };
        let (around, within) = match bs.paint.background_origins.first() {
            Some(BackgroundClip::BorderBox) => (m, sum(b, p)),
            Some(BackgroundClip::ContentBox) => (sum(sum(m, b), p), EdgeSizes::ZERO),
            _ => (sum(m, b), p),
        };
        let css = format!("display: block; position: absolute; left: 0; top: 0; margin: 0; border-style: solid; border-color: transparent; \
            border-image: none; border-radius: 0; outline: none; box-shadow: none; box-sizing: content-box; background-clip: border-box; \
            background-origin: padding-box; border-width: {}px {}px {}px {}px; {}", around.top, around.right, around.bottom, around.left, self.content_css(within));
        Some(self.part(&css, boxes, pictures))
    }

    /// The border and the outline around the page area.
    pub(super) fn border(&self, boxes: &Boxes, pictures: &Pictures) -> Option<LayoutInputNode> {
        let bs = &self.style.box_style;
        if bs.border_width == EdgeSizes::ZERO && bs.paint.outline_width == 0.0 && bs.paint.box_shadow.is_empty() { return None; }
        let css = format!("display: block; position: absolute; left: {}px; top: {}px; margin: 0; background: none; box-sizing: content-box; {}",
            self.margin.left, self.margin.top, self.content_css(self.padding));
        Some(self.part(&css, boxes, pictures))
    }

    fn content_css(&self, p: EdgeSizes) -> String {
        format!("padding: {}px {}px {}px {}px; width: {}px; height: {}px; min-width: 0; min-height: 0; max-width: none; max-height: none",
            p.top, p.right, p.bottom, p.left, self.area.width, self.area.height)
    }

    fn part(&self, css: &str, boxes: &Boxes, pictures: &Pictures) -> LayoutInputNode {
        let declarations: Vec<_> = self.declarations.iter().cloned().chain(important(css)).collect();
        let style = pictures.used_style(&boxes.page(&declarations));
        LayoutInputNode::element(1, "div", style, Vec::new())
    }

    /// The part of the document's canvas that shows on this page, under the page area and its
    /// padding. `flowed` is the length of the page areas before this one.
    pub(super) fn canvas(&self, list: &mut DisplayList, boxes: &Boxes, flow: &Flow, laid: &Laid, flowed: f32, length: f32, measurer: &mut dyn TextMeasurer) {
        let Some(canvas) = &flow.canvas else { return };
        let shown = Rect::new(self.area.x - self.padding.left, self.area.y - self.padding.top,
            self.area.width + self.padding.horizontal(), self.area.height + self.padding.vertical());
        list.push(DisplayItem::PushClip { rect: shown, radii: BorderRadii::default() });
        let color = canvas.box_style.paint.background_color;
        if color.a > 0 { list.push(DisplayItem::FillRect { rect: shown, color, radii: BorderRadii::default() }); }
        if let Some(root) = canvas.box_style.has_background_image().then(|| laid.tree.find(flow.root_box())).flatten() {
            // Positioned against the root's padding box, over all the pages.
            let first = laid.first_origin();
            let outer = root.padding_box;
            let mut at = Point::new(outer.x - first.x + self.area.x, outer.y - first.y + self.area.y);
            let mut size = Size::new(outer.width, outer.height);
            match (laid.vertical(), flow.rtl) {
                (false, _) => { at.y -= flowed; size.height = length; }
                // Side by side from the left, whichever way the pages follow each other.
                (true, leftward) => { at.x = if leftward { self.area.x } else { at.x } - flowed; size.width = length; }
            }
            let mut style = canvas.clone();
            let bs = &mut style.box_style;
            let px = LengthOrAuto::px;
            (bs.display, bs.position) = (Display::Block, Position::Absolute);
            bs.pos_mut().inset = Edges { top: px(at.y), right: LengthOrAuto::Auto, bottom: LengthOrAuto::Auto, left: px(at.x) };
            bs.margin = Edges { top: px(0.0), right: px(0.0), bottom: px(0.0), left: px(0.0) };
            (bs.width, bs.height, bs.border_width) = (px(size.width), px(size.height), EdgeSizes::ZERO);
            (bs.limits, bs.fx) = (SizeLimits::initial(), EffectsGroup::initial());
            bs.limits_mut().box_sizing = BoxSizing::BorderBox;
            bs.paint_mut().box_shadow.clear();
            bs.paint_mut().outline_width = 0.0;
            bs.paint_mut().background_color.a = 0;
            super::draw(list, boxes, self.size, vec![LayoutInputNode::element(1, "div", style, Vec::new())], measurer);
        }
        list.push(DisplayItem::PopClip);
    }

    /// The page as it lies on the output: turned as `page-orientation` says.
    pub(super) fn turned(&self, mut list: DisplayList) -> DisplayList {
        let Size { width, height } = self.size;
        let matrix = match self.turn {
            Turn::Upright => return list,
            Turn::Right => [0.0, 1.0, -1.0, 0.0, height, 0.0],
            Turn::Left => [0.0, -1.0, 1.0, 0.0, 0.0, width],
        };
        list.items.insert(0, DisplayItem::PushTransform(matrix));
        list.push(DisplayItem::PopTransform);
        (list.viewport, list.content_size) = (Size::new(height, width), Size::new(height, width));
        list
    }
}

/// Percentages of a page box are of its own size, along each axis.
pub(super) fn resolve_edges(edges: &Edges<LengthPercentage>, base: Size) -> EdgeSizes {
    EdgeSizes {
        top: edges.top.resolve(base.height).max(0.0),
        right: edges.right.resolve(base.width).max(0.0),
        bottom: edges.bottom.resolve(base.height).max(0.0),
        left: edges.left.resolve(base.width).max(0.0),
    }
}
