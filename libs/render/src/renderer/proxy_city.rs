//! The renderer's snapshot for the proxy city (../proxy_city.rs): the static boxes and
//! placed models the GI and the captures see too, asked for once per settled content.
use super::*;
use super::gi_scene::gi_mesh;
use crate::proxy_city::{CityLayer, CityModel, CitySolid, CitySource, Windows};
use makepad_ray_bvh::realtime::OrientedBox;
use std::collections::HashMap;

/// Colliders and parts smaller than this (m) are no part of a reflected skyline.
const SMALLEST: f32 = 0.5;

/// A placed model to copy for the worker, with its placements.
pub(crate) struct CityOrder {
    model: usize,
    /// One placement's slot: its materials are those of all.
    of: ModelInstance,
    placements: Vec<(Mat4f, Vec3f)>,
}

impl Renderer {
    /// Keep the proxy city on the world's static content. Does nothing, and holds nothing,
    /// where no reflection would trace it.
    pub(super) fn update_proxy_city(&mut self, cx: &mut Cx, world: &World) {
        let wanted = self.fx.budget.tier.traced_city && self.ssr.active() && self.stage.shows_environment();
        let (true, Some(sun)) = (wanted, self.screen_ao_sun) else {
            if !wanted { self.ssr.city.release(); }
            return;
        };
        let mut city = std::mem::take(&mut self.ssr.city);
        city.step(cx, sun.dir);
        let key = world.render_rev ^ world.content_generation.rotate_left(21) ^ self.bake_models_revision().rotate_left(42);
        if city.wants(key) {
            let (source, orders) = self.proxy_snapshot(world);
            city.gather(key, source, orders);
        }
        city.copy(cx, sun.dir, |cx, order| self.proxy_model(cx, order));
        self.ssr.city = city;
    }

    fn proxy_snapshot(&self, world: &World) -> (CitySource, Vec<CityOrder>) {
        let mut source = CitySource::default();
        let mut solid = |shape: Shape, half: Vec3f, m: Mat4f, colour: Vec4f, glow: f32, drawn: bool| {
            let mut sizes = [half.x, half.y, half.z];
            sizes.sort_by(f32::total_cmp);
            if !matches!(shape, Shape::Box | Shape::Cylinder) || sizes[1] < SMALLEST || !m.v.iter().all(|v| v.is_finite()) { return; }
            let shape = OrientedBox::new(vec3f(m.v[12], m.v[13], m.v[14]), half, vec3f(m.v[0], m.v[1], m.v[2]), vec3f(m.v[4], m.v[5], m.v[6]));
            let colour = vec3f(colour.x, colour.y, colour.z);
            source.solids.push(CitySolid { shape, look: drawn.then_some(colour), glow: colour * (glow * 0.6) });
        };
        for e in &world.entities {
            if e.kind != BodyKind::Static || !Self::top_is_drawn(e) || (!e.hidden && primitive_bucket(e) != Some(PrimitiveBucket::Opaque)) { continue; }
            let half = vec3f(e.half.x * e.scale.x, e.half.y * e.scale.y, e.half.z * e.scale.z);
            solid(e.shape, half, Self::rigid_transform(e), e.color, e.glow, !e.hidden);
        }
        for p in &world.parts {
            let Some(e) = entity_index_sorted(&world.entities, p.owner).map(|i| &world.entities[i]) else { continue };
            if e.kind != BodyKind::Static || e.hidden || p.color.w < 0.999 { continue; }
            let half = vec3f(p.half.x * e.scale.x, p.half.y * e.scale.y, p.half.z * e.scale.z);
            solid(p.shape, half, Self::part_transform(e, p), p.color, p.glow, true);
        }
        // One order per model and set of materials.
        let models: HashMap<&str, usize> = self.static_models.iter().enumerate().map(|(i, (id, _))| (id.as_str(), i)).collect();
        let mut orders: Vec<CityOrder> = Vec::new();
        let mut of: HashMap<usize, Vec<usize>> = HashMap::new();
        for (_, inst) in self.placed_models.live() {
            if inst.dynamic || self.model_casts_shadow.get(&inst.model) == Some(&false) { continue; }
            let Some(&model) = models.get(inst.model.as_str()) else { continue };
            let m = &self.static_models[model].1;
            if m.morph.is_some() || m.fixed_shadow_bounds().is_none() { continue; }
            let placed = (inst.transform, vec3f(inst.tint.x, inst.tint.y, inst.tint.z));
            let alike = of.entry(model).or_default();
            match alike.iter().find(|i| orders[**i].of.custom_material == inst.custom_material && orders[**i].of.layer_materials == inst.layer_materials) {
                Some(&i) => orders[i].placements.push(placed),
                None => {
                    alike.push(orders.len());
                    orders.push(CityOrder { model, of: inst.clone(), placements: vec![placed] });
                }
            }
        }
        (source, orders)
    }

    /// The meshes of an ordered model as the worker takes them: of its lightest level of
    /// detail that is no picture.
    fn proxy_model(&mut self, cx: &mut Cx, order: CityOrder) -> Option<CityModel> {
        let (_, root) = self.static_models.get(order.model)?;
        let light = root.lods.iter().rev().map(|(_, m)| m).find(|m| m.triangles > 0 && !m.material.is_impostor());
        let root = light.map_or_else(|| (&root.geometry, &root.texture, &root.material, &root.extra_draws), |m| (&m.geometry, &m.texture, &m.material, &m.extra_draws));
        let mut cache = crate::fast_gi::MeshCache::default();
        let mut layers = Vec::new();
        for (g, t, m) in std::iter::once((root.0, root.1, root.2)).chain(root.3.iter().map(|(g, t, _, _, m)| (g, t, m))) {
            if m.traced_required.is_some() || m.is_impostor() || m.surface.as_ref().is_some_and(|s| s.definition.alpha_mode == 2) { continue; }
            let Some(mesh) = gi_mesh(&mut cache, cx, g, 7, 5, Some(t)) else { continue };
            let windows = order.of.material_of(&m.name).and_then(|own| {
                let g = self.custom_draws.get(&own.name)?.glazing?;
                // Pane width, half a mullion, sill and head (portals `Glazing`).
                let p = own.params;
                (p.x > 0.1 && g.storey > 0.1).then(|| Windows {
                    bay: p.x, storey: g.storey,
                    pane: [(1.0 - 2.0 * p.y / p.x).clamp(0.0, 1.0), ((p.w - p.z) / g.storey).clamp(0.0, 1.0)],
                    middle: (p.w + p.z) * 0.5 / g.storey, reflectance: g.reflectance, lit: g.lit, seed: 0.0,
                })
            });
            let e = m.surface.as_ref().map_or([0.0; 3], |s| s.definition.emissive);
            layers.push(CityLayer { mesh, emission: vec3f(e[0], e[1], e[2]), windows, cutout: m.cutout });
        }
        (!layers.is_empty()).then_some(CityModel { layers, placements: order.placements })
    }
}
