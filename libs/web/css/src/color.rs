//! Colours: hex, named and system colours and the colour functions.
#![forbid(unsafe_code)]

use crate::calc::{clean_f64, parse_calc, CalcUnit, CalcVal};
use crate::tokenizer::{tokenize, Token};
use crate::values::{only_component, split_commas, split_components, LengthCtx};
use makepad_web_types::Color;

fn hex_digit(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

pub(crate) fn parse_hex(s: &str) -> Option<Color> {
    let d: Option<Vec<u8>> = s.bytes().map(hex_digit).collect();
    let d = d?;
    match d.len() {
        3 => Some(Color::rgb(d[0] * 17, d[1] * 17, d[2] * 17)),
        4 => Some(Color::rgba(d[0] * 17, d[1] * 17, d[2] * 17, d[3] * 17)),
        6 => Some(Color::rgb(d[0] * 16 + d[1], d[2] * 16 + d[3], d[4] * 16 + d[5])),
        8 => Some(Color::rgba(
            d[0] * 16 + d[1],
            d[2] * 16 + d[3],
            d[4] * 16 + d[5],
            d[6] * 16 + d[7],
        )),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ColorArg {
    Number(f64),
    Percent(f64),
    /// Degrees.
    Angle(f64),
    None,
}

impl ColorArg {
    pub(crate) fn of(c: &[Token]) -> Option<ColorArg> {
        Some(match c {
            [Token::Number { value, .. }] => ColorArg::Number(clean_f64(*value)),
            [Token::Percentage(v)] => ColorArg::Percent(clean_f64(*v)),
            [Token::Dimension { value, unit, .. }] => {
                ColorArg::Angle(crate::calc::angle_degrees_f64(clean_f64(*value), unit)?)
            }
            [Token::Ident(n)] if n.eq_ignore_ascii_case("none") => ColorArg::None,
            [Token::Function(_), ..] => match parse_calc(c, &LengthCtx::default())? {
                CalcVal::Lin { val, unit: CalcUnit::Number, pct_used: false, .. } => ColorArg::Number(f64::from(val)),
                CalcVal::Lin { pct, unit: CalcUnit::Percent, .. } => ColorArg::Percent(f64::from(pct)),
                CalcVal::Node(n, CalcUnit::Percent, _) => ColorArg::Percent(f64::from(n.resolve(100.0))),
                CalcVal::Node(n, CalcUnit::Number, _) => ColorArg::Number(f64::from(n.resolve(100.0))),
                CalcVal::Lin { val, unit: CalcUnit::Angle, pct_used: false, .. } => ColorArg::Angle(f64::from(val)),
                _ => return None,
            },
            _ => return None,
        })
    }

    pub(crate) fn value(self) -> f64 {
        match self {
            ColorArg::Number(v) | ColorArg::Percent(v) | ColorArg::Angle(v) => or_zero(v),
            ColorArg::None => f64::NAN,
        }
    }

    pub(crate) fn scaled(self, percent_base: f64) -> f64 {
        match self {
            Self::Percent(_) => self.value() * percent_base / 100.0,
            _ => self.value(),
        }
    }
}

pub(crate) fn color_function(name: &str) -> &str {
    match name {
        "rgba" => "rgb",
        "hsla" => "hsl",
        other => other,
    }
}

/// CSS Color 4 percentage bases and ranges in the author-facing channel units.
#[derive(Clone, Copy)]
pub(crate) enum Channel {
    Unbounded(f64),
    Bounded(f64),
    Nonnegative(f64),
    Hue,
}

impl Channel {
    pub(crate) fn for_function(name: &str) -> Option<[Self; 3]> {
        use Channel::*;
        Some(match name {
            "rgb" => [Bounded(255.0); 3],
            "hsl" => [Hue, Nonnegative(100.0), Unbounded(100.0)],
            "hwb" => [Hue, Unbounded(100.0), Unbounded(100.0)],
            "color" => [Unbounded(1.0); 3],
            "lab" => [Bounded(100.0), Unbounded(125.0), Unbounded(125.0)],
            "lch" => [Bounded(100.0), Nonnegative(150.0), Hue],
            "oklab" => [Bounded(1.0), Unbounded(0.4), Unbounded(0.4)],
            "oklch" => [Bounded(1.0), Nonnegative(0.4), Hue],
            _ => return None,
        })
    }

    pub(crate) fn percentage_base(self) -> Option<f64> {
        match self {
            Self::Hue => None,
            Self::Unbounded(v) | Self::Bounded(v) | Self::Nonnegative(v) => Some(v),
        }
    }

    pub(crate) fn normalize(self, v: f64) -> f64 {
        if v.is_nan() { return f64::NAN; }
        match self {
            Self::Hue if !v.is_finite() => 0.0,
            Self::Hue => v.rem_euclid(360.0),
            Self::Bounded(hi) => v.clamp(0.0, hi),
            Self::Nonnegative(_) => v.max(0.0),
            Self::Unbounded(_) => v,
        }
    }
}

/// CSS Color 4 §5. Legacy comma syntax has a fourth argument for alpha.
/// Space-separated and relative colors use an optional slash followed by alpha.
pub(crate) fn channel_tokens<'a>(
    parts: &[&'a [Token]],
    commas: bool,
) -> Option<([&'a [Token]; 3], Option<&'a [Token]>)> {
    match parts {
        [a, b, c] => Some(([*a, *b, *c], None)),
        [a, b, c, alpha] if commas => Some(([*a, *b, *c], Some(*alpha))),
        [a, b, c, [Token::Delim('/')], alpha] if !commas => Some(([*a, *b, *c], Some(*alpha))),
        _ => None,
    }
}

pub(crate) fn color_args(args: &[Token], name: &str) -> Option<([ColorArg; 3], Option<ColorArg>)> {
    use ColorArg as A;
    let mut parts = split_commas(args);
    let legacy = parts.len() > 1;
    let ([x, y, z], alpha) = if legacy {
        if !(3..=4).contains(&parts.len()) || !matches!(name, "rgb" | "hsl") {
            return None;
        }
        for part in &mut parts {
            *part = only_component(part)?;
        }
        channel_tokens(&parts, true)?
    } else {
        channel_tokens(&split_components(args), false)?
    };
    let ch = [A::of(x)?, A::of(y)?, A::of(z)?];
    let alpha = match alpha {
        Some(a) => Some(A::of(a)?),
        None => None,
    };
    let hue_ok = |a: A| matches!(a, A::Number(_) | A::Angle(_)) || (!legacy && a == A::None);
    let ok = |a: A, num: bool, pct: bool| match a {
        A::Number(_) => num,
        A::Percent(_) => pct,
        A::Angle(_) => false,
        A::None => !legacy,
    };
    let valid = match name {
        "rgb" if legacy => {
            let pct = matches!(ch[0], A::Percent(_));
            ch.iter().all(|a| ok(*a, !pct, pct))
        }
        "rgb" => ch.iter().all(|a| ok(*a, true, true)),
        "hsl" | "hwb" => hue_ok(ch[0]) && ch[1..].iter().all(|a| ok(*a, !legacy, true)),
        "oklch" | "lch" => ch[..2].iter().all(|a| ok(*a, true, true)) && hue_ok(ch[2]),
        "oklab" | "lab" | "color" => ch.iter().all(|a| ok(*a, true, true)),
        _ => false,
    };
    (valid && alpha.is_none_or(|a| ok(a, true, true))).then_some((ch, alpha))
}

type Channels = [f64; 3];
type Matrix = [Channels; 3];

// CSS Color 4, sample color conversion code. All XYZ values use Ywhite = 1.
const LINEAR_TO_XYZ: Matrix = [
    [506752.0/1228815.0, 87881.0/245763.0, 12673.0/70218.0],
    [87098.0/409605.0, 175762.0/245763.0, 12673.0/175545.0],
    [7918.0/409605.0, 87881.0/737289.0, 1001167.0/1053270.0],
];
const XYZ_TO_LINEAR: Matrix = [
    [12831.0/3959.0, -329.0/214.0, -1974.0/3959.0],
    [-851781.0/878810.0, 1648619.0/878810.0, 36519.0/878810.0],
    [705.0/12673.0, -2585.0/12673.0, 705.0/667.0],
];
const D50_TO_D65: Matrix = [
    [0.955473421488075, -0.02309845494876471, 0.06325924320057072],
    [-0.0283697093338637, 1.0099953980813041, 0.021041441191917323],
    [0.012314014864481998, -0.020507649298898964, 1.330365926242124],
];
const D65_TO_D50: Matrix = [
    [1.0479297925449969, 0.022946870601609652, -0.05019226628920524],
    [0.02962780877005599, 0.9904344267538799, -0.017073799063418826],
    [-0.009243040646204504, 0.015055191490298152, 0.7518742814281371],
];

fn transform(m: &Matrix, [x, y, z]: Channels) -> Channels {
    m.map(|[a, b, c]| a * x + b * y + c * z)
}

fn linear(c: f64) -> f64 {
    if c.abs() <= 0.04045 { c / 12.92 } else { ((c.abs() + 0.055) / 1.055).powf(2.4).copysign(c) }
}

fn gamma(c: f64) -> f64 {
    if c.abs() <= 0.0031308 { c * 12.92 } else { (1.055 * c.abs().powf(1.0/2.4) - 0.055).copysign(c) }
}

fn oklab_to_xyz(lab: Channels) -> Channels {
    let lms = transform(&[
        [1.0, 0.3963377773761749, 0.2158037573099136],
        [1.0, -0.1055613458156586, -0.0638541728258133],
        [1.0, -0.0894841775298119, -1.2914855480194092],
    ], lab);
    transform(&[
        [1.2268798758459243, -0.5578149944602171, 0.2813910456659647],
        [-0.0405757452148008, 1.1122868032803170, -0.0717110580655164],
        [-0.0763729366746601, -0.4214933324022432, 1.5869240198367816],
    ], lms.map(|c| c * c * c))
}

fn xyz_to_oklab(xyz: Channels) -> Channels {
    let lms = transform(&[
        [0.8190224379967030, 0.3619062600528904, -0.1288737815209879],
        [0.0329836539323885, 0.9292868615863434, 0.0361446663506424],
        [0.0481771893596242, 0.2642395317527308, 0.6335478284694309],
    ], xyz);
    transform(&[
        [0.2104542683093140, 0.7936177747023054, -0.0040720430116193],
        [1.9779985324311684, -2.4285922420485799, 0.4505937096174110],
        [0.0259040424655478, 0.7827717124575296, -0.8086757549230774],
    ], lms.map(f64::cbrt))
}

const D50: Channels = [0.3457 / 0.3585, 1.0, (1.0 - 0.3457 - 0.3585) / 0.3585];
const KAPPA: f64 = 24389.0 / 27.0;
const EPSILON: f64 = 216.0 / 24389.0;

fn lab_to_d50([l, a, b]: Channels) -> Channels {
    let fy = (l + 16.0) / 116.0;
    let f = [fy + a / 500.0, fy, fy - b / 200.0];
    std::array::from_fn(|i| {
        let v = f[i].powi(3);
        D50[i] * if v > EPSILON { v } else { (116.0 * f[i] - 16.0) / KAPPA }
    })
}

fn d50_to_lab(xyz: Channels) -> Channels {
    let [x, y, z] = std::array::from_fn(|i| {
        let v = xyz[i] / D50[i];
        if v > EPSILON { v.cbrt() } else { (KAPPA * v + 16.0) / 116.0 }
    });
    [116.0 * y - 16.0, 500.0 * (x - y), 200.0 * (y - z)]
}

fn cartesian([l, c, h]: Channels) -> Channels {
    let (sin, cos) = h.to_radians().sin_cos();
    [l, c * cos, c * sin]
}

fn polar([l, a, b]: Channels, epsilon: f64) -> Channels {
    let c = a.hypot(b);
    if c <= epsilon { [l, 0.0, f64::NAN] } else { [l, c, b.atan2(a).to_degrees().rem_euclid(360.0)] }
}

pub(crate) fn hsl_to_srgb([h, s, l]: Channels) -> Channels {
    if s <= 0.00001 + 1e-12 { return [l, l, l]; }
    let a = s * l.min(1.0 - l);
    [0.0, 8.0, 4.0].map(|n| {
        let k = (n + h / 30.0).rem_euclid(12.0);
        l - a * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0)
    })
}

pub(crate) fn hwb_to_srgb([h, w, b]: Channels) -> Channels {
    if 1.0 - (w + b) <= 0.00001 + 1e-12 { return [w / (w + b); 3]; }
    hsl_to_srgb([h, 1.0, 0.5]).map(|c| {
        if c == 1.0 { 1.0 - b } else if c == 0.0 { w } else { c * (1.0 - w - b) + w }
    })
}

pub(crate) fn srgb_to_hue([r, g, b]: Channels, hwb: bool) -> Channels {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let h = if d == 0.0 { f64::NAN } else if max == r { (g - b) / d }
        else if max == g { 2.0 + (b - r) / d } else { 4.0 + (r - g) / d };
    let h = (h * 60.0).rem_euclid(360.0);
    if hwb {
        if d.abs() <= 0.00001 + 1e-9 { return [f64::NAN, min, 1.0 - min]; }
        return [h, min, 1.0 - max];
    }
    let l = (min + max) / 2.0;
    if d.abs() <= 1e-6 && (l <= 1e-5 || l >= 1.0 - 1e-5) { return [f64::NAN, 0.0, l.clamp(0.0, 1.0)]; }
    let s = if l == 0.0 || l == 1.0 { 0.0 } else { (max - l) / l.min(1.0 - l) };
    if s.abs() <= 0.00001 + 1e-9 { return [f64::NAN, 0.0, l]; }
    if s < 0.0 { [(h + 180.0).rem_euclid(360.0), -s, l] } else { [h, s, l] }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Space { Srgb, Linear, D65, D50, Lab, Lch, Oklab, Oklch, Hsl, Hwb }

impl Space {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "srgb" => Self::Srgb, "srgb-linear" => Self::Linear, "xyz" | "xyz-d65" => Self::D65,
            "xyz-d50" => Self::D50, "lab" => Self::Lab, "lch" => Self::Lch,
            "oklab" => Self::Oklab, "oklch" => Self::Oklch, "hsl" => Self::Hsl, "hwb" => Self::Hwb,
            _ => return None,
        })
    }

    // CSS Color 4 analogous component categories, including R/X, G/Y, B/Z.
    fn components(self) -> [u8; 3] {
        match self {
            Self::Lab | Self::Oklab => *b"Lab",
            Self::Lch | Self::Oklch => *b"LCH",
            Self::Hsl => *b"HCL",
            Self::Hwb => *b"Hwk",
            _ => *b"RGB",
        }
    }
}

fn or_zero(c: f64) -> f64 { if c.is_nan() { 0.0 } else { c } }

// Keep extended-range channels until display. Missing components are zero for
// color space conversion, but must be carried forward during interpolation.
#[derive(Clone, Copy)]
pub(crate) struct ColorValue {
    pub(crate) space: Space,
    pub(crate) channels: Channels,
    pub(crate) missing: [bool; 3],
    pub(crate) alpha: f64,
}

impl From<Color> for ColorValue {
    fn from(c: Color) -> Self {
        Self { space: Space::Srgb, channels: [c.r, c.g, c.b].map(|v| f64::from(v) / 255.0), missing: [false; 3],
            alpha: f64::from(c.a) / 255.0 }
    }
}

impl ColorValue {
    /// CSS Color 4 §4.4.1. Allow for token rounding at the inclusive boundary.
    pub(crate) fn powerless_polar_hue(self) -> bool {
        let chroma = self.channels[1];
        match self.space {
            Space::Lch => chroma <= 0.0015 + 1e-9,
            Space::Oklch => chroma <= 0.000004 + 1e-12,
            _ => false,
        }
    }

    pub(crate) fn new(space: Space, channels: Channels, alpha: f64) -> Self {
        Self { space, channels: channels.map(or_zero), missing: channels.map(f64::is_nan), alpha }
    }

    pub(crate) fn coordinates(self, target: Space) -> Channels {
        use Space::*;
        if self.space == target { return self.channels; }
        let c = self.channels;
        let rgb = match self.space {
            Srgb => Some(c), Hsl => Some(hsl_to_srgb(c)), Hwb => Some(hwb_to_srgb(c)), _ => None,
        };
        if let Some(rgb) = rgb {
            match target {
                Srgb => return rgb,
                Linear => return rgb.map(linear),
                Hsl | Hwb => return srgb_to_hue(rgb, target == Hwb),
                _ => {}
            }
        }
        let xyz = match self.space {
            Srgb | Hsl | Hwb => transform(&LINEAR_TO_XYZ, rgb.unwrap().map(linear)),
            Linear => transform(&LINEAR_TO_XYZ, c),
            D65 => c, D50 => transform(&D50_TO_D65, c),
            Lab | Lch => transform(&D50_TO_D65, lab_to_d50(if self.space == Lch {
                if self.powerless_polar_hue() { [c[0], 0.0, 0.0] } else { cartesian(c) }
            } else { c })),
            Oklab | Oklch => oklab_to_xyz(if self.space == Oklch {
                if self.powerless_polar_hue() { [c[0], 0.0, 0.0] } else { cartesian(c) }
            } else { c }),
        };
        match target {
            D65 => xyz,
            D50 => transform(&D65_TO_D50, xyz),
            Lab | Lch => {
                let lab = d50_to_lab(transform(&D65_TO_D50, xyz));
                if target == Lab { lab } else { polar(lab, 0.0015) }
            }
            Oklab | Oklch => {
                let lab = xyz_to_oklab(xyz);
                if target == Oklab { lab } else { polar(lab, 0.000004) }
            }
            _ => {
                let lin = if self.space == Linear { c } else { transform(&XYZ_TO_LINEAR, xyz) };
                if target == Linear { return lin; }
                let rgb = lin.map(gamma);
                if target == Srgb { rgb } else { srgb_to_hue(rgb, target == Hwb) }
            }
        }
    }

    pub(crate) fn for_mix(self, target: Space) -> Channels {
        let mut channels = self.coordinates(target);
        if self.missing.contains(&true) {
            let from = self.space.components();
            let to = target.components();
            let remaining_missing = (0..3).all(|i| to.contains(&from[i]) || self.missing[i]);
            for (i, category) in to.iter().enumerate() {
                let missing = from.iter().position(|v| v == category)
                    .map_or(remaining_missing, |j| self.missing[j]);
                if missing { channels[i] = f64::NAN; }
            }
        }
        channels
    }
}

/// What a colour value resolves against: `currentcolor` and the used
/// colour scheme of `light-dark()`.
#[derive(Clone, Copy, Debug)]
pub struct ColorCtx {
    pub current: Color,
    pub dark_mode: bool,
}

/// Parses one colour component under `ctx`.
pub fn parse_color_ctx(c: &[Token], ctx: ColorCtx) -> Option<Color> {
    Some(crate::color_rcs::parse_parsed_color(c, ctx)?.rgba())
}

/// Parses one colour component. `current` is what `currentcolor` means here.
pub fn parse_color(c: &[Token], current: Color) -> Option<Color> {
    parse_color_ctx(c, ColorCtx { current, dark_mode: false })
}

#[derive(Clone, Copy)]
pub(crate) enum HueMethod { Shorter, Longer, Increasing, Decreasing }

impl HueMethod {
    pub(crate) fn interpolate(self, a: f64, b: f64, t: f64) -> f64 {
        let d = b - a;
        let delta = match self {
            Self::Shorter if d > 180.0 => d - 360.0,
            Self::Shorter if d < -180.0 => d + 360.0,
            Self::Longer if d > 0.0 && d < 180.0 => d - 360.0,
            Self::Longer if d > -180.0 && d <= 0.0 => d + 360.0,
            Self::Increasing if d < 0.0 => d + 360.0,
            Self::Decreasing if d > 0.0 => d - 360.0,
            _ => d,
        };
        (a + delta * t).rem_euclid(360.0)
    }
}

/// Parses a colour from CSS text (`currentcolor` is black).
pub fn parse_color_str(s: &str) -> Option<Color> {
    parse_color(only_component(&tokenize(s))?, Color::BLACK)
}

/// The entry of `name`, compared without case, in a table sorted by lowercase name.
fn lookup<T: Copy>(table: &[(&str, T)], name: &str) -> Option<T> {
    table.binary_search_by(|(n, _)| n.bytes().cmp(name.bytes().map(|b| b.to_ascii_lowercase()))).ok().map(|i| table[i].1)
}

pub(crate) fn is_system_color_name(lower: &str) -> bool {
    lookup(SYSTEM_COLORS, lower).is_some() || lookup(DEPRECATED_SYSTEM_COLORS, lower).is_some()
}

/// The index of a colour keyword (any ASCII case) among `NAMED_COLORS`, `SYSTEM_COLORS`,
/// `DEPRECATED_SYSTEM_COLORS` and `transparent`, in that order; `color_keyword` reverses it.
pub(crate) fn color_keyword_index(word: &str) -> Option<u16> {
    fn find<T>(table: &[(&str, T)], word: &str) -> Option<usize> {
        table.binary_search_by(|(n, _)| n.bytes().cmp(word.bytes().map(|b| b.to_ascii_lowercase()))).ok()
    }
    let (named, system) = (NAMED_COLORS.len(), NAMED_COLORS.len() + SYSTEM_COLORS.len());
    let index = find(NAMED_COLORS, word)
        .or_else(|| find(SYSTEM_COLORS, word).map(|i| named + i))
        .or_else(|| find(DEPRECATED_SYSTEM_COLORS, word).map(|i| system + i))
        .or_else(|| word.eq_ignore_ascii_case("transparent").then_some(system + DEPRECATED_SYSTEM_COLORS.len()))?;
    u16::try_from(index).ok()
}

/// The lowercase colour keyword at `index` of `color_keyword_index`.
pub(crate) fn color_keyword(index: u16) -> &'static str {
    let i = usize::from(index);
    let (named, system) = (NAMED_COLORS.len(), NAMED_COLORS.len() + SYSTEM_COLORS.len());
    if i < named {
        NAMED_COLORS[i].0
    } else if i < system {
        SYSTEM_COLORS[i - named].0
    } else {
        DEPRECATED_SYSTEM_COLORS.get(i - system).map_or("transparent", |(n, _)| *n)
    }
}

pub(crate) fn named_color_ctx(name: &str, dark_mode: bool) -> Option<Color> {
    let find_sys = |n: &str| lookup(SYSTEM_COLORS, n).map(|(light, dark)| if dark_mode { dark } else { light });
    if let Some(accent) = crate::values::unit_extras().accent {
        if name.eq_ignore_ascii_case("accentcolor") { return Some(accent); }
        if name.eq_ignore_ascii_case("accentcolortext") {
            // Keep the system's paired foreground for the system accent.
            let rgb = u32::from_be_bytes([0, accent.r, accent.g, accent.b]);
            if accent.a != 255 || Some(rgb) != find_sys("accentcolor") {
                return Some(crate::color_rcs::contrast_color(crate::color_rcs::ParsedColor::from_legacy_rgba(accent)));
            }
        }
    }
    let v = lookup(NAMED_COLORS, name)
        .or_else(|| find_sys(name))
        .or_else(|| find_sys(lookup(DEPRECATED_SYSTEM_COLORS, name)?))?;
    Some(Color::rgb((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

/// CSS Color 4 Appendix A: each deprecated system colour behaves as the system colour
/// beside it. Sorted by name.
const DEPRECATED_SYSTEM_COLORS: &[(&str, &str)] = &[
    ("activeborder", "buttonborder"),
    ("activecaption", "canvas"),
    ("appworkspace", "canvas"),
    ("background", "canvas"),
    ("buttonhighlight", "buttonface"),
    ("buttonshadow", "buttonface"),
    ("captiontext", "canvastext"),
    ("inactiveborder", "buttonborder"),
    ("inactivecaption", "canvas"),
    ("inactivecaptiontext", "graytext"),
    ("infobackground", "canvas"),
    ("infotext", "canvastext"),
    ("menu", "canvas"),
    ("menutext", "canvastext"),
    ("scrollbar", "canvas"),
    ("threeddarkshadow", "buttonborder"),
    ("threedface", "buttonface"),
    ("threedhighlight", "buttonborder"),
    ("threedlightshadow", "buttonborder"),
    ("threedshadow", "buttonborder"),
    ("window", "canvas"),
    ("windowframe", "buttonborder"),
    ("windowtext", "canvastext"),
];

/// CSS Color 4 system colours `(name, (light_rgb, dark_rgb))`, sorted by name.
const SYSTEM_COLORS: &[(&str, (u32, u32))] = &[
    ("accentcolor", (0x0075ff, 0x4d9eff)),
    ("accentcolortext", (0xffffff, 0x000000)),
    ("activetext", (0xff0000, 0xff6666)),
    ("buttonborder", (0x767676, 0x858585)),
    ("buttonface", (0xefefef, 0x3b3b3b)),
    ("buttontext", (0x000000, 0xffffff)),
    ("canvas", (0xffffff, 0x121212)),
    ("canvastext", (0x000000, 0xffffff)),
    ("field", (0xffffff, 0x1e1e1e)),
    ("fieldtext", (0x000000, 0xffffff)),
    ("graytext", (0x808080, 0xa0a0a0)),
    ("highlight", (0x3367d6, 0x4d9eff)),
    ("highlighttext", (0xffffff, 0x000000)),
    ("linktext", (0x0000ee, 0x9e9eff)),
    ("mark", (0xffff00, 0xb5a642)),
    ("marktext", (0x000000, 0x000000)),
    ("selecteditem", (0x3367d6, 0x4d9eff)),
    ("selecteditemtext", (0xffffff, 0x000000)),
    ("visitedtext", (0x551a8b, 0xd0adf0)),
];

/// The 148 CSS named colours, sorted by name.
pub const NAMED_COLORS: &[(&str, u32)] = &[
    ("aliceblue", 0xf0f8ff),
    ("antiquewhite", 0xfaebd7),
    ("aqua", 0x00ffff),
    ("aquamarine", 0x7fffd4),
    ("azure", 0xf0ffff),
    ("beige", 0xf5f5dc),
    ("bisque", 0xffe4c4),
    ("black", 0x000000),
    ("blanchedalmond", 0xffebcd),
    ("blue", 0x0000ff),
    ("blueviolet", 0x8a2be2),
    ("brown", 0xa52a2a),
    ("burlywood", 0xdeb887),
    ("cadetblue", 0x5f9ea0),
    ("chartreuse", 0x7fff00),
    ("chocolate", 0xd2691e),
    ("coral", 0xff7f50),
    ("cornflowerblue", 0x6495ed),
    ("cornsilk", 0xfff8dc),
    ("crimson", 0xdc143c),
    ("cyan", 0x00ffff),
    ("darkblue", 0x00008b),
    ("darkcyan", 0x008b8b),
    ("darkgoldenrod", 0xb8860b),
    ("darkgray", 0xa9a9a9),
    ("darkgreen", 0x006400),
    ("darkgrey", 0xa9a9a9),
    ("darkkhaki", 0xbdb76b),
    ("darkmagenta", 0x8b008b),
    ("darkolivegreen", 0x556b2f),
    ("darkorange", 0xff8c00),
    ("darkorchid", 0x9932cc),
    ("darkred", 0x8b0000),
    ("darksalmon", 0xe9967a),
    ("darkseagreen", 0x8fbc8f),
    ("darkslateblue", 0x483d8b),
    ("darkslategray", 0x2f4f4f),
    ("darkslategrey", 0x2f4f4f),
    ("darkturquoise", 0x00ced1),
    ("darkviolet", 0x9400d3),
    ("deeppink", 0xff1493),
    ("deepskyblue", 0x00bfff),
    ("dimgray", 0x696969),
    ("dimgrey", 0x696969),
    ("dodgerblue", 0x1e90ff),
    ("firebrick", 0xb22222),
    ("floralwhite", 0xfffaf0),
    ("forestgreen", 0x228b22),
    ("fuchsia", 0xff00ff),
    ("gainsboro", 0xdcdcdc),
    ("ghostwhite", 0xf8f8ff),
    ("gold", 0xffd700),
    ("goldenrod", 0xdaa520),
    ("gray", 0x808080),
    ("green", 0x008000),
    ("greenyellow", 0xadff2f),
    ("grey", 0x808080),
    ("honeydew", 0xf0fff0),
    ("hotpink", 0xff69b4),
    ("indianred", 0xcd5c5c),
    ("indigo", 0x4b0082),
    ("ivory", 0xfffff0),
    ("khaki", 0xf0e68c),
    ("lavender", 0xe6e6fa),
    ("lavenderblush", 0xfff0f5),
    ("lawngreen", 0x7cfc00),
    ("lemonchiffon", 0xfffacd),
    ("lightblue", 0xadd8e6),
    ("lightcoral", 0xf08080),
    ("lightcyan", 0xe0ffff),
    ("lightgoldenrodyellow", 0xfafad2),
    ("lightgray", 0xd3d3d3),
    ("lightgreen", 0x90ee90),
    ("lightgrey", 0xd3d3d3),
    ("lightpink", 0xffb6c1),
    ("lightsalmon", 0xffa07a),
    ("lightseagreen", 0x20b2aa),
    ("lightskyblue", 0x87cefa),
    ("lightslategray", 0x778899),
    ("lightslategrey", 0x778899),
    ("lightsteelblue", 0xb0c4de),
    ("lightyellow", 0xffffe0),
    ("lime", 0x00ff00),
    ("limegreen", 0x32cd32),
    ("linen", 0xfaf0e6),
    ("magenta", 0xff00ff),
    ("maroon", 0x800000),
    ("mediumaquamarine", 0x66cdaa),
    ("mediumblue", 0x0000cd),
    ("mediumorchid", 0xba55d3),
    ("mediumpurple", 0x9370db),
    ("mediumseagreen", 0x3cb371),
    ("mediumslateblue", 0x7b68ee),
    ("mediumspringgreen", 0x00fa9a),
    ("mediumturquoise", 0x48d1cc),
    ("mediumvioletred", 0xc71585),
    ("midnightblue", 0x191970),
    ("mintcream", 0xf5fffa),
    ("mistyrose", 0xffe4e1),
    ("moccasin", 0xffe4b5),
    ("navajowhite", 0xffdead),
    ("navy", 0x000080),
    ("oldlace", 0xfdf5e6),
    ("olive", 0x808000),
    ("olivedrab", 0x6b8e23),
    ("orange", 0xffa500),
    ("orangered", 0xff4500),
    ("orchid", 0xda70d6),
    ("palegoldenrod", 0xeee8aa),
    ("palegreen", 0x98fb98),
    ("paleturquoise", 0xafeeee),
    ("palevioletred", 0xdb7093),
    ("papayawhip", 0xffefd5),
    ("peachpuff", 0xffdab9),
    ("peru", 0xcd853f),
    ("pink", 0xffc0cb),
    ("plum", 0xdda0dd),
    ("powderblue", 0xb0e0e6),
    ("purple", 0x800080),
    ("rebeccapurple", 0x663399),
    ("red", 0xff0000),
    ("rosybrown", 0xbc8f8f),
    ("royalblue", 0x4169e1),
    ("saddlebrown", 0x8b4513),
    ("salmon", 0xfa8072),
    ("sandybrown", 0xf4a460),
    ("seagreen", 0x2e8b57),
    ("seashell", 0xfff5ee),
    ("sienna", 0xa0522d),
    ("silver", 0xc0c0c0),
    ("skyblue", 0x87ceeb),
    ("slateblue", 0x6a5acd),
    ("slategray", 0x708090),
    ("slategrey", 0x708090),
    ("snow", 0xfffafa),
    ("springgreen", 0x00ff7f),
    ("steelblue", 0x4682b4),
    ("tan", 0xd2b48c),
    ("teal", 0x008080),
    ("thistle", 0xd8bfd8),
    ("tomato", 0xff6347),
    ("turquoise", 0x40e0d0),
    ("violet", 0xee82ee),
    ("wheat", 0xf5deb3),
    ("white", 0xffffff),
    ("whitesmoke", 0xf5f5f5),
    ("yellow", 0xffff00),
    ("yellowgreen", 0x9acd32),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn near(css: &str, expected: Color) {
        let c = parse_color_str(css).unwrap_or_else(|| panic!("invalid color: {css}"));
        assert!(c.r.abs_diff(expected.r) <= 1 && c.g.abs_diff(expected.g) <= 1
            && c.b.abs_diff(expected.b) <= 1 && c.a == expected.a, "{css}: {c:?}, expected {expected:?}");
    }

    #[test]
    fn color_spaces_and_channel_types() {
        for (old, now) in DEPRECATED_SYSTEM_COLORS {
            assert_eq!(parse_color_str(&old.to_ascii_uppercase()), parse_color_str(now), "{old} is {now}");
            assert!(parse_color_str(now).is_some(), "{now} is a system colour");
        }
        assert!(DEPRECATED_SYSTEM_COLORS.is_sorted() && SYSTEM_COLORS.is_sorted(), "the tables are searched by name");
        let red = Color::rgb(255, 0, 0);
        for css in ["oklab(0.62796 0.22486 0.12585)", "oklch(62.8% 0.2577 29.23)",
            "lab(54.29 80.82 69.88)", "lch(54.29 106.84 40.85)", "color(display-p3 1 0 0)",
            "color(xyz 0.4124 0.2126 0.0193)", "color(xyz-d65 0.4124 0.2126 0.0193)",
            "color(xyz-d50 0.4361 0.2225 0.0139)", "oklch(62.8% 64.425% calc(29.23deg))",
            "lab(54.29% 64.656% 55.904%)", "lch(54.29% 71.227% 40.85)"] {
            near(css, red);
        }
        let green = Color::rgb(0, 128, 0);
        assert_eq!(parse_color_str("color(srgb none 50% none)"), Some(green));
        near("color(srgb-linear 0 0.2158 0)", green);
        near("color(a98-rgb 0.5 0.5 0.5)", Color::rgb(129, 129, 129));
        near("color(prophoto-rgb 0.5 0.5 0.5)", Color::rgb(146, 146, 146));
        near("color(rec2020 0.5 0.5 0.5)", Color::rgb(120, 120, 120));
        assert_eq!(parse_color_str("hsl(calc(60deg * 2) 100% 50% / 25%)"), Some(Color::rgba(0, 255, 0, 64)));
        assert_eq!(parse_color_str("rgb(calc(50%) 0 0)"), Some(Color::rgb(128, 0, 0)));
        for css in ["rgb(calc(0px) 0 0)", "rgb(calc(50% + 0px) 0 0)", "rgb(atan(1) 0 0)",
            "oklab(0.5, 0, 0)", "lab(50deg 20 30)", "oklch(0.5 0 10%)", "color(hsl 0 0 0)",
            "color(srgb 0 0 0 / 1rad)", "color(display-p3 1 2)"] {
            assert_eq!(parse_color_str(css), None, "{css}");
        }
    }

    #[test]
    fn relative_color_channels_keep_units_and_missing_values() {
        use crate::color_rcs::{parse_parsed_color, SerialSpace};
        let ctx = ColorCtx { current: Color::BLACK, dark_mode: false };
        let parse = |css: &str| parse_parsed_color(&tokenize(css), ctx).unwrap();
        for (css, space, expected) in [
            ("rgba(from red calc(r * 2) 25% 0)", SerialSpace::Srgb, [2.0, 0.25, 0.0]),
            ("color(from color(xyz .1 .2 .3) xyz z y x)", SerialSpace::XyzD65, [0.3, 0.2, 0.1]),
            ("lab(from red 25% 100% -100%)", SerialSpace::Lab, [25.0, 125.0, -125.0]),
            ("oklch(from red 125% 50% 1.5turn)", SerialSpace::Oklch, [1.0, 0.2, 180.0]),
        ] {
            let parsed = parse(css);
            assert_eq!(parsed.serial_space, space, "{css}");
            for (v, value) in parsed.serial_ch.into_iter().zip(expected) {
                assert!((v - value).abs() < 1e-6, "{css}: {v} vs {value}");
            }
        }
        let missing = parse("hsla(from red h s none / 50%)");
        assert_eq!(missing.serial_space, SerialSpace::Hsl);
        assert_eq!(missing.serial_missing, [false, false, true]);
        assert_eq!(missing.value.alpha, 0.5);
    }

    #[test]
    fn mix_weights_spaces_and_hue_paths() {
        let purple = Color::rgb(128, 0, 128);
        for css in ["color-mix(in srgb, red, blue)", "color-mix(in srgb, red 60%, blue 60%)",
            "color-mix(in srgb, red calc(50%), blue)"] {
            assert_eq!(parse_color_str(css), Some(purple), "{css}");
        }
        assert_eq!(parse_color_str("color-mix(in srgb, red 25%, blue 25%)"), Some(Color::rgba(128, 0, 128, 128)));
        assert_eq!(parse_color_str("color-mix(in srgb, red, blue 25%)"), Some(Color::rgb(191, 0, 64)));
        near("color-mix(in srgb, rgb(255 0 0 / .7) 25%, rgb(0 255 0 / .2))", Color::rgba(137, 118, 0, 83));
        near("color-mix(in oklab, green, transparent)", Color::rgba(0, 128, 0, 128));
        near("color-mix(in srgb-linear, red, blue)", Color::rgb(188, 0, 188));
        near("color-mix(in oklch, red, blue)", Color::rgb(186, 0, 194));
        let short = Color::rgb(255, 0, 255);
        let long = Color::rgb(0, 255, 0);
        for (method, c) in [("shorter", short), ("longer", long), ("increasing", long), ("decreasing", short)] {
            near(&format!("color-mix(in hsl {method} hue, red, blue)"), c);
            near(&format!("color-mix(in hwb {method} hue, red, blue)"), c);
        }
        near("color-mix(in srgb, rgb(none 0 0), red)", Color::rgb(255, 0, 0));
        near("color-mix(in srgb, color(display-p3 none 0 0), red)", Color::rgb(255, 0, 0));
        near("color-mix(in hsl, hsl(0 100% 50% / .25), hsl(240 100% 50% / .75))", Color::rgba(255, 0, 255, 128));
        near("color-mix(in srgb, rgb(calc(NaN) 0 0), red)", Color::rgb(128, 0, 0));
        near("color-mix(in hsl, white, blue)", Color::rgb(159, 159, 223));
        near("color-mix(in lch, red 100%, blue)", Color::rgb(255, 0, 0));
        near("color-mix(in lab, red, blue)", Color::rgb(193, 0, 136));
        for space in ["xyz", "xyz-d65", "xyz-d50"] {
            near(&format!("color-mix(in {space}, red, blue)"), Color::rgb(188, 0, 188));
        }
        for css in ["color-mix(in bogus, red, blue)", "color-mix(in srgb longer hue, red, blue)",
            "color-mix(in srgb, red -10%, blue)",
            "color-mix(in lab, red, blue 101%)", "color-mix(in lch fast hue, red, blue)"] {
            assert_eq!(parse_color_str(css), None, "{css}");
        }
    }

    #[test]
    fn nested_colors_keep_precision_context_and_depth() {
        let css = tokenize("color-mix(in srgb, light-dark(green, currentcolor), light-dark(green, blue))");
        for (dark_mode, expected) in [(false, Color::rgb(0, 128, 0)), (true, Color::rgb(128, 0, 128))] {
            let ctx = ColorCtx { current: Color::rgb(255, 0, 0), dark_mode };
            assert_eq!(parse_color_ctx(&css, ctx), Some(expected));
        }
        assert_eq!(parse_color_str("light-dark(green, bogus)"), None);
        near("color-mix(in srgb, color(srgb 2 0 0), black)", Color::rgb(255, 0, 0));
        let css = "color-mix(in srgb, color-mix(in srgb, black, #010101), black)";
        assert_eq!(parse_color_str(css), Some(Color::BLACK));
        let nest = |n| format!("{}red{}", "color-mix(in srgb, blue, ".repeat(n), ")".repeat(n));
        assert!(parse_color_str(&nest(16)).is_some());
        assert!(parse_color_str(&nest(17)).is_none());
    }
}
