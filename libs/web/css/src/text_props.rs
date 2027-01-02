//! Text decoration and wrapping properties: `text-decoration-style`,
//! `-thickness`, `text-underline-offset` (CSS Text Decoration 4), the
//! `text-decoration` shorthand, `text-wrap` (CSS Text 4 §6) and `hyphens`
//! (CSS Text 3 §6.1), `letter-spacing`, `word-spacing` (CSS Text 3 §8) and `tab-size`
//! (CSS Text 3 §4.2), `text-shadow` (CSS Text Decoration 3 §4) and the legacy line clamp:
//! `-webkit-line-clamp` with `-webkit-box-orient` (CSS Overflow 4 §5.3).
#![forbid(unsafe_code)]

use crate::shorthand::{ident_in, ident_tok, kw, parse_lp, set_inh, single, Builder, Longhand};
use crate::style::{BoxStyle, Display, InheritedStyle, PropId};
use crate::tokenizer::Token;
use crate::values::{
    parse_color, parse_length, parse_length_percentage, parse_number, comma_items, components,
    split_components, LengthCtx, LengthPercentage,
};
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
    comma_items(v).map(|layer| {
        let (mut lengths, mut ink, mut closed) = (Vec::new(), None, false);
        for c in components(layer) {
            if let Some(l) = parse_length(c, ctx).filter(|l| l.is_finite()) {
                // The lengths stand together: a colour between them is an error.
                if closed { return None; }
                // Only a literal negative blur is invalid. A calculation
                // outside its range is clamped at computed-value time.
                let blur_calc = lengths.len() == 2 && matches!(c.first(), Some(Token::Function(_)));
                lengths.push(if blur_calc { l.max(0.0) } else { l });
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

/// `line-clamp` as the layout reads it (CSS Overflow 4 §5.2); the grammar
/// lives in [`crate::overflow_props`]. `None` is invalid, `Some(None)` is `none`.
fn parse_line_clamp(v: &[Token]) -> Option<Option<(LineClamp, bool, bool)>> {
    use crate::overflow_props::ClampEllipsis as E;
    Some(crate::overflow_props::parse_line_clamp_spec(v)?.map(|s| {
        let ellipsis = match s.ellipsis {
            E::Ellipsis => Some(Arc::from("\u{2026}")),
            E::NoEllipsis => None,
            E::Text(t) => Some(Arc::from(t.as_str())),
        };
        let auto = s.auto || (s.lines.is_none() && !s.legacy);
        (LineClamp { lines: s.lines, ellipsis }, s.legacy, auto)
    }))
}

impl BoxStyle {
    /// How the block's lines are clamped: `line-clamp`, or else the legacy trio
    /// `display: -webkit-box`, `-webkit-box-orient: vertical` and `-webkit-line-clamp: N`.
    /// Such a box is a flow root.
    pub fn clamp_lines(&self) -> Option<LineClamp> {
        if self.misc.legacy_box {
            let lines = self.misc.line_clamp.filter(|_| self.misc.box_orient_vertical)?;
            return Some(LineClamp { lines: Some(lines), ellipsis: Some(Arc::from("\u{2026}")) });
        }
        self.standard_clamp().cloned()
    }

    /// Whether the clamp of [`Self::standard_clamp`] also has `auto` (`line-clamp: 3 auto`):
    /// the block then ends at whichever comes first, that line or the last one that fits.
    pub fn line_clamp_auto(&self) -> bool {
        self.standard_clamp().is_some_and(|c| c.lines.is_none() || self.misc.std_line_clamp_auto)
    }

    /// `line-clamp` where it applies: on a block container, not on an inline box or a flex,
    /// grid or table box.
    pub fn standard_clamp(&self) -> Option<&LineClamp> {
        let block = matches!(self.display, Display::Block | Display::FlowRoot | Display::InlineBlock | Display::ListItem);
        self.misc.std_line_clamp.as_ref().filter(|_| block && !self.misc.legacy_box)
    }
}

const STYLES: [(&str, DecorationStyle); 5] = [
    ("solid", DecorationStyle::Solid),
    ("double", DecorationStyle::Double),
    ("dotted", DecorationStyle::Dotted),
    ("dashed", DecorationStyle::Dashed),
    ("wavy", DecorationStyle::Wavy),
];

const LINES: [&str; 7] = ["underline", "overline", "line-through", "none", "blink", "spelling-error", "grammar-error"];

/// `none | [underline || overline || line-through || blink] | spelling-error | grammar-error`.
pub(crate) fn decoration_line(v: &[Token]) -> Option<crate::TextDecorationLine> {
    let mut line = crate::TextDecorationLine::default();
    let comps = split_components(v);
    for c in &comps {
        let word = crate::values::comp_ident(c)?.to_ascii_lowercase();
        let flag = match word.as_str() {
            "none" | "spelling-error" | "grammar-error" if comps.len() == 1 => {
                line.error = match word.as_str() {
                    "spelling-error" => Some(crate::DecorationError::Spelling),
                    "grammar-error" => Some(crate::DecorationError::Grammar),
                    _ => None,
                };
                continue;
            }
            "underline" => &mut line.underline,
            "overline" => &mut line.overline,
            "line-through" => &mut line.line_through,
            "blink" => &mut line.blink,
            _ => return None,
        };
        if std::mem::replace(flag, true) {
            return None;
        }
    }
    (!comps.is_empty()).then_some(line)
}

/// Specified `text-decoration-line` in canonical order.
pub(crate) fn ser_decoration_line(v: &[Token]) -> Option<String> {
    decoration_line(v).map(crate::TextDecorationLine::css)
}

/// Specified `text-decoration`: line, thickness, style and color, leaving out initial values.
pub(crate) fn ser_text_decoration(v: &[Token]) -> Option<String> {
    let mut out = Vec::new();
    expand_text_decoration(&split_components(v), &mut out).then_some(())?;
    let ser = |id: PropId, initial: &str| -> Option<Option<String>> {
        let toks = &out.iter().find(|(p, _)| *p == id)?.1;
        let s = match id {
            PropId::TextDecorationLine => ser_decoration_line(toks)?,
            _ => crate::cssom_specified::serialize_specified_property(id.name(), toks).unwrap_or_else(|| crate::tokenizer::serialize(toks)),
        };
        Some((s != initial && s != "initial").then_some(s))
    };
    let parts: Vec<String> = [(PropId::TextDecorationLine, "none"), (PropId::TextDecorationThickness, "auto"),
        (PropId::TextDecorationStyle, "solid"), (PropId::TextDecorationColor, "currentcolor")]
        .into_iter().map(|(id, initial)| ser(id, initial)).collect::<Option<Vec<_>>>()?.into_iter().flatten().collect();
    Some(if parts.is_empty() { "none".into() } else { parts.join(" ") })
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
                let lines = self.bx.misc.std_line_clamp.as_ref().and_then(|c| c.lines).or(self.bx.misc.line_clamp);
                self.bx.misc_mut().std_line_clamp = Some(LineClamp { lines, ellipsis: marker });
            }
            Some("-webkit-legacy") => {}
            _ if self.bx.misc.std_line_clamp.is_some() => self.bx.misc_mut().std_line_clamp = None,
            _ => {}
        }
    }
}

impl Builder<'_> {
    pub(crate) fn apply_text_props(&mut self, id: PropId, v: &[Token]) -> bool {
        let ctx = self.ctx;
        match id {
            PropId::TextDecorationStyle => {
                let Some(s) = kw(v, &STYLES) else { return false };
                self.bx.paint_mut().text_decoration_style = s;
            }
            PropId::TextDecorationThickness => {
                let from_font = ident_in(v, &["from-font"]);
                if from_font || ident_in(v, &["auto"]) {
                    self.bx.paint_mut().text_decoration_thickness = None;
                } else {
                    let Some(t) = parse_lp(v, &ctx) else { return false };
                    self.bx.paint_mut().text_decoration_thickness = Some(t);
                }
                // Keep the keyword even when the font supplies no metric.
                self.bx.set_extra(id, from_font.then(|| "from-font".into()));
            }
            PropId::TextUnderlineOffset => {
                let offset = if ident_in(v, &["auto"]) {
                    None
                } else {
                    let Some(lp) = single(v).and_then(|c| parse_length_percentage(c, &ctx)) else { return false };
                    Some(lp)
                };
                crate::InheritedStyle::set_underline_offset(&mut self.inherited, offset);
            }
            PropId::Hyphens => {
                let table = [("none", Hyphens::None), ("manual", Hyphens::Manual), ("auto", Hyphens::Auto)];
                let Some(h) = kw(v, &table) else { return false };
                set_inh!(self, hyphens, h);
            }
            PropId::LetterSpacing | PropId::WordSpacing => {
                let lp = if ident_in(v, &["normal"]) {
                    LengthPercentage::ZERO
                } else {
                    let Some(lp) = single(v).and_then(|c| parse_length_percentage(c, &ctx)) else { return false };
                    lp
                };
                let (px, relative) = match lp {
                    LengthPercentage::Px(v) => (if v.is_nan() { 0.0 } else { v }, None),
                    other => (other.resolve(ctx.font_size), Some(other)),
                };
                if id == PropId::LetterSpacing {
                    set_inh!(self, letter_spacing, px);
                    set_inh!(self, ext.letter_spacing_lp, relative);
                } else {
                    set_inh!(self, word_spacing, px);
                    set_inh!(self, ext.word_spacing_lp, relative);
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
                (self.bx.misc_mut().line_clamp, self.bx.misc_mut().std_line_clamp) = (lines, None);
            }
            PropId::LineClamp => {
                let Some(parsed) = parse_line_clamp(v) else { return false };
                let legacy = parsed.as_ref().is_some_and(|(_, l, _)| *l);
                let auto = parsed.as_ref().is_some_and(|(_, _, a)| *a);
                let clamp = parsed.map(|(c, _, _)| c);
                self.bx.misc_mut().std_line_clamp_auto = auto;
                let marker = clamp.as_ref().and_then(|c| c.ellipsis.as_deref()).map(|s| {
                    if s == "…" { return "ellipsis".to_owned() }
                    let mut css = String::with_capacity(s.len() + 2);
                    crate::tokenizer::push_string(&mut css, s);
                    css
                });
                if clamp.is_some() || self.bx.ext.is_some() {
                    let ext = self.bx.ext.get_or_insert_with(Default::default);
                    let cont = if legacy { "-webkit-legacy" } else { "collapse" };
                    ext.set_extra(PropId::Continue, clamp.as_ref().map(|_| cont.to_owned()));
                    ext.set_extra(PropId::BlockEllipsis, marker);
                }
                (self.bx.misc_mut().std_line_clamp, self.bx.misc_mut().line_clamp) = (clamp, None);
            }
            PropId::WebkitBoxOrient => {
                let table = [("horizontal", false), ("inline-axis", false), ("vertical", true), ("block-axis", true)];
                let Some(vertical) = kw(v, &table) else { return false };
                self.bx.misc_mut().box_orient_vertical = vertical;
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
            PropId::WebkitLineClamp => self.bx.misc_mut().line_clamp = sb.misc.line_clamp,
            PropId::LineClamp => {
                self.bx.misc_mut().std_line_clamp = sb.misc.std_line_clamp.clone();
                self.bx.misc_mut().std_line_clamp_auto = sb.misc.std_line_clamp_auto;
                for id in [PropId::Continue, PropId::BlockEllipsis] {
                    let value = sb.ext.as_deref().and_then(|e| e.extra(id)).map(str::to_owned);
                    self.bx.set_extra(id, value);
                }
            }
            PropId::WebkitBoxOrient => self.bx.misc_mut().box_orient_vertical = sb.misc.box_orient_vertical,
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
    let mut line_done = false;
    for c in comps {
        let is_line = ident_in(c, &LINES);
        // The line keywords form one `text-decoration-line` value: no other part between them.
        line_done |= !line.is_empty() && !is_line;
        if is_line && line_done {
            return false;
        }
        if is_line {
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
    fn fade_and_preserve_spaces_keep_their_computed_keywords() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let style = |css: &str| engine.compute_style(El("p"), None, &crate::parse_inline_style(css), Default::default());
        let s = style("white-space:preserve-spaces; text-overflow:fade");
        assert_eq!(read(&s, "white-space-collapse"), "preserve-spaces");
        assert_eq!(read(&s, "white-space"), "preserve-spaces");
        assert_eq!(read(&s, "text-overflow"), "fade");
        let css = "font-size:10px; text-overflow:clip fade(2em)";
        assert_eq!(crate::get_inline_property(css, "text-overflow"), "clip fade(2em)");
        assert_eq!(read(&style(css), "text-overflow"), "clip fade(20px)");
        assert!(crate::validate_declaration("text-overflow", "fade(-1px)").is_none());
    }

    #[test]
    fn text_decoration_serializes_in_canonical_order_without_initial_parts() {
        let line = |css: &str| ser_decoration_line(&tokenize(css));
        assert_eq!(line("blink overline underline").as_deref(), Some("underline overline blink"));
        assert_eq!(line("grammar-error").as_deref(), Some("grammar-error"));
        for bad in ["none underline", "blink line-through blink", "spelling-error overline", "spelling-error grammar-error"] {
            assert_eq!(line(bad), None, "{bad}");
        }
        let short = |css: &str| ser_text_decoration(&tokenize(css));
        for (css, want) in [("solid", "none"), ("currentcolor", "none"), ("underline auto", "underline"),
            ("double overline underline", "underline overline double"), ("overline green from-font", "overline from-font green"),
            ("rgba(10, 20, 30, 0.4) dotted", "dotted rgba(10, 20, 30, 0.4)")] {
            assert_eq!(short(css).as_deref(), Some(want), "{css}");
        }
        assert_eq!(short("overline blue underline"), None, "line keywords stay together");
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let s = engine.compute_style(El("p"), None, &crate::parse_inline_style("text-decoration: red blink underline"), Default::default());
        assert_eq!(read(&s, "text-decoration"), "underline blink rgb(255, 0, 0)");
        assert_eq!(read(&s, "text-decoration-line"), "underline blink");
        let s2 = engine.compute_style(El("p"), None, &crate::parse_inline_style("text-decoration: underline from-font"), Default::default());
        assert_eq!(read(&s2, "text-decoration"), "underline from-font");
        let child = engine.compute_style(El("span"), Some(&s2), &crate::parse_inline_style("text-decoration-thickness: inherit"), Default::default());
        assert_eq!(read(&child, "text-decoration-thickness"), "from-font");
        let thick = engine.compute_style(El("p"), None, &crate::parse_inline_style("text-decoration-thickness: 123px"), Default::default());
        let mut sample = thick.clone();
        for (progress, expected) in [(0.25, "from-font"), (0.75, "123px")] {
            crate::interpolate_property(PropId::TextDecorationThickness, &s2, &thick, progress, &mut sample);
            assert_eq!(read(&sample, "text-decoration-thickness"), expected);
        }
        assert!(s.box_style.paint.text_decoration_line.underline && !s.box_style.paint.text_decoration_line.is_none());
    }

    #[test]
    fn cursor_resources_follow_scheme_and_block_carets_reset_text_ink() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let style = |css: &str, parent| engine.compute_style(El("div"), parent, &crate::parse_inline_style(css), Default::default());
        let css = r#"cursor: light-dark(image-set("a" 2x), url(b)) 3 4, grab; color-scheme: dark; caret-color: red blue"#;
        let s = style(css, None);
        assert_eq!(crate::get_inline_property(css, "cursor"), r#"light-dark(image-set(url("a") 2x), url("b")) 3 4, grab"#);
        assert_eq!(read(&s, "cursor"), r#"url("b") 3 4, grab"#);
        let nested = style("cursor: light-dark(light-dark(url(a), url(b)), url(c)), pointer", None);
        assert_eq!(read(&nested, "cursor"), r#"url("a"), pointer"#);
        assert!(crate::validate_declaration("cursor", "light-dark(url(a), bogus), auto").is_none());
        assert_eq!(read(&s, "caret-color"), "rgb(255, 0, 0) rgb(0, 0, 255)");
        assert_eq!(read(&style("caret-color: lime auto", Some(&s)), "caret-color"), "rgb(0, 255, 0)");
        assert!(crate::validate_declaration("cursor", "image-set(linear-gradient(red, blue) 1x), auto").is_none());
        assert!(crate::validate_declaration("caret-color", "red blue black").is_none());
        assert!(crate::validate_declaration("caret-color", "auto red").is_none());
        assert!(crate::validate_declaration("caret-color", "auto auto").is_none());
    }

    #[test]
    fn cursor_keywords_compute_to_themselves() {
        use crate::ua::tests::{read, El};
        let engine = crate::StyleEngine::new();
        let root = engine.compute_style(El("div"), None, &crate::parse_inline_style("cursor: grab"), Default::default());
        assert_eq!(root.inherited.cursor, crate::Cursor::Move);
        assert_eq!(read(&root, "cursor"), "grab");
        let child = engine.compute_style(El("span"), Some(&root), &[], Default::default());
        assert_eq!(read(&child, "cursor"), "grab");
        let reset = engine.compute_style(El("span"), Some(&root), &crate::parse_inline_style("cursor: pointer"), Default::default());
        assert_eq!(read(&reset, "cursor"), "pointer");
        let mut flipped = engine.compute_style(El("div"), None, &crate::parse_inline_style("cursor: none"), Default::default());
        assert_eq!(read(&flipped, "cursor"), "none");
        Arc::make_mut(&mut flipped.inherited).cursor = crate::Cursor::Auto;
        assert_eq!(read(&flipped, "cursor"), "auto", "a discrete flip of the enum wins over the stored name");
    }

    #[test]
    fn text_shadow_lists_are_capped_and_tab_stops_are_bounded() {
        let parse = |css: &str| text_shadows(&tokenize(css), &LengthCtx::default(), |c| parse_color(c, Color::BLACK));
        assert!(parse("1px 2px -3px").is_none());
        assert_eq!(parse("1px 2px calc(2px - 3px)").unwrap()[0].blur, 0.0);
        assert_eq!(crate::get_inline_property("text-shadow: 1px 2px red", "text-shadow"), "red 1px 2px");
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
pub(crate) fn text_overflow(v: &[Token], ctx: Option<&LengthCtx>) -> Option<(crate::TextOverflow, Option<String>, Option<String>)> {
    use crate::TextOverflow;
    let marker = |t: &[Token]| match t {
        [Token::String(s)] => Some((crate::tokenizer::serialize(t), Some(s.to_string()))),
        [Token::Ident(s)] if s.eq_ignore_ascii_case("clip") => Some(("clip".to_owned(), None)),
        [Token::Ident(s)] if s.eq_ignore_ascii_case("ellipsis") => Some(("ellipsis".to_owned(), None)),
        [Token::Ident(s)] if s.eq_ignore_ascii_case("fade") => Some(("fade".to_owned(), None)),
        [Token::Function(name), ..] if name.eq_ignore_ascii_case("fade") => {
            let (_, args) = crate::values::comp_function(t)?;
            let size = crate::shapes_props::non_negative_lp(&split_components(args), ctx.unwrap_or(&LengthCtx::default()))?;
            Some((format!("fade({})", if ctx.is_some() { size.comp } else { size.spec }), None))
        }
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
    // A fade clips the line without inserting a marker.
    let kind = if right == "ellipsis" || string.is_some() { TextOverflow::Ellipsis } else { TextOverflow::Clip };
    let css = if second.is_some() && (left != "clip" || right != "clip") {
        Some(format!("{left} {right}"))
    } else if left.starts_with("fade") { Some(left) } else { None };
    Some((kind, string, css))
}
