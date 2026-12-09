#![forbid(unsafe_code)]
//! Value parsing: colours, lengths, `calc()`/`min()`/`max()`/`clamp()` and
//! `var()` substitution.

use crate::tokenizer::{block_end, Token};
use std::cell::Cell;
use std::sync::Arc;

/// Thread-local unit resolution context (Ahem metrics, root line height,
/// ancestor container query dimensions) passed without changing `LengthCtx`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct UnitExtras {
    pub(crate) ahem: bool,
    pub(crate) root_ahem: bool,
    pub(crate) font_ratios: Option<crate::font_units::UnitRatios>,
    pub(crate) root_line_height: Option<f32>,
    pub(crate) cq_width: Option<f32>,
    pub(crate) cq_height: Option<f32>,
    pub(crate) sibling_index: Option<u32>,
    pub(crate) sibling_count: Option<u32>,
    /// Identity of the element for element-scoped `random()` keys.
    pub(crate) random_element: Option<u64>,
    /// The element's computed `writing-mode` is vertical: `vi`/`vb`/`cqi`/`cqb` swap axes.
    pub(crate) vertical: bool,
}

thread_local! {
    static UNIT_EXTRAS: Cell<UnitExtras> = const { Cell::new(UnitExtras {
        ahem: false,
        root_ahem: false,
        font_ratios: None,
        root_line_height: None,
        cq_width: None,
        cq_height: None,
        sibling_index: None,
        sibling_count: None,
        random_element: None,
        vertical: false,
    }) };
}

pub(crate) struct UnitExtrasGuard(UnitExtras);

impl UnitExtrasGuard {
    pub(crate) fn push(next: UnitExtras) -> Self {
        Self(UNIT_EXTRAS.with(|c| c.replace(next)))
    }
}

impl Drop for UnitExtrasGuard {
    fn drop(&mut self) {
        UNIT_EXTRAS.with(|c| c.set(self.0));
    }
}

pub(crate) fn set_unit_extras(next: UnitExtras) {
    UNIT_EXTRAS.with(|c| c.set(next));
}

pub(crate) fn unit_extras() -> UnitExtras {
    UNIT_EXTRAS.with(Cell::get)
}

pub use crate::calc::{CalcNode, MathFn, RoundStrategy};
pub(crate) use crate::calc::{parse_angle, parse_angle_ctx, parse_length, parse_length_percentage, parse_number};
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
    /// `stretch` / `-webkit-fill-available` (`None`) or `stretch(<length-percentage>)`
    /// (CSS Sizing 4 §3.1): the margin box fills the containing block, or the argument.
    Stretch(Option<LengthPercentage>),
}

impl LengthOrAuto {
    pub fn px(v: f32) -> Self {
        LengthOrAuto::Length(LengthPercentage::Px(v))
    }

    /// `auto`, or `stretch`, which behaves as the automatic size wherever a layout
    /// mode does not resolve it against a definite containing block (CSS Sizing 4 §3.1).
    pub fn is_auto(&self) -> bool {
        matches!(self, LengthOrAuto::Auto | LengthOrAuto::Stretch(_))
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
    unit_to_px_f64(f64::from(v), unit, ctx).map(|px| px as f32)
}

pub(crate) fn unit_to_px_f64(v: f64, unit: &str, ctx: &LengthCtx) -> Option<f64> {
    // These absolute/font-relative units need no per-element unit extras.
    if unit.eq_ignore_ascii_case("px") { return Some(v); }
    if unit.eq_ignore_ascii_case("em") { return Some(v * f64::from(ctx.font_size)); }
    if unit.eq_ignore_ascii_case("rem") { return Some(v * f64::from(ctx.root_font_size)); }
    let lower;
    let u = if unit.bytes().any(|b| b.is_ascii_uppercase()) {
        lower = unit.to_ascii_lowercase();
        &lower
    } else { unit };
    let ex = unit_extras();
    let vw = f64::from(ctx.viewport_width);
    let vh = f64::from(ctx.viewport_height);
    let cqw = f64::from(ex.cq_width.unwrap_or(ctx.viewport_width));
    let cqh = f64::from(ex.cq_height.unwrap_or(ctx.viewport_height));
    let fs = f64::from(ctx.font_size);
    let rfs = f64::from(ctx.root_font_size);
    Some(match u {
        "vw" | "svw" | "lvw" | "dvw" => v * vw / 100.0,
        "vh" | "svh" | "lvh" | "dvh" => v * vh / 100.0,
        // Values 4 §6.1.2: the inline and block axes follow the element's writing mode.
        "vi" | "svi" | "lvi" | "dvi" => v * if ex.vertical { vh } else { vw } / 100.0,
        "vb" | "svb" | "lvb" | "dvb" => v * if ex.vertical { vw } else { vh } / 100.0,
        "vmin" | "svmin" | "lvmin" | "dvmin" => v * vw.min(vh) / 100.0,
        "vmax" | "svmax" | "lvmax" | "dvmax" => v * vw.max(vh) / 100.0,
        "cqw" => v * cqw / 100.0,
        "cqh" => v * cqh / 100.0,
        "cqi" => v * if ex.vertical { cqh } else { cqw } / 100.0,
        "cqb" => v * if ex.vertical { cqw } else { cqh } / 100.0,
        "cqmin" => v * cqw.min(cqh) / 100.0,
        "cqmax" => v * cqw.max(cqh) / 100.0,
        "pt" => v * 96.0 / 72.0,
        "pc" => v * 16.0,
        "in" => v * 96.0,
        "cm" => v * 96.0 / 2.54,
        "mm" => v * 96.0 / 25.4,
        "q" => v * 96.0 / 101.6,
        "ex" => v * fs * ex.font_ratios.and_then(|r| r.ex).map_or(if ex.ahem { 0.8 } else { 0.5 }, f64::from),
        "rex" => v * rfs * if ex.root_ahem { 0.8 } else { 0.5 },
        "ch" => v * fs * ex.font_ratios.and_then(|r| r.ch).map_or(if ex.ahem { 1.0 } else { 0.6 }, f64::from),
        "rch" => v * rfs * if ex.root_ahem { 1.0 } else { 0.6 },
        "cap" => v * fs * ex.font_ratios.and_then(|r| r.cap).map_or(if ex.ahem { 0.8 } else { 0.7 }, f64::from),
        "rcap" => v * rfs * if ex.root_ahem { 0.8 } else { 0.7 },
        "ic" => v * fs * ex.font_ratios.and_then(|r| r.ic).map_or(1.0, f64::from),
        "ric" => v * rfs,
        "lh" => v * ctx.line_height.map_or(fs * 1.2, f64::from),
        "rlh" => v * ex.root_line_height.map_or(rfs * 1.2, f64::from),
        _ => return None,
    })
}

/// Splits a value into its top-level components: each is one token, or a
/// whole function or bracketed block. Whitespace separates and is dropped.
pub(crate) fn split_components(v: &[Token]) -> Vec<&[Token]> {
    components(v).collect()
}

pub(crate) fn components(mut v: &[Token]) -> impl Iterator<Item = &[Token]> {
    std::iter::from_fn(move || {
        while let [Token::Whitespace, rest @ ..] = v { v = rest; }
        let first = v.first()?;
        let n = if first.is_open() { (block_end(v, 0) + 1).min(v.len()) } else { 1 };
        let (part, rest) = v.split_at(n);
        v = rest;
        Some(part)
    })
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
pub(crate) fn env_value(name: &str) -> Option<Token> {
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

/// Unwraps a single outer `{ ... }` block if the trimmed token slice consists solely of one.
pub(crate) fn unwrap_braces(tokens: &[Token]) -> &[Token] {
    let t = crate::shorthand::trim(tokens);
    if t.first() == Some(&Token::LeftBrace) && block_end(t, 0) + 1 == t.len() {
        &t[1..t.len() - 1]
    } else {
        tokens
    }
}

/// Splits `var()` arguments at the first top-level comma into `(name, fallback)`.
pub(crate) fn split_var_args(args: &[Token]) -> (&[Token], Option<&[Token]>) {
    let mut i = 0;
    while i < args.len() {
        if args[i] == Token::Comma {
            return (&args[..i], Some(&args[i + 1..]));
        } else if args[i].is_open() {
            i = (block_end(args, i) + 1).min(args.len());
        } else {
            i += 1;
        }
    }
    (args, None)
}

/// Checks CSS Syntax 3 `<declaration-value>` syntax (no stray/mismatched closers,
/// no `BadString`/`BadUrl`, no top-level `;` or `!`) and validates all nested `var()`/`env()` calls.
/// `require_closed` rejects unclosed openers (used for `setProperty`/`@supports`); stylesheet
/// declarations allow EOF auto-closing per CSS Syntax 3 §5.4.6.
pub(crate) fn valid_declaration_value(v: &[Token], require_closed: bool) -> bool {
    let mut stack: Vec<Token> = Vec::new();
    let mut i = 0;
    while i < v.len() {
        match &v[i] {
            Token::BadString | Token::BadUrl => return false,
            Token::Semicolon | Token::Delim('!') if stack.is_empty() => return false,
            Token::Function(n) if n.eq_ignore_ascii_case("var") => {
                let end = block_end(v, i);
                if require_closed && end >= v.len() {
                    return false;
                }
                if !valid_var_args(&v[i + 1..end], require_closed) {
                    return false;
                }
                i = (end + 1).min(v.len());
                continue;
            }
            Token::Function(n) if n.eq_ignore_ascii_case("env") => {
                let end = block_end(v, i);
                if require_closed && end >= v.len() {
                    return false;
                }
                let args = &v[i + 1..end];
                let Some((_, _, fb)) = reference(args) else {
                    return false;
                };
                if let Some(fb) = fb {
                    if !valid_declaration_value(fb, require_closed) {
                        return false;
                    }
                }
                i = (end + 1).min(v.len());
                continue;
            }
            Token::Function(_) | Token::LeftParen => stack.push(Token::RightParen),
            Token::LeftBracket => stack.push(Token::RightBracket),
            Token::LeftBrace => stack.push(Token::RightBrace),
            t @ (Token::RightParen | Token::RightBracket | Token::RightBrace) => {
                if stack.pop().as_ref() != Some(t) {
                    return false;
                }
            }
            _ => {}
        }
        i += 1;
    }
    !require_closed || stack.is_empty()
}

pub(crate) fn valid_free_form(tokens: &[Token], allow_empty: bool, require_closed: bool) -> bool {
    let t = crate::shorthand::trim(tokens);
    if t.is_empty() {
        return allow_empty;
    }
    if t[0] == Token::LeftBrace {
        let end = block_end(t, 0);
        if end + 1 != t.len() {
            return false;
        }
        let inner = crate::shorthand::trim(&t[1..end]);
        if !allow_empty && inner.is_empty() {
            return false;
        }
        return valid_declaration_value(inner, require_closed);
    }
    let mut i = 0;
    while i < t.len() {
        if t[i] == Token::LeftBrace {
            return false;
        }
        i = if t[i].is_open() { (block_end(t, i) + 1).min(t.len()) } else { i + 1 };
    }
    valid_declaration_value(t, require_closed)
}

pub(crate) fn valid_var_args(args: &[Token], require_closed: bool) -> bool {
    let (name_raw, fallback) = split_var_args(args);
    if !valid_free_form(name_raw, false, require_closed) {
        return false;
    }
    if let Some(fb) = fallback {
        if !valid_free_form(fb, true, require_closed) {
            return false;
        }
    }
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
    let mut failed = false;
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            Token::Function(n) if n.eq_ignore_ascii_case("var") => {
                let end = block_end(tokens, i);
                let (name_raw, fallback) = split_var_args(&tokens[i + 1..end]);
                let name_inner = unwrap_braces(name_raw);
                let resolved_name = if contains_var(name_inner) {
                    substitute_vars(name_inner, lookup, depth + 1)
                } else {
                    Some(name_inner.to_vec())
                };
                let valid_name = resolved_name.as_deref().and_then(|t| match crate::shorthand::trim(t) {
                    [Token::Ident(name)] if name.starts_with("--") && name.len() > 2 => Some(name.clone()),
                    _ => None,
                });
                let looked = valid_name.as_deref().and_then(&mut *lookup);
                if !failed {
                    match looked {
                        Some(v) => {
                            if !extend_bounded(&mut out, &v) {
                                failed = true;
                            }
                        }
                        None => match fallback {
                            Some(fb) => {
                                let fb_inner = unwrap_braces(fb);
                                match substitute_vars(fb_inner, lookup, depth + 1) {
                                    Some(v) => {
                                        if !extend_bounded(&mut out, &v) {
                                            failed = true;
                                        }
                                    }
                                    None => failed = true,
                                }
                            }
                            None => failed = true,
                        },
                    }
                }
                i = (end + 1).min(tokens.len());
            }
            Token::Function(n) if n.eq_ignore_ascii_case("env") => {
                let end = block_end(tokens, i);
                if !failed {
                    let Some((name, indexed, fallback)) = reference(&tokens[i + 1..end]) else {
                        failed = true;
                        i = (end + 1).min(tokens.len());
                        continue;
                    };
                    match env_value(name).filter(|_| !indexed) {
                        Some(v) => out.push(v),
                        None => match fallback.and_then(|fb| substitute_vars(unwrap_braces(fb), lookup, depth + 1)) {
                            Some(v) => {
                                if !extend_bounded(&mut out, &v) {
                                    failed = true;
                                }
                            }
                            None => failed = true,
                        },
                    }
                }
                i = (end + 1).min(tokens.len());
            }
            t => {
                if !failed {
                    out.push(t.clone());
                }
                i += 1;
            }
        }
    }
    (!failed).then_some(out)
}
