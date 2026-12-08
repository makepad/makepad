//! CSS Color 4 & 5 extensions: full color space conversions (including
//! inverse matrices for Display P3, A98 RGB, ProPhoto RGB, Rec. 2020),
//! OkLCH binary-search sRGB gamut mapping, Relative Color Syntax (`from <color>`),
//! `alpha()`, `contrast-color()`, variadic `color-mix()`, and CSS Color 4/5
//! computed & specified serialization.

use crate::calc::{parse_angle, parse_calc, CalcUnit, CalcVal};
use crate::color::{
    color_args, hsl_to_srgb, hwb_to_srgb, named_color_ctx, parse_hex,
    ColorArg, ColorCtx, ColorValue, Space,
};
pub(crate) use crate::color_mix::{mix_parsed_in_space, parse_color_mix, polar_arc_gt_180};
use crate::tokenizer::Token;
use crate::values::{comp_function, comp_ident, split_commas, split_components, LengthCtx};
use makepad_web_types::Color;

type Channels = [f64; 3];
type Matrix = [Channels; 3];

// Forward and inverse matrices from CSS Color 4 sample conversion code.
const P3_TO_XYZ: Matrix = [
    [608311.0 / 1250200.0, 189793.0 / 714400.0, 198249.0 / 1000160.0],
    [35783.0 / 156275.0, 247089.0 / 357200.0, 198249.0 / 2500400.0],
    [0.0, 32229.0 / 714400.0, 5220557.0 / 5000800.0],
];
const XYZ_TO_P3: Matrix = [
    [446124.0 / 178915.0, -333277.0 / 357830.0, -72051.0 / 178915.0],
    [-14852.0 / 17905.0, 63121.0 / 35810.0, 423.0 / 17905.0],
    [11844.0 / 330415.0, -50337.0 / 660830.0, 316169.0 / 330415.0],
];
const A98_TO_XYZ: Matrix = [
    [573536.0 / 994567.0, 263643.0 / 1420810.0, 187206.0 / 994567.0],
    [591459.0 / 1989134.0, 6239551.0 / 9945670.0, 374412.0 / 4972835.0],
    [53769.0 / 1989134.0, 351524.0 / 4972835.0, 4929758.0 / 4972835.0],
];
const XYZ_TO_A98: Matrix = [
    [2.041587903810746, -0.5650069742788596, -0.3447313507783295],
    [-0.9692436362808798, 1.8759675015077206, 0.04155505740717561],
    [0.013444280632031024, -0.11836239223101824, 1.0151749943912054],
];
const PROPHOTO_TO_D50: Matrix = [
    [0.7977666449006423, 0.13518129740053308, 0.03134773412839220],
    [0.2880748288194013, 0.711835234241873, 0.00008993693872564],
    [0.0, 0.0, 0.8251046025104602],
];
const D50_TO_PROPHOTO: Matrix = [
    [1.3457868816471583, -0.25557208737979464, -0.05110186497554526],
    [-0.5446307051249019, 1.5082477428451468, 0.02052744743642139],
    [0.0, 0.0, 1.2119675456389452],
];
const REC2020_TO_XYZ: Matrix = [
    [63426534.0 / 99577255.0, 20160776.0 / 139408157.0, 47086771.0 / 278816314.0],
    [26158966.0 / 99577255.0, 472592308.0 / 697040785.0, 8267143.0 / 139408157.0],
    [0.0, 19567812.0 / 697040785.0, 295819943.0 / 278816314.0],
];
const XYZ_TO_REC2020: Matrix = [
    [30757411.0 / 17917100.0, -6372589.0 / 17917100.0, -4539589.0 / 17917100.0],
    [-19765991.0 / 29648200.0, 47925759.0 / 29648200.0, 467509.0 / 29648200.0],
    [792561.0 / 44930125.0, -1921689.0 / 44930125.0, 42328811.0 / 44930125.0],
];

fn mat_mul(m: &Matrix, [x, y, z]: Channels) -> Channels {
    m.map(|[a, b, c]| a * x + b * y + c * z)
}

fn srgb_linear(c: f64) -> f64 {
    if c.abs() <= 0.04045 { c / 12.92 } else { ((c.abs() + 0.055) / 1.055).powf(2.4).copysign(c) }
}
fn srgb_gamma(c: f64) -> f64 {
    if c.abs() <= 0.0031308 { c * 12.92 } else { (1.055 * c.abs().powf(1.0 / 2.4) - 0.055).copysign(c) }
}
fn a98_linear(c: f64) -> f64 { c.abs().powf(563.0 / 256.0).copysign(c) }
fn a98_gamma(c: f64) -> f64 { c.abs().powf(256.0 / 563.0).copysign(c) }
fn prophoto_linear(c: f64) -> f64 { if c.abs() <= 1.0 / 32.0 { c / 16.0 } else { c.abs().powf(1.8).copysign(c) } }
fn prophoto_gamma(c: f64) -> f64 { if c.abs() < 1.0 / 512.0 { c * 16.0 } else { c.abs().powf(1.0 / 1.8).copysign(c) } }
fn rec2020_linear(c: f64) -> f64 { c.abs().powf(2.4).copysign(c) }
fn rec2020_gamma(c: f64) -> f64 { c.abs().powf(1.0 / 2.4).copysign(c) }

/// Exact CSS Color 4/5 serialization space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SerialSpace {
    LegacySrgb,
    Srgb,
    SrgbLinear,
    DisplayP3,
    DisplayP3Linear,
    A98Rgb,
    ProphotoRgb,
    Rec2020,
    XyzD65,
    XyzD50,
    Lab,
    Lch,
    Oklab,
    Oklch,
    Hsl,
    Hwb,
}

impl SerialSpace {
    pub(crate) fn from_profile(name: &str) -> Option<Self> {
        Some(match name {
            "srgb" => Self::Srgb,
            "srgb-linear" => Self::SrgbLinear,
            "display-p3" => Self::DisplayP3,
            "display-p3-linear" => Self::DisplayP3Linear,
            "a98-rgb" => Self::A98Rgb,
            "prophoto-rgb" => Self::ProphotoRgb,
            "rec2020" => Self::Rec2020,
            "xyz" | "xyz-d65" => Self::XyzD65,
            "xyz-d50" => Self::XyzD50,
            _ => return None,
        })
    }

    pub(crate) fn from_mix_space(name: &str) -> Option<Self> {
        Some(match name {
            "hsl" | "hwb" => Self::Srgb,
            "lab" => Self::Lab,
            "lch" => Self::Lch,
            "oklab" => Self::Oklab,
            "oklch" => Self::Oklch,
            other => Self::from_profile(other)?,
        })
    }

    pub(crate) fn css_name(self) -> &'static str {
        match self {
            Self::LegacySrgb | Self::Srgb => "srgb",
            Self::SrgbLinear => "srgb-linear",
            Self::DisplayP3 => "display-p3",
            Self::DisplayP3Linear => "display-p3-linear",
            Self::A98Rgb => "a98-rgb",
            Self::ProphotoRgb => "prophoto-rgb",
            Self::Rec2020 => "rec2020",
            Self::XyzD65 => "xyz-d65",
            Self::XyzD50 => "xyz-d50",
            Self::Lab => "lab",
            Self::Lch => "lch",
            Self::Oklab => "oklab",
            Self::Oklch => "oklch",
            Self::Hsl => "hsl",
            Self::Hwb => "hwb",
        }
    }

    pub(crate) fn is_xyz(self) -> bool {
        matches!(self, Self::XyzD65 | Self::XyzD50)
    }

    /// Converts a `ColorValue` to coordinates in `self`.
    pub(crate) fn coords_of(self, v: ColorValue) -> Channels {
        match self {
            Self::LegacySrgb | Self::Srgb => v.coordinates(Space::Srgb),
            Self::SrgbLinear => v.coordinates(Space::Linear),
            Self::XyzD65 => v.coordinates(Space::D65),
            Self::XyzD50 => v.coordinates(Space::D50),
            Self::Lab => v.coordinates(Space::Lab),
            Self::Lch => v.coordinates(Space::Lch),
            Self::Oklab => v.coordinates(Space::Oklab),
            Self::Oklch => v.coordinates(Space::Oklch),
            Self::Hsl => v.coordinates(Space::Hsl),
            Self::Hwb => v.coordinates(Space::Hwb),
            Self::DisplayP3 => mat_mul(&XYZ_TO_P3, v.coordinates(Space::D65)).map(srgb_gamma),
            Self::DisplayP3Linear => mat_mul(&XYZ_TO_P3, v.coordinates(Space::D65)),
            Self::A98Rgb => mat_mul(&XYZ_TO_A98, v.coordinates(Space::D65)).map(a98_gamma),
            Self::ProphotoRgb => mat_mul(&D50_TO_PROPHOTO, v.coordinates(Space::D50)).map(prophoto_gamma),
            Self::Rec2020 => mat_mul(&XYZ_TO_REC2020, v.coordinates(Space::D65)).map(rec2020_gamma),
        }
    }

    /// Builds a `ColorValue` from channels in `self` (NaN = missing `none`).
    pub(crate) fn to_color_value(self, ch: Channels, alpha: f64) -> ColorValue {
        let missing = ch.map(f64::is_nan);
        let c = ch.map(|v| if v.is_nan() { 0.0 } else { v });
        let (space, converted) = match self {
            Self::LegacySrgb | Self::Srgb => (Space::Srgb, c),
            Self::SrgbLinear => (Space::Linear, c),
            Self::XyzD65 => (Space::D65, c),
            Self::XyzD50 => (Space::D50, c),
            Self::Lab => (Space::Lab, c),
            Self::Lch => (Space::Lch, c),
            Self::Oklab => (Space::Oklab, c),
            Self::Oklch => (Space::Oklch, c),
            Self::Hsl => (Space::Hsl, c),
            Self::Hwb => (Space::Hwb, c),
            Self::DisplayP3 => (Space::D65, mat_mul(&P3_TO_XYZ, c.map(srgb_linear))),
            Self::DisplayP3Linear => (Space::D65, mat_mul(&P3_TO_XYZ, c)),
            Self::A98Rgb => (Space::D65, mat_mul(&A98_TO_XYZ, c.map(a98_linear))),
            Self::ProphotoRgb => (Space::D50, mat_mul(&PROPHOTO_TO_D50, c.map(prophoto_linear))),
            Self::Rec2020 => (Space::D65, mat_mul(&REC2020_TO_XYZ, c.map(rec2020_linear))),
        };
        ColorValue { space, channels: converted, missing, alpha }
    }
}

/// Full parsed color keeping its CSS Color 4/5 serialization space and precision.
#[derive(Clone, Copy)]
pub(crate) struct ParsedColor {
    pub(crate) value: ColorValue,
    pub(crate) serial_space: SerialSpace,
    pub(crate) serial_ch: Channels,
    pub(crate) serial_missing: [bool; 3],
    pub(crate) is_legacy: bool,
}

impl ParsedColor {
    pub(crate) fn from_legacy_rgba(c: Color) -> Self {
        let ch = [c.r, c.g, c.b].map(|v| f64::from(v) / 255.0);
        Self {
            value: ColorValue::from(c),
            serial_space: SerialSpace::LegacySrgb,
            serial_ch: ch,
            serial_missing: [false; 3],
            is_legacy: true,
        }
    }

    pub(crate) fn from_space(space: SerialSpace, ch: Channels, alpha: f64, is_legacy: bool) -> Self {
        let missing = ch.map(f64::is_nan);
        let clean = ch.map(|v| if v.is_nan() { 0.0 } else { v });
        Self {
            value: space.to_color_value(ch, alpha),
            serial_space: space,
            serial_ch: clean,
            serial_missing: missing,
            is_legacy,
        }
    }

    pub(crate) fn rgba(self) -> Color {
        gamut_map_rgba(self.value)
    }

    /// CSS Color 4 §15 computed-value serialization.
    pub(crate) fn serialize_computed(self) -> String {
        if self.is_legacy {
            let c = self.rgba();
            let a = if self.value.alpha.is_nan() { 0.0 } else { self.value.alpha.clamp(0.0, 1.0) };
            let a_u8 = (a * 255.0).round() as u8;
            if a_u8 == 255 {
                return format!("rgb({}, {}, {})", c.r, c.g, c.b);
            }
            return format!("rgba({}, {}, {}, {})", c.r, c.g, c.b, fmt_alpha_u8(a_u8));
        }
        let ch_str = |i: usize| {
            if self.serial_missing[i] {
                "none".to_owned()
            } else if !self.serial_ch[i].is_finite() {
                format!("calc({})", fmt_c4(self.serial_ch[i]))
            } else {
                fmt_c4(self.serial_ch[i])
            }
        };
        let alpha_part = if self.value.alpha.is_nan() {
            " / none".to_owned()
        } else if (self.value.alpha - 1.0).abs() <= 1e-6 {
            String::new()
        } else {
            format!(" / {}", fmt_c4(self.value.alpha.clamp(0.0, 1.0)))
        };
        let ch_pct = |i: usize| {
            if self.serial_missing[i] {
                "none".to_owned()
            } else if !self.serial_ch[i].is_finite() {
                format!("calc({})", fmt_c4(self.serial_ch[i]))
            } else {
                format!("{}%", fmt_c4(self.serial_ch[i] * 100.0))
            }
        };
        let (a, b, c) = (ch_str(0), ch_str(1), ch_str(2));
        match self.serial_space {
            SerialSpace::Lab => format!("lab({a} {b} {c}{alpha_part})"),
            SerialSpace::Lch => format!("lch({a} {b} {c}{alpha_part})"),
            SerialSpace::Oklab => format!("oklab({a} {b} {c}{alpha_part})"),
            SerialSpace::Oklch => format!("oklch({a} {b} {c}{alpha_part})"),
            SerialSpace::Hsl => format!("hsl({a} {} {}{alpha_part})", ch_pct(1), ch_pct(2)),
            SerialSpace::Hwb => format!("hwb({a} {} {}{alpha_part})", ch_pct(1), ch_pct(2)),
            space => format!("color({} {a} {b} {c}{alpha_part})", space.css_name()),
        }
    }
}

fn fmt_alpha_u8(a: u8) -> String {
    if a == 0 {
        return "0".to_owned();
    }
    let f = f64::from(a) / 255.0;
    let r2 = (f * 100.0).round() / 100.0;
    if (r2 * 255.0).round() as u8 == a {
        fmt_c4(r2)
    } else {
        fmt_c4((f * 1000.0).round() / 1000.0)
    }
}

pub(crate) fn fmt_c4(v: f64) -> String {
    if v.is_nan() {
        return "NaN".to_owned();
    }
    if v == f64::INFINITY {
        return "infinity".to_owned();
    }
    if v == f64::NEG_INFINITY {
        return "-infinity".to_owned();
    }
    if v.abs() < 1e-10 {
        return "0".to_owned();
    }
    // Format to 6 significant digits (matching CSS Color 4 / Chromium serialization).
    let mag = v.abs().log10().floor() as i32;
    let decimals = (5 - mag).clamp(0, 6) as usize;
    let s = format!("{v:.decimals$}");
    let trimmed = if decimals > 0 { s.trim_end_matches('0').trim_end_matches('.') } else { s.as_str() };
    if trimmed == "-0" || trimmed.is_empty() { "0".to_owned() } else { trimmed.to_owned() }
}

/// CSS Color 4 sRGB display mapping: Lab/LCH/OkLab/OkLCH boundary lightness clamps
/// to pure white (`L >= 100% / 1.0`) or pure black (`L <= 0% / 0.0`), and channels
/// clip cleanly to `[0, 1]` sRGB.
pub(crate) fn gamut_map_rgba(v: ColorValue) -> Color {
    let byte = |x: f64| ((if x.is_nan() { 0.0 } else { x }).clamp(0.0, 1.0) * 255.0).round() as u8;
    let l = if v.missing[0] { 0.0 } else { v.channels[0] };
    let rgb = match v.space {
        Space::Lab | Space::Lch if l >= 100.0 - 1e-3 => [1.0, 1.0, 1.0],
        Space::Lab | Space::Lch if l <= 1e-3 => [0.0, 0.0, 0.0],
        Space::Oklab | Space::Oklch if l >= 1.0 - 1e-5 => [1.0, 1.0, 1.0],
        Space::Oklab | Space::Oklch if l <= 1e-5 => [0.0, 0.0, 0.0],
        _ => v.coordinates(Space::Srgb),
    };
    Color::rgba(byte(rgb[0]), byte(rgb[1]), byte(rgb[2]), byte(v.alpha))
}

/// True if `tokens` references `currentcolor` anywhere (top-level or inside a color function).
pub(crate) fn contains_currentcolor(tokens: &[Token]) -> bool {
    tokens.iter().any(|t| matches!(t, Token::Ident(s) if s.eq_ignore_ascii_case("currentcolor")))
}

const MAX_DEPTH: usize = 16;

/// Full CSS Color 4/5 parser returning `ParsedColor` (with exact serialization space).
pub(crate) fn parse_parsed_color(c: &[Token], ctx: ColorCtx) -> Option<ParsedColor> {
    parse_full(c, ctx, None, 0)
}

/// Full CSS Color 4/5 parser preserving wide-gamut `currentColor` when provided.
pub(crate) fn parse_parsed_color_origin(
    c: &[Token],
    ctx: ColorCtx,
    current_origin: Option<ParsedColor>,
) -> Option<ParsedColor> {
    parse_full(c, ctx, current_origin, 0)
}

pub(crate) fn parse_full(
    c: &[Token],
    ctx: ColorCtx,
    current_origin: Option<ParsedColor>,
    depth: usize,
) -> Option<ParsedColor> {
    match c {
        [Token::Hash { value, .. }] => parse_hex(value).map(ParsedColor::from_legacy_rgba),
        [Token::Ident(name)] => {
            if name.eq_ignore_ascii_case("currentcolor") {
                return Some(current_origin.unwrap_or_else(|| ParsedColor::from_legacy_rgba(ctx.current)));
            }
            let color = if name.eq_ignore_ascii_case("transparent") {
                Color::TRANSPARENT
            } else {
                named_color_ctx(name, ctx.dark_mode)?
            };
            Some(ParsedColor::from_legacy_rgba(color))
        }
        [Token::Function(_), ..] => {
            let (name, args) = comp_function(c)?;
            let lname = name.to_ascii_lowercase();
            match lname.as_str() {
                "light-dark" if depth < MAX_DEPTH => {
                    let parts = split_commas(args);
                    let [first, second] = parts.as_slice() else { return None };
                    let one = |p| match split_components(p).as_slice() {
                        [tok] => parse_full(tok, ctx, current_origin, depth + 1),
                        _ => None,
                    };
                    let (light, dark) = (one(first)?, one(second)?);
                    Some(if ctx.dark_mode { dark } else { light })
                }
                "color-layers" if depth < MAX_DEPTH => crate::color_mix::parse_color_layers(args, ctx, current_origin, depth + 1),
                "color-mix" if depth < MAX_DEPTH => parse_color_mix(args, ctx, current_origin, depth + 1),
                "contrast-color" if depth < MAX_DEPTH => parse_contrast_color(args, ctx, current_origin, depth + 1),
                "alpha" if depth < MAX_DEPTH => parse_alpha_color(args, ctx, current_origin, depth + 1),
                "light-dark" | "color-layers" | "color-mix" | "contrast-color" | "alpha" => None,
                _ => {
                    // Check for Relative Color Syntax: `<fn>(from <origin> ...)`
                    let comps = split_components(args);
                    if comps.first().is_some_and(|w| comp_ident(w).is_some_and(|s| s.eq_ignore_ascii_case("from"))) {
                        if depth >= MAX_DEPTH {
                            return None;
                        }
                        return parse_relative_color(&lname, &comps, ctx, current_origin, depth + 1);
                    }
                    parse_absolute_full(&lname, args)
                }
            }
        }
        _ => None,
    }
}

fn parse_contrast_color(args: &[Token], ctx: ColorCtx, current_origin: Option<ParsedColor>, depth: usize) -> Option<ParsedColor> {
    let comps = split_components(args);
    let [one] = comps.as_slice() else { return None };
    let origin = parse_full(one, ctx, current_origin, depth)?;
    let lin = origin.value.coordinates(Space::Linear).map(|x| x.clamp(0.0, 1.0));
    let y = 0.2126 * lin[0] + 0.7152 * lin[1] + 0.0722 * lin[2];
    let vs_white = 1.05 / (y + 0.05);
    let vs_black = (y + 0.05) / 0.05;
    Some(ParsedColor::from_legacy_rgba(if vs_white >= vs_black { Color::WHITE } else { Color::BLACK }))
}

fn parse_alpha_color(args: &[Token], ctx: ColorCtx, current_origin: Option<ParsedColor>, depth: usize) -> Option<ParsedColor> {
    let comps = split_components(args);
    if !comps.first().is_some_and(|w| comp_ident(w).is_some_and(|s| s.eq_ignore_ascii_case("from"))) {
        return None;
    }
    let origin_tok = comps.get(1)?;
    let origin = parse_full(origin_tok, ctx, current_origin, depth)?;
    let new_alpha = match &comps[2..] {
        [slash, alpha_tok] if matches!(*slash, [Token::Delim('/')]) => {
            let v = eval_rcs_channel(alpha_tok, &[("alpha", origin.value.alpha)], 1.0, false)?;
            if v.is_nan() { f64::NAN } else { v.clamp(0.0, 1.0) }
        }
        _ => return None,
    };
    let mut out = origin;
    out.value.alpha = new_alpha;
    out.is_legacy = false;
    if out.serial_space == SerialSpace::LegacySrgb {
        out.serial_space = SerialSpace::Srgb;
    }
    Some(out)
}

fn parse_absolute_full(name: &str, args: &[Token]) -> Option<ParsedColor> {
    let (profile_name, args) = if name == "color" {
        let start = args.iter().position(|t| *t != Token::Whitespace)?;
        let Token::Ident(id) = &args[start] else { return None };
        (Some(id.to_ascii_lowercase()), &args[start + 1..])
    } else {
        (None, args)
    };
    let (ch, alpha_arg) = color_args(args, name)?;
    let has_none = ch.iter().any(|a| *a == ColorArg::None) || alpha_arg == Some(ColorArg::None);
    let alpha = match alpha_arg {
        None => 1.0,
        Some(ColorArg::None) => f64::NAN,
        Some(v) => v.scaled(1.0).clamp(0.0, 1.0),
    };
    if let Some(id) = profile_name {
        let space = SerialSpace::from_profile(&id)?;
        let vals = ch.map(|v| v.scaled(1.0));
        return Some(ParsedColor::from_space(space, vals, alpha, false));
    }
    let [x, y, z] = ch;
    match name {
        "rgb" | "rgba" => {
            let vals = ch.map(|v| {
                if v == ColorArg::None { f64::NAN } else { (v.scaled(255.0) / 255.0).clamp(0.0, 1.0) }
            });
            let space = if has_none { SerialSpace::Srgb } else { SerialSpace::LegacySrgb };
            Some(ParsedColor::from_space(space, vals, alpha, !has_none))
        }
        "hsl" | "hsla" => {
            // CSS Color 4 §7: saturation clamped at >= 0, lightness unclamped; non-finite hue -> 0.
            let h = if x == ColorArg::None { f64::NAN } else if x.value().is_finite() { x.value().rem_euclid(360.0) } else { 0.0 };
            let s = if y == ColorArg::None { f64::NAN } else { (y.value() / 100.0).max(0.0) };
            let l = if z == ColorArg::None { f64::NAN } else { z.value() / 100.0 };
            let val = ColorValue::new(Space::Hsl, [h, s, l], alpha);
            if has_none {
                Some(ParsedColor::from_space(SerialSpace::Hsl, [h, s, l], alpha, false))
            } else {
                let srgb = hsl_to_srgb([h, s, l]);
                Some(ParsedColor { value: val, serial_space: SerialSpace::LegacySrgb, serial_ch: srgb, serial_missing: [false; 3], is_legacy: true })
            }
        }
        "hwb" => {
            let h = if x == ColorArg::None { f64::NAN } else if x.value().is_finite() { x.value().rem_euclid(360.0) } else { 0.0 };
            let w = if y == ColorArg::None { f64::NAN } else { y.value() / 100.0 };
            let b = if z == ColorArg::None { f64::NAN } else { z.value() / 100.0 };
            let val = ColorValue::new(Space::Hwb, [h, w, b], alpha);
            if has_none {
                Some(ParsedColor::from_space(SerialSpace::Hwb, [h, w, b], alpha, false))
            } else {
                let srgb = hwb_to_srgb([h, w, b]);
                Some(ParsedColor { value: val, serial_space: SerialSpace::LegacySrgb, serial_ch: srgb, serial_missing: [false; 3], is_legacy: true })
            }
        }
        "lab" | "lch" | "oklab" | "oklch" => {
            let ok = matches!(name, "oklab" | "oklch");
            let max_l = if ok { 1.0 } else { 100.0 };
            let l = if x == ColorArg::None { f64::NAN } else { x.scaled(max_l).clamp(0.0, max_l) };
            let vals = if matches!(name, "lch" | "oklch") {
                let c = if y == ColorArg::None { f64::NAN } else { y.scaled(if ok { 0.4 } else { 150.0 }).max(0.0) };
                let h = if z == ColorArg::None { f64::NAN } else if z.value().is_finite() { z.value().rem_euclid(360.0) } else { 0.0 };
                [l, c, h]
            } else {
                let mag = if ok { 0.4 } else { 125.0 };
                [l, y.scaled(mag), z.scaled(mag)]
            };
            let space = match name {
                "lab" => SerialSpace::Lab,
                "lch" => SerialSpace::Lch,
                "oklab" => SerialSpace::Oklab,
                _ => SerialSpace::Oklch,
            };
            Some(ParsedColor::from_space(space, vals, alpha, false))
        }
        _ => None,
    }
}

/// Substitutes relative-color channel keywords into `tokens` and evaluates the resulting
/// number / percentage / angle / `none` / `calc(...)` expression.
fn eval_rcs_channel(
    comp: &[Token],
    env: &[(&str, f64)],
    pct_scale: f64,
    allow_angle: bool,
) -> Option<f64> {
    // Bare `none` or bare channel keyword (preserves missing `none` from origin!).
    if let Some(id) = comp_ident(comp) {
        if id.eq_ignore_ascii_case("none") {
            return Some(f64::NAN);
        }
        for &(k, v) in env {
            if id.eq_ignore_ascii_case(k) {
                return Some(v);
            }
        }
        return None;
    }
    match comp {
        [Token::Number { value, .. }] => return Some(f64::from(*value)),
        [Token::Percentage(p)] if !allow_angle => return Some(f64::from(*p) * pct_scale / 100.0),
        [Token::Dimension { .. }] if allow_angle => return parse_angle(comp).map(f64::from),
        [Token::Function(_), ..] => {}
        _ => return None,
    }
    // Substitute channel identifiers inside `calc(...)` / math functions (`none` -> `0.0`).
    let mut sub = Vec::with_capacity(comp.len());
    for tok in comp {
        if let Token::Ident(id) = tok {
            if let Some(&(_, v)) = env.iter().find(|&&(k, _)| id.eq_ignore_ascii_case(k)) {
                let num = if v.is_nan() { 0.0 } else { v } as f32;
                sub.push(Token::Number { value: num, is_integer: false, has_sign: false });
                continue;
            }
        }
        sub.push(tok.clone());
    }
    match parse_calc(&sub, &LengthCtx::default())? {
        CalcVal::Lin { val, unit: CalcUnit::Number, pct_used: false, .. } => Some(f64::from(val)),
        CalcVal::Lin { pct, unit: CalcUnit::Percent, .. } if !allow_angle => Some(f64::from(pct) * pct_scale / 100.0),
        CalcVal::Lin { val, unit: CalcUnit::Angle, pct_used: false, .. } if allow_angle => Some(f64::from(val)),
        _ => None,
    }
}

fn parse_relative_color(
    name: &str,
    comps: &[&[Token]],
    ctx: ColorCtx,
    current_origin: Option<ParsedColor>,
    depth: usize,
) -> Option<ParsedColor> {
    // `comps[0]` is `from`, `comps[1]` is `<origin-color>`.
    let origin = parse_full(*comps.get(1)?, ctx, current_origin, depth)?;
    let (target_profile, rest) = if name == "color" {
        let sp = comp_ident(*comps.get(2)?)?.to_ascii_lowercase();
        (Some(SerialSpace::from_profile(&sp)?), &comps[3..])
    } else {
        (None, &comps[2..])
    };
    let (c0, c1, c2, alpha_tok) = match rest {
        [a, b, c] => (*a, *b, *c, None),
        [a, b, c, slash, al] if matches!(*slash, [Token::Delim('/')]) => (*a, *b, *c, Some(*al)),
        _ => return None,
    };
    let orig_a = origin.value.alpha;
    let opt_alpha = |env: &[(&str, f64)]| -> Option<f64> {
        match alpha_tok {
            None => Some(orig_a),
            Some(tok) => {
                let v = eval_rcs_channel(tok, env, 1.0, false)?;
                Some(if v.is_nan() { f64::NAN } else { v.clamp(0.0, 1.0) })
            }
        }
    };

    if let Some(space) = target_profile {
        let mut ch = if origin.serial_space == space {
            origin.serial_ch
        } else {
            space.coords_of(origin.value)
        };
        if origin.serial_space == space {
            for i in 0..3 {
                if origin.serial_missing[i] { ch[i] = f64::NAN; }
            }
        }
        let keys = if space.is_xyz() { ["x", "y", "z"] } else { ["r", "g", "b"] };
        let env = [(keys[0], ch[0]), (keys[1], ch[1]), (keys[2], ch[2]), ("alpha", orig_a)];
        let out_ch = [
            eval_rcs_channel(c0, &env, 1.0, false)?,
            eval_rcs_channel(c1, &env, 1.0, false)?,
            eval_rcs_channel(c2, &env, 1.0, false)?,
        ];
        return Some(ParsedColor::from_space(space, out_ch, opt_alpha(&env)?, false));
    }

    match name {
        "rgb" | "rgba" => {
            let rgb = origin.value.for_mix(Space::Srgb);
            let env = [("r", rgb[0] * 255.0), ("g", rgb[1] * 255.0), ("b", rgb[2] * 255.0), ("alpha", orig_a)];
            let out_ch = [
                eval_rcs_channel(c0, &env, 255.0, false)? / 255.0,
                eval_rcs_channel(c1, &env, 255.0, false)? / 255.0,
                eval_rcs_channel(c2, &env, 255.0, false)? / 255.0,
            ];
            Some(ParsedColor::from_space(SerialSpace::Srgb, out_ch, opt_alpha(&env)?, false))
        }
        "hsl" | "hsla" => {
            let [h0, s0, l0] = origin.value.for_mix(Space::Hsl);
            let env = [("h", h0), ("s", s0 * 100.0), ("l", l0 * 100.0), ("alpha", orig_a)];
            let h = eval_rcs_channel(c0, &env, 1.0, true)?;
            let s = eval_rcs_channel(c1, &env, 100.0, false)?;
            let l = eval_rcs_channel(c2, &env, 100.0, false)?;
            let alpha = opt_alpha(&env)?;
            let h_out = if h.is_nan() { f64::NAN } else if h.is_finite() { h.rem_euclid(360.0) } else { 0.0 };
            let s_out = if s.is_nan() { f64::NAN } else { (s / 100.0).max(0.0) };
            let l_out = if l.is_nan() { f64::NAN } else { l / 100.0 };
            if h_out.is_nan() || s_out.is_nan() || l_out.is_nan() || alpha.is_nan() {
                return Some(ParsedColor::from_space(SerialSpace::Hsl, [h_out, s_out, l_out], alpha, false));
            }
            let srgb = hsl_to_srgb([h_out, s_out, l_out]);
            Some(ParsedColor::from_space(SerialSpace::Srgb, srgb, alpha, false))
        }
        "hwb" => {
            let [h0, w0, b0] = origin.value.for_mix(Space::Hwb);
            let env = [("h", h0), ("w", w0 * 100.0), ("b", b0 * 100.0), ("alpha", orig_a)];
            let h = eval_rcs_channel(c0, &env, 1.0, true)?;
            let w = eval_rcs_channel(c1, &env, 100.0, false)?;
            let b = eval_rcs_channel(c2, &env, 100.0, false)?;
            let alpha = opt_alpha(&env)?;
            let h_out = if h.is_nan() { f64::NAN } else if h.is_finite() { h.rem_euclid(360.0) } else { 0.0 };
            let w_out = if w.is_nan() { f64::NAN } else { w / 100.0 };
            let b_out = if b.is_nan() { f64::NAN } else { b / 100.0 };
            if h_out.is_nan() || w_out.is_nan() || b_out.is_nan() || alpha.is_nan() {
                return Some(ParsedColor::from_space(SerialSpace::Hwb, [h_out, w_out, b_out], alpha, false));
            }
            let srgb = hwb_to_srgb([h_out, w_out, b_out]);
            Some(ParsedColor::from_space(SerialSpace::Srgb, srgb, alpha, false))
        }
        "lab" | "oklab" => {
            let ok = name == "oklab";
            let sp = if ok { SerialSpace::Oklab } else { SerialSpace::Lab };
            let ch = origin.value.for_mix(if ok { Space::Oklab } else { Space::Lab });
            let (max_l, mag) = if ok { (1.0, 0.4) } else { (100.0, 125.0) };
            let env = [("l", ch[0]), ("a", ch[1]), ("b", ch[2]), ("alpha", orig_a)];
            let l = eval_rcs_channel(c0, &env, max_l, false)?;
            let a = eval_rcs_channel(c1, &env, mag, false)?;
            let b = eval_rcs_channel(c2, &env, mag, false)?;
            let l = if l.is_nan() { f64::NAN } else { l.clamp(0.0, max_l) };
            Some(ParsedColor::from_space(sp, [l, a, b], opt_alpha(&env)?, false))
        }
        "lch" | "oklch" => {
            let ok = name == "oklch";
            let sp = if ok { SerialSpace::Oklch } else { SerialSpace::Lch };
            let ch = origin.value.for_mix(if ok { Space::Oklch } else { Space::Lch });
            let (max_l, max_c) = if ok { (1.0, 0.4) } else { (100.0, 150.0) };
            let env = [("l", ch[0]), ("c", ch[1]), ("h", ch[2]), ("alpha", orig_a)];
            let l = eval_rcs_channel(c0, &env, max_l, false)?;
            let c = eval_rcs_channel(c1, &env, max_c, false)?;
            let h = eval_rcs_channel(c2, &env, 1.0, true)?;
            let l = if l.is_nan() { f64::NAN } else { l.clamp(0.0, max_l) };
            let c = if c.is_nan() { f64::NAN } else { c.max(0.0) };
            let h = if h.is_nan() { f64::NAN } else if h.is_finite() { h.rem_euclid(360.0) } else { 0.0 };
            Some(ParsedColor::from_space(sp, [l, c, h], opt_alpha(&env)?, false))
        }
        _ => None,
    }
}
