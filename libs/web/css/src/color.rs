//! Colours: hex, named and system colours and the colour functions.

use crate::calc::{parse_angle, parse_calc, CalcUnit, CalcVal};
use crate::tokenizer::{tokenize, Token};
use crate::values::{comp_function, comp_ident, split_commas, split_components, LengthCtx};
use makepad_web_types::Color;

fn hex_digit(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

fn parse_hex(s: &str) -> Option<Color> {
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
enum ColorArg {
    Number(f32),
    Percent(f32),
    /// Degrees.
    Angle(f32),
    None,
}

impl ColorArg {
    fn of(c: &[Token]) -> Option<ColorArg> {
        Some(match c {
            [Token::Number { value, .. }] => ColorArg::Number(*value),
            [Token::Percentage(v)] => ColorArg::Percent(*v),
            [Token::Dimension { .. }] => ColorArg::Angle(parse_angle(c)?),
            [Token::Ident(n)] if n.eq_ignore_ascii_case("none") => ColorArg::None,
            [Token::Function(_), ..] => match parse_calc(c, &LengthCtx::default())? {
                CalcVal::Lin { val, unit: CalcUnit::Number, .. } => ColorArg::Number(val),
                CalcVal::Lin { pct, unit: CalcUnit::Percent, .. } => ColorArg::Percent(pct),
                CalcVal::Lin { val, unit: CalcUnit::Angle, .. } => ColorArg::Angle(val),
                _ => return None,
            },
            _ => return None,
        })
    }

    fn value(self) -> f64 {
        match self {
            ColorArg::Number(v) | ColorArg::Percent(v) | ColorArg::Angle(v) => or_zero(f64::from(v)),
            ColorArg::None => f64::NAN,
        }
    }

    fn scaled(self, percent_base: f64) -> f64 {
        match self {
            Self::Percent(_) => self.value() * percent_base / 100.0,
            _ => self.value(),
        }
    }
}

/// The three channels and alpha of a colour function (CSS Color 4 §5):
/// the legacy comma form (`legacy` names its channel types) or the modern
/// space form with an optional `/ alpha`.
fn color_args(args: &[Token], name: &str) -> Option<([ColorArg; 3], Option<ColorArg>)> {
    use ColorArg as A;
    let parts = split_commas(args);
    let (comps, alpha, legacy): (Vec<&[Token]>, Option<&[Token]>, bool) = if parts.len() > 1 {
        if !(3..=4).contains(&parts.len()) || !matches!(name, "rgb" | "rgba" | "hsl" | "hsla") {
            return None;
        }
        let mut one = Vec::new();
        for p in &parts {
            match split_components(p).as_slice() {
                [c] => one.push(*c),
                _ => return None,
            }
        }
        let alpha = one.get(3).copied();
        one.truncate(3);
        (one, alpha, true)
    } else {
        match split_components(args).as_slice() {
            [a, b, c] => (vec![*a, *b, *c], None, false),
            [a, b, c, [Token::Delim('/')], al] => (vec![*a, *b, *c], Some(*al), false),
            _ => return None,
        }
    };
    let mut ch = [A::None; 3];
    for (slot, c) in ch.iter_mut().zip(&comps) {
        *slot = A::of(c)?;
    }
    let alpha = alpha.map(A::of).map_or(Some(None), |a| a.map(Some))?;
    let hue_ok = |a: A| matches!(a, A::Number(_) | A::Angle(_)) || (!legacy && a == A::None);
    let ok = |a: A, num: bool, pct: bool| match a {
        A::Number(_) => num,
        A::Percent(_) => pct,
        A::Angle(_) => false,
        A::None => !legacy,
    };
    let valid = match name {
        "rgb" | "rgba" if legacy => {
            let pct = matches!(ch[0], A::Percent(_));
            ch.iter().all(|a| ok(*a, !pct, pct))
        }
        "rgb" | "rgba" => ch.iter().all(|a| ok(*a, true, true)),
        "hsl" | "hsla" | "hwb" => hue_ok(ch[0]) && ch[1..].iter().all(|a| ok(*a, !legacy, true)),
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
const P3_TO_XYZ: Matrix = [
    [608311.0/1250200.0, 189793.0/714400.0, 198249.0/1000160.0],
    [35783.0/156275.0, 247089.0/357200.0, 198249.0/2500400.0],
    [0.0, 32229.0/714400.0, 5220557.0/5000800.0],
];
const A98_TO_XYZ: Matrix = [
    [573536.0/994567.0, 263643.0/1420810.0, 187206.0/994567.0],
    [591459.0/1989134.0, 6239551.0/9945670.0, 374412.0/4972835.0],
    [53769.0/1989134.0, 351524.0/4972835.0, 4929758.0/4972835.0],
];
const PROPHOTO_TO_D50: Matrix = [
    [0.7977666449006423, 0.13518129740053308, 0.03134773412839220],
    [0.2880748288194013, 0.711835234241873, 0.00008993693872564],
    [0.0, 0.0, 0.8251046025104602],
];
const REC2020_TO_XYZ: Matrix = [
    [63426534.0/99577255.0, 20160776.0/139408157.0, 47086771.0/278816314.0],
    [26158966.0/99577255.0, 472592308.0/697040785.0, 8267143.0/139408157.0],
    [0.0, 19567812.0/697040785.0, 295819943.0/278816314.0],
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

fn hsl_to_srgb([h, s, l]: Channels) -> Channels {
    let a = s * l.min(1.0 - l);
    [0.0, 8.0, 4.0].map(|n| {
        let k = (n + h / 30.0).rem_euclid(12.0);
        l - a * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0)
    })
}

fn hwb_to_srgb([h, w, b]: Channels) -> Channels {
    if w + b >= 1.0 { return [w / (w + b); 3]; }
    hsl_to_srgb([h, 1.0, 0.5]).map(|c| c * (1.0 - w - b) + w)
}

fn srgb_to_hue([r, g, b]: Channels, hwb: bool) -> Channels {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let h = if d == 0.0 { f64::NAN } else if max == r { (g - b) / d }
        else if max == g { 2.0 + (b - r) / d } else { 4.0 + (r - g) / d };
    let h = (h * 60.0).rem_euclid(360.0);
    if hwb {
        if d.abs() <= 0.00001 { return [f64::NAN, min, 1.0 - min]; }
        return [h, min, 1.0 - max];
    }
    let l = (min + max) / 2.0;
    let s = if l == 0.0 || l == 1.0 { 0.0 } else { (max - l) / l.min(1.0 - l) };
    if s.abs() <= 0.00001 { return [f64::NAN, 0.0, l]; }
    if s < 0.0 { [(h + 180.0).rem_euclid(360.0), -s, l] } else { [h, s, l] }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Space { Srgb, Linear, D65, D50, Lab, Lch, Oklab, Oklch, Hsl, Hwb }

impl Space {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "srgb" => Self::Srgb, "srgb-linear" => Self::Linear, "xyz" | "xyz-d65" => Self::D65,
            "xyz-d50" => Self::D50, "lab" => Self::Lab, "lch" => Self::Lch,
            "oklab" => Self::Oklab, "oklch" => Self::Oklch, "hsl" => Self::Hsl, "hwb" => Self::Hwb,
            _ => return None,
        })
    }

    fn hue_index(self) -> Option<usize> {
        match self { Self::Lch | Self::Oklch => Some(2), Self::Hsl | Self::Hwb => Some(0), _ => None }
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
struct ColorValue {
    space: Space,
    channels: Channels,
    missing: [bool; 3],
    alpha: f64,
}

impl From<Color> for ColorValue {
    fn from(c: Color) -> Self {
        Self { space: Space::Srgb, channels: [c.r, c.g, c.b].map(|v| f64::from(v) / 255.0), missing: [false; 3],
            alpha: f64::from(c.a) / 255.0 }
    }
}

impl ColorValue {
    fn new(space: Space, channels: Channels, alpha: f64) -> Self {
        Self { space, channels: channels.map(or_zero), missing: channels.map(f64::is_nan), alpha }
    }

    fn coordinates(self, target: Space) -> Channels {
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
            Lab | Lch => transform(&D50_TO_D65, lab_to_d50(if self.space == Lch { cartesian(c) } else { c })),
            Oklab | Oklch => oklab_to_xyz(if self.space == Oklch { cartesian(c) } else { c }),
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

    fn for_mix(self, target: Space) -> Channels {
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

    fn rgba(self) -> Color {
        let byte = |v: f64| (or_zero(v).clamp(0.0, 1.0) * 255.0).round() as u8;
        let [r, g, b] = self.coordinates(Space::Srgb).map(byte);
        Color::rgba(r, g, b, byte(self.alpha))
    }
}

fn profile(name: &str, channels: Channels, alpha: f64) -> Option<ColorValue> {
    use Space::*;
    let c = channels.map(or_zero);
    let (space, converted) = match name {
        "srgb" => (Srgb, channels), "srgb-linear" => (Linear, channels),
        "xyz" | "xyz-d65" => (D65, channels), "xyz-d50" => (D50, channels),
        "display-p3" => (D65, transform(&P3_TO_XYZ, c.map(linear))),
        "a98-rgb" => (D65, transform(&A98_TO_XYZ, c.map(|v| v.abs().powf(563.0 / 256.0).copysign(v)))),
        "prophoto-rgb" => (D50, transform(&PROPHOTO_TO_D50, c.map(|v| {
            if v.abs() <= 1.0 / 32.0 { v / 16.0 } else { v.abs().powf(1.8).copysign(v) }
        }))),
        "rec2020" => (D65, transform(&REC2020_TO_XYZ, c.map(|v| v.abs().powf(2.4).copysign(v)))),
        _ => return None,
    };
    Some(ColorValue { space, channels: converted.map(or_zero), missing: channels.map(f64::is_nan), alpha })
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
    Some(parse_value(c, ctx, 0)?.rgba())
}

/// Parses one colour component. `current` is what `currentcolor` means here.
pub fn parse_color(c: &[Token], current: Color) -> Option<Color> {
    parse_color_ctx(c, ColorCtx { current, dark_mode: false })
}

const MAX_COLOR_DEPTH: usize = 16;

fn parse_value(c: &[Token], ctx: ColorCtx, depth: usize) -> Option<ColorValue> {
    match c {
        [Token::Hash { value, .. }] => parse_hex(value).map(ColorValue::from),
        [Token::Ident(name)] => {
            let color = if name.eq_ignore_ascii_case("transparent") { Color::TRANSPARENT }
                else if name.eq_ignore_ascii_case("currentcolor") { ctx.current }
                else { named_color(name)? };
            Some(color.into())
        }
        [Token::Function(_), ..] => {
            let (name, args) = comp_function(c)?;
            match name.to_ascii_lowercase().as_str() {
                "light-dark" if depth < MAX_COLOR_DEPTH => {
                    let parts = split_commas(args);
                    let [first, second] = parts.as_slice() else { return None };
                    let one = |p| match split_components(p).as_slice() {
                        [c] => parse_value(c, ctx, depth + 1), _ => None,
                    };
                    let (light, dark) = (one(first)?, one(second)?);
                    Some(if ctx.dark_mode { dark } else { light })
                }
                "color-mix" if depth < MAX_COLOR_DEPTH => color_mix(args, ctx, depth + 1),
                "light-dark" | "color-mix" => None,
                name => absolute_color(name, args),
            }
        }
        _ => None,
    }
}

fn absolute_color(name: &str, args: &[Token]) -> Option<ColorValue> {
    use Space::*;
    let (profile_name, args) = if name == "color" {
        let start = args.iter().position(|t| *t != Token::Whitespace)?;
        let Token::Ident(id) = &args[start] else { return None };
        (Some(id), &args[start + 1..])
    } else { (None, args) };
    let (ch, alpha) = color_args(args, name)?;
    let alpha = alpha.map_or(1.0, |v| v.scaled(1.0).clamp(0.0, 1.0));
    if let Some(id) = profile_name {
        return profile(&id.to_ascii_lowercase(), ch.map(|v| v.scaled(1.0)), alpha);
    }
    let [x, y, z] = ch;
    let (space, channels) = match name {
        "rgb" | "rgba" => (Srgb, ch.map(|v| (v.scaled(255.0) / 255.0).clamp(0.0, 1.0))),
        "hsl" | "hsla" | "hwb" => {
            let unit = |v: ColorArg| (v.value() / 100.0).clamp(0.0, 1.0);
            (if name == "hwb" { Hwb } else { Hsl }, [x.value().rem_euclid(360.0), unit(y), unit(z)])
        }
        "lab" | "lch" | "oklab" | "oklch" => {
            let space = Space::parse(name)?;
            let ok = matches!(space, Oklab | Oklch);
            let max_l = if ok { 1.0 } else { 100.0 };
            let l = x.scaled(max_l).clamp(0.0, max_l);
            let channels = if space.hue_index().is_some() {
                let c = y.scaled(if ok { 0.4 } else { 150.0 });
                [l, if c < 0.0 { 0.0 } else { c }, z.value().rem_euclid(360.0)]
            } else {
                let magnitude = if ok { 0.4 } else { 125.0 };
                [l, y.scaled(magnitude), z.scaled(magnitude)]
            };
            (space, channels)
        }
        _ => return None,
    };
    Some(ColorValue::new(space, channels, alpha))
}

#[derive(Clone, Copy)]
enum HueMethod { Shorter, Longer, Increasing, Decreasing }

impl HueMethod {
    fn interpolate(self, a: f64, b: f64, t: f64) -> f64 {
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

fn mix_stop(tokens: &[Token], ctx: ColorCtx, depth: usize) -> Option<(ColorValue, Option<f64>)> {
    let components = split_components(tokens);
    let (c, weight) = match components.as_slice() {
        [c] => (c, None),
        [c, p] => {
            let ColorArg::Percent(p) = ColorArg::of(p)? else { return None };
            if !(0.0..=100.0).contains(&p) { return None; }
            (c, Some(f64::from(p)))
        }
        _ => return None,
    };
    Some((parse_value(c, ctx, depth)?, weight))
}

fn color_mix(args: &[Token], ctx: ColorCtx, depth: usize) -> Option<ColorValue> {
    let parts = split_commas(args);
    let [method, first, second] = parts.as_slice() else { return None };
    let method = split_components(method);
    let [in_kw, name, hue_method @ ..] = method.as_slice() else { return None };
    if !comp_ident(in_kw)?.eq_ignore_ascii_case("in") { return None; }
    let space = Space::parse(&comp_ident(name)?.to_ascii_lowercase())?;
    let hue = space.hue_index();
    let method = match hue_method {
        [] => HueMethod::Shorter,
        [m, h] if hue.is_some() && comp_ident(h)?.eq_ignore_ascii_case("hue") => {
            match comp_ident(m)?.to_ascii_lowercase().as_str() {
                "shorter" => HueMethod::Shorter, "longer" => HueMethod::Longer,
                "increasing" => HueMethod::Increasing, "decreasing" => HueMethod::Decreasing,
                _ => return None,
            }
        }
        _ => return None,
    };
    let (a, aw) = mix_stop(first, ctx, depth)?;
    let (b, bw) = mix_stop(second, ctx, depth)?;
    let aw = aw.unwrap_or_else(|| 100.0 - bw.unwrap_or(50.0));
    let bw = bw.unwrap_or(100.0 - aw);
    let sum = aw + bw;
    if sum == 0.0 { return None; }
    let (p, q) = (aw / sum, bw / sum);
    let fill_missing = |x: f64, y: f64| if x.is_nan() { y } else { x };
    let alpha_a = fill_missing(a.alpha, b.alpha);
    let alpha_b = fill_missing(b.alpha, a.alpha);
    // If both alphas are missing, interpolate the channels as opaque and carry
    // the missing alpha through to the next enclosing mix.
    let (ap, bq) = if alpha_a.is_nan() { (p, q) } else { (alpha_a * p, alpha_b * q) };
    let alpha = ap + bq;
    let (a, b) = (a.for_mix(space), b.for_mix(space));
    let channels = std::array::from_fn(|i| {
        let x = fill_missing(a[i], b[i]);
        let y = fill_missing(b[i], a[i]);
        if hue == Some(i) { method.interpolate(x, y, q) }
        else if x.is_nan() || alpha == 0.0 { x * alpha }
        else { (ap * x + bq * y) / alpha }
    });
    let alpha = if alpha_a.is_nan() { f64::NAN } else { alpha * (sum / 100.0).min(1.0) };
    Some(ColorValue::new(space, channels, alpha))
}

/// Parses a colour from CSS text (`currentcolor` is black).
pub fn parse_color_str(s: &str) -> Option<Color> {
    let tokens = tokenize(s);
    let comps = split_components(&tokens);
    match comps.as_slice() {
        [one] => parse_color(one, Color::BLACK),
        _ => None,
    }
}

/// The entry of `name`, compared without case, in a table sorted by lowercase name.
fn lookup<T: Copy>(table: &[(&str, T)], name: &str) -> Option<T> {
    table.binary_search_by(|(n, _)| n.bytes().cmp(name.bytes().map(|b| b.to_ascii_lowercase()))).ok().map(|i| table[i].1)
}

fn named_color(name: &str) -> Option<Color> {
    let find = |name: &str| lookup(NAMED_COLORS, name).or_else(|| lookup(SYSTEM_COLORS, name));
    let v = find(name).or_else(|| find(lookup(DEPRECATED_SYSTEM_COLORS, name)?))?;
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

/// CSS system colours, light scheme, sorted by name.
const SYSTEM_COLORS: &[(&str, u32)] = &[
    ("activetext", 0xff0000),
    ("buttonborder", 0x767676),
    ("buttonface", 0xefefef),
    ("buttontext", 0x000000),
    ("canvas", 0xffffff),
    ("canvastext", 0x000000),
    ("field", 0xffffff),
    ("fieldtext", 0x000000),
    ("graytext", 0x808080),
    ("highlight", 0x3367d6),
    ("highlighttext", 0xffffff),
    ("linktext", 0x0000ee),
    ("visitedtext", 0x551a8b),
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
            "color-mix(in srgb, red -10%, blue)", "color-mix(in lab, red, blue 101%)",
            "color-mix(in lab, red 0%, blue 0%)", "color-mix(in lch fast hue, red, blue)"] {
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
        assert!(parse_color_str(&nest(MAX_COLOR_DEPTH)).is_some());
        assert!(parse_color_str(&nest(MAX_COLOR_DEPTH + 1)).is_none());
    }
}
