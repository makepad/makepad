//! Load-ready model images. At build/publish time every image embedded in a
//! GLB texture source is decoded once, mipped for its material role and encoded to UASTC
//! (Basis Universal, KTX2); the KTX2 replaces the PNG in the GLB itself
//! (`KHR_texture_basisu`) and carries a content id. A load then remaps UASTC
//! to the GPU's block format (ASTC 4x4 is nearly direct, BC7 a fast per-block
//! remap) straight into the upload buffer: no PNG decode, no mips, no hashing.
//! GPUs without either format get RGBA decoded from UASTC.
//!
//! Normal maps are the exception: they are stored as BC5 (X and Y in two
//! independent channels, Z rebuilt in the shader), which beats every UASTC
//! path on the angle that matters and goes to a GPU that samples BC with no
//! transcode at all; others decode it to RGBA (X, Y, 0).
//!
//! A separate occlusion map is packed first into the red channel of its
//! material's metallic-roughness image (glTF's ORM), so the PBR lanes sample
//! one image for occlusion, roughness and metallic.

use crate::material_surface::{PixelSemantic, PreparedTexture};
use makepad_draw::ImageBuffer;
use std::collections::HashMap;

const KTX2_MAGIC: [u8; 12] = [0xAB, b'K', b'T', b'X', b' ', b'2', b'0', 0xBB, b'\r', b'\n', 0x1A, b'\n'];

/// Image bytes that are a KTX2 file (the load-ready form).
pub fn is_ktx2(bytes: &[u8]) -> bool { bytes.starts_with(&KTX2_MAGIC) }

/// The builder-assigned content id of a load-ready image (read from its KTX2
/// header, not hashed); `None` when `bytes` is not one or carries no id.
pub fn content_id(bytes: &[u8]) -> Option<u64> {
    if !is_ktx2(bytes) { return None; }
    match makepad_texcomp::rgtc::Bc5View::parse(bytes) {
        Ok(view) => view.content_id,
        Err(_) => makepad_texcomp::basis::UastcView::parse(bytes).ok()?.content_id,
    }
}

/// A load-ready BC5 normal map: its blocks as they are where BC is sampled,
/// else RGBA mips decoded from them, keeping levels `k..` only. `None` when `bytes` is not BC5.
fn texture_from_bc5(bytes: &[u8], k: usize, hash: Option<u64>) -> Option<Result<PreparedTexture, String>> {
    let mut view = makepad_texcomp::rgtc::Bc5View::parse(bytes).ok()?;
    if k >= view.levels.len() { return Some(Err(format!("KTX2 image has no level {k}"))); }
    view.levels.drain(..k);
    let hash = hash.or(view.content_id).unwrap_or(bytes.len() as u64 ^ 0x4b54_5832_4243_3500);
    let (width, height, _) = view.levels[0];
    let max_level = view.levels.len() - 1;
    if crate::material_surface::bc5_normal_maps() {
        let blocks: Vec<u8> = view.levels.iter().flat_map(|l| l.2.iter().copied()).collect();
        return Some(Ok(PreparedTexture { width: width as usize, height: height as usize, data: Vec::new().into(), max_level, hash, stored: None,
            compressed: Some((crate::material_surface::GpuCompressedFormat::Bc5, blocks.into())) }));
    }
    let data: Vec<u32> = view.levels.iter().flat_map(|&(w, h, blocks)| xy_bgra(makepad_texcomp::rgtc::decode_image(blocks, w, h, 2))).collect();
    Some(Ok(PreparedTexture { width: width as usize, height: height as usize, data: data.into(), max_level, hash, stored: None, compressed: None }))
}

/// Decoded BC5 (X, Y bytes) as BGRA words: X in red, Y in green, blue 0.
fn xy_bgra(xy: Vec<u8>) -> impl Iterator<Item = u32> {
    (0..xy.len() / 2).map(move |i| 0xff00_0000 | (xy[i * 2] as u32) << 16 | (xy[i * 2 + 1] as u32) << 8)
}

/// The texture for load-ready image bytes, in the form this device samples:
/// the UASTC mips remapped to the host's compression target, else RGBA mips
/// decoded from UASTC. `None` when `bytes` is not KTX2.
pub fn texture_from_ktx2(bytes: &[u8]) -> Option<Result<PreparedTexture, String>> {
    texture_from_ktx2_from(bytes, 0, None)
}

/// [`texture_from_ktx2`] holding levels `k..` only (level `k` becomes level 0), named `hash`
/// when given (else its content id, as `texture_from_ktx2`). `Some(Err)` when the file has no
/// level `k`. Only the kept levels are transcoded or decoded.
pub fn texture_from_ktx2_from(bytes: &[u8], k: usize, hash: Option<u64>) -> Option<Result<PreparedTexture, String>> {
    if !is_ktx2(bytes) { return None; }
    if let Some(texture) = texture_from_bc5(bytes, k, hash) { return Some(texture); }
    Some((|| {
        let mut view = makepad_texcomp::basis::UastcView::parse(bytes)?;
        if k >= view.levels.len() { return Err(format!("KTX2 image has no level {k}")); }
        view.levels.drain(..k);
        // An image built without an id still dedupes within its own load.
        let hash = hash.or(view.content_id).unwrap_or(bytes.len() as u64 ^ 0x4b54_5832_0000_0000);
        if let Some(target) = crate::material_surface::compressed_texture_target() {
            return PreparedTexture::from_uastc_view(&view, target, hash).ok_or_else(|| "KTX2 image has no levels".to_string());
        }
        let &(width, height, _) = view.levels.first().ok_or("empty texture")?;
        let mut data = Vec::new();
        for &(w, h, blocks) in &view.levels {
            data.extend(bgra(&makepad_texcomp::uastc::decode_image(blocks, w, h)?));
        }
        Ok(PreparedTexture { width: width as usize, height: height as usize, data: data.into(), max_level: view.levels.len() - 1, hash, stored: None, compressed: None })
    })())
}

/// Level 0 of load-ready image bytes as pixels, for consumers that need
/// pixels (atlas builders, sky parts). `None` when `bytes` is not KTX2.
pub fn image_from_ktx2(bytes: &[u8]) -> Option<Result<ImageBuffer, String>> {
    if !is_ktx2(bytes) { return None; }
    Some((|| {
        let mut image = ImageBuffer::default();
        if let Ok(view) = makepad_texcomp::rgtc::Bc5View::parse(bytes) {
            let (width, height, blocks) = view.levels[0];
            (image.width, image.height) = (width as usize, height as usize);
            image.data = xy_bgra(makepad_texcomp::rgtc::decode_image(blocks, width, height, 2)).collect();
            return Ok(image);
        }
        let view = makepad_texcomp::basis::UastcView::parse(bytes)?;
        let &(width, height, blocks) = view.levels.first().ok_or("empty texture")?;
        image.width = width as usize;
        image.height = height as usize;
        image.data = bgra(&makepad_texcomp::uastc::decode_image(blocks, width, height)?).collect();
        Ok(image)
    })())
}

/// Image bytes from a GLB as pixels: KTX2 or PNG. For the synchronous
/// upload paths.
pub fn image_buffer(bytes: &[u8]) -> Result<ImageBuffer, String> {
    match image_from_ktx2(bytes) { Some(result) => result, None => ImageBuffer::from_png(bytes).map_err(|e| format!("{e:?}")) }
}

fn bgra(rgba: &[u8]) -> impl Iterator<Item = u32> + '_ {
    rgba.chunks_exact(4).map(|p| (p[3] as u32) << 24 | (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32)
}

/// glTF's ORM packing (R occlusion, G roughness, B metallic): `occlusion`'s
/// red over `orm`'s alpha, green and blue (all 255 without an `orm`), at the
/// larger of the two sizes on each axis. A source of another size is
/// resampled bilinearly, texel centres aligned.
pub fn pack_occlusion_into_orm(orm: Option<&ImageBuffer>, occlusion: &ImageBuffer) -> ImageBuffer {
    let mut out = ImageBuffer::default();
    out.width = orm.map_or(0, |orm| orm.width).max(occlusion.width);
    out.height = orm.map_or(0, |orm| orm.height).max(occlusion.height);
    let (width, height) = (out.width, out.height);
    out.data = (0..width * height).map(|i| {
        let (x, y) = (i % width, i / width);
        let agb = orm.map_or(0xff00_ffff, |orm| resampled(orm, x, y, width, height) & 0xff00_ffff);
        agb | (resampled(occlusion, x, y, width, height) & 0x00ff_0000)
    }).collect();
    out
}

/// Texel (x, y) of `image` resampled to `width` x `height`: the texel itself
/// at that size, else bilinear between texel centres, per channel. Texels
/// past the image's data read white.
fn resampled(image: &ImageBuffer, x: usize, y: usize, width: usize, height: usize) -> u32 {
    let texel = |x: usize, y: usize| image.data.get(y * image.width + x).copied().unwrap_or(u32::MAX);
    if (image.width, image.height) == (width, height) { return texel(x, y); }
    if image.width == 0 || image.height == 0 { return u32::MAX; }
    let axis = |at: usize, to: usize, from: usize| {
        let p = ((at as f32 + 0.5) * from as f32 / to as f32 - 0.5).clamp(0.0, (from - 1) as f32);
        let p0 = p as usize;
        (p0, (p0 + 1).min(from - 1), p - p0 as f32)
    };
    let ((x0, x1, fx), (y0, y1, fy)) = (axis(x, width, image.width), axis(y, height, image.height));
    let [a, b, c, d] = [texel(x0, y0), texel(x1, y0), texel(x0, y1), texel(x1, y1)];
    (0..4u32).fold(0u32, |out, s| {
        let channel = |t: u32| ((t >> (s * 8)) & 0xff) as f32;
        let top = channel(a) + (channel(b) - channel(a)) * fx;
        let bottom = channel(c) + (channel(d) - channel(c)) * fx;
        out | (((top + (bottom - top) * fy).round() as u32) << (s * 8))
    })
}

/// [`pack_occlusion_into_orm`] on image bytes (PNG, or a KTX2's level 0),
/// encoded as a PNG.
pub fn repack_occlusion_png(orm: Option<&[u8]>, occlusion: &[u8]) -> Result<Vec<u8>, String> {
    let orm = orm.map(image_buffer).transpose().map_err(|e| format!("metallic-roughness image: {e}"))?;
    let occlusion = image_buffer(occlusion).map_err(|e| format!("occlusion image: {e}"))?;
    let packed = pack_occlusion_into_orm(orm.as_ref(), &occlusion);
    let rgba: Vec<u8> = packed.data.iter().flat_map(|t| [(t >> 16) as u8, (t >> 8) as u8, *t as u8, (t >> 24) as u8]).collect();
    makepad_draw::Cx::encode_rgba_as_png(packed.width as u32, packed.height as u32, &rgba)
}

// ── build time ──────────────────────────────────────────────────────────

/// Each image's material role, from the glTF materials (first use wins).
fn image_semantics(doc: &makepad_gltf::GltfDocument) -> HashMap<usize, PixelSemantic> {
    let textures = doc.textures.as_deref().unwrap_or(&[]);
    let source = |index: Option<usize>| index.and_then(|i| textures.get(i)).and_then(|t| t.source);
    let mut out = HashMap::new();
    for material in doc.materials.as_deref().unwrap_or(&[]) {
        let masked = material.alpha_mode.as_deref() == Some("MASK");
        let msdf = material.extras.as_ref().and_then(|e| e.key("makepadShading")).and_then(|s| s.key("msdf"))
            .and_then(|v| v.as_f64()).is_some_and(|v| v > 0.5);
        let pbr = material.pbr_metallic_roughness.as_ref();
        let uses = [
            (source(pbr.and_then(|p| p.base_color_texture.as_ref()).map(|t| t.index)), if msdf { PixelSemantic::Data } else if masked { PixelSemantic::MaskedColor } else { PixelSemantic::Color }),
            (source(pbr.and_then(|p| p.metallic_roughness_texture.as_ref()).map(|t| t.index)), PixelSemantic::Data),
            (source(material.normal_texture.as_ref().map(|t| t.index)), PixelSemantic::Normal),
            (source(material.occlusion_texture.as_ref().map(|t| t.index)), PixelSemantic::Data),
            (source(material.emissive_texture.as_ref().map(|t| t.index)), PixelSemantic::Color),
        ];
        for (image, semantic) in uses { if let Some(image) = image { out.entry(image).or_insert(semantic); } }
    }
    out
}

/// The base-colour and depth images of impostor materials
/// (`makepadShading.impostor`, impostor.rs). The colour atlas holds many
/// small views, magnified about three times where the stand-in takes over,
/// where 4x4 compression blocks of its noisy leaf texels showed as squares.
/// The depth atlas (the occlusion slot, `ImpostorBake::depth`) splits 16
/// bits over two bytes, which block compression would not keep. Both stay
/// PNG (RGBA8 on the GPU, a few MB per species), which also spares their
/// encode on a model's first load. Their normal atlases are smooth and
/// compress well (two channels).
fn impostor_images(doc: &makepad_gltf::GltfDocument) -> std::collections::HashSet<usize> {
    let textures = doc.textures.as_deref().unwrap_or(&[]);
    doc.materials.as_deref().unwrap_or(&[]).iter()
        .filter(|m| m.extras.as_ref().and_then(|e| e.key("makepadShading")).and_then(|s| s.key("impostor"))
            .is_some_and(|d| match d { makepad_gltf::JsonValue::F64(x) => *x > 0.0, makepad_gltf::JsonValue::U64(x) => *x > 0, makepad_gltf::JsonValue::I64(x) => *x > 0, _ => false }))
        .flat_map(|m| [m.pbr_metallic_roughness.as_ref().and_then(|p| p.base_color_texture.as_ref()).map(|t| t.index), m.occlusion_texture.as_ref().map(|t| t.index)])
        .flatten()
        .filter_map(|t| textures.get(t)?.source).collect()
}

/// Splat arrays consume RGBA PNGs: height and roughness live in alpha.
/// In particular, a normal-alpha layer must never become two-channel BC5.
fn splat_images(doc: &makepad_gltf::GltfDocument) -> std::collections::HashSet<usize> {
    let textures = doc.textures.as_deref().unwrap_or(&[]);
    let mut out = std::collections::HashSet::new();
    let mut add = |v: Option<&makepad_gltf::JsonValue>| {
        if let Some(image) = v.and_then(|v| v.as_u64()).and_then(|i| textures.get(i as usize)).and_then(|t| t.source) { out.insert(image); }
    };
    for material in doc.materials.as_deref().unwrap_or(&[]) {
        let Some(splat) = material.extras.as_ref().and_then(|e| e.key("makepadSplat")) else { continue; };
        add(splat.key("weights"));
        if let Some(layers) = splat.key("layers").and_then(|l| l.as_array()) {
            for layer in layers { add(layer.key("albedo")); add(layer.key("normal")); }
        }
    }
    out
}

/// Images sampled with NEAREST magnification anywhere in the document
/// (pixel art: its exact colours matter and block compression softens them).
fn nearest_images(doc: &makepad_gltf::GltfDocument) -> std::collections::HashSet<usize> {
    const NEAREST: u32 = 9728;
    let samplers = doc.samplers.as_deref().unwrap_or(&[]);
    doc.textures.as_deref().unwrap_or(&[]).iter()
        .filter(|t| t.sampler.and_then(|i| samplers.get(i)).is_some_and(|s| s.mag_filter == Some(NEAREST)))
        .filter_map(|t| t.source).collect()
}

/// Authored mip snapshots are image indices, not texture sources. Retain
/// their single PNG level: encoding each snapshot as another complete chain
/// repeats the base texture's work. Any actual texture reference takes priority.
fn authored_mip_images(glb: &[u8], doc: &makepad_gltf::GltfDocument) -> Result<std::collections::HashSet<usize>, String> {
    use makepad_draw::makepad_micro_serde::DeJson;
    use makepad_gltf::JsonValue;
    let mut images = std::collections::HashSet::new();
    for material in doc.materials.as_deref().unwrap_or(&[]) {
        if let Some(JsonValue::Object(channels)) = material.extras.as_ref().and_then(|e| e.key("makepadMips")) {
            for levels in channels.values().filter_map(JsonValue::as_array) {
                for image in levels.iter().filter_map(JsonValue::as_u64) {
                    if let Ok(image) = usize::try_from(image) { images.insert(image); }
                }
            }
        }
    }
    if images.is_empty() { return Ok(images); }
    // GltfTexture intentionally models only core fields, so inspect raw JSON
    // as well to protect extension sources (Basis, WebP, or future extensions).
    fn protect_sources(value: &JsonValue, images: &mut std::collections::HashSet<usize>) {
        match value {
            JsonValue::Object(fields) => {
                if let Some(source) = fields.get("source").and_then(JsonValue::as_u64).and_then(|v| usize::try_from(v).ok()) {
                    images.remove(&source);
                }
                for value in fields.values() { protect_sources(value, images); }
            }
            JsonValue::Array(values) => for value in values { protect_sources(value, images); },
            _ => {}
        }
    }
    let chunks = makepad_gltf::split_glb(glb).map_err(|e| format!("GLB: {e:?}"))?;
    let root = JsonValue::deserialize_json_lenient(chunks.json.trim_end_matches(['\0', ' ', '\n', '\r', '\t']))
        .map_err(|e| format!("GLB texture sources: {e:?}"))?;
    if let Some(textures) = root.key("textures") { protect_sources(textures, &mut images); }
    Ok(images)
}

/// A palettized PNG (IHDR colour type 3: pixel art, palette colormaps), or
/// one of at most 16 distinct colours (flat maps): these stay PNG, which is
/// smaller than UASTC for them and keeps their colours exact. A truecolour
/// image with more colours goes to Basis even when it has 256 or fewer: a
/// generated two-colour pattern (a gradient between two colours) is smooth
/// art, not pixel art.
fn low_colour(png: &[u8], image: &ImageBuffer) -> bool {
    if png.get(25) == Some(&3) { return true; }
    let mut seen = std::collections::HashSet::new();
    image.data.iter().all(|p| { seen.insert(*p); seen.len() <= 16 })
}

/// Build time: replace every embedded PNG of `glb` with its load-ready KTX2
/// (decoded once, mipped for its material role, UASTC-encoded at `quality`
/// through `encode`; normal maps BC5-encoded). Content ids are the PNG's prepared-texture key,
/// computed here once. Images already KTX2, or not PNG, stay as they are,
/// and so do pixel-art images: NEAREST-magnified or low-colour (see
/// [`low_colour`]); those are small and decode cheaply.
/// Returns `None` when nothing changed.
/// One PNG in the load-ready form (pre-mipped UASTC, or BC5 for a normal
/// map, as KTX2 carrying its content id). `None` when the image is low-colour
/// and stays PNG.
pub fn load_ready_image(png: &[u8], semantic: PixelSemantic, quality: makepad_texcomp::uastc::Quality, encode: &(dyn Fn(usize, &(dyn Fn(usize) + Sync)) + Sync)) -> Result<Option<Vec<u8>>, String> {
    let image = crate::renderer::decode_generated_png(png, 4096, 256 * 1024 * 1024)?;
    if low_colour(png, &image) { return Ok(None); }
    let prepared = PreparedTexture::prepare(image, semantic);
    let id = crate::material_surface::prepared_texture_key(png, semantic);
    if matches!(semantic, PixelSemantic::Normal) { return prepared.to_bc5_ktx2(id, encode).map(Some); }
    prepared.to_uastc(false, quality, encode)?.to_ktx2_with(Some(id)).map(Some)
}

/// [`load_ready_image`], remembered by its exact inputs for this process.
/// Models built from one recipe (a castle's thirty parts sharing a stone,
/// a wood and a flagstone material) embed byte-identical pattern PNGs, and
/// each would be re-encoded to UASTC per model. The key is the whole PNG
/// plus semantic and quality, and the encode is deterministic, so a hit
/// returns exactly the bytes the encode would, regardless of executor order.
/// The first ask of a key encodes it; asks that come while it does (a load
/// starts a worker's worth of models at once) wait for that encode off the
/// CPU, their permits lent ([`ComputeOnce`]), instead of each encoding it
/// too. A UI thread never waits for another thread's encode: it takes a
/// finished one, or encodes here without the memo. A failed encode is not
/// remembered. Bounded: past 96 MiB of entries the memo starts over, which
/// is logged once.
fn load_ready_image_memo(png: &[u8], semantic: PixelSemantic, quality: makepad_texcomp::uastc::Quality, encode: &(dyn Fn(usize, &(dyn Fn(usize) + Sync)) + Sync)) -> Result<Option<Vec<u8>>, String> {
    use makepad_core_util::once::ComputeOnce;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    type Key = (Vec<u8>, u8, u8);
    type Entry = Arc<ComputeOnce<Result<Option<Vec<u8>>, String>>>;
    struct Memo { entries: HashMap<Key, Entry>, bytes: usize }
    static MEMO: Mutex<Option<Memo>> = Mutex::new(None);
    static BOUND_LOGGED: AtomicBool = AtomicBool::new(false);
    const BOUND: usize = 96 << 20;
    let key: Key = (png.to_vec(), semantic as u8, quality as u8);
    let entry = {
        let mut memo = MEMO.lock().unwrap_or_else(|e| e.into_inner());
        let memo = memo.get_or_insert_with(|| Memo { entries: HashMap::new(), bytes: 0 });
        match memo.entries.get(&key) {
            Some(entry) => entry.clone(),
            None => memo.entries.entry(key.clone()).or_default().clone(),
        }
    };
    if makepad_core_util::ui_thread::is_ui_thread() {
        return match entry.get() {
            Some(done) => done.clone(),
            None => load_ready_image(png, semantic, quality, encode),
        };
    }
    let mut encoded_here = false;
    let out = entry.get_or_init(|| {
        encoded_here = true;
        load_ready_image(png, semantic, quality, encode)
    }).clone();
    if encoded_here {
        let mut memo = MEMO.lock().unwrap_or_else(|e| e.into_inner());
        // (The memo started over while this encoded: the entry is no longer its own.)
        if let Some(memo) = memo.as_mut().filter(|memo| memo.entries.get(&key).is_some_and(|e| Arc::ptr_eq(e, &entry))) {
            match &out {
                Err(_) => { memo.entries.remove(&key); }
                Ok(ktx) => {
                    let cost = key.0.len() + ktx.as_ref().map_or(0, Vec::len);
                    if memo.bytes + cost > BOUND {
                        if !BOUND_LOGGED.swap(true, Ordering::Relaxed) {
                            makepad_draw::log!("load-ready images: the encode memo passed {} MiB and starts over (logged once)", BOUND >> 20);
                        }
                        memo.entries.retain(|_, e| Arc::ptr_eq(e, &entry));
                        memo.bytes = 0;
                    }
                    memo.bytes += cost;
                }
            }
        }
    }
    out
}

/// One embedded image's load-ready preparation, including memo lookup,
/// decoding, mips and encoding. Retained PNGs have one level.
#[derive(Clone, Debug)]
pub struct LoadReadyImageTiming {
    pub image: usize,
    pub width: u32,
    pub height: u32,
    pub mip_levels: u32,
    pub elapsed: std::time::Duration,
    pub format: &'static str,
}

/// Build time: glTF's ORM packing for materials that sample occlusion from
/// an image of its own. Their metallic-roughness image takes the occlusion
/// in red ([`pack_occlusion_into_orm`]) and their `occlusionTexture` names
/// their metallic-roughness texture, so the PBR lanes sample one image for
/// both. Only where that is unambiguous: the metallic-roughness image is an
/// embedded PNG in a buffer view of its own that no material uses as
/// anything else, and every material using it that names an occlusion map
/// names one embedded PNG, on the same UV set and sampler, without texture
/// extensions. Images of far stand-ins (their occlusion slot is a depth
/// atlas), splat paint, authored mip chains, NEAREST-sampled images and
/// material extensions are left alone, as is a material with an occlusion
/// map but no metallic-roughness map: the load packs whatever is left
/// (model.rs `gltf_material_orm`). The occlusion image stays in the GLB,
/// unnamed by the materials packed. Returns the rewritten GLB and the
/// occlusion images packed; `None` when nothing was.
fn pack_occlusion_images(glb: &[u8], doc: &makepad_gltf::GltfDocument) -> Result<Option<(Vec<u8>, Vec<usize>)>, String> {
    use makepad_draw::makepad_micro_serde::{DeJson, SerJson};
    use makepad_gltf::JsonValue;
    fn metallic_roughness(material: &makepad_gltf::GltfMaterial) -> Option<&makepad_gltf::GltfTextureInfo> {
        material.pbr_metallic_roughness.as_ref()?.metallic_roughness_texture.as_ref()
    }
    // Texture indices a material extension names (its texture infos' `index`).
    fn extension_textures(value: &JsonValue, out: &mut Vec<Option<usize>>) {
        match value {
            JsonValue::Object(fields) => {
                out.push(fields.get("index").and_then(JsonValue::as_u64).and_then(|i| usize::try_from(i).ok()));
                for value in fields.values() { extension_textures(value, out); }
            }
            JsonValue::Array(values) => for value in values { extension_textures(value, out); },
            _ => {}
        }
    }
    let materials = doc.materials.as_deref().unwrap_or(&[]);
    let textures = doc.textures.as_deref().unwrap_or(&[]);
    let source = |texture: usize| textures.get(texture).and_then(|t| t.source);
    // Most models have nothing to pack, which the typed document tells.
    if !materials.iter().any(|m| m.occlusion_texture.as_ref().zip(metallic_roughness(m)).is_some_and(|(o, mr)| source(o.index) != source(mr.index))) {
        return Ok(None);
    }
    let mut pinned = nearest_images(doc);
    pinned.extend(impostor_images(doc));
    pinned.extend(splat_images(doc));
    pinned.extend(authored_mip_images(glb, doc)?);
    // Images used as anything but metallic-roughness, and each
    // metallic-roughness image's materials.
    let mut other = std::collections::HashSet::new();
    let mut users = std::collections::BTreeMap::<usize, Vec<usize>>::new();
    for (index, m) in materials.iter().enumerate() {
        let extras = m.extras.as_ref();
        let kept = extras.is_some_and(|e| e.key("makepadSplat").is_some() || e.key("makepadMips").is_some())
            || extras.and_then(|e| e.key("makepadShading")).and_then(|s| s.key("impostor")).and_then(JsonValue::as_f64).is_some_and(|d| d > 0.0);
        let mut uses = vec![
            m.pbr_metallic_roughness.as_ref().and_then(|p| p.base_color_texture.as_ref()).map(|t| t.index),
            m.normal_texture.as_ref().map(|t| t.index),
            m.occlusion_texture.as_ref().map(|t| t.index),
            m.emissive_texture.as_ref().map(|t| t.index),
        ];
        if let Some(extensions) = &m.extensions { extension_textures(extensions, &mut uses); }
        other.extend(uses.into_iter().flatten().filter_map(source));
        let Some(image) = metallic_roughness(m).and_then(|t| source(t.index)) else { continue };
        if kept { other.insert(image); } else { users.entry(image).or_default().push(index); }
    }
    let chunks = makepad_gltf::split_glb(glb).map_err(|e| format!("GLB: {e:?}"))?;
    let mut root = JsonValue::deserialize_json_lenient(chunks.json.trim_end_matches(['\0', ' ', '\n', '\r', '\t']))
        .map_err(|e| format!("GLB occlusion pack: {e:?}"))?;
    let images = doc.images_slice();
    let views = doc.buffer_views.as_deref().unwrap_or(&[]);
    let png = |image: usize| {
        let view = views.get(images.get(image)?.buffer_view?)?;
        let offset = view.byte_offset.unwrap_or(0);
        chunks.bin.get(offset..offset + view.byte_length).filter(|bytes| view.buffer == 0 && bytes.starts_with(b"\x89PNG"))
    };
    let own_view = |image: usize| images.get(image).and_then(|i| i.buffer_view)
        .is_some_and(|view| images.iter().filter(|i| i.buffer_view == Some(view)).count() == 1);
    let samplers = doc.samplers.as_deref().unwrap_or(&[]);
    let sampling = |texture: usize| textures.get(texture).and_then(|t| t.sampler).and_then(|s| samplers.get(s))
        .map_or((None, None, None, None), |s| (s.mag_filter, s.min_filter, s.wrap_s, s.wrap_t));
    let raw_materials = root.key("materials").and_then(JsonValue::as_array);
    let raw_textures = root.key("textures").and_then(JsonValue::as_array);
    let extended = |value: Option<&JsonValue>| value.is_some_and(|v| v.key("extensions").is_some());
    let mut packs = Vec::new();
    'images: for (&image, materials_of) in &users {
        let Some(orm) = png(image).filter(|_| !other.contains(&image) && !pinned.contains(&image) && own_view(image)) else { continue };
        let mut occlusion = None;
        let mut repoint = Vec::new();
        for &index in materials_of {
            let m = &materials[index];
            let (Some(o), Some(mr)) = (m.occlusion_texture.as_ref(), metallic_roughness(m)) else { continue };
            let raw = raw_materials.and_then(|items| items.get(index));
            let plain = o.tex_coord.unwrap_or(0) == mr.tex_coord.unwrap_or(0) && sampling(o.index) == sampling(mr.index)
                && !extended(raw.and_then(|m| m.key("occlusionTexture")))
                && !extended(raw.and_then(|m| m.key("pbrMetallicRoughness")).and_then(|p| p.key("metallicRoughnessTexture")))
                && !extended(raw_textures.and_then(|t| t.get(o.index))) && !extended(raw_textures.and_then(|t| t.get(mr.index)));
            let Some(found) = source(o.index).filter(|i| plain && !pinned.contains(i)).and_then(|i| Some((i, png(i)?))) else { continue 'images };
            if occlusion.is_some_and(|(known, _)| known != found.0) { continue 'images; }
            occlusion = Some(found);
            repoint.push((index, mr.index));
        }
        if let Some((occlusion_image, occlusion)) = occlusion { packs.push((image, orm, occlusion_image, occlusion, repoint)); }
    }
    if packs.is_empty() { return Ok(None); }
    let mut packed = HashMap::new();
    for &(image, orm, occlusion_image, occlusion, _) in &packs {
        let bytes = repack_occlusion_png(Some(orm), occlusion).map_err(|e| format!("image {image}: packing occlusion image {occlusion_image} into it: {e}"))?;
        packed.insert(image, bytes);
    }
    if let Some(json_materials) = root.get_mut("materials").and_then(JsonValue::as_array_mut) {
        for &(index, texture) in packs.iter().flat_map(|pack| &pack.4) {
            if let Some(JsonValue::Object(info)) = json_materials.get_mut(index).and_then(|m| m.get_mut("occlusionTexture")) {
                info.insert("index".to_string(), JsonValue::U64(texture as u64));
            }
        }
    }
    let json = root.serialize_json();
    let glb = makepad_gltf::rewrite_json_chunk(glb, |_| Ok(json)).map_err(|e| format!("GLB rewrite: {e:?}"))?;
    let glb = makepad_gltf::rewrite_glb_images(&glb, |image, bytes| packed.remove(&image).unwrap_or_else(|| bytes.to_vec()))
        .map_err(|e| format!("GLB rewrite: {e:?}"))?;
    Ok(Some((glb, packs.iter().map(|pack| pack.2).collect())))
}

pub fn embed_load_ready_images(glb: &[u8], quality: makepad_texcomp::uastc::Quality, encode: &(dyn Fn(usize, &(dyn Fn(usize) + Sync)) + Sync)) -> Result<Option<Vec<u8>>, String> {
    embed_load_ready_images_with_timings(glb, quality, encode, None)
}

/// As `embed_load_ready_images`, with an optional observer on the calling
/// worker. Authored mip snapshots stay PNG; their base texture alone receives
/// a full encoded chain. Their original payload and metadata remain in the GLB.
/// Separate occlusion maps are packed into their metallic-roughness images
/// first ([`pack_occlusion_images`]), which the images then encode as.
pub fn embed_load_ready_images_with_timings(glb: &[u8], quality: makepad_texcomp::uastc::Quality, encode: &(dyn Fn(usize, &(dyn Fn(usize) + Sync)) + Sync), mut observe: Option<&mut dyn FnMut(LoadReadyImageTiming)>) -> Result<Option<Vec<u8>>, String> {
    let mut parsed = makepad_gltf::parse_glb_bytes(glb).map_err(|e| format!("GLB: {e:?}"))?;
    let packed = pack_occlusion_images(glb, &parsed.document)?;
    let glb = match &packed {
        Some((repacked, _)) => {
            parsed = makepad_gltf::parse_glb_bytes(repacked).map_err(|e| format!("GLB: {e:?}"))?;
            repacked.as_slice()
        }
        None => glb,
    };
    let mut semantics = image_semantics(&parsed.document);
    // An occlusion image the packed materials no longer name keeps its data mips.
    for &image in packed.iter().flat_map(|(_, occlusion)| occlusion) { semantics.entry(image).or_insert(PixelSemantic::Data); }
    let mut keep_png = nearest_images(&parsed.document);
    keep_png.extend(impostor_images(&parsed.document));
    keep_png.extend(splat_images(&parsed.document));
    keep_png.extend(authored_mip_images(glb, &parsed.document)?);
    drop(parsed);
    let mut failure = None;
    let mut changed = packed.is_some();
    let out = makepad_gltf::embed_ktx2_images(glb, |index, png| {
        let started = observe.as_ref().map(|_| makepad_draw::Cx::monotonic_now());
        let replacement = if failure.is_some() || !png.starts_with(b"\x89PNG") || keep_png.contains(&index) { None } else {
            let semantic = semantics.get(&index).copied().unwrap_or(PixelSemantic::Color);
            let result = load_ready_image_memo(png, semantic, quality, encode);
            match result {
                Ok(Some(ktx)) => { changed = true; Some(ktx) }
                Ok(None) => None,
                Err(error) => { failure = Some(format!("image {index}: {error}")); None }
            }
        };
        if let (Some(observe), Some(started)) = (observe.as_deref_mut(), started) {
            let elapsed = std::time::Duration::from_secs_f64((makepad_draw::Cx::monotonic_now() - started).max(0.));
            let bytes = replacement.as_deref().unwrap_or(png);
            let dimensions = if is_ktx2(bytes) {
                makepad_texcomp::ktx2::Reader::new(bytes).ok().map(|reader| {
                    let header = reader.header();
                    (header.width, header.height, header.levels.max(1), "ktx2")
                })
            } else if bytes.starts_with(b"\x89PNG") && bytes.len() >= 24 {
                Some((u32::from_be_bytes(bytes[16..20].try_into().unwrap()), u32::from_be_bytes(bytes[20..24].try_into().unwrap()), 1, "png retained"))
            } else { None };
            if let Some((width, height, mip_levels, format)) = dimensions {
                observe(LoadReadyImageTiming { image: index, width, height, mip_levels, elapsed, format });
            }
        }
        replacement
    }).map_err(|e| format!("GLB rewrite: {e:?}"))?;
    if let Some(error) = failure { return Err(error); }
    Ok(changed.then_some(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_draw::Cx;

    fn textured_glb() -> Vec<u8> {
        // A 64x64 gradient with a metallic-roughness map.
        let rgba: Vec<u8> = (0..64 * 64).flat_map(|i| [(i % 64 * 4) as u8, (i / 64 * 4) as u8, 128, 255]).collect();
        let png = Cx::encode_rgba_as_png(64, 64, &rgba).unwrap();
        let mr = Cx::encode_rgba_as_png(64, 64, &[0, 200, 30, 255].repeat(64 * 64)).unwrap();
        makepad_gltf::write_glb_mesh_textured(&makepad_gltf::GlbTexturedMesh {
            positions: &[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]], normals: None,
            uvs: &[[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]], indices: &[0, 1, 2],
            base_color_png: &png, metallic_roughness_png: Some(&mr), double_sided: false, colors: None,
        })
    }

    /// The bytes of a GLB's embedded image `index`.
    fn image_bytes(glb: &[u8], index: usize) -> Vec<u8> {
        let parsed = makepad_gltf::parse_glb_bytes(glb).unwrap();
        let view = &parsed.document.buffer_views.as_ref().unwrap()[parsed.document.images_slice()[index].buffer_view.unwrap()];
        let offset = view.byte_offset.unwrap_or(0);
        parsed.bin_chunk.as_ref().unwrap()[offset..offset + view.byte_length].to_vec()
    }

    /// The occlusion levels of [`occlusion_glb`]'s occlusion maps, repeating along each row.
    const OCCLUSION: [u8; 4] = [40, 120, 200, 255];

    /// Three materials, each with its own 8x8 images in the order base colour, metallic-roughness
    /// (roughness 200, metallic 30), occlusion: 0 has all three (images 0, 1, 2), 1 is a far
    /// stand-in, whose occlusion slot holds its depth atlas (3, 4, 5), and 2 has no occlusion
    /// map (6, 7). The maps but the base colour have few colours, so they stay PNG when built.
    fn occlusion_glb() -> Vec<u8> {
        let map = |rgba: Vec<u8>| Some(makepad_gltf::GlbPbrTexture { png: Cx::encode_rgba_as_png(8, 8, &rgba).unwrap(), mip_pngs: Vec::new() });
        let occlusion = || map((0..64).flat_map(|i| { let v = OCCLUSION[i % 4]; [v, v, v, 255] }).collect());
        let material = |shading: Option<makepad_gltf::GlbShading>, occlusion_texture: Option<makepad_gltf::GlbPbrTexture>| makepad_gltf::GlbPbrMaterial {
            fur: None, shading, base_color: [1.; 4], metallic: 1., roughness: 1., normal_scale: 1.,
            occlusion_strength: 0.5, emissive: [0.; 3], emissive_strength: 1., alpha_mode: "OPAQUE".into(),
            alpha_cutoff: 0.5, double_sided: false,
            base_color_texture: map((0..64).flat_map(|i| [(i * 4) as u8, 90, 255 - (i * 4) as u8, 255]).collect()),
            metallic_roughness_texture: map([0, 200, 30, 255].repeat(64)), normal_texture: None, occlusion_texture, emissive_texture: None,
        };
        let stand_in = makepad_gltf::GlbShading { impostor: 40.0, ..Default::default() };
        let mesh = makepad_gltf::write_glb_mesh(&[[0., 0., 0.], [1., 0., 0.], [0., 0., 1.]], &[0, 1, 2]);
        makepad_gltf::augment_glb_pbr(&mesh, &[material(None, occlusion()), material(Some(stand_in), occlusion()), material(None, None)],
            &[makepad_gltf::GlbPbrPrimitive { mesh: 0, primitive: 0, material: 0, colors: Vec::new(), tangents: Vec::new() }]).unwrap()
    }

    /// The ORM pack keeps the occlusion's red in R and the metallic-roughness
    /// map's green, blue and alpha, at the larger size on each axis, the
    /// smaller map resampled between texel centres; without a
    /// metallic-roughness map, G and B are 255 (the factors pass unchanged).
    #[test]
    fn occlusion_packs_into_orm_red() {
        let square = |n: usize, texel: &dyn Fn(usize, usize) -> u32| {
            let mut image = ImageBuffer::default();
            (image.width, image.height) = (n, n);
            image.data = (0..n * n).map(|i| texel(i % n, i / n)).collect();
            image
        };
        // An unused red, roughness along x, metallic along y.
        let orm = square(4, &|x: usize, y: usize| 0xff4d_0000 | (100 + 40 * x as u32) << 8 | (20 + 60 * y as u32));
        let occlusion = square(8, &|x: usize, y: usize| 0xff00_0505 | ((30 * x + y) as u32) << 16);
        let packed = pack_occlusion_into_orm(Some(&orm), &occlusion);
        assert_eq!((packed.width, packed.height), (8, 8));
        for (i, t) in packed.data.iter().enumerate() {
            let (x, y) = ((i % 8) as u32, (i / 8) as u32);
            let (roughness, metallic) = ((90 + 20 * x).clamp(100, 220), (5 + 30 * y).clamp(20, 200));
            assert_eq!(*t, 0xff00_0000 | (30 * x + y) << 16 | roughness << 8 | metallic, "texel ({x}, {y})");
        }
        let white = pack_occlusion_into_orm(None, &occlusion);
        assert!(white.data.iter().zip(&occlusion.data).all(|(t, o)| *t == 0xff00_ffff | (o & 0x00ff_0000)), "without a metallic-roughness map G and B are 255");
        // A smaller occlusion map is resampled the same way.
        let small = pack_occlusion_into_orm(Some(&occlusion), &orm);
        assert_eq!((small.width, small.height), (8, 8));
        assert!(small.data.iter().all(|t| *t == 0xff4d_0505));
    }

    /// The builder packs a separate occlusion map into the red channel of
    /// the metallic-roughness image, whose texture the occlusion then names;
    /// the load reads that image as the ORM as is. A far stand-in keeps its
    /// depth atlas apart. A second pass has nothing left to pack.
    #[test]
    fn occlusion_maps_pack_into_metallic_roughness_at_build() {
        let glb = occlusion_glb();
        let ready = embed_load_ready_images(&glb, makepad_texcomp::uastc::Quality::Fast, &makepad_texcomp::run_inline).unwrap().expect("occlusion packed");
        assert!(embed_load_ready_images(&ready, makepad_texcomp::uastc::Quality::Fast, &makepad_texcomp::run_inline).unwrap().is_none());
        let doc = makepad_gltf::parse_glb_bytes(&ready).unwrap().document;
        let (materials, textures) = (doc.materials.as_deref().unwrap(), doc.textures.as_deref().unwrap());
        let source = |texture: usize| textures[texture].source.unwrap();
        let metallic_roughness = |m: usize| source(materials[m].pbr_metallic_roughness.as_ref().unwrap().metallic_roughness_texture.as_ref().unwrap().index);
        let occlusion = |m: usize| materials[m].occlusion_texture.as_ref().unwrap();
        assert_eq!((source(occlusion(0).index), occlusion(0).strength), (metallic_roughness(0), Some(0.5)), "the occlusion names the metallic-roughness image");
        assert_eq!((source(occlusion(1).index), metallic_roughness(1)), (5, 4), "a far stand-in keeps its depth atlas apart");
        let packed = image_bytes(&ready, metallic_roughness(0));
        assert!(packed.starts_with(b"\x89PNG"), "four colours stay PNG");
        let pixels = image_buffer(&packed).unwrap();
        assert_eq!((pixels.width, pixels.height), (8, 8));
        for (i, t) in pixels.data.iter().enumerate() {
            assert_eq!(*t, 0xff00_c81e | (OCCLUSION[i % 4] as u32) << 16, "texel {i}: occlusion in red, roughness and metallic kept");
        }
        let model = crate::model::StaticModel::parse_glb(&ready).unwrap();
        let surface = model.pbr.surface.as_deref().unwrap();
        assert_eq!((surface.occlusion_png.as_ref(), surface.occlusion_strength), (None, 0.5));
        assert_eq!(model.pbr.orm_png.as_deref(), Some(&packed[..]));
    }

    /// A GLB not built packs at load (model.rs `gltf_material_orm`): the
    /// ORM carries the occlusion in red and the surface no occlusion image.
    /// A material without an occlusion map reads none (strength 0), as does
    /// a skinned part with no material; a far stand-in keeps its depth atlas.
    #[test]
    fn load_packs_occlusion_into_orm() {
        let glb = occlusion_glb();
        let chunks = makepad_gltf::split_glb(&glb).unwrap();
        let json = crate::skin::JsonParser::parse(chunks.json.as_bytes()).unwrap();
        let resolve = |material: usize, orm_image: usize| {
            let mut surface = crate::model::gltf_material_surface(&json, chunks.bin, material).unwrap();
            let orm = crate::model::gltf_material_orm(&json, chunks.bin, Some(material), Some(orm_image), Some(&mut surface));
            (orm.unwrap(), surface)
        };
        let (orm, surface) = resolve(0, 1);
        assert_eq!((surface.occlusion_png.as_ref(), surface.occlusion_strength), (None, 0.5));
        let pixels = image_buffer(&orm).unwrap();
        assert_eq!((pixels.width, pixels.height), (8, 8));
        assert!(pixels.data.iter().enumerate().all(|(i, t)| *t == 0xff00_c81e | (OCCLUSION[i % 4] as u32) << 16), "occlusion in red, roughness and metallic kept");
        let (orm, surface) = resolve(1, 4);
        assert_eq!(orm, image_bytes(&glb, 4));
        assert_eq!((surface.occlusion_png.as_deref(), surface.occlusion_strength), (Some(&image_bytes(&glb, 5)[..]), 0.5), "a far stand-in keeps its depth atlas");
        let (orm, surface) = resolve(2, 7);
        assert_eq!(orm, image_bytes(&glb, 7));
        assert_eq!((surface.occlusion_png.as_ref(), surface.occlusion_strength), (None, 0.0), "without an occlusion map red is not read");
        let mut part = crate::material_surface::MaterialSurface::default();
        assert!(crate::model::gltf_material_orm(&json, chunks.bin, None, None, Some(&mut part)).is_none());
        assert_eq!(part.occlusion_strength, 0.0, "nor without a material");
    }

    /// The builder swaps each PNG for pre-mipped UASTC in the GLB (KTX2,
    /// KHR_texture_basisu); the model still parses, its images come back as
    /// KTX2 with a content id, and they load as full mip chains close to the
    /// PNG they came from. A second pass changes nothing.
    /// The memo returns exactly what a fresh encode produces, for every
    /// semantic, on a first and on a repeated call.
    #[test]
    fn msdf_base_images_use_data_mips() {
        let document = makepad_gltf::parse_gltf_json(r#"{
            "asset":{"version":"2.0"}, "images":[{"uri":"text.png"}], "textures":[{"source":0}],
            "materials":[{"alphaMode":"MASK","pbrMetallicRoughness":{"baseColorTexture":{"index":0}},
                "extras":{"makepadShading":{"msdf":1}}}]
        }"#).unwrap();
        assert!(matches!(image_semantics(&document).get(&0), Some(PixelSemantic::Data)), "build-time compression must treat RGB and alpha as four distances");
        let mut image = ImageBuffer::default();
        image.width=2; image.height=1; image.data=vec![0x0040_80c0,0xffc0_4000];
        let prepared = PreparedTexture::prepare(image, PixelSemantic::Data);
        assert_eq!(prepared.data[2], 0x8080_6060, "mips neither apply sRGB nor premultiply by badge alpha");
    }

    #[test]
    fn load_ready_memo_matches_a_fresh_encode() {
        let rgba: Vec<u8> = (0..128 * 128).flat_map(|i| [(i % 128 * 2) as u8, (i / 128 * 2) as u8, (i * 7 % 251) as u8, 255]).collect();
        let png = Cx::encode_rgba_as_png(128, 128, &rgba).unwrap();
        for semantic in [PixelSemantic::Color, PixelSemantic::Data, PixelSemantic::Normal, PixelSemantic::MaskedColor] {
            let fresh = load_ready_image(&png, semantic, makepad_texcomp::uastc::Quality::Fast, &makepad_texcomp::run_inline).unwrap();
            assert!(fresh.is_some());
            for _ in 0..2 {
                assert_eq!(load_ready_image_memo(&png, semantic, makepad_texcomp::uastc::Quality::Fast, &makepad_texcomp::run_inline).unwrap(), fresh);
            }
        }
        // Asks of one image while its first encode runs share that encode, and a UI thread never
        // waits for it. The first ask is held inside its encode until the others have asked.
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let rgba: Vec<u8> = (0..128 * 128).flat_map(|i| [(i * 13 % 256) as u8, (i % 128 * 2) as u8, (i / 128 * 2) as u8, 255]).collect();
        let png = Cx::encode_rgba_as_png(128, 128, &rgba).unwrap();
        let quality = makepad_texcomp::uastc::Quality::Fast;
        let fresh = load_ready_image(&png, PixelSemantic::Color, quality, &makepad_texcomp::run_inline).unwrap();
        let (first_calls, other_calls, ui_calls) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
        let gate = std::sync::Mutex::new(());
        let (inside, first_inside) = std::sync::mpsc::channel();
        let (ui_done, ui_result) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let held = gate.lock().unwrap();
            let first = scope.spawn(|| load_ready_image_memo(&png, PixelSemantic::Color, quality, &|n, work: &(dyn Fn(usize) + Sync)| {
                if first_calls.fetch_add(1, SeqCst) == 0 {
                    inside.send(()).unwrap();
                    drop(gate.lock().unwrap());
                }
                makepad_texcomp::run_inline(n, work);
            }));
            first_inside.recv().unwrap();
            let others: Vec<_> = (0..3).map(|_| scope.spawn(|| load_ready_image_memo(&png, PixelSemantic::Color, quality, &|n, work: &(dyn Fn(usize) + Sync)| {
                other_calls.fetch_add(1, SeqCst);
                makepad_texcomp::run_inline(n, work);
            }))).collect();
            scope.spawn(|| {
                makepad_core_util::ui_thread::mark_ui_thread();
                ui_done.send(load_ready_image_memo(&png, PixelSemantic::Color, quality, &|n, work: &(dyn Fn(usize) + Sync)| {
                    ui_calls.fetch_add(1, SeqCst);
                    makepad_texcomp::run_inline(n, work);
                })).unwrap();
            });
            let ui = ui_result.recv_timeout(std::time::Duration::from_secs(60)).expect("a UI thread does not wait for another thread's encode");
            assert_eq!(ui.unwrap(), fresh, "a UI thread's own encode is the fresh encode");
            assert!(ui_calls.load(SeqCst) > 0, "with the first encode still running, the UI thread encodes it itself");
            drop(held);
            assert_eq!(first.join().unwrap().unwrap(), fresh, "the shared encode is the fresh encode");
            for other in others { assert_eq!(other.join().unwrap().unwrap(), fresh, "a waiting ask gets the shared encode"); }
        });
        assert_eq!(other_calls.load(SeqCst), 0, "asks that came while the first encoded did not encode it again");
        assert_eq!(load_ready_image_memo(&png, PixelSemantic::Color, quality, &|_, _: &(dyn Fn(usize) + Sync)| panic!("a remembered image is not encoded")).unwrap(), fresh);
    }

    #[test]
    fn load_ready_images_replace_pngs_and_load_without_decode() {
        // An authored 256..1 chain has nine images but only one texture.
        // The runtime consumes its base image's KTX2 levels, not makepadMips.
        let pngs: Vec<_> = (0..9).map(|level| {
            let size = 256usize >> level;
            let rgba: Vec<u8> = (0..size * size).flat_map(|i|
                [(i % size) as u8, (i / size) as u8, (i * 29 % 251) as u8, 255]).collect();
            Cx::encode_rgba_as_png(size as u32, size as u32, &rgba).unwrap()
        }).collect();
        let mesh = makepad_gltf::write_glb_mesh(&[[0., 0., 0.], [1., 0., 0.], [0., 0., 1.]], &[0, 1, 2]);
        let material = makepad_gltf::GlbPbrMaterial {
            fur: None, shading: None, base_color: [1.; 4], metallic: 0., roughness: 1., normal_scale: 1.,
            occlusion_strength: 1., emissive: [0.; 3], emissive_strength: 1., alpha_mode: "OPAQUE".into(),
            alpha_cutoff: 0.5, double_sided: false,
            base_color_texture: Some(makepad_gltf::GlbPbrTexture { png: pngs[0].clone(), mip_pngs: pngs[1..].to_vec() }),
            metallic_roughness_texture: None, normal_texture: None, occlusion_texture: None, emissive_texture: None,
        };
        let primitives = [makepad_gltf::GlbPbrPrimitive { mesh: 0, primitive: 0, material: 0, colors: Vec::new(), tangents: Vec::new() }];
        let authored = makepad_gltf::augment_glb_pbr(&mesh, &[material.clone()], &primitives).unwrap();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let encode = |n, work: &(dyn Fn(usize) + Sync)| {
            calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            makepad_texcomp::run_inline(n, work);
        };
        let mut timings = Vec::new();
        let ready = embed_load_ready_images_with_timings(&authored, makepad_texcomp::uastc::Quality::Fast,
            &encode, Some(&mut |t| timings.push(t))).unwrap().unwrap();
        // Each opaque base-chain level goes through the executor three times: its RGBA rows, its
        // alpha scan and its encode. The nine retained PNGs are not encoded.
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 27, "three executor dispatches per base-chain level");
        // A second model from the same recipe (another mesh, the same authored chain) takes its
        // base image from the memo: no executor dispatch, the bytes of the encode above.
        let second = makepad_gltf::augment_glb_pbr(&makepad_gltf::write_glb_mesh(&[[0., 0., 0.], [2., 0., 0.], [0., 0., 2.]], &[0, 1, 2]), &[material], &primitives).unwrap();
        assert_ne!(second, authored);
        let second_ready = embed_load_ready_images(&second, makepad_texcomp::uastc::Quality::Fast, &encode).unwrap().unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 27, "an authored chain two models share is encoded once");
        assert_eq!(image_bytes(&second_ready, 0), image_bytes(&ready, 0), "the shared chain's bytes are the encode's");
        assert_eq!(timings.len(), 9);
        assert_eq!((timings[0].width, timings[0].height, timings[0].mip_levels, timings[0].format), (256, 256, 9, "ktx2"));
        for (level, timing) in timings.iter().enumerate().skip(1) {
            assert_eq!((timing.width, timing.height, timing.mip_levels, timing.format), (256 >> level, 256 >> level, 1, "png retained"));
        }
        let parsed = makepad_gltf::parse_glb_bytes(&ready).unwrap();
        let before = makepad_gltf::parse_glb_bytes(&authored).unwrap();
        let extras = |doc: &makepad_gltf::GltfDocument| doc.materials.as_deref().unwrap_or(&[])
            .iter().map(|material| material.extras.clone()).collect::<Vec<_>>();
        assert_eq!(extras(&parsed.document), extras(&before.document), "authoring mip metadata preserved");
        for (index, original) in pngs.iter().enumerate().skip(1) {
            let image = &parsed.document.images_slice()[index];
            assert_eq!(image.mime_type.as_deref(), Some("image/png"));
            let view = &parsed.document.buffer_views.as_ref().unwrap()[image.buffer_view.unwrap()];
            let offset = view.byte_offset.unwrap_or(0);
            assert_eq!(&parsed.bin_chunk.as_ref().unwrap()[offset..offset + view.byte_length], original);
        }
        let model = crate::model::StaticModel::parse_glb(&ready).unwrap();
        let bytes = model.texture_png.as_deref().or_else(|| model.draw_layers.first().and_then(|l| l.texture_png.as_deref())).unwrap();
        let view = makepad_texcomp::basis::UastcView::parse(bytes).unwrap();
        assert_eq!(view.levels.iter().map(|l| (l.0, l.1)).collect::<Vec<_>>(), (0..9).map(|l| (256 >> l, 256 >> l)).collect::<Vec<_>>());
        let texture = texture_from_ktx2(bytes).unwrap().unwrap();
        assert_eq!((texture.width, texture.height, texture.max_level), (256, 256, 8));
        // A mip image reused as any texture source must not be skipped.
        // Include an extension-only source, absent from typed GltfTexture.
        let chunks = makepad_gltf::split_glb(&authored).unwrap();
        use makepad_draw::makepad_micro_serde::{DeJson, SerJson};
        let mut root = makepad_gltf::JsonValue::deserialize_json_lenient(chunks.json).unwrap();
        if let makepad_gltf::JsonValue::Object(fields) = &mut root {
            if let Some(makepad_gltf::JsonValue::Array(textures)) = fields.get_mut("textures") {
                textures.push(makepad_gltf::JsonValue::deserialize_json_lenient(r#"{"source":1,"extensions":{"EXT_texture_webp":{"source":2}}}"#).unwrap());
            }
        }
        let reused = makepad_gltf::assemble_glb(&root.serialize_json(), chunks.bin);
        let reused_doc = makepad_gltf::parse_glb_bytes(&reused).unwrap().document;
        let snapshots = authored_mip_images(&reused, &reused_doc).unwrap();
        assert!(!snapshots.contains(&1) && !snapshots.contains(&2), "core and extension texture sources take priority");
        assert!(snapshots.contains(&3));

        let glb = textured_glb();
        let ready = embed_load_ready_images(&glb, makepad_texcomp::uastc::Quality::Fast, &makepad_texcomp::run_inline).unwrap().expect("PNGs converted");
        assert!(embed_load_ready_images(&ready, makepad_texcomp::uastc::Quality::Fast, &makepad_texcomp::run_inline).unwrap().is_none());
        let doc = makepad_gltf::parse_glb_bytes(&ready).unwrap().document;
        // Only images change: nodes (sockets, movers and their extras),
        // samplers, materials, meshes and accessors are kept as they were.
        let before = makepad_gltf::parse_glb_bytes(&glb).unwrap().document;
        // (Primitive attributes are a hash map: compare them in key order.)
        let shape = |d: &makepad_gltf::GltfDocument| {
            let meshes: Vec<_> = d.meshes_slice().iter().flat_map(|m| m.primitives.iter()
                .map(|p| (p.attributes.iter().collect::<std::collections::BTreeMap<_, _>>(), p.indices, p.material, p.mode))).collect();
            format!("{:?}{:?}{:?}{:?}{meshes:?}", d.nodes, d.samplers, d.materials, d.accessors)
        };
        assert_eq!(shape(&doc), shape(&before));
        assert!(doc.extensions_required.as_deref().unwrap_or(&[]).iter().any(|e| e == "KHR_texture_basisu"));
        // The gradient becomes KTX2; the flat metallic-roughness map is
        // low-colour and stays PNG.
        let mimes: Vec<_> = doc.images_slice().iter().map(|i| i.mime_type.as_deref()).collect();
        assert_eq!(mimes, [Some("image/ktx2"), Some("image/png")]);

        let model = crate::model::StaticModel::parse_glb(&ready).unwrap();
        let bytes = model.texture_png.as_deref().or_else(|| model.draw_layers.first().and_then(|l| l.texture_png.as_deref())).expect("base colour");
        assert!(is_ktx2(bytes));
        assert!(content_id(bytes).is_some());
        let texture = texture_from_ktx2(bytes).unwrap().unwrap();
        assert_eq!((texture.width, texture.height, texture.max_level), (64, 64, 6));
        let reference = PreparedTexture::prepare(crate::renderer::decode_generated_png(&Cx::encode_rgba_as_png(64, 64,
            &(0..64 * 64).flat_map(|i| [(i % 64 * 4) as u8, (i / 64 * 4) as u8, 128, 255]).collect::<Vec<u8>>()).unwrap(), 64, 1 << 20).unwrap(), PixelSemantic::Color);
        assert_eq!(texture.data.len(), reference.data.len());
        let worst = texture.data.iter().zip(reference.data.iter())
            .flat_map(|(a, b)| (0..4).map(move |s| ((a >> (s * 8)) as u8).abs_diff((b >> (s * 8)) as u8)))
            .max().unwrap();
        assert!(worst <= 12, "UASTC round trip within 12 levels, got {worst}");
        // Pixel consumers get level 0 through the PNG entry point.
        let image = crate::renderer::decode_generated_png(bytes, 4096, 1 << 20).unwrap();
        assert_eq!((image.width, image.height), (64, 64));
        // UASTC is 8 bits per texel plus a third for mips, whatever the
        // content (a gradient's PNG is far smaller; a photo's is larger).
        let bound = glb.len() + 2 * (64 * 64 * 4 / 3 + 512);
        assert!(ready.len() <= bound, "GLB {} bytes, bound {bound}", ready.len());
    }

    /// A normal map's load-ready form is BC5 (X, Y): built from the mipped
    /// normals, it uploads as is where BC is sampled and decodes to RGBA
    /// (X, Y, 0) elsewhere, the same texels either way.
    #[test]
    fn normal_maps_are_stored_as_bc5() {
        let _bc5 = crate::material_surface::BC5_NORMAL_MAPS_TEST_LOCK.lock().unwrap();
        let n = 64usize;
        let mut image = ImageBuffer::default();
        image.width = n; image.height = n;
        image.data = (0..n * n).map(|i| {
            let (x, y) = ((i % n) as f32 / n as f32 * 6.283, (i / n) as f32 / n as f32 * 6.283);
            let v = [x.sin() * 0.4, y.cos() * 0.4];
            let z = (1.0 - v[0] * v[0] - v[1] * v[1]).sqrt();
            let b = |c: f32| ((c * 0.5 + 0.5) * 255.0).round() as u32;
            0xff00_0000 | b(v[0]) << 16 | b(v[1]) << 8 | b(z)
        }).collect();
        let prepared = PreparedTexture::prepare(image, PixelSemantic::Normal);
        let ktx = prepared.to_bc5_ktx2(0xabc, &makepad_texcomp::run_inline).unwrap();
        assert!(is_ktx2(&ktx));
        assert_eq!(content_id(&ktx), Some(0xabc));
        crate::material_surface::set_bc5_normal_maps(false);
        let decoded = texture_from_ktx2(&ktx).unwrap().unwrap();
        assert_eq!((decoded.width, decoded.height, decoded.max_level, decoded.hash), (64, 64, 6, 0xabc));
        assert_eq!(decoded.data.len(), prepared.data.len());
        let worst = decoded.data.iter().zip(prepared.data.iter()).flat_map(|(a, b)| [((a >> 16) as u8).abs_diff((b >> 16) as u8), ((a >> 8) as u8).abs_diff((b >> 8) as u8)]).max().unwrap();
        assert!(worst <= 8, "BC5 X/Y within 8 levels of the mipped normals, got {worst}");
        assert!(decoded.data.iter().all(|t| t & 0xff == 0 && t >> 24 == 255), "blue 0, opaque: Z is rebuilt in the shader");
        crate::material_surface::set_bc5_normal_maps(true);
        let blocks = texture_from_ktx2(&ktx).unwrap().unwrap();
        crate::material_surface::set_bc5_normal_maps(false);
        let (format, bytes) = blocks.compressed.as_ref().expect("uploaded as BC5");
        assert_eq!(*format, crate::material_surface::GpuCompressedFormat::Bc5);
        let chain: usize = (0..=6).map(|l| makepad_texcomp::rgtc::encoded_len(64 >> l, 64 >> l, 2)).sum();
        assert_eq!((bytes.len(), blocks.bytes()), (chain, chain));
        assert!(blocks.data.is_empty());
        // Pixel consumers get level 0 decoded.
        let level0 = image_from_ktx2(&ktx).unwrap().unwrap();
        assert_eq!(&level0.data[..], &decoded.data[..64 * 64]);
    }

    /// Pixel art stays PNG: a flat or palettized image, and any image a
    /// texture magnifies with NEAREST.
    #[test]
    fn pixel_art_images_stay_png() {
        // Two flat colours (well under 256): the colour map stays PNG, so
        // nothing is left to convert at all.
        let flat = Cx::encode_rgba_as_png(64, 64, &[10, 20, 30, 255].repeat(64 * 64)).unwrap();
        let glb = makepad_gltf::write_glb_mesh_textured(&makepad_gltf::GlbTexturedMesh {
            positions: &[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]], normals: None,
            uvs: &[[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]], indices: &[0, 1, 2],
            base_color_png: &flat, metallic_roughness_png: Some(&flat), double_sided: false, colors: None,
        });
        assert!(embed_load_ready_images(&glb, makepad_texcomp::uastc::Quality::Fast, &makepad_texcomp::run_inline).unwrap().is_none());
        // A rich image magnified NEAREST stays PNG too.
        let rich = textured_glb();
        let mut nearest = rich.clone();
        let (from, to) = (b"\"magFilter\":9729", b"\"magFilter\":9728");
        let at = nearest.windows(from.len()).position(|w| w == from).expect("fixture has a sampler to switch");
        nearest[at..at + to.len()].copy_from_slice(to);
        assert!(embed_load_ready_images(&nearest, makepad_texcomp::uastc::Quality::Fast, &makepad_texcomp::run_inline).unwrap().is_none());
        // A generated two-colour pattern (a blend between two colours: at
        // most 256 distinct values) is smooth art and goes to Basis.
        let blend: Vec<u8> = (0..64 * 64).flat_map(|i| { let t = ((i % 64) * 4 + (i / 64)) as u32 % 256; [(40 + t * 150 / 255) as u8, (30 + t * 60 / 255) as u8, (20 + t * 30 / 255) as u8, 255] }).collect();
        let png = Cx::encode_rgba_as_png(64, 64, &blend).unwrap();
        let glb = makepad_gltf::write_glb_mesh_textured(&makepad_gltf::GlbTexturedMesh {
            positions: &[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]], normals: None,
            uvs: &[[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]], indices: &[0, 1, 2],
            base_color_png: &png, metallic_roughness_png: None, double_sided: false, colors: None,
        });
        let ready = embed_load_ready_images(&glb, makepad_texcomp::uastc::Quality::Fast, &makepad_texcomp::run_inline).unwrap().expect("pattern converted");
        let doc = makepad_gltf::parse_glb_bytes(&ready).unwrap().document;
        assert_eq!(doc.images_slice()[0].mime_type.as_deref(), Some("image/ktx2"));
    }
}
