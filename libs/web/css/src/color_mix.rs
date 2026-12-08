//! CSS Color 5 `color-mix()` (2-stop, 1-stop, and variadic 3+-stop) and CSS Images 4
//! un-gamut-mapped gradient stop interpolation.
#![forbid(unsafe_code)]

use crate::color::{ColorArg, ColorCtx, ColorValue, HueMethod, Space};
use crate::color_rcs::{parse_full, ParsedColor, SerialSpace};
use crate::tokenizer::Token;
use makepad_web_types::BlendMode;
use crate::values::{comp_ident, split_commas, split_components};

fn parse_mix_stop(
    tokens: &[Token],
    ctx: ColorCtx,
    current_origin: Option<ParsedColor>,
    depth: usize,
) -> Option<(ParsedColor, Option<f64>)> {
    let comps = split_components(tokens);
    let pct_val = |p: &[Token]| -> Option<f64> {
        let is_fn = matches!(p, [Token::Function(_), ..]);
        let ColorArg::Percent(v) = ColorArg::of(p)? else { return None };
        if is_fn {
            Some(v.clamp(0.0, 100.0))
        } else {
            (0.0..=100.0).contains(&v).then_some(v)
        }
    };
    let (c, weight) = match comps.as_slice() {
        [c] => (*c, None),
        [a, b] => {
            if let Some(w) = pct_val(b) {
                (*a, Some(w))
            } else if let Some(w) = pct_val(a) {
                (*b, Some(w))
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some((parse_full(c, ctx, current_origin, depth)?, weight))
}

fn finish_core_mix(core_space: Space, serial_space: SerialSpace, channels: [f64; 3], final_alpha: f64) -> ParsedColor {
    let val = ColorValue::new(core_space, channels, final_alpha);
    let keep_polar = matches!(core_space, Space::Hsl | Space::Hwb)
        && (channels.iter().any(|v| v.is_nan()) || final_alpha.is_nan());
    if keep_polar {
        let sp = if core_space == Space::Hsl { SerialSpace::Hsl } else { SerialSpace::Hwb };
        return ParsedColor {
            value: val,
            serial_space: sp,
            serial_ch: channels.map(|v| if v.is_nan() { 0.0 } else { v }),
            serial_missing: channels.map(f64::is_nan),
            is_legacy: false,
        };
    }
    let ser_ch = if matches!(core_space, Space::Hsl | Space::Hwb) {
        val.coordinates(Space::Srgb)
    } else {
        channels
    };
    let ser_miss = if matches!(core_space, Space::Hsl | Space::Hwb) {
        [false; 3]
    } else {
        channels.map(f64::is_nan)
    };
    ParsedColor {
        value: val,
        serial_space,
        serial_ch: ser_ch.map(|v| if v.is_nan() { 0.0 } else { v }),
        serial_missing: ser_miss,
        is_legacy: false,
    }
}

pub(crate) fn parse_color_mix(
    args: &[Token],
    ctx: ColorCtx,
    current_origin: Option<ParsedColor>,
    depth: usize,
) -> Option<ParsedColor> {
    let parts = split_commas(args);
    if parts.is_empty() {
        return None;
    }
    let first_comps = split_components(parts[0]);
    let has_in = first_comps.first().is_some_and(|w| comp_ident(w).is_some_and(|s| s.eq_ignore_ascii_case("in")));
    let (space_name, serial_space, polar_hue_idx, hue_mode, stop_parts) = if has_in {
        if parts.len() < 2 {
            return None;
        }
        let [_, name, hue_method @ ..] = first_comps.as_slice() else { return None };
        let space_name = comp_ident(name)?.to_ascii_lowercase();
        let serial_space = SerialSpace::from_mix_space(&space_name)?;
        let polar_hue_idx: Option<usize> = match space_name.as_str() {
            "hsl" | "hwb" => Some(0),
            "lch" | "oklch" => Some(2),
            _ => None,
        };
        let hue_mode = match hue_method {
            [] => HueMethod::Shorter,
            [m, h] if polar_hue_idx.is_some() && comp_ident(h)?.eq_ignore_ascii_case("hue") => {
                match comp_ident(m)?.to_ascii_lowercase().as_str() {
                    "shorter" => HueMethod::Shorter,
                    "longer" => HueMethod::Longer,
                    "increasing" => HueMethod::Increasing,
                    "decreasing" => HueMethod::Decreasing,
                    _ => return None,
                }
            }
            _ => return None,
        };
        (space_name, serial_space, polar_hue_idx, hue_mode, &parts[1..])
    } else {
        ("oklab".to_owned(), SerialSpace::Oklab, None, HueMethod::Shorter, parts.as_slice())
    };
    let mut stops = Vec::with_capacity(stop_parts.len());
    for p in stop_parts {
        stops.push(parse_mix_stop(p, ctx, current_origin, depth)?);
    }
    if stops.len() == 1 {
        let (a, aw) = stops[0];
        let alpha_mul = (aw.unwrap_or(100.0) / 100.0).min(1.0);
        let final_alpha = if a.value.alpha.is_nan() { f64::NAN } else { a.value.alpha * alpha_mul };
        if let Some(core_space) = Space::parse(&space_name) {
            let channels = a.value.for_mix(core_space);
            return Some(finish_core_mix(core_space, serial_space, channels, final_alpha));
        }
        let ac = serial_space.coords_of(a.value);
        let channels = std::array::from_fn(|i| {
            if a.serial_space == serial_space && a.serial_missing[i] { f64::NAN } else { ac[i] }
        });
        return Some(ParsedColor::from_space(serial_space, channels, final_alpha, false));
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
        if let Some(core_space) = Space::parse(&space_name) {
            let fill = |x: f64, y: f64| if x.is_nan() { y } else { x };
            let alpha_a = fill(a.value.alpha, b.value.alpha);
            let alpha_b = fill(b.value.alpha, a.value.alpha);
            let (ap, bq) = if alpha_a.is_nan() { (p, q) } else { (alpha_a * p, alpha_b * q) };
            let alpha = ap + bq;
            let (ac, bc) = (a.value.for_mix(core_space), b.value.for_mix(core_space));
            let channels = std::array::from_fn(|i| {
                let x = fill(ac[i], bc[i]);
                let y = fill(bc[i], ac[i]);
                if polar_hue_idx == Some(i) {
                    if x.is_nan() { x } else { hue_mode.interpolate(x, y, q) }
                } else if x.is_nan() || alpha == 0.0 {
                    x * alpha
                } else {
                    (ap * x + bq * y) / alpha
                }
            });
            let final_alpha = if alpha_a.is_nan() { f64::NAN } else { alpha * alpha_mul };
            return Some(finish_core_mix(core_space, serial_space, channels, final_alpha));
        }
        // Extended rectangular spaces: display-p3, display-p3-linear, a98-rgb, prophoto-rgb, rec2020.
        let ac = serial_space.coords_of(a.value);
        let bc = serial_space.coords_of(b.value);
        let fill = |x: f64, y: f64| if x.is_nan() { y } else { x };
        let alpha_a = fill(a.value.alpha, b.value.alpha);
        let alpha_b = fill(b.value.alpha, a.value.alpha);
        let (ap, bq) = if alpha_a.is_nan() { (p, q) } else { (alpha_a * p, alpha_b * q) };
        let alpha = ap + bq;
        let channels = std::array::from_fn(|i| {
            let x = if a.serial_space == serial_space && a.serial_missing[i] { f64::NAN } else { ac[i] };
            let y = if b.serial_space == serial_space && b.serial_missing[i] { f64::NAN } else { bc[i] };
            let x = fill(x, y);
            let y = fill(y, x);
            if x.is_nan() || alpha == 0.0 { x * alpha } else { (ap * x + bq * y) / alpha }
        });
        let final_alpha = if alpha_a.is_nan() { f64::NAN } else { alpha * alpha_mul };
        return Some(ParsedColor::from_space(serial_space, channels, final_alpha, false));
    }

    // Variadic CSS Color 5 `color-mix()` (3+ items, rectangular spaces).
    let explicit_sum: f64 = stops.iter().filter_map(|(_, w)| *w).sum();
    let missing_cnt = stops.iter().filter(|(_, w)| w.is_none()).count();
    let default_w = if missing_cnt > 0 { ((100.0 - explicit_sum).max(0.0)) / missing_cnt as f64 } else { 0.0 };
    let weights: Vec<f64> = stops.iter().map(|(_, w)| w.unwrap_or(default_w)).collect();
    let total_w: f64 = weights.iter().sum();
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
        let coords = serial_space.coords_of(col.value);
        sum_a += a * p;
        for i in 0..3 {
            sum_ch[i] += coords[i] * a * p;
        }
    }
    let ch = if sum_a == 0.0 { [0.0; 3] } else { sum_ch.map(|v| v / sum_a) };
    Some(ParsedColor::from_space(serial_space, ch, sum_a * alpha_mul, false))
}

/// Interpolates two un-gamut-mapped `ParsedColor`s in `space` (and optional polar `hue` method)
/// at `t` in `[0, 1]` for CSS Images 4 gradients. Preserves wide-gamut & missing channels until
/// final sRGB display mapping.
pub(crate) fn mix_parsed_in_space(
    a: ParsedColor,
    b: ParsedColor,
    space: &str,
    hue: Option<&str>,
    t: f64,
) -> Option<ParsedColor> {
    let serial_space = SerialSpace::from_mix_space(space)?;
    let (p, q) = (1.0 - t, t);
    let polar_hue_idx: Option<usize> = match space {
        "hsl" | "hwb" => Some(0),
        "lch" | "oklch" => Some(2),
        _ => None,
    };
    let hue_mode = match hue {
        None | Some("shorter") => HueMethod::Shorter,
        Some("longer") => HueMethod::Longer,
        Some("increasing") => HueMethod::Increasing,
        Some("decreasing") => HueMethod::Decreasing,
        _ => return None,
    };
    let fill = |x: f64, y: f64| if x.is_nan() { y } else { x };
    let alpha_a = fill(a.value.alpha, b.value.alpha);
    let alpha_b = fill(b.value.alpha, a.value.alpha);
    let (ap, bq) = if alpha_a.is_nan() { (p, q) } else { (alpha_a * p, alpha_b * q) };
    let alpha = ap + bq;
    let final_alpha = if alpha_a.is_nan() { f64::NAN } else { alpha };
    if let Some(core_space) = Space::parse(space) {
        let (ac, bc) = (a.value.for_mix(core_space), b.value.for_mix(core_space));
        let channels = std::array::from_fn(|i| {
            let x = fill(ac[i], bc[i]);
            let y = fill(bc[i], ac[i]);
            if polar_hue_idx == Some(i) {
                if x.is_nan() { x } else { hue_mode.interpolate(x, y, q) }
            } else if x.is_nan() || alpha == 0.0 {
                x * alpha
            } else {
                (ap * x + bq * y) / alpha
            }
        });
        let val = ColorValue::new(core_space, channels, final_alpha);
        return Some(ParsedColor {
            value: val,
            serial_space,
            serial_ch: channels.map(|v| if v.is_nan() { 0.0 } else { v }),
            serial_missing: channels.map(f64::is_nan),
            is_legacy: false,
        });
    }
    let (ac, bc) = (serial_space.coords_of(a.value), serial_space.coords_of(b.value));
    let channels = std::array::from_fn(|i| {
        let x = if a.serial_space == serial_space && a.serial_missing[i] { f64::NAN } else { ac[i] };
        let y = if b.serial_space == serial_space && b.serial_missing[i] { f64::NAN } else { bc[i] };
        let (x, y) = (fill(x, y), fill(y, x));
        if x.is_nan() || alpha == 0.0 { x * alpha } else { (ap * x + bq * y) / alpha }
    });
    Some(ParsedColor::from_space(serial_space, channels, final_alpha, false))
}

/// True when polar hue interpolation between `a` and `b` in `lch`/`oklch` spans > 180°.
pub(crate) fn polar_arc_gt_180(a: ParsedColor, b: ParsedColor, space: &str, hue: Option<&str>) -> bool {
    if !matches!(space, "lch" | "oklch") {
        return false;
    }
    if hue == Some("longer") {
        return true;
    }
    let Some(core) = Space::parse(space) else { return false };
    let (h1, h2) = (a.value.for_mix(core)[2], b.value.for_mix(core)[2]);
    if h1.is_nan() || h2.is_nan() {
        return false;
    }
    let (h1, h2) = (h1.rem_euclid(360.0), h2.rem_euclid(360.0));
    match hue {
        Some("increasing") => (h2 - h1).rem_euclid(360.0) > 180.0,
        Some("decreasing") => (h1 - h2).rem_euclid(360.0) > 180.0,
        _ => false,
    }
}

/// Optional blend mode followed by the colors, topmost first.
pub(crate) fn layer_args(args: &[Token]) -> Option<(BlendMode, Vec<&[Token]>)> {
    let mut parts = split_commas(args).into_iter().map(crate::shorthand::trim);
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
