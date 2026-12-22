//! Adapt computed paint before layout copies it into text runs, table edges and the canvas.
//! A single walk on the layout worker. The cascade, including inherited colours, stays intact
//! for the next layout. Replaced content and image resources never enter this pass.

use crate::ColorSchemeMode;
use makepad_web_css::{BackgroundImage, ComputedStyle};
use makepad_web_layout::LayoutInputNode;
use makepad_web_types::{Color, EdgeSizes};
use std::sync::Arc;

pub(crate) fn luminance(c: Color) -> f32 {
    let linear = |v: u8| {
        let v = v as f32 / 255.0;
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * linear(c.r) + 0.7152 * linear(c.g) + 0.0722 * linear(c.b)
}

fn range(c: Color) -> (f32, f32) {
    (c.r.min(c.g).min(c.b) as f32, c.r.max(c.g).max(c.b) as f32)
}

fn saturated(c: Color) -> bool {
    let (low, high) = range(c);
    high - low > 0.35 * high
}

fn mix(from: Color, to: Color, fraction: f32) -> Color {
    let channel = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * fraction).round() as u8;
    Color::rgb(channel(from.r, to.r), channel(from.g, to.g), channel(from.b, to.b))
}

fn over(c: Color, background: Color) -> Color {
    match c.a {
        0 => background,
        255 => c,
        a => mix(background, c, a as f32 / 255.0),
    }
}

/// Follow a single enclosing block through transparent wrappers. A sibling or a text run
/// ends the chain, so a dark header or an inline button can't classify a light page.
fn dark_canvas(mut node: &LayoutInputNode) -> Option<Color> {
    let mut canvas = Color::WHITE;
    while let LayoutInputNode::Element { tag, style, children, .. } = node {
        if style.box_style.display.is_inline_level() || style.is_out_of_flow()
            || !matches!(tag.as_str(), "html" | "body" | "div" | "main" | "section" | "article" | "table" | "tbody" | "tr" | "td") {
            break;
        }
        let bg = style.box_style.paint.background_color;
        canvas = over(bg, canvas);
        let y = luminance(canvas);
        // A single coloured cell can be a button on an otherwise transparent page.
        if y < 0.25 && (y <= 0.10 || !saturated(canvas) || matches!(tag.as_str(), "html" | "body" | "main")) {
            return Some(canvas);
        }
        if bg.a != 0 && !matches!(tag.as_str(), "html" | "body") {
            break;
        }
        let mut content = children.iter().filter(|child| match child {
            LayoutInputNode::Element { tag, .. } => tag != "head",
            LayoutInputNode::Text { text, .. } => !text.trim().is_empty(),
        });
        let Some(child) = content.next() else { break };
        if content.next().is_some() { break; }
        node = child;
    }
    None
}

pub(crate) fn adapt(root: &mut LayoutInputNode, scheme: ColorSchemeMode) {
    let ColorSchemeMode::AutoDark { surface, text, accent } = scheme else { return };
    let rgb = |[r, g, b]: [u8; 3]| Color::rgb(r, g, b);
    let palette = Palette { surface: rgb(surface), text: rgb(text), accent: rgb(accent) };
    let native = dark_canvas(root);
    if native.is_none() {
        palette.apply(root, palette.surface, false);
    }
    // A transparent canvas exposes the renderer's white ground. Extend a native dark
    // body through the margins of the host paper, or back the page with the host surface.
    if let LayoutInputNode::Element { style, .. } = root {
        let bg = style.box_style.paint.background_color;
        let canvas = native.unwrap_or_else(|| over(bg, palette.surface));
        if canvas != bg {
            Arc::make_mut(style).box_style.paint_mut().background_color = canvas;
        }
    }
}

struct Palette {
    surface: Color,
    text: Color,
    accent: Color,
}

impl Palette {
    fn background(&self, c: Color) -> Color {
        if c.a == 0 { return c; }
        let y = luminance(c);
        if y < 0.25 || (saturated(c) && y < 0.75) { return c; }
        // White lands on the surface. Darker papers rise gently above it, carrying
        // their channel offsets from neutral with them.
        let lift = 78.0 * (1.0 - y) / (1.0 + 2.5 * (1.0 - y));
        let grey = (c.r as f32 + c.g as f32 + c.b as f32) / 3.0;
        let channel = |base: u8, v: u8| (base as f32 + lift + 0.5 * (v as f32 - grey)).round() as u8;
        Color::rgba(channel(self.surface.r, c.r), channel(self.surface.g, c.g), channel(self.surface.b, c.b), c.a)
    }

    fn line(&self, c: Color) -> Color {
        let y = luminance(c);
        if c.a == 0 || y < 0.15 || saturated(c) { return c; }
        Color { a: c.a, ..mix(self.surface, self.text, 0.085 + 0.12 * (1.0 - y)) }
    }

    fn foreground(&self, c: Color, ground: Color) -> Color {
        if c.a == 0 { return c; }
        let y = luminance(c);
        if y >= 0.5 { return c; }
        let (low, high) = range(c);
        let mut ink = mix(self.text, self.surface, y.sqrt());
        if saturated(c) {
            // Near black, high saturation alone can describe a charcoal. Carry its
            // small chroma into the text instead of turning it into a bright accent.
            let (min, max) = range(self.accent);
            let chroma = high - low;
            let channel = |v: u8| (min + (v as f32 - low) * (max - min) / chroma).round() as u8;
            let accent = Color::rgb(channel(c.r), channel(c.g), channel(c.b));
            ink = mix(ink, accent, (chroma / (max - min).max(1.0)).min(1.0));
        }
        // Lift dim colours just far enough for readable text, preserving author alpha.
        let target = (luminance(ground) + 0.05) * 4.5 - 0.05;
        if luminance(ink) < target {
            let (mut lo, mut hi) = (0, 255);
            while lo < hi {
                let mid = (lo + hi) / 2;
                if luminance(mix(ink, self.text, mid as f32 / 255.0)) < target {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            ink = mix(ink, self.text, hi as f32 / 255.0);
        }
        Color { a: c.a, ..ink }
    }

    fn apply(&self, node: &mut LayoutInputNode, parent: Color, preserve: bool) {
        let LayoutInputNode::Element { style, children, tag, .. } = node else { return };
        let ComputedStyle { box_style: bs, inherited, .. } = Arc::make_mut(style);
        let original = bs.paint.background_color;
        let bg = if tag == "hr" { self.line(original) } else { self.background(original) };
        let ground = over(bg, parent);
        let mut keep_ink = if original.a == 0 { preserve } else { original.a == 255 && original == bg };
        if bg != original || bs.has_background_image() || bs.border_width != EdgeSizes::ZERO
            || bs.paint.outline_width > 0.0 || !bs.paint.box_shadow.is_empty() || bs.paint.text_decoration_color.is_some() {
            let paint = bs.paint_mut();
            paint.background_color = bg;
            for image in paint.background_images.iter_mut().rev() {
                if let BackgroundImage::Gradient(gradient) = image {
                    let mut preserved = true;
                    for stop in &mut gradient.stops {
                        let mapped = self.background(stop.color);
                        preserved &= stop.color.a == 255 && mapped == stop.color;
                        stop.color = mapped;
                    }
                    keep_ink = preserved;
                }
            }
            for c in &mut paint.border_color { *c = self.line(*c); }
            paint.outline_color = self.line(paint.outline_color);
            for shadow in &mut paint.box_shadow { shadow.color = self.line(shadow.color); }
            if !keep_ink {
                paint.text_decoration_color = paint.text_decoration_color.map(|c| self.foreground(c, ground));
            }
        }
        if !keep_ink {
            let ink = self.foreground(inherited.color, ground);
            if ink != inherited.color || !inherited.text_shadow.is_empty() {
                let inherited = Arc::make_mut(inherited);
                inherited.color = ink;
                for shadow in Arc::make_mut(&mut inherited.text_shadow) {
                    shadow.color = shadow.color.map(|c| self.line(c));
                }
            }
        }
        for child in children {
            self.apply(child, ground, keep_ink);
        }
    }
}
