#![forbid(unsafe_code)]
//! Picture-element URL resolution, SVG presentation validation, intrinsic sizing, and `#svgView` patching.

use makepad_svg::values::{
    parse_len, parse_svg_view_fragment, parse_viewbox, strip_ascii_prefix_ci, AlignAxis, PreserveAspectRatio,
};
use makepad_svg::{parse_svg_with, SvgDocument, SvgParseOptions};
use makepad_web_dom::{ElementData, Namespace};
use makepad_web_net::Url;
use makepad_web_types::Size;

pub(crate) fn is_picture_element(e: &ElementData) -> bool {
    (e.ns == Namespace::Svg && e.tag == "svg")
        || (e.ns == Namespace::Html && matches!(e.tag.as_str(), "img" | "embed" | "object" | "video"))
        || is_image_button(e)
}

pub(crate) fn is_image_button(e: &ElementData) -> bool {
    e.is_html("input") && e.attr("type").is_some_and(|t| t.trim().eq_ignore_ascii_case("image"))
}

pub(crate) fn embed_image_url(e: &ElementData, base: &Url) -> Option<Url> {
    if e.ns != Namespace::Html { return None; }
    let raw = match e.tag.as_str() {
        "img" => e.attr("src")?,
        "video" => e.attr("poster")?,
        "input" if is_image_button(e) => e.attr("src")?,
        "embed" if allows_image_type(e.attr("type")) => e.attr("src")?,
        "object" if allows_image_type(e.attr("type")) => e.attr("data")?,
        _ => return None,
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() { return None; }
    let url = Url::parse_with_base(trimmed, base).ok()?;
    if Url::contains_dangling_markup(raw) && matches!(url.scheme(), "http" | "https") { return None; }
    Some(url)
}

fn allows_image_type(ty: Option<&str>) -> bool {
    let Some(ty) = ty.map(str::trim).filter(|s| !s.is_empty()) else { return true; };
    strip_ascii_prefix_ci(ty.split(';').next().unwrap_or("").trim(), b"image/").is_some()
}

pub(crate) fn is_svg_presentation_prop(name: &str) -> bool {
    matches!(
        name,
        "fill" | "fill-opacity" | "fill-rule" | "stroke" | "stroke-width" | "stroke-opacity"
            | "stroke-linecap" | "stroke-linejoin" | "stroke-miterlimit" | "stroke-dasharray"
            | "stroke-dashoffset" | "flood-opacity" | "stop-color" | "stop-opacity"
            | "shape-rendering" | "text-anchor" | "dominant-baseline" | "vector-effect"
            | "paint-order" | "marker" | "marker-start" | "marker-mid" | "marker-end"
    )
}

pub(crate) fn validate_svg_presentation_prop(name: &str, value: &str) -> bool {
    if !is_svg_presentation_prop(name) { return false; }
    let v = value.trim();
    if v.is_empty() { return false; }
    let lower = v.to_ascii_lowercase();
    if matches!(lower.as_str(), "initial" | "inherit" | "unset" | "revert" | "revert-layer") || lower.contains("var(") {
        return true;
    }
    let is_color = |s: &str| s.eq_ignore_ascii_case("currentcolor") || makepad_web_css::values::parse_color_str(s).is_some();
    let is_math = |s: &str| {
        let l = s.to_ascii_lowercase();
        (l.starts_with("calc(") || l.starts_with("min(") || l.starts_with("max(") || l.starts_with("clamp(")) && l.ends_with(')')
    };
    let is_alpha = |s: &str| is_math(s) || s.strip_suffix('%').unwrap_or(s).parse::<f32>().is_ok_and(f32::is_finite);
    let is_len = |s: &str| is_math(s) || parse_len(s).is_some();
    let is_url = |s: &str| strip_ascii_prefix_ci(s, b"url(").is_some_and(|r| !r.is_empty() && r.ends_with(')'));
    match name {
        "stop-color" => is_color(v),
        "fill" | "stroke" => matches!(lower.as_str(), "none" | "context-fill" | "context-stroke")
            || is_color(v) || is_url(v)
            || v.split_once(')').is_some_and(|(u, rest)| {
                let r = rest.trim();
                is_url(&format!("{u})")) && (r.is_empty() || r.eq_ignore_ascii_case("none") || is_color(r))
            }),
        "fill-opacity" | "stroke-opacity" | "flood-opacity" | "stop-opacity" => is_alpha(v),
        "fill-rule" => matches!(lower.as_str(), "nonzero" | "evenodd"),
        "stroke-width" | "stroke-dashoffset" => is_len(v),
        "stroke-linecap" => matches!(lower.as_str(), "butt" | "round" | "square"),
        "stroke-linejoin" => matches!(lower.as_str(), "miter" | "miter-clip" | "round" | "bevel" | "arcs"),
        "stroke-miterlimit" => v.parse::<f32>().is_ok_and(|n| n.is_finite() && n >= 1.0),
        "stroke-dasharray" => lower == "none" || v.split(|c: char| c == ',' || c.is_ascii_whitespace()).filter(|s| !s.is_empty()).all(is_len),
        "shape-rendering" => matches!(lower.as_str(), "auto" | "optimizespeed" | "crispedges" | "geometricprecision"),
        "text-anchor" => matches!(lower.as_str(), "start" | "middle" | "end"),
        "dominant-baseline" => matches!(
            lower.as_str(),
            "auto" | "text-bottom" | "alphabetic" | "ideographic" | "middle" | "central" | "mathematical" | "hanging" | "text-top"
        ),
        "vector-effect" => matches!(lower.as_str(), "none" | "non-scaling-stroke"),
        "paint-order" => lower == "normal" || lower.split_ascii_whitespace().all(|w| matches!(w, "fill" | "stroke" | "markers")),
        "marker" | "marker-start" | "marker-mid" | "marker-end" => lower == "none" || is_url(v),
        _ => false,
    }
}

/// Root `<svg>` intrinsic sizing metadata (CSS Images 3).
#[derive(Clone, Copy, Debug, Default)]
pub struct SvgIntrinsic {
    pub abs_w: Option<f32>,
    pub abs_h: Option<f32>,
    pub has_viewbox: bool,
    pub vb_ratio: Option<f32>,
}

/// SVG 2 intrinsic sizing keeps the natural aspect ratio independent of the two axes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct SvgNatural {
    pub width: Option<f32>,
    pub height: Option<f32>,
    pub ratio: Option<f32>,
}

impl From<SvgNatural> for makepad_web_layout::NaturalDims {
    fn from(n: SvgNatural) -> Self {
        Self { width: n.width, height: n.height, ratio: n.ratio }
    }
}

impl SvgIntrinsic {
    pub(crate) fn from_parts(abs_w: Option<f32>, abs_h: Option<f32>, viewbox: Option<(f32, f32)>) -> Self {
        let vb_ratio = viewbox.filter(|&(w, h)| w > 0.0 && h > 0.0).map(|(w, h)| w / h);
        Self { abs_w, abs_h, has_viewbox: vb_ratio.is_some(), vb_ratio }
    }

    pub(crate) fn natural(&self) -> SvgNatural {
        let ratio = match (self.abs_w, self.abs_h) {
            (Some(w), Some(h)) if w > 0.0 && h > 0.0 => Some(w / h),
            _ => self.vb_ratio,
        };
        let height = match (self.abs_w, self.abs_h, ratio) {
            (Some(w), Some(0.0), Some(r)) if w > 0.0 => Some(w / r),
            _ => self.abs_h,
        };
        SvgNatural { width: self.abs_w, height, ratio }
    }
}

impl SvgNatural {
    pub(crate) fn legacy_size(&self, ratio_only: Size) -> Size {
        match (self.width, self.height) {
            (Some(w), Some(h)) => Size::new(w, h),
            (Some(w), None) => Size::new(w, self.ratio.map_or(150.0, |r| w / r)),
            (None, Some(h)) => Size::new(self.ratio.map_or(300.0, |r| h * r), h),
            (None, None) if self.ratio.is_some() => ratio_only,
            (None, None) => Size::new(300.0, 150.0),
        }
    }
}

pub(crate) fn svg_intrinsic_from_doc(doc: &SvgDocument) -> SvgIntrinsic {
    let abs = |l: Option<makepad_svg::values::SvgLen>| {
        l.and_then(|v| v.as_abs_px()).filter(|&v| v.is_finite() && v >= 0.0).map(|v| if v == 0.0 { 0.0 } else { v })
    };
    SvgIntrinsic::from_parts(abs(doc.width_len), abs(doc.height_len), doc.viewbox.map(|vb| (vb.width, vb.height)))
}

pub(crate) fn parse_svg_viewbox(raw: &str) -> Option<(f32, f32)> {
    parse_viewbox(raw).filter(|vb| vb.width > 0.0 && vb.height > 0.0).map(|vb| (vb.width, vb.height))
}

pub(crate) fn parse_abs_svg_len(raw: &str) -> Option<f32> {
    let s = raw.trim();
    if s.is_empty() || s.bytes().any(|b| b.is_ascii_whitespace()) { return None; }
    parse_len(s)?.as_abs_px().filter(|&v| v.is_finite() && v >= 0.0).map(|v| if v == 0.0 { 0.0 } else { v })
}

fn format_par(par: PreserveAspectRatio) -> String {
    match par {
        PreserveAspectRatio::None => "none".to_owned(),
        PreserveAspectRatio::Align { x, y, slice } => {
            let xs = match x { AlignAxis::Min => "xMin", AlignAxis::Mid => "xMid", AlignAxis::Max => "xMax" };
            let ys = match y { AlignAxis::Min => "YMin", AlignAxis::Mid => "YMid", AlignAxis::Max => "YMax" };
            if slice { format!("{xs}{ys} slice") } else { format!("{xs}{ys} meet") }
        }
    }
}

/// Applies SVG 2 §15.3.2 URI fragment view specs (`#viewId` or `#svgView(...)`) via `makepad_svg`.
pub(crate) fn apply_svg_view_fragment(source: &str, fragment: Option<&str>) -> Option<String> {
    let frag = fragment.filter(|f| !f.is_empty())?;
    let (vb, par, tf) = if let Some(spec) = parse_svg_view_fragment(frag) {
        (spec.viewbox, spec.preserve_aspect_ratio, spec.transform)
    } else {
        let doc = parse_svg_with(source, &SvgParseOptions::web()).ok()?;
        let view = doc.views.get(frag)?;
        (view.viewbox, view.preserve_aspect_ratio, None)
    };
    if vb.is_none() && par.is_none() && tf.is_none() { return None; }
    let vb_str = vb.map(|v| format!("{} {} {} {}", v.x, v.y, v.width, v.height));
    let par_str = par.map(format_par);
    patch_root_svg_attrs(source, vb_str.as_deref(), par_str.as_deref(), tf.as_deref())
}

fn patch_root_svg_attrs(source: &str, vb: Option<&str>, par: Option<&str>, tf: Option<&str>) -> Option<String> {
    let bytes = source.as_bytes();
    let body_start = bytes.windows(4).position(|w| w.eq_ignore_ascii_case(b"<svg"))? + 4;
    let body_end = body_start + bytes[body_start..].iter().position(|&b| b == b'>')?;
    let body = &source[body_start..body_end];
    let self_closing = body.trim_end().ends_with('/');
    let trimmed = if self_closing { body.trim_end().trim_end_matches('/') } else { body };
    let tb = trimmed.as_bytes();
    let (mut i, mut cursor, mut out) = (0, 0, String::with_capacity(source.len() + 64));
    out.push_str(&source[..body_start]);
    while i < tb.len() {
        while i < tb.len() && tb[i].is_ascii_whitespace() { i += 1; }
        if i >= tb.len() || tb[i] == b'/' { break; }
        let s = i;
        while i < tb.len() && !tb[i].is_ascii_whitespace() && tb[i] != b'=' && tb[i] != b'/' { i += 1; }
        let name = &trimmed[s..i];
        while i < tb.len() && tb[i].is_ascii_whitespace() { i += 1; }
        if i >= tb.len() || tb[i] != b'=' { continue; }
        i += 1;
        while i < tb.len() && tb[i].is_ascii_whitespace() { i += 1; }
        if i >= tb.len() { break; }
        if tb[i] == b'"' || tb[i] == b'\'' {
            let q = tb[i]; i += 1;
            while i < tb.len() && tb[i] != q { i += 1; }
            if i < tb.len() { i += 1; }
        } else { while i < tb.len() && !tb[i].is_ascii_whitespace() && tb[i] != b'/' { i += 1; } }
        let drop = (vb.is_some() && name.eq_ignore_ascii_case("viewBox"))
            || (par.is_some() && name.eq_ignore_ascii_case("preserveAspectRatio"))
            || (tf.is_some() && name.eq_ignore_ascii_case("transform"));
        if drop { out.push_str(&trimmed[cursor..s]); cursor = i; }
    }
    out.push_str(&trimmed[cursor..]);
    for (k, v) in [("viewBox", vb), ("preserveAspectRatio", par), ("transform", tf)] {
        if let Some(val) = v { out.push_str(&format!(" {k}=\"{}\"", val.replace('"', ""))); }
    }
    if self_closing { out.push('/'); }
    out.push_str(&source[body_end..]);
    Some(out)
}

#[cfg(test)]
#[path = "e1_runtime_tests.rs"]
mod e1_tests;
