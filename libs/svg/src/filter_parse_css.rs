#![forbid(unsafe_code)]
//! CSS `filter:` / `backdrop-filter:` value-list parser and `data:image/svg+xml` URL decoding.
//! Re-exported from `crate::filter`.

use crate::color::parse_color_with_current;
use crate::filter::{CssFilterOp, SvgFilterStep};
use crate::values::{parse_angle_deg, parse_f32, parse_len, split_ws_parens, strip_ascii_prefix_ci, SvgLen};

/// Parses an SVG `filter` attribute or CSS `filter:` property value list.
pub fn parse_filter_list(s: &str, current: (f32, f32, f32, f32)) -> Vec<SvgFilterStep> {
    let mut rest = s.trim();
    if rest.is_empty() || rest.eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    let mut out = Vec::new();
    while !rest.is_empty() {
        let Some(open) = rest.find('(') else { return Vec::new() };
        let name = rest[..open].trim().to_ascii_lowercase();
        let after = &rest[open + 1..];
        let mut depth = 1usize;
        let mut end = None;
        for (i, &b) in after.as_bytes().iter().enumerate() {
            if b == b'(' {
                depth += 1;
            } else if b == b')' {
                depth -= 1;
                if depth == 0 {
                    end = Some(i);
                    break;
                }
            }
        }
        let Some(close) = end else { return Vec::new() };
        let arg = after[..close].trim();
        if name == "url" {
            let inner = arg.trim_matches(|c| c == '"' || c == '\'').trim();
            if let Some(id) = inner.strip_prefix('#') {
                if !id.is_empty() {
                    out.push(SvgFilterStep::Url(id.to_owned()));
                } else {
                    return Vec::new();
                }
            } else if let Some((svg_src, Some(id))) = decode_data_svg_url(inner) {
                out.push(SvgFilterStep::DataUrl { svg_src, id });
            } else {
                return Vec::new();
            }
        } else if let Some((op, tainted)) = parse_css_filter_fn(&name, arg, current) {
            out.push(SvgFilterStep::Css { op, tainted });
        } else {
            return Vec::new();
        }
        rest = after[close + 1..].trim_start();
    }
    out
}

/// Parses CSS `backdrop-filter:` list into `SvgFilterStep::Css` entries.
pub fn parse_backdrop_filter_list(s: &str, current: (f32, f32, f32, f32)) -> Vec<SvgFilterStep> {
    let steps = parse_filter_list(s, current);
    if steps.iter().all(|st| matches!(st, SvgFilterStep::Css { .. })) {
        steps
    } else {
        Vec::new()
    }
}

/// Decodes a `data:image/svg+xml[;base64],<payload>[#id]` URI cleanly with zero external crates.
pub fn decode_data_svg_url(uri: &str) -> Option<(String, Option<String>)> {
    let rest = strip_ascii_prefix_ci(uri.trim(), b"data:")?;
    let (meta, body_and_frag) = rest.split_once(',')?;
    let meta_lc = meta.to_ascii_lowercase();
    if !meta_lc.contains("image/svg+xml") {
        return None;
    }
    let is_base64 = meta_lc.split(';').any(|p| p.trim() == "base64");
    let (payload, frag) = match body_and_frag.rsplit_once('#') {
        Some((p, f)) if !f.is_empty() && !f.contains('<') && !f.contains('>') => (p, Some(f.to_owned())),
        _ => (body_and_frag, None),
    };
    let bytes = if is_base64 {
        decode_base64(payload)?
    } else {
        percent_decode(payload)
    };
    let svg = String::from_utf8(bytes).ok()?;
    Some((svg, frag))
}

fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| match c {
                b'0'..=b'9' => Some(c - b'0'),
                b'a'..=b'f' => Some(c - b'a' + 10),
                b'A'..=b'F' => Some(c - b'A' + 10),
                _ => None,
            };
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

fn decode_base64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for &c in s.as_bytes() {
        if c.is_ascii_whitespace() || c == b'=' {
            continue;
        }
        let val = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

fn parse_pct_or_num(s: &str, clamp_one: bool) -> Option<f32> {
    let s = s.trim();
    if s.is_empty() {
        return Some(1.0);
    }
    let v = if let Some(p) = s.strip_suffix('%') { parse_f32(p)? * 0.01 } else { parse_f32(s)? };
    if v < 0.0 {
        return None;
    }
    Some(if clamp_one { v.min(1.0) } else { v })
}

fn parse_css_filter_fn(
    name: &str,
    arg: &str,
    current: (f32, f32, f32, f32),
) -> Option<(CssFilterOp, bool)> {
    let pure = |op: CssFilterOp| (op, false);
    match name {
        "blur" => {
            let v = if arg.is_empty() { 0.0 } else { parse_len(arg)?.resolve(0.0) };
            (v >= 0.0).then_some(pure(CssFilterOp::Blur(v)))
        }
        "brightness" => parse_pct_or_num(arg, false).map(|v| pure(CssFilterOp::Brightness(v))),
        "contrast" => parse_pct_or_num(arg, false).map(|v| pure(CssFilterOp::Contrast(v))),
        "grayscale" => parse_pct_or_num(arg, true).map(|v| pure(CssFilterOp::Grayscale(v))),
        "invert" => parse_pct_or_num(arg, true).map(|v| pure(CssFilterOp::Invert(v))),
        "opacity" => parse_pct_or_num(arg, true).map(|v| pure(CssFilterOp::Opacity(v))),
        "saturate" => parse_pct_or_num(arg, false).map(|v| pure(CssFilterOp::Saturate(v))),
        "sepia" => parse_pct_or_num(arg, true).map(|v| pure(CssFilterOp::Sepia(v))),
        "hue-rotate" => {
            let d = if arg.is_empty() { 0.0 } else { parse_angle_deg(arg)? };
            Some(pure(CssFilterOp::HueRotate(d)))
        }
        "drop-shadow" => {
            let toks = split_ws_parens(arg);
            let mut lens = Vec::new();
            let mut color = None;
            let mut tainted = false;
            for tok in toks {
                if let Some(c) = parse_color_with_current(tok, current) {
                    if tok.to_ascii_lowercase().contains("currentcolor") {
                        tainted = true;
                    }
                    color = Some(c);
                } else if let Some(SvgLen::Px(v)) = parse_len(tok) {
                    lens.push(v);
                } else {
                    return None;
                }
            }
            if lens.len() < 2 || lens.len() > 3 {
                return None;
            }
            if color.is_none() {
                tainted = true;
            }
            let blur = lens.get(2).copied().unwrap_or(0.0);
            (blur >= 0.0).then_some((
                CssFilterOp::DropShadow {
                    x: lens[0],
                    y: lens[1],
                    blur,
                    color: color.unwrap_or(current),
                },
                tainted,
            ))
        }
        _ => None,
    }
}
