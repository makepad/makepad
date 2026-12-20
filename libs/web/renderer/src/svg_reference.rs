//! SVG filter graphs and the coverage of `clip-path: url(#c)` and `mask: url(#m)`.
//!
//! The reference rasterizer evaluates the named element over a white box. Its alpha is the
//! coverage that the layer of the clipped or masked box is composited with, as a basic shape's
//! is. Coverage is kept by its place about the box's own origin, not the viewport's: a box that
//! scrolls, or repeats at the same size, takes a cut of the coverage it has.
//!
//! Percentages in `userSpaceOnUse` geometry resolve against the rasterized tile, and `<text>` in
//! a reference takes the rasterizer's built-in face.
#![forbid(unsafe_code)]

use crate::affine::{Affine, ColorMatrix};
use crate::draw_web_fx::{fx_passes, transfer_width, FxPass, FxPassKind, SvgOp};
use crate::image_store::WebResourceStore;
use crate::paint_plan::{expand, intersect, union_rect, FxStage, MaskShape};
use crate::wt;
use makepad_svg::filter::{parse_filter_list, ColorInterp, CompOp, PrimKind, SvgFilterDef, SvgFilterStep};
use makepad_svg::values::SvgUnits;
use makepad_web_paint::software::{css_filter_op_to_ops, svg_blend_to_web, svg_filter_color, svg_filter_region, svg_primitive_regions};
use makepad_web_paint::{rasterize_surface, SoftwareResources};
use makepad_widgets::*;
use std::collections::HashMap;
use std::sync::Arc;

/// Lowered once at measurement. The layer pool funds the source and all passes
/// together. A graph may branch, but the order of its primitives is topological.
#[derive(Debug, PartialEq)]
pub(crate) struct SvgGraph {
    pub passes: Vec<FxPass>,
    pub capture: wt::Rect,
    pub output: wt::Rect,
    pub reach: wt::Size,
    pub unsupported: bool,
}

#[derive(Clone, Copy)]
struct Input {
    slot: usize,
    space: ColorInterp,
}

impl SvgGraph {
    pub(crate) fn compile(filter: &wt::SvgFilterData, source: Option<&crate::WebSvg>, xf: Affine, dpi: f32,
        pass_budget: usize) -> Option<Self> {
        let c = filter.current_color;
        let color = (c.r as f32 / 255., c.g as f32 / 255., c.b as f32 / 255., c.a as f32 / 255.);
        let steps = parse_filter_list(&filter.filter, color);
        if steps.is_empty() || xf.is_singular() { return None; }
        let bbox = xf.map_bounds(filter.bbox);
        let mut graph = Self { passes: Vec::new(), capture: bbox, output: bbox, reach: wt::Size::ZERO, unsupported: false };
        // An unresolved URL invalidates the entire list, including any CSS functions.
        for step in steps {
            if graph.passes.len() >= pass_budget { graph.unsupported = true; break; }
            match step {
                SvgFilterStep::Css { op, .. } => {
                    for op in css_filter_op_to_ops(op) { graph.css(op, xf, dpi); }
                }
                SvgFilterStep::Url(id) => {
                    graph.definition(source?.doc.defs.filter_defs.get(&id)?, filter, color, xf, dpi, pass_budget);
                }
                SvgFilterStep::DataUrl { svg_src, id } => {
                    let doc = makepad_svg::parse_svg_with(&svg_src, &makepad_svg::SvgParseOptions::web()).ok()?;
                    graph.definition(doc.defs.filter_defs.get(&id)?, filter, color, xf, dpi, pass_budget);
                }
            }
        }
        Some(graph)
    }

    fn write(&mut self, kind: FxPassKind, a: usize, b: usize, region: Option<wt::Rect>) -> usize {
        let mut pass = FxPass::new(kind, (1., 1.));
        pass.inputs = Some([a, b]);
        pass.region = region;
        self.passes.push(pass);
        self.passes.len()
    }

    fn convert(&mut self, input: Input, target: ColorInterp) -> usize {
        if input.space == target { return input.slot; }
        self.write(FxPassKind::Svg(SvgOp::Convert(target)), input.slot, 0, None)
    }

    fn matrix(&mut self, input: usize, matrix: [f32; 20], region: Option<wt::Rect>) -> usize {
        let out = self.write(FxPassKind::Copy, input, 0, region);
        self.passes[out - 1].pre = Some(Arc::new(ColorMatrix(matrix)));
        out
    }

    fn grow(&mut self, offset: wt::Point, sigma: wt::Size, dpi: f32) -> wt::Size {
        let pad = wt::Size::new(offset.x.abs() + 3. * sigma.width + 1. / dpi,
            offset.y.abs() + 3. * sigma.height + 1. / dpi);
        let limit = wt::MAX_FILTER_REACH_PX / dpi;
        self.reach.width = (self.reach.width + pad.width).min(limit);
        self.reach.height = (self.reach.height + pad.height).min(limit);
        pad
    }

    /// Reuse the same bounded triple-box passes as CSS blur, upsampling before
    /// publishing the named output so every graph edge is on the source grid.
    fn blur(&mut self, input: usize, sigma: wt::Size, dpi: f32, region: Option<wt::Rect>) -> usize {
        let chain = fx_passes(&[FxStage::Blur { sigma }], dpi);
        self.unsupported |= chain.too_large;
        let mut last = input;
        for mut pass in chain.passes {
            pass.inputs = Some([last, 0]);
            self.passes.push(pass);
            last = self.passes.len();
        }
        if last == input || self.passes[last - 1].scale != (1., 1.) {
            return self.write(FxPassKind::Copy, last, 0, region);
        }
        self.passes[last - 1].region = region;
        last
    }

    fn css(&mut self, op: wt::FilterOp, xf: Affine, dpi: f32) {
        let source = self.passes.len();
        let sigma = |s: f32| wt::Size::new(s * xf.a.hypot(xf.c), s * xf.b.hypot(xf.d));
        let pad = match op {
            wt::FilterOp::ColorMatrix(m) => { self.matrix(source, m, None); return; }
            wt::FilterOp::Blur(s) => {
                self.blur(source, sigma(s), dpi, None);
                self.grow(wt::Point::ZERO, sigma(s), dpi)
            }
            wt::FilterOp::DropShadow { offset: p, blur, color } => {
                let offset = wt::Point::new(xf.a * p.x + xf.c * p.y, xf.b * p.x + xf.d * p.y);
                let blurred = self.blur(source, sigma(blur), dpi, None);
                let dev = wt::Point::new(offset.x * dpi, offset.y * dpi);
                self.write(FxPassKind::Shadow { offset: dev, color }, blurred, source, None);
                self.grow(offset, sigma(blur), dpi)
            }
        };
        self.output = expand(self.output, pad);
        self.capture = union_rect(self.capture, self.output);
    }

    fn definition(&mut self, def: &SvgFilterDef, filter: &wt::SvgFilterData, color: (f32, f32, f32, f32),
        xf: Affine, dpi: f32, pass_budget: usize) {
        use FxPassKind::Svg;
        let b = filter.bbox;
        let bbox = wt::Rect::new(0., 0., b.width, b.height);
        let basis = (filter.bounds.width, filter.bounds.height);
        let local = xf.then_inner(&Affine::translation(b.x, b.y));
        let map = |rect| {
            let r = local.map_bounds(rect);
            let lo = |v: f32| if xf.is_axis_aligned() { (v * dpi).round() / dpi } else { (v * dpi).floor() / dpi };
            let hi = |v: f32| if xf.is_axis_aligned() { (v * dpi).round() / dpi } else { (v * dpi).ceil() / dpi };
            wt::Rect::new(lo(r.x), lo(r.y), hi(r.right()) - lo(r.x), hi(r.bottom()) - lo(r.y))
        };
        let region = map(svg_filter_region(def, bbox, basis));
        self.output = region;
        self.capture = union_rect(self.capture, region);
        let (ux, uy) = if def.prim_units == SvgUnits::ObjectBoundingBox { (bbox.width, bbox.height) } else { (1., 1.) };
        let (scale_x, scale_y) = xf.scale_axes();
        let sigma = |x: f32, y: f32| wt::Size::new(x * ux * scale_x, y * uy * scale_y);
        let offset = |x: f32, y: f32| wt::Point::new(xf.a * x * ux + xf.c * y * uy, xf.b * x * ux + xf.d * y * uy);
        let source = Input { slot: self.passes.len(), space: ColorInterp::Srgb };
        let mut last = source;
        let mut named = HashMap::new();
        let mut alpha = None;
        if def.prims.is_empty() {
            self.write(Svg(SvgOp::Flood([0.; 4])), 0, 0, None);
            return;
        }
        for (prim, sub) in def.prims.iter().zip(svg_primitive_regions(def, bbox, basis)) {
            if self.passes.len() >= pass_budget { self.unsupported = true; return; }
            let clip = Some(intersect(region, map(sub)));
            let space = prim.interp.unwrap_or(def.interp);
            let mut input = |graph: &mut Self, name: Option<&str>| {
                let from = match name {
                    Some("SourceGraphic") => source,
                    Some("SourceAlpha") => return *alpha.get_or_insert_with(||
                        graph.write(Svg(SvgOp::Alpha), source.slot, 0, Some(region))),
                    Some(id) => named.get(id).copied().unwrap_or(last),
                    None => last,
                };
                let slot = graph.convert(from, space);
                // Only offset samples the unclipped SourceGraphic. A blur reads
                // neighbouring texels, so cut its source before the first tap.
                if from.slot == source.slot && matches!(prim.kind, PrimKind::GaussianBlur { .. } | PrimKind::DropShadow { .. }) {
                    if slot == from.slot { return graph.write(FxPassKind::Copy, slot, 0, Some(region)); }
                    graph.passes[slot - 1].region = Some(region);
                }
                slot
            };
            let a = prim.in1.as_deref();
            let slot = match &prim.kind {
                PrimKind::Flood { color: base, current_color, local_color, opacity, .. } => {
                    let base = if *current_color { Some(local_color.unwrap_or(color)) } else { *base };
                    let pixel = base.map_or([0.; 4], |c| svg_filter_color(c, *opacity, space));
                    self.write(Svg(SvgOp::Flood(pixel)), 0, 0, clip)
                }
                PrimKind::ColorMatrix(m) => {
                    let src = input(self, a);
                    self.matrix(src, *m, clip)
                }
                PrimKind::Offset { dx, dy } => {
                    let src = input(self, a);
                    let off = offset(*dx, *dy);
                    self.grow(off, wt::Size::ZERO, dpi);
                    let dev = wt::Point::new(off.x * dpi, off.y * dpi);
                    self.write(Svg(SvgOp::Offset(dev)), src, 0, clip)
                }
                PrimKind::GaussianBlur { sx, sy, .. } | PrimKind::DropShadow { sx, sy, .. } => {
                    let src = input(self, a);
                    let sigma = sigma(*sx, *sy);
                    if let PrimKind::DropShadow { dx, dy, color: base, current_color, local_color, opacity, .. } = &prim.kind {
                        let off = offset(*dx, *dy);
                        self.grow(off, sigma, dpi);
                        let dev = wt::Point::new((off.x * dpi).round(), (off.y * dpi).round());
                        let base = if *current_color { Some(local_color.unwrap_or(color)) } else { *base };
                        let color = svg_filter_color(base.unwrap_or((0., 0., 0., 1.)), *opacity, space);
                        let blurred = self.blur(src, sigma, dpi, Some(region));
                        self.write(Svg(SvgOp::Shadow(dev, color)), blurred, src, clip)
                    } else {
                        self.grow(wt::Point::ZERO, sigma, dpi);
                        self.blur(src, sigma, dpi, clip)
                    }
                }
                PrimKind::Blend { .. } | PrimKind::Composite { .. } => {
                    let src = input(self, a);
                    let dst = input(self, prim.in2.as_deref());
                    let op = match prim.kind {
                        PrimKind::Blend { mode } => SvgOp::Blend(svg_blend_to_web(mode)),
                        PrimKind::Composite { op } => SvgOp::Composite(op),
                        _ => unreachable!(),
                    };
                    self.write(Svg(op), src, dst, clip)
                }
                PrimKind::ComponentTransfer { funcs } => {
                    let src = input(self, a);
                    if transfer_width(funcs) > 8190 {
                        self.unsupported = true;
                        return;
                    }
                    self.write(Svg(SvgOp::Transfer(Arc::new(funcs.clone()))), src, 0, clip)
                }
                PrimKind::Merge { inputs } => {
                    let mut merged = None;
                    for name in inputs {
                        if self.passes.len() >= pass_budget { self.unsupported = true; return; }
                        let src = input(self, name.as_deref());
                        merged = Some(match merged {
                            None => src,
                            Some(dst) => self.write(Svg(SvgOp::Composite(CompOp::Over)), src, dst, clip),
                        });
                    }
                    match merged {
                        Some(slot) if inputs.len() == 1 => self.write(FxPassKind::Copy, slot, 0, clip),
                        Some(slot) => slot,
                        None => self.write(Svg(SvgOp::Flood([0.; 4])), 0, 0, clip),
                    }
                }
                _ => { self.unsupported = true; return; }
            };
            last = Input { slot, space };
            if let Some(name) = &prim.result { named.insert(name.as_str(), last); }
        }
        self.convert(last, ColorInterp::Srgb);
    }
}

/// The side of the tiles coverage is evaluated in: the rasterizer holds several copies of one.
const TILE: i32 = 1024;
/// The most pixels evaluated beyond those a layer needs now.
const MAX_AHEAD: i64 = 4096 * 4096;
/// Coverage that this many paints did not use is dropped.
const KEEP_PAINTS: u64 = 8;

/// Device pixels `[left, top, right, bottom)`.
type Area = [i32; 4];

fn size(a: Area) -> (i32, i32) {
    (a[2].saturating_sub(a[0]).max(0), a[3].saturating_sub(a[1]).max(0))
}

fn texels(a: Area) -> i64 {
    let (w, h) = size(a);
    i64::from(w) * i64::from(h)
}

fn contains(a: Area, b: Area) -> bool {
    a[0] <= b[0] && a[1] <= b[1] && a[2] >= b[2] && a[3] >= b[3]
}

fn union(a: Area, b: Area) -> Area {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

/// What the coverage over a layer is.
pub(crate) enum Coverage {
    /// A clip that names nothing does not clip.
    Whole,
    /// A mask that names nothing is transparent black.
    Nothing,
    /// A byte per pixel of the layer.
    Texture(Texture),
}

/// What a reference draws, apart from where its box is.
#[derive(Clone, Debug, PartialEq)]
struct Key {
    svg: wt::SvgHandle,
    generation: u64,
    id: String,
    /// `None` for a clip; for a mask, the mode it is read in.
    mask: Option<Option<bool>>,
    size: wt::Size,
    /// The box's axes in device pixels, and where its origin is within a pixel.
    axes: [f32; 4],
    phase: wt::Point,
}

impl Key {
    /// The coverage of `area`, in device pixels from the pixel that holds the box's origin.
    fn rasterize(&self, res: &SoftwareResources, area: Area) -> Vec<u8> {
        let (w, h) = size(area);
        let mut out = vec![0u8; w as usize * h as usize];
        // Tiles of one size, so that percentages resolve alike in all of them.
        let (tw, th) = (w.min(TILE), h.min(TILE));
        for y in (0..h).step_by(TILE as usize) {
            for x in (0..w).step_by(TILE as usize) {
                let tile = self.tile(res, (area[0] + x, area[1] + y), (tw, th));
                let (cw, ch) = (tw.min(w - x) as usize, th.min(h - y) as usize);
                for row in 0..ch {
                    let dst = (y as usize + row) * w as usize + x as usize;
                    let src = &tile[row * tw as usize * 4..][..cw * 4];
                    for (d, px) in out[dst..dst + cw].iter_mut().zip(src.chunks_exact(4)) { *d = px[3]; }
                }
            }
        }
        out
    }

    fn tile(&self, res: &SoftwareResources, at: (i32, i32), (w, h): (i32, i32)) -> Vec<u8> {
        use wt::DisplayItem::*;
        let [a, b, c, d] = self.axes;
        let xf = Affine::from_array([a, b, c, d, self.phase.x - at.0 as f32, self.phase.y - at.1 as f32]);
        let mut list = wt::DisplayList { viewport: wt::Size::new(w as f32, h as f32), background: wt::Color::TRANSPARENT, ..Default::default() };
        let bbox = wt::Rect::new(0., 0., self.size.width, self.size.height);
        // `Key::new` lets no transform through that has no inverse.
        let all = xf.invert().map_or(wt::Rect::ZERO, |inv| inv.map_bounds(wt::Rect::new(-2., -2., w as f32 + 4., h as f32 + 4.)));
        let (push, pop) = match self.mask {
            None => (wt::DisplayItem::from(wt::SvgClipPathData { bbox, svg: self.svg, clip_id: self.id.clone() }), PopClip),
            Some(luminance) => (wt::DisplayItem::from(wt::SvgMaskData { bounds: all, bbox, svg: self.svg,
                mask_id: self.id.clone(), luminance }), PopMask),
        };
        list.items = vec![PushTransform(xf.to_array()), push,
            FillRect { rect: all, color: wt::Color::WHITE, radii: wt::BorderRadii::ZERO }, pop, PopTransform];
        rasterize_surface(&list, res).rgba
    }
}

struct Raster {
    key: Key,
    area: Area,
    coverage: Vec<u8>,
    /// The parts of it that layers sample, with the paint that last used each.
    cuts: Vec<(Area, Texture, u64)>,
    used: u64,
}

impl Raster {
    fn cut(&mut self, cx: &mut Cx, area: Area, paint: u64) -> Texture {
        self.used = paint;
        if let Some((_, texture, used)) = self.cuts.iter_mut().find(|(at, ..)| *at == area) {
            *used = paint;
            return texture.clone();
        }
        let (w, h) = size(area);
        let stride = size(self.area).0 as usize;
        let mut data = Vec::with_capacity(w as usize * h as usize);
        for y in area[1]..area[3] {
            let at = (y - self.area[1]) as usize * stride + (area[0] - self.area[0]) as usize;
            data.extend_from_slice(&self.coverage[at..at + w as usize]);
        }
        let texture = Texture::new_with_format(cx, TextureFormat::VecRu8 { width: w as usize, height: h as usize,
            data: Some(data), unpack_row_length: None, updated: TextureUpdated::Full });
        self.cuts.push((area, texture.clone(), paint));
        texture
    }
}

/// The coverage of the SVG references drawn lately.
#[derive(Default)]
pub(crate) struct SvgCoverage {
    rasters: Vec<Raster>,
    paint: u64,
}

impl SvgCoverage {
    pub(crate) fn next_frame(&mut self) {
        self.paint += 1;
        let paint = self.paint;
        self.rasters.retain_mut(|raster| {
            raster.cuts.retain(|(.., used)| paint - used <= 2);
            paint - raster.used <= KEEP_PAINTS
        });
    }

    pub(crate) fn clear(&mut self) { self.rasters.clear(); }

    /// The coverage of `shape`, whose box `xf` maps to the viewport, over the `px` device pixels
    /// from `first`, counted from the viewport's origin.
    pub(crate) fn over(&mut self, cx: &mut Cx, res: &WebResourceStore, shape: MaskShape, xf: Affine, first: (i32, i32),
        px: (u32, u32), dpi: f32) -> Coverage {
        let (svg, id, bbox, mask) = match shape {
            MaskShape::Shape(_) | MaskShape::Box(_) => return Coverage::Whole,
            MaskShape::SvgClip(clip) => (clip.svg, &clip.clip_id, clip.bbox, None),
            MaskShape::SvgMask(mask) => (mask.svg, &mask.mask_id, mask.bbox, Some(mask.luminance)),
        };
        let named = res.svg(svg).filter(|source| {
            let defs = &source.doc.defs;
            if mask.is_some() { defs.masks.contains_key(id) } else { defs.clip_paths.contains_key(id) }
        });
        let Some(source) = named else { return if mask.is_some() { Coverage::Nothing } else { Coverage::Whole } };
        let origin = xf.map_point(wt::Point::new(bbox.x, bbox.y));
        let (ox, oy) = (origin.x * dpi, origin.y * dpi);
        if xf.is_singular() || !ox.is_finite() || !oy.is_finite() { return Coverage::Nothing; }
        // A 16th of a pixel moves an edge by less than its antialiasing shows.
        let split = |v: f32| { let v = (v * 16.0).round() / 16.0; (v.floor() as i32, v - v.floor()) };
        let ((ax, px_x), (ay, px_y)) = (split(ox), split(oy));
        let key = Key { svg, generation: source.generation, id: id.clone(), mask, size: wt::Size::new(bbox.width, bbox.height),
            axes: [xf.a, xf.b, xf.c, xf.d].map(|v| v * dpi), phase: wt::Point::new(px_x, px_y) };
        let (left, top) = (first.0.saturating_sub(ax), first.1.saturating_sub(ay));
        let area = [left, top, left.saturating_add(px.0 as i32), top.saturating_add(px.1 as i32)];

        let at = self.rasters.iter().position(|raster| raster.key == key);
        if let Some(raster) = at.map(|i| &mut self.rasters[i]).filter(|raster| contains(raster.area, area)) {
            return Coverage::Texture(raster.cut(cx, area, self.paint));
        }
        let known = at.map(|i| self.rasters.swap_remove(i).area);
        let wanted = ahead(&key, area, known);
        let mut software = SoftwareResources::default();
        software.put_svg_doc(svg, source.doc.clone());
        let mut raster = Raster { coverage: key.rasterize(&software, wanted), key, area: wanted, cuts: Vec::new(), used: self.paint };
        let texture = raster.cut(cx, area, self.paint);
        self.rasters.push(raster);
        Coverage::Texture(texture)
    }
}

/// The area to evaluate when a layer needs `area`: the whole box with what was `known`, so that
/// scrolling it evaluates nothing more. Of a box too large for that, half a layer more each way.
fn ahead(key: &Key, area: Area, known: Option<Area>) -> Area {
    let [a, b, c, d] = key.axes;
    let xf = Affine::from_array([a, b, c, d, key.phase.x, key.phase.y]);
    let r = xf.map_bounds(wt::Rect::new(0., 0., key.size.width, key.size.height));
    let whole = [r.x.floor() as i32, r.y.floor() as i32, r.right().ceil() as i32, r.bottom().ceil() as i32];
    let all = union(union(whole, area), known.unwrap_or(area));
    if texels(all) <= MAX_AHEAD { return all; }
    let (w, h) = size(area);
    let near = [area[0].saturating_sub(w / 2).max(all[0]), area[1].saturating_sub(h / 2).max(all[1]),
        area[2].saturating_add(w / 2).min(all[2]), area[3].saturating_add(h / 2).min(all[3])];
    if texels(near) <= MAX_AHEAD { near } else { area }
}

#[cfg(test)]
#[path = "svg_reference_tests.rs"]
mod tests;
