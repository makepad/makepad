//! Value parsing: colours, lengths, `calc()`/`min()`/`max()`/`clamp()` and
//! `var()` substitution.

use crate::tokenizer::{block_end, Token};
use std::sync::Arc;

pub use crate::calc::{CalcNode, MathFn, RoundStrategy};
pub(crate) use crate::calc::{parse_angle, parse_length, parse_length_percentage, parse_number};
pub use crate::color::{parse_color, parse_color_ctx, parse_color_str, ColorCtx, NAMED_COLORS};

/// What relative units resolve against.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LengthCtx {
    pub font_size: f32,
    pub root_font_size: f32,
    pub viewport_width: f32,
    pub viewport_height: f32,
    /// The element's used line height, for `lh`; `None` until it is computed (1.2em).
    pub line_height: Option<f32>,
}

impl Default for LengthCtx {
    fn default() -> Self {
        Self { font_size: 16.0, root_font_size: 16.0, viewport_width: 0.0, viewport_height: 0.0, line_height: None }
    }
}

/// A computed `<length-percentage>`.
#[derive(Clone, Debug, PartialEq)]
pub enum LengthPercentage {
    Px(f32),
    /// `0.0..=100.0` of the percentage base.
    Percent(f32),
    /// A `calc()` that mixes lengths and percentages.
    Calc(Arc<CalcNode>),
}

impl Default for LengthPercentage {
    fn default() -> Self {
        LengthPercentage::Px(0.0)
    }
}

impl LengthPercentage {
    pub const ZERO: Self = LengthPercentage::Px(0.0);

    /// The used length, with percentages taken of `base`.
    pub fn resolve(&self, base: f32) -> f32 {
        match self {
            LengthPercentage::Px(v) => *v,
            LengthPercentage::Percent(p) => base * p / 100.0,
            LengthPercentage::Calc(n) => n.resolve(base),
        }
    }

    pub fn has_percent(&self) -> bool {
        match self {
            LengthPercentage::Px(_) => false,
            LengthPercentage::Percent(_) => true,
            LengthPercentage::Calc(n) => n.has_percent(),
        }
    }

    /// The used length, or `None` when it needs a base that is not definite.
    pub fn resolve_opt(&self, base: Option<f32>) -> Option<f32> {
        match base {
            Some(b) => Some(self.resolve(b)),
            None if self.has_percent() => None,
            None => Some(self.resolve(0.0)),
        }
    }
}

/// A computed `<length-percentage> | auto` (also `none` for `max-*`), or an
/// intrinsic sizing keyword (CSS Sizing 3 §3.2).
#[derive(Clone, Debug, Default, PartialEq)]
pub enum LengthOrAuto {
    #[default]
    Auto,
    Length(LengthPercentage),
    MinContent,
    MaxContent,
    /// `fit-content` (`None`) or `fit-content(<length-percentage>)`.
    FitContent(Option<LengthPercentage>),
    /// `flex-basis: content`.
    Content,
}

impl LengthOrAuto {
    pub fn px(v: f32) -> Self {
        LengthOrAuto::Length(LengthPercentage::Px(v))
    }

    pub fn is_auto(&self) -> bool {
        matches!(self, LengthOrAuto::Auto)
    }

    pub fn is_intrinsic(&self) -> bool {
        matches!(self, Self::MinContent | Self::MaxContent | Self::FitContent(_) | Self::Content)
    }

    pub fn has_percent(&self) -> bool {
        matches!(self, LengthOrAuto::Length(l) if l.has_percent())
    }

    /// `None` for `auto` and the intrinsic keywords.
    pub fn resolve(&self, base: f32) -> Option<f32> {
        match self {
            LengthOrAuto::Length(l) => Some(l.resolve(base)),
            _ => None,
        }
    }

    /// `None` for `auto`, the keywords and a percentage of an indefinite base.
    pub fn resolve_opt(&self, base: Option<f32>) -> Option<f32> {
        match self {
            LengthOrAuto::Length(l) => l.resolve_opt(base),
            _ => None,
        }
    }
}

pub(crate) fn unit_to_px(v: f32, unit: &str, ctx: &LengthCtx) -> Option<f32> {
    let u = unit.to_ascii_lowercase();
    Some(match u.as_str() {
        "px" => v,
        "em" => v * ctx.font_size,
        "rem" => v * ctx.root_font_size,
        "vw" | "svw" | "lvw" | "dvw" | "vi" => v * ctx.viewport_width / 100.0,
        "vh" | "svh" | "lvh" | "dvh" | "vb" => v * ctx.viewport_height / 100.0,
        "vmin" => v * ctx.viewport_width.min(ctx.viewport_height) / 100.0,
        "vmax" => v * ctx.viewport_width.max(ctx.viewport_height) / 100.0,
        "pt" => v * 96.0 / 72.0,
        "pc" => v * 16.0,
        "in" => v * 96.0,
        "cm" => v * 96.0 / 2.54,
        "mm" => v * 96.0 / 25.4,
        "q" => v * 96.0 / 101.6,
        // Without font data here, `ch` and `ex` are half an em.
        "ex" => v * ctx.font_size * 0.5,
        "ch" => v * ctx.font_size * 0.6,
        "lh" => v * ctx.line_height.unwrap_or(ctx.font_size * 1.2),
        "rlh" => v * ctx.root_font_size * 1.2,
        _ => return None,
    })
}

/// Splits a value into its top-level components: each is one token, or a
/// whole function or bracketed block. Whitespace separates and is dropped.
pub(crate) fn split_components(v: &[Token]) -> Vec<&[Token]> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < v.len() {
        if v[i] == Token::Whitespace {
            i += 1;
        } else if v[i].is_open() {
            let end = (block_end(v, i) + 1).min(v.len());
            out.push(&v[i..end]);
            i = end;
        } else {
            out.push(&v[i..i + 1]);
            i += 1;
        }
    }
    out
}

/// Splits a value at its top-level commas.
pub(crate) fn split_commas(v: &[Token]) -> Vec<&[Token]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < v.len() {
        if v[i] == Token::Comma {
            out.push(&v[start..i]);
            start = i + 1;
            i += 1;
        } else if v[i].is_open() {
            i = (block_end(v, i) + 1).min(v.len());
        } else {
            i += 1;
        }
    }
    out.push(&v[start..]);
    out
}

pub(crate) fn comp_ident<'a>(c: &'a [Token]) -> Option<&'a str> {
    match c {
        [Token::Ident(s)] => Some(s),
        _ => None,
    }
}

/// The name and arguments of a component that is one function call.
pub(crate) fn comp_function<'a>(c: &'a [Token]) -> Option<(&'a str, &'a [Token])> {
    match c {
        [Token::Function(name), args @ .., Token::RightParen] => Some((name, args)),
        [Token::Function(name), args @ ..] => Some((name, args)),
        _ => None,
    }
}

/// True when the value holds a substitution function: `var()` or `env()`.
pub(crate) fn contains_var(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| matches!(t, Token::Function(n) if n.eq_ignore_ascii_case("var") || n.eq_ignore_ascii_case("env")))
}

/// The arguments of a `var()` or `env()`: its name, whether integers follow it (the indices of
/// a multi-dimensional environment variable) and its fallback.
pub(crate) fn reference(args: &[Token]) -> Option<(&str, bool, Option<&[Token]>)> {
    let mut j = 0;
    let skip = |j: &mut usize| while args.get(*j) == Some(&Token::Whitespace) { *j += 1 };
    skip(&mut j);
    let Some(Token::Ident(name)) = args.get(j) else { return None };
    j += 1;
    skip(&mut j);
    let mut indexed = false;
    while let Some(Token::Number { is_integer: true, value, .. }) = args.get(j) {
        if *value < 0.0 { return None; }
        (indexed, j) = (true, j + 1);
        skip(&mut j);
    }
    match args.get(j) {
        None => Some((name, indexed, None)),
        Some(Token::Comma) => Some((name, indexed, Some(&args[j + 1..]))),
        Some(_) => None,
    }
}

/// The value of an environment variable (CSS Environment Variables 1 §2). This UA has no
/// display cutout and no virtual keyboard, so the insets it knows are all zero.
fn env_value(name: &str) -> Option<Token> {
    let side = |rest: &str| matches!(rest, "top" | "right" | "bottom" | "left");
    let known = name.strip_prefix("safe-area-inset-").is_some_and(side)
        || name.strip_prefix("safe-area-max-inset-").is_some_and(side)
        || name.strip_prefix("keyboard-inset-").is_some_and(|rest| side(rest) || matches!(rest, "width" | "height"));
    known.then(|| Token::Dimension { value: 0.0, unit: "px".to_string(), is_integer: true, has_sign: false })
}

/// The longest value a substitution may produce. Each level of `--b: var(--a) var(--a)`
/// doubles its value, so thirty levels would need gigabytes; a value past this length is
/// invalid at computed-value time instead (CSS Variables 1 §3.3).
pub(crate) const MAX_SUBSTITUTED_TOKENS: usize = 65_536;

/// Appends substituted tokens; false when the value would grow past [`MAX_SUBSTITUTED_TOKENS`].
fn extend_bounded(out: &mut Vec<Token>, more: &[Token]) -> bool {
    if more.len() > MAX_SUBSTITUTED_TOKENS.saturating_sub(out.len()) {
        static WARN: std::sync::Once = std::sync::Once::new();
        WARN.call_once(|| eprintln!("CSS variables: substituted value exceeds {MAX_SUBSTITUTED_TOKENS} tokens"));
        return false;
    }
    out.extend_from_slice(more);
    true
}

/// Replaces every `var(--name, fallback)` and `env(name, fallback)` in `tokens`. `None` when a
/// reference has neither a value nor a fallback, or when the result is too long (both invalid
/// at computed-value time).
pub(crate) fn substitute_vars(
    tokens: &[Token],
    lookup: &mut dyn FnMut(&str) -> Option<Arc<Vec<Token>>>,
    depth: u32,
) -> Option<Vec<Token>> {
    if depth > 32 {
        return None;
    }
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            Token::Function(n) if n.eq_ignore_ascii_case("var") => {
                let end = block_end(tokens, i);
                let (name, indexed, fallback) = reference(&tokens[i + 1..end])?;
                if !name.starts_with("--") || indexed {
                    return None;
                }
                let fits = match lookup(name) {
                    Some(v) => extend_bounded(&mut out, &v),
                    None => extend_bounded(&mut out, &substitute_vars(fallback?, lookup, depth + 1)?),
                };
                if !fits {
                    return None;
                }
                i = end + 1;
            }
            Token::Function(n) if n.eq_ignore_ascii_case("env") => {
                let end = block_end(tokens, i);
                let (name, indexed, fallback) = reference(&tokens[i + 1..end])?;
                match env_value(name).filter(|_| !indexed) {
                    Some(v) => out.push(v),
                    None => {
                        if !extend_bounded(&mut out, &substitute_vars(fallback?, lookup, depth + 1)?) {
                            return None;
                        }
                    }
                }
                i = end + 1;
            }
            t => {
                out.push(t.clone());
                i += 1;
            }
        }
    }
    Some(out)
}
