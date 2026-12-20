#![forbid(unsafe_code)]
//! A filter's named inputs bind once, in document order. For each output tile,
//! walk the graph backwards to find the required input pixels. Coordinates stay
//! in device space, including across tile edges and nonlocal operations.

use super::{intersect, pixel_bounds, svg_primitive_regions, union_bounds, EdgeMode, PrimKind, Rect, Space, SvgFilterDef, SvgUnits};
use makepad_web_types::MAX_FILTER_REACH_PX;
use std::collections::HashMap;

pub(super) type Bounds = [i32; 4];

pub(super) fn reach([l, t, r, b]: Bounds) -> Bounds {
    let n = MAX_FILTER_REACH_PX as i32;
    [l - n, t - n, r + n, b + n]
}

#[derive(Clone, Copy)]
pub(super) enum Input {
    Source,
    Alpha,
    Result(usize),
}

pub(super) struct Stage {
    pub rect: Rect,
    pub region: Bounds,
    pub inputs: Vec<Input>,
    pub release: Vec<usize>,
}

pub(super) struct Graph {
    pub region: Bounds,
    pub stages: Vec<Stage>,
    pub scale: (f32, f32),
    pub device: (f32, f32),
    pub space: Space,
}

impl Graph {
    pub fn new(def: &SvgFilterDef, bbox: Rect, basis: (f32, f32), region: Bounds, space: Space) -> Self {
        let scale = if def.prim_units == SvgUnits::ObjectBoundingBox { (bbox.width, bbox.height) } else { (1.0, 1.0) };
        let m = space.m;
        let device = (scale.0 * m[0].hypot(m[1]).max(1e-4), scale.1 * m[2].hypot(m[3]).max(1e-4));
        let mut stages = Vec::with_capacity(def.prims.len());
        let mut names = HashMap::new();
        let mut final_read = vec![None; def.prims.len()];
        for (i, (p, rect)) in def.prims.iter().zip(svg_primitive_regions(def, bbox, basis)).enumerate() {
            let previous = i.checked_sub(1).map_or(Input::Source, Input::Result);
            let mut bind = |name: &Option<String>| {
                let input = match name.as_deref() {
                    Some("SourceGraphic") => Input::Source,
                    Some("SourceAlpha") => Input::Alpha,
                    Some(name) => names.get(name).copied().unwrap_or(previous),
                    None => previous,
                };
                if let Input::Result(j) = input { final_read[j] = Some(i); }
                input
            };
            let inputs = match &p.kind {
                PrimKind::Flood { .. } | PrimKind::Image { .. } | PrimKind::Turbulence { .. } => Vec::new(),
                PrimKind::Merge { inputs } => inputs.iter().map(bind).collect(),
                PrimKind::Composite { .. } | PrimKind::Blend { .. } | PrimKind::DisplacementMap { .. } =>
                    vec![bind(&p.in1), bind(&p.in2)],
                _ => vec![bind(&p.in1)],
            };
            if let Some(name) = &p.result { names.insert(name.as_str(), Input::Result(i)); }
            let sub = pixel_bounds(space.snapped(rect).unwrap_or_else(|| space.device_rect(rect)), 0.0);
            stages.push(Stage { rect, region: intersect(region, sub), inputs, release: Vec::new() });
        }
        for (i, last) in final_read.into_iter().enumerate() {
            if let Some(last) = last { stages[last].release.push(i); }
        }
        Self { region, stages, scale, device, space }
    }

    /// The last slot is the tile, slot zero is the capture from SourceGraphic.
    pub fn required(&self, def: &SvgFilterDef, tile: Bounds, limit: Bounds) -> Vec<Bounds> {
        let mut need = vec![[0; 4]; self.stages.len() + 1];
        need[self.stages.len()] = tile;
        let (sx, sy) = self.device;
        let (ux, uy) = self.scale;
        let m = self.space.m;
        for (i, stage) in self.stages.iter().enumerate().rev() {
            let dst = intersect(need[i + 1], stage.region);
            if dst[0] >= dst[2] || dst[1] >= dst[3] { continue; }
            let offset = |dx: f32, dy: f32| {
                let (x, y) = (dx * ux * m[0] + dy * uy * m[2], dx * ux * m[1] + dy * uy * m[3]);
                [dst[0].saturating_sub(x.ceil() as i32), dst[1].saturating_sub(y.ceil() as i32),
                 dst[2].saturating_sub(x.floor() as i32), dst[3].saturating_sub(y.floor() as i32)]
            };
            let pad = |[l, t, r, b]: Bounds, x: f32, y: f32| {
                let (x, y) = (x.ceil() as i32, y.ceil() as i32);
                [l.saturating_sub(x), t.saturating_sub(y), r.saturating_add(x), b.saturating_add(y)]
            };
            for (slot, &input) in stage.inputs.iter().enumerate() {
                let (index, region) = match input {
                    Input::Result(j) => (j + 1, self.stages[j].region),
                    _ => (0, self.region),
                };
                let wrap = |mut b: Bounds| {
                    for k in 0..2 {
                        if b[k] < region[k] || b[k + 2] > region[k + 2] {
                            b[k] = region[k];
                            b[k + 2] = region[k + 2];
                        }
                    }
                    b
                };
                let area = match def.prims[i].kind {
                    PrimKind::Offset { dx, dy } => offset(dx, dy),
                    PrimKind::GaussianBlur { sx: x, sy: y, edge_mode } => {
                        let b = pad(dst, 3. * x * sx + 1., 3. * y * sy + 1.);
                        if edge_mode == EdgeMode::Wrap { wrap(b) } else { b }
                    }
                    PrimKind::DropShadow { dx, dy, sx: x, sy: y, .. } =>
                        union_bounds(dst, pad(offset(dx, dy), 3. * x * sx + 1., 3. * y * sy + 1.)),
                    PrimKind::ConvolveMatrix { ox, oy, edge, .. } => {
                        let b = pad(dst, ox as f32, oy as f32);
                        if edge == EdgeMode::Wrap { wrap(b) } else { b }
                    }
                    PrimKind::DisplacementMap { scale, .. } if slot == 0 => {
                        let radius = scale.abs() * 0.5;
                        pad(dst, radius * (m[0].abs() * ux + m[2].abs() * uy), radius * (m[1].abs() * ux + m[3].abs() * uy))
                    }
                    PrimKind::Morphology { rx, ry, .. } => pad(dst, rx * sx, ry * sy),
                    PrimKind::Lighting { .. } => pad(dst, 1., 1.),
                    PrimKind::Tile => wrap(dst),
                    _ => dst,
                };
                // Only offset and displacement may read an unclipped SourceGraphic.
                let unclipped = matches!(input, Input::Source) && slot == 0
                    && matches!(def.prims[i].kind, PrimKind::Offset { .. } | PrimKind::DisplacementMap { .. });
                let b = if unclipped { area } else { intersect(area, self.region) };
                need[index] = union_bounds(need[index], intersect(b, limit));
            }
        }
        need
    }
}
