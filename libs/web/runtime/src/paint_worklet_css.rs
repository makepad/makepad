#![forbid(unsafe_code)]
//! `paint()` (CSS Painting API 1 §4) in CSS text and in styles.
//!
//! The style engine has no such image. A paint image is generated like a gradient: it has no
//! natural size or ratio and is drawn at the size it is shown at. [`spell`] therefore writes
//! each valid `paint(name, argument, ...)` of a CSS text as a gradient whose colour stops carry
//! the bytes of the function's own text, at an angle no page writes, and the engine parses,
//! cascades and computes it as the image it is. CSSOM reads it back through [`unspell`], and
//! `paint_worklet.rs` gives it a picture in the styles that are laid out.
//!
//! Cost: one scan of each parsed text for `paint(`. Everything else first asks [`in_use`], one
//! relaxed load while no document of the process has named a paint image.
use crate::view_transitions_css::skip;
use makepad_web_css::parser::{CssomRule, RuleContext};
use makepad_web_css::style::{Gradient, GradientShape, GradientStopSpec};
use makepad_web_css::{css_escape, tokenize, BackgroundImage, BoxStyle, Declaration, PropId, Token};
use makepad_web_types::{Color, GradientFill, GradientKind, GradientStop};
use std::borrow::Cow;
use std::fmt::Write;
use std::sync::atomic::{AtomicBool, Ordering};

/// The angle of a gradient that stands for a `paint()`.
const CALL_ANGLE: f32 = 77771.625;
const CALL_CSS: &str = "linear-gradient(77771.625deg";
/// The angle of one that stands for a paint image with its inputs, by its index.
const IMAGE_ANGLE: f32 = 77773.625;

static IN_USE: AtomicBool = AtomicBool::new(false);

/// Whether a CSS text has named a paint image.
pub(crate) fn in_use() -> bool { IN_USE.load(Ordering::Relaxed) }

fn is_name(b: u8) -> bool { b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_') || b >= 0x80 }

/// The end of the name bytes from `i`.
fn name_end(b: &[u8], i: usize) -> usize { i + b[i..].iter().take_while(|&&c| is_name(c)).count() }

/// `css` with each valid `paint()` written as the gradient that stands for it.
pub(crate) fn spell(css: &str) -> Cow<'_, str> {
    let b = css.as_bytes();
    if !b.windows(6).any(|w| w[5] == b'(' && w[..5].eq_ignore_ascii_case(b"paint")) { return Cow::Borrowed(css); }
    let (mut out, mut copied, mut i) = (String::new(), 0, 0);
    while i < b.len() {
        if b[i] == b'\\' {
            i = name_end(b, (i + 2).min(b.len()));
        } else if let Some(next) = skip(b, i) {
            i = next;
        } else if is_name(b[i]) {
            let start = i;
            i = name_end(b, i);
            if b.get(i) != Some(&b'(') { continue; }
            if b[start..i].eq_ignore_ascii_case(b"paint") {
                let (end, call) = call(css, i + 1);
                if let Some(call) = call {
                    out.push_str(&css[copied..start]);
                    out.push_str(&gradient_css(&call));
                    (copied, i) = (end, end);
                    continue;
                }
            } else if b[start..i].eq_ignore_ascii_case(b"url")
                && !matches!(css[i + 1..].trim_start().as_bytes().first(), Some(b'"' | b'\'')) {
                i += b[i..].iter().position(|&c| c == b')').unwrap_or(b.len() - i);
                continue;
            }
            i += 1;
        } else {
            i += 1;
        }
    }
    if copied == 0 { return Cow::Borrowed(css); }
    IN_USE.store(true, Ordering::Relaxed);
    out.push_str(&css[copied..]);
    Cow::Owned(out)
}

/// The function whose arguments start at `start`: where it ends, and its `name[, argument]*`
/// when that is a name and a `<declaration-value>`. The end of the text closes what is open.
fn call(css: &str, start: usize) -> (usize, Option<String>) {
    let b = css.as_bytes();
    let (mut parts, mut part, mut open, mut i, mut valid) = (Vec::new(), start, Vec::new(), start, true);
    while i < b.len() {
        if let Some(next) = skip(b, i) { i = next; continue; }
        match b[i] {
            b'(' => open.push(b')'),
            b'[' => open.push(b']'),
            b'{' => open.push(b'}'),
            b')' if open.is_empty() => break,
            c @ (b')' | b']' | b'}') => if open.last() == Some(&c) { open.pop(); } else { valid = false; },
            b',' if open.is_empty() => { parts.push(css[part..i].trim().to_owned()); part = i + 1; }
            b';' | b'!' if open.is_empty() => valid = false,
            _ => {}
        }
        i += 1;
    }
    let mut last = css[part..i].trim().to_owned();
    last.extend(open.iter().rev().map(|&c| char::from(c)));
    parts.push(last);
    let end = (i + 1).min(b.len());
    let Some(name) = valid.then(|| name(&parts[0])).flatten() else { return (end, None) };
    let arguments = parts[1..].iter().filter(|p| !p.is_empty());
    (end, Some(arguments.fold(name, |text, a| text + ", " + a)))
}

/// A paint name as it is written back, or a reference that may compute to one.
fn name(text: &str) -> Option<String> {
    let tokens = tokenize(text);
    let mut tokens = tokens.iter().filter(|t| !matches!(t, Token::Whitespace));
    match (tokens.next()?, tokens.next()) {
        (Token::Ident(name), None) => {
            let keyword = ["initial", "inherit", "unset", "revert", "revert-layer", "default"].iter().any(|k| name.eq_ignore_ascii_case(k));
            (!keyword).then(|| css_escape(name))
        }
        (Token::Function(f), _) if f.eq_ignore_ascii_case("var") => Some(text.to_owned()),
        _ => None,
    }
}

/// A call's text once its references are replaced, when it is valid.
pub(crate) fn normalized(text: &str) -> Option<String> { call(text, 0).1 }

/// The name and the arguments a call's text holds.
pub(crate) fn name_and_arguments(text: &str) -> Option<(String, Vec<String>)> {
    let b = text.as_bytes();
    let (mut parts, mut part, mut depth, mut i) = (Vec::new(), 0, 0usize, 0);
    while i < b.len() {
        if let Some(next) = skip(b, i) { i = next; continue; }
        match b[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => { parts.push(text[part..i].trim().to_owned()); part = i + 1; }
            _ => {}
        }
        i += 1;
    }
    parts.push(text[part..].trim().to_owned());
    let [Token::Ident(name)] = &tokenize(&parts.remove(0))[..] else { return None };
    Some((name.to_string(), parts))
}

/// Three bytes of the call's text to a colour stop.
fn gradient_css(call: &str) -> String {
    let mut css = String::from(CALL_CSS);
    for bytes in call.as_bytes().chunks(3) {
        let byte = |i: usize| bytes.get(i).copied().unwrap_or(0);
        let _ = write!(css, ", rgb({}, {}, {})", byte(0), byte(1), byte(2));
    }
    css.push(')');
    css
}

fn text_of(bytes: Vec<u8>) -> Option<String> {
    let mut text = String::from_utf8(bytes).ok()?;
    text.truncate(text.trim_end_matches('\0').len());
    Some(text)
}

/// The call at the start of `css`, after [`CALL_CSS`], and how long it is.
fn read(css: &str) -> Option<(String, usize)> {
    let end = css.find("))")? + 1;
    let bytes = css[..end].split(|c: char| !c.is_ascii_digit()).filter(|n| !n.is_empty()).map(|n| n.parse().ok()).collect::<Option<Vec<u8>>>()?;
    Some((text_of(bytes)?, end + 1))
}

/// `css`, serialized by the style engine, with its paint images as `paint()` again. `value`
/// gives each call the text it is written with.
fn unspell_with(css: String, value: impl Fn(String) -> String) -> String {
    if !in_use() || !css.contains(CALL_CSS) { return css; }
    let (mut out, mut rest) = (String::new(), &css[..]);
    while let Some(at) = rest.find(CALL_CSS) {
        let after = &rest[at + CALL_CSS.len()..];
        let Some((call, len)) = read(after) else { break };
        let _ = write!(out, "{}paint({})", &rest[..at], value(call));
        rest = &after[len..];
    }
    out + rest
}

pub(crate) fn unspell(css: String) -> String { unspell_with(css, |call| call) }

/// [`unspell`] for a text that is only read.
pub(crate) fn unspelled(css: &str) -> Cow<'_, str> {
    if in_use() { Cow::Owned(unspell(css.to_owned())) } else { Cow::Borrowed(css) }
}

/// [`unspell`] for a computed value of `style`, whose `var()` references are replaced.
pub(crate) fn unspell_computed(css: String, style: &makepad_web_css::ComputedStyle) -> String {
    unspell_with(css, |call| crate::paint_worklet::substituted(style, &call).unwrap_or(call))
}

/// `makepad_web_css::parser::cssom_rules` of a text that may name paint images. The rules hold
/// the text as it is written.
pub(crate) fn cssom_rules(css: &str, context: RuleContext, constructed: bool) -> Vec<CssomRule> {
    fn unspell_all(rules: &mut [CssomRule]) {
        for rule in rules {
            for text in [&mut rule.text, &mut rule.prelude].into_iter().chain(&mut rule.body) {
                *text = unspell(std::mem::take(text));
            }
            unspell_all(&mut rule.children);
        }
    }
    let spelled = spell(css);
    let mut rules = makepad_web_css::parser::cssom_rules(&spelled, context, constructed);
    if let Cow::Owned(_) = spelled { unspell_all(&mut rules); }
    rules
}

/// `makepad_web_css::parse_inline_style` of a text that may name paint images.
pub(crate) fn parse_inline_style(css: &str) -> Vec<Declaration> { makepad_web_css::parse_inline_style(&spell(css)) }

fn stops_at(image: &BackgroundImage, angle: f32) -> Option<&[GradientStopSpec]> {
    match image {
        BackgroundImage::Gradient(Gradient { shape: GradientShape::Linear { angle_deg }, stops, .. }) if *angle_deg == angle => Some(stops),
        _ => None,
    }
}

/// The text of the `paint()` that `image` stands for.
pub(crate) fn call_of(image: &BackgroundImage) -> Option<String> {
    let stops = stops_at(image, CALL_ANGLE)?;
    text_of(stops.iter().flat_map(|s| [s.color.r, s.color.g, s.color.b]).collect())
}

/// The text of the `paint()` that is `bs`'s border image.
pub(crate) fn border_call(bs: &BoxStyle) -> Option<String> {
    let css = bs.ext.as_deref()?.extra(PropId::BorderImageSource)?;
    Some(read(css.strip_prefix(CALL_CSS)?)?.0)
}

/// Whether a box with `bs` shows a paint image.
pub(crate) fn shown_by(bs: &BoxStyle) -> bool {
    in_use() && (bs.paint.background_images.iter().chain(bs.fx.mask.iter().flat_map(|m| &m.images)).any(|i| stops_at(i, CALL_ANGLE).is_some())
        || bs.ext.as_deref().and_then(|e| e.extra(PropId::BorderImageSource)).is_some_and(|css| css.starts_with(CALL_CSS)))
}

fn one_stop(angle_deg: f32, color: Color) -> BackgroundImage {
    BackgroundImage::Gradient(Gradient { shape: GradientShape::Linear { angle_deg }, repeating: false,
        stops: vec![GradientStopSpec { color, pos: None, hint: None }] })
}

/// The gradient a used style holds for paint image `index`, or for an invalid one, which draws
/// nothing (§5.3).
pub(crate) fn image(index: Option<u32>) -> BackgroundImage {
    let Some(index) = index else { return one_stop(0.0, Color::TRANSPARENT) };
    let [_, r, g, b] = index.to_be_bytes();
    // Not opaque: what is behind it is painted too.
    one_stop(IMAGE_ANGLE, Color::rgba(r, g, b, 128))
}

/// [`image`] as CSS, for the properties a style keeps as text.
pub(crate) fn image_css(index: Option<u32>) -> String {
    let Some(index) = index else { return "linear-gradient(0deg, rgba(0, 0, 0, 0))".into() };
    let [_, r, g, b] = index.to_be_bytes();
    format!("linear-gradient({IMAGE_ANGLE}deg, rgba({r}, {g}, {b}, 0.5))")
}

/// What a display item holds for an image that draws nothing.
pub(crate) fn nothing() -> GradientFill {
    GradientFill { kind: GradientKind::Linear { angle_deg: 0.0 }, stops: vec![GradientStop { offset: 0.0, color: Color::TRANSPARENT }], repeating: false }
}

/// The paint image a display item's gradient stands for.
pub(crate) fn image_index(fill: &GradientFill) -> Option<u32> {
    match (&fill.kind, fill.stops.first()) {
        (GradientKind::Linear { angle_deg }, Some(stop)) if *angle_deg == IMAGE_ANGLE => {
            Some(u32::from_be_bytes([0, stop.color.r, stop.color.g, stop.color.b]))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(css: &str) -> String { unspell(spell(css).into_owned()) }

    #[test]
    fn a_paint_function_is_spelled_as_a_gradient_and_back() {
        for (css, back) in [
            ("background: paint(a)", "background: paint(a)"),
            ("background-image: PAINT( a )", "background-image: paint(a)"),
            ("x: url(a.png), paint(box-1, {a, b}, [c], (d) e) red", "x: url(a.png), paint(box-1, {a, b}, [c], (d) e) red"),
            ("a: paint(b, \"(,\", x /* ) */)", "a: paint(b, \"(,\", x /* ) */)"),
            ("a: paint( b", "a: paint(b)"),
            ("a: paint(b, {", "a: paint(b, {})"),
            ("a: paint(b, var(--x, 1)); c: d", "a: paint(b, var(--x, 1)); c: d"),
        ] {
            assert!(spell(css).contains(CALL_CSS), "{css}");
            assert_eq!(round_trip(css), back);
        }
        for css in ["a: paint()", "a: paint(1)", "a: paint(inherit)", "a: paint(b c)", "a: paint(b, ])", "a: paint(b; c)", "a: paint(b, c!)",
            "--paint(a)", "repaint(a)", "'paint(a)'", "/* paint(a) */", "url(paint(a)", "\\ paint(a)", "a: b"] {
            assert!(matches!(spell(css), Cow::Borrowed(_)), "{css}");
        }
        assert_eq!(name_and_arguments("a, (b, c), \"d, e\""), Some(("a".into(), vec!["(b, c)".into(), "\"d, e\"".into()])));
    }

    #[test]
    fn the_style_engine_takes_it_as_an_image() {
        let block = parse_inline_style("background-image: paint(dots, red), none; border-image-source: paint(edge); width: paint(no)");
        let (style, _) = makepad_web_css::StyleEngine::new().compute_keyframe_style(&Default::default(), None, &block, Default::default());
        let bs = &style.box_style;
        assert!(shown_by(bs));
        assert_eq!(call_of(&bs.paint.background_images[0]).as_deref(), Some("dots, red"));
        assert_eq!(border_call(bs).as_deref(), Some("edge"));
        let computed = |prop| unspell(makepad_web_css::serialize_computed_property(&style, None, None, Default::default(), prop));
        assert_eq!(computed("background-image"), "paint(dots, red), none");
        assert_eq!(computed("border-image-source"), "paint(edge)");
        for index in [None, Some(0), Some(0x01_0203)] {
            let tokens = parse_inline_style(&format!("background-image: {}", image_css(index)));
            let (style, _) = makepad_web_css::StyleEngine::new().compute_keyframe_style(&Default::default(), None, &tokens, Default::default());
            let BackgroundImage::Gradient(g) = &style.box_style.paint.background_images[0] else { panic!("a gradient") };
            assert_eq!(image_index(&g.resolve(Default::default())), index);
            let BackgroundImage::Gradient(g) = &image(index) else { panic!("a gradient") };
            assert_eq!(image_index(&g.resolve(Default::default())), index);
        }
    }
}
