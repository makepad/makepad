//! Recipe pictures at their full size. A material made from a recipe arrives
//! as a small picture that carries the recipe ([`RecipeMap`]). It uploads and
//! draws at once like any other; then the GPU bakes the map it stands for, a
//! few passes a frame, and the bake is written into the same texture: every
//! model sharing it draws the finer map from the next frame.
//!
//! Bakes are not stored. A texture is one upload of one content key, so a
//! changed recipe bakes itself and nothing else.

use crate::material_surface::{bc5_normal_maps, compressed_texture_target, PreparedTexture, RETUNE_STATS};
use makepad_draw::makepad_platform::thread::{Class, TaskHandle};
use makepad_draw::*;
use makepad_texture_baker::{texture_2d, texture_array, BakeId, BakePlan, BakedMap, Baker, Encoding};
use makepad_texture_recipe::{MapKind, RecipeMap, MAX_SIZE};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{atomic::Ordering::Relaxed, Arc, Mutex, PoisonError};

/// Texels baked a frame at the most, and in a frame the scene fills: a 1024
/// pass, about 1 ms of a base M4's GPU.
const TEXELS_A_FRAME: usize = 3 << 20;
const PASS_TEXELS: usize = 1 << 20;
/// The GPU time a frame with bakes in it is to stay under.
const FRAME_MS: f64 = 15.5;

/// The next frame's texels, from this one's and the longest of the last
/// frames' GPU times, in seconds. Half the room is taken at a time.
fn texels_for(texels: usize, gpu_time: Option<f64>) -> usize {
    let room = gpu_time.filter(|s| s.is_finite()).map_or(0.0, |s| FRAME_MS - s * 1000.0);
    let next = texels as f64 + room * 0.5 * PASS_TEXELS as f64;
    next.clamp(PASS_TEXELS as f64, TEXELS_A_FRAME as f64) as usize
}
/// The largest bake kept as plain texels, for a device that samples no blocks,
/// and the bytes of them past which further pictures stay previews.
const PLAIN_SIZE: usize = 512;
const PLAIN_BYTES: usize = 64 << 20;

/// The recipes of a texture's layers; `None` where a layer is another picture.
type Layers = Arc<[Option<RecipeMap>]>;

/// The recipes of prepared images, by the content key each uploads under.
static NAMED: Mutex<Option<HashMap<u64, Layers>>> = Mutex::new(None);

/// The image under content key `key` shows these recipes' maps.
pub(crate) fn name(key: u64, layers: impl IntoIterator<Item = Option<RecipeMap>>) {
    let layers: Layers = layers.into_iter().collect();
    if layers.iter().any(Option::is_some) { NAMED.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert_default().insert(key, layers); }
}

/// The recipe a picture carries.
pub(crate) fn carried(png: &[u8]) -> Option<RecipeMap> {
    match RecipeMap::read_from(png)? {
        Ok(map) => Some(map),
        Err(e) => { log!("render: {e}: the picture draws as it is"); None }
    }
}

/// `texture` was made for the image under `key`: bake what it is a preview of.
pub(crate) fn want(cx: &mut Cx, texture: &Texture, key: u64) {
    let layers = NAMED.lock().unwrap_or_else(PoisonError::into_inner).as_ref().and_then(|named| named.get(&key).cloned());
    let Some(layers) = layers else { return };
    BAKERY.with_borrow_mut(|bakery| {
        let target = Target::of(texture.get_format(cx), &layers, compressed_texture_target(), bakery.plain_bytes);
        let Some(target) = target else { return };
        if target.encoding == Encoding::Rgba8 && layers.iter().all(Option::is_some) { bakery.plain_bytes += layers.len() * BakedMap::chain_bytes(makepad_texture_baker::MapFormat::Rgba8, target.size); }
        bakery.wants.push(Want { texture: texture.clone(), key, baked: vec![None; layers.len()], layers, target });
    });
}

/// Once a scene draw: moves the bakes on and writes the finished ones into
/// their textures. True when a texture changed.
pub(crate) fn draw(cx: &mut CxDraw) -> bool { BAKERY.with_borrow_mut(|bakery| bakery.draw(cx)) }

thread_local! {
    /// The UI thread's: a texture is shared by renderers, and so are its bakes.
    static BAKERY: RefCell<Bakery> = RefCell::default();
}

/// How a texture's bakes are stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Target { size: usize, encoding: Encoding }

impl Target {
    /// `None` when the texture already holds all it can.
    fn of(format: &TextureFormat, layers: &[Option<RecipeMap>], blocks: Option<CompressedTextureFormat>, plain_bytes: usize) -> Option<Self> {
        let (width, height, plain) = match format {
            TextureFormat::VecMipBGRAu8_32 { width, height, .. } | TextureFormat::VecArrayMipBGRAu8_32 { width, height, .. } => (*width, *height, true),
            TextureFormat::VecMipCompressed { width, height, .. } | TextureFormat::VecArrayMipCompressed { width, height, .. } => (*width, *height, false),
            _ => return None,
        };
        if layers.iter().any(Option::is_none) {
            // The other pictures keep their texels: the bakes take their size.
            return (plain && width == height && width.is_power_of_two() && width >= 4).then_some(Self { size: width, encoding: Encoding::Rgba8 });
        }
        let maps = || layers.iter().flatten();
        let size = maps().map(|m| m.program.size.clamp(4, MAX_SIZE).next_power_of_two() as usize).max()?;
        let normals = maps().filter(|m| m.kind == MapKind::Normal).count();
        let target = match blocks {
            Some(CompressedTextureFormat::Astc4x4) => Self { size, encoding: Encoding::Astc4x4 },
            // One array holds one format, and BC normals have their own.
            Some(_) if normals == 0 || normals == layers.len() && bc5_normal_maps() => Self { size, encoding: Encoding::Bc },
            _ if plain_bytes < PLAIN_BYTES => Self { size: size.min(PLAIN_SIZE), encoding: Encoding::Rgba8 },
            _ => return None,
        };
        (target.size > width.max(height)).then_some(target)
    }
}

struct Want { texture: Texture, key: u64, layers: Layers, target: Target, baked: Vec<Option<BakedMap>> }

/// One bake: every map of a recipe a kind of material uses, at one target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct BakeKey { program: u64, layer: bool, metallic: u32, target: Target }

impl BakeKey {
    fn of(map: &RecipeMap, target: Target) -> Self {
        let layer = matches!(map.kind, MapKind::LayerAlbedo | MapKind::LayerNormal);
        Self { program: map.program.hash(), layer, metallic: if layer { 0 } else { map.metallic.to_bits() }, target }
    }
}

enum Job { Planning(TaskHandle<Result<BakePlan, String>>), Baking(BakeId) }

#[derive(Default)]
struct Bakery {
    baker: Baker,
    wants: Vec<Want>,
    jobs: HashMap<BakeKey, Job>,
    /// The device the bakes run on and the draw they last moved in.
    device: u64,
    drawn: u64,
    plain_bytes: usize,
    /// The run of bakes under way: when it began, and the textures finished.
    began: Option<f64>,
    finished: usize,
}

impl Bakery {
    fn draw(&mut self, cx: &mut CxDraw) -> bool {
        if self.wants.is_empty() || self.drawn == cx.redraw_id { return false; }
        self.drawn = cx.redraw_id;
        let began = *self.began.get_or_insert_with(Cx::monotonic_now);
        let device = crate::texture_restore::device_generation(cx);
        if self.device != device {
            // What was half baked went with the old device.
            (self.device, self.baker) = (device, Baker::default());
            self.baker.texels_a_frame = TEXELS_A_FRAME;
            self.jobs.clear();
        }
        // Nobody else holds it any more.
        self.wants.retain(|want| want.texture.readers() > 1);
        self.plan(cx);
        let mut changed = false;
        for (id, set) in self.baker.take(cx) {
            let Some(key) = self.jobs.iter().find_map(|(key, job)| matches!(job, Job::Baking(at) if *at == id).then_some(*key)) else { continue };
            self.jobs.remove(&key);
            match set {
                Ok(set) => changed |= self.deliver(cx, key, |kind| match kind {
                    MapKind::LayerAlbedo | MapKind::BaseColor => Some(&set.base_color),
                    MapKind::LayerNormal | MapKind::Normal => Some(&set.normal),
                    MapKind::Orm => set.orm.as_ref(),
                }),
                Err(e) => self.give_up(key, &e),
            }
        }
        self.baker.texels_a_frame = texels_for(self.baker.texels_a_frame, cx.window_frame_gpu_time());
        self.baker.draw(cx);
        if self.wants.is_empty() {
            self.jobs.clear();
            self.baker.release();
            log!("render: {} recipe textures baked in {:.1} s", std::mem::take(&mut self.finished), Cx::monotonic_now() - began);
            self.began = None;
        } else {
            cx.redraw_all();
        }
        changed
    }

    /// Starts the bakes nothing has started, and queues the ones planned.
    fn plan(&mut self, cx: &mut Cx) {
        for want in &self.wants {
            for (map, baked) in want.layers.iter().zip(&want.baked) {
                let Some(map) = map.as_ref().filter(|_| baked.is_none()) else { continue };
                let key = BakeKey::of(map, want.target);
                if self.jobs.contains_key(&key) { continue; }
                let (program, metallic, Target { size, encoding }) = (map.program.clone(), map.metallic, want.target);
                let plan = move || if key.layer { BakePlan::layer(&program, size, encoding) } else { BakePlan::new(&program, size, metallic, encoding) };
                // A full pool is asked again on the next draw.
                if let Ok(task) = cx.task_pool().submit(Class::Visible, plan) { self.jobs.insert(key, Job::Planning(task)); }
            }
        }
        let mut failed = Vec::new();
        for (key, job) in &mut self.jobs {
            let Job::Planning(task) = job else { continue };
            match task.try_take() {
                Some(Ok(Ok(plan))) => *job = Job::Baking(self.baker.queue(plan)),
                Some(Ok(Err(e))) => failed.push((*key, e)),
                Some(Err(e)) => failed.push((*key, format!("{e:?}"))),
                None => {}
            }
        }
        for (key, e) in failed { self.give_up(key, &e); }
    }

    /// The pictures that waited for a bake that cannot be made stay previews.
    fn give_up(&mut self, key: BakeKey, error: &str) {
        log!("render: a recipe texture stays at its preview size: {error}");
        self.jobs.remove(&key);
        self.wants.retain(|want| !want.layers.iter().flatten().any(|map| BakeKey::of(map, want.target) == key));
    }

    fn deliver<'a>(&mut self, cx: &mut Cx, key: BakeKey, map_of: impl Fn(MapKind) -> Option<&'a BakedMap>) -> bool {
        let mut changed = false;
        self.wants.retain_mut(|want| {
            for (map, baked) in want.layers.iter().zip(&mut want.baked) {
                if let Some(map) = map.as_ref().filter(|map| BakeKey::of(map, want.target) == key) { *baked = map_of(map.kind).cloned(); }
            }
            if want.layers.iter().zip(&want.baked).any(|(map, baked)| map.is_some() && baked.is_none()) { return true; }
            match write(want.texture.get_format(cx), &want.baked) {
                Ok(bytes) => {
                    RETUNE_STATS[0].fetch_add(1, Relaxed);
                    RETUNE_STATS[1].fetch_add(bytes, Relaxed);
                    // Nothing stored makes it again, so it keeps its texels for another device.
                    crate::texture_restore::note(cx, &want.texture, want.target.encoding != Encoding::Rgba8, &[], 0, want.key);
                    self.finished += 1;
                    changed = true;
                }
                Err(e) => log!("render: a recipe texture stays at its preview size: {e}"),
            }
            false
        });
        changed
    }
}

/// Puts the baked layers into a texture and says how many bytes it uploads.
fn write(format: &mut TextureFormat, baked: &[Option<BakedMap>]) -> Result<usize, String> {
    let array = matches!(format, TextureFormat::VecArrayMipBGRAu8_32 { .. } | TextureFormat::VecArrayMipCompressed { .. });
    if let Some(maps) = baked.iter().map(Option::as_ref).collect::<Option<Vec<&BakedMap>>>() {
        *format = if array { texture_array(&maps, TextureWrap::Repeat)? } else { texture_2d(maps[0], TextureWrap::Repeat) };
        return Ok(maps.iter().map(|m| m.data.len()).sum());
    }
    let TextureFormat::VecArrayMipBGRAu8_32 { data: Some(data), updated, .. } = format else { return Err("the other layers' texels are gone".into()) };
    let mut texels = data.to_vec();
    let chain = texels.len() / baked.len();
    for (layer, map) in texels.chunks_exact_mut(chain).zip(baked) {
        let Some(map) = map else { continue };
        if map.data.len() != chain * 4 { return Err("the bake does not fit its layer".into()); }
        for (to, c) in layer.iter_mut().zip(map.data.chunks_exact(4)) { *to = u32::from_le_bytes([c[2], c[1], c[0], c[3]]); }
    }
    let bytes = texels.len() * 4;
    (*data, *updated) = (texels.into(), TextureUpdated::Full);
    Ok(bytes)
}

/// A preview takes its recipe's identity: two recipes may look alike small.
pub(crate) fn named(mut texture: PreparedTexture, recipe: Option<&RecipeMap>) -> PreparedTexture {
    if let Some(recipe) = recipe {
        texture.hash ^= recipe.id();
        name(texture.hash, [Some(recipe.clone())]);
    }
    texture
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_texture_baker::MapFormat;
    use makepad_texture_recipe::{Node, Outputs, Program};

    fn map(kind: MapKind, size: u32, shade: f32) -> RecipeMap {
        let program = Program { nodes: vec![Node::Const(shade), Node::Color([shade; 3])],
            outputs: Some(Outputs { base_color: 1, height: 0, roughness: 0, alpha: None, normal_strength: 1.0 }), ..Program::new(size, 1) };
        RecipeMap { program: Arc::new(program), kind, metallic: 0.0 }
    }
    fn plain(size: usize, layers: usize) -> TextureFormat {
        let texels = BakedMap::chain_bytes(MapFormat::Rgba8, size) / 4 * layers;
        TextureFormat::VecArrayMipBGRAu8_32 { width: size, height: size, layers, data: Some(vec![7u32; texels].into()), max_level: None, wrap: TextureWrap::Repeat, updated: TextureUpdated::Empty }
    }

    #[test]
    fn a_bake_takes_the_form_its_device_samples() {
        let (bc, astc) = (Some(CompressedTextureFormat::Bc7), Some(CompressedTextureFormat::Astc4x4));
        let albedo = [Some(map(MapKind::LayerAlbedo, 1024, 0.5))];
        let of = |layers: &[Option<RecipeMap>], blocks, plain_bytes| Target::of(&plain(256, layers.len()), layers, blocks, plain_bytes);
        assert_eq!(of(&albedo, astc, 0), Some(Target { size: 1024, encoding: Encoding::Astc4x4 }));
        assert_eq!(of(&albedo, bc, 0), Some(Target { size: 1024, encoding: Encoding::Bc }));
        assert_eq!(of(&albedo, None, 0), Some(Target { size: 512, encoding: Encoding::Rgba8 }), "no blocks: a smaller plain one");
        assert_eq!(of(&albedo, None, PLAIN_BYTES), None, "and past their budget the preview");
        assert_eq!(of(&[Some(map(MapKind::LayerAlbedo, 256, 0.5))], bc, 0), None, "the preview is all there is");
        assert_eq!(of(&[albedo[0].clone(), None], bc, 0), Some(Target { size: 256, encoding: Encoding::Rgba8 }), "beside another picture, its size");
    }

    #[test]
    fn bakes_take_the_room_a_frame_has() {
        let settled = |gpu_ms: f64| (0..20).fold(TEXELS_A_FRAME, |texels, _| texels_for(texels, Some(gpu_ms * 0.001)));
        assert_eq!(settled(15.8), PASS_TEXELS, "a full frame bakes a pass");
        assert_eq!(texels_for(settled(40.0), Some(0.008)), TEXELS_A_FRAME, "and a light one all it may");
        assert_eq!(texels_for(16 << 20, None), TEXELS_A_FRAME, "without a clock too");
    }

    #[test]
    fn a_changed_recipe_bakes_itself_and_nothing_else() {
        let target = Target { size: 1024, encoding: Encoding::Bc };
        let key = |map: &RecipeMap| BakeKey::of(map, target);
        let (stone, other) = (map(MapKind::BaseColor, 1024, 0.5), map(MapKind::BaseColor, 1024, 0.25));
        assert_ne!(key(&stone), key(&other));
        assert_ne!(stone.id(), other.id(), "a changed parameter is another picture");
        assert_eq!(key(&stone), key(&map(MapKind::Orm, 1024, 0.5)), "one bake makes all of a material's maps");
        let mut aged = (*stone.program).clone();
        aged.ageing = [1.0; 4];
        let aged = RecipeMap { program: Arc::new(aged), ..stone.clone() };
        assert_eq!((key(&aged), aged.id()), (key(&stone), stone.id()), "ageing is no texel");
    }

    #[test]
    fn a_bake_replaces_its_layer_and_leaves_the_others() {
        let mut format = plain(4, 3);
        let chain = BakedMap::chain_bytes(MapFormat::Rgba8, 4);
        let baked = BakedMap { format: MapFormat::Rgba8, size: 4, data: [1, 2, 3, 4].repeat(chain / 4) };
        write(&mut format, &[None, Some(baked.clone()), None]).unwrap();
        let TextureFormat::VecArrayMipBGRAu8_32 { data: Some(data), updated, .. } = &format else { panic!() };
        let layers: Vec<_> = data.chunks_exact(chain / 4).collect();
        assert!(layers[0].iter().chain(layers[2]).all(|t| *t == 7));
        assert!(layers[1].iter().all(|t| *t == 0x0401_0203), "BGRA words");
        assert!(matches!(updated, TextureUpdated::Full));
        write(&mut format, &[Some(baked.clone()), Some(baked.clone()), Some(baked)]).unwrap();
        assert!(matches!(format, TextureFormat::VecArrayMipBGRAu8_32 { layers: 3, width: 4, .. }), "an array of bakes stays an array");
    }
}
