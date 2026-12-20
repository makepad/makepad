//! CSS Color 5 `color-mix()` (2-stop, 1-stop, and variadic 3+-stop) and CSS Images 4
//! un-gamut-mapped gradient stop interpolation.
#![forbid(unsafe_code)]

use crate::color::{ColorArg, ColorCtx, ColorValue, HueMethod, Space};
use crate::color_rcs::{parse_full, ParsedColor, SerialSpace};
use crate::tokenizer::Token;
use makepad_web_types::BlendMode;
use crate::values::{comma_items, comp_ident, components, split_components};

/// The interpolation space can differ from the space used for serialization.
/// HSL and HWB normally serialize in sRGB. Extended RGB profiles have no core Space.
#[derive(Clone, Copy)]
pub(crate) struct InterpMethod {
    core: Option<Space>,
    serial: SerialSpace,
    hue: HueMethod,
}

enum Output { Gradient, ColorMix(f64) }

impl InterpMethod {
    pub(crate) const OKLAB: Self = Self {
        core: Some(Space::Oklab),
        serial: SerialSpace::Oklab,
        hue: HueMethod::Shorter,
    };

    /// Parse the components after "in". A gradient can continue after the method.
    pub(crate) fn parse(comps: &[&[Token]]) -> Option<(Self, usize)> {
        let space = comp_ident(comps.first()?)?.to_ascii_lowercase();
        let mut method = Self {
            core: Space::parse(&space),
            serial: SerialSpace::from_mix_space(&space)?,
            hue: HueMethod::Shorter,
        };
        if !method.is_polar() {
            return Some((method, 1));
        }
        let name = comps.get(1).and_then(|c| comp_ident(c)).map(str::to_ascii_lowercase);
        method.hue = match name.as_deref() {
            Some("shorter") => HueMethod::Shorter,
            Some("longer") => HueMethod::Longer,
            Some("increasing") => HueMethod::Increasing,
            Some("decreasing") => HueMethod::Decreasing,
            _ => return Some((method, 1)),
        };
        comp_ident(comps.get(2)?)?.eq_ignore_ascii_case("hue").then_some((method, 3))
    }

    pub(crate) fn css(self, default: &str) -> String {
        let space = match self.core {
            Some(Space::Hsl) => "hsl",
            Some(Space::Hwb) => "hwb",
            _ => self.serial.css_name(),
        };
        let hue = match self.hue {
            HueMethod::Shorter if space == default => return String::new(),
            HueMethod::Shorter => "",
            HueMethod::Longer => " longer hue",
            HueMethod::Increasing => " increasing hue",
            HueMethod::Decreasing => " decreasing hue",
        };
        format!("in {space}{hue}")
    }

    fn hue_index(self) -> Option<usize> {
        match self.core {
            Some(Space::Hsl | Space::Hwb) => Some(0),
            Some(Space::Lch | Space::Oklch) => Some(2),
            _ => None,
        }
    }

    pub(crate) fn is_polar(self) -> bool {
        self.hue_index().is_some()
    }

    pub(crate) fn is_srgb(self) -> bool {
        self.core == Some(Space::Srgb)
    }

    fn channels(self, color: ParsedColor) -> [f64; 3] {
        if let Some(core) = self.core {
            return color.value.for_mix(core);
        }
        let coords = self.serial.coords_of(color.value);
        std::array::from_fn(|i| {
            if color.serial_space == self.serial && color.serial_missing[i] { f64::NAN } else { coords[i] }
        })
    }

    pub(crate) fn pair(self, a: ParsedColor, b: ParsedColor) -> ColorPair {
        let alpha = fill_missing(a.value.alpha, b.value.alpha);
        let mut a = self.channels(a);
        let mut b = self.channels(b);
        for i in 0..3 {
            (a[i], b[i]) = fill_missing(a[i], b[i]);
        }
        ColorPair { method: self, a, b, alpha }
    }

    fn finish(self, channels: [f64; 3], alpha: f64, output: Output) -> ParsedColor {
        let alpha = match output {
            Output::ColorMix(scale) if !alpha.is_nan() => alpha * scale,
            _ => alpha,
        };
        let Some(core) = self.core else {
            return ParsedColor::from_space(self.serial, channels, alpha, false);
        };
        let value = ColorValue::new(core, channels, alpha);
        let serial_missing = channels.map(f64::is_nan);
        let mut serial_space = self.serial;
        let mut serial_ch = channels;
        if matches!(output, Output::ColorMix(_)) && matches!(core, Space::Hsl | Space::Hwb) {
            if serial_missing.contains(&true) || alpha.is_nan() {
                serial_space = if core == Space::Hsl { SerialSpace::Hsl } else { SerialSpace::Hwb };
            } else {
                serial_ch = value.coordinates(Space::Srgb);
            }
        }
        ParsedColor {
            value,
            serial_space,
            serial_ch: serial_ch.map(|v| if v.is_nan() { 0.0 } else { v }),
            serial_missing,
            is_legacy: false,
        }
    }
}

fn fill_missing(a: f64, b: f64) -> (f64, f64) {
    (if a.is_nan() { b } else { a }, if b.is_nan() { a } else { b })
}

/// Convert both stops once, even when a gradient needs many samples on the arc.
pub(crate) struct ColorPair {
    method: InterpMethod,
    a: [f64; 3],
    b: [f64; 3],
    alpha: (f64, f64),
}

impl ColorPair {
    pub(crate) fn sample(&self, t: f64) -> ParsedColor {
        self.mix(1.0 - t, t, Output::Gradient)
    }

    fn mix(&self, p: f64, q: f64, output: Output) -> ParsedColor {
        let (a, b) = self.alpha;
        let (ap, bq) = if a.is_nan() { (p, q) } else { (a * p, b * q) };
        let alpha = ap + bq;
        let hue = self.method.hue_index();
        let channels = std::array::from_fn(|i| {
            let (x, y) = (self.a[i], self.b[i]);
            if hue == Some(i) {
                if x.is_nan() { x } else { self.method.hue.interpolate(x, y, q) }
            } else if x.is_nan() || alpha == 0.0 {
                x * alpha
            } else {
                (ap * x + bq * y) / alpha
            }
        });
        self.method.finish(channels, if a.is_nan() { f64::NAN } else { alpha }, output)
    }

    /// True when the hue arc in LCH or Oklch exceeds 180 degrees.
    pub(crate) fn long_arc(&self) -> bool {
        if !matches!(self.method.core, Some(Space::Lch | Space::Oklch)) {
            return false;
        }
        let (h1, h2) = (self.a[2].rem_euclid(360.0), self.b[2].rem_euclid(360.0));
        match self.method.hue {
            HueMethod::Longer => true,
            HueMethod::Shorter => false,
            HueMethod::Increasing => (h2 - h1).rem_euclid(360.0) > 180.0,
            HueMethod::Decreasing => (h1 - h2).rem_euclid(360.0) > 180.0,
        }
    }
}

/// A color or palette mix allows an optional interpolation method, then stops
/// whose percentage can come before or after their value.
pub(crate) fn mix_items<T, W>(
    args: &[Token],
    percentage: impl Fn(&[Token]) -> Option<W>,
    item: impl Fn(&[Token], Option<W>) -> Option<T>,
) -> Option<(InterpMethod, Vec<T>)> {
    let mut parts = comma_items(args).peekable();
    let first = split_components(parts.peek()?);
    let method = if first.first().is_some_and(|c| crate::shorthand::ident_in(c, &["in"])) {
        let (method, len) = InterpMethod::parse(&first[1..])?;
        if len + 1 != first.len() { return None; }
        parts.next();
        method
    } else {
        InterpMethod::OKLAB
    };
    let mut items = Vec::new();
    for p in parts {
        let mut comps = components(p);
        let a = comps.next()?;
        let (value, weight) = match comps.next() {
            None => (a, None),
            Some(_) if comps.next().is_some() => return None,
            Some(b) => match percentage(b) {
                Some(w) => (a, Some(w)),
                None => (b, Some(percentage(a)?)),
            },
        };
        items.push(item(value, weight)?);
    }
    (!items.is_empty()).then_some((method, items))
}

pub(crate) fn parse_color_mix(
    args: &[Token],
    ctx: ColorCtx,
    current_origin: Option<ParsedColor>,
    depth: usize,
) -> Option<ParsedColor> {
    let pct_val = |p: &[Token]| -> Option<f64> {
        let is_fn = matches!(p, [Token::Function(_), ..]);
        let ColorArg::Percent(v) = ColorArg::of(p)? else { return None };
        if is_fn {
            Some(v.clamp(0.0, 100.0))
        } else {
            (0.0..=100.0).contains(&v).then_some(v)
        }
    };
    let (method, stops) = mix_items(args, pct_val, |color, weight| {
        Some((parse_full(color, ctx, current_origin, depth)?, weight))
    })?;
    if stops.len() == 1 {
        let (a, aw) = stops[0];
        let alpha_mul = (aw.unwrap_or(100.0) / 100.0).min(1.0);
        return Some(method.finish(method.channels(a), a.value.alpha, Output::ColorMix(alpha_mul)));
    }
    // 2-stop classic CSS Color 5 color-mix (handles polar hue methods & missing components exactly).
    if stops.len() == 2 {
        let (a, aw) = stops[0];
        let (b, bw) = stops[1];
        let aw = aw.unwrap_or_else(|| 100.0 - bw.unwrap_or(50.0));
        let bw = bw.unwrap_or(100.0 - aw);
        let sum = aw + bw;
        // Percentages summing to zero mix evenly with an alpha multiplier of zero.
        let (p, q) = if sum == 0.0 { (0.5, 0.5) } else { (aw / sum, bw / sum) };
        let alpha_mul = (sum / 100.0).min(1.0);
        return Some(method.pair(a, b).mix(p, q, Output::ColorMix(alpha_mul)));
    }

    // Variadic CSS Color 5 `color-mix()` (3+ items, rectangular spaces).
    let (weights, total_w) = crate::calc::mix_weights(&stops, |w| Some(*w))?;
    let n = stops.len();
    let alpha_mul = (total_w / 100.0).min(1.0);
    let mut sum_a = 0.0;
    let mut sum_ch = [0.0; 3];
    for (idx, ((col, _), w)) in stops.iter().zip(weights.iter()).enumerate() {
        // Pairwise sequential 50/50 fallback when all weights are 0%:
        // w_0 = 2^{-(n-1)}, w_k = 2^{-(n-k)} for k >= 1 (e.g. n=3 -> 0.25, 0.25, 0.5).
        let p = if total_w > 0.0 {
            *w / total_w
        } else if idx == 0 {
            0.5_f64.powi((n - 1) as i32)
        } else {
            0.5_f64.powi((n - idx) as i32)
        };
        let a = if col.value.alpha.is_nan() { 1.0 } else { col.value.alpha };
        let coords = method.serial.coords_of(col.value);
        sum_a += a * p;
        for i in 0..3 {
            sum_ch[i] += coords[i] * a * p;
        }
    }
    let ch = if sum_a == 0.0 { [0.0; 3] } else { sum_ch.map(|v| v / sum_a) };
    Some(ParsedColor::from_space(method.serial, ch, sum_a * alpha_mul, false))
}

/// Optional blend mode followed by the colors, topmost first.
pub(crate) fn layer_args(args: &[Token]) -> Option<(BlendMode, Vec<&[Token]>)> {
    let mut parts = comma_items(args).map(crate::shorthand::trim);
    let first = parts.next()?;
    let (mode, colors) = if let Some(mode) = crate::effects::parse_blend_mode(first) {
        (mode, parts.collect::<Vec<_>>())
    } else {
        (BlendMode::Normal, std::iter::once(first).chain(parts).collect())
    };
    (!colors.is_empty()).then_some((mode, colors))
}

pub(crate) fn parse_color_layers(
    args: &[Token], ctx: ColorCtx, origin: Option<ParsedColor>, depth: usize,
) -> Option<ParsedColor> {
    let (mode, colors) = layer_args(args)?;
    let mut layers = colors.into_iter().rev();
    let parse = |tokens: &[Token]| parse_full(crate::shorthand::single(tokens)?, ctx, origin, depth);
    let mut backdrop = parse(layers.next()?)?;
    for layer in layers {
        let source = parse(layer)?;
        // Blend in the sRGB compositing gamut. Missing stand-alone alpha is zero.
        let a = if source.value.alpha.is_nan() { 0.0 } else { source.value.alpha };
        let b = if backdrop.value.alpha.is_nan() { 0.0 } else { backdrop.value.alpha };
        let alpha = a + b * (1.0 - a);
        let cb = backdrop.value.coordinates(Space::Srgb).map(|v| v.clamp(0.0, 1.0));
        let cs = source.value.coordinates(Space::Srgb).map(|v| v.clamp(0.0, 1.0));
        let mixed = blend(mode, cb, cs);
        let rgb = std::array::from_fn(|i| if alpha == 0.0 { 0.0 } else {
            (a * ((1.0 - b) * cs[i] + b * mixed[i]) + b * (1.0 - a) * cb[i]) / alpha
        });
        backdrop = ParsedColor::from_space(SerialSpace::Srgb, rgb, alpha, false);
    }
    Some(backdrop)
}

fn lum([r, g, b]: [f64; 3]) -> f64 {
    0.3 * r + 0.59 * g + 0.11 * b
}

fn clip_color(c: [f64; 3]) -> [f64; 3] {
    let l = lum(c);
    let (n, x) = (c[0].min(c[1]).min(c[2]), c[0].max(c[1]).max(c[2]));
    c.map(|v| {
        let v = if n < 0.0 { l + (v - l) * l / (l - n) } else { v };
        if x > 1.0 { l + (v - l) * (1.0 - l) / (x - l) } else { v }
    })
}

fn set_lum(c: [f64; 3], l: f64) -> [f64; 3] {
    let d = l - lum(c);
    clip_color(c.map(|v| v + d))
}

fn sat(c: [f64; 3]) -> f64 {
    c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2])
}

/// `c` with its largest component at `s`, its smallest at zero and the middle one in proportion.
fn set_sat(c: [f64; 3], s: f64) -> [f64; 3] {
    let (n, x) = (c[0].min(c[1]).min(c[2]), c[0].max(c[1]).max(c[2]));
    if x <= n {
        return [0.0; 3];
    }
    c.map(|v| (v - n) * s / (x - n))
}

/// The blend of backdrop `cb` and source `cs`, as colours with components in `0..=1`.
fn blend(mode: BlendMode, cb: [f64; 3], cs: [f64; 3]) -> [f64; 3] {
    use BlendMode::*;
    let multiply = |b: f64, s: f64| b * s;
    let screen = |b: f64, s: f64| b + s - b * s;
    let hard_light = |b: f64, s: f64| if s <= 0.5 { multiply(b, 2.0 * s) } else { screen(b, 2.0 * s - 1.0) };
    let each = |f: &dyn Fn(f64, f64) -> f64| [f(cb[0], cs[0]), f(cb[1], cs[1]), f(cb[2], cs[2])];
    match mode {
        Normal => cs,
        Multiply => each(&multiply),
        Screen => each(&screen),
        Overlay => each(&|b, s| hard_light(s, b)),
        Darken => each(&f64::min),
        Lighten => each(&f64::max),
        ColorDodge => each(&|b, s| if b == 0.0 { 0.0 } else if s >= 1.0 { 1.0 } else { (b / (1.0 - s)).min(1.0) }),
        ColorBurn => each(&|b, s| if b >= 1.0 { 1.0 } else if s <= 0.0 { 0.0 } else { 1.0 - ((1.0 - b) / s).min(1.0) }),
        HardLight => each(&hard_light),
        SoftLight => each(&|b, s| {
            if s <= 0.5 {
                return b - (1.0 - 2.0 * s) * b * (1.0 - b);
            }
            let d = if b <= 0.25 { ((16.0 * b - 12.0) * b + 4.0) * b } else { b.sqrt() };
            b + (2.0 * s - 1.0) * (d - b)
        }),
        Difference => each(&|b, s| (b - s).abs()),
        Exclusion => each(&|b, s| b + s - 2.0 * b * s),
        Hue => set_lum(set_sat(cs, sat(cb)), lum(cb)),
        Saturation => set_lum(set_sat(cb, sat(cs)), lum(cb)),
        Color => set_lum(cs, lum(cb)),
        Luminosity => set_lum(cb, lum(cs)),
    }
}

#[cfg(test)]
mod tests {
    use crate::color::parse_color_str;
    use makepad_web_types::Color;

    #[test]
    fn color_mix_and_rcs_none_powerless_channels() {
        // Percentages summing to zero mix evenly with an alpha multiplier of zero.
        let zero = parse_color_str("color-mix(in srgb, red 0%, blue 0%)").expect("zero-sum mix is valid");
        assert_eq!((zero.r, zero.g, zero.b, zero.a), (128, 0, 128, 0));
        assert!(parse_color_str("color-mix(in oklch, teal calc(-10%), olive 0%)").is_some(), "clamped calc() sums to zero");
        // A missing (`none`) channel takes the other color's value.
        assert_eq!(parse_color_str("color-mix(in srgb, color(srgb none 0 0), blue)"), Some(Color::rgb(0, 0, 128)));
        // White's hue is powerless, so the mix keeps green's hue: hsl(120deg 50% 75%).
        let mix = parse_color_str("color-mix(in hsl, white, hsl(120deg 100% 50%))").unwrap();
        assert!(mix.r.abs_diff(159) <= 1 && mix.g.abs_diff(223) <= 1 && mix.b.abs_diff(159) <= 1, "{mix:?}");
        // Relative color syntax: `none` is a zero channel once resolved.
        assert_eq!(parse_color_str("rgb(from red none g b)"), Some(Color::rgb(0, 0, 0)));
    }
}
