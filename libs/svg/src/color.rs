//! CSS/SVG color parser: named colors, hex (#rgb, #rgba, #rrggbb, #rrggbbaa),
//! rgb(), rgba(), hsl(), hsla() (with angle units & modulo-360 hue wrapping),
//! transparent, currentColor, inherit sentinel, and color-mix(in srgb, ...).

const MAX_COLOR_MIX_DEPTH: usize = 8;

/// Structured CSS color parse outcome preserving keywords.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CssColor {
    Rgba(f32, f32, f32, f32),
    CurrentColor,
    Inherit,
}

/// Parses a CSS/SVG color string, distinguishing `currentColor` and `inherit`.
pub fn parse_css_color(s: &str) -> Option<CssColor> {
    let s = s.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("none") {
        return None;
    }
    if s.eq_ignore_ascii_case("inherit") {
        return Some(CssColor::Inherit);
    }
    if s.eq_ignore_ascii_case("currentcolor") {
        return Some(CssColor::CurrentColor);
    }
    parse_color_inner(s, None, 0).map(|(r, g, b, a)| CssColor::Rgba(r, g, b, a))
}

/// Parses an explicit RGBA color `(r, g, b, a)` in `0.0..=1.0`.
/// - `"transparent"` returns `Some((0.0, 0.0, 0.0, 0.0))`.
/// - `"none"`, `"inherit"`, and `"currentColor"` return `None`.
pub fn parse_color(s: &str) -> Option<(f32, f32, f32, f32)> {
    let s = s.trim();
    if s.is_empty()
        || s.eq_ignore_ascii_case("none")
        || s.eq_ignore_ascii_case("inherit")
        || s.eq_ignore_ascii_case("currentcolor")
    {
        return None;
    }
    parse_color_inner(s, None, 0)
}

/// Parses a color string, resolving `currentColor` (including inside `color-mix()`)
/// against `current`.
pub fn parse_color_with_current(
    s: &str,
    current: (f32, f32, f32, f32),
) -> Option<(f32, f32, f32, f32)> {
    let s = s.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("none") || s.eq_ignore_ascii_case("inherit") {
        return None;
    }
    if s.eq_ignore_ascii_case("currentcolor") {
        return Some(current);
    }
    parse_color_inner(s, Some(current), 0)
}

fn parse_color_inner(
    s: &str,
    current: Option<(f32, f32, f32, f32)>,
    depth: usize,
) -> Option<(f32, f32, f32, f32)> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("transparent") {
        return Some((0.0, 0.0, 0.0, 0.0));
    }
    if s.eq_ignore_ascii_case("currentcolor") {
        return current;
    }
    if let Some(hex) = s.strip_prefix('#') {
        return parse_hex(hex);
    }
    if let Some(inner) = strip_func_ci(s, b"rgb") {
        return parse_rgb_func(inner, false);
    }
    if let Some(inner) = strip_func_ci(s, b"rgba") {
        return parse_rgb_func(inner, true);
    }
    if let Some(inner) = strip_func_ci(s, b"hsl") {
        return parse_hsl_func(inner);
    }
    if let Some(inner) = strip_func_ci(s, b"hsla") {
        return parse_hsl_func(inner);
    }
    if depth < MAX_COLOR_MIX_DEPTH {
        if let Some(inner) = strip_func_ci(s, b"color-mix") {
            return parse_color_mix(inner, current, depth + 1);
        }
    }
    named_color(s)
}

/// Byte-safe ASCII function wrapper check: `name(...)` (case-insensitive).
fn strip_func_ci<'a>(s: &'a str, name_ascii: &[u8]) -> Option<&'a str> {
    let bytes = s.as_bytes();
    if bytes.len() < name_ascii.len() + 2 {
        return None;
    }
    if !bytes[..name_ascii.len()].eq_ignore_ascii_case(name_ascii) {
        return None;
    }
    // `name_ascii` is pure ASCII, so `name_ascii.len()` is a valid UTF-8 boundary.
    let rest = s[name_ascii.len()..].trim_start();
    rest.strip_prefix('(')?.strip_suffix(')')
}

fn parse_finite_f32(s: &str) -> Option<f32> {
    s.trim().parse::<f32>().ok().filter(|v| v.is_finite())
}

fn parse_hex(hex: &str) -> Option<(f32, f32, f32, f32)> {
    if !hex.is_ascii() {
        return None;
    }
    let b = hex.as_bytes();
    match b.len() {
        3 => {
            let r = u8_from_hex_char(b[0])?;
            let g = u8_from_hex_char(b[1])?;
            let bl = u8_from_hex_char(b[2])?;
            Some(((r * 17) as f32 / 255.0, (g * 17) as f32 / 255.0, (bl * 17) as f32 / 255.0, 1.0))
        }
        4 => {
            let r = u8_from_hex_char(b[0])?;
            let g = u8_from_hex_char(b[1])?;
            let bl = u8_from_hex_char(b[2])?;
            let a = u8_from_hex_char(b[3])?;
            Some((
                (r * 17) as f32 / 255.0,
                (g * 17) as f32 / 255.0,
                (bl * 17) as f32 / 255.0,
                (a * 17) as f32 / 255.0,
            ))
        }
        6 => {
            let r = u8_from_hex2(b[0], b[1])?;
            let g = u8_from_hex2(b[2], b[3])?;
            let bl = u8_from_hex2(b[4], b[5])?;
            Some((r as f32 / 255.0, g as f32 / 255.0, bl as f32 / 255.0, 1.0))
        }
        8 => {
            let r = u8_from_hex2(b[0], b[1])?;
            let g = u8_from_hex2(b[2], b[3])?;
            let bl = u8_from_hex2(b[4], b[5])?;
            let a = u8_from_hex2(b[6], b[7])?;
            Some((r as f32 / 255.0, g as f32 / 255.0, bl as f32 / 255.0, a as f32 / 255.0))
        }
        _ => None,
    }
}

fn u8_from_hex_char(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn u8_from_hex2(hi: u8, lo: u8) -> Option<u8> {
    Some(u8_from_hex_char(hi)? * 16 + u8_from_hex_char(lo)?)
}

fn split_components(s: &str) -> ([&str; 4], usize) {
    let mut parts = [""; 4];
    let mut count = 0;
    for p in s
        .split(|c: char| c == ',' || c == '/')
        .flat_map(|p| p.split_ascii_whitespace())
    {
        if !p.is_empty() {
            if count < 4 {
                parts[count] = p;
                count += 1;
            } else {
                return (parts, 5);
            }
        }
    }
    (parts, count)
}

fn parse_rgb_channel(s: &str) -> Option<f32> {
    let s = s.trim();
    if let Some(pct) = s.strip_suffix('%') {
        parse_finite_f32(pct).map(|v| (v / 100.0).clamp(0.0, 1.0))
    } else {
        parse_finite_f32(s).map(|v| (v / 255.0).clamp(0.0, 1.0))
    }
}

fn parse_alpha_component(s: &str) -> Option<f32> {
    let s = s.trim();
    if let Some(pct) = s.strip_suffix('%') {
        parse_finite_f32(pct).map(|v| (v / 100.0).clamp(0.0, 1.0))
    } else {
        parse_finite_f32(s).map(|v| v.clamp(0.0, 1.0))
    }
}

fn parse_rgb_func(s: &str, _legacy_rgba: bool) -> Option<(f32, f32, f32, f32)> {
    let (parts, count) = split_components(s);
    if count < 3 || count > 4 {
        return None;
    }
    let r = parse_rgb_channel(parts[0])?;
    let g = parse_rgb_channel(parts[1])?;
    let b = parse_rgb_channel(parts[2])?;
    let a = if count == 4 { parse_alpha_component(parts[3])? } else { 1.0 };
    Some((r, g, b, a))
}

fn parse_hue_deg(s: &str) -> Option<f32> {
    let s = s.trim();
    let lower = s.to_ascii_lowercase();
    if let Some(v) = lower.strip_suffix("deg") {
        return parse_finite_f32(v);
    }
    if let Some(v) = lower.strip_suffix("grad") {
        return parse_finite_f32(v).map(|g| g * 0.9);
    }
    if let Some(v) = lower.strip_suffix("rad") {
        return parse_finite_f32(v).map(f32::to_degrees);
    }
    if let Some(v) = lower.strip_suffix("turn") {
        return parse_finite_f32(v).map(|t| t * 360.0);
    }
    parse_finite_f32(&lower)
}

fn hsl_to_rgb(h_deg: f32, s: f32, l: f32) -> (f32, f32, f32) {
    let h = h_deg.rem_euclid(360.0) / 360.0;
    let s = s.clamp(0.0, 1.0);
    let l = l.clamp(0.0, 1.0);
    if s == 0.0 {
        return (l, l, l);
    }
    let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let p = 2.0 * l - q;
    let hue_to_rgb = |t: f32| -> f32 {
        let t = t.rem_euclid(1.0);
        if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 0.5 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        }
    };
    (hue_to_rgb(h + 1.0 / 3.0), hue_to_rgb(h), hue_to_rgb(h - 1.0 / 3.0))
}

fn parse_hsl_func(s: &str) -> Option<(f32, f32, f32, f32)> {
    let (parts, count) = split_components(s);
    if count < 3 || count > 4 {
        return None;
    }
    let h_deg = parse_hue_deg(parts[0])?;
    let s_val = parse_finite_f32(parts[1].strip_suffix('%').unwrap_or(parts[1]))? / 100.0;
    let l_val = parse_finite_f32(parts[2].strip_suffix('%').unwrap_or(parts[2]))? / 100.0;
    let (r, g, b) = hsl_to_rgb(h_deg, s_val, l_val);
    let a = if count == 4 { parse_alpha_component(parts[3])? } else { 1.0 };
    Some((r, g, b, a))
}

fn split_top_commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, &b) in s.as_bytes().iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

fn split_top_ws(s: &str) -> Vec<&str> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        let start = i;
        let mut depth = 0usize;
        while i < b.len() {
            match b[i] {
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                c if c.is_ascii_whitespace() && depth == 0 => break,
                _ => {}
            }
            i += 1;
        }
        out.push(&s[start..i]);
    }
    out
}

fn parse_color_mix(
    inner: &str,
    current: Option<(f32, f32, f32, f32)>,
    depth: usize,
) -> Option<(f32, f32, f32, f32)> {
    let parts = split_top_commas(inner);
    if parts.len() != 3 {
        return None;
    }
    let space = parts[0].trim().to_ascii_lowercase();
    if space != "in srgb" && !space.starts_with("in srgb ") {
        return None;
    }
    let parse_side = |seg: &str| -> Option<((f32, f32, f32, f32), Option<f32>)> {
        let toks = split_top_ws(seg);
        if toks.is_empty() || toks.len() > 2 {
            return None;
        }
        let mut col = None;
        let mut pct = None;
        for tok in toks {
            if let Some(p) = tok.strip_suffix('%') {
                let v = parse_finite_f32(p)?;
                if !(0.0..=100.0).contains(&v) {
                    return None;
                }
                pct = Some(v * 0.01);
            } else {
                col = parse_color_inner(tok, current, depth);
            }
        }
        Some((col?, pct))
    };
    let (c1, p1) = parse_side(parts[1])?;
    let (c2, p2) = parse_side(parts[2])?;
    let (mut w1, mut w2) = match (p1, p2) {
        (Some(a), Some(b)) => (a, b),
        (Some(a), None) => (a, 1.0 - a),
        (None, Some(b)) => (1.0 - b, b),
        (None, None) => (0.5, 0.5),
    };
    let sum = w1 + w2;
    if sum <= 0.0 {
        return None;
    }
    let alpha_mult = if sum < 1.0 { sum } else { 1.0 };
    w1 /= sum;
    w2 /= sum;
    let a = (c1.3 * w1 + c2.3 * w2) * alpha_mult;
    if a <= 1e-6 {
        return Some((0.0, 0.0, 0.0, 0.0));
    }
    let pr = c1.0 * c1.3 * w1 + c2.0 * c2.3 * w2;
    let pg = c1.1 * c1.3 * w1 + c2.1 * c2.3 * w2;
    let pb = c1.2 * c1.3 * w1 + c2.2 * c2.3 * w2;
    let denom = c1.3 * w1 + c2.3 * w2;
    Some((
        (pr / denom).clamp(0.0, 1.0),
        (pg / denom).clamp(0.0, 1.0),
        (pb / denom).clamp(0.0, 1.0),
        a.clamp(0.0, 1.0),
    ))
}

pub fn named_color(name: &str) -> Option<(f32, f32, f32, f32)> {
    let hex: u32 = match name.to_ascii_lowercase().as_str() {
        "aliceblue" => 0xF0F8FF, "antiquewhite" => 0xFAEBD7, "aqua" | "cyan" => 0x00FFFF,
        "aquamarine" => 0x7FFFD4, "azure" => 0xF0FFFF, "beige" => 0xF5F5DC,
        "bisque" => 0xFFE4C4, "black" => 0x000000, "blanchedalmond" => 0xFFEBCD,
        "blue" => 0x0000FF, "blueviolet" => 0x8A2BE2, "brown" => 0xA52A2A,
        "burlywood" => 0xDEB887, "cadetblue" => 0x5F9EA0, "chartreuse" => 0x7FFF00,
        "chocolate" => 0xD2691E, "coral" => 0xFF7F50, "cornflowerblue" => 0x6495ED,
        "cornsilk" => 0xFFF8DC, "crimson" => 0xDC143C, "darkblue" => 0x00008B,
        "darkcyan" => 0x008B8B, "darkgoldenrod" => 0xB8860B, "darkgray" | "darkgrey" => 0xA9A9A9,
        "darkgreen" => 0x006400, "darkkhaki" => 0xBDB76B, "darkmagenta" => 0x8B008B,
        "darkolivegreen" => 0x556B2F, "darkorange" => 0xFF8C00, "darkorchid" => 0x9932CC,
        "darkred" => 0x8B0000, "darksalmon" => 0xE9967A, "darkseagreen" => 0x8FBC8F,
        "darkslateblue" => 0x483D8B, "darkslategray" | "darkslategrey" => 0x2F4F4F,
        "darkturquoise" => 0x00CED1, "darkviolet" => 0x9400D3, "deeppink" => 0xFF1493,
        "deepskyblue" => 0x00BFFF, "dimgray" | "dimgrey" => 0x696969, "dodgerblue" => 0x1E90FF,
        "firebrick" => 0xB22222, "floralwhite" => 0xFFFAF0, "forestgreen" => 0x228B22,
        "fuchsia" | "magenta" => 0xFF00FF, "gainsboro" => 0xDCDCDC, "ghostwhite" => 0xF8F8FF,
        "gold" => 0xFFD700, "goldenrod" => 0xDAA520, "gray" | "grey" => 0x808080,
        "green" => 0x008000, "greenyellow" => 0xADFF2F, "honeydew" => 0xF0FFF0,
        "hotpink" => 0xFF69B4, "indianred" => 0xCD5C5C, "indigo" => 0x4B0082,
        "ivory" => 0xFFFFF0, "khaki" => 0xF0E68C, "lavender" => 0xE6E6FA,
        "lavenderblush" => 0xFFF0F5, "lawngreen" => 0x7CFC00, "lemonchiffon" => 0xFFFACD,
        "lightblue" => 0xADD8E6, "lightcoral" => 0xF08080, "lightcyan" => 0xE0FFFF,
        "lightgoldenrodyellow" => 0xFAFAD2, "lightgray" | "lightgrey" => 0xD3D3D3,
        "lightgreen" => 0x90EE90, "lightpink" => 0xFFB6C1, "lightsalmon" => 0xFFA07A,
        "lightseagreen" => 0x20B2AA, "lightskyblue" => 0x87CEFA,
        "lightslategray" | "lightslategrey" => 0x778899, "lightsteelblue" => 0xB0C4DE,
        "lightyellow" => 0xFFFFE0, "lime" => 0x00FF00, "limegreen" => 0x32CD32,
        "linen" => 0xFAF0E6, "maroon" => 0x800000, "mediumaquamarine" => 0x66CDAA,
        "mediumblue" => 0x0000CD, "mediumorchid" => 0xBA55D3, "mediumpurple" => 0x9370DB,
        "mediumseagreen" => 0x3CB371, "mediumslateblue" => 0x7B68EE,
        "mediumspringgreen" => 0x00FA9A, "mediumturquoise" => 0x48D1CC,
        "mediumvioletred" => 0xC71585, "midnightblue" => 0x191970, "mintcream" => 0xF5FFFA,
        "mistyrose" => 0xFFE4E1, "moccasin" => 0xFFE4B5, "navajowhite" => 0xFFDEAD,
        "navy" => 0x000080, "oldlace" => 0xFDF5E6, "olive" => 0x808000,
        "olivedrab" => 0x6B8E23, "orange" => 0xFFA500, "orangered" => 0xFF4500,
        "orchid" => 0xDA70D6, "palegoldenrod" => 0xEEE8AA, "palegreen" => 0x98FB98,
        "paleturquoise" => 0xAFEEEE, "palevioletred" => 0xDB7093, "papayawhip" => 0xFFEFD5,
        "peachpuff" => 0xFFDAB9, "peru" => 0xCD853F, "pink" => 0xFFC0CB,
        "plum" => 0xDDA0DD, "powderblue" => 0xB0E0E6, "purple" => 0x800080,
        "rebeccapurple" => 0x663399, "red" => 0xFF0000, "rosybrown" => 0xBC8F8F,
        "royalblue" => 0x4169E1, "saddlebrown" => 0x8B4513, "salmon" => 0xFA8072,
        "sandybrown" => 0xF4A460, "seagreen" => 0x2E8B57, "seashell" => 0xFFF5EE,
        "sienna" => 0xA0522D, "silver" => 0xC0C0C0, "skyblue" => 0x87CEEB,
        "slateblue" => 0x6A5ACD, "slategray" | "slategrey" => 0x708090, "snow" => 0xFFFAFA,
        "springgreen" => 0x00FF7F, "steelblue" => 0x4682B4, "tan" => 0xD2B48C,
        "teal" => 0x008080, "thistle" => 0xD8BFD8, "tomato" => 0xFF6347,
        "turquoise" => 0x40E0D0, "violet" => 0xEE82EE, "wheat" => 0xF5DEB3,
        "white" => 0xFFFFFF, "whitesmoke" => 0xF5F5F5, "yellow" => 0xFFFF00,
        "yellowgreen" => 0x9ACD32,
        _ => return None,
    };
    let r = ((hex >> 16) & 0xFF) as f32 / 255.0;
    let g = ((hex >> 8) & 0xFF) as f32 / 255.0;
    let b = (hex & 0xFF) as f32 / 255.0;
    Some((r, g, b, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_colours_accept_ascii_digits_only() {
        let rgb = (170.0 / 255.0, 187.0 / 255.0, 204.0 / 255.0);
        assert_eq!(parse_color("#abc"), Some((rgb.0, rgb.1, rgb.2, 1.0)));
        assert_eq!(parse_color("#aabbccdd"), Some((rgb.0, rgb.1, rgb.2, 221.0 / 255.0)));
        for invalid in ["#é", "#ééé", "#00\u{fffd}\u{fffd}"] {
            assert_eq!(parse_color(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn transparent_hsl_and_color_mix() {
        assert_eq!(parse_color("transparent"), Some((0.0, 0.0, 0.0, 0.0)));
        assert_eq!(parse_color("inherit"), None);
        assert_eq!(parse_css_color("inherit"), Some(CssColor::Inherit));
        let red_wrap = parse_color("hsl(720deg, 100%, 50%)").unwrap();
        assert!((red_wrap.0 - 1.0).abs() < 1e-4 && red_wrap.1.abs() < 1e-4 && red_wrap.2.abs() < 1e-4);
        let green_turn = parse_color("hsl(0.3333333turn 100% 50% / 50%)").unwrap();
        assert!((green_turn.1 - 1.0).abs() < 1e-3 && (green_turn.3 - 0.5).abs() < 1e-4);
        let mix = parse_color("color-mix(in srgb, red 50%, blue 50%)").unwrap();
        assert!((mix.0 - 0.5).abs() < 1e-4 && mix.1.abs() < 1e-4 && (mix.2 - 0.5).abs() < 1e-4);
    }
}
