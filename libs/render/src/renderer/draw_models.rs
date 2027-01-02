//! World-model lanes: diffuse/PBR/custom model draws, sky faces, view models.

use super::*;
use super::realm::ModelList;

mod resident;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LayerPhase {
    Opaque,
    /// A split view's glass, drawn over the seeded opaque world (glass.rs).
    Transmission,
    Blended,
}

/// Only the world-model kinds visit draw_models_inner; City and Grass use
/// ModelDraw for lane binding alone.
enum LayerLane {
    Diffuse,
    Pbr,
    Splat,
    Foliage,
    Custom(String),
}

impl LayerLane {
    fn matches(&self, draw: &ModelDraw<'_>) -> bool {
        match (self, draw) {
            (Self::Diffuse, ModelDraw::Diffuse(_))
            | (Self::Pbr, ModelDraw::Pbr(_))
            | (Self::Splat, ModelDraw::Splat(_))
            | (Self::Foliage, ModelDraw::Foliage(_)) => true,
            (Self::Custom(name), ModelDraw::Custom(other, _)) => name.as_str() == *other,
            _ => false,
        }
    }

    fn of(draw: &ModelDraw<'_>) -> Self {
        match draw {
            ModelDraw::Diffuse(_) => Self::Diffuse,
            ModelDraw::Pbr(_) => Self::Pbr,
            ModelDraw::Splat(_) => Self::Splat,
            ModelDraw::Foliage(_) => Self::Foliage,
            ModelDraw::Custom(name, _) => Self::Custom((*name).to_string()),
            ModelDraw::City(_) | ModelDraw::Grass(_) | ModelDraw::Traced(..) | ModelDraw::TracedInside(..) => unreachable!("not a deferred model lane"),
        }
    }
}

/// A draw in one model LOD. Replay uses the same indices as the opaque walk.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ModelLayer {
    Body(usize),
    Animated(usize, usize),
    Driven(usize, usize),
}

impl ModelLayer {
    /// Orders a model LOD's layers: the body, then each animated part's, then each driven part's.
    fn order_key(self) -> (u8, usize, usize) {
        match self {
            ModelLayer::Body(layer) => (0, 0, layer),
            ModelLayer::Animated(part, layer) => (1, part, layer),
            ModelLayer::Driven(part, layer) => (2, part, layer),
        }
    }
}

impl LoadedModel {
    fn part_layers(&self) -> impl Iterator<Item = ModelLayer> + '_ {
        self.anim_parts.iter().enumerate().flat_map(|(part, p)| {
            (0..p.draws.len()).map(move |layer| ModelLayer::Animated(part, layer))
        }).chain(self.driven_parts.iter().enumerate().flat_map(|(part, p)| {
            (0..p.draws.len()).map(move |layer| ModelLayer::Driven(part, layer))
        }))
    }

    /// The model itself, then its coarser levels.
    pub(super) fn levels(&self) -> impl Iterator<Item = &LoadedModel> {
        std::iter::once(self).chain(self.lods.iter().map(|(_, m)| m))
    }

    fn has_moving_parts(&self) -> bool { !self.anim_parts.is_empty() || !self.driven_parts.is_empty() }

    pub(super) fn sways(&self) -> bool {
        std::iter::once(&self.material).chain(self.extra_draws.iter().map(|l| &l.4))
            .any(|m| m.traced_required.is_none() && m.surface.as_ref().is_some_and(|s| s.definition.wind > 0.0))
    }

    /// Whether a level draws nothing outside the model's rest bounds, so that
    /// what hides the bounds hides the model: no moving part, sway or fur,
    /// and no stand-in, whose sheet turns with the eye.
    fn keeps_bounds(&self) -> bool {
        self.levels().all(|m| m.stand_in.is_none() && m.morph.is_none() && !m.has_moving_parts() && !m.sways()
            && std::iter::once(&m.material).chain(m.extra_draws.iter().map(|l| &l.4))
                .all(|l| l.surface.as_ref().is_none_or(|s| s.definition.fur.is_none())))
    }

    fn layer_draw(&self, layer: ModelLayer) -> Option<(GeometryId, &Texture, &Texture, [f32; 2], &LayerMaterial)> {
        let primary = usize::from(self.triangles > 0);
        let draw = match layer {
            ModelLayer::Body(0) if primary == 1 => return Some((
                self.geometry.geometry_id(), &self.texture, &self.detail, self.detail_scale, &self.material,
            )),
            ModelLayer::Body(i) => self.extra_draws.get(i - primary)?,
            ModelLayer::Animated(part, i) => &self.anim_parts[part].draws[i],
            ModelLayer::Driven(part, i) => &self.driven_parts[part].draws[i],
        };
        Some((draw.0.geometry_id(), &draw.1, &draw.2, draw.3, &draw.4))
    }
}

struct BlendedLayer {
    entry: (usize, usize, f32),
    layer: ModelLayer,
    sequence: usize,
}

struct BlendedLane {
    list: WorldModelLane,
    lane: LayerLane,
    layers: Vec<BlendedLayer>,
}

/// Buckets and their strings/entry storage survive frames. Active indices
/// retain the opaque calls' order, including custom programs' name order.
#[derive(Default)]
pub(super) struct BlendedModels {
    lanes: Vec<BlendedLane>,
    active: Vec<usize>,
    /// The ordered custom lanes and their installed names during the opaque walk.
    pub(super) programs: super::realm::ProgramWalk,
}

impl BlendedModels {
    pub(super) fn clear(&mut self) {
        for &at in &self.active {
            self.lanes[at].layers.clear();
        }
        self.active.clear();
    }

    pub(super) fn is_empty(&self) -> bool {
        self.active.is_empty()
    }

    fn find(&self, list: WorldModelLane, draw: &ModelDraw<'_>) -> Option<usize> {
        self.lanes.iter().position(|lane| lane.list == list && lane.lane.matches(draw))
    }

    fn record(&mut self, at: &mut Option<usize>, list: WorldModelLane, draw: &ModelDraw<'_>, entry: (usize, usize, f32), layer: ModelLayer) {
        let at = *at.get_or_insert_with(|| self.find(list, draw).unwrap_or_else(|| {
            self.lanes.push(BlendedLane { list, lane: LayerLane::of(draw), layers: Vec::new() });
            self.lanes.len() - 1
        }));
        let layers = &mut self.lanes[at].layers;
        if layers.is_empty() {
            self.active.push(at);
        }
        layers.push(BlendedLayer { entry, layer, sequence: layers.len() });
    }
}

/// How much of a model LOD chain's switch distance its two levels crossfade
/// over, just before it: a copy in the band draws both levels through
/// complementary screen-door windows, so a car that drives away changes
/// level as a short dissolve instead of a pop.
const CHAIN_FADE: f32 = 0.1;

/// The two screen-door windows (near level, next level) of a copy at
/// `distance` from a chain switch at `threshold`, or `None` outside the band.
/// A pixel's noise n in [0, 1) shows the near level when n >= q and the next
/// when n < q, q rising from 0 to 1 across the band.
fn chain_fade_windows(threshold: f32, distance: f32) -> Option<(f32, f32)> {
    let t = (distance - threshold * (1.0 - CHAIN_FADE)) / (threshold * CHAIN_FADE);
    if !(t > 0.0 && t < 1.0) { return None; }
    let q = (t * 255.0).round().clamp(1.0, 254.0);
    Some((1.0 + q * 256.0 + 255.0, 1.0 + q))
}

/// The model lanes' names for their draws ("model gen/mdl/valley-oak lod1 layer2", "impostor
/// gen/mdl/valley-oak"), which the GPU profiler and frame captures show as the draws' owners.
/// Asked only while owners are recorded (`Cx::draw_owners_armed`); each name is formatted and
/// interned once, after that naming a draw is a lookup.
#[derive(Default)]
pub(super) struct DrawNames {
    /// model id -> ((LOD, layer, stand-in) packed, label)
    models: std::collections::HashMap<String, Vec<(u32, DrawLabel)>>,
}

impl DrawNames {
    pub(super) fn model(&mut self, cx: &mut Cx, model: &str, lod: usize, layer: usize, stand_in: bool) -> DrawLabel {
        let key = (lod as u32) << 16 | (layer as u32 & 0x7fff) << 1 | stand_in as u32;
        if let Some((_, label)) = self.models.get(model).and_then(|v| v.iter().find(|(k, _)| *k == key)) {
            return *label;
        }
        let mut name = format!("{} {model}", if stand_in { "impostor" } else { "model" });
        if lod > 0 {
            name.push_str(&format!(" lod{lod}"));
        }
        if layer > 0 && !stand_in {
            name.push_str(&format!(" layer{layer}"));
        }
        let label = cx.draw_label(&name);
        self.models.entry(model.to_string()).or_default().push((key, label));
        label
    }
}

/// One instance list's draw order for one frame: each copy's model slot and
/// LOD, and the copies grouped by (model, LOD).
#[derive(Default)]
pub(super) struct ModelOrder {
    key: (usize, usize, u32),
    slots: Vec<Option<usize>>,
    lods: Vec<usize>,
    distances: Vec<f32>,
    /// The opaque phase's shared transient-light anchor, reused by deferred layers.
    anchor_all: Vec3f,
    /// Draw entries: (copy, LOD, screen-door window). A copy crossfading
    /// between two chain levels has an entry for each, their windows
    /// complementary (the shader's `color_adjust_ctl.w` dither code); 0 is
    /// no window.
    order: Vec<(usize, usize, f32)>,
    /// Near-plane overlap for the current traced program, indexed in the original instance list.
    inside_order: Vec<(usize, usize, f32)>,
    /// Each model slot's pack occlusion atlas (index into `ao_textures`),
    /// resolved on first use this frame.
    ao: Vec<Option<Option<usize>>>,
    /// Scratch kept across frames: the drawn entries with their layer counts,
    /// and the later layer passes' entry list.
    layered: Vec<((usize, usize, f32), usize)>,
    pass_buf: Vec<(usize, usize, f32)>,
    /// Splash materials that move points out of a model's own bounds.
    padded: Vec<String>,
    /// Scratch for [`order_batches_front_to_back`].
    batch_ranges: Vec<(u32, usize, usize)>,
    batch_buf: Vec<(usize, usize, f32)>,
    /// Scratch for [`ModelOrder::build`]: the model slots sorted by name,
    /// and whether each slot is an authored chain.
    by_name: Vec<usize>,
    chained: Vec<bool>,
    sways: Vec<bool>,
    /// Whether each model may be hidden by its bounds ([`LoadedModel::keeps_bounds`]).
    keeps: Vec<bool>,
    /// The opaque walk's moving layers (animated and driven parts), gathered
    /// in its first pass and drawn after it ([`order_moving_layers`]).
    moving: Vec<((usize, usize, f32), ModelLayer)>,
}

/// Within each (model, LOD) group of `moving` (the groups keep their front-to-back
/// order), every copy's first moving layer, then every copy's second, the copies
/// nearest first. The batcher appends only to the previous draw item: drawn copy by
/// copy, a part on every copy (a door in every room) alternated geometry and was one
/// draw per copy and layer instead of one per layer.
fn order_moving_layers(moving: &mut [((usize, usize, f32), ModelLayer)], slots: &[Option<usize>], distances: &[f32]) {
    let group = |&((i, lod, _), _): &((usize, usize, f32), ModelLayer)| (slots[i], lod);
    let mut start = 0;
    while start < moving.len() {
        let key = group(&moving[start]);
        let end = start + moving[start..].iter().take_while(|m| group(m) == key).count();
        moving[start..end].sort_unstable_by_key(|&((i, _, _), layer)| (layer.order_key(), distances[i].to_bits(), i));
        start = end;
    }
}

/// Fills `by_name` with the slots of `models` sorted by name, the last of
/// equal names first ([`model_slot`] searches it).
fn index_by_name<T>(by_name: &mut Vec<usize>, models: &[(String, T)]) {
    by_name.clear();
    by_name.extend(0..models.len());
    by_name.sort_unstable_by(|&a, &b| models[a].0.cmp(&models[b].0).then(b.cmp(&a)));
}

/// The slot of model `id` among `models`, searched in `by_name`
/// ([`index_by_name`]): the slot a name-keyed map built in slot order would hold.
fn model_slot<T>(models: &[(String, T)], by_name: &[usize], id: &str) -> Option<usize> {
    let at = by_name.partition_point(|&slot| models[slot].0.as_str() < id);
    by_name.get(at).copied().filter(|&slot| models[slot].0 == id)
}

/// Sort draw entries into (model, LOD) batches, the batches nearest first by their nearest
/// copy and the copies within one nearest first: a batch stays one contiguous run (one draw),
/// while the hardware's early depth test rejects what a nearer batch already covers.
/// Distances are non-negative, so their bits order like the floats.
fn order_batches_front_to_back(
    order: &mut Vec<(usize, usize, f32)>, scratch: &mut Vec<(usize, usize, f32)>, ranges: &mut Vec<(u32, usize, usize)>,
    slots: &[Option<usize>], distances: &[f32],
) {
    order.sort_unstable_by_key(|&(i, lod, _)| (slots[i], lod, distances[i].to_bits(), i));
    ranges.clear();
    let mut start = 0;
    for end in 1..=order.len() {
        if end < order.len() && (slots[order[end].0], order[end].1) == (slots[order[start].0], order[start].1) { continue; }
        ranges.push((distances[order[start].0].to_bits(), start, end));
        start = end;
    }
    ranges.sort_unstable_by_key(|&(nearest, start, _)| (nearest, start));
    scratch.clear();
    for &(_, start, end) in ranges.iter() { scratch.extend_from_slice(&order[start..end]); }
    std::mem::swap(order, scratch);
}

/// Loose slots are inserted in ascending order. Vacating their indexed cells
/// preserves that order without shifting an arbitrarily large loose tail.
#[derive(Default, Debug)]
pub(super) struct LooseSlots(Vec<Option<u32>>);

impl LooseSlots {
    pub(super) fn iter(&self) -> impl Iterator<Item = u32> + '_ { self.0.iter().flatten().copied() }
    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool { self.iter().next().is_none() }
}

#[cfg(test)]
impl<const N: usize> PartialEq<[u32; N]> for LooseSlots {
    fn eq(&self, other: &[u32; N]) -> bool { self.iter().eq(other.iter().copied()) }
}

#[derive(Clone, Copy)]
enum PlacedMember {
    Block(usize),
    Loose(usize),
}

/// The placed list's static copies grouped by place (64 m cells) with
/// their world bounds, so the once-per-frame cull skips a whole patch of a
/// forest at once. Rebuilt when the placed scene, the loaded models or the
/// set of loose Splash-material copies changes; each member keeps its model slot.
#[derive(Default)]
pub(super) struct PlacedBlocks {
    key: Option<(u64, u64, u64, usize)>,
    /// (world min, world max, members as (copy, model slot)).
    blocks: Vec<(Vec3f, Vec3f, Vec<(u32, u32)>)>,
    /// Per block, the least [`drawn_depth`] of its members, 0 where one
    /// draws outside its bounds: what hides the block hides them all.
    depths: Vec<f32>,
    /// Copies no block holds (dynamic, a Splash material on one layer or one
    /// that moves points past the bounds, parts or a morph, model not loaded):
    /// tested one by one every frame. Ascending.
    loose: LooseSlots,
    /// The Splash materials that move points out of a model's bounds, sorted.
    padded: Vec<String>,
    membership: Vec<Option<PlacedMember>>,
    resident: resident::ResidentModels,
    /// The copies' walls, and this view's raster of them.
    pub(super) occlusion: super::occlusion::Occlusion,
}

impl PlacedBlocks {
    /// The loose copies, when the blocks were built for this very list (a
    /// list of `len` copies with this signature); None otherwise.
    pub(super) fn loose_for(&self, len: usize, signature: Option<u64>) -> Option<&LooseSlots> {
        self.key.filter(|k| Some(k.0) == signature && k.3 == len).map(|_| &self.loose)
    }

    pub(super) fn invalidate(&mut self) { self.key = None; }

    /// The registry's materials that draw each copy by itself (padded bounds,
    /// a room grid of its own), in order: a change of them sorts the copies anew on the next refresh.
    pub(super) fn set_padded<'a>(&mut self, names: impl Iterator<Item = &'a str> + Clone) {
        if self.padded.iter().map(String::as_str).eq(names.clone()) { return; }
        self.padded.clear();
        self.padded.extend(names.map(str::to_owned));
        self.key = None;
    }

    /// Whether its Splash materials keep a copy out of the blocks.
    fn material_loose(&self, inst: &ModelInstance) -> bool {
        !inst.layer_materials.is_empty() || names_padded(&self.padded, inst)
    }

    pub(super) fn repaint(&mut self) { self.resident.repaint(); }

    #[cfg(test)]
    pub(super) fn snapshot(&self, renderer: &Renderer) -> (Vec<(Vec3f, Vec3f, Vec<(u32, u32)>)>, Vec<u32>, Vec<usize>) {
        let mut order = ModelOrder::default();
        order.build(&renderer.static_models, &renderer.placed_models, Vec3f::default(), 1.0,
            renderer.placed_models.view().key(), &|_| false, None, None, Some(self));
        let visible = order.order.iter().map(|entry| entry.0).collect();
        (self.blocks.clone(), self.loose.iter().collect(), visible)
    }

    fn custom_slot_key(slot: usize) -> u64 {
        use std::hash::Hasher;
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        hash.write_usize(slot);
        hash.finish()
    }

    pub(super) fn remove(&mut self, slot: usize, copy: &ModelInstance) {
        let custom = self.material_loose(copy);
        let Some(member) = self.membership.get_mut(slot).and_then(Option::take) else { return };
        if custom {
            if let Some(key) = &mut self.key { key.2 ^= Self::custom_slot_key(slot); }
        }
        match member {
            PlacedMember::Block(index) => {
                let members = &mut self.blocks[index].2;
                if let Ok(at) = members.binary_search_by_key(&(slot as u32), |m| m.0) { members.remove(at); }
            }
            PlacedMember::Loose(index) => self.loose.0[index] = None,
        }
    }

    pub(super) fn refresh(&mut self, models: &[(String, LoadedModel)], instances: &(impl ModelList + ?Sized), signature: Option<u64>) {
        let instances = instances.view();
        let fingerprint = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            for (_, m) in models {
                m.geometry.geometry_id().hash(&mut h);
                m.lods.len().hash(&mut h);
                for (_, l) in &m.lods {
                    l.geometry.geometry_id().hash(&mut h);
                }
            }
            h.finish()
        };
        let custom = instances.live().filter(|(_, inst)| !inst.dynamic && self.material_loose(inst))
            .fold(0u64, |h, (i, _)| h ^ Self::custom_slot_key(i));
        let key = signature.map(|signature| (signature, fingerprint, custom, instances.len()));
        if let (Some((scene, assets, materials, old)), Some(next)) = (self.key, key) {
            if (scene, assets, materials) == (next.0, next.1, next.2) {
                // With static slot identity unchanged, only loose dynamic slots
                // can have appeared or disappeared at the end of the list.
                self.key = key;
                if old > next.3 {
                    if let Some(PlacedMember::Loose(start)) = self.membership[next.3] {
                        self.loose.0.truncate(start);
                    }
                    self.membership.truncate(next.3);
                }
                for i in old..next.3 {
                    self.membership.push(Some(PlacedMember::Loose(self.loose.0.len())));
                    self.loose.0.push(Some(i as u32));
                }
                return;
            }
        }
        self.key = key;
        self.blocks.clear();
        self.depths.clear();
        self.occlusion.clear();
        self.loose.0.clear();
        self.membership.clear();
        self.membership.resize(instances.len(), None);
        if key.is_none() {
            self.resident = Default::default();
            for (i, _) in instances.live() {
                self.membership[i] = Some(PlacedMember::Loose(self.loose.0.len()));
                self.loose.0.push(Some(i as u32));
            }
            return;
        }
        let index: std::collections::HashMap<&str, usize> =
            models.iter().enumerate().map(|(i, (k, _))| (k.as_str(), i)).collect();
        let mut cells: std::collections::HashMap<(i32, i32), usize> = std::collections::HashMap::new();
        self.resident.reset(models.len(), instances.len());
        let keeps: Vec<bool> = models.iter().map(|(_, m)| m.keeps_bounds()).collect();
        for (i, inst) in instances.live() {
            let fixed = index.get(inst.model.as_str()).copied().filter(|&at| {
                let root = &models[at].1;
                !inst.dynamic && root.levels().all(|m| m.morph.is_none())
            });
            // A level with moving parts stays per copy; a car's far levels share.
            if let Some(at) = fixed { self.resident.place(at, i); }
            let Some(at) = fixed.filter(|&at| !self.material_loose(inst) && !models[at].1.levels().any(LoadedModel::has_moving_parts)) else {
                self.membership[i] = Some(PlacedMember::Loose(self.loose.0.len()));
                self.loose.0.push(Some(i as u32));
                continue;
            };
            let root = &models[at].1;
            // The copy's world box, padded as the lanes' own test pads it.
            let pad = vec3f(0.05, 0.05, 0.05);
            let (mid, half) = ((root.min + root.max) * 0.5, (root.max - root.min) * 0.5 + pad);
            let (c, e) = transformed_center_half(mid, half, &inst.transform);
            let (lo, hi) = (c - e, c + e);
            let cell = ((c.x / 64.0).floor() as i32, (c.z / 64.0).floor() as i32);
            let b = *cells.entry(cell).or_insert_with(|| {
                self.blocks.push((lo, hi, Vec::new()));
                self.depths.push(1.0);
                self.blocks.len() - 1
            });
            self.membership[i] = Some(PlacedMember::Block(b));
            self.depths[b] = self.depths[b].min(if keeps[at] { drawn_depth(inst) } else { 0.0 });
            let block = &mut self.blocks[b];
            block.0 = vec3f(block.0.x.min(lo.x), block.0.y.min(lo.y), block.0.z.min(lo.z));
            block.1 = vec3f(block.1.x.max(hi.x), block.1.y.max(hi.y), block.1.z.max(hi.z));
            block.2.push((i as u32, at as u32));
        }
        self.resident.rebuild(models, instances);
        self.occlusion.rebuild(models, instances);
    }
}

/// Bounds of the hardware near rectangle, unioned across the active eyes.
pub(crate) fn near_plane_aabb(clips: &[Mat4f], margin: f32) -> Option<(Vec3f, Vec3f)> {
    if clips.is_empty() { return None; }
    let mut lo = Vec3f::all(f32::INFINITY);
    let mut hi = Vec3f::all(f32::NEG_INFINITY);
    for clip in clips {
        let inverse = clip.invert();
        for x in [-1.0, 1.0] { for y in [-1.0, 1.0] {
            let corner = inverse.transform_vec4(vec4(x, y, 0.0, 1.0));
            if !corner.w.is_finite() || corner.w.abs() < 1e-7 { return None; }
            let point = corner.to_vec3f() / corner.w;
            lo = Vec3f::min_componentwise(lo, point);
            hi = Vec3f::max_componentwise(hi, point);
        } }
    }
    Some((lo - Vec3f::all(margin), hi + Vec3f::all(margin)))
}

fn transformed_center_half(mid: Vec3f, half: Vec3f, transform: &Mat4f) -> (Vec3f, Vec3f) {
    let t = &transform.v;
    let center = transform.transform_vec4(mid.to_vec4()).to_vec3f();
    let extent = vec3f(
        t[0].abs() * half.x + t[4].abs() * half.y + t[8].abs() * half.z,
        t[1].abs() * half.x + t[5].abs() * half.y + t[9].abs() * half.z,
        t[2].abs() * half.x + t[6].abs() * half.y + t[10].abs() * half.z,
    );
    (center, extent)
}

fn instance_world_aabb(min: Vec3f, max: Vec3f, transform: &Mat4f) -> (Vec3f, Vec3f) {
    let (center, half) = transformed_center_half((min + max) * 0.5, (max - min) * 0.5, transform);
    (center - half, center + half)
}

fn aabbs_overlap((lo, hi): (Vec3f, Vec3f), (min, max): (Vec3f, Vec3f)) -> bool {
    lo.x <= max.x && hi.x >= min.x && lo.y <= max.y && hi.y >= min.y && lo.z <= max.z && hi.z >= min.z
}

/// The share of its true depth a copy draws at: `depth_order` moves it
/// towards the eye (the shaders' `depth_bias`).
fn drawn_depth(copy: &ModelInstance) -> f32 { 1.0 - copy.depth_order * 1.0e-3 }

fn mat4_det3(transform: &Mat4f) -> f32 {
    let m = &transform.v;
    let x = vec3f(m[0], m[1], m[2]);
    let y = vec3f(m[4], m[5], m[6]);
    let z = vec3f(m[8], m[9], m[10]);
    Vec3f::cross(x, y).dot(z)
}

fn traced_cull_mode(det: f32, inside: bool) -> CullMode {
    if !det.is_finite() || det == 0.0 {
        CullMode::None
    } else if det > 0.0 {
        if inside { CullMode::Front } else { CullMode::Back }
    } else {
        if inside { CullMode::Back } else { CullMode::Front }
    }
}

/// Whether one of `padded`, the Splash materials that move points out of the
/// model's own bounds, draws this copy.
fn names_padded(padded: &[String], inst: &ModelInstance) -> bool {
    !padded.is_empty() && inst.material_names().any(|name| padded.iter().any(|p| p == name))
}

impl ModelOrder {
    /// The placed copies in `view` that nothing hides, in list order.
    #[cfg(test)]
    pub(super) fn visible(&mut self, r: &Renderer, eye: Vec3f, view: &Frustum) -> Vec<usize> {
        self.build(&r.static_models, &r.placed_models, eye, 1.0, r.placed_models.view().key(), &|_| false,
            Some(view), Some(&r.placed_blocks.occlusion.raster), Some(&r.placed_blocks));
        self.order.iter().map(|entry| entry.0).collect()
    }

    fn build(&mut self, models: &[(String, LoadedModel)], instances: &(impl ModelList + ?Sized), eye: Vec3f, lod_scale: f32, key: (usize, usize), chained: &dyn Fn(&str) -> bool, frustum: Option<&Frustum>, occluders: Option<&crate::stream::OcclusionRaster>, blocks: Option<&PlacedBlocks>) -> u64 {
        let instances = instances.view();
        // Model slot per instance, resolved once through a sorted index: a
        // linear search per instance is O(instances x models), which a
        // streamed or prop-heavy world turns into milliseconds. The index is
        // scratch kept across frames, rebuilt in place.
        index_by_name(&mut self.by_name, models);
        let by_name = &self.by_name;
        let n = instances.len();
        self.slots.clear();
        self.slots.resize(n, None);
        self.distances.clear();
        self.distances.resize(n, 0.0);
        self.lods.clear();
        self.lods.resize(n, 0);
        let mut culled = 0;
        {
            let (slots, distances, lods) = (&mut self.slots, &mut self.distances, &mut self.lods);
            let mut visit = |i: usize, slot: Option<usize>| {
                let transform = &instances[i].transform;
                let distance = match slot.map(|at| &models[at].1) {
                    // A heightfield tile can be hundreds of metres from
                    // its instance origin. Keep its nearest ground sharp.
                    Some(root) if root.has_grid_lod() => {
                        let (lo, hi) = instance_world_aabb(root.min, root.max, transform);
                        crate::stream::aabb_distance(lo, hi, eye)
                    }
                    _ => crate::asset_lod::instance_distance(transform, eye),
                };
                slots[i] = slot;
                distances[i] = distance;
                let lod_distance = distance * lod_scale;
                lods[i] = slot.map_or(0, |at| models[at].1.lods.partition_point(|(threshold, _)| *threshold <= lod_distance));
            };
            // Copies of one model often follow each other: those skip the hash.
            let mut last: Option<(&str, Option<usize>)> = None;
            let mut slot_of = |i: usize| {
                let id = instances[i].model.as_str();
                match last {
                    Some((prev, slot)) if prev == id => slot,
                    _ => {
                        let slot = model_slot(models, by_name, id);
                        last = Some((id, slot));
                        slot
                    }
                }
            };
            match blocks {
                None => instances.live().for_each(|(i, _)| visit(i, slot_of(i))),
                Some(blocks) => {
                    for i in blocks.loose.iter() {
                        visit(i as usize, slot_of(i as usize));
                    }
                    // A block wholly offscreen or hidden holds only copies
                    // the per-copy tests below would drop (their boxes lie
                    // inside it): skipped without a look at them.
                    for ((lo, hi, members), &depth) in blocks.blocks.iter().zip(&blocks.depths) {
                        let hidden = |r: &crate::stream::OcclusionRaster| r.occluded_obb(*lo, *hi, &Mat4f::identity(), depth);
                        if frustum.is_some_and(|f| !f.intersects_aabb(*lo, *hi)) || occluders.is_some_and(hidden) {
                            culled += members.len() as u64;
                            continue;
                        }
                        for &(i, at) in members {
                            visit(i as usize, Some(at as usize));
                        }
                    }
                }
            }
        }
        // Whether each model is an authored chain, once per model.
        self.chained.clear();
        self.chained.extend(models.iter().map(|(k, _)| chained(k)));
        self.sways.clear();
        self.sways.extend(models.iter().map(|(_, root)| root.sways()));
        self.keeps.clear();
        self.keeps.extend(models.iter().map(|(_, root)| root.keeps_bounds()));
        let chained = &self.chained;
        self.order.clear();
        for (i, (slot, (&lod, &distance))) in self.slots.iter().zip(self.lods.iter().zip(&self.distances)).enumerate() {
            if slot.is_none() { continue; }
            // Only authored chains (m.lod_models) that move or can (vehicles)
            // fade: their few copies are worth a second draw in the band. A
            // decimated prop's levels differ by less than the dither would
            // show, and still scenery would hold the dither's stitches for
            // as long as the camera rests in the band.
            let fade = slot.filter(|&at| chained[at] && (instances[i].dynamic || models[at].1.levels().any(LoadedModel::has_moving_parts))).and_then(|at| {
                chain_fade_windows(models[at].1.lods.get(lod)?.0, distance * lod_scale)
            });
            match fade {
                Some((near, next)) => {
                    self.order.push((i, lod, near));
                    self.order.push((i, lod + 1, next));
                }
                None => self.order.push((i, lod, 0.0)),
            }
        }
        // Culled once for every lane that walks this list: an entry with no
        // model, or offscreen by the lanes' own test (a copy whose Splash
        // material moves its points keeps its lane's test, which pads its
        // bounds).
        // A crossfading copy's two entries are tested on their own levels.
        {
            let slots = &self.slots;
            let geometric = frustum.map(|view| view.geometric());
            let (sways, keeps, padded) = (&self.sways, &self.keeps, &self.padded);
            self.order.retain(|&(i, lod, _)| {
                let Some(at) = slots[i] else { return false };
                let Some(frustum) = frustum.filter(|_| !names_padded(padded, &instances[i])) else { return true };
                let root = &models[at].1;
                let loaded = if lod == 0 { root } else { &root.lods[lod - 1].1 };
                let frustum = if instances[i].depth_order != 0.0 || sways[at] || root.stand_in.is_some() || !loaded.driven_parts.is_empty() {
                    geometric.as_ref().unwrap()
                } else { frustum };
                let m = vec3f(0.05, 0.05, 0.05);
                let t = &instances[i].transform;
                // Hidden behind this view's walls (occlusion.rs).
                let hidden = || keeps[at] && occluders.is_some_and(|r| r.occluded_obb(root.min - m, root.max + m, t, drawn_depth(&instances[i])));
                let shown = !loaded.anim_parts.is_empty() || frustum.intersects_obb(root.min - m, root.max + m, t) && !hidden();
                culled += !shown as u64;
                shown
            });
        }
        self.ao.clear();
        self.ao.resize(models.len(), None);
        self.key = (key.0, key.1, lod_scale.to_bits());
        culled
    }
}

impl Renderer {
    /// All opaque lanes walk the same model/LOD groups. Diffuse refreshes the
    /// list each frame; Inside can also be the first lane to need its order.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn ensure_model_order(&mut self, instances: &(impl ModelList + ?Sized), lane: WorldModelLane,
        eye: Vec3f, lod_scale: f32, frustum: Option<&Frustum>, stats: &mut RenderStats, force: bool,
    ) {
        self.apply_model_lod_chains();
        let which = matches!(lane, WorldModelLane::Attachment) as usize;
        let key = instances.view().key();
        if key.1 == 0 || (!force && self.model_orders[which].key == (key.0, key.1, lod_scale.to_bits())) { return; }
        // The registry is empty while a lane borrows it: the list then stands.
        if !self.custom_draws.is_empty() {
            let padded = &mut self.model_orders[which].padded;
            padded.clear();
            padded.extend(self.custom_draws.iter().filter(|(_, d)| d.draws_apart()).map(|(name, _)| name.clone()));
        }
        let chains = &self.model_lod_chains;
        // Refreshed for this frame's placed list by draw_scene_inner.
        let blocks = matches!(lane, WorldModelLane::Placed).then_some(&self.placed_blocks);
        let culled = self.model_orders[which].build(&self.static_models, instances, eye, lod_scale, key,
            &|id| chains.contains_key(id), frustum, Some(&self.placed_blocks.occlusion.raster), blocks);
        if which == 0 {
            self.placed_blocks.resident.collect(&mut self.model_orders[which], &self.static_models,
                instances.view(), self.gpu_baker.impostor_scale(), self.gpu_baker.caster_eye(),
                self.occluder.focus().map(|focus| (eye, focus)));
        }
        // A batch stays contiguous. Near batches and layers run first
        // so cutouts can reject depth before running the pixel shader.
        let order = &mut self.model_orders[which];
        order_batches_front_to_back(&mut order.order, &mut order.batch_buf, &mut order.batch_ranges,
            &order.slots, &order.distances);
        // A single transient block in the unclustered path serves every
        // material lane, including transparent layers. Its anchor must not
        // move with visibility or with the choice of a batch representative.
        if !self.clustered_enabled && self.frame_baked_count < self.frame_lights.len() {
            let (mut x, mut z, mut n) = (0.0f64, 0.0f64, 0u32);
            for (_, inst) in instances.view().live() {
                x += inst.transform.v[12] as f64;
                z += inst.transform.v[14] as f64;
                n += 1;
            }
            let count = n.max(1) as f64;
            order.anchor_all = vec3f((x / count) as f32, 1.0, (z / count) as f32);
        }
        match lane {
            WorldModelLane::Placed => stats.model_culled += culled,
            WorldModelLane::Attachment => stats.world_attachment_culled += culled,
        }
    }

    pub(super) fn collect_traced_inside_entries(&mut self, name: &str, instances: &(impl ModelList + ?Sized),
        lane: WorldModelLane, near: (Vec3f, Vec3f),
    ) -> bool {
        let list = instances.view();
        let order = &mut self.model_orders[matches!(lane, WorldModelLane::Attachment) as usize];
        order.inside_order.clear();
        // The Outside order groups copies by model and LOD. Check layer ownership once per group.
        let mut previous = None;
        let mut owns = false;
        for &(i, lod, window) in &order.order {
            let Some(at) = order.slots[i] else { continue };
            let root = &self.static_models[at].1;
            if previous != Some((at, lod)) {
                previous = Some((at, lod));
                let model = if lod == 0 { root } else { &root.lods[lod - 1].1 };
                let layers = usize::from(model.triangles > 0) + model.extra_draws.len();
                owns = (0..layers).map(ModelLayer::Body).chain(model.part_layers())
                    .filter_map(|layer| model.layer_draw(layer)?.4.traced_required.as_ref())
                    .any(|(program, role)| program.as_ref() == name && *role == TracedLayerRole::Outside);
            }
            if owns && list.get(i).is_some_and(|inst| aabbs_overlap(near, instance_world_aabb(root.min, root.max, &inst.transform))) {
                order.inside_order.push((i, lod, window));
            }
        }
        !order.inside_order.is_empty()
    }

    /// Replay only lanes that deferred a layer, in the opaque phase's order
    /// within each list. Both the queue storage and custom draw keys are reused.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_deferred_models(
        &mut self, phase: LayerPhase, cx: &mut Cx3d, diffuse: &mut DrawSceneSkinned, eye: Vec3f, lod_scale: f32,
        fog: (Vec3f, f32), sun: &SunLight, frustum: Option<&Frustum>, stats: &mut RenderStats,
    ) {
        enum Copies {
            Placed(super::realm::PlacedModels),
            Attachments(Vec<ModelInstance>),
        }
        let active = std::mem::take(&mut self.deferred_models(phase).active);
        for list in [WorldModelLane::Placed, WorldModelLane::Attachment] {
            let held = match list {
                WorldModelLane::Placed => Copies::Placed(std::mem::take(&mut self.placed_models)),
                WorldModelLane::Attachment => Copies::Attachments(std::mem::take(&mut self.world_attachments)),
            };
            let instances = match &held {
                Copies::Placed(placed) => placed.view(),
                Copies::Attachments(attachments) => attachments.view(),
            };
            for &at in &active {
                // Borrow the queue's field only: the arms below take others.
                let queue = if phase == LayerPhase::Transmission { &self.glass_models } else { &self.blended_models };
                if queue.lanes[at].list != list { continue; }
                match &queue.lanes[at].lane {
                    LayerLane::Diffuse => {
                        self.draw_models_inner(cx, ModelDraw::Diffuse(diffuse), phase,
                            eye, lod_scale, &instances, list, fog, sun, frustum, stats);
                    }
                    LayerLane::Pbr => {
                        if let Some(mut draw) = self.pbr_draw.take() {
                            self.draw_models_inner(cx, ModelDraw::Pbr(&mut draw), phase,
                                eye, lod_scale, &instances, list, fog, sun, frustum, stats);
                            self.pbr_draw = Some(draw);
                        }
                    }
                    LayerLane::Splat => {
                        if let Some(mut draw) = self.splat_draw.take() {
                            self.draw_models_inner(cx, ModelDraw::Splat(&mut draw), phase,
                                eye, lod_scale, &instances, list, fog, sun, frustum, stats);
                            self.splat_draw = Some(draw);
                        }
                    }
                    LayerLane::Foliage => {
                        if let Some(mut draw) = self.foliage_draw.take() {
                            self.draw_models_inner(cx, ModelDraw::Foliage(&mut draw), phase,
                                eye, lod_scale, &instances, list, fog, sun, frustum, stats);
                            self.foliage_draw = Some(draw);
                        }
                    }
                    LayerLane::Custom(name) => {
                        let mut programs = std::mem::take(&mut self.custom_draws);
                        // Borrow both the key and its draw so replay keeps the registry nodes.
                        let bound = std::ops::Bound::Included(name.as_str());
                        if let Some((name, draw)) = programs.range_mut::<str, _>((bound, bound)).next() {
                            self.draw_models_inner(cx, ModelDraw::Custom(name, draw), phase,
                                eye, lod_scale, &instances, list, fog, sun, frustum, stats);
                        }
                        self.custom_draws = programs;
                    }
                }
            }
            match held {
                Copies::Placed(placed) => self.placed_models = placed,
                Copies::Attachments(attachments) => self.world_attachments = attachments,
            }
        }
        self.deferred_models(phase).active = active;
    }

    fn deferred_models(&mut self, phase: LayerPhase) -> &mut BlendedModels {
        match phase {
            LayerPhase::Transmission => &mut self.glass_models,
            _ => &mut self.blended_models,
        }
    }

    /// Install the lane's shader for this pass and return the optional no-clip variant. A draw
    /// held from before a live edit takes the edit first, so what follows binds the edited shader.
    fn select_model_shader(
        &mut self, cx: &mut Cx3d, vars: &mut DrawVars, lane: variants::ModelLane,
    ) -> Option<DrawShaderId> {
        vars.refresh_after_reload(cx.cx);
        let held = vars.draw_shader_id;
        let (full, opaque) = self.lane_shaders(cx.cx, lane, held);
        vars.draw_shader_id = self.select_lane_shader(cx.cx, lane, full, held, |id| cx.draw_shader_ready_here(id));
        opaque
    }

    /// Draw one world-model lane. Instances are grouped by model, so N
    /// copies of one prop cost ONE draw item with N instances rather than N
    /// draws — which is what makes a scene full of stock trees affordable.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_models_inner(
        &mut self,
        cx: &mut Cx3d,
        mut draw: ModelDraw<'_>,
        phase: LayerPhase,
        eye: Vec3f,
        lod_scale: f32,
        instances: &(impl ModelList + ?Sized),
        lane: WorldModelLane,
        fog: (Vec3f, f32),
        sun: &SunLight,
        frustum: Option<&Frustum>,
        stats: &mut RenderStats,
    ) {
        if phase == LayerPhase::Opaque {
            self.ensure_model_order(instances, lane, eye, lod_scale, frustum, stats, matches!(draw, ModelDraw::Diffuse(_)));
        }
        let instances = instances.view();
        if instances.len() == 0 {
            if let (WorldModelLane::Placed, LayerPhase::Opaque, ModelDraw::Diffuse(diffuse)) = (lane, phase, &mut draw) {
                // Request this pass's fallback pipeline before its first model arrives.
                let _ = self.select_model_shader(cx, &mut diffuse.draw_vars, variants::ModelLane::Diffuse);
            }
            return;
        }
        let pbr_lane = draw.is_pbr();
        // Shiny models draw matte until the PBR pipeline exists (Metal
        // compiles asynchronously), rather than vanishing. Decided in the
        // diffuse pass; the PBR pass that follows reads the same answer.
        if phase == LayerPhase::Opaque && !pbr_lane {
            if self.pbr_materials_enabled && self.pbr_draw.is_none() && self.has_pbr_copy(&instances, |_| true) {
                // Held VM (a script-driven draw is mid-apply): try again next
                // frame rather than drawing with no shader.
                self.pbr_draw = cx
                    .cx
                    .try_with_vm(|vm| Box::new(DrawScenePbr::script_new_with_default(vm)));
            }
            // The PBR lane's shader for this frame's features (variants.rs).
            if let Some(d) = self.pbr_draw.as_deref_mut() {
                d.skinned.draw_vars.refresh_after_reload(cx.cx);
            }
            let stock = self.pbr_draw.as_ref().and_then(|d| d.skinned.draw_vars.draw_shader_id);
            let shader = if stock.is_some() { self.lane_shaders(cx.cx, variants::ModelLane::Pbr, stock).0 } else { None };
            if let Some(d) = self.pbr_draw.as_deref_mut() {
                d.skinned.draw_vars.draw_shader_id = shader;
            }
            self.pbr_ready = shader.is_some_and(|id| cx.draw_shader_ready_here(id));
            #[cfg(test)]
            {
                self.pbr_ready |= self.glass.assume_ready && shader.is_some();
            }
            // Likewise shiny stock models leave the PBR lane for the
            // engine's IBL program only once its variant for this frame's
            // features can draw (renderer/stock_ibl.rs).
            let pass_id = cx.current_pass_id();
            self.confirm_stock_ibl(cx.cx, pass_id);
        }
        let custom_name = match &draw {
            ModelDraw::Custom(name, _) => Some(*name),
            _ => None,
        };
        let traced_name = match &draw {
            ModelDraw::Traced(name, _, _) | ModelDraw::TracedInside(name, _, _) => Some(*name),
            _ => None,
        };
        let traced_inside = matches!(draw, ModelDraw::TracedInside(..));
        let cull_faces = matches!(draw, ModelDraw::Traced(_, _, true) | ModelDraw::TracedInside(_, _, true));
        let view_transform = cull_faces.then(|| {
            cx.draw_lists[cx.get_current_draw_list_id().expect("traced draw list")].draw_list_uniforms.view_transform
        });
        // Shiny stock models under an environment leave the PBR lane for
        // the engine's IBL program (renderer/stock_ibl.rs): decided in the
        // diffuse pass above, read here by every lane so exactly one of
        // them draws them.
        let stock_ibl_on = self.stock_ibl_active();
        let stock_ibl_lane = custom_name == Some(stock_ibl::STOCK_IBL_MATERIAL);
        // A program's lane draws its layers only once this frame's decision
        // made it ready (realm.rs `prepare_custom_lanes`).
        let custom_ready = matches!(&draw, ModelDraw::Custom(_, m) if m.lane_ready);
        let screen_ctl = self.bind_model_lane(cx, &mut draw, eye, fog, sun);
        // The lane draws through the shader variant for this frame's
        // features, and draws that cut no pixel through the one without
        // `clip` (variants.rs).
        let model_lane = match &draw {
            ModelDraw::Diffuse(_) => Some(variants::ModelLane::Diffuse),
            ModelDraw::Pbr(_) => Some(variants::ModelLane::Pbr),
            ModelDraw::Foliage(_) => Some(variants::ModelLane::Foliage),
            ModelDraw::Splat(_) => Some(variants::ModelLane::Splat),
            _ => None,
        };
        let opaque = match (&mut draw, model_lane) {
            (draw, Some(model_lane)) => self.select_model_shader(cx, &mut draw.base().draw_vars, model_lane)
                .filter(|id| cx.draw_shader_ready_here(*id)),
            // A Splash material's variants of its own program; the one
            // without `clip` only when no hook of it can cut a pixel
            // (custom_material.rs).
            (ModelDraw::Custom(_, m), None) => {
                let (full, opaque) = m.shaders(cx.cx, self.lane_features());
                m.draw.draw_vars.draw_shader_id = full;
                opaque.filter(|id| cx.draw_shader_ready_here(*id))
            }
            _ => None,
        };
        let lane_shader = draw.base().draw_vars.draw_shader_id;
        let (hoisted, hoisted_opaque) = match (screen_ctl, model_lane, lane_shader) {
            (Some(_), Some(lane), Some(shader)) => self.hoisted_lane_shaders(cx, lane, shader),
            _ => (None, None),
        };
        // The copies that read the GI screen cache draw through the hoisted
        // variant: terrain tiles in any lane, and every copy of the splat
        // lane (the level's surfaces).
        let cache_shaders = (hoisted.or(lane_shader), hoisted_opaque.or(opaque));
        // Swaying models (a layer with wind) draw in the foliage lane once
        // its shader is ready, and in no other.
        let foliage_lane = matches!(draw, ModelDraw::Foliage(_));
        let foliage_ready = self.foliage_ready && matches!(lane, WorldModelLane::Placed);
        // Terrain tiles with paint draw in the splat lane once its shader is
        // ready, and in no other; until then the PBR lane draws their main
        // layer (their base texture).
        let splat_lane = matches!(draw, ModelDraw::Splat(_));
        let splat_ready = self.splat_ready && matches!(lane, WorldModelLane::Placed);
        // A model's far stand-in draws through the impostor shader, which has
        // the foliage/PBR lanes' layout: the lane swaps only the shader id
        // for that layer. Without it (the diffuse lane, or before its
        // pipeline exists) the model draws its own layers at every distance:
        // the stand-in's quad is not a picture on its own. The frame builds
        // it as soon as a resident model has a stand-in (realm.rs
        // `prepare_impostor_lane`).
        let impostor_shader = if matches!(draw, ModelDraw::Foliage(_) | ModelDraw::Pbr(_)) { self.impostor_shader } else { None };
        let impostor_scale = self.gpu_baker.impostor_scale();
        let caster_eye = self.gpu_baker.caster_eye();
        let terrain_blend_reach = self.terrain_blend_reach;
        let relief_steps = self.relief_steps;
        let ssr_floor = self.ssr.gloss_floor;
        let occluder_focus = self.occluder.focus();
        // Dynamic lights. STATICS share one transient-only block (their
        // lamp light is baked; only the dl_split prefix reaches them, so a
        // zeroed lamp region costs nothing and keeps their per-model
        // batching whole). DYNAMICS are per-INSTANCE: each looks up ITS OWN
        // precomputed grid cell (O(1), light_grid.rs) with a positional
        // dead-band, so a car parked under a lamp holds a byte-identical
        // block frame after frame — the no-flicker contract. Different
        // blocks split draw items on purpose (the append test compares
        // uniforms); a handful of extra items beats a light popping.
        let which = matches!(lane, WorldModelLane::Attachment) as usize;
        let empty_block = LightBlock::default();
        let mut static_block = [0.0f32; LIGHT_BLOCK_FLOATS];
        let static_split = if self.clustered_enabled { 0 } else { merge_transients_into_block(
            &empty_block,
            &self.frame_lights,
            self.frame_baked_count..self.frame_lights.len(),
            self.model_orders[which].anchor_all,
            &mut self.light_rank,
            &mut static_block,
        ) };
        // Which block the draw_vars currently carry; statics rewrite only
        // after a dynamic instance changed it.
        let mut dynamic_block_active = true;
        let mut model_order = std::mem::take(&mut self.model_orders[which]);
        let ModelOrder { slots, distances, order, inside_order, ao: model_ao, layered, pass_buf, moving, sways, .. } = &mut model_order;
        let order = if traced_inside { inside_order } else { order };
        // Layer-major: every copy's first layer, then every copy's second.
        // A multi-layer model (a tree: trunk, then leaves) drawn copy by
        // copy alternates geometry, and the batcher only appends to the
        // previous item of the same geometry: thousands of scattered trees
        // were thousands of draws. Stats and rigid parts count on pass 0.
        // Pass 0 walks every entry; later passes only the drawn entries that
        // have that many layers (entry, layer count).
        // The models are read, not cloned, per copy: set aside for the walk
        // (nothing below reads them through `self`) and put back after it.
        let static_models = std::mem::take(&mut self.static_models);
        // The layer material whose uniforms the draw holds now. Consecutive
        // copies of one model layer (a forest, a row of props) share it, and
        // `set_material` writes a dozen uniforms and up to four textures by
        // name each time: on the flight island that was the hottest program
        // code of the frame. A copy that changed the material's uniforms
        // after it (an item's glow, a fur shell) forces the next write; the
        // per-copy lamp gain is written for every copy anyway.
        let mut held_material: *const LayerMaterial = std::ptr::null();
        let mut record_lane = None;
        let mut glass_record_lane = None;
        // A split view holds its glass back and gives it the backdrop when it
        // replays; `backdrop_bound` while the draw carries it.
        let split = self.glass.backdrop.clone();
        let mut backdrop_bound = false;
        let lane_ssao = self.ssao.clone();
        let blended_lane = if phase == LayerPhase::Opaque {
            None
        } else {
            self.deferred_models(phase).find(lane, &draw)
        };
        let mut blended = blended_lane.map(|at| std::mem::take(&mut self.deferred_models(phase).lanes[at].layers)).unwrap_or_default();
        // A sequence key preserves the recorded order at equal distances
        // while the in-place sort needs no temporary allocation.
        blended.sort_unstable_by_key(|layer| (std::cmp::Reverse(distances[layer.entry.0].to_bits()), layer.sequence));
        if phase == LayerPhase::Opaque {
            layered.clear();
            moving.clear();
        }
        let (mut layer_pass, mut entry_index, mut moving_index) = (0, 0, 0);
        let mut fur_budget = 0;
        let mut last: Option<(usize, usize)> = None;
        let mut last_inside = None;
        // One body for the layer-major opaque walk and the distance-major
        // recorded walk. Advancing an opaque pass keeps the old entry order.
        loop {
            let (entry, layer) = match phase {
                LayerPhase::Opaque => {
                    let pass_order = if layer_pass == 0 { &order[..] } else { &pass_buf[..] };
                    if let Some(&entry) = pass_order.get(entry_index) {
                        entry_index += 1;
                        (entry, ModelLayer::Body(layer_pass))
                    } else if moving_index < moving.len() {
                        // The first pass gathered its moving layers: they follow it.
                        if moving_index == 0 {
                            order_moving_layers(moving, slots, distances);
                            last = None;
                        }
                        moving_index += 1;
                        moving[moving_index - 1]
                    } else {
                        layer_pass += 1;
                        layered.retain(|(_, n)| *n > layer_pass);
                        pass_buf.clear();
                        pass_buf.extend(layered.iter().map(|(e, _)| *e));
                        if pass_buf.is_empty() { break; }
                        entry_index = 0;
                        last = None;
                        continue;
                    }
                }
                LayerPhase::Transmission | LayerPhase::Blended => {
                    let Some(layer) = blended.get(entry_index) else { break };
                    entry_index += 1;
                    (layer.entry, layer.layer)
                }
            };
            let (i, lod_index, window) = entry;
            let count_copy = phase == LayerPhase::Opaque && layer == ModelLayer::Body(0);
            let Some(inst) = instances.get(i) else { continue };
            let dynamic = lane.is_dynamic(inst);
            let Some(at) = slots[i] else {
                continue;
            };
            let root = &static_models[at].1;
            let inv_height = 1.0 / root.max.y.max(0.5);
            let distance=distances[i];
            if phase != LayerPhase::Opaque || matches!(layer, ModelLayer::Body(_)) {
                fur_budget = 12_000usize.min(96_000usize.saturating_sub(stats.fur_triangles));
            }
            let loaded=if lod_index==0{root}else{&root.lods[lod_index-1].1};
            if count_copy {
                let count = usize::from(loaded.triangles > 0) + loaded.extra_draws.len();
                if count > 1 {
                    layered.push((entry, count));
                }
                // Schedule the moving layers before any lane can reject the body.
                moving.extend(loaded.part_layers().map(|part| (entry, part)));
            }
            let layer_draw = loaded.layer_draw(layer);
            let layer_material = layer_draw.map(|draw| draw.4);
            // A required layer has a single owner even if its program was never
            // installed. Test this before stock IBL, held shaders or custom lookup.
            let required = layer_material.and_then(|m| m.traced_required.as_ref());
            let owns_layer = match (required, traced_name) {
                (None, None) => true,
                (Some((program, TracedLayerRole::Outside)), Some(name)) => program.as_ref() == name,
                _ => false,
            };
            if !owns_layer { continue; }
            let effective = if traced_name.is_none() {
                inst.material_of(layer_material.map_or("", |m| m.name.as_ref()))
            } else {
                None
            };
            if traced_name.is_none() && phase == LayerPhase::Opaque {
                let sways = foliage_ready && sways[at];
                let paints = splat_ready && layer_material.is_some_and(|m| m.surface.as_ref().is_some_and(|s| s.splat.is_some()));
                // Lane filter. Both passes walk the same instance list — indices
                // address `lm_remaps` / `model_ground` / the light-cell key, so
                // they must not be renumbered — and each takes only the models
                // its shader owns.
                let uses_pbr_lane = self.pbr_materials_enabled && loaded.wants_pbr && self.pbr_ready;
                // The layer's own program takes it once this frame's decision
                // made that program ready, the stock lanes until then: one
                // lane, never both (a draw the HAL skips would stand in for
                // one it shows) and never none.
                let wanted_custom = effective.filter(|m| match custom_name {
                    Some(name) => custom_ready && name == m.name.as_str(),
                    None => self.custom_draws.get(&m.name).is_some_and(|d| d.lane_ready),
                });
                // A shiny stock model with no material of its own, while an
                // environment is registered: the stock IBL lane takes it and
                // the PBR lane leaves it (renderer/stock_ibl.rs). A material
                // it names is its own only while that one is installed: a
                // name that is not draws through the stock lanes anyway.
                let own_material = self.has_own_material(effective, custom_name);
                // A painted terrain tile stays with the splat lane (its layers).
                // Glass of a split view stays on the stock PBR program, which
                // reads the backdrop.
                let split_glass = split.is_some() && !own_material && layer_material.is_some_and(|m| m.optics.transmits());
                let takes_stock_ibl = !paints && !split_glass && stock_ibl::takes_stock_ibl(stock_ibl_on, uses_pbr_lane, own_material, sways);
                if let Some(name) = custom_name {
                    if stock_ibl_lane {
                        // Its own instances, plus any that name the program
                        // outright (an engine name, but never a vanished model).
                        if !(takes_stock_ibl || wanted_custom.map(|m| m.name.as_str()) == Some(name)) { continue; }
                    } else {
                        if wanted_custom.map(|m| m.name.as_str()) != Some(name) { continue; }
                    }
                } else if paints != splat_lane || if splat_lane {
                    // A painted terrain tile draws in the splat lane only.
                    wanted_custom.is_some() || takes_stock_ibl || sways
                } else {
                    stock_ibl::stock_lane_skips(wanted_custom.is_some(), takes_stock_ibl, sways, foliage_lane, uses_pbr_lane, pbr_lane)
                } {
                    continue;
                }
                // Drawn short of whole (`drew_fallback`): a shiny model on the
                // diffuse lane while the PBR pipeline compiles, or, on any stock
                // lane, a layer whose own material's pipeline is still being
                // made. A pipeline that failed draws stock for good: nothing to
                // wait for.
                if custom_name.is_none()
                    && ((!pbr_lane && self.pbr_materials_enabled && loaded.wants_pbr && !self.pbr_ready)
                        || (wanted_custom.is_none() && effective.is_some_and(|m| self.custom_draws.get(&m.name)
                            .and_then(|d| d.draw.draw_vars.draw_shader_id).is_some_and(|id| !cx.cx.draw_shader_failed(id)))))
                {
                    self.items.fallback = true;
                }
            }
            let cluster = layer_material.and_then(|m| m.cluster_bounds)
                .filter(|_| loaded.morph.is_none() && self.element_reach.is_none());
            // A shared draw stands for copies the order already tested.
            let shared = which == 0 && phase == LayerPhase::Opaque && traced_name.is_none()
                && self.placed_blocks.resident.batch(at, i).is_some();
            let mut narrowed = false;
            if let Some(view) = frustum.filter(|_| phase == LayerPhase::Opaque && (cluster.is_some() || !shared && inst.has_custom())) {
                // Node animation has no fixed rest bounds. Splash displacement
                // and the validated fur recipe can leave the mesh by a known amount.
                let pad = match &draw { ModelDraw::Custom(_, m) => m.bounds_pad, _ => 0.0 };
                let margin = Vec3f::all(0.05 + pad);
                let (lo, hi) = cluster.unwrap_or((root.min, root.max));
                let loose = sways[at] || root.stand_in.is_some() || !loaded.driven_parts.is_empty();
                let geometric = view.geometric();
                let raster = &self.placed_blocks.occlusion.raster;
                let in_view = |copy: &ModelInstance| {
                    let view = if loose || copy.depth_order != 0.0 { &geometric } else { view };
                    view.intersects_obb(lo - margin, hi + margin, &copy.transform)
                };
                // A cluster is fixed geometry: what hides its box hides it.
                let hidden = |copy: &ModelInstance| cluster.is_some()
                    && raster.occluded_obb(lo - margin, hi + margin, &copy.transform, drawn_depth(copy));
                let shown = if shared {
                    // One draw for all copies: of each only the clusters seen.
                    narrowed = true;
                    self.placed_blocks.resident.narrow(at, i, |row| in_view(&instances[row]) && !hidden(&instances[row]))
                } else if !loaded.anim_parts.is_empty() {
                    true
                } else {
                    let seen = in_view(inst);
                    let behind = seen && hidden(inst);
                    stats.clusters_occluded += behind as u64;
                    seen && !behind
                };
                if !shown {
                    if count_copy && !traced_inside && cluster.is_none() {
                        match lane {
                            WorldModelLane::Placed => stats.model_culled += 1,
                            WorldModelLane::Attachment => stats.world_attachment_culled += 1,
                        }
                    }
                    continue;
                }
            }
            if !stock_ibl_lane {
                if let (ModelDraw::Custom(_, d), Some(material)) = (&mut draw, effective) {
                    d.draw.set_params(cx.cx, material.params);
                    if d.glazing.is_some() {
                        let body = matches!(layer, ModelLayer::Body(_)) && matches!(lane, WorldModelLane::Placed);
                        self.glass.portals.place(cx.cx, &mut d.draw.draw_vars, &inst.transform, body && d.rooms.is_some());
                    }
                }
            }
            // Per draw item: the morph source belongs to this model LOD, the
            // same `loaded` that picks the geometry and binds `morph_map`.
            // The weights are uniforms too: copies posed alike share an item.
            draw.base().draw_vars.set_uniform(cx.cx,id!(morph_ctl),&[0.0,0.0,0.0,0.0]);
            // The host's element lookup, bound by name in whatever shader (lane, variant) this item draws
            // through: a slot-index bind into a shader whose slot 6 is another map reads garbage.
            if let Some((map, ctl)) = &self.element_lookup {
                if let Some(shader) = draw.base().draw_vars.draw_shader_id {
                    if let Some(slot) = cx.draw_shaders[shader.index].mapping.textures.iter().position(|t| t.id == id!(elem_map)) {
                        draw.base().draw_vars.set_texture(slot, map);
                        draw.base().draw_vars.set_uniform(cx.cx, id!(elem_ctl), ctl);
                    }
                }
            }
            draw.base().draw_vars.set_uniform(cx.cx, id!(host_clip), &self.clip_plane.unwrap_or([0.0; 4]));
            let host_box = self.host_box.unwrap_or([[0.0; 4]; 3]);
            draw.base().draw_vars.set_uniform(cx.cx, id!(host_box0), &host_box[0]);
            draw.base().draw_vars.set_uniform(cx.cx, id!(host_box1), &host_box[1]);
            draw.base().draw_vars.set_uniform(cx.cx, id!(host_box2), &host_box[2]);
            if let Some(morph)=&loaded.morph{
                let target=match lane{WorldModelLane::Placed=>ModelTarget::Instance(i),WorldModelLane::Attachment=>ModelTarget::Attachment(i)};
                let weights=self.model_anim_state.morph_weights(&target,&inst.model,&morph.source);
                draw.base().draw_vars.set_uniform(cx.cx,id!(morph_ctl),&[morph.source.width as f32,morph.source.height as f32,morph.source.vertices as f32,morph.source.targets as f32]);
                draw.base().set_morph_weights(cx.cx,&weights);
                if let Some(shader)=draw.base().draw_vars.draw_shader_id{if let Some(slot)=cx.draw_shaders[shader.index].mapping.textures.iter().position(|t|t.id==id!(morph_map)){draw.base().draw_vars.set_texture(slot,&morph.texture);}}
            }
            let group = (which == 0 && phase == LayerPhase::Opaque && traced_name.is_none())
                .then(|| self.placed_blocks.resident.batch(at, i)).flatten();
            let copies = group.as_ref().map_or(1, |batch| batch.count());
            let group_clip = group.as_ref().is_some_and(|batch| batch.clips());
            let group_fade = group.map(|batch| batch.fades());
            let prelit = loaded.prelit;
            let has_lightmap_source = loaded.lm_source.is_some();
            // The pack's baked occlusion, on slot 1. Packs share atlases;
            // a model's copies are adjacent (the order above), so the
            // binding changes at most once per model group. Resolved once
            // per model and frame, not searched per copy.
            let ao_at = *model_ao[at].get_or_insert_with(|| self
                .model_pack
                .iter()
                .find(|(m, _)| *m == inst.model)
                .and_then(|(_, pack)| self.ao_textures.iter().position(|(k, _)| k == pack)));
            let ao_tex = ao_at.map(|k| &self.ao_textures[k].1);
            let keeps_ao = ao_tex.is_some() && lod_index == 0 && traced_name.is_none();
            if let Some(t) = ao_tex.filter(|_| lod_index == 0 && traced_name.is_none()) {
                draw.base().draw_vars.set_texture(1, t);
                draw.base().draw_vars.set_uniform(cx.cx, id!(ao_enabled), &[1.0]);
                stats.ao_bound += (count_copy && !traced_inside) as u64 * copies as u64;
            } else {
                draw.base().draw_vars.set_uniform(cx.cx, id!(ao_enabled), &[0.0]);
                stats.ao_missing += (count_copy && !traced_inside) as u64 * copies as u64;
            }
            draw.base().transform = inst.transform;
            draw.base().tint = inst.tint;
            // A crossfading copy's window replaces its w (a plate's
            // number blanks for the few frames of the dissolve).
            let adjust = if window > 0.0 { vec4(inst.color_adjust.x, inst.color_adjust.y, inst.color_adjust.z, window) } else { inst.color_adjust };
            draw.base().color_adjust_ctl = adjust;
            // Screen-door cuts: the streamed-LOD dither, and the occluder
            // fade wherever its cone can reach this copy.
            // The level's ground (terrain tiles, road ribbons) never
            // fades: a dithered hole in the ground shows the void under
            // it, and a tile's bounding sphere (hundreds of metres) is
            // always inside the fade cone, which kept every ground tile
            // on the discarding pipeline: hidden ground under a city
            // then shaded in full (gpuperf lane, citydrive).
            let terrain = inst.model.starts_with("gen/surface/level-terrain");
            // Legacy terrain has no grid levels and still needs a
            // world-space distance for the paint blend.
            let tile_distance = if terrain && !root.has_grid_lod() {
                let (center, radius) = variants::bounding_sphere(root.min, root.max, &inst.transform);
                ((center - eye).length() - radius).max(0.0)
            } else { distance };
            let ground = terrain || inst.model.starts_with("gen/surface/level-road");
            let screen_clip = group_clip || adjust.w > 0.5
                || !ground && group_fade.unwrap_or_else(|| occluder_focus.is_some_and(|focus| {
                    let (center, radius) = variants::bounding_sphere(root.min, root.max, &inst.transform);
                    variants::in_occluder_fade(eye, focus, center, radius)
                }));
            // This copy's window into the light atlas; zero disables — a
            // dynamic prop or an unbaked model lights analytically as before.
            draw.base().lm_rect = if dynamic || !has_lightmap_source {
                Vec4f::default()
            } else {
                self.lm_remaps.get(i).copied().unwrap_or_default()
            };
            // Dynamic-light gate: dynamics sum every uniform slot (lamps
            // included), statics only the transient prefix — their lamp
            // light is already in the atlas RGB.
            draw.base().dl_apply = if dynamic { 1.0 } else { 0.0 };
            draw.base().depth_bias = inst.depth_order * 1.0e-3;
            if dynamic && !self.clustered_enabled {
                // This instance's OWN cell block + transients, and its
                // ground plane for the sun-ray-projected shadow sample.
                let (x, z) = (inst.transform.v[12], inst.transform.v[14]);
                let cell = self.stable_light_cell(lane.light_key(i), x, z);
                let block = match cell {
                    Some(c) => self.light_grid.block_of(c),
                    None => &empty_block,
                };
                let split = merge_transients_into_block(
                    block,
                    &self.frame_lights,
                    self.frame_baked_count..self.frame_lights.len(),
                    vec3f(x, inst.transform.v[13], z),
                    &mut self.light_rank,
                    &mut self.light_block_scratch,
                );
                write_light_block(cx.cx, &mut draw.base().draw_vars, &self.light_block_scratch, split);
                draw.base().ground_y = match lane {
                    WorldModelLane::Placed => self.model_ground.get(i),
                    WorldModelLane::Attachment => self.world_attachment_ground.get(i),
                }
                .copied()
                .unwrap_or(0.0);
                dynamic_block_active = true;
            } else if dynamic_block_active {
                write_light_block(cx.cx, &mut draw.base().draw_vars, &static_block, static_split);
                draw.base().ground_y = 0.0;
                dynamic_block_active = false;
            }
            if dynamic && self.clustered_enabled {
                draw.base().ground_y = match lane {
                    WorldModelLane::Placed => self.model_ground.get(i),
                    WorldModelLane::Attachment => self.world_attachment_ground.get(i),
                }.copied().unwrap_or(0.0);
            }
            if count_copy && !traced_inside && last.is_none_or(|(slot, level)| slot != at || level != lod_index) {
                match lane {
                    WorldModelLane::Placed => stats.model_draws += 1,
                    WorldModelLane::Attachment => stats.world_attachment_draws += 1,
                }
                last = Some((at, lod_index));
            }
            if count_copy && !traced_inside { match lane {
                WorldModelLane::Placed => {
                    stats.model_instances += copies as u64;
                    stats.model_triangles += loaded.triangles * copies;
                }
                WorldModelLane::Attachment => {
                    stats.world_attachment_instances += 1;
                    stats.world_attachment_triangles += loaded.triangles;
                }
            } }
            let Some((geometry_id, texture, detail, dscale, material)) = layer_draw else { continue };
            let body_layer = match layer {
                ModelLayer::Animated(part, _) => {
                    let target = match lane {
                        WorldModelLane::Placed => ModelTarget::Instance(i),
                        WorldModelLane::Attachment => ModelTarget::Attachment(i),
                    };
                    let pose = self.model_anim_state.transform(&target, &inst.model, &loaded.anim_parts[part].def);
                    draw.base().transform = Mat4f::mul(&inst.transform, &pose);
                    None
                }
                ModelLayer::Driven(part, _) => {
                    let def = &loaded.driven_parts[part].def;
                    let pose = inst.part_poses.iter().find(|pose| pose.connection == def.connection)
                        .map(|pose| pose.transform).unwrap_or_else(|| def.rest_transform());
                    draw.base().transform = Mat4f::mul(&inst.transform, &pose);
                    None
                }
                ModelLayer::Body(index) => Some(index),
            };
            if body_layer.is_none() {
                // Moving layers have no chart in the static light atlas.
                draw.base().lm_rect = Vec4f::default();
                last = None;
                if phase == LayerPhase::Opaque && !traced_inside {
                    let triangles = cx.cx.geometries[geometry_id].index_count / 3;
                    match lane {
                        WorldModelLane::Placed => stats.model_triangles += triangles,
                        WorldModelLane::Attachment => stats.world_attachment_triangles += triangles,
                    }
                }
            }
            // Only the fixed geometry crossfades to the model's far stand-in.
            let impostor_at = impostor_shader.filter(|_| body_layer.is_some()).map_or(0.0, |_| {
                loaded.stand_in.map_or(0.0, |s| s.distance * impostor_scale)
            });
            'submit: {
                let stand_in = traced_name.is_none() && body_layer.is_some() && material.is_impostor();
                let mut layer_window = 0.0f32;
                if impostor_at > 0.0 {
                    match chain_fade_windows(impostor_at, distance).filter(|_| window <= 0.0) {
                        Some((near, next)) => layer_window = if stand_in { next } else { near },
                        None => if stand_in != (distance >= impostor_at) { break 'submit; },
                    }
                } else if stand_in {
                    break 'submit;
                }
                draw.base().color_adjust_ctl.w = if layer_window > 0.0 { layer_window } else { adjust.w };
                // A splat-lane surface reads the cache like a terrain tile: a
                // gather per pixel cost a view filled with level surfaces
                // 2-3 ms at the bench Mac's p95.
                let cached = terrain || (splat_lane && !stand_in);
                let (shader, item_opaque) = if stand_in {
                    (impostor_shader, None)
                } else if cached {
                    cache_shaders
                } else {
                    (lane_shader, opaque)
                };
                draw.base().draw_vars.draw_shader_id = shader;
                draw.base().draw_vars.geometry_id = Some(geometry_id);
                // Fade the self-shadow comparison with this copy's caster,
                // independently of the visible model's LOD.
                let own = match (root.stand_in, caster_eye) {
                    (Some(s), Some(eye)) if body_layer.is_some() && !dynamic => {
                        let weight = crate::gpu_lightmap::stand_in_weight(&inst.transform, eye, s.distance * impostor_scale);
                        [s.centre.x, s.centre.y, s.centre.z, weight]
                    }
                    _ => [0.0; 4],
                };
                draw.base().draw_vars.set_uniform(cx.cx, id!(csm_own), &own);
                // Traced draws carry screen-cache sampling in their own shader.
                let gi_cached = cached || traced_name.is_some();
                if let Some(ctl) = screen_ctl {
                    draw.base().draw_vars.set_uniform(cx.cx, id!(gi_screen_ctl), &[if gi_cached { ctl[0] } else { 0.0 }, ctl[1], ctl[2], ctl[3]]);
                }
                // The reflection capture finishes only what the reflection passes read (shaders/pbr.rs).
                draw.base().draw_vars.set_uniform(cx.cx, id!(ssr_pass_floor), &[ssr_floor]);
                if traced_name.is_none() {
                    draw.base().draw_vars.set_texture(0, texture);
                    draw.base().draw_vars.set_texture(5, detail);
                }
                // A painted tile's slot 0 is its layers' albedo array; a
                // far one paints its heaviest layer only, beyond the
                // tier's reach.
                if let Some(p) = material.surface.as_ref().and_then(|s| s.splat.as_ref()).filter(|_| splat_lane) {
                    draw.base().draw_vars.set_texture(0, &p.albedo);
                    draw.base().draw_vars.set_uniform(cx.cx, id!(splat_blend), &[if tile_distance > terrain_blend_reach { 0.0 } else { 1.0 }]);
                    draw.base().draw_vars.set_uniform(cx.cx, id!(splat_relief_steps), &[relief_steps]);
                    draw.base().draw_vars.set_uniform(cx.cx, id!(splat_ssr_floor), &[ssr_floor]);
                }
                draw.base().draw_vars.set_uniform(cx.cx, id!(detail_st), &[dscale[0], dscale[1]]);
                // An IBL material reads its environment on the detail slot.
                if let ModelDraw::Custom(_, m) = &mut draw { if m.captures { self.reflection_probes.captures.bind(cx.cx, &mut m.draw.draw_vars); } else if let Some(t) = m.texture.clone() { m.draw.draw_vars.set_texture(5, &t); } else if let (true, Some(t)) = (m.ibl, self.ibl_texture()) { m.draw.draw_vars.set_texture(5, t); } }
                draw.base().prelit = if prelit { 1.0 } else { 0.0 };
                if !std::ptr::eq(held_material, material) {
                    draw.set_material(cx.cx, material);
                    held_material = material;
                    if splat_lane { self.bind_grass_cover(cx.cx, &mut draw); }
                }
                if traced_name.is_some() {
                    // set_material resets the raster options. This lane keeps
                    // its own draw struct, so a mesh sibling keeps its options.
                    let base = draw.base();
                    base.draw_vars.options.cull_mode = view_transform.as_ref().map_or(CullMode::None, |view| {
                        traced_cull_mode(mat4_det3(&Mat4f::mul(view, &base.transform)), traced_inside)
                    });
                    base.draw_vars.options.depth_write = true;
                    base.draw_vars.options.alpha_blend = false;
                    base.lm_rect = Vec4f::default();
                    base.draw_vars.set_uniform(cx.cx, id!(ao_enabled), &[0.0]);
                    base.draw_vars.set_uniform(cx.cx, id!(surface_on), &[1.0]);
                    base.draw_vars.set_uniform(cx.cx, id!(alpha_mode), &[0.0]);
                    base.draw_vars.set_uniform(cx.cx, id!(fur), &[0.0; 4]);
                }
                draw.light_lamp(cx.cx, material, inst.lamps, self.lamp_level);
                // Transmissive layers under a stock program. In a split view
                // they write depth over the seeded world (the nearest face
                // wins), unless authored as blended; otherwise they blend as a
                // surface of partial coverage and write no depth.
                let glass = !loaded.prelit && material.optics.transmits()
                    && (stock_ibl_lane || matches!(draw, ModelDraw::Pbr(_)));
                if glass {
                    let authored_blend = material.surface.as_ref().is_some_and(|s| s.definition.alpha_mode == 2);
                    let blend = split.is_none() || authored_blend;
                    let options = &mut draw.base().draw_vars.options;
                    options.alpha_blend = blend;
                    options.depth_write = !blend;
                    if phase == LayerPhase::Opaque && split.is_some() && !blend {
                        self.glass_models.record(&mut glass_record_lane, lane, &draw, entry, layer);
                        break 'submit;
                    }
                }
                match &split {
                    Some((sharp, blurred)) if glass && phase != LayerPhase::Opaque => {
                        let vars = &mut draw.base().draw_vars;
                        super::frame::bind_texture_named(cx.cx, vars, id!(ssao_map), sharp);
                        super::frame::bind_texture_named(cx.cx, vars, id!(ao_map), blurred);
                        vars.set_uniform(cx.cx, id!(ssao_ctl), &[-1.0, 0.0, 0.0, 0.0]);
                        vars.set_uniform(cx.cx, id!(ao_enabled), &[0.0]);
                        backdrop_bound = true;
                    }
                    _ if backdrop_bound => {
                        // The copy's own AO atlas, if any, is bound again above.
                        self.unbind_backdrop(cx.cx, &mut draw.base().draw_vars, &lane_ssao, !keeps_ao);
                        backdrop_bound = false;
                    }
                    _ => {}
                }
                if phase == LayerPhase::Opaque && draw.base().draw_vars.options.alpha_blend {
                    self.blended_models.record(&mut record_lane, lane, &draw, entry, layer);
                    break 'submit;
                }
                // A world item's copy may glow on its own (items.rs).
                if matches!(lane, WorldModelLane::Placed) {
                    if let Some(e) = i.checked_sub(instances.len().saturating_sub(self.items.appended)).and_then(|k| self.items.glow.get(k)).filter(|e| e.x + e.y + e.z > 0.0) {
                        draw.add_emission(cx.cx, *e);
                        held_material = std::ptr::null();
                    }
                }
                if material.surface.as_ref().is_some_and(|s| s.definition.fur.is_some()) {
                    held_material = std::ptr::null();
                }
                if let Some(s) = material.surface.as_ref().filter(|s| s.definition.wind > 0.0) {
                    // Sway in metres at the top at wind 1 in a 6 m/s wind;
                    // leaves (cut-out layers) flutter on top of the sway.
                    let d = &s.definition;
                    let flutter = if d.alpha_mode == 1 { d.wind * 0.035 } else { 0.0 };
                    // A morphing model never sways (the lanes are shared).
                    let morph_ctl = draw.base().uniform_value(cx.cx, id!(morph_ctl));
                    if morph_ctl[3] < 0.5 {
                        draw.base().draw_vars.set_uniform(cx.cx, id!(morph_ctl), &[morph_ctl[0], morph_ctl[1], morph_ctl[2], -1.0]);
                        let (state, scroll) = (self.wind_clock.state(), self.wind_clock.scroll());
                        draw.base().set_morph_lanes(cx.cx, &[[d.wind * 0.35, inv_height, 0.0, flutter], state, scroll]);
                    }
                }
                let cut = glass || screen_clip || stand_in || layer_window > 0.0 || self.clip_plane.is_some() || self.host_box.is_some() || match &material.surface {
                    // Masked layers discard; deferred blended layers keep
                    // the stock pipeline (the no-discard variant is opaque).
                    Some(surface) if pbr_lane => surface.definition.alpha_mode != 0,
                    _ => material.cutout,
                };
                let owner = if cx.draw_owners_armed() {
                    let label = self.draw_names.model(cx.cx, &inst.model, lod_index, body_layer.unwrap_or(0), stand_in);
                    cx.enter_draw_label(label)
                } else {
                    0
                };
                let group = (at, lod_index, body_layer);
                if traced_inside && last_inside != Some(group) && draw.base().draw_vars.can_instance() {
                    stats.traced_inside_draws += 1;
                    last_inside = Some(group);
                }
                let batch = if which == 0 && phase == LayerPhase::Opaque && traced_name.is_none() {
                    let fixed_body = body_layer.is_some() && window <= 0.0 && layer_window <= 0.0
                        && !has_lightmap_source && material.surface.as_ref().is_none_or(|s| s.definition.fur.is_none());
                    self.placed_blocks.resident.submission(at, i, fixed_body, narrowed)
                } else { None };
                stats.submitted_triangles += cx.cx.geometries[geometry_id].index_count / 3 * batch.as_ref().map_or(1, |b| b.rows());
                stats.fur_triangles += if let Some(batch) = batch {
                    batch.draw(cx, &mut self.row_recordings, draw.base(), instances, item_opaque.filter(|_| !cut));
                    0
                } else {
                    // Moving layers too: only the variant without `clip` writes the reflection
                    // surface, and without it a pixel keeps the gloss of what it covers.
                    draw.submit(cx, distance, &mut fur_budget, item_opaque.filter(|_| !cut))
                };
                cx.exit_draw_label(owner);
            }
            draw.base().draw_vars.draw_shader_id = lane_shader;
            draw.base().color_adjust_ctl.w = adjust.w;
            if root.stand_in.is_some() {
                draw.base().draw_vars.set_uniform(cx.cx, id!(csm_own), &[0.0; 4]);
            }
        }
        if backdrop_bound {
            self.unbind_backdrop(cx.cx, &mut draw.base().draw_vars, &lane_ssao, true);
        }
        if let Some(at) = blended_lane {
            self.deferred_models(phase).lanes[at].layers = blended;
        }
        self.static_models = static_models;
        self.model_orders[which] = model_order;
    }

    /// Give a draw that carried the glass backdrop its own AO inputs back: no
    /// later draw, this frame or next, may hold a split view's targets.
    fn unbind_backdrop(&self, cx: &Cx, vars: &mut DrawVars, ssao: &Option<(Texture, f32)>, ao_atlas: bool) {
        super::frame::unbind_texture_named(cx, vars, id!(ssao_map));
        if ao_atlas {
            super::frame::unbind_texture_named(cx, vars, id!(ao_map));
        }
        if let Some((texture, _)) = ssao {
            super::frame::bind_texture_named(cx, vars, id!(ssao_map), texture);
        }
        vars.set_uniform(cx, id!(ssao_ctl), &self.ssao_ctl(ssao.as_ref().map_or(0.0, |s| s.1)));
    }

    /// Everything a world-model lane binds ONCE before its instances: the
    /// cluster and GI tables, sun and fog, shading space, the specular eye,
    /// screen-space AO, the lightmap atlas, the cascades and the ground
    /// light field. Shared by the placed/attachment lanes and the streamed
    /// world lane (stream_draw.rs), so they can never shade differently.
    /// Returns the GI screen cache's switch for terrain, splat and traced surfaces.
    pub(super) fn bind_model_lane(
        &mut self,
        cx: &mut Cx3d,
        draw: &mut ModelDraw<'_>,
        eye: Vec3f,
        fog: (Vec3f, f32),
        sun: &SunLight,
    ) -> Option<[f32; 4]> {
        let pbr_lane = draw.is_pbr();
        draw.base().draw_vars.ensure_compiled(cx.cx);
        // Mesh lanes share a fixed layout. A traced pass owns its binding
        // layout; resolve the lighting slots once for this list of instances.
        let [light_slot, top_slot, csm_slot, ssao_slot] = if matches!(draw, ModelDraw::Traced(..) | ModelDraw::TracedInside(..)) {
            let vars = &mut draw.base().draw_vars;
            vars.set_uniform(cx.cx, id!(trace_depth_map), &[1.0, 0.0]);
            let shader = vars.draw_shader_id.expect("ready traced surface");
            let textures = &cx.draw_shaders[shader.index].mapping.textures;
            [id!(light_map), id!(top_map), id!(csm_map), id!(ssao_map)]
                .map(|name| textures.iter().position(|t| t.id == name))
        } else {
            [Some(2), Some(3), Some(4), Some(7)]
        };
        self.clustered.bind(cx.cx, &mut draw.base().draw_vars, self.clustered_enabled);
        self.gi.bind(cx.cx, &mut draw.base().draw_vars);
        let screen_ctl = self.gi.bind_screen_cache(cx.cx, &mut draw.base().draw_vars, self.gi.last_scene_origin);
        self.bind_output_dither(cx.cx, &mut draw.base().draw_vars);
        if matches!(draw, ModelDraw::Traced(..) | ModelDraw::TracedInside(..)) {
            self.bind_ibl(cx.cx, &mut draw.base().draw_vars);
        }
        // An IBL program's control of its two lookups: the lane's scale,
        // and for the stock IBL program whether the fill comes from the
        // map (renderer/stock_ibl.rs).
        if let ModelDraw::Custom(name, m) = draw {
            if m.ibl {
                if m.plan.builtins.contains(&makepad_render_material::builtin::Builtin::Ibl) {
                    self.bind_ibl_lane(cx.cx, name, &mut m.draw.draw_vars);
                } else {
                    // A host texture owns the detail slot. An optional
                    // reflection hook then falls back to the sky.
                    let ctl = if m.texture.is_none() && self.ibl_texture().is_some() && self.pbr_materials_enabled {
                        self.ibl_lane_ctl(true)
                    } else { [0.0; 4] };
                    m.draw.draw_vars.set_uniform(cx.cx, id!(ibl_ctl), &ctl);
                }
            }
        }
        // Sun, fog and the debug switches, once for the whole lane. They are
        // uniforms rather than instance lanes -- the vertex stage ran out of
        // D3D11 input registers -- which is also what they describe: one
        // frame has one sun and one fog, whatever draws under them.
        {
            let lm_debug = self.lm_debug;
            let vars = &mut draw.base().draw_vars;
            sun.write_uniforms(cx.cx, vars);
            vars.set_uniform(cx.cx, id!(light_dir), &[sun.dir.x, sun.dir.y, sun.dir.z]);
            vars.set_uniform(cx.cx, id!(fog_color), &[fog.0.x, fog.0.y, fog.0.z]);
            vars.set_uniform(cx.cx, id!(fog_density), &[fog.1]);
            vars.set_uniform(cx.cx, id!(depth_clip), &[1.0]);
            vars.set_uniform(cx.cx, id!(lm_debug), &[lm_debug]);
        }
        // Shading space, once for the whole lane: written before anything
        // binds, so every draw item of the frame reads the same value.
        {
            let display = self.display_transform;
            let vars = &mut draw.base().draw_vars;
            vars.set_uniform(cx.cx, id!(display), &[display, 0.0, 0.0, 0.0]);
        }
        // The specular lobe is the one term in this renderer that needs the
        // camera. TRUE world position, matching v_csm.xyz / v_csm_n.
        if pbr_lane {
            let vars = &mut draw.base().draw_vars;
            vars.set_uniform(cx.cx, id!(eye), &[eye.x, eye.y, eye.z, 0.0]);
        }
        // The follow-camera occluder fade, once for the whole lane (both
        // model shaders declare it; w = 0 switches it off).
        {
            let (push, focus, clear) = self.occluder.uniforms();
            let vars = &mut draw.base().draw_vars;
            vars.set_uniform(cx.cx, id!(occ_eye), &[eye.x, eye.y, eye.z, push]);
            vars.set_uniform(cx.cx, id!(occ_focus), &[focus.x, focus.y, focus.z, clear]);
        }
        // Screen-space AO, once for the whole lane (both lanes pass through
        // here). Ambient-only by shader law; strength 0 = the slot is never
        // sampled. The visibility remains in ssao_map.x for both lanes.
        {
            let ssao = self.ssao.clone();
            let ctl = self.ssao_ctl(ssao.as_ref().map_or(0.0, |s| s.1));
            let vars = &mut draw.base().draw_vars;
            match &ssao {
                Some((tex, _)) => {
                    if let Some(slot) = ssao_slot { vars.set_texture(slot, tex); }
                    vars.set_uniform(cx.cx, id!(ssao_ctl), &ctl);
                }
                None => {
                    // Nor bound (by name: the slot differs between programs): no AO texture of an
                    // earlier frame, or of the scene's draw for an aux one, stays the lane's input.
                    super::frame::unbind_texture_named(cx.cx, vars, id!(ssao_map));
                    vars.set_uniform(cx.cx, id!(ssao_ctl), &[0.0, 0.0, 0.0, 0.0]);
                }
            }
        }
        // One atlas for the whole static scene, so binding it here costs
        // nothing per instance and never breaks batching.
        let lm_tex = self.lightmap_texture(cx.cx);
        if let Some(slot) = light_slot { draw.base().draw_vars.set_texture(slot, &lm_tex); }
        if let Some(slot) = csm_slot {
            let csm = self.gpu_baker.csm_binding();
            Self::write_csm_uniforms(cx.cx, &mut draw.base().draw_vars, &csm, &lm_tex, slot, self.shadow_debug);
        }
        // The ground region, for DYNAMIC instances' baked sun shadow (a
        // driven car crossing a house's shadow darkens). A channel only —
        // their lamp light is analytic. The shadow-top plane rides along so
        // a dynamic lifted above the blocker rejects the ground's shadow.
        {
            let (top_tex, top_base, top_range) = self.lm_top_binding(cx.cx);
            if let Some(slot) = top_slot { draw.base().draw_vars.set_texture(slot, &top_tex); }
            draw.base().draw_vars.set_uniform(
                cx.cx,
                id!(lm_top_decode),
                &[top_base, top_range, 0.0, 0.0],
            );
            let lm_settled = self.gpu_baker.settled_uniform();
            draw.base().draw_vars.set_uniform(cx.cx, id!(lm_settled), &lm_settled);
            let (g_rect, g_world) = self.lm_ground.unwrap_or_default();
            draw.base().draw_vars.set_uniform(
                cx.cx,
                id!(lm_ground_rect),
                &[g_rect.x, g_rect.y, g_rect.z, g_rect.w],
            );
            draw.base().draw_vars.set_uniform(
                cx.cx,
                id!(lm_ground_world),
                &[g_world.x, g_world.y, g_world.z, g_world.w],
            );
        }
        screen_ctl
    }

    pub(super) fn has_pbr_copy(&self, instances: &(impl ModelList + ?Sized), eligible: impl Fn(&ModelInstance) -> bool) -> bool {
        // Most scenes have no attachments: their empty list asks here in every view.
        if instances.view().len() == 0 {
            return false;
        }
        let shiny: std::collections::HashSet<&str> = self.static_models.iter()
            .filter(|(_, m)| m.wants_pbr).map(|(k, _)| k.as_str()).collect();
        !shiny.is_empty() && instances.view().live().any(|(_, inst)| shiny.contains(inst.model.as_str()) && eligible(inst))
    }

    /// The specular half of the model pass: the same instance list, walked
    /// again for the models whose material carries shininess.
    ///
    /// The shader is the renderer's own, built on first use rather than lent
    /// through `SceneDraws` (the `sky_draw` pattern). That is deliberate: a
    /// host does not opt into PBR, a MODEL does, and every existing host —
    /// VJ, sandbox, the thumbnailer — gets the lane the moment it loads a
    /// shiny GLB without touching its widget or its script.
    ///
    /// Costs nothing when the scene has no shiny models: `wants_pbr` is a
    /// bool on an already-resident struct, so the early-out below is one
    /// linear scan of the instance list and no GPU work at all.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_pbr_models(
        &mut self,
        cx: &mut Cx3d,
        eye: Vec3f,
        lod_scale: f32,
        instances: &(impl ModelList + ?Sized),
        lane: WorldModelLane,
        fog: (Vec3f, f32),
        sun: &SunLight,
        frustum: Option<&Frustum>,
        stats: &mut RenderStats,
    ) {
        let instances = instances.view();
        if !self.pbr_materials_enabled {
            return;
        }
        // The diffuse lane's order for this list (built this frame) holds
        // every copy's model slot: no hashing of every model name.
        let which = matches!(lane, WorldModelLane::Attachment) as usize;
        let any = {
            let order = &self.model_orders[which];
            if order.key == (instances.key().0, instances.len(), lod_scale.to_bits()) {
                order.slots.iter().any(|slot| slot.is_some_and(|at| self.static_models[at].1.wants_pbr))
            } else {
                self.has_pbr_copy(&instances, |_| true)
            }
        };
        if !any {
            return;
        }
        if !self.pbr_ready {
            // The diffuse pass drew them this frame.
            return;
        }
        let Some(mut draw) = self.pbr_draw.take() else {
            return;
        };
        // Bound by name: a fixed slot index lands on another map when the shader's texture list
        // changes (slot 6 is `ssao_map`: the lookup shaded the PBR lane and its rows moved parts).
        let elem_slot = draw.skinned.draw_vars.texture_slot(cx.cx, id!(elem_map));
        match (&self.element_lookup, elem_slot) {
            (Some((map, ctl)), Some(slot)) => {
                draw.skinned.draw_vars.set_texture(slot, map);
                draw.skinned.draw_vars.set_uniform(cx.cx, id!(elem_ctl), ctl);
            }
            _ => draw.skinned.draw_vars.set_uniform(cx.cx, id!(elem_ctl), &[0.0, 0.0, 0.0, 0.0]),
        }
        self.draw_models_inner(
            cx,
            ModelDraw::Pbr(&mut draw),
            LayerPhase::Opaque,
            eye,
            lod_scale,
            &instances,
            lane,
            fog,
            sun,
            frustum,
            stats,
        );
        self.pbr_draw = Some(draw);
    }

    /// Draw every placed map's sky surfaces.
    ///
    /// One draw item per map: the faces are already one geometry, and the
    /// whole point of the lane is that a sky costs the same whether it is
    /// two brushes or two hundred. Depth is written normally — the faces sit
    /// where the level put them — but nothing else about the world reaches
    /// them: no lightmap window, no cascades, no fog, no sun.
    pub(super) fn draw_sky_faces(
        &mut self,
        cx: &mut Cx3d,
        eye: Vec3f,
        frustum: Option<&Frustum>,
        stats: &mut RenderStats,
    ) {
        // Models first: most worlds load no sky model at all, and asking
        // per placed copy is a search of every model for every copy.
        if !self.static_models.iter().any(|(_, m)| m.sky.is_some())
            || !self
                .placed_models
                .live()
                .any(|(_, inst)| self.model_sky(&inst.model).is_some())
        {
            return;
        }
        if self.sky_draw.is_none() {
            // Held VM (a script-driven draw is mid-apply): try again next
            // frame rather than drawing a sky with no shader.
            self.sky_draw = cx
                .cx
                .try_with_vm(|vm| Box::new(DrawSceneSkyMap::script_new_with_default(vm)));
        }
        let Some(mut draw) = self.sky_draw.take() else {
            if sky_trace_enabled() && !self.sky_draw_wait_logged {
                log!("map sky draw: waiting for DrawSceneSkyMap shader construction");
                self.sky_draw_wait_logged = true;
            }
            return;
        };
        self.sky_draw_wait_logged = false;
        let time = self.sky_time;
        let lin = self.lin_ctl();
        let instances = std::mem::take(&mut self.placed_models);
        for (_, inst) in instances.live() {
            let Some((_, loaded)) = self.static_models.iter_mut().find(|(k, _)| *k == inst.model)
            else {
                continue;
            };
            let Some(sky) = &mut loaded.sky else { continue };
            // A map whose sky is entirely behind the camera pays nothing.
            // Per-FACE culling is deliberately not attempted: the faces are
            // one geometry precisely so a sky costs one draw.
            if let Some(frustum) = frustum {
                if !frustum.intersects_obb(sky.part.min, sky.part.max, &inst.transform) {
                    if sky_trace_enabled() && sky.draw_trace & 1 == 0 {
                        log!(
                            "map sky draw: model='{}' frustum-culled bounds \
                             ({:.2},{:.2},{:.2})..({:.2},{:.2},{:.2})",
                            inst.model,
                            sky.part.min.x,
                            sky.part.min.y,
                            sky.part.min.z,
                            sky.part.max.x,
                            sky.part.max.y,
                            sky.part.max.z,
                        );
                        sky.draw_trace |= 1;
                    }
                    stats.model_culled += 1;
                    continue;
                }
            }
            draw.transform = inst.transform;
            draw.depth_clip = 1.0;
            draw.eye = vec4(eye.x, eye.y, eye.z, 0.0);
            draw.sky_p = vec4(
                sky.part.projection.code(),
                sky.part.repeat,
                sky.part.scroll(0, time),
                sky.part.scroll(1, time),
            );
            draw.sky_q = vec4(sky.part.v_span, 1.0, 0.0, 0.0);
            draw.draw_vars.geometry_id = Some(sky.geometry.geometry_id());
            draw.draw_vars.set_texture(0, &sky.tex0);
            draw.draw_vars.set_texture(1, &sky.tex1);
            draw.draw_vars.set_uniform(cx.cx, id!(lin_ctl), &lin);
            let shader_ready = draw.draw_vars.can_instance();
            if sky_trace_enabled() && sky.draw_trace & 2 == 0 {
                let resident0 = match sky.tex0.get_format(cx.cx) {
                    TextureFormat::VecBGRAu8_32 {
                        width,
                        height,
                        data,
                        updated,
                    } => format!(
                        "VecBGRAu8_32({width}x{height}, texels={}, first={:#010x}, {updated:?})",
                        data.as_ref().map_or(0, Vec::len),
                        data.as_ref().and_then(|pixels| pixels.first()).copied().unwrap_or(0),
                    ),
                    TextureFormat::VecMipBGRAu8_32 {
                        width,
                        height,
                        data,
                        max_level,
                        wrap,
                        updated,
                    } => format!(
                        "VecMipBGRAu8_32({width}x{height}, texels={}, first={:#010x}, \
                         max_level={max_level:?}, wrap={wrap:?}, {updated:?})",
                        data.as_ref().map_or(0, |data| data.len()),
                        data.as_ref()
                            .and_then(|pixels| pixels.first())
                            .copied()
                            .unwrap_or(0),
                    ),
                    other => format!("{other:?}"),
                };
                draw.draw_vars.ensure_compiled(cx.cx);
                let shader_textures = draw
                    .draw_vars
                    .draw_shader_id
                    .map(|shader| {
                        cx.cx.draw_shaders[shader.index]
                            .mapping
                            .textures
                            .iter()
                            .map(|input| format!("{}", input.id))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                log!(
                    "map sky draw: model='{}' texture='{}' shader_ready={} cull={:?} brightness={:.3} \
                     layer0={:?} layer1={:?} bound0={:?} bound1={:?} inputs={:?} \
                     resident0={} tris={}",
                    inst.model,
                    sky.part.texture.as_deref().unwrap_or("<unnamed>"),
                    shader_ready,
                    draw.draw_vars.options.cull_mode,
                    draw.brightness,
                    sky.tex0.texture_id(),
                    sky.tex1.texture_id(),
                    draw.draw_vars.texture_slots[0]
                        .as_ref()
                        .map(Texture::texture_id),
                    draw.draw_vars.texture_slots[1]
                        .as_ref()
                        .map(Texture::texture_id),
                    shader_textures,
                    resident0,
                    sky.part.triangle_count(),
                );
                sky.draw_trace |= 2;
            }
            if shader_ready {
                let new_area = cx.add_instance(&mut draw.draw_vars);
                draw.draw_vars.area = cx.update_area_refs(draw.draw_vars.area, new_area);
            }
            stats.model_draws += 1;
            stats.model_triangles += sky.part.triangle_count();
        }
        self.placed_models = instances;
        self.sky_draw = Some(draw);
    }

    /// One layer's material on the held-model shader: factors, the ORM,
    /// normal and emissive maps (bound by name; a missing map binds the
    /// ORM's white 1x1 and its strength is 0), the mask cutout.
    fn bind_view_model_material(cx: &Cx3d, draw: &mut DrawSceneViewModel, m: &LayerMaterial) {
        draw.metallic = m.metallic;
        draw.roughness = m.roughness;
        draw.orm_on = if m.orm_on { 1.0 } else { 0.0 };
        draw.normal_scale = 0.0;
        draw.alpha_mode = 0.0;
        draw.alpha_cutoff = 0.5;
        draw.emissive = vec3f(0.0, 0.0, 0.0);
        if let Some(surface) = &m.surface {
            let d = &surface.definition;
            draw.normal_scale = d.normal_scale;
            draw.alpha_mode = if d.alpha_mode == 1 { 1.0 } else { 0.0 };
            draw.alpha_cutoff = d.alpha_cutoff;
            draw.emissive = vec3f(d.emissive[0], d.emissive[1], d.emissive[2]);
        }
        let Some(id) = draw.draw_vars.draw_shader_id else { return };
        let maps = [
            (id!(orm_map), Some(&m.orm)),
            (id!(normal_map), m.surface.as_ref().map(|s| &s.normal)),
            (id!(emissive_map), m.surface.as_ref().map(|s| &s.emissive)),
        ];
        for (name, texture) in maps {
            if let Some(slot) = cx.draw_shaders[id.index].mapping.textures.iter().position(|t| t.id == name).filter(|slot| *slot < draw.draw_vars.texture_slots.len()) {
                draw.draw_vars.set_texture(slot, texture.unwrap_or(&m.orm));
            }
        }
    }

    fn draw_view_model_layer(
        cx: &mut Cx3d, draw: &mut DrawSceneViewModel, geometry_id: GeometryId,
        texture: &Texture, material: &LayerMaterial,
    ) {
        if material.traced_required.is_some() { return }
        draw.draw_vars.geometry_id = Some(geometry_id);
        draw.draw_vars.set_texture(0, texture);
        Self::bind_view_model_material(cx, draw, material);
        if draw.draw_vars.can_instance() {
            let new_area = cx.add_instance(&mut draw.draw_vars);
            draw.draw_vars.area = cx.update_area_refs(draw.draw_vars.area, new_area);
        }
    }

    /// Draw the private FPS presentation list. This path deliberately does
    /// not share world-model setup: no AO/lightmap/top-map/CSM bindings, no
    /// dynamic-light selection, no frustum/caster/receiver work. A typical
    /// list is one 70-triangle pistol and therefore one draw item.
    pub(super) fn draw_view_models_inner(
        &mut self,
        cx: &mut Cx3d,
        draw: &mut DrawSceneViewModel,
        sun: &SunLight,
        fog_color: Vec3f,
        stats: &mut RenderStats,
    ) {
        if self.view_models.is_empty() {
            return;
        }
        // SSR reconstructs position from depth. The view model squeezes depth
        // into a near band, so a receiver here would trace from the camera.
        draw.draw_vars.refresh_after_reload(cx.cx);
        let stock = draw.draw_vars.draw_shader_id;
        draw.draw_vars.draw_shader_id = self.no_receiver_shader(cx, stock);
        sun.write_into(
            &mut draw.light_dir,
            &mut draw.sun_color,
            &mut draw.sun_sky,
            &mut draw.sun_ground,
        );
        draw.lin = self.lin_ctl()[0];
        draw.sun_vis = self.held_light.sun;
        draw.fog_color = fog_color;
        let held = &self.view_models[0].transform.v;
        self.bind_held_lights(cx.cx, draw, vec3f(held[12], held[13], held[14]));
        let stage_inv = self.draw_stage_matrix().invert();
        for inst in &self.view_models {
            let Some((_, loaded)) = self.static_models.iter().find(|(id, _)| *id == inst.model)
            else {
                continue;
            };
            let layer_draws = std::iter::once((loaded.geometry.geometry_id(), &loaded.texture, &loaded.material))
                .chain(loaded.extra_draws.iter().map(|(g, t, _, _, m)| (g.geometry_id(), t, m)));
            // The scene draw-list carries Stage for every world draw. Cancel
            // it here: a held model is attached to the physical camera, not
            // scaled into an MR diorama or moved onto its floor anchor.
            draw.transform = Mat4f::mul(&stage_inv, &inst.transform);
            for (geometry_id, texture, material) in layer_draws {
                Self::draw_view_model_layer(cx, draw, geometry_id, texture, material);
            }
            // The view pass has no animation target, so use the authored rest pose.
            for part in &loaded.anim_parts {
                draw.transform = Mat4f::mul(&stage_inv, &Mat4f::mul(&inst.transform, &part.def.rest_transform()));
                for (geometry, texture, _, _, material) in &part.draws {
                    let id = geometry.geometry_id();
                    Self::draw_view_model_layer(cx, draw, id, texture, material);
                    stats.view_model_triangles += cx.cx.geometries[id].index_count / 3;
                }
            }
            // Driven geometry lives outside the body layers, even at rest.
            for part in &loaded.driven_parts {
                let pose = inst.part_poses.iter().find(|pose| pose.connection == part.def.connection)
                    .map(|pose| pose.transform).unwrap_or_else(|| part.def.rest_transform());
                draw.transform = Mat4f::mul(&stage_inv, &Mat4f::mul(&inst.transform, &pose));
                for (geometry, texture, _, _, material) in &part.draws {
                    let id = geometry.geometry_id();
                    Self::draw_view_model_layer(cx, draw, id, texture, material);
                    stats.view_model_triangles += cx.cx.geometries[id].index_count / 3;
                }
            }
            stats.view_model_instances += 1;
            stats.view_model_triangles += loaded.triangles;
        }
        draw.draw_vars.draw_shader_id = stock;
    }
}

#[cfg(test)]
mod chain_fade_tests {
    use super::*;

    #[test]
    fn near_plane_aabb_test_single_and_xr_stereo() {
        let (near, far) = (0.1, 100.0);
        let projection = Mat4f::perspective(90.0, 1.0, near, far);
        let z = -2.0 * near * far / (far + near);
        let margin = 0.01;
        let flat = near_plane_aabb(&[projection], margin).unwrap();
        assert!((flat.0.z - (z - margin)).abs() < 1e-6 && (flat.1.z - (z + margin)).abs() < 1e-6);
        let box_at = |x, z, half| {
            let center = vec3f(x, 0.0, z);
            (center - Vec3f::all(half), center + Vec3f::all(half))
        };
        assert!(!aabbs_overlap(flat, box_at(0.0, -2.0, 0.5)), "room wholly ahead");
        assert!(aabbs_overlap(flat, box_at(0.0, 0.0, 0.5)), "eye inside room");
        assert!(aabbs_overlap(flat, (vec3f(-z, -z, z), vec3f(0.5, 0.5, 0.0))), "near plane slices a corner");
        assert!(!aabbs_overlap(flat, box_at(0.0, -0.1, 0.03)), "between eye and hardware near");
        assert!(!aabbs_overlap(flat, box_at(0.0, 0.2, 0.05)), "behind eye");

        let right = Mat4f::mul(&projection, &Mat4f::translation(vec3f(-0.065, 0.0, 0.0)));
        let at_left_edge = box_at(z, z, 0.01);
        assert!(aabbs_overlap(flat, at_left_edge));
        assert!(!aabbs_overlap(near_plane_aabb(&[right], margin).unwrap(), at_left_edge));
        assert!(aabbs_overlap(near_plane_aabb(&[projection, right], margin).unwrap(), at_left_edge), "XR retains either eye");
        assert!(near_plane_aabb(&[], margin).is_none());
        // This invertible clip matrix exchanges z and w. All near corners unproject to w=0.
        let mut infinite = Mat4f::identity();
        infinite.v.swap(10, 11);
        infinite.v.swap(14, 15);
        assert!(near_plane_aabb(&[projection, infinite], margin).is_none(), "invalid second eye");
    }

    #[test]
    fn terrain_lod_uses_the_world_box_and_preserves_static_shadow_policy() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut renderer = Renderer::default();
        let prepared = PreparedStaticPreview::prepare(super::super::prepared::terrain_fixture()).unwrap();
        let uploaded = renderer.upload_static_preview(&mut cx, prepared);
        renderer.install_uploaded_static("ground", uploaded);
        renderer.set_models(vec![ModelInstance {
            model: "ground".into(), transform: Mat4f::translation(vec3f(100.0, 0.0, 0.0)),
            tint: vec4(1.0, 1.0, 1.0, 1.0), color_adjust: vec4(0.0, 1.0, 1.0, 0.0),
            dynamic: false, depth_order: 0.0, part_poses: Vec::new(), custom_material: None,
            layer_materials: Vec::new(), lamps: Default::default(),
        }]);
        let key = renderer.placed_models.view().key();
        let mut order = ModelOrder::default();
        for (x, scale, expected) in [(620.0, 1.0, 0), (587.0, 1.0, 1), (587.0, 2.0, 2), (512.0, 1.0, 3)] {
            order.build(&renderer.static_models, &renderer.placed_models, vec3f(x, 2.0, -900.0), scale,
                key, &|_| false, None, None, None);
            assert_eq!(order.order, [(0, expected, 0.0)]);
        }
        assert!(renderer.csm_static_casters.is_empty(), "large ground is opt-in");
        renderer.set_model_casts_shadow("ground", true);
        let root = &renderer.static_models[0].1;
        assert_eq!(renderer.csm_static_casters.len(), 4);
        for (i, model) in std::iter::once(root).chain(root.lods.iter().map(|(_, m)| m)).enumerate() {
            let caster = renderer.csm_static_casters.iter().find(|c| c.geometry == model.geometry.geometry_id()).unwrap();
            let thresholds = [0.0, 25.0, 50.0, 100.0, f32::INFINITY];
            assert_eq!(caster.band, crate::gpu_lightmap::CasterBand::Grid { near: thresholds[i], far: thresholds[i + 1] });
        }
        renderer.set_model_casts_shadow("ground", false);
        assert!(renderer.csm_static_casters.is_empty());
    }

    #[test]
    fn lod_bias_switches_model_and_caster_at_the_same_camera() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let model = StaticModel::parse_glb(&crate::asset_morph::tests::fixture(false, false)).unwrap();
        let base = PreparedStaticPreview::prepare(model).unwrap();
        let prepared = base.clone().with_lods(vec![(30.0, base)]).unwrap();
        let mut renderer = Renderer::default();
        assert_eq!(renderer.lod_bias(), 1.0);
        let uploaded = renderer.upload_static_preview(&mut cx, prepared);
        renderer.install_uploaded_static("lod", uploaded);
        let mut transform = Mat4f::identity();
        transform.v[14] = 30.0;
        renderer.set_models(vec![ModelInstance {
            model: "lod".into(), transform, tint: vec4(1.0, 1.0, 1.0, 1.0),
            color_adjust: vec4(0.0, 1.0, 1.0, 0.0), dynamic: true, depth_order: 0.0,
            part_poses: Vec::new(), custom_material: None, layer_materials: Vec::new(), lamps: Default::default(),
        }]);
        let eye = vec3f(0.0, 0.0, 0.0);
        let view_scale = crate::lod_view::lod_projection_scale(
            &Mat4f::perspective(62.0, 1.5, 0.1, 500.0), crate::lod_view::LOD_REFERENCE_HEIGHT_PX);
        let key = renderer.placed_models.view().key();
        let mut order = ModelOrder::default();
        for (bias, expected) in [(0.995, 0), (1.005, 1), (0.995, 0)] {
            renderer.set_lod_bias(bias);
            let lod_scale = view_scale * renderer.lod_bias();
            assert_ne!(order.key, (key.0, key.1, lod_scale.to_bits()), "bias invalidates the cached selection");
            order.build(&renderer.static_models, &renderer.placed_models, eye, lod_scale,
                key, &|_| false, None, None, None);
            assert_eq!(order.lods, [expected], "LOD at bias {bias}");
            assert_eq!(order.order, [(0, expected, 0.0)], "automatic LOD switches without a fade");
            assert_eq!(order.distances, [30.0], "the camera and world distance stay fixed");
            let root = &renderer.static_models[0].1;
            let selected = if expected == 0 { root } else { &root.lods[expected - 1].1 };
            let mut casters = Vec::new();
            renderer.collect_lm_movers(&World::default(), eye, lod_scale, None, &mut Default::default(), &mut casters);
            assert_eq!(casters.len(), 1);
            assert_eq!(casters[0].geometry, selected.geometry.geometry_id(), "caster follows bias {bias}");
        }
        for bias in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            renderer.set_lod_bias(bias);
            assert_eq!(renderer.lod_bias(), 1.0, "invalid bias {bias} resets to the screen-error rule");
        }
    }

    #[test]
    fn a_narrower_view_keeps_the_model_and_caster_at_the_higher_lod() {
        use crate::lod_view::{lod_projection_scale, LOD_REFERENCE_HEIGHT_PX};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let model = StaticModel::parse_glb(&crate::asset_morph::tests::fixture(false, false)).unwrap();
        let base = PreparedStaticPreview::prepare(model).unwrap();
        let prepared = base.clone().with_lods(vec![(30.0, base)]).unwrap();
        let mut renderer = Renderer::default();
        let uploaded = renderer.upload_static_preview(&mut cx, prepared);
        renderer.install_uploaded_static("lod", uploaded);
        let mut transform = Mat4f::identity();
        transform.v[14] = 31.0;
        renderer.set_models(vec![ModelInstance {
            model: "lod".into(), transform, tint: vec4(1.0, 1.0, 1.0, 1.0),
            color_adjust: vec4(0.0, 1.0, 1.0, 0.0), dynamic: true, depth_order: 0.0,
            part_poses: Vec::new(), custom_material: None, layer_materials: Vec::new(), lamps: Default::default(),
        }]);
        let scale = |fov| lod_projection_scale(&Mat4f::perspective(fov, 1.5, 0.1, 500.0), LOD_REFERENCE_HEIGHT_PX);
        let eye = vec3f(0.0, 0.0, 0.0);
        let mut order = ModelOrder::default();
        // Reuse the same list and cache key across views, as split panes do.
        for (fov, expected) in [(62.0, 1), (55.0, 0), (20.0, 0), (62.0, 1)] {
            let lod_scale = scale(fov);
            order.build(&renderer.static_models, &renderer.placed_models, eye, lod_scale,
                (0, 1), &|_| true, None, None, None);
            assert_eq!(order.lods, [expected], "LOD at FOV {fov}");
            assert_eq!(order.order, [(0, expected, 0.0)], "no premature crossfade at FOV {fov}");
            assert_eq!(order.distances, [31.0], "sorting and other distance consumers keep world units");
            let root = &renderer.static_models[0].1;
            let selected = if expected == 0 { root } else { &root.lods[expected - 1].1 };
            let mut casters = Vec::new();
            renderer.collect_lm_movers(&World::default(), eye, lod_scale, None, &mut Default::default(), &mut casters);
            assert_eq!(casters.len(), 1);
            assert_eq!(casters[0].geometry, selected.geometry.geometry_id(), "caster follows view at FOV {fov}");
        }
        // The dissolve band moves with the threshold, too.
        renderer.rebuild_models(|copies| copies[0].transform.v[14] = 28.5 / scale(55.0));
        order.build(&renderer.static_models, &renderer.placed_models, eye, scale(55.0),
            (0, 1), &|_| true, None, None, None);
        assert_eq!(order.order.len(), 2, "both levels draw in the scaled crossfade band");
        assert_eq!(order.order.iter().map(|entry| entry.1).collect::<Vec<_>>(), [0, 1]);
    }

    /// The shader's test (skinned.rs / pbr.rs): shown while lo <= n*255 < hi.
    fn shows(window: f32, n: f32) -> bool {
        let dv = window - 1.0;
        let lo = (dv / 256.0).floor();
        let hi = dv - lo * 256.0;
        !(n < lo / 255.0 || n >= hi / 255.0)
    }

    #[test]
    fn a_copy_in_the_band_shows_each_pixel_in_exactly_one_level() {
        for d in [27.1f32, 28.0, 28.5, 29.2, 29.9] {
            let (near, next) = chain_fade_windows(30.0, d).expect("inside the band");
            for k in 0..1000 {
                let n = k as f32 / 1000.0;
                assert!(shows(near, n) != shows(next, n), "d {d} n {n}");
            }
        }
    }

    #[test]
    fn the_next_level_takes_over_across_the_band() {
        let cover = |d: f32| { let (_, next) = chain_fade_windows(90.0, d).unwrap(); (0..1000).filter(|k| shows(next, *k as f32 / 1000.0)).count() };
        assert!(cover(81.5) < 100 && cover(85.5) > 400 && cover(85.5) < 600 && cover(89.5) > 900);
        assert!(chain_fade_windows(90.0, 80.0).is_none() && chain_fade_windows(90.0, 90.0).is_none() && chain_fade_windows(90.0, 120.0).is_none());
    }

    /// A stand-in never shadows itself, so wherever the screen shows any of
    /// a copy's stand-in, the cascades already cast that copy through its
    /// stand-in alone: its mesh has no self-shadow left to lose at the swap.
    /// The handover ends a crossfade's width early, so a caster eye that
    /// trails the camera by that much still finishes first.
    #[test]
    fn the_cascades_hand_a_copy_to_its_stand_in_before_the_screen_does() {
        use crate::gpu_lightmap::stand_in_weight;
        for switch in [16.0f32, 36.8, 96.0] {
            let weight = |d: f32| stand_in_weight(&Mat4f::translation(vec3f(d, 0.0, 0.0)), Vec3f::default(), switch);
            assert!(weight(0.45 * switch) == 0.0, "{switch}: the mesh still casts alone well before the switch");
            assert!(weight((1.0 - 2.0 * CHAIN_FADE) * switch) == 1.0, "{switch}: done a crossfade's width before the screen's");
            for k in 0..=1500 {
                let d = switch * k as f32 / 1000.0;
                if chain_fade_windows(switch, d).is_some() || d >= switch {
                    assert!(weight(d) == 1.0, "{switch}: the screen shows the stand-in at {d} m, the cascades cast {} of it", weight(d));
                }
            }
        }
    }
}

#[cfg(test)]
mod batch_order_tests {
    use super::*;

    #[test]
    fn batches_run_nearest_first_and_stay_contiguous() {
        // Copies of models 0, 1 and 2; copy 4 crossfades into LOD 1.
        let slots = [Some(0), Some(1), Some(0), Some(1), Some(0), Some(2)];
        let distances = [30.0, 5.0, 10.0, 50.0, 20.0, 5.0];
        let mut order: Vec<_> = [(0, 0), (1, 0), (2, 0), (3, 0), (4, 0), (4, 1), (5, 0)].into_iter().map(|(i, lod)| (i, lod, 0.0)).collect();
        let (mut scratch, mut ranges) = (Vec::new(), Vec::new());
        order_batches_front_to_back(&mut order, &mut scratch, &mut ranges, &slots, &distances);
        let drawn: Vec<_> = order.iter().map(|&(i, lod, _)| (i, lod)).collect();
        // Model 1 and model 2 (nearest copies 5 m, the tie broken by slot), then model 0 (10 m),
        // then model 0's LOD 1 batch (20 m); each batch's copies nearest first.
        assert_eq!(drawn, [(1, 0), (3, 0), (5, 0), (2, 0), (4, 0), (0, 0), (4, 1)]);
        let batches = drawn.windows(2).filter(|w| (slots[w[0].0], w[0].1) != (slots[w[1].0], w[1].1)).count() + 1;
        assert_eq!(batches, 4, "no batch is split, so no draw call is added");
    }
}

#[cfg(test)]
mod moving_layer_tests {
    use super::*;
    use crate::model::tests::{rooms_and_door_glb, Door};
    use makepad_draw::makepad_platform::makepad_script::script_eval;

    /// Runs of one (model, LOD, layer): the draw items the batcher opens.
    fn runs(moving: &[((usize, usize, f32), ModelLayer)], slots: &[Option<usize>]) -> usize {
        let key = |&((i, lod, _), layer): &((usize, usize, f32), ModelLayer)| (slots[i], lod, layer.order_key());
        moving.windows(2).filter(|w| key(&w[0]) != key(&w[1])).count() + usize::from(!moving.is_empty())
    }

    #[test]
    fn moving_layers_follow_their_group_layer_by_layer() {
        // Three copies of model 0 (two animated layers each), then two of
        // model 1 (one driven layer), gathered copy by copy.
        let slots = [Some(0), Some(0), Some(0), Some(1), Some(1)];
        let distances = [3.0, 1.0, 2.0, 5.0, 4.0];
        let mut moving: Vec<_> = [1, 2, 0].into_iter().flat_map(|i| {
            [ModelLayer::Animated(0, 0), ModelLayer::Animated(0, 1)].map(|layer| ((i, 0, 0.0), layer))
        }).chain([4, 3].map(|i| ((i, 0, 0.0), ModelLayer::Driven(0, 0)))).collect();
        assert_eq!(runs(&moving, &slots), 7, "copy by copy: an item per copy and layer");
        order_moving_layers(&mut moving, &slots, &distances);
        let drawn: Vec<_> = moving.iter().map(|&((i, _, _), layer)| (i, layer.order_key())).collect();
        assert_eq!(drawn, [
            (1, (1, 0, 0)), (2, (1, 0, 0)), (0, (1, 0, 0)),
            (1, (1, 0, 1)), (2, (1, 0, 1)), (0, (1, 0, 1)),
            (4, (2, 0, 0)), (3, (2, 0, 0)),
        ], "the groups keep their order; within one, layer by layer, nearest first");
        assert_eq!(runs(&moving, &slots), 3, "an item per layer");
    }

    #[test]
    fn a_name_resolves_to_the_slot_a_map_in_slot_order_would_hold() {
        let models = ["b", "a", "c", "a"].map(|name| (name.to_string(), ()));
        let mut by_name = vec![7, 7];
        index_by_name(&mut by_name, &models);
        assert_eq!(by_name, [3, 1, 0, 2], "rebuilt in place, the later duplicate first");
        assert_eq!(model_slot(&models, &by_name, "a"), Some(3), "a later duplicate wins, as in a map built in order");
        assert_eq!(model_slot(&models, &by_name, "b"), Some(0));
        assert_eq!(model_slot(&models, &by_name, "c"), Some(2));
        assert_eq!(model_slot(&models, &by_name, "d"), None);
    }

    fn diffuse_draw(cx: &mut Cx) -> DrawSceneSkinned {
        cx.with_vm(|vm| {
            vm.capture_errors();
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, { mod.prelude.widgets_internal = {
                ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw: mod.draw
            } });
            vm.heap_mut().new_module(id!(widgets));
            crate::custom_material::register(vm);
            DrawSceneSkinned::script_new_with_default(vm)
        })
    }

    #[test]
    fn reused_geometry_under_a_different_name_does_not_restore_missing_models() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut r = Renderer::default();
        let model = StaticModel::parse_glb(&rooms_and_door_glb(Door::Plain)).unwrap();
        let uploaded = r.upload_static_preview(&mut cx, PreparedStaticPreview::prepare(model).unwrap());
        r.install_uploaded_static("a", uploaded.clone());
        r.set_models(vec![ModelInstance::on_body_authored("a".into(), 1.0, Vec3f::default(), &Mat4f::identity())]);
        let visible = |r: &mut Renderer| {
            r.placed_blocks.refresh(&r.static_models, &r.placed_models, r.placed_scene_signature);
            r.placed_blocks.snapshot(r).2
        };
        assert_eq!(visible(&mut r), [0]);
        let mut review = r.fork_scene_for_review();
        assert_eq!(visible(&mut review), [0]);
        assert!(r.unload_model("a"));
        r.install_uploaded_static("b", uploaded);
        assert!(visible(&mut r).is_empty());
        review.mirror_review_assets_from(&r, false);
        assert!(visible(&mut review).is_empty());
    }

    #[test]
    fn tracing_an_existing_layer_restores_individual_submissions() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut r = Renderer::default();
        let model = StaticModel::parse_glb(&rooms_and_door_glb(Door::Plain)).unwrap();
        let mut uploaded = r.upload_static_preview(&mut cx, PreparedStaticPreview::prepare(model).unwrap());
        r.install_uploaded_static("map", uploaded.clone());
        let mut copy = ModelInstance::on_body_authored("map".into(), 1.0, Vec3f::default(), &Mat4f::identity());
        copy.dynamic = false;
        r.set_models(vec![copy.clone(), copy]);
        let groups = |r: &mut Renderer| {
            r.placed_blocks.refresh(&r.static_models, &r.placed_models, r.placed_scene_signature);
            let rows = std::mem::take(&mut r.placed_models);
            r.ensure_model_order(&rows, WorldModelLane::Placed, Vec3f::default(), 1.0, None, &mut RenderStats::default(), true);
            r.placed_models = rows;
            r.model_orders[0].order.len()
        };
        assert_eq!(groups(&mut r), 1);
        let name = uploaded.material.name.clone();
        assert!(uploaded.require_traced_layer(&mut cx, &name, "volume", TracedLayerRole::Outside) > 0);
        r.install_uploaded_static("map", uploaded);
        assert_eq!(groups(&mut r), 2);
    }

    #[test]
    fn static_rows_survive_view_changes_retirement_and_dynamic_motion() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut diffuse = diffuse_draw(&mut cx);
        let mut renderer = Renderer::default();
        renderer.pbr_materials_enabled = false;
        let model = StaticModel::parse_glb(&rooms_and_door_glb(Door::Plain)).unwrap();
        let uploaded = renderer.upload_static_preview(&mut cx, PreparedStaticPreview::prepare(model).unwrap());
        renderer.install_uploaded_static("map", uploaded);
        let copies: Vec<_> = (0..5).map(|i| {
            let mut item = ModelInstance::on_body_authored("map".into(), 1.0, Vec3f::default(), &Mat4f::identity());
            item.dynamic = i == 4;
            item.transform.v[12] = (i as f32 - 1.0) * 24.0;
            item.tint.x = 0.1 * i as f32;
            item.depth_order = i as f32;
            item
        }).collect();
        renderer.set_models(copies);
        let pass = DrawPass::new(&mut cx);
        let mut list = DrawList::new(&mut cx);
        let mut before_list = DrawList::new(&mut cx);
        let mut record = |r: &mut Renderer, view: Option<&Frustum>, expected: u64| {
            r.placed_blocks.refresh(&r.static_models, &r.placed_models, r.placed_scene_signature);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            draw.begin_pass(&pass, Some(1.0));
            list.begin_always(&mut draw);
            if view.is_some() {
                before_list.begin_always(&mut draw);
                before_list.end(&mut draw);
            }
            let mut transform = Mat4f::identity();
            transform.v[13] = expected as f32;
            draw.draw_lists[list.id()].draw_list_uniforms.view_transform = transform;
            let mut cx3d = Cx3d::new(&mut draw);
            let rows = std::mem::take(&mut r.placed_models);
            let mut stats = RenderStats::default();
            r.draw_models_inner(
                &mut cx3d, ModelDraw::Diffuse(&mut diffuse), LayerPhase::Opaque, Vec3f::default(), 1.0,
                &rows, WorldModelLane::Placed, (Vec3f::default(), 0.0), &SunLight::default(), view, &mut stats,
            );
            r.placed_models = rows;
            assert_eq!(stats.model_instances, expected);
            let items = &cx3d.draw_lists[list.id()].draw_items;
            let child = (0..items.len()).filter_map(|i| items[i].sub_list())
                .find(|id| *id != before_list.id()).unwrap();
            let child_list = &cx3d.draw_lists[child];
            assert_eq!(child_list.draw_list_uniforms.view_transform, transform);
            assert_eq!(child_list.draw_items.len(), 1);
            let item = &child_list.draw_items[0];
            let stream = item.retained_instances.as_ref().unwrap();
            assert_eq!(stream.count(), 4);
            if view.is_none() {
                let geometry = item.draw_call().unwrap().geometry_id;
                let moving: usize = (0..items.len()).filter_map(|i| {
                    if items[i].retained_instances.is_some() { return None; }
                    let call = items[i].draw_call().filter(|c| c.geometry_id == geometry)?;
                    Some(items[i].instances.as_ref()?.len() / call.total_instance_slots)
                }).sum();
                assert_eq!(moving, 1, "the dynamic copy owns its instance");
            }
            let result = ((stream.id(), child), item.instance_ranges.clone(), stream.data().to_vec());
            list.end(&mut draw);
            draw.end_pass(&pass);
            result
        };
        let (original, whole, before) = record(&mut renderer, None, 5);
        assert!(whole.is_empty());
        renderer.rebuild_models(|copies| copies[4].transform.v[14] = 45.0);
        let view = Frustum::from_clip_matrix(&Mat4f::identity());
        let (next, ranges, _) = record(&mut renderer, Some(&view), 1);
        assert_eq!(next, original);
        assert_eq!(ranges, [1..2]);
        renderer.retire_placed_copy(1);
        let (retired, ranges, _) = record(&mut renderer, None, 4);
        assert_eq!(retired, original);
        assert_eq!(ranges, [0..1, 2..4]);
        renderer.rebuild_models(|copies| copies[2].color_adjust.x = 57.0);
        let (repainted, ranges, after) = record(&mut renderer, None, 4);
        assert_ne!(repainted.0, original.0);
        assert_eq!(ranges, [0..1, 2..4]);
        assert_eq!(before.iter().zip(&after).filter(|(a, b)| a.to_bits() != b.to_bits()).count(), 1);
    }

    /// Copies of a model split into clusters share a draw per cluster, which
    /// takes of each copy the clusters a test of that copy alone would draw.
    #[test]
    fn clustered_copies_share_draws_and_submit_no_other_cluster() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut diffuse = diffuse_draw(&mut cx);
        let mut r = Renderer::default();
        r.pbr_materials_enabled = false;
        let mut source = super::super::prepared::terrain_fixture();
        source.pbr.surface = None;
        let uploaded = r.upload_static_preview(&mut cx, PreparedStaticPreview::prepare(source).unwrap());
        r.install_uploaded_static("map", uploaded);
        r.set_models((0..4).map(|i| {
            let mut copy = ModelInstance::on_body_authored("map".into(), 1.0, Vec3f::default(), &Mat4f::identity());
            copy.dynamic = false;
            copy.transform = Mat4f::translation(vec3f(-512.0 + 150.0 * i as f32, 0.0, 1024.0 + 90.0 * i as f32));
            copy
        }).collect());
        let pass = DrawPass::new(&mut cx);
        let mut list = DrawList::new(&mut cx);
        let mut shared = 0;
        for (x, z) in [(0.0, 0.0), (300.0, 200.0), (500.0, 380.0), (700.0, 600.0)] {
            // A 300 m square seen from above.
            let mut clip = Mat4f::identity();
            clip.v[0] = 1.0 / 150.0; clip.v[12] = -x / 150.0;
            clip.v[5] = 0.0; clip.v[9] = 1.0 / 150.0; clip.v[13] = -z / 150.0;
            clip.v[10] = 0.0; clip.v[6] = 0.01; clip.v[14] = 0.5;
            let view = Frustum::from_clip_matrix(&clip);
            r.placed_blocks.refresh(&r.static_models, &r.placed_models, r.placed_scene_signature);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            draw.begin_pass(&pass, Some(1.0));
            list.begin_always(&mut draw);
            let mut cx3d = Cx3d::new(&mut draw);
            let rows = std::mem::take(&mut r.placed_models);
            let mut stats = RenderStats::default();
            r.draw_models_inner(
                &mut cx3d, ModelDraw::Diffuse(&mut diffuse), LayerPhase::Opaque, Vec3f::default(), 1.0,
                &rows, WorldModelLane::Placed, (Vec3f::default(), 0.0), &SunLight::default(), Some(&view), &mut stats,
            );
            let mut drawn = Vec::new();
            let items = &cx3d.draw_lists[list.id()].draw_items;
            // The first use of a publication has a list of its own.
            let children = (0..items.len()).filter_map(|i| items[i].sub_list()).map(|child| &cx3d.draw_lists[child].draw_items);
            for items in std::iter::once(items).chain(children) {
                for item in (0..items.len()).map(|i| &items[i]) {
                    let Some(stream) = item.retained_instances.as_ref() else { continue };
                    let geometry = item.draw_call().unwrap().geometry_id.unwrap();
                    let slots = stream.data().len() / stream.count();
                    let whole = [0..stream.count() as u32];
                    let ranges = if item.instance_ranges.is_empty() { &whole[..] } else { &item.instance_ranges[..] };
                    let before = drawn.len();
                    drawn.extend(ranges.iter().cloned().flatten().map(|row| (geometry, stream.data()[row as usize * slots + 14] as i32)));
                    shared += (drawn.len() - before > 1) as usize;
                }
            }
            let model = &r.static_models[0].1;
            let layers = 1 + model.extra_draws.len();
            assert!(layers > 1);
            let m = Vec3f::all(0.05);
            let mut wanted = Vec::new();
            let mut triangles = 0;
            for (_, copy) in rows.view().live().filter(|(_, c)| view.intersects_obb(model.min - m, model.max + m, &c.transform)) {
                for layer in 0..layers {
                    let (geometry, .., material) = model.layer_draw(ModelLayer::Body(layer)).unwrap();
                    let (lo, hi) = material.cluster_bounds.unwrap();
                    if !view.intersects_obb(lo - m, hi + m, &copy.transform) { continue; }
                    wanted.push((geometry, copy.transform.v[12] as i32));
                    triangles += cx3d.cx.geometries[geometry].index_count / 3;
                }
            }
            r.placed_models = rows;
            let key = |v: &(GeometryId, i32)| (format!("{:?}", v.0), v.1);
            drawn.sort_by_key(key);
            wanted.sort_by_key(key);
            assert!(!wanted.is_empty());
            assert_eq!(drawn, wanted, "from {x} {z}");
            assert_eq!(stats.submitted_triangles, triangles);
            list.end(&mut draw);
            draw.end_pass(&pass);
        }
        assert!(shared > 0, "neighbours went out in one draw");
    }

    /// Copies at one level share a draw; a copy in a level's crossfade, in the
    /// stand-in's, or whose sun shadow is changing hands draws on its own.
    #[test]
    fn copies_of_a_model_with_levels_batch_per_level() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut r = Renderer::default();
        let base = PreparedStaticPreview::prepare(StaticModel::parse_glb(&rooms_and_door_glb(Door::Plain)).unwrap()).unwrap();
        let uploaded = r.upload_static_preview(&mut cx, base.clone().with_lods(vec![(30.0, base)]).unwrap());
        r.install_uploaded_static("tree", uploaded);
        let root = &mut r.static_models[0].1;
        let stand_in = Some(super::super::prepared::StandIn { centre: Vec3f::default(), distance: 100.0 });
        root.stand_in = stand_in;
        root.lods[0].1.stand_in = stand_in;
        let at = [10.0, 20.0, 28.5, 35.0, 45.0, 60.0, 85.0, 87.0, 95.0, 120.0, 150.0];
        r.set_models(at.iter().map(|&x| {
            let mut copy = ModelInstance::on_body_authored("tree".into(), 1.0, Vec3f::default(), &Mat4f::identity());
            copy.dynamic = false;
            copy.transform = Mat4f::translation(vec3f(x, 0.0, 0.0));
            copy
        }).collect());
        r.placed_blocks.refresh(&r.static_models, &r.placed_models, r.placed_scene_signature);
        let eye = Vec3f::default();
        // (distance of the nearest copy, level, copies in the draw).
        let mut draws = |chained: bool, caster_eye: Option<Vec3f>| {
            let mut order = ModelOrder::default();
            order.build(&r.static_models, &r.placed_models, eye, 1.0, r.placed_models.view().key(), &|_| chained, None, None, Some(&r.placed_blocks));
            let resident = &mut r.placed_blocks.resident;
            resident.collect(&mut order, &r.static_models, r.placed_models.view(), 1.0, caster_eye, None);
            let mut draws: Vec<_> = order.order.iter()
                .map(|&(i, lod, _)| (at[i], lod, resident.batch(0, i).map_or(1, |b| b.count()))).collect();
            draws.sort_by(|a, b| a.partial_cmp(b).unwrap());
            draws
        };
        assert_eq!(draws(false, None), [(10.0, 0, 3), (35.0, 1, 5), (95.0, 1, 1), (120.0, 1, 2)]);
        assert_eq!(draws(true, None), draws(false, None), "still scenery changes level without a dissolve");
        assert_eq!(draws(false, Some(eye)), [(10.0, 0, 3), (35.0, 1, 2), (60.0, 1, 1), (85.0, 1, 2), (95.0, 1, 1), (120.0, 1, 2)]);
    }

    /// Parked cars: the near level's moving parts keep it per copy, the far
    /// level without them is one draw.
    #[test]
    fn far_levels_batch_when_only_the_near_one_has_moving_parts() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut r = Renderer::default();
        let prepare = |door| PreparedStaticPreview::prepare(StaticModel::parse_glb(&rooms_and_door_glb(door)).unwrap()).unwrap();
        let uploaded = r.upload_static_preview(&mut cx, prepare(Door::Animated).with_lods(vec![(30.0, prepare(Door::Plain))]).unwrap());
        r.install_uploaded_static("car", uploaded);
        assert!(r.static_models[0].1.has_moving_parts() && !r.static_models[0].1.lods[0].1.has_moving_parts());
        r.set_models([10.0, 28.5, 40.0, 50.0, 60.0].iter().map(|&x| {
            let mut copy = ModelInstance::on_body_authored("car".into(), 1.0, Vec3f::default(), &Mat4f::identity());
            copy.dynamic = false;
            copy.transform = Mat4f::translation(vec3f(x, 0.0, 0.0));
            copy
        }).collect());
        r.placed_blocks.refresh(&r.static_models, &r.placed_models, r.placed_scene_signature);
        assert_eq!(r.placed_blocks.loose.iter().count(), 5, "parts leave the rest bounds: each copy is tested");
        let mut order = ModelOrder::default();
        order.build(&r.static_models, &r.placed_models, Vec3f::default(), 1.0, r.placed_models.view().key(), &|_| true, None, None, Some(&r.placed_blocks));
        let resident = &mut r.placed_blocks.resident;
        resident.collect(&mut order, &r.static_models, r.placed_models.view(), 1.0, None, None);
        let mut draws: Vec<_> = order.order.iter().map(|&(i, lod, _)| (i, lod, resident.batch(0, i).map_or(1, |b| b.count()))).collect();
        draws.sort_unstable();
        assert_eq!(draws, [(0, 0, 1), (1, 0, 1), (1, 1, 1), (2, 1, 3)], "a car in the band dissolves on its own");
    }

    /// Each cascade draws a still copy's chain at the level of its distance.
    #[test]
    fn a_chained_copy_casts_from_every_level_once_resident() {
        use crate::gpu_lightmap::CasterBand;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut r = Renderer::default();
        for id in ["car", "car_far"] {
            let model = PreparedStaticPreview::prepare(StaticModel::parse_glb(&rooms_and_door_glb(Door::Plain)).unwrap()).unwrap();
            let uploaded = r.upload_static_preview(&mut cx, model);
            r.install_uploaded_static(id, uploaded);
        }
        let mut copy = ModelInstance::on_body_authored("car".into(), 1.0, Vec3f::default(), &Mat4f::identity());
        copy.dynamic = false;
        r.set_models(vec![copy]);
        r.apply_model_lod_chains();
        let layers = r.csm_static_casters.len();
        assert!(layers > 0 && r.csm_static_casters.iter().all(|c| c.band == CasterBand::All));
        r.set_model_lod_chain("car", vec![(30.0, "car_far".into())]);
        r.apply_model_lod_chains();
        for band in [CasterBand::Grid { near: 0.0, far: 30.0 }, CasterBand::Grid { near: 30.0, far: f32::INFINITY }] {
            assert_eq!(r.csm_static_casters.iter().filter(|c| c.band == band).count(), layers, "{band:?}");
        }
        r.set_model_lod_chain("car", Vec::new());
        r.apply_model_lod_chains();
        assert!(r.csm_static_casters.len() == layers && r.csm_static_casters.iter().all(|c| c.band == CasterBand::All));
    }

    /// Copies under one Splash material share a draw; other params do not.
    #[test]
    fn copies_with_one_splash_material_batch_and_other_params_do_not() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut r = Renderer::default();
        let base = PreparedStaticPreview::prepare(StaticModel::parse_glb(&rooms_and_door_glb(Door::Plain)).unwrap()).unwrap();
        let uploaded = r.upload_static_preview(&mut cx, base);
        r.install_uploaded_static("fin", uploaded);
        r.set_models((0..5).map(|i| {
            let mut copy = ModelInstance::on_body_authored("fin".into(), 1.0, Vec3f::default(), &Mat4f::identity());
            copy.dynamic = false;
            copy.transform = Mat4f::translation(vec3f(10.0 * (i + 1) as f32, 0.0, 0.0));
            copy.custom_material = Some(CustomMaterialInstance { name: "weather".into(), params: vec4(if i == 4 { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0) });
            copy
        }).collect());
        r.placed_blocks.refresh(&r.static_models, &r.placed_models, r.placed_scene_signature);
        let mut draws = |padded: &[&str]| {
            let mut order = ModelOrder { padded: padded.iter().map(|p| p.to_string()).collect(), ..Default::default() };
            order.build(&r.static_models, &r.placed_models, Vec3f::default(), 1.0, r.placed_models.view().key(), &|_| false, None, None, Some(&r.placed_blocks));
            let resident = &mut r.placed_blocks.resident;
            resident.collect(&mut order, &r.static_models, r.placed_models.view(), 1.0, None, None);
            let mut draws: Vec<_> = order.order.iter().map(|&(i, ..)| (i, resident.batch(0, i).map_or(1, |b| b.count()))).collect();
            draws.sort_unstable();
            draws
        };
        assert_eq!(draws(&[]), [(0, 4), (4, 1)]);
        assert_eq!(draws(&["weather"]).len(), 5, "a material that moves points keeps its own padded test");

        let loose = |r: &mut Renderer, padded: &[&str]| {
            r.placed_blocks.set_padded(padded.iter().copied());
            r.placed_blocks.refresh(&r.static_models, &r.placed_models, r.placed_scene_signature);
            r.placed_blocks.loose.iter().count()
        };
        assert_eq!(loose(&mut r, &[]), 0, "a whole block of them is culled at once");
        assert_eq!(loose(&mut r, &["weather"]), 5, "a program that starts to move points takes its copies out");
        r.retire_placed_copy(3);
        assert_eq!(loose(&mut r, &["weather"]), 4);
        assert_eq!(loose(&mut r, &[]), 0);
    }

    /// Four rooms, each with the importer's animated door: the bodies are one
    /// draw item and the doors another, not an item per room for each.
    #[test]
    fn the_same_moving_part_on_every_copy_is_one_draw_item() {
        let model = StaticModel::parse_glb(&rooms_and_door_glb(Door::Animated)).unwrap();
        let mut cx = Cx::new(Box::new(|_, _| {}));
        // Every variant is ready on a headless device.
        use makepad_draw::makepad_platform::makepad_hal::{backend_id, HalInfo};
        cx.hal_attach_session(HalInfo { backend: backend_id::HEADLESS, ..Default::default() });
        let mut diffuse = diffuse_draw(&mut cx);
        let mut renderer = Renderer::default();
        renderer.pbr_materials_enabled = false;
        let uploaded = renderer.upload_static_preview(&mut cx, PreparedStaticPreview::prepare(model).unwrap());
        let (body, door) = (uploaded.geometry.geometry_id(), uploaded.anim_parts[0].draws[0].0.geometry_id());
        renderer.install_uploaded_static("map", uploaded);
        let mut room = ModelInstance::on_body_authored("map".into(), 1.0, Vec3f::default(), &Mat4f::identity());
        room.dynamic = false;
        let rooms: Vec<_> = (0..4).map(|k| {
            let mut room = room.clone();
            room.transform.v[12] = 7.0 * k as f32;
            room
        }).collect();
        renderer.set_models(rooms);
        renderer.placed_blocks.refresh(&renderer.static_models, &renderer.placed_models, renderer.placed_scene_signature);

        let pass = DrawPass::new(&mut cx);
        let mut list = DrawList::new(&mut cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        draw.begin_pass(&pass, Some(1.0));
        list.begin_always(&mut draw);
        let mut cx3d = Cx3d::new(&mut draw);
        let rooms = std::mem::take(&mut renderer.placed_models);
        let mut stats = RenderStats::default();
        renderer.draw_models_inner(
            &mut cx3d, ModelDraw::Diffuse(&mut diffuse), LayerPhase::Opaque, Vec3f::default(), 1.0,
            &rooms, WorldModelLane::Placed, (Vec3f::default(), 0.0), &SunLight::default(), None, &mut stats,
        );
        let items = &cx3d.draw_lists[list.id()].draw_items;
        let drawn = |geometry| -> (usize, usize) {
            (0..items.len()).filter_map(|i| {
                let call = items[i].draw_call().filter(|call| call.geometry_id == Some(geometry))?;
                Some(items[i].instances.as_ref().unwrap().len() / call.total_instance_slots)
            }).fold((0, 0), |(items, copies), n| (items + 1, copies + n))
        };
        assert_eq!(drawn(body), (1, 4), "the room bodies: one item of four copies");
        assert_eq!(drawn(door), (1, 4), "the doors: one item of four copies");
        let shader = |geometry| (0..items.len()).find_map(|i| items[i].draw_call().filter(|call| call.geometry_id == Some(geometry))).unwrap().draw_shader_id;
        assert_ne!(Some(shader(body)), diffuse.draw_vars.draw_shader_id, "a solid body takes the variant that cuts no pixel");
        assert_eq!(shader(door), shader(body), "and so does its solid moving part");
        list.end(&mut draw);
        draw.end_pass(&pass);
    }
}
