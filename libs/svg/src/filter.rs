#![forbid(unsafe_code)]
//! Full SVG 2 `<filter>` primitive graph IR (all 15 primitives + `feTurbulence` +
//! `fePointLight` / `feSpotLight` / `surfaceScale` / `azimuth`) and CSS `filter:` parser.

use crate::color::parse_color_with_current;
use crate::css::{collect_element_props, CssRule};
use crate::document::{SvgFilter, SvgFilterEffect};
use crate::values::{
    parse_alpha, parse_f32, parse_len, parse_preserve_aspect_ratio, parse_units,
    PreserveAspectRatio, SvgLen, SvgUnits,
};
pub use crate::filter_parse_css::*;
use crate::xml::{XmlArena, XmlArenaNode};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BlendMode {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Hue,
    Saturation,
    Color,
    Luminosity,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CssFilterOp {
    Blur(f32),
    Brightness(f32),
    Contrast(f32),
    Grayscale(f32),
    Invert(f32),
    Opacity(f32),
    Saturate(f32),
    Sepia(f32),
    HueRotate(f32),
    DropShadow {
        x: f32,
        y: f32,
        blur: f32,
        color: (f32, f32, f32, f32),
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum SvgFilterStep {
    Url(String),
    DataUrl { svg_src: String, id: String },
    Css { op: CssFilterOp, tainted: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ColorInterp {
    Srgb,
    #[default]
    LinearRgb,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CompOp {
    Over,
    In,
    Out,
    Atop,
    Xor,
    Lighter,
    Arithmetic(f32, f32, f32, f32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChanSel {
    R,
    G,
    B,
    A,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum EdgeMode {
    #[default]
    Duplicate,
    Wrap,
    None,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TransferFunc {
    Identity,
    Table(Vec<f32>),
    Discrete(Vec<f32>),
    Linear { slope: f32, intercept: f32 },
    Gamma { amp: f32, exp: f32, offset: f32 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LightSource {
    Distant {
        azimuth_deg: f32,
        elevation_deg: f32,
    },
    Point {
        x: f32,
        y: f32,
        z: f32,
    },
    Spot {
        x: f32,
        y: f32,
        z: f32,
        points_at_x: f32,
        points_at_y: f32,
        points_at_z: f32,
        specular_exponent: f32,
        limiting_cone_angle: Option<f32>,
    },
}

impl Default for LightSource {
    fn default() -> Self {
        Self::Distant { azimuth_deg: 0.0, elevation_deg: 0.0 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurbulenceType {
    FractalNoise,
    Turbulence,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PrimKind {
    Flood {
        color: Option<(f32, f32, f32, f32)>,
        current_color: bool,
        local_color: Option<(f32, f32, f32, f32)>,
        tainted: bool,
        opacity: f32,
    },
    Offset {
        dx: f32,
        dy: f32,
    },
    ColorMatrix([f32; 20]),
    GaussianBlur {
        sx: f32,
        sy: f32,
        edge_mode: EdgeMode,
    },
    DropShadow {
        dx: f32,
        dy: f32,
        sx: f32,
        sy: f32,
        color: Option<(f32, f32, f32, f32)>,
        current_color: bool,
        local_color: Option<(f32, f32, f32, f32)>,
        tainted: bool,
        opacity: f32,
    },
    Composite {
        op: CompOp,
    },
    Blend {
        mode: BlendMode,
    },
    Merge {
        inputs: Vec<Option<String>>,
    },
    ComponentTransfer {
        funcs: [TransferFunc; 4],
    },
    Tile,
    Image {
        href: String,
        par: PreserveAspectRatio,
    },
    DisplacementMap {
        scale: f32,
        x_sel: ChanSel,
        y_sel: ChanSel,
    },
    Morphology {
        dilate: bool,
        rx: f32,
        ry: f32,
    },
    ConvolveMatrix {
        ox: usize,
        oy: usize,
        kernel: Vec<f32>,
        divisor: f32,
        bias: f32,
        tx: usize,
        ty: usize,
        edge: EdgeMode,
        preserve_alpha: bool,
    },
    Lighting {
        specular: bool,
        color: Option<(f32, f32, f32, f32)>,
        current_color: bool,
        local_color: Option<(f32, f32, f32, f32)>,
        tainted: bool,
        surface_scale: f32,
        k: f32,
        exp: f32,
        /// `None` without a light source child: the primitive is in error and its result is
        /// transparent black (Filter Effects 1 §15.14, §15.22).
        light: Option<LightSource>,
    },
    Turbulence {
        base_freq_x: f32,
        base_freq_y: f32,
        num_octaves: u32,
        seed: f32,
        stitch_tiles: bool,
        kind: TurbulenceType,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct SvgFilterPrim {
    pub in1: Option<String>,
    pub in2: Option<String>,
    pub result: Option<String>,
    pub x: Option<SvgLen>,
    pub y: Option<SvgLen>,
    pub width: Option<SvgLen>,
    pub height: Option<SvgLen>,
    pub interp: Option<ColorInterp>,
    pub kind: PrimKind,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SvgFilterDef {
    pub id: String,
    pub units: SvgUnits,
    pub prim_units: SvgUnits,
    pub x: SvgLen,
    pub y: SvgLen,
    pub width: SvgLen,
    pub height: SvgLen,
    pub interp: ColorInterp,
    pub prims: Vec<SvgFilterPrim>,
    /// The `<filter>` element's computed `font-size`: what `em`/`ex` in its region and its
    /// primitives' subregions resolve against.
    pub font_size: f32,
}

impl SvgFilterDef {
    /// Extracts legacy GPU drop-shadow shortcuts ONLY for explicit `<feDropShadow>` or
    /// genuine blur + offset + flood/merge shadow graphs (never turning a standalone blur into a shadow).
    pub fn to_legacy_filter(&self) -> Option<SvgFilter> {
        let mut effects = Vec::new();
        let mut blur_std: Option<f32> = None;
        let mut offset: Option<(f32, f32)> = None;
        let mut flood: Option<(f32, f32, f32, f32)> = None;
        let mut has_merge_or_comp = false;

        for prim in &self.prims {
            match &prim.kind {
                PrimKind::DropShadow { dx, dy, sx, sy, color, opacity, .. } => {
                    let c = color.unwrap_or((0.0, 0.0, 0.0, 1.0));
                    effects.push(SvgFilterEffect::DropShadow {
                        dx: *dx,
                        dy: *dy,
                        std_dev: (*sx + *sy) * 0.5,
                        color: (c.0, c.1, c.2, c.3 * *opacity),
                    });
                }
                PrimKind::GaussianBlur { sx, sy, .. } => {
                    blur_std = Some((*sx + *sy) * 0.5);
                }
                PrimKind::Offset { dx, dy } => {
                    offset = Some((*dx, *dy));
                }
                PrimKind::Flood { color, opacity, .. } => {
                    let c = color.unwrap_or((0.0, 0.0, 0.0, 1.0));
                    flood = Some((c.0, c.1, c.2, c.3 * *opacity));
                }
                PrimKind::Merge { .. } | PrimKind::Composite { .. } => {
                    has_merge_or_comp = true;
                }
                _ => {}
            }
        }
        // Only synthesize a legacy DropShadow when blur is paired with offset or flood+merge.
        if effects.is_empty() {
            if let Some(std_dev) = blur_std {
                if offset.is_some() || (flood.is_some() && has_merge_or_comp) {
                    let (dx, dy) = offset.unwrap_or((0.0, 0.0));
                    let color = flood.unwrap_or((0.0, 0.0, 0.0, 0.6));
                    effects.push(SvgFilterEffect::DropShadow { dx, dy, std_dev, color });
                }
            }
        }
        (!effects.is_empty()).then(|| SvgFilter { id: self.id.clone(), effects })
    }
}

fn parse_interp(s: Option<&str>) -> Option<ColorInterp> {
    match s?.trim().to_ascii_lowercase().as_str() {
        "srgb" => Some(ColorInterp::Srgb),
        "linearrgb" => Some(ColorInterp::LinearRgb),
        _ => None,
    }
}

fn parse_nums(s: &str) -> Vec<f32> {
    s.split(|c: char| c == ',' || c.is_ascii_whitespace())
        .filter(|t| !t.is_empty())
        .filter_map(parse_f32)
        .collect()
}

fn parse_pair(s: Option<&str>, default: f32) -> (f32, f32) {
    let Some(v) = s.map(parse_nums) else { return (default, default) };
    match v.as_slice() {
        [a] => (*a, *a),
        [a, b, ..] => (*a, *b),
        [] => (default, default),
    }
}

fn parse_chan(s: Option<&str>) -> ChanSel {
    match s.map(|v| v.trim().to_ascii_uppercase()).as_deref() {
        Some("R") => ChanSel::R,
        Some("G") => ChanSel::G,
        Some("B") => ChanSel::B,
        _ => ChanSel::A,
    }
}

fn parse_edge_mode(s: Option<&str>) -> EdgeMode {
    match s.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("wrap") => EdgeMode::Wrap,
        Some("none") => EdgeMode::None,
        _ => EdgeMode::Duplicate,
    }
}

fn parse_blend_mode(s: Option<&str>) -> BlendMode {
    use BlendMode::*;
    match s.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("multiply") => Multiply,
        Some("screen") => Screen,
        Some("overlay") => Overlay,
        Some("darken") => Darken,
        Some("lighten") => Lighten,
        Some("color-dodge") => ColorDodge,
        Some("color-burn") => ColorBurn,
        Some("hard-light") => HardLight,
        Some("soft-light") => SoftLight,
        Some("difference") => Difference,
        Some("exclusion") => Exclusion,
        Some("hue") => Hue,
        Some("saturation") => Saturation,
        Some("color") => Color,
        Some("luminosity") => Luminosity,
        _ => Normal,
    }
}

fn parse_transfer_func(node: &XmlArenaNode) -> TransferFunc {
    match node.attr("type").unwrap_or("identity").trim().to_ascii_lowercase().as_str() {
        "table" => TransferFunc::Table(node.attr("tablevalues").map(parse_nums).unwrap_or_default()),
        "discrete" => TransferFunc::Discrete(node.attr("tablevalues").map(parse_nums).unwrap_or_default()),
        "linear" => TransferFunc::Linear {
            slope: node.attr("slope").and_then(parse_f32).unwrap_or(1.0),
            intercept: node.attr("intercept").and_then(parse_f32).unwrap_or(0.0),
        },
        "gamma" => TransferFunc::Gamma {
            amp: node.attr("amplitude").and_then(parse_f32).unwrap_or(1.0),
            exp: node.attr("exponent").and_then(parse_f32).unwrap_or(1.0),
            offset: node.attr("offset").and_then(parse_f32).unwrap_or(0.0),
        },
        _ => TransferFunc::Identity,
    }
}

fn parse_color_matrix(node: &XmlArenaNode) -> Option<[f32; 20]> {
    let kind = node.attr("type").unwrap_or("matrix").trim().to_ascii_lowercase();
    let vals = node.attr("values").map(parse_nums).unwrap_or_default();
    let mut m = [
        1., 0., 0., 0., 0.,
        0., 1., 0., 0., 0.,
        0., 0., 1., 0., 0.,
        0., 0., 0., 1., 0.,
    ];
    match kind.as_str() {
        "matrix" => {
            if vals.is_empty() {
                return Some(m);
            }
            if vals.len() != 20 {
                return None;
            }
            m.copy_from_slice(&vals);
            Some(m)
        }
        "saturate" => {
            let s = vals.first().copied().unwrap_or(1.0);
            let rgb = [0.213, 0.715, 0.072, 0.213, 0.715, 0.072, 0.213, 0.715, 0.072];
            for i in 0..9 {
                let v = &mut m[i / 3 * 5 + i % 3];
                *v += (1.0 - s) * (rgb[i] - *v);
            }
            Some(m)
        }
        "huerotate" => {
            let deg = vals.first().copied().unwrap_or(0.0);
            let (sin, cos) = deg.to_radians().sin_cos();
            let luma = [0.213, 0.715, 0.072];
            let skew = [-0.213, -0.715, 0.928, 0.143, 0.140, -0.283, -0.787, 0.715, 0.072];
            for i in 0..9 {
                let v = &mut m[i / 3 * 5 + i % 3];
                let l = luma[i % 3];
                *v = l + cos * (*v - l) + sin * skew[i];
            }
            Some(m)
        }
        "luminancetoalpha" => Some([
            0., 0., 0., 0., 0.,
            0., 0., 0., 0., 0.,
            0., 0., 0., 0., 0.,
            0.2125, 0.7154, 0.0721, 0., 0.,
        ]),
        // An invalid `type` takes the lacuna value, `matrix`, here without values: the identity.
        _ => Some(m),
    }
}

/// The first light source child of a lighting primitive, `None` when it has none.
fn parse_light_source(arena: &XmlArena, node: &XmlArenaNode) -> Option<LightSource> {
    for &cid in &node.children {
        let ch = &arena.nodes[cid];
        match ch.tag.as_str() {
            "fedistantlight" => {
                return Some(LightSource::Distant {
                    azimuth_deg: ch.attr("azimuth").and_then(parse_f32).unwrap_or(0.0),
                    elevation_deg: ch.attr("elevation").and_then(parse_f32).unwrap_or(0.0),
                });
            }
            "fepointlight" => {
                return Some(LightSource::Point {
                    x: ch.attr("x").and_then(parse_f32).unwrap_or(0.0),
                    y: ch.attr("y").and_then(parse_f32).unwrap_or(0.0),
                    z: ch.attr("z").and_then(parse_f32).unwrap_or(0.0),
                });
            }
            "fespotlight" => {
                return Some(LightSource::Spot {
                    x: ch.attr("x").and_then(parse_f32).unwrap_or(0.0),
                    y: ch.attr("y").and_then(parse_f32).unwrap_or(0.0),
                    z: ch.attr("z").and_then(parse_f32).unwrap_or(0.0),
                    points_at_x: ch.attr("pointsatx").and_then(parse_f32).unwrap_or(0.0),
                    points_at_y: ch.attr("pointsaty").and_then(parse_f32).unwrap_or(0.0),
                    points_at_z: ch.attr("pointsatz").and_then(parse_f32).unwrap_or(0.0),
                    specular_exponent: ch.attr("specularexponent").and_then(parse_f32).unwrap_or(1.0).max(0.0),
                    limiting_cone_angle: ch.attr("limitingconeangle").and_then(parse_f32),
                });
            }
            _ => {}
        }
    }
    None
}

/// The computed `font-size` of element `idx`: each ancestor's from the root down, `em` and
/// percentages against its parent's, from the initial 16px.
fn computed_font_size(arena: &XmlArena, idx: usize, rules: &[CssRule]) -> f32 {
    let mut chain = vec![idx];
    while let Some(p) = arena.nodes[*chain.last().expect("one element")].parent {
        chain.push(p);
    }
    chain.iter().rev().fold(16.0, |parent, &i| {
        let (props, _) = collect_element_props(arena, i, rules);
        props.get("font-size").and_then(|s| parse_len(s)).map_or(parent, |l| {
            l.resolve_ctx(crate::values::LenContext { basis: parent, font_size: parent, root_font_size: 16.0 })
        })
    })
}

/// The `color-interpolation-filters` of element `idx`: its own value, else the nearest
/// ancestor's (the property inherits), else the initial `linearRGB`.
fn inherited_interp(arena: &XmlArena, idx: usize, rules: &[CssRule]) -> ColorInterp {
    let mut cur = arena.nodes[idx].parent;
    while let Some(i) = cur {
        let (props, _) = collect_element_props(arena, i, rules);
        if let Some(v) = parse_interp(props.get("color-interpolation-filters").map(String::as_str)) {
            return v;
        }
        cur = arena.nodes[i].parent;
    }
    ColorInterp::LinearRgb
}

/// Parses a `<filter>` element in `arena` into a complete `SvgFilterDef`.
pub fn parse_filter_def(arena: &XmlArena, idx: usize, rules: &[CssRule]) -> SvgFilterDef {
    let el = &arena.nodes[idx];
    let id = el.attr("id").unwrap_or("").to_owned();
    let (props, _) = collect_element_props(arena, idx, rules);
    let filter_color = props.get("color").and_then(|s| parse_color_with_current(s, (0.0, 0.0, 0.0, 1.0)));
    let mut prims = Vec::new();

    for &cid in &el.children {
        let c = &arena.nodes[cid];
        let (cp, _) = collect_element_props(arena, cid, rules);
        let local_color = cp
            .get("color")
            .and_then(|s| parse_color_with_current(s, filter_color.unwrap_or((0.0, 0.0, 0.0, 1.0))))
            .or(filter_color);
        let parse_prop_color = |prop: &str, default: (f32, f32, f32, f32)| -> (Option<(f32, f32, f32, f32)>, bool, bool) {
            let raw = cp.get(prop).or_else(|| props.get(prop)).map(|s| s.trim());
            match raw {
                Some(s) if s.eq_ignore_ascii_case("currentcolor") => (None, true, true),
                Some(s) => {
                    let tainted = s.to_ascii_lowercase().contains("currentcolor");
                    let cur = local_color.unwrap_or(default);
                    (parse_color_with_current(s, cur).or(Some(default)), false, tainted)
                }
                None => (Some(default), false, false),
            }
        };
        let kind = match c.tag.as_str() {
            "feflood" => {
                let (color, current_color, tainted) = parse_prop_color("flood-color", (0.0, 0.0, 0.0, 1.0));
                let opacity = cp.get("flood-opacity").and_then(|s| parse_alpha(s)).unwrap_or(1.0);
                PrimKind::Flood { color, current_color, local_color, tainted, opacity }
            }
            "feoffset" => PrimKind::Offset {
                dx: c.attr("dx").and_then(parse_f32).unwrap_or(0.0),
                dy: c.attr("dy").and_then(parse_f32).unwrap_or(0.0),
            },
            "fecolormatrix" => {
                let Some(m) = parse_color_matrix(c) else { continue };
                PrimKind::ColorMatrix(m)
            }
            "fegaussianblur" => {
                let (sx, sy) = parse_pair(c.attr("stddeviation"), 0.0);
                PrimKind::GaussianBlur { sx: sx.max(0.0), sy: sy.max(0.0), edge_mode: parse_edge_mode(c.attr("edgemode").or(Some("none"))) }
            }
            "fedropshadow" => {
                let (color, current_color, tainted) = parse_prop_color("flood-color", (0.0, 0.0, 0.0, 1.0));
                let opacity = cp.get("flood-opacity").and_then(|s| parse_alpha(s)).unwrap_or(1.0);
                let (sx, sy) = parse_pair(c.attr("stddeviation"), 2.0);
                PrimKind::DropShadow {
                    dx: c.attr("dx").and_then(parse_f32).unwrap_or(2.0),
                    dy: c.attr("dy").and_then(parse_f32).unwrap_or(2.0),
                    sx: sx.max(0.0),
                    sy: sy.max(0.0),
                    color, current_color, local_color, tainted, opacity,
                }
            }
            "fecomposite" => {
                let op = match c.attr("operator").unwrap_or("over").trim().to_ascii_lowercase().as_str() {
                    "in" => CompOp::In,
                    "out" => CompOp::Out,
                    "atop" => CompOp::Atop,
                    "xor" => CompOp::Xor,
                    "lighter" => CompOp::Lighter,
                    "arithmetic" => CompOp::Arithmetic(
                        c.attr("k1").and_then(parse_f32).unwrap_or(0.0),
                        c.attr("k2").and_then(parse_f32).unwrap_or(0.0),
                        c.attr("k3").and_then(parse_f32).unwrap_or(0.0),
                        c.attr("k4").and_then(parse_f32).unwrap_or(0.0),
                    ),
                    _ => CompOp::Over,
                };
                PrimKind::Composite { op }
            }
            "feblend" => PrimKind::Blend { mode: parse_blend_mode(c.attr("mode")) },
            "femerge" => {
                let inputs = c.children.iter()
                    .map(|&id| &arena.nodes[id])
                    .filter(|n| n.tag == "femergenode")
                    .map(|n| n.attr("in").map(str::to_owned))
                    .collect();
                PrimKind::Merge { inputs }
            }
            "fecomponenttransfer" => {
                let mut funcs = [TransferFunc::Identity, TransferFunc::Identity, TransferFunc::Identity, TransferFunc::Identity];
                for &ch_id in &c.children {
                    let ch = &arena.nodes[ch_id];
                    match ch.tag.as_str() {
                        "fefuncr" => funcs[0] = parse_transfer_func(ch),
                        "fefuncg" => funcs[1] = parse_transfer_func(ch),
                        "fefuncb" => funcs[2] = parse_transfer_func(ch),
                        "fefunca" => funcs[3] = parse_transfer_func(ch),
                        _ => {}
                    }
                }
                PrimKind::ComponentTransfer { funcs }
            }
            "fetile" => PrimKind::Tile,
            "feimage" => PrimKind::Image {
                href: c.attr("href").unwrap_or("").trim().to_owned(),
                par: c.attr("preserveaspectratio").map(parse_preserve_aspect_ratio).unwrap_or_default(),
            },
            "fedisplacementmap" => PrimKind::DisplacementMap {
                scale: c.attr("scale").and_then(parse_f32).unwrap_or(0.0),
                x_sel: parse_chan(c.attr("xchannelselector")),
                y_sel: parse_chan(c.attr("ychannelselector")),
            },
            "femorphology" => {
                let (rx, ry) = parse_pair(c.attr("radius"), 0.0);
                PrimKind::Morphology {
                    dilate: c.attr("operator").is_some_and(|v| v.trim().eq_ignore_ascii_case("dilate")),
                    rx: rx.max(0.0),
                    ry: ry.max(0.0),
                }
            }
            "feconvolvematrix" => {
                let (ox_f, oy_f) = parse_pair(c.attr("order"), 3.0);
                let (ox, oy) = ((ox_f.round() as usize).clamp(1, 15), (oy_f.round() as usize).clamp(1, 15));
                let kernel = c.attr("kernelmatrix").map(parse_nums).unwrap_or_default();
                if kernel.len() != ox * oy {
                    continue;
                }
                let sum: f32 = kernel.iter().sum();
                let divisor = c.attr("divisor").and_then(parse_f32).filter(|d| *d != 0.0)
                    .unwrap_or(if sum.abs() > 1e-6 { sum } else { 1.0 });
                let bias = c.attr("bias").and_then(parse_f32).unwrap_or(0.0);
                let tx = c.attr("targetx").and_then(parse_f32).map_or(ox / 2, |v| (v.floor().max(0.0) as usize).min(ox - 1));
                let ty = c.attr("targety").and_then(parse_f32).map_or(oy / 2, |v| (v.floor().max(0.0) as usize).min(oy - 1));
                let preserve_alpha = c.attr("preservealpha").is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
                PrimKind::ConvolveMatrix { ox, oy, kernel, divisor, bias, tx, ty, edge: parse_edge_mode(c.attr("edgemode")), preserve_alpha }
            }
            "fediffuselighting" | "fespecularlighting" => {
                let specular = c.tag == "fespecularlighting";
                let (color, current_color, tainted) = parse_prop_color("lighting-color", (1.0, 1.0, 1.0, 1.0));
                let k = c.attr(if specular { "specularconstant" } else { "diffuseconstant" })
                    .and_then(parse_f32).unwrap_or(1.0).max(0.0);
                let exp = c.attr("specularexponent").and_then(parse_f32).unwrap_or(1.0).clamp(1.0, 128.0);
                let surface_scale = c.attr("surfacescale").and_then(parse_f32).unwrap_or(1.0);
                let light = parse_light_source(arena, c);
                PrimKind::Lighting { specular, color, current_color, local_color, tainted, surface_scale, k, exp, light }
            }
            "feturbulence" => {
                // A negative frequency on either axis is an error: the attribute takes its
                // initial value, 0 on both axes.
                let (fx, fy) = parse_pair(c.attr("basefrequency"), 0.0);
                let (fx, fy) = if fx < 0.0 || fy < 0.0 || !fx.is_finite() || !fy.is_finite() { (0.0, 0.0) } else { (fx, fy) };
                let oct = c.attr("numoctaves").and_then(parse_f32).map_or(1, |v| (v.round().max(1.0) as u32).min(16));
                let seed = c.attr("seed").and_then(parse_f32).unwrap_or(0.0);
                let stitch_tiles = c.attr("stitchtiles").is_some_and(|v| v.trim().eq_ignore_ascii_case("stitch"));
                let kind = if c.attr("type").is_some_and(|v| v.trim().eq_ignore_ascii_case("fractalnoise")) {
                    TurbulenceType::FractalNoise
                } else {
                    TurbulenceType::Turbulence
                };
                PrimKind::Turbulence { base_freq_x: fx, base_freq_y: fy, num_octaves: oct, seed, stitch_tiles, kind }
            }
            _ => continue,
        };
        prims.push(SvgFilterPrim {
            in1: c.attr("in").map(str::to_owned),
            in2: c.attr("in2").map(str::to_owned),
            result: c.attr("result").map(str::to_owned),
            x: c.attr("x").and_then(parse_len),
            y: c.attr("y").and_then(parse_len),
            width: c.attr("width").and_then(parse_len),
            height: c.attr("height").and_then(parse_len),
            interp: parse_interp(cp.get("color-interpolation-filters").map(String::as_str)),
            kind,
        });
    }

    SvgFilterDef {
        id,
        units: parse_units(el.attr("filterunits"), SvgUnits::ObjectBoundingBox),
        prim_units: parse_units(el.attr("primitiveunits"), SvgUnits::UserSpaceOnUse),
        x: el.attr("x").and_then(parse_len).unwrap_or(SvgLen::Pct(-10.0)),
        y: el.attr("y").and_then(parse_len).unwrap_or(SvgLen::Pct(-10.0)),
        width: el.attr("width").and_then(parse_len).unwrap_or(SvgLen::Pct(120.0)),
        height: el.attr("height").and_then(parse_len).unwrap_or(SvgLen::Pct(120.0)),
        interp: parse_interp(props.get("color-interpolation-filters").map(String::as_str))
            .unwrap_or_else(|| inherited_interp(arena, idx, rules)),
        prims,
        font_size: computed_font_size(arena, idx, rules),
    }
}
