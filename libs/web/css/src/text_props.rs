//! Text decoration and wrapping properties: `text-decoration-style`,
//! `-thickness`, `text-underline-offset` (CSS Text Decoration 4), the
//! `text-decoration` shorthand, `text-wrap` (CSS Text 4 §6) and `hyphens`
//! (CSS Text 3 §6.1), `letter-spacing`, `word-spacing` (CSS Text 3 §8) and `tab-size`
//! (CSS Text 3 §4.2), `text-shadow` (CSS Text Decoration 3 §4) and the legacy line clamp:
//! `-webkit-line-clamp` with `-webkit-box-orient` (CSS Overflow 4 §5.3).

use crate::shorthand::{ident_in, ident_tok, kw, parse_lp, set_inh, single, Builder, Longhand};
use crate::style::{BoxStyle, Display, InheritedStyle, PropId};
use crate::tokenizer::Token;
use crate::values::{parse_color, parse_length, parse_length_percentage, parse_number, split_commas, split_components, LengthCtx};
use makepad_web_types::{Color, DecorationStyle};
use std::sync::Arc;

/// `text-wrap`: `pretty` and `stable` wrap as `wrap`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextWrap {
    #[default]
    Wrap,
    NoWrap,
    Balance,
}

/// `hyphens`. `auto` has no dictionaries and behaves as `manual`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Hyphens {
    None,
    #[default]
    Manual,
    Auto,
}

/// `tab-size`: the distance between tab stops.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TabSize {
    /// A count of space advances.
    Spaces(f32),
    Px(f32),
}

impl Default for TabSize {
    fn default() -> Self {
        Self::Spaces(8.0)
    }
}

/// The widest tab stop laid out: the largest distance an `f32` still counts in whole pixels.
/// A wider `tab-size` is valid and computes to itself; its tabs reach this far.
pub const MAX_TAB_STOP: f32 = 16_777_216.0;

impl TabSize {
    /// The distance between tab stops in pixels, for a space `space_width` wide (which includes
    /// its letter and word spacing). `None` when tabs have no width: a zero stop, or one that
    /// is not a number. Never above `MAX_TAB_STOP`.
    pub fn stop(self, space_width: f32) -> Option<f32> {
        let stop = match self {
            Self::Spaces(n) => n * space_width,
            Self::Px(v) => v,
        };
        (stop > 0.0).then(|| stop.min(MAX_TAB_STOP))
    }
}

/// One `text-shadow`: a copy of the text and its decorations, moved and blurred.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextShadow {
    pub x: f32,
    pub y: f32,
    /// The blur radius; the Gaussian's standard deviation is half of it.
    pub blur: f32,
    /// `None` is `currentcolor`: the colour of the text it is under.
    pub color: Option<Color>,
}

/// The shadows one `text-shadow` keeps. Each is a copy of all the element's text, so the list
/// multiplies what an element paints; the shadows past this many, the bottom ones, are dropped.
pub const MAX_TEXT_SHADOWS: usize = 64;

/// `none | [<color>? && <length>{2,3}]#`. The whole list is checked; the first
/// `MAX_TEXT_SHADOWS` of it are kept.
fn text_shadows(v: &[Token], ctx: &LengthCtx, color: impl Fn(&[Token]) -> Option<Color>) -> Option<Arc<[TextShadow]>> {
    if ident_in(v, &["none"]) {
        return Some(Arc::from([]));
    }
    let mut list = text_shadow_layers(v, ctx, color)?;
    if list.len() > MAX_TEXT_SHADOWS {
        static WARN: std::sync::Once = std::sync::Once::new();
        WARN.call_once(|| eprintln!("CSS text-shadow: a list of {} shadows keeps its first {MAX_TEXT_SHADOWS}", list.len()));
        list.truncate(MAX_TEXT_SHADOWS);
    }
    Some(list.into())
}

fn text_shadow_layers(v: &[Token], ctx: &LengthCtx, color: impl Fn(&[Token]) -> Option<Color>) -> Option<Vec<TextShadow>> {
    split_commas(v).into_iter().map(|layer| {
        let (mut lengths, mut ink, mut closed) = (Vec::new(), None, false);
        for c in split_components(layer) {
            if let Some(l) = parse_length(c, ctx).filter(|l| l.is_finite()) {
                // The lengths stand together: a colour between them is an error.
                if closed { return None; }
                lengths.push(l);
            } else if ink.is_none() {
                ink = Some(if ident_in(c, &["currentcolor"]) { None } else { Some(color(c)?) });
                closed = !lengths.is_empty();
            } else {
                return None;
            }
        }
        let blur = lengths.get(2).copied().unwrap_or(0.0);
        ((2..=3).contains(&lengths.len()) && blur >= 0.0)
            .then(|| TextShadow { x: lengths[0], y: lengths[1], blur, color: ink.flatten() })
    }).collect()
}

/// `line-clamp` (CSS Overflow 4 §5.2).
#[derive(Clone, Debug, PartialEq)]
pub struct LineClamp {
    /// The line the block ends on; `None` is `auto`: the last line that fits its height.
    pub lines: Option<u32>,
    /// What ends the last line (`block-ellipsis`); `None` is `no-ellipsis`.
    pub ellipsis: Option<Arc<str>>,
}

/// `none | auto | [<integer [1,inf]> || <block-ellipsis>]`, where the block ellipsis is
/// `auto | no-ellipsis | <string>`.
fn parse_line_clamp(v: &[Token]) -> Option<Option<LineClamp>> {
    if ident_in(v, &["none"]) {
        return Some(None);
    }
    let (mut lines, mut auto, mut ellipsis) = (None, 0, None);
    for c in split_components(v) {
        match c {
            [Token::Number { value, is_integer: true, .. }] if *value >= 1.0 && lines.is_none() => lines = Some(*value as u32),
            [Token::Ident(w)] if w.eq_ignore_ascii_case("auto") => auto += 1,
            [Token::Ident(w)] if w.eq_ignore_ascii_case("ellipsis") && ellipsis.is_none() => ellipsis = Some(Some(Arc::from("…"))),
            [Token::Ident(w)] if w.eq_ignore_ascii_case("no-ellipsis") && ellipsis.is_none() => ellipsis = Some(None),
            [Token::String(s)] if ellipsis.is_none() => ellipsis = Some(Some(Arc::from(s.as_str()))),
            _ => return None,
        }
    }
    // One `auto` beside a count is the ellipsis; alone, or first of two, it is the count.
    let valid = match (lines, auto, &ellipsis) {
        (Some(_), 0, _) | (Some(_), 1, None) | (None, 0, Some(_)) | (None, 1, _) | (None, 2, None) => true,
        _ => false,
    };
    valid.then(|| Some(LineClamp { lines, ellipsis: ellipsis.unwrap_or_else(|| Some(Arc::from("\u{2026}"))) }))
}

impl BoxStyle {
    /// How the block's lines are clamped: `line-clamp`, or else the legacy trio
    /// `display: -webkit-box`, `-webkit-box-orient: vertical` and `-webkit-line-clamp: N`.
    /// Such a box is a flow root.
    pub fn clamp_lines(&self) -> Option<LineClamp> {
        if self.legacy_box {
            let lines = self.line_clamp.filter(|_| self.box_orient_vertical)?;
            return Some(LineClamp { lines: Some(lines), ellipsis: Some(Arc::from("\u{2026}")) });
        }
        self.standard_clamp().cloned()
    }

    /// `line-clamp` where it applies: on a block container, not on an inline box or a flex,
    /// grid or table box.
    pub fn standard_clamp(&self) -> Option<&LineClamp> {
        let block = matches!(self.display, Display::Block | Display::FlowRoot | Display::InlineBlock | Display::ListItem);
        self.std_line_clamp.as_ref().filter(|_| block && !self.legacy_box)
    }
}

const STYLES: [(&str, DecorationStyle); 5] = [
    ("solid", DecorationStyle::Solid),
    ("double", DecorationStyle::Double),
    ("dotted", DecorationStyle::Dotted),
    ("dashed", DecorationStyle::Dashed),
    ("wavy", DecorationStyle::Wavy),
];

const LINES: [&str; 5] = ["underline", "overline", "line-through", "none", "blink"];

fn marker_css(text: &str) -> String {
    use std::fmt::Write;
    let mut css = String::from("\"");
    for c in text.chars() {
        match c {
            '\x01'..='\x1f' | '\x7f' => { let _ = write!(css, "\\{:x} ", c as u32); }
            '"' | '\\' => { css.push('\\'); css.push(c); }
            '\0' => css.push('�'),
            _ => css.push(c),
        }
    }
    css.push('"');
    css
}

impl Builder<'_> {
    /// Resolve the clamp from its independently cascading longhands after all declarations.
    pub(crate) fn resolve_line_clamp(&mut self) {
        use PropId::{BlockEllipsis, Continue};
        let ext = self.bx.ext.as_deref();
        match ext.and_then(|e| e.extra(Continue)) {
            Some("collapse" | "discard") => {
                let marker = match ext.and_then(|e| e.extra(BlockEllipsis)) {
                    Some("ellipsis") => Some(Arc::from("…")),
                    Some(css) => match crate::tokenize(css).as_slice() {
                        [Token::String(s)] => Some(Arc::from(s.as_str())),
                        _ => None,
                    },
                    None => None,
                };
                let lines = self.bx.std_line_clamp.as_ref().and_then(|c| c.lines).or(self.bx.line_clamp);
                self.bx.std_line_clamp = Some(LineClamp { lines, ellipsis: marker });
            }
            Some("-webkit-legacy") => {}
            _ => self.bx.std_line_clamp = None,
        }
    }
}

impl Builder<'_> {
    pub(crate) fn apply_text_props(&mut self, id: PropId, v: &[Token]) -> bool {
        let ctx = self.ctx;
        match id {
            PropId::TextDecorationStyle => {
                let Some(s) = kw(v, &STYLES) else { return false };
                self.bx.text_decoration_style = s;
            }
            PropId::TextDecorationThickness => {
                // `from-font` has no font metric here and computes to `auto`.
                if ident_in(v, &["auto", "from-font"]) {
                    self.bx.text_decoration_thickness = None;
                } else {
                    let Some(t) = parse_lp(v, &ctx) else { return false };
                    self.bx.text_decoration_thickness = Some(t);
                }
            }
            PropId::TextUnderlineOffset => {
                if ident_in(v, &["auto"]) {
                    self.bx.text_underline_offset = None;
                } else {
                    let Some(o) = single(v).and_then(|c| parse_length(c, &ctx)) else { return false };
                    self.bx.text_underline_offset = Some(o);
                }
            }
            PropId::Hyphens => {
                let table = [("none", Hyphens::None), ("manual", Hyphens::Manual), ("auto", Hyphens::Auto)];
                let Some(h) = kw(v, &table) else { return false };
                set_inh!(self, hyphens, h);
            }
            PropId::LetterSpacing | PropId::WordSpacing => {
                if ident_in(v, &["normal"]) {
                    if id == PropId::LetterSpacing {
                        set_inh!(self, letter_spacing, 0.0);
                        if self.inherited.ext.as_ref().is_some_and(|e| e.letter_spacing_lp.is_some()) {
                            let mut e = (**self.inherited.ext.as_ref().unwrap()).clone();
                            e.letter_spacing_lp = None;
                            set_inh!(self, ext, Some(Arc::new(e)));
                        }
                    } else {
                        set_inh!(self, word_spacing, 0.0);
                        if self.inherited.ext.as_ref().is_some_and(|e| e.word_spacing_lp.is_some()) {
                            let mut e = (**self.inherited.ext.as_ref().unwrap()).clone();
                            e.word_spacing_lp = None;
                            set_inh!(self, ext, Some(Arc::new(e)));
                        }
                    }
                    return true;
                }
                let Some(lp) = single(v).and_then(|c| parse_length_percentage(c, &ctx)) else { return false };
                let px = match &lp {
                    crate::LengthPercentage::Px(v) => if v.is_nan() { 0.0 } else { *v },
                    other => other.resolve(ctx.font_size),
                };
                let lp_opt = match &lp {
                    crate::LengthPercentage::Px(_) => None,
                    _ => Some(lp),
                };
                if id == PropId::LetterSpacing {
                    set_inh!(self, letter_spacing, px);
                    if lp_opt.is_some() || self.inherited.ext.as_ref().is_some_and(|e| e.letter_spacing_lp.is_some()) {
                        let mut e = self.inherited.ext.as_deref().cloned().unwrap_or_default();
                        e.letter_spacing_lp = lp_opt;
                        set_inh!(self, ext, Some(Arc::new(e)));
                    }
                } else {
                    set_inh!(self, word_spacing, px);
                    if lp_opt.is_some() || self.inherited.ext.as_ref().is_some_and(|e| e.word_spacing_lp.is_some()) {
                        let mut e = self.inherited.ext.as_deref().cloned().unwrap_or_default();
                        e.word_spacing_lp = lp_opt;
                        set_inh!(self, ext, Some(Arc::new(e)));
                    }
                }
            }
            PropId::TabSize => {
                let Some(c) = single(v) else { return false };
                let literal_neg = matches!(c, [Token::Number { value, .. } | Token::Dimension { value, .. }] if *value < 0.0);
                if literal_neg {
                    return false;
                }
                let size = parse_number(c, &ctx)
                    .map(|n| TabSize::Spaces(if n.is_nan() { 0.0 } else { n.max(0.0) }))
                    .or_else(|| parse_length(c, &ctx).map(|n| TabSize::Px(if n.is_nan() { 0.0 } else { n.max(0.0) })));
                let Some(size) = size else { return false };
                set_inh!(self, tab_size, size);
            }
            PropId::WebkitLineClamp => {
                let lines = match single(v) {
                    _ if ident_in(v, &["none"]) => None,
                    Some([Token::Number { value, is_integer: true, .. }]) if *value >= 1.0 => Some(*value as u32),
                    _ => return false,
                };
                // Both names set the same clamp: the later declaration replaces the earlier.
                (self.bx.line_clamp, self.bx.std_line_clamp) = (lines, None);
            }
            PropId::LineClamp => {
                let Some(clamp) = parse_line_clamp(v) else { return false };
                let marker = clamp.as_ref().and_then(|c| c.ellipsis.as_deref()).map(|s| {
                    if s == "…" { "ellipsis".to_owned() } else { marker_css(s) }
                });
                if clamp.is_some() || self.bx.ext.is_some() {
                    let ext = self.bx.ext.get_or_insert_with(Default::default);
                    ext.set_extra(PropId::Continue, clamp.as_ref().map(|_| "collapse".to_owned()));
                    ext.set_extra(PropId::BlockEllipsis, marker);
                }
                (self.bx.std_line_clamp, self.bx.line_clamp) = (clamp, None);
            }
            PropId::WebkitBoxOrient => {
                let table = [("horizontal", false), ("inline-axis", false), ("vertical", true), ("block-axis", true)];
                let Some(vertical) = kw(v, &table) else { return false };
                self.bx.box_orient_vertical = vertical;
            }
            PropId::TextShadow => {
                let Some(list) = text_shadows(v, &ctx, |c| self.color(c, Color::BLACK)) else { return false };
                set_inh!(self, text_shadow, list);
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn copy_text_props(&mut self, id: PropId, sb: &BoxStyle, si: &InheritedStyle) {
        match id {
            PropId::WebkitLineClamp => self.bx.line_clamp = sb.line_clamp,
            PropId::LineClamp => {
                self.bx.std_line_clamp = sb.std_line_clamp.clone();
                for id in [PropId::Continue, PropId::BlockEllipsis] {
                    let value = sb.ext.as_deref().and_then(|e| e.extra(id)).map(str::to_owned);
                    if value.is_some() || self.bx.ext.is_some() {
                        self.bx.ext.get_or_insert_with(Default::default).set_extra(id, value);
                    }
                }
            }
            PropId::WebkitBoxOrient => self.bx.box_orient_vertical = sb.box_orient_vertical,
            PropId::LetterSpacing => set_inh!(self, letter_spacing, si.letter_spacing),
            PropId::WordSpacing => set_inh!(self, word_spacing, si.word_spacing),
            PropId::TabSize => set_inh!(self, tab_size, si.tab_size),
            PropId::TextShadow => set_inh!(self, text_shadow, si.text_shadow.clone()),
            _ => unreachable!("not a text property"),
        }
    }
}

macro_rules! rebased {
    ($($field:ident),* $(,)?) => {
        impl InheritedStyle {
            /// This style moved under another parent: each property that equals `base`'s
            /// (so was inherited from it, or set to the same value) takes `onto`'s value. It
            /// gives a `::first-letter`, computed under its block, the inherited style of the
            /// inline box its text sits in.
            pub fn rebased(&self, base: &Self, onto: &Self) -> Self {
                let Self { $($field),* } = self;
                Self { $($field: if *$field == base.$field { onto.$field.clone() } else { $field.clone() }),* }
            }
        }
    };
}
rebased!(
    color, font_family, font_size, font_weight, font_italic, line_height, text_align, white_space, text_transform,
    text_indent, overflow_wrap, word_break, visibility, cursor, pointer_events, list_style_type, border_collapse,
    border_spacing_h, border_spacing_v, text_wrap, hyphens, color_scheme, letter_spacing, word_spacing, tab_size, quotes,
    accent_color, caret_color, text_shadow, direction, root_font_size, root_line_height, root_font_ahem, ext,
);

/// `text-decoration: <line> || <style> || <color> || <thickness>`; an
/// omitted part resets its longhand.
pub(crate) fn expand_text_decoration(comps: &[&[Token]], out: &mut Vec<Longhand>) -> bool {
    if comps.is_empty() {
        return false;
    }
    let ctx = LengthCtx::default();
    let mut line: Vec<Token> = Vec::new();
    let (mut color, mut style, mut thickness) = (None, None, None);
    for c in comps {
        if ident_in(c, &LINES) {
            if !line.is_empty() {
                line.push(Token::Whitespace);
            }
            line.extend(c.iter().cloned());
        } else if style.is_none() && kw(c, &STYLES).is_some() {
            style = Some(c.to_vec());
        } else if thickness.is_none()
            && (ident_in(c, &["auto", "from-font"]) || parse_length_percentage(c, &ctx).is_some())
        {
            thickness = Some(c.to_vec());
        } else if color.is_none() && (ident_in(c, &["currentcolor"]) || parse_color(c, Color::BLACK).is_some()) {
            color = Some(c.to_vec());
        } else {
            return false;
        }
    }
    if line.is_empty() {
        line = ident_tok("none");
    }
    let or_initial = |v: Option<Vec<Token>>| v.unwrap_or_else(|| ident_tok("initial"));
    out.push((PropId::TextDecorationLine, line));
    out.push((PropId::TextDecorationStyle, or_initial(style)));
    out.push((PropId::TextDecorationColor, or_initial(color)));
    out.push((PropId::TextDecorationThickness, or_initial(thickness)));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tokenizer::tokenize;

    #[test]
    fn text_shadow_lists_are_capped_and_tab_stops_are_bounded() {
        let parse = |css: &str| text_shadows(&tokenize(css), &LengthCtx::default(), |c| parse_color(c, Color::BLACK));
        let list = |n: usize| vec!["1px 2px red"; n].join(", ");
        assert_eq!(parse(&list(MAX_TEXT_SHADOWS)).unwrap().len(), MAX_TEXT_SHADOWS);
        let capped = parse(&format!("3px 4px blue, {}", list(200))).unwrap();
        assert_eq!((capped.len(), capped[0].x, capped[63].x), (MAX_TEXT_SHADOWS, 3.0, 1.0), "the first shadows, the topmost, are kept");
        assert!(parse(&format!("{}, 1px", list(100))).is_none(), "a bad shadow past the cap still makes the list invalid");

        assert_eq!((TabSize::Spaces(2.5).stop(6.0), TabSize::Px(13.0).stop(6.0)), (Some(15.0), Some(13.0)), "a count is not rounded");
        for huge in [TabSize::Spaces(1e30), TabSize::Spaces(f32::MAX), TabSize::Px(f32::INFINITY)] {
            assert_eq!(huge.stop(6.0), Some(MAX_TAB_STOP), "{huge:?} is laid out at the widest stop");
        }
        for none in [TabSize::Spaces(0.0), TabSize::Px(0.0), TabSize::Spaces(f32::NAN), TabSize::Px(-1.0)] {
            assert_eq!(none.stop(6.0), None, "{none:?} gives a tab no width");
        }
        assert_eq!(TabSize::Spaces(8.0).stop(0.0), None, "a font whose space has no width");
    }
}

/// The right-hand marker drives the single-marker paint fallback.
pub(crate) fn text_overflow(v: &[Token]) -> Option<(crate::TextOverflow, Option<String>, Option<String>)> {
    use crate::TextOverflow;
    let marker = |t: &[Token]| match t {
        [Token::String(s)] => Some((crate::tokenizer::serialize(t), Some(s.clone()))),
        [Token::Ident(s)] if s.eq_ignore_ascii_case("clip") => Some(("clip".to_owned(), None)),
        [Token::Ident(s)] if s.eq_ignore_ascii_case("ellipsis") => Some(("ellipsis".to_owned(), None)),
        _ => None,
    };
    let mut parts = crate::values::components(v);
    let (left, string) = marker(parts.next()?)?;
    let second = parts.next();
    let (right, string) = match second {
        Some(t) => marker(t)?,
        None => (left.clone(), string),
    };
    if parts.next().is_some() { return None; }
    let kind = if left == "clip" && right == "clip" { TextOverflow::Clip } else { TextOverflow::Ellipsis };
    Some((kind, string, second.filter(|_| kind != TextOverflow::Clip).map(|_| format!("{left} {right}"))))
}
