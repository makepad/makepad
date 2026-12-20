//! Compositing pass and texel accounting for the paint planner.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlanEnv {
    pub dpi: f32,
    pub texel_budget: u64,
    pub pass_budget: u32,
}
impl PlanEnv { pub const AUTO: u64 = u64::MAX; }
impl Default for PlanEnv {
    fn default() -> Self { Self { dpi: 1.0, texel_budget: Self::AUTO, pass_budget: 256 } }
}

pub(crate) fn reach(stages: &[FxStage], dpi: f32) -> wt::Size {
    let mut r = wt::Size::ZERO;
    let limit = wt::MAX_FILTER_REACH_PX / dpi;
    for stage in stages {
        let (s, off) = match stage {
            FxStage::Svg(graph) => return graph.reach,
            FxStage::Matrix(_) => continue,
            FxStage::Blur { sigma } => (sigma, wt::Point::ZERO),
            FxStage::DropShadow { sigma, offset, .. } => (sigma, *offset),
        };
        r.width = (r.width + 3. * s.width + off.x.abs() + 1.).min(limit);
        r.height = (r.height + 3. * s.height + off.y.abs() + 1.).min(limit);
    }
    r
}

pub(crate) fn expand(r: wt::Rect, by: wt::Size) -> wt::Rect {
    if is_empty(r) { return wt::Rect::ZERO; }
    wt::Rect::new((r.x - by.width).max(f32::MIN), (r.y - by.height).max(f32::MIN),
        r.width + 2. * by.width, r.height + 2. * by.height)
}
pub(crate) fn chain_unit(chain: &FxChain) -> (f64, f64) {
    chain.passes.iter().fold((1.0, 1.0), |(x, y), pass| (x.max(pass.scale.0), y.max(pass.scale.1)))
}

pub(crate) fn snapped_start(start: f32, dpi: f64, unit: f64) -> f64 {
    (f64::from(start) * dpi / unit + 0.01).floor() * unit
}

/// Outward-snapped device pixels, including the extra cell a fractional viewport origin can need.
pub(crate) fn snapped_px(extent: wt::Rect, dpi: f64, unit: (f64, f64)) -> (u64, u64) {
    let axis = |start, end, unit| {
        let lo = snapped_start(start, dpi, unit);
        let hi = (f64::from(end) * dpi / unit - 0.01).ceil() * unit;
        (hi - lo + unit).max(unit) as u64
    };
    (axis(extent.x, extent.right(), unit.0), axis(extent.y, extent.bottom(), unit.1))
}

#[derive(Default)]
pub(super) struct BudgetScratch {
    pub(super) chain: FxChain,
    pub(super) host_targets: Vec<(usize, wt::Rect)>,
}

fn layer_cost(l: &LayerDescriptor<IndexedShape>, backdrops: &VecDeque<(usize, BackdropPlan)>, dpi: f32, chain: &mut FxChain) -> Option<(u64, u64)> {
    if is_empty(l.extent) { return None; }
    let (mut passes, mut pixels) = (0u64, 0u64);
    let mut add_chain = |stages: &[FxStage], rect, segments: u64| {
        crate::draw_web_fx::fx_passes_into(stages, dpi, chain);
        let (w, h) = snapped_px(rect, f64::from(dpi), chain_unit(chain));
        if chain.too_large || w > 8190 || h > 8190 { return None; }
        passes = passes.saturating_add(segments).saturating_add(chain.passes.len() as u64);
        pixels = pixels.saturating_add(segments.saturating_mul(w.saturating_mul(h)));
        for pass in &chain.passes {
            pixels = pixels.saturating_add((w / pass.scale.0 as u64).saturating_mul(h / pass.scale.1 as u64))
                .saturating_add(pass.extra_texels());
        }
        Some(())
    };
    let segments = if l.kind == LayerKind::Mask { 2u64 } else { 1 };
    add_chain(&l.stages, l.extent, segments.saturating_add(backdrops.len() as u64))?;
    for (_, b) in backdrops {
        let region = b.host_region.unwrap_or_else(|| intersect(expand(b.extent, reach(&b.stages, dpi)), l.extent));
        add_chain(&b.stages, region, 0)?;
    }
    Some((passes, pixels))
}

/// Fund an owner's own passes, then each directly owned blend or host-backdrop crop split.
/// A root needed only for blending or host crops, or an isolation group, consumes nothing if none fit.
///
/// A split costs what the group covers, not what its owner does: a copy of the owner under the
/// group, as large as the group, and the pass that carries on in the owner's own texture.
pub(super) fn fund(scope: &Scope, children: &mut [Scope], first_child: usize, available: (u64, u64), dpi: f32, scratch: &mut BudgetScratch) -> Option<(u64, u64)> {
    let l = &scope.layer;
    let mut cost = if matches!(l.kind, LayerKind::Blend(_)) {
        // The owner reserved this group's passes along with the segment it will read.
        if !l.layered { return None; }
        (0, 0)
    } else {
        if available.0 == 0 || available.1 == 0 { return None; }
        layer_cost(l, &scope.extras().pending, dpi, &mut scratch.chain)?
    };
    if cost.0 > available.0 || cost.1 > available.1 { return None; }
    if !scope.extras().blends.is_empty() || !scope.extras().host_crops.is_empty() {
        let host_id = first_child - 1;
        let host_targets = &mut scratch.host_targets;
        host_targets.clear();
        for &(owner, crop_rect) in &scope.extras().host_crops {
            if !children[owner - first_child].wants { continue; }
            let (mut target, mut cur) = (owner, owner);
            while cur > host_id {
                let c = &children[cur - first_child];
                if c.wants { target = cur; }
                cur = c.parent;
            }
            if let Some((_, existing)) = host_targets.iter_mut().find(|(tid, _)| *tid == target) {
                *existing = union_rect(*existing, crop_rect);
            } else {
                host_targets.push((target, crop_rect));
            }
        }
        let mut funded = false;
        for &id in &scope.extras().blends {
            let child = &mut children[id - first_child];
            let Some((p, t)) = layer_cost(&child.layer, &child.extras().pending, dpi, &mut scratch.chain) else { continue };
            let extra = host_targets.iter().find(|(cid, _)| *cid == id).map(|(_, r)| *r);
            let crop_extent = extra.map_or(child.layer.extent, |r| union_rect(child.layer.extent, r));
            let (w, h) = snapped_px(crop_extent, f64::from(dpi), (1.0, 1.0));
            if w > 8190 || h > 8190 { continue; }
            let next = (cost.0.saturating_add(2).saturating_add(p), cost.1.saturating_add(w.saturating_mul(h)).saturating_add(t));
            if next.0 <= available.0 && next.1 <= available.1 {
                cost = next;
                child.layer.layered = true;
                child.host_crop = extra;
                funded = true;
            }
        }
        for &(id, crop_rect) in host_targets.iter() {
            if scope.extras().blends.contains(&id) { continue; }
            let child = &mut children[id - first_child];
            let (w, h) = snapped_px(crop_rect, f64::from(dpi), (1.0, 1.0));
            if w > 8190 || h > 8190 { continue; }
            let Some((p, t)) = layer_cost(&child.layer, &child.extras().pending, dpi, &mut scratch.chain) else { continue };
            let total = (cost.0.saturating_add(2).saturating_add(p), cost.1.saturating_add(w.saturating_mul(h)).saturating_add(t));
            if total.0 <= available.0 && total.1 <= available.1 {
                cost = (cost.0.saturating_add(2), cost.1.saturating_add(w.saturating_mul(h)));
                child.host_crop = Some(crop_rect);
                funded = true;
            }
        }
        if !funded && scope.extras().pending.is_empty() && matches!(l.kind, LayerKind::Root | LayerKind::Isolate) {
            return None;
        }
    }
    Some(cost)
}


pub(super) fn stages(ops: &[wt::FilterOp], xf: Affine, pool: &mut ScratchPool) -> Vec<FxStage> {
    if ops.is_empty() { return Vec::new(); }
    let mut result = pool.stages.pop().unwrap_or_default();
    let sigma = |s: f32| wt::Size::new(s.max(0.) * xf.a.hypot(xf.c), s.max(0.) * xf.b.hypot(xf.d));
    result.extend(ops.iter().filter_map(|op| match op {
        wt::FilterOp::ColorMatrix(m) if m.iter().all(|v| v.is_finite()) => Some(FxStage::Matrix(pool.matrix(ColorMatrix(*m)))),
        wt::FilterOp::Blur(s) if s.is_finite() => Some(FxStage::Blur { sigma: sigma(*s) }),
        wt::FilterOp::DropShadow { offset, blur, color } if blur.is_finite() => {
            let offset = wt::Point::new(xf.a * offset.x + xf.c * offset.y, xf.b * offset.x + xf.d * offset.y);
            Some(FxStage::DropShadow { offset, sigma: sigma(*blur), color: *color })
        }
        _ => None,
    }).filter(|stage| match stage {
        FxStage::Matrix(_) | FxStage::Svg(_) => true,
        FxStage::Blur { sigma } => sigma.width.is_finite() && sigma.height.is_finite(),
        FxStage::DropShadow { offset, sigma, .. } =>
            offset.x.is_finite() && offset.y.is_finite() && sigma.width.is_finite() && sigma.height.is_finite(),
    }));
    result
}


pub(super) fn fold_matrix(stages: &[FxStage], outer: &Option<Arc<ColorMatrix>>, pool: &mut ScratchPool) -> Option<Arc<ColorMatrix>> {
    let mut group = None;
    for stage in stages {
        if let FxStage::Matrix(m) = stage {
            group = Some(group.map_or(**m, |prev| m.then_inner(&prev)));
        }
    }
    group.map_or_else(|| outer.clone(), |inner|
        Some(pool.matrix(outer.as_ref().map_or(inner, |outer| outer.then_inner(&inner)))))
}


impl Scope {
    pub(super) fn finish(&mut self, pool: &mut ScratchPool) {
        let l = &mut self.layer;
        l.extent = match l.kind {
            LayerKind::Root => self.visible.unwrap_or(wt::Rect::ZERO),
            LayerKind::Mask if self.source_pos.is_some() => l.extent,
            LayerKind::Filter => {
                let capture = self.visible.map(|v| expand(v, self.reach));
                if let Some(FxStage::Svg(graph)) = l.stages.first() {
                    // A flood (or a matrix with alpha bias) can generate ink on transparent input.
                    if is_empty(clipped(graph.output, self.visible)) { wt::Rect::ZERO }
                    else { clipped(union_rect(self.ink, graph.capture), capture) }
                } else { clipped(expand(self.ink, self.reach), capture) }
            }
            _ => clipped(self.ink, self.visible),
        };
        if let Some(extra) = self.extras.as_mut().filter(|_| l.kind != LayerKind::Root || self.visible.is_some()) {
            extra.pending.retain_mut(|(_, backdrop)| {
                backdrop.extent = intersect(backdrop.extent, l.extent);
                if is_empty(backdrop.extent) { pool.recycle_backdrop(backdrop); return false; }
                true
            });
        }
        let backdrop = self.extras.as_ref().is_some_and(|e| !e.pending.is_empty() || !e.blends.is_empty() || !e.host_crops.is_empty());
        let group = self.draws > 1 || backdrop;
        self.wants = match l.kind {
            LayerKind::Root => backdrop, // A missing viewport is charged as a fallback.
            _ if is_empty(l.extent) => false,
            // What is under a plane is not in its space: these draw without their effect.
            LayerKind::ClipShape | LayerKind::TurnedClip | LayerKind::Mask | LayerKind::Blend(_) | LayerKind::Isolate if self.in_plane => false,
            LayerKind::Opacity => l.opacity < 1. && group,
            LayerKind::Filter => !l.stages.is_empty() && (group || self.mask_child || self.reach != wt::Size::ZERO || matches!(l.stages.first(), Some(FxStage::Svg(_)))),
            LayerKind::ClipShape => true,
            LayerKind::TurnedClip => !backdrop && self.turned.as_ref().is_some_and(|t| t.leaves && !t.shared),
            LayerKind::Mask => self.source_pos.is_some(),
            LayerKind::Blend(_) => true,
            LayerKind::Isolate => backdrop,
        };
    }
}

impl Planner<'_> {
    pub(super) fn resolve(&mut self, env: PlanEnv) {
        let (mut passes, mut pixels) = (u64::from(env.pass_budget), env.texel_budget);
        let mut next_layer = 0;
        for id in 0..self.scopes.len() {
            let parent = self.scopes[id].parent;
            let mut inside = self.scopes[parent].inside.clone();
            inside.hidden |= self.scopes[id].in_source.is_some_and(|mask| !self.scopes[mask].layer.layered);
            let owner = self.scopes[parent].backdrop_owner;
            let (current, children) = self.scopes.split_at_mut(id + 1);
            let scope = &mut current[id];
            // Ink that no pixel of its scope can show, and a mask whose bounds leave no pixel.
            inside.hidden |= id != 0 && is_empty(scope.layer.extent) && (scope.draws != 0 || scope.source_pos.is_some());
            let has_host = inside.has_host_backdrop || scope.host_crop.is_some();
            let mut dropped_host = false;
            if !has_host && !inside.hidden {
                let before = scope.extras().pending.len();
                if let Some(extra) = &mut scope.extras {
                    extra.pending.retain_mut(|(_, b)| {
                        if b.host_region.is_some() { self.plan.pool.recycle_backdrop(b); return false; }
                        true
                    });
                }
                if scope.extras().pending.len() != before {
                    dropped_host = true;
                    if scope.extras().pending.is_empty() && scope.extras().blends.is_empty() && scope.extras().host_crops.is_empty() {
                        scope.wants = match scope.layer.kind {
                            LayerKind::Root | LayerKind::Isolate => false,
                            LayerKind::Opacity => scope.layer.opacity < 1. && scope.draws > 1,
                            LayerKind::Filter => !scope.layer.stages.is_empty() && (scope.draws > 1 || scope.mask_child || scope.reach != wt::Size::ZERO || matches!(scope.layer.stages.first(), Some(FxStage::Svg(_)))),
                            _ => scope.wants,
                        };
                    }
                }
            }
            if scope.layer.opacity != 1. {
                // Products of multiple changing values are resolved again from the list.
                inside.opacity_item = if inside.opacity == 1. { scope.opacity_item } else { None };
            }
            // A projected plane counts as one piece of ink but can have many outputs.
            if scope.in_plane { inside.opacity_item = None; }
            if scope.wants && !inside.hidden {
                scope.id = Some(next_layer);
                next_layer += 1;
                scope.layer.parent = inside.layer;
                if !inside.blocked {
                    if let Some(matrix) = &inside.matrix {
                        if scope.layer.stages.capacity() == 0 { scope.layer.stages = self.plan.pool.stages.pop().unwrap_or_default(); }
                        scope.layer.stages.push(FxStage::Matrix(matrix.clone()));
                    }
                    if let Some((p, t)) = fund(scope, children, id + 1, (passes, pixels), env.dpi, &mut self.plan.pool.budget) {
                        passes -= p;
                        pixels -= t;
                        scope.layer.layered = true;
                        // A single funded layer is one source-over result. Composite the
                        // enclosing opacity here, leaving the layer's ink independent of it.
                        scope.layer.opacity *= inside.opacity;
                        if let Some(item) = inside.opacity_item {
                            self.plan.opacities.insert(item, OpacityTarget::Layer(scope.id.unwrap()));
                        }
                        inside = Resolved { layer: scope.id, has_host_backdrop: has_host, ..Default::default() };
                        self.plan.stats.layers += 1;
                        self.plan.stats.layer_passes += p;
                        self.plan.stats.layer_texels = self.plan.stats.layer_texels.saturating_add(t);
                    } else {
                        if inside.matrix.is_some() { scope.layer.stages.pop(); }
                        // A surface requested solely by a blend can disappear. Count the fold at
                        // the blend itself and leave unrelated effects free to use the budget.
                        // A turned clip falls back to the bounds of its box.
                        if !scope.extras().pending.is_empty() || !matches!(scope.layer.kind, LayerKind::Root | LayerKind::Isolate | LayerKind::TurnedClip) {
                            inside.blocked = true;
                            self.plan.stats.folded_layer();
                        }
                    }
                }
            }
            if dropped_host && !inside.blocked && (!scope.wants || scope.layer.layered) {
                self.plan.stats.folded_layer();
            }
            let l = &scope.layer;
            if !l.layered {
                scope.backdrop_owner = owner;
                if inside.blocked { inside.opacity_item = None; }
                inside.opacity *= l.opacity;
                inside.matrix = fold_matrix(&l.stages, &inside.matrix, &mut self.plan.pool);
            } else {
                scope.backdrop_owner = id;
            }
            scope.inside = inside;
        }
        self.plan.stats.texels_left = if env.texel_budget == PlanEnv::AUTO && self.scopes[0].visible.is_none() {
            u64::MAX
        } else { pixels };
        self.plan.stats.passes_left = passes;
    }
}
