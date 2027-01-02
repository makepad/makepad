//! FramePacket encoding; no draw-list traversal. All passes in a frame share one command
//! buffer, and every resource bound by it is retained until its submission fence signals.

use super::device::error;
use super::pipeline::{PassKey, Pipeline, RenderPass, ABSENT};
use super::prof::{self, BatchProf, ProfPass};
use super::resources::{Buffer, Image};
use super::sets::{BufferBinding, ImageBinding};
use super::submit::{Batch, Placed, Ticket};
use super::{window_row, Texture, Vulkan};
use crate::backend::exec::{self, LentState};
use crate::backend::log_enabled;
use crate::buffers::{id_at, pair_at, pass_colors, read_ids, read_pairs, read_rects, read_samplers, CmdView};
use crate::gpu_prof::{self, ShaderFacts, SplitRuns};
use crate::ledger::{Kind, Pool};
use crate::session::{LentRef, Session, TextureObj, HOST};
use crate::types::*;
use makepad_gpu_trace::kind as pass_kind;
use makepad_vulkan::vk;
use smallvec::SmallVec;
use std::sync::{Arc, Weak};

relax_api::option_layouts! {
    (Id, u32),
}

/// The most views a framebuffer names: every colour attachment and the depth, each with its
/// multisampled image, and a density map.
const MAX_FB_VIEWS: usize = 2 * (MAX_COLOR_ATTACHMENTS + 1) + 1;

/// A cached framebuffer's key: the render pass, the attachment views in order (null past the
/// last), the size.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct FbKey { pass: vk::RenderPass, views: [vk::ImageView; MAX_FB_VIEWS], size: [u32; 2] }

impl FbKey {
    fn new(pass: vk::RenderPass, attachments: &[vk::ImageView], size: [u32; 2]) -> Self {
        let mut views = [vk::ImageView::null(); MAX_FB_VIEWS];
        views[..attachments.len()].copy_from_slice(attachments);
        Self { pass, views, size }
    }
}

/// A framebuffer kept across frames, with the images whose views it names and when it was last
/// used. The cache never keeps an image alive: a pool's free image (a badge layer's, a scanout
/// copy) is one nothing else holds, and a dropped target's memory goes back at once.
pub(super) struct Fb { pub raw: vk::Framebuffer, images: Vec<Weak<Image>>, used: u64 }

impl Fb {
    /// Unused for `FB_IDLE_NS`.
    pub(super) fn idle(&self, now: u64) -> bool { now.saturating_sub(self.used) > FB_IDLE_NS }
    /// An image it names is gone: its views are destroyed, and a new image may get the same
    /// handles, so the framebuffer is never used again.
    pub(super) fn stale(&self) -> bool { self.images.iter().any(|image| image.strong_count() == 0) }
}
/// How long an unused framebuffer stays cached. Nothing else bounds the cache: it holds what the
/// frames of the last seconds used, and a count cap under a frame's passes (a 3D view's shadow,
/// AO and bloom chains are dozens) made every frame make its framebuffers again.
const FB_IDLE_NS: u64 = 3_000_000_000;

/// A badge layer's composed images (`Vulkan::badged`): the free and held ones of the window's
/// size, and the newest (what a snapshot of the window reads).
#[derive(Default)]
pub(super) struct Badged {
    pool: Vec<Arc<Image>>,
    last: Option<Arc<Image>>,
}

/// What the pass's earlier draws resolved (`prepare_with`), for the next: consecutive draws of
/// one shader (a part's mesh chunks, a page's text) name the same pipeline, vertex and index
/// buffers and textures, and one that does takes them from here instead of looking each up (and
/// checking its lent state, sampling layout and ledger row) again. Reset at every pass
/// (`encode_pass`): the attachments and the views are the pass's.
#[derive(Default)]
pub(super) struct DrawMemo {
    pipeline: Option<PipelineMemo>,
    vb: Option<(Id, Arc<Buffer>)>,
    ib: Option<(Id, Arc<Buffer>)>,
    /// the instance buffer: a run of draws from one slab looks it up, holds it and touches it once
    inst: Option<(Id, Arc<Buffer>)>,
    images: ImageMemo,
    /// the images the pass's draws store to, in the GENERAL layout until the pass ends
    stored: Vec<Arc<Image>>,
}

impl DrawMemo {
    /// Forgets what the last pass resolved and keeps the vectors' storage.
    fn reset(&mut self) {
        let Self { pipeline, vb, ib, inst, images, stored } = self;
        (*pipeline, *vb, *ib, *inst) = (None, None, None, None);
        images.held = false;
        stored.clear();
    }
}

/// Vectors one pass fills and the next takes over (`Vulkan::encode_pass`), so a frame allocates
/// none of them again.
#[derive(Default)]
pub(super) struct FrameScratch {
    /// the pass's views (`exec::pass_views_into`) and each one's pass block in the arena
    views: Vec<exec::PassView>,
    view_at: Vec<u32>,
    /// the draws to encode, by their place in the pass
    prepared: Vec<(usize, Prepared)>,
    /// a partial repaint's rects, and those of them to clear
    damage: Vec<vk::Rect2D>,
    clears: Vec<vk::ClearRect>,
    /// one draw's scissors, by view, and its push constants
    scissors: Vec<(usize, vk::Rect2D)>,
    push: Vec<u8>,
}

impl FrameScratch {
    fn clear(&mut self) {
        let Self { views, view_at, prepared, damage, clears, scissors, push } = self;
        views.clear(); view_at.clear(); prepared.clear(); damage.clear(); clears.clear(); scissors.clear(); push.clear();
    }
}

/// A draw's pipeline id, flags and render pass, and the pipeline variant they named.
struct PipelineMemo { key: (Id, u32, vk::RenderPass), pipeline: Arc<Pipeline> }

/// A draw's program, pick mode, texture ids and levels and pick-twin ids (as the arena holds them), and the
/// image descriptors they gave: the textures', the depth fallback's and the samplers'.
#[derive(Default)]
struct ImageMemo {
    /// a draw of this pass filled it
    held: bool,
    program: usize,
    pick: bool,
    pick_mask: u32,
    tex: Vec<u8>,
    levels: Vec<u8>,
    pick_tex: Vec<u8>,
    images: Vec<ImageBinding>,
}

/// A colour attachment's clear value: integer formats carry their values' bits (`ColorSlot::clear`).
fn clear_color(f: u32, c: [f32; 4]) -> vk::ClearColorValue {
    if format::is_sint(f) {
        vk::ClearColorValue { int32: c.map(|v| v.to_bits() as i32) }
    } else if format::is_integer(f) {
        vk::ClearColorValue { uint32: c.map(f32::to_bits) }
    } else {
        vk::ClearColorValue { float32: c }
    }
}

/// The bytes of an id range of the arena (see [`id_at`]).
fn id_bytes(arena: &[u8], r: Range) -> &[u8] {
    let (a, b) = (r.off as usize * 8, (r.off as usize).saturating_add(r.len as usize).saturating_mul(8));
    arena.get(a..b).unwrap_or(&[])
}

/// What the encoder last bound in the open render pass (`encode_pass`).
#[derive(Default)]
struct Bound {
    pipeline: vk::Pipeline,
    vertex: vk::Buffer,
    index: (vk::Buffer, vk::IndexType),
    scissor: Option<(i32, i32, u32, u32)>,
    /// the view (`Pass::view_rects`) whose rect the viewport is, None: the pass's viewport
    view: Option<usize>,
    viewport_overridden: bool,
}

struct Prepared {
    pipeline: Arc<Pipeline>,
    vertex: Option<Arc<Buffer>>,
    index: Option<Arc<Buffer>>,
    descriptors: vk::DescriptorSet,
    /// the dynamic offsets of the set's arena bindings, in binding order (`Program::dynamic`)
    offsets: [u32; MAX_DYNAMIC],
    /// where among `offsets` the pass block's is (a view of the pass binds its own block there)
    pass_offset: Option<usize>,
    first_instance: u32,
    ext: Option<DrawExt>,
}
impl Prepared {
    /// The occlusion query the draw counts into: its set and index.
    fn query(&self) -> Option<(Id, u32)> {
        self.ext.filter(|e| e.flags & draw_ext_flags::HAS_OCCLUSION_QUERY != 0).map(|e| (e.occlusion_set, e.occlusion_query))
    }
}

#[derive(Default)]
struct PickDraws {
    issued: usize,
    absent: usize,
    unpainted: usize,
    pipelines: usize,
}

/// The arena-fed bindings a program can have: five uniform blocks, the pick block, the instances.
const MAX_DYNAMIC: usize = 8;

/// Record an arena binding's offset at its place among the program's dynamic bindings.
fn dynamic_offset(p: &super::pipeline::Program, offsets: &mut [u32; MAX_DYNAMIC], slot: u32, offset: u64) -> Result<(), String> {
    let i = p.dynamic.iter().position(|b| *b == slot).filter(|i| *i < MAX_DYNAMIC).ok_or("arena binding missing from the dynamic set")?;
    offsets[i] = u32::try_from(offset).map_err(|_| "arena offset exceeds 32 bits")?;
    Ok(())
}

#[derive(Clone, Copy)]
struct PacketUniforms<'a> {
    stream: &'a [u8],
    placed: Placed,
    align: u32,
}

/// A pass's view count: 2 for a multiview pass (`Pass::views`), else 1.
pub(super) fn pass_views(pass: &Pass) -> u8 { if pass.views >= 2 { 2 } else { 1 } }

/// A pass's samples per pixel (`Pass::samples`): 2, 4 or 8 when the device has that count
/// (`supported`: `Device::msaa`), else 1.
pub(super) fn pass_samples(pass: &Pass, supported: u32) -> u8 {
    let n = pass.samples;
    if matches!(n, 2 | 4 | 8) && supported & n != 0 { n as u8 } else { 1 }
}

pub(super) fn slice(range: Range, len: usize) -> Option<std::ops::Range<usize>> {
    let start = range.off as usize;
    start.checked_add(range.len as usize).filter(|end| *end <= len).map(|end| start..end)
}

/// Encodes a copy into `batch`; while the batch encodes a recorded frame, it is timed as the
/// frame's encoder `name` (`w` x `h` texels, `bytes` read and written).
fn timed_copy(batch: &mut Batch, name: &str, w: u32, h: u32, bytes: u64, encode: impl FnOnce(&mut Batch)) {
    let Some(key) = batch.prof.as_ref().map(|p| p.key) else { return encode(batch) };
    let q = batch.prof.as_mut().and_then(|p| p.reserve(1));
    if let Some(q) = q { batch.stamp(q); }
    encode(batch);
    if let Some(q) = q { batch.stamp(q + 1); }
    let pass = gpu_prof::with_frame(key, |b| {
        let pass = b.pass(name, pass_kind::BLIT, w, h, "", bytes);
        if q.is_some() { b.expect(1) } else { b.untimed(1) }
        pass
    });
    if let (Some(pass), Some(p)) = (pass.filter(|_| q.is_some()), batch.prof.as_mut()) {
        p.passes.push(ProfPass { pass, query: q, split: None });
    }
}

/// Free scanout copies kept for the next frames (the shell holds the ones it shows).
const SCANOUT_SPARES: usize = 2;

/// Keep `chosen`, every image something else still holds, and at most `spares` free ones.
fn trim_spares<T>(pool: &mut Vec<Arc<T>>, chosen: &Arc<T>, spares: usize) {
    let mut free = 0;
    pool.retain(|image| {
        if Arc::ptr_eq(image, chosen) || Arc::strong_count(image) > 1 {
            return true;
        }
        free += 1;
        free <= spares
    });
}

#[cfg(test)]
mod pass_memory_tests {
    use super::*;

    /// A framebuffer is found again by its views, their order and its size.
    #[test]
    fn a_framebuffer_key_tells_views_and_sizes_apart() {
        let views = |ids: &[u64]| ids.iter().map(|id| vk::ImageView::from_raw(*id)).collect::<Vec<_>>();
        let key = |ids: &[u64], size| FbKey::new(vk::RenderPass::from_raw(1), &views(ids), size);
        assert!(key(&[1, 2], [8, 8]) == key(&[1, 2], [8, 8]));
        for other in [key(&[2, 1], [8, 8]), key(&[1], [8, 8]), key(&[1, 2, 3], [8, 8]), key(&[1, 2], [8, 9])] {
            assert!(other != key(&[1, 2], [8, 8]));
        }
        key(&[7; MAX_FB_VIEWS], [1, 1]);
    }

    /// The next pass takes over the memo's storage and nothing of what it held.
    #[test]
    fn a_reset_memo_keeps_its_storage_and_holds_nothing() {
        let mut memo = DrawMemo::default();
        memo.images = ImageMemo { held: true, tex: vec![1; 64], levels: vec![2; 64], pick_tex: vec![3; 64], images: Vec::with_capacity(8), ..Default::default() };
        memo.stored.reserve(4);
        let storage = |m: &DrawMemo| [m.images.tex.as_ptr() as usize, m.images.levels.as_ptr() as usize, m.images.pick_tex.as_ptr() as usize,
            m.images.images.as_ptr() as usize, m.stored.as_ptr() as usize];
        let before = storage(&memo);
        memo.reset();
        assert_eq!(storage(&memo), before);
        assert!(!memo.images.held && memo.stored.is_empty());
        assert!(memo.pipeline.is_none() && memo.vb.is_none() && memo.ib.is_none() && memo.inst.is_none());
    }
}

#[cfg(test)]
mod scanout_tests {
    use super::*;

    /// A burst that grew the scanout pool shrinks back to what is in use plus the spares.
    #[test]
    fn a_grown_scanout_pool_gives_its_free_images_back() {
        let mut pool: Vec<Arc<u32>> = (0..70).map(Arc::new).collect();
        let held: Vec<Arc<u32>> = pool[10..13].to_vec(); // the shell still shows these
        let chosen = pool[0].clone();
        trim_spares(&mut pool, &chosen, 2);
        assert_eq!(pool.len(), 1 + held.len() + 2, "chosen + held + 2 spares");
        assert!(pool.iter().any(|p| Arc::ptr_eq(p, &chosen)));
        assert!(held.iter().all(|h| pool.iter().any(|p| Arc::ptr_eq(p, h))));
    }
}

impl Vulkan {
    fn zero_uniform_buffer(&mut self) -> Result<Arc<Buffer>, String> {
        if let Some(buf) = &self.zero_uniforms { return Ok(buf.clone()); }
        let size = 65_536u64.min(u64::from(self.dev.properties.limits.max_uniform_buffer_range)).max(16_384);
        let buf = Buffer::scratch(self.dev.clone(), Pool::Fallback, size, vk::BufferUsageFlags::UNIFORM_BUFFER)?;
        buf.zero(0)?;
        self.zero_uniforms = Some(buf.clone());
        Ok(buf)
    }

    fn offscreen(&mut self, s: &mut Session, target: Id, size: [u32; 2], now: u64) -> Result<Arc<Image>, String> {
        self.offscreen_layers(s, target, size, 1, now)
    }

    /// `offscreen` with `layers` array layers (a multiview window: one per view).
    fn offscreen_layers(&mut self, s: &mut Session, target: Id, size: [u32; 2], layers: u32, now: u64) -> Result<Arc<Image>, String> {
        let (sid, id) = self.window_key(s.id, target);
        if let Some(t) = self.win.get(sid, id.index).filter(|t| t.gen == id.gen && [t.image.desc.w, t.image.desc.h] == size && t.image.desc.depth == layers) {
            if sid == s.id { s.ledger.touch(Kind::Window, id.index, id.gen, s.frame, now); }
            return Ok(t.image.clone());
        }
        let image = Image::new(self.dev.clone(), TextureObj { format: self.windows.source.window_format(sid, id), w: size[0], h: size[1], depth: layers, mips: 1,
            usage: usage::RENDER_TARGET | usage::SAMPLED, bytes: 0, imported: false, uploaded: 0, lent: None })?;
        // The host row is reconciled in step; a borrower never owns this allocation.
        if sid == s.id { s.ledger.add(window_row(id, &image, now, s.frame)); }
        self.win.insert(sid, id.index, Texture { gen: id.gen, image: image.clone(), painted: 0 });
        Ok(image)
    }

    /// A copy of `source` into `image` (their common area); `image` is left as a copy's source.
    /// `name`: the copy as the GPU profiler times it.
    fn copy_image(&self, name: &str, source: &Arc<Image>, image: &Arc<Image>, batch: &mut Batch) {
        let (w, h) = (source.desc.w.min(image.desc.w), source.desc.h.min(image.desc.h));
        timed_copy(batch, name, w, h, w as u64 * h as u64 * format::texel_bytes(image.desc.format) * 2, |batch| {
            source.transition(batch.cb, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
            image.transition(batch.cb, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
            // every common layer (a multiview frame's views)
            let layers = vk::ImageSubresourceLayers::default().aspect_mask(source.aspect).layer_count(source.desc.depth.min(image.desc.depth));
            let copy = vk::ImageCopy::default().src_subresource(layers).dst_subresource(layers).extent(vk::Extent3D { width: w, height: h, depth: 1 });
            unsafe { self.dev.raw.cmd_copy_image(batch.cb, source.image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                image.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[copy]); }
            image.transition(batch.cb, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
            source.transition(batch.cb, source.sampled_layout());
            batch.images.extend([source.clone(), image.clone()]);
        });
    }

    /// MAKEPAD_FRAME_STAMP=1 (lane WMSYNC): each frame this process hands to a host compositor (a WM
    /// tile) carries its frame number, 16 bits of 8x8 px blocks, red = 1 and blue = 0, on rows 4..12
    /// of the frame from x 48 (bit 0 leftmost) and on rows 4..12 from its bottom ending 48 px left of
    /// its right edge (bit 0 rightmost): the frame_probe layout, for any app. The copies are the last
    /// writes of the frame, so a picture whose two stamps differ was torn or composited before the
    /// frame completed; a stamp shows which frame a grab or a capture holds
    #[cfg(target_os = "linux")]
    fn stamp_frame(&mut self, image: &Arc<Image>, frame: u64, batch: &mut Batch) {
        let [w, h] = [self.window_px[0].min(image.desc.w), self.window_px[1].min(image.desc.h)];
        if w < 2 * 48 + 128 || h < 32 { return; }
        if self.stamp.is_none() {
            let block = |dev: &Arc<super::device::Device>| Image::new(dev.clone(), TextureObj { format: format::BGRA8, w: 8, h: 8, depth: 1, mips: 1,
                usage: usage::RENDER_TARGET | usage::SAMPLED, bytes: 0, imported: false, uploaded: 0, lent: None }).map(|i| i.in_pool(Pool::WindowCopies));
            match (block(&self.dev), block(&self.dev)) {
                (Ok(red), Ok(blue)) => self.stamp = Some([blue, red]),
                (Err(e), _) | (_, Err(e)) => { eprintln!("[hal-vulkan] frame stamp: {e}"); return; }
            }
        }
        let blocks = self.stamp.clone().unwrap();
        let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
        let layers = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
        unsafe {
            // BGRA8: blue, then red
            for (block, color) in blocks.iter().zip([[0.0, 0.0, 1.0, 1.0], [1.0, 0.0, 0.0, 1.0f32]]) {
                block.transition(batch.cb, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
                self.dev.raw.cmd_clear_color_image(batch.cb, block.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &vk::ClearColorValue { float32: color }, &[range]);
                block.transition(batch.cb, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
            }
            image.transition(batch.cb, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
            for bit in 0..16u32 {
                let block = &blocks[((frame >> bit) & 1) as usize];
                for (x, y) in [(48 + 8 * bit, 4), (w - 1 - 48 - 8 * bit - 7, h - 12)] {
                    let copy = vk::ImageCopy::default().src_subresource(layers).dst_subresource(layers)
                        .dst_offset(vk::Offset3D { x: x as i32, y: y as i32, z: 0 }).extent(vk::Extent3D { width: 8, height: 8, depth: 1 });
                    self.dev.raw.cmd_copy_image(batch.cb, block.image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        image.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[copy]);
                }
            }
            image.transition(batch.cb, image.sampled_layout());
        }
        batch.images.extend(blocks);
        batch.images.push(image.clone());
    }

    /// The image a badge layer frame of host window `key` draws into: a free composed image of
    /// the frame's own size (`size`: the window's, as the frame draws it; one a presentation or a
    /// snapshot still holds is not reused) over a copy of the window's retained image where both
    /// have pixels, cleared past its edge, as Metal composes. The retained image has the size of
    /// the window's last frame: composed at that size, a layer frame after a resize kept the old
    /// size until the app drew at the new one (the start screen over an app still starting: a
    /// makepad WM refused its frames, or showed them in a corner). `None`: nothing rendered yet.
    /// `covered`: an opaque panel or window layer covers the frame, which may be older than the
    /// one last shown.
    fn begin_compose(&mut self, key: (u32, Id), covered: bool, size: Option<[u32; 2]>, batch: &mut Batch) -> Option<Arc<Image>> {
        // the retained image is an older frame than the one last shown (the newest went straight
        // to the shell's target): nothing to compose over until the app's next frame lands in it
        if !covered && self.direct.stale((HOST, key.1.index)) { return None; }
        let base = self.win.get(key.0, key.1.index).filter(|t| t.gen == key.1.gen)?.image.clone();
        let [w, h] = size.unwrap_or([base.desc.w, base.desc.h]);
        let badged = self.badged.get_mut(&key.1.index)?;
        badged.last = None;
        badged.pool.retain(|i| [i.desc.w, i.desc.h] == [w, h]);
        let image = match badged.pool.iter().find(|i| Arc::strong_count(i) == 1) {
            Some(i) => i.clone(),
            None => {
                let image = Image::new(self.dev.clone(), TextureObj { format: format::BGRA8, w, h,
                    depth: 1, mips: 1, usage: usage::RENDER_TARGET | usage::SAMPLED, bytes: 0, imported: false, uploaded: 0, lent: None })
                    .map_err(|e| eprintln!("[hal-vulkan] badge layer image: {e}")).ok()?.in_pool(Pool::WindowCopies);
                badged.pool.push(image.clone());
                image
            }
        };
        trim_spares(&mut badged.pool, &image, SCANOUT_SPARES);
        badged.last = Some(image.clone());
        if w > base.desc.w || h > base.desc.h {
            let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
            image.transition(batch.cb, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
            unsafe { self.dev.raw.cmd_clear_color_image(batch.cb, image.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &vk::ClearColorValue { float32: [0.0; 4] }, &[range]); }
        }
        self.copy_image("badge layer copy", &base, &image, batch);
        Some(image)
    }

    /// The retained image of host window `window` (at `size`) takes back the newest frame, which
    /// went straight to the shell's own target while no badge layer was on: a panel or window
    /// layer that comes on mid-run (a parked app, a UI wait) composes over it and starts from it.
    /// The shell's host copies each frame out on arrival and gives the image back; until then
    /// (false) nothing renders into it either. Taken at the latest when the shell hands that
    /// image out again, before session 0's frame lands in it.
    /// (A take-back that fails, the retained image not made, leaves the frame where it is.)
    fn take_back(&mut self, s: &mut Session, window: Id, size: [u32; 2], batch: &mut Batch, now: u64) -> bool {
        let Some((direct, _)) = self.direct.newest((HOST, window)) else { return true };
        if batch.may_read(&direct).is_err() { return false }
        match self.offscreen(s, window, size, now) {
            Ok(retained) if retained.desc.format == direct.desc.format => {
                self.copy_image("window take-back copy", &direct, &retained, batch);
                self.direct.take((HOST, window.index));
            }
            Ok(_) => eprintln!("[hal-vulkan] window take-back: the shell's target and the window image differ in format"),
            Err(e) => eprintln!("[hal-vulkan] window take-back: {e}"),
        }
        true
    }

    /// A composed window layer's texture `layer` takes the borrower's newest frame of host window
    /// `window` (`Gpu::layer_copy`): the retained image, after it took back a frame that went to
    /// the shell's own target before the layer came on. False while the shell has that frame.
    pub(super) fn copy_into_layer(&mut self, s: &mut Session, window: Id, layer: Id, now: u64) -> bool {
        let Some(image) = self.resolve(s, layer) else { return true };
        // (no command buffer now: again at the next frame)
        if self.ensure_batch().is_err() { return false }
        let mut batch = self.batch.take().expect("batch");
        let taken = self.take_back(s, window, [image.desc.w, image.desc.h], &mut batch, now);
        // (a failed take-back: still the shell's target, which the shell has given back)
        let source = if !taken { None } else if self.direct.stale((HOST, window.index)) {
            self.direct.newest((HOST, window)).map(|(image, _)| image)
        } else {
            self.win.get(HOST, window.index).filter(|t| t.gen == window.gen).map(|t| t.image.clone())
        };
        if let Some(source) = source.filter(|i| i.desc.format == image.desc.format && !Arc::ptr_eq(i, &image)) {
            self.copy_image("window layer copy", &source, &image, &mut batch);
            image.transition(batch.cb, image.sampled_layout());
        }
        self.batch = Some(batch);
        taken
    }

    /// The shell gets an immutable complete image. Window readback and later render passes
    /// keep using the ordinary window target, so their layout changes cannot race scanout.
    fn scanout_image(&mut self, key: (u32, Id), source: &Arc<Image>, batch: &mut Batch) -> Result<Arc<Image>, String> {
        let pool = self.scanout_images.entry(key).or_default();
        pool.retain(|image| image.desc.w == source.desc.w && image.desc.h == source.desc.h && image.desc.depth == source.desc.depth);
        let image = if let Some(image) = pool.iter().find(|image| Arc::strong_count(image) == 1) {
            image.clone()
        } else {
            let image = Image::new(self.dev.clone(), TextureObj { format: format::BGRA8, w: source.desc.w, h: source.desc.h,
                depth: source.desc.depth, mips: 1, usage: usage::RENDER_TARGET | usage::SAMPLED, bytes: 0, imported: false, uploaded: 0, lent: None })?;
            pool.push(image.clone()); image
        };
        // An output that held its frames a while (a mode change, a slow flip) grew the pool;
        // the images it gave back are let go again, a few spares kept. Before, the pool only
        // grew: a Linux node's WM held 70 desktop-sized copies (3.9 GB).
        trim_spares(pool, &image, SCANOUT_SPARES);
        self.copy_image("scanout copy", source, &image, batch);
        Ok(image)
    }

    /// What a snapshot or copy of `window` reads: its newest frame's size (a hosted window's
    /// shared image is larger), else the whole window image.
    pub(super) fn window_rect(&self, sid: u32, window: Id, image: Option<&Arc<Image>>) -> [u32; 4] {
        let Some(image) = image else { return [0; 4]; };
        // An embedded or badged window can select a different image for this same key.
        let [w, h] = self.direct.newest(self.window_key(sid, window))
            .filter(|(direct, _)| Arc::ptr_eq(direct, image))
            .map(|(_, size)| size)
            .or_else(|| self.hosted_sizes.get(&(sid, window.index)).copied())
            .unwrap_or([image.desc.w, image.desc.h]);
        [0, 0, w.min(image.desc.w), h.min(image.desc.h)]
    }

    /// A window with a badge layer reads as it was last presented: with the layer.
    pub(super) fn window_image(&mut self, s: &mut Session, id: Id) -> Option<Arc<Image>> {
        self.window_image_for(HOST, s, id)
    }

    pub(super) fn window_image_for(&mut self, viewer: u32, s: &mut Session, id: Id) -> Option<Arc<Image>> {
        if let Some(em) = s.windows.get(s.id, id).ok().and_then(|w| w.val.embedded) { return self.resolve(s, em.tex); }
        let (sid, id) = self.window_key(s.id, id);
        if let Some(last) = self.badged.get(&id.index).filter(|_| sid == HOST && viewer == HOST).and_then(|b| b.last.clone()) { return Some(last); }
        // the newest frame went straight to the shell's target: a read of this frame takes it from there
        if let Some((image, _)) = self.direct.newest((sid, id)) { return Some(image); }
        self.win.get(sid, id.index).filter(|t| t.gen == id.gen).map(|t| t.image.clone())
    }

    fn fallback_image(&mut self, shape: u32, batch: &mut Batch) -> Result<Arc<Image>, String> {
        if let Some(image) = self.fallback.get(&shape) { return Ok(image.clone()); }
        let fmt = if matches!(shape, 3 | 4) { format::DEPTH32F } else if shape == 5 { format::R32UINT } else { format::RGBA8 };
        let desc = TextureObj { format: fmt, w: 1, h: 1, depth: if shape == 1 { 6 } else if matches!(shape, 2 | 4) { 2 } else { 1 },
            mips: 1, usage: usage::SAMPLED, bytes: 0, imported: false, uploaded: 0, lent: None };
        let image = Image::new(self.dev.clone(), desc)?.in_pool(Pool::Fallback);
        batch.images.push(image.clone());
        image.transition(batch.cb, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        let range = vk::ImageSubresourceRange::default().aspect_mask(image.aspect).level_count(1).layer_count(image.desc.depth);
        unsafe {
            if format::is_depth(fmt) { self.dev.raw.cmd_clear_depth_stencil_image(batch.cb, image.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 }, &[range]); }
            else {
                let staging = batch.put(&vec![0; image.desc.depth as usize * 4])?;
                let copy = vk::BufferImageCopy::default().buffer_offset(staging.at)
                    .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(image.desc.depth))
                    .image_extent(vk::Extent3D { width: 1, height: 1, depth: 1 });
                self.dev.raw.cmd_copy_buffer_to_image(batch.cb, staging.buffer, image.image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[copy]);
            }
        }
        image.transition(batch.cb, image.sampled_layout());
        self.fallback.insert(shape, image.clone()); Ok(image)
    }

    pub(super) fn encode_frame(&mut self, s: &mut Session, sid: u32, target: Id, kind: u32, packet: u32, view: &CmdView, now: u64) -> Option<exec::SubmittedFrame> {
        #[cfg(target_os = "android")]
        let mut native_frame = self.native_layers.frame.take();
        #[cfg(target_os = "android")]
        let layers = if kind & !target::FLAGS == target::WINDOW {
            self.xr_layers.get_mut(&(sid, target)).and_then(|state| state.pending.take())
        } else { None };
        #[cfg(target_os = "android")]
        let composited = native_frame.as_ref().is_some_and(|f| f.composited);
        #[cfg(not(target_os = "android"))]
        let composited = false;
        // a lost device draws nothing until it is replaced; the sessions heard DeviceLost once
        // (`Vulkan::recover`) and wait for DeviceReset
        if self.dev.lost.load(std::sync::atomic::Ordering::Acquire) { return None; }
        let pick = kind & target::PICK != 0;
        let packet = view.frames.get(packet as usize);
        let pr = packet.and_then(|p| slice(p.passes, view.passes.len()));
        let paint_attachments = |s: &Session, pass: &Pass| {
            let sampled_depth = Some(pass.depth).filter(|id| {
                !id.is_none() && s.textures.get(sid, *id).is_ok_and(|t| t.val.usage & usage::SAMPLED != 0)
            });
            pass_colors(view.arena, pass).into_iter().map(|c| c.id).filter(|id| !id.is_none()).chain(sampled_depth)
        };
        // A dropped frame still declares which pictures a draw pass is meant to paint.
        if !pick {
            if let Some(p) = packet {
                for pass in view.passes.iter().skip(p.passes.off as usize).take(p.passes.len as usize) {
                    if pass.kind == crate::types::pass_kind::DRAW {
                        self.pass_targets.extend(paint_attachments(s, pass).map(|id| (sid, id)));
                    }
                }
            }
            if pr.is_none() && kind & !target::FLAGS == target::TEXTURE && !target.is_none() {
                self.pass_targets.insert((sid, target));
            }
        }
        let Some(packet) = packet else { s.bad(); return None };
        let (Some(pr), Some(dr)) = (pr, slice(packet.draws, view.draws.len())) else { s.bad(); return None };
        if view.passes[pr.clone()].iter().any(|p| slice(p.draws, view.draws.len()).is_none_or(|r| r.start < dr.start || r.end > dr.end)) { s.bad(); return None; }
        let Some(stream) = exec::packet_uniforms(view, packet) else { s.bad(); return None };
        let align = self.info.effective_uniform_align();
        let pick_align = self.dev.properties.limits.min_storage_buffer_offset_alignment.max(u64::from(align));
        let encodes = if damage_check() { 2 } else { 1 };
        let Some(padded) = stream.len().checked_next_multiple_of(align as usize) else { s.bad(); return None };
        let reserve = padded as u64 + dr.len() as u64 * pick_align * encodes;
        // a recorded frame times its passes: its batch's timestamp pool is sized for them
        let prof_key = gpu_prof::current(sid);
        let prof_queries = prof_key.map_or(2, |k| prof::queries_for(k, pr.len(), dr.len()));
        let timed_dispatches = view.passes[pr.clone()].iter().filter(|p| p.kind == crate::types::pass_kind::COMPUTE)
            .flat_map(|p| crate::compute::records::<Dispatch>(view.arena, p.dispatches).unwrap_or_default()).filter(|d| d.timer != 0).count() as u32;
        let queries = prof_queries + timed_dispatches * 2;
        self.kept.tick();
        // before the batch: a frame that waits for its compute programs leaves the pending
        // uploads to go on their own (`submit` flushes them)
        if !self.compute_ready(sid, &view.passes[pr.clone()], view) { return None; }
        let mut batch = match self.frame_batch(s, queries, reserve) {
            Ok(b) => b,
            Err(e) => {
                // at the open-file limit an out of memory is reported once, not every frame
                if !(super::pipeline::out_of_memory(&e) && self.dev.out_of_files("frame allocation")) { eprintln!("[hal-vulkan] frame allocation: {e}"); }
                s.bad(); return None;
            }
        };
        batch.dispatch_query = prof_queries;
        batch.affinity = Batch::affinity_of(sid, target);
        batch.keep = self.spares.frame_target(batch.affinity, kind);
        self.frame_affinity.insert(sid, batch.affinity);
        let placed = if stream.is_empty() { Placed::NONE } else {
            match batch.put_aligned(stream, u64::from(align), padded as u64) {
                Ok(placed) => placed,
                Err(e) => {
                    eprintln!("[hal-vulkan] uniform stream upload: {e}");
                    s.bad();
                    batch.finish(self.queue.as_ref().unwrap(), self.complete.clone(), self.mailbox.clone());
                    return None;
                }
            }
        };
        let uniforms = PacketUniforms { stream, placed, align };
        s.frame = packet.frame; s.font_frames.submitted(packet.frame);
        s.stats.max_frame_ns = s.stats.max_frame_ns.max(packet.meta.build_end_ns.saturating_sub(packet.meta.build_start_ns));
        let is_window = kind & !target::FLAGS == target::WINDOW;
        if let Some(key) = prof_key {
            batch.prof = Some(BatchProf::new(key, if self.dev.timestamp_bits > 0 { prof_queries } else { 0 }));
            batch.prof_key = Some(key);
            gpu_prof::with_frame(key, |b| b.packet(packet.frame, is_window && !pick, &packet.meta));
        }
        let replay = kind & target::REPLAY != 0;
        // a window with a badge layer: its frames stay in the retained image, the layer's frame
        // (`target::BADGES`, from the executor right after) composes and presents it
        let layer_key = self.window_key(sid, target);
        let layered = is_window && !pick && layer_key.0 == HOST && self.badged.contains_key(&layer_key.1.index);
        let badges = layered && kind & target::BADGES != 0;
        if badges {
            // an opaque panel or window layer (`target::OVERLAY`) needs nothing under it: the
            // retained image first takes back the frame last shown, if the shell has given it
            // back; with no frame of the window kept yet (an app parked before it drew under the
            // layer) the retained image is made at the panel's size and composed over as it is
            let covered = kind & target::OVERLAY != 0;
            // (the window pass's: the one with no texture of its own; a layer's frame first blurs)
            let size = view.passes[pr.clone()].iter().find(|p| p.color.iter().all(|c| c.is_none())).map(|p| p.viewport)
                .map(|v| [(v[0] + v[2]).ceil().max(1.0) as u32, (v[1] + v[3]).ceil().max(1.0) as u32]);
            if let Some(size) = size.filter(|_| covered) {
                self.take_back(s, target, size, &mut batch, now);
            }
            self.compose = self.begin_compose(layer_key, covered, size, &mut batch);
            if let Some(size) = size.filter(|_| covered && self.compose.is_none()) {
                // (whatever the retained image holds is covered)
                if self.offscreen(s, target, size, now).is_ok() {
                    self.compose = self.begin_compose(layer_key, covered, Some(size), &mut batch);
                }
            }
            if self.compose.is_none() {
                // nothing rendered yet to draw the layer over
                if !replay { batch.tickets.push(Ticket::Frame { token: Self::token(s), target, kind, frame: packet.frame, window: false }); }
                self.pay_zeroes();
                batch.finish(self.queue.as_ref().unwrap(), self.complete.clone(), self.mailbox.clone());
                return Some(exec::SubmittedFrame { deps: Vec::new(), window: false });
            }
        }
        if is_window && !pick && log_enabled() {
            eprintln!("[hal-vulkan] FramePacket session={sid} window={target:?} frame={} passes={} draws={}; encoding before surface acquisition", packet.frame, pr.len(), dr.len());
        }
        let mut deps = Vec::new();
        let mut window_image = None;
        // the window image holds every pass of the frame: a stereo frame's left eye (viewport
        // 0..w/2) asked for a half-wide window image, the right eye for the whole one, and the
        // left eye was drawn into an image nobody showed
        let frame_size = view.passes[pr.clone()].iter().fold([0u32; 2], |m, p| {
            let v = p.viewport;
            if v.iter().all(|x| x.is_finite() && *x >= 0.0) { [m[0].max((v[0] + v[2]).ceil() as u32), m[1].max((v[1] + v[3]).ceil() as u32)] } else { m }
        });
        for pass in &view.passes[pr] {
            if pass.kind == crate::types::pass_kind::COMPUTE {
                let q = batch.prof.as_mut().and_then(|p| p.reserve(1));
                if let Some(q) = q { batch.stamp(q); }
                if let Err(e) = self.encode_compute(s, pass, view, &mut batch) { eprintln!("[hal-vulkan] compute: {e}"); s.bad(); }
                if let Some(q) = q { batch.stamp(q + 1); }
                if let Some(key) = batch.prof.as_ref().map(|p| p.key) {
                    let pi = gpu_prof::with_frame(key, |b| {
                        if q.is_some() { b.expect(1); } else { b.untimed(1); }
                        b.pass(s.string(pass.name).unwrap_or("compute"), pass_kind::COMPUTE, 0, 0, "", 0)
                    });
                    if let (Some(pi), Some(prof)) = (pi.filter(|_| q.is_some()), batch.prof.as_mut()) { prof.passes.push(ProfPass { pass: pi, query: q, split: None }); }
                }
                s.stats.passes += 1;
                continue;
            }
            #[cfg(target_os = "linux")] self.native_apps.begin_pass();
            let draws = &view.draws[slice(pass.draws, view.draws.len()).unwrap()];
            let mut pick_draws = PickDraws::default();
            #[cfg(target_os = "android")]
            if let Some(frame) = native_frame.as_ref().filter(|f| f.composited && pass.color.iter().all(Id::is_none)) {
                for segment in &frame.segments {
                    let mut part = *pass;
                    part.draws = segment.draws;
                    part.load = [pass_load::CLEAR; 5];
                    if segment.index != 0 { part.clear = [[0.0; 4]; 4]; }
                    let draws = &view.draws[slice(segment.draws, view.draws.len()).unwrap()];
                    let offset = [segment.rect[0], segment.rect[1]];
                    match self.encode_pass(s, target, is_window, pick.then_some(&mut pick_draws), &part, frame_size, draws, view, uniforms, &mut batch, now, &mut deps, Some((&segment.slot.image, offset))) {
                        Ok(_) => { s.stats.passes += 1; }
                        Err(e) => {
                            eprintln!("[hal-android-layer] segment: {e}"); s.bad();
                            // the batch holds the frame's uploads: they still go
                            self.pay_zeroes();
                            batch.finish(self.queue.as_ref().unwrap(), self.complete.clone(), self.mailbox.clone());
                            return None;
                        }
                    }
                    if segment.index == 0 {
                        self.win.insert(sid, target.index, Texture { gen: target.gen, image: segment.slot.image.clone(), painted: 0 });
                    }
                }
                continue;
            }
            let before = s.stats.skipped_draws;
            let bad_before = s.stats.bad_args;
            let missing = pick && draws.iter().any(|d| read_ids(view.arena, d.pick_tex).any(|t| self.pick_pending.contains(&(sid, t))));
            let mut failed = false;
            #[cfg(target_os = "linux")] let mut window_pass = false;
            match self.encode_pass(s, target, is_window, pick.then_some(&mut pick_draws), pass, frame_size, draws, view, uniforms, &mut batch, now, &mut deps, None) {
                Ok(image) => {
                    if !pick {
                        let whole = s.stats.skipped_draws == before;
                        for id in paint_attachments(s, pass) {
                            if let Some(tex) = self.tex.get_mut(sid, id.index).filter(|t| t.gen == id.gen) {
                                tex.painted = if whole { tex.painted.saturating_add(1) } else { 0 };
                            }
                        }
                    }
                    #[cfg(target_os = "linux")] { window_pass = image.is_some(); }
                    s.stats.passes += 1; if image.is_some() { window_image = image; }
                }
                Err(e) => {
                    failed = true;
                    if !pick { eprintln!("[hal-vulkan] pass: {e}"); }
                    s.bad();
                    s.stats.skipped_draws += draws.len() as u64;
                }
            }
            #[cfg(target_os = "linux")] self.native_apps.end_pass(sid, pass, !failed, pick, window_pass);
            if pick {
                let PickDraws { issued, absent, unpainted, pipelines } = pick_draws;
                if failed || before != s.stats.skipped_draws {
                    let total = draws.len();
                    let left_out = total - issued;
                    let bad = s.stats.bad_args - bad_before;
                    eprintln!("[hal-vulkan] a pick pass left out {left_out} of {total} draws: {absent} sampled pictures absent, {unpainted} unpainted, {bad} bad arguments, {pipelines} pipelines not ready");
                }
                let incomplete = failed || missing || before != s.stats.skipped_draws;
                for id in pass.color.into_iter().filter(|t| !t.is_none()) {
                    if incomplete { self.pick_pending.insert((sid, id)); } else { self.pick_pending.remove(&(sid, id)); }
                }
            }
        }
        let mut presented = false;
        if !pick && !composited {
            if let Some(image) = window_image {
                #[cfg(target_os = "linux")]
                if kind & target::CAPTURE != 0 {
                    if let Err(e) = self.capture_frame(s, target, image.clone(), &mut batch) { eprintln!("[hal-capture] {e}"); }
                }
                let embedded = s.windows.get(sid, target).is_ok_and(|w| w.val.embedded.is_some());
                let hosted = s.windows.get(sid, target).is_ok_and(|w| w.val.is_hosted());
                // a platform-hosted window (a hosted Cx renders into its host's shared image itself)
                #[cfg(target_os = "linux")]
                if hosted && frame_stamp() {
                    self.stamp_frame(&image, packet.frame, &mut batch);
                    eprintln!("[hal-stamp] frame {} ({}) {}x{}", packet.frame, packet.frame & 0xffff, self.window_px[0], self.window_px[1]);
                }
                if embedded || (layered && !badges) { presented = true; }
                else if !hosted {
                    let key = self.window_key(sid, target);
                    if log_enabled() {
                        eprintln!("[hal-vulkan] FramePacket key={key:?} frame={} rendered target={}x{}; acquiring native surface/swapchain", packet.frame, image.desc.w, image.desc.h);
                    }
                    if let Some(presenter) = self.windows.source.presenter(key.0, key.1) {
                        // A shell's own target goes to its presenter as rendered: nothing reuses it
                        // before the shell's host has released it.
                        let shared = badges.then(|| self.windows.source.target(key.0, key.1, [image.desc.w, image.desc.h])).flatten();
                        // the shell gave back the image of the frame last shown since this frame
                        // began: the retained image takes that frame back before this one replaces it
                        if shared.as_ref().is_some_and(|i| self.direct.newest((HOST, key.1)).is_some_and(|(d, _)| Arc::ptr_eq(&d, i))) {
                            self.take_back(s, target, [image.desc.w, image.desc.h], &mut batch, now);
                            // (a failed one: the frame is gone with this one)
                            self.direct.drop_image((HOST, key.1.index));
                        }
                        let scanout = if let Some(shared) = shared {
                            // the composed image into the host's next shared image
                            self.copy_image("host image copy", &image, &shared, &mut batch);
                            batch.rendered(&shared);
                            Ok(shared)
                        } else if self.windows.source.is_target(&image) { Ok(image.clone()) } else { self.scanout_image(key, &image, &mut batch) };
                        match scanout {
                            Ok(image) => {
                                #[cfg(target_os = "linux")]
                                if frame_stamp() && self.windows.source.is_target(&image) {
                                    self.stamp_frame(&image, packet.frame, &mut batch);
                                    // the timeline value this frame will publish (`Timeline::submitted`): the host's PresentableDraw names it
                                    eprintln!("[hal-stamp] frame {} ({}) {}x{} seq {}", packet.frame, packet.frame & 0xffff, self.window_px[0], self.window_px[1], image.hosted_sequence().map_or(0, |s| s + 2));
                                }
                                #[cfg(target_os = "android")]
                                let inputs = if let Some(layers) = layers {
                                    let mut copies = self.xr_layers.remove(&(sid, target)).unwrap_or_default();
                                    let inputs = copies.capture(self, s, layers, &mut batch);
                                    self.xr_layers.insert((sid, target), copies);
                                    Some(inputs)
                                } else {
                                    self.xr_layers.remove(&(sid, target));
                                    None
                                };
                                presenter.scheduled(key.0, key.1, #[cfg(target_os = "android")] inputs);
                                // a scanout copy is immutable while held: a frame tap may read it
                                // after the fence (a shell's own target goes back to its host)
                                if !self.windows.source.is_target(&image) && crate::frame_tap::wanted(key.0, key.1) {
                                    batch.tap = Some((key.0, key.1, image.clone()));
                                }
                                // whose frame this is for the host: under a badge layer the borrower's
                                // reaches it in session 0's composed image
                                let from = s.windows.get(sid, target).ok().filter(|w| badges && w.lent_to != 0 && w.val.borrower_frame).map_or(sid, |w| w.lent_to);
                                batch.scanout = Some((presenter, image, Self::token(s), from, target, key.1, key.0, packet.frame));
                            }
                            Err(e) => { eprintln!("[hal-vulkan] scanout target: {e}"); s.bad(); }
                        }
                    } else { match self.windows.swapchain(&self.dev, key, [image.desc.w, image.desc.h], self.queue.as_ref().unwrap()) {
                        Ok((offscreen, chain)) => {
                            // The queue worker acquires, copies and presents (Batch::show; on
                            // Android the present worker, Batch::hand_to_presenter); a frame
                            // that gets no image there is not reported as presented.
                            presented = offscreen || chain.is_some();
                            if let Some(chain) = chain {
                                // the window target is drawn into again next frame: a frame tap
                                // gets a scanout copy of it (made only while one is subscribed)
                                if crate::frame_tap::wanted(key.0, key.1) {
                                    match self.scanout_image(key, &image, &mut batch) {
                                        Ok(copy) => batch.tap = Some((key.0, key.1, copy)),
                                        Err(e) => eprintln!("[hal-vulkan] frame tap copy: {e}"),
                                    }
                                }
                                image.transition(batch.cb, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
                                batch.images.push(image.clone());
                                chain.latest.store(packet.frame, std::sync::atomic::Ordering::Release);
                                batch.present = Some(super::surface::Present { chain, image, frame: packet.frame,
                                    #[cfg(target_os = "android")] presenter: self.present.clone() });
                            }
                        }
                        Err(e) => { eprintln!("[hal-vulkan] surface: {e}"); s.bad(); }
                    } }
                }
            }
        }
        self.compose = None;
        #[cfg(target_os = "android")]
        if let Some(mut frame) = native_frame.take() {
            frame.number = packet.frame;
            let semaphore = if composited {
                match super::share::sync::Semaphore::sync_file(self.dev.clone()) {
                    Ok(s) => Some(s),
                    Err(e) => {
                        eprintln!("[hal-android-layer] acquire semaphore: {e}");
                        // the batch holds the frame's uploads: they still go
                        self.pay_zeroes();
                        batch.finish(self.queue.as_ref().unwrap(), self.complete.clone(), self.mailbox.clone());
                        return None;
                    }
                }
            } else { None };
            if composited {
                let mailbox = self.mailbox.clone();
                let token = Self::token(s);
                let number = packet.frame;
                frame.shown = Some(Box::new(move || mailbox.push(token, super::submit::Event::Presented { target, frame: number })));
            }
            batch.native_frame = Some((frame, semaphore));
        }
        if !replay { batch.tickets.push(Ticket::Frame { token: Self::token(s), target, kind, frame: packet.frame, window: presented }); }
        let scheduled = presented || batch.scanout.is_some() || composited;
        if let Some(key) = prof_key.filter(|_| scheduled && !pick) {
            // the window frame is handed on (to the queue's present, a presenter, or the host
            // compositing it)
            gpu_prof::with_frame(key, |b| b.present(crate::clock_ns()));
        }
        s.stats.arena_allocs += batch.allocs;
        s.stats.batch_slots_made += batch.take_slot_made();
        if kind & target::SNAPSHOT != 0 && !pick {
            // The reads of this frame (a grab, a window snapshot or copy) follow this command in
            // the same submit: they record into this frame's command buffer, before a hosted
            // image goes to its host, and the batch is submitted with them (`flush`).
            self.batch = Some(batch);
        } else {
            self.pay_zeroes();
            batch.finish(self.queue.as_ref().unwrap(), self.complete.clone(), self.mailbox.clone());
        }
        Some(exec::SubmittedFrame { deps, window: scheduled })
    }

    /// The multisampled image `samples` per pixel an MSAA pass renders into for `target` (made
    /// at its first pass, kept while `target` lives; a resized target is a new image).
    /// `transient`: it lives for the pass alone (`exec::twins_kept` false), lazily allocated
    /// memory where the device offers it. The other class goes: a frame that keeps its images (a
    /// profiled one) leaves no memory behind once the passes are transient again.
    /// The multisampled twin of level `mip` of `target` (its size, all its layers).
    fn msaa_image(&mut self, target: &Arc<Image>, mip: u32, samples: u8, transient: bool) -> Result<Arc<Image>, String> {
        self.msaa.retain(|_, (t, _)| t.strong_count() > 0);
        let key = (target.image.as_raw(), mip, samples, transient);
        if let Some((_, ms)) = self.msaa.get(&key) { return Ok(ms.clone()); }
        self.msaa.remove(&(key.0, mip, samples, !transient));
        let [w, h] = target.desc.mip_size(mip);
        let like = TextureObj { w, h, ..target.desc.clone() };
        let ms = Image::multisampled(self.dev.clone(), &like, samples as u32, transient)?.in_pool(Pool::Multisample);
        self.msaa.insert(key, (Arc::downgrade(target), ms.clone()));
        Ok(ms)
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_pass(&mut self, s: &mut Session, target: Id, is_window: bool, pick_draws: Option<&mut PickDraws>, pass: &Pass, frame_size: [u32; 2], draws: &[Draw], view: &CmdView, uniforms: PacketUniforms<'_>,
        batch: &mut Batch, now: u64, deps: &mut Vec<LentRef>, segment: Option<(&Arc<Image>, [i32; 2])>) -> Result<Option<Arc<Image>>, String> {
        let mut scratch = std::mem::take(&mut self.scratch);
        let encoded = self.encode_pass_with(s, target, is_window, pick_draws, pass, frame_size, draws, view, uniforms, batch, now, deps, segment, &mut scratch);
        // (a pass that failed leaves what it prepared)
        scratch.clear();
        self.scratch = scratch;
        encoded
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_pass_with(&mut self, s: &mut Session, target: Id, is_window: bool, mut pick_draws: Option<&mut PickDraws>, pass: &Pass, frame_size: [u32; 2], draws: &[Draw], view: &CmdView, uniforms: PacketUniforms<'_>,
        batch: &mut Batch, now: u64, deps: &mut Vec<LentRef>, segment: Option<(&Arc<Image>, [i32; 2])>, scratch: &mut FrameScratch) -> Result<Option<Arc<Image>>, String> {
        let FrameScratch { views: pviews, view_at, prepared, damage: damage_rects, clears, scissors, push } = scratch;
        let pick = pick_draws.is_some();
        let v = pass.viewport;
        let offset = segment.map_or([0, 0], |(_, offset)| offset);
        if v.iter().any(|v| !v.is_finite() || *v < 0.0) || v[2] <= 0.0 || v[3] <= 0.0 { return Err(format!("invalid pass viewport {v:?} (target {target:?}, window {is_window})")); }
        let views = pass_views(pass);
        if views > 1 && (!self.dev.multiview || pick) { return Err("a multiview pass on a device without multiview (or a pick pass)".into()); }
        // the views side by side (`Pass::view_rects`): each draw runs once per view in this render pass
        exec::pass_views_into(pass, view.arena, uniforms.stream, uniforms.align, pviews).map_err(|e| format!("pass not drawn: {e}"))?;
        let viewed = pass.view_rects.len != 0;
        let mut size = [(v[0] + v[2]).ceil() as u32, (v[1] + v[3]).ceil() as u32];
        // A pass into the window image (no colour target of its own) is the frame's size: that image
        // holds every such pass of the frame. A pass into its own textures keeps its viewport's size
        // (a blur at half and a quarter of the window, the run loader's veil, was sized as the window
        // and drawn clipped to its targets).
        if is_window && pass.color.iter().all(|c| c.is_none()) { size = [size[0].max(frame_size[0]), size[1].max(frame_size[1])]; }
        // a badge layer is drawn into its composed image (the frame's size)
        if let Some(c) = self.compose.as_ref().filter(|_| is_window) { size = [size[0].min(c.desc.w), size[1].min(c.desc.h)]; }
        let mut colors: SmallVec<[(usize, Arc<Image>); MAX_COLOR_ATTACHMENTS]> = SmallVec::new();
        let mut window = None;
        // whether the window renders into the image we keep for it from frame to frame
        let mut retained = false;
        let skipped_before = s.stats.skipped_draws;
        let slots = pass_colors(view.arena, pass);
        for (i, id) in slots.iter().map(|c| c.id).enumerate().filter(|(_, id)| !id.is_none()) {
            let image = self.resolve(s, id).ok_or("missing pass color texture")?;
            if s.textures.get(s.id, id).is_ok_and(|t| t.val.lent.is_some()) { return Err("cannot render into a lent texture".into()); }
            s.ledger.touch(Kind::Texture, id.index, id.gen, s.frame, now); colors.push((i, image));
        }
        let hosted = is_window && !pick && s.windows.get(s.id, target).is_ok_and(|w| w.val.is_hosted());
        if hosted {
            window = Some(colors.iter().find(|(i, _)| *i == 0).ok_or("hosted window requires color attachment zero")?.1.clone());
        }
        if colors.is_empty() && is_window {
            let embedded = s.windows.get(s.id, target).ok().and_then(|w| w.val.embedded);
            let image = if let Some((image, _)) = segment { image.clone() } else { match embedded {
                Some(em) => self.resolve(s, em.tex).ok_or("missing embedded window storage")?,
                None => {
                    let key = self.window_key(s.id, target);
                    let slot = (key.0, key.1.index);
                    let layered = key.0 == HOST && self.badged.contains_key(&key.1.index);
                    match self.compose.clone() {
                        Some(composed) => composed,
                        // the retained image a badge layer is composed over
                        None if layered => {
                            self.direct.retained_is_newest(slot);
                            retained = true;
                            self.offscreen(s, target, size, now)?
                        }
                        // a multiview window: the shell's own target (a layer per view), or its own image
                        None if views > 1 => match self.windows.source.target(key.0, key.1, size) {
                            Some(image) => { self.direct.record(key, image.clone(), size); image }
                            None => {
                                self.direct.retained_is_newest(slot);
                                self.offscreen_layers(s, target, size, views as u32, now)?
                            }
                        },
                        None => match self.windows.source.target(key.0, key.1, size) {
                            // the retained image no longer holds the newest frame
                            Some(image) => { self.direct.record(key, image.clone(), size); image }
                            None => {
                                self.direct.retained_is_newest(slot);
                                retained = true;
                                self.offscreen(s, target, size, now)?
                            }
                        },
                    }
                }
            } };
            window = Some(image.clone()); colors.push((0, image));
        }
        let depth = if pass.depth.is_none() { None } else { Some(self.resolve(s, pass.depth).ok_or("missing depth texture")?) };
        if colors.is_empty() && depth.is_none() { return Err("pass has no attachments".into()); }
        for (i, color) in &colors {
            if color.desc.usage & usage::RENDER_TARGET == 0 || format::is_depth(color.desc.format) || slots[*i].layer >= color.desc.depth
                || u32::from(slots[*i].mip) >= color.desc.mips
                || (views > 1 && (color.desc.depth != views as u32 || color.desc.mips != 1)) {
                return Err(format!("invalid color attachment {i}: pass size {size:?} viewport {v:?} dpi {} layer {} target {}x{}x{} format {} usage {:#x}", pass.dpi, slots[*i].layer, color.desc.w, color.desc.h, color.desc.depth, color.desc.format, color.desc.usage));
            }
            if pick && !matches!(color.desc.format, format::RGBA8 | format::BGRA8) { return Err("pick targets require RGBA8/BGRA8".into()); }
        }
        if depth.as_ref().is_some_and(|d| !format::is_depth(d.desc.format) || d.desc.usage & usage::RENDER_TARGET == 0 || pass.depth_layer >= d.desc.depth
            || u32::from(pass.depth_mip) >= d.desc.mips || (views > 1 && d.desc.depth != views as u32)) {
            let d = depth.as_ref().unwrap();
            return Err(format!("invalid depth attachment: format {} usage {:#x} size {}x{}x{} layer {} for a {}x{} pass", d.desc.format, d.desc.usage, d.desc.w, d.desc.h, d.desc.depth, pass.depth_layer, size[0], size[1]));
        }
        // (a target with a registered density map renders with it: an XR runtime's foveation)
        let density = if self.dev.fdm { colors.first().and_then(|(_, c)| super::resources::density_map(c.image)) } else { None };
        // an MSAA pass (never a pick pass, nor one with a density map)
        let samples = if pick || density.is_some() { 1 } else { pass_samples(pass, self.dev.msaa) };
        let base = { let (sid, id) = self.window_key(s.id, target); (sid, id.index) };
        // The kept image still holds the frame the pass's damage is measured from, so we only repaint the damage.
        let partial = retained && views == 1 && !viewed && samples == 1 && density.is_none() && colors.len() == 1
            && slots[0].load == pass_load::CLEAR && (depth.is_none() || pass.load[4] != pass_load::LOAD)
            && pass.damage_since != 0 && pass.damage.len <= 32
            && self.damage_base.get(&base).is_some_and(|(sid, image, frame)| *sid == s.id && *frame == pass.damage_since && image.as_ptr() == Arc::as_ptr(&colors[0].1));
        // a depth nothing reads later stays in tile memory, as on Metal; a profiled pass keeps it, since
        // each of its split runs loads what the one before stored
        let depth_kept = depth.is_some() && (batch.prof.is_some() || exec::depth_kept(s, s.id, pass, view, pass.depth));
        // an MSAA pass's multisampled images outlive it when a pass continues them; a profiled
        // pass keeps them too, since its split runs each load what the one before stored
        let ms_kept = samples > 1 && (batch.prof.is_some() || exec::twins_kept(pass, view));
        let mut key = PassKey { colors: [ABSENT; MAX_COLOR_ATTACHMENTS], depth: depth.as_ref().map_or(ABSENT, |d| d.desc.format), color_load: slots.map(|c| c.load), depth_load: pass.load[4], stencil_load: pass.effective_stencil_load(), views, fdm: density.is_some(), samples, depth_kept, ms_kept };
        for (i, c) in &colors { key.colors[*i] = c.desc.format; }
        if partial { key.color_load[0] = pass_load::LOAD; }
        let render_pass = if let Some(pass) = self.passes.get(&key) { pass.clone() } else {
            let pass = RenderPass::new(self.dev.clone(), key)?; self.passes.insert(key, pass.clone()); pass
        };
        let attachments: SmallVec<[Arc<Image>; MAX_COLOR_ATTACHMENTS + 1]> = colors.iter().map(|(_, c)| c.clone()).chain(depth.iter().cloned()).collect();
        // the smallest of the attachments, each at its level's size
        let target_size = colors.iter().map(|(i, c)| c.desc.mip_size(u32::from(slots[*i].mip)))
            .chain(depth.iter().map(|d| d.desc.mip_size(u32::from(pass.depth_mip))))
            .reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1])]).unwrap();
        if segment.is_none() && (size[0] > target_size[0] || size[1] > target_size[1]) {
            let id = slots.iter().map(|c| c.id).find(|id| !id.is_none()).unwrap_or(pass.depth);
            exec::clamped_pass(s, if id.is_none() { target } else { id }, size, target_size, pass.dpi);
        }
        let prof_key = batch.prof.as_ref().map(|p| p.key);
        // an ablation frame of the GPU profiler leaves out one shader's draws
        let ablate = prof_key.filter(|k| k.ablate && !pick).and_then(|_| gpu_prof::ablate_target());
        self.draw_memo.reset();
        for v in pviews.iter() {
            view_at.push(if v.uniforms.is_empty() { 0 } else { u32::try_from(uniforms.placed.at + u64::from(v.uniforms.off)).map_err(|_| "arena offset exceeds 32 bits")? });
        }
        // the damaged rects inside the target, an empty one kept in its place since the draws' masks count them
        if partial { damage_rects.extend(read_rects(view.arena, pass.damage).map(|[x, y, w, h]| {
            let x0 = x.max(0.0).min(target_size[0] as f32) as u32;
            let y0 = y.max(0.0).min(target_size[1] as f32) as u32;
            let x1 = (x + w).max(x0 as f32).min(target_size[0] as f32) as u32;
            let y1 = (y + h).max(y0 as f32).min(target_size[1] as f32) as u32;
            vk::Rect2D { offset: vk::Offset2D { x: x0 as i32, y: y0 as i32 }, extent: vk::Extent2D { width: x1 - x0, height: y1 - y0 } }
        })); }
        let damage = partial.then_some(&*damage_rects);
        let damage_mask = damage.map(|rects| rects.iter().enumerate()
            .filter(|(_, r)| r.extent.width > 0 && r.extent.height > 0).fold(0u32, |mask, (i, _)| mask | 1 << i));
        for (draw_idx, d) in draws.iter().enumerate() {
            let ext = crate::buffers::draw_ext_for(view.arena, pass.draw_exts, draw_idx as u32);
            s.stats.draws += 1;
            if Draw::cull_mode(d.flags).is_none() {
                s.bad();
                s.stats.skipped_draws += 1;
                continue;
            }
            if d.index[1] == 0 || d.inst.count == 0 { continue; }
            if let Some(t) = ablate.as_deref() {
                if self.pipe.get(s.id, d.pipeline.index).is_some_and(|p| gpu_prof::ablates(s, &p.desc, d.owner, t)) { continue; }
            }
            // a draw outside the damage isn't drawn, but what it uses mustn't look idle
            if damage_mask.is_some_and(|mask| d.damage & mask == 0) {
                s.ledger.touch(Kind::Pipeline, d.pipeline.index, d.pipeline.gen, s.frame, now);
                for id in [d.vb, d.ib, d.inst.id].into_iter().chain(d.ubufs).filter(|i| !i.is_none()) { s.ledger.touch(Kind::Buffer, id.index, id.gen, s.frame, now); }
                for id in read_ids(view.arena, d.tex).filter(|i| !i.is_none()) { s.ledger.touch(Kind::Texture, id.index, id.gen, s.frame, now); }
                continue;
            }
            if let Some(counts) = pick_draws.as_deref_mut() {
                // prepare resolves sampled images and can allocate fresh storage for an evicted target.
                let before = (counts.absent, counts.unpainted);
                let slots = self.pipe.get(s.id, d.pipeline.index).filter(|p| p.gen == d.pipeline.gen).map_or(0, |p| p.state.src.code.textures.len());
                for i in 0..slots.min(d.tex.len as usize) {
                    let id = id_at(view.arena, d.tex, i);
                    if id.is_none() { continue; }
                    let Ok(entry) = s.textures.get(s.id, id) else { continue };
                    let t = &entry.val;
                    if t.usage & usage::RENDER_TARGET == 0 || t.lent.is_some() || t.imported { continue; }
                    match self.tex.get(s.id, id.index).filter(|tex| tex.gen == id.gen && tex.image.desc.w == t.w && tex.image.desc.h == t.h) {
                        None => counts.absent += 1,
                        Some(tex) if tex.painted == 0 && self.pass_targets.contains(&(s.id, id)) => counts.unpainted += 1,
                        _ => {}
                    }
                }
                if before != (counts.absent, counts.unpainted) {
                    s.stats.skipped_draws += 1;
                    continue;
                }
            }
            let stale_before = s.stats.stale_ids;
            let levels = pair_at(view.arena, pass.texture_mip_ranges, draw_idx).map_or(Range::default(), |[off, len]| Range { off, len });
            match self.prepare(s, pass, d, levels, ext, view.arena, pick, &render_pass, &attachments, uniforms, batch, now, deps) {
                Ok(Some(p)) => prepared.push((draw_idx, p)),
                Ok(None) => {
                    s.stats.skipped_draws += 1;
                    // A live draw is held back here only while its pipeline is unavailable.
                    if let Some(counts) = pick_draws.as_deref_mut() {
                        if s.stats.stale_ids == stale_before { counts.pipelines += 1; }
                    }
                }
                Err(e) => {
                    if !(super::pipeline::out_of_memory(&e) && self.dev.out_of_files("draw")) && !pick { eprintln!("[hal-vulkan] draw: {e}"); }
                    s.bad(); s.stats.skipped_draws += 1;
                }
            }
        }
        let mut attachment_views: SmallVec<[vk::ImageView; MAX_FB_VIEWS]> = SmallVec::new();
        let mut clear: SmallVec<[vk::ClearValue; MAX_FB_VIEWS]> = SmallVec::new();
        // the batch holds the images the framebuffer names, from here on
        let named = batch.images.len();
        batch.images.extend(attachments);
        // an MSAA pass: the multisampled images first (the render pass's order: colours, their
        // resolve targets, depth, its resolve target)
        let view_of = |image: &Image, layer: u32| if views > 1 { image.array_view() } else { image.layers[layer as usize] };
        let mut msaa_depth = None;
        if samples > 1 {
            for (i, color) in &colors {
                let ms = self.msaa_image(color, u32::from(slots[*i].mip), samples, !ms_kept)?;
                ms.transition(batch.cb, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
                attachment_views.push(view_of(&ms, slots[*i].layer));
                clear.push(vk::ClearValue { color: clear_color(color.desc.format, slots[*i].clear) });
                batch.images.push(ms);
            }
            if let Some(depth) = &depth {
                let ms = self.msaa_image(depth, u32::from(pass.depth_mip), samples, !ms_kept)?;
                ms.transition(batch.cb, vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL);
                msaa_depth = Some(ms);
            }
        }
        for (i, color) in &colors {
            color.transition(batch.cb, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
            // a multiview pass renders into every layer: the attachment is the whole array
            attachment_views.push(if views > 1 { color.array_view() } else { color.target_view(u32::from(slots[*i].mip), slots[*i].layer)? });
            clear.push(vk::ClearValue { color: clear_color(color.desc.format, slots[*i].clear) });
        }
        if let Some(ms) = msaa_depth {
            attachment_views.push(view_of(&ms, 0));
            clear.push(vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: pass.clear_depth, stencil: pass.clear_stencil as u32 } });
            batch.images.push(ms);
        }
        if let Some(depth) = &depth {
            depth.transition(batch.cb, vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL);
            attachment_views.push(if views > 1 { depth.array_view() } else { depth.target_view(u32::from(pass.depth_mip), pass.depth_layer)? });
            clear.push(vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: pass.clear_depth, stencil: pass.clear_stencil as u32 } });
            s.ledger.touch(Kind::Texture, pass.depth.index, pass.depth.gen, s.frame, now);
        }
        if let Some(view) = density { attachment_views.push(view); }
        // The framebuffer, kept across frames (`Vulkan::fbs`) while every image it names lives; one
        // the cache drops goes with this batch, destroyed after the GPU is done with everything
        // submitted before it.
        let fb_key = FbKey::new(render_pass.raw, &attachment_views, target_size);
        if let Some(fb) = self.fbs.get(&fb_key).filter(|fb| fb.stale()) {
            batch.framebuffers.push(fb.raw);
            self.fbs.remove(&fb_key);
        }
        let framebuffer = match self.fbs.get_mut(&fb_key) {
            Some(fb) => { fb.used = now; fb.raw }
            None => {
                let raw = unsafe { self.dev.raw.create_framebuffer(&vk::FramebufferCreateInfo::default().render_pass(render_pass.raw)
                    .attachments(&attachment_views).width(target_size[0]).height(target_size[1]).layers(1), None) }.map_err(error)?;
                crate::profile::count("vk framebuffer made");
                s.stats.framebuffers_made += 1;
                let idle: Vec<FbKey> = self.fbs.iter().filter(|(_, f)| f.idle(now) || f.stale()).map(|(k, _)| *k).collect();
                for k in idle { if let Some(f) = self.fbs.remove(&k) { batch.framebuffers.push(f.raw); } }
                // what the sweep let go waits no longer than this batch
                batch.framebuffers.append(&mut self.dead_fbs);
                self.fbs.insert(fb_key, Fb { raw, images: batch.images[named..].iter().map(Arc::downgrade).collect(), used: now });
                raw
            }
        };
        batch.passes.push(render_pass.clone());
        // a viewport origin (one eye of a side-by-side stereo target) starts the render area: what
        // lies before it is neither cleared nor stored over
        let origin = [((v[0] - offset[0] as f32).max(0.0) as u32).min(target_size[0]), ((v[1] - offset[1] as f32).max(0.0) as u32).min(target_size[1])];
        let area = vk::Rect2D { offset: vk::Offset2D { x: origin[0] as i32, y: origin[1] as i32 },
            extent: vk::Extent2D { width: target_size[0] - origin[0], height: target_size[1] - origin[1] } };
        let intersect = |a: &vk::Rect2D, b: &vk::Rect2D| {
            let (x0, y0) = (a.offset.x.max(b.offset.x), a.offset.y.max(b.offset.y));
            let x1 = (a.offset.x + a.extent.width as i32).min(b.offset.x + b.extent.width as i32);
            let y1 = (a.offset.y + a.extent.height as i32).min(b.offset.y + b.extent.height as i32);
            (x1 > x0 && y1 > y0).then(|| vk::Rect2D { offset: vk::Offset2D { x: x0, y: y0 }, extent: vk::Extent2D { width: (x1 - x0) as u32, height: (y1 - y0) as u32 } })
        };
        // a partial repaint loads and stores only around the damage, and one pixel when nothing changed
        let area = match damage {
            Some(rects) => rects.iter().filter(|r| r.extent.width > 0 && r.extent.height > 0).copied()
                .reduce(|a, b| {
                    let (x0, y0) = (a.offset.x.min(b.offset.x), a.offset.y.min(b.offset.y));
                    let x1 = (a.offset.x + a.extent.width as i32).max(b.offset.x + b.extent.width as i32);
                    let y1 = (a.offset.y + a.extent.height as i32).max(b.offset.y + b.extent.height as i32);
                    vk::Rect2D { offset: vk::Offset2D { x: x0, y: y0 }, extent: vk::Extent2D { width: (x1 - x0) as u32, height: (y1 - y0) as u32 } }
                })
                .unwrap_or(vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent: vk::Extent2D { width: 1, height: 1 } }),
            None => area,
        };

        // ---- the GPU profiler's timestamps. A recorded frame times the pass whole; a split
        // frame cuts it into one render pass per run of draws of one pipeline on the same
        // framebuffer (each after the first loads what the one before stored: pipelines do not
        // depend on load operations), after an empty render pass that loads and stores the
        // attachments (the baseline): those give each shader's share of the pass. A split pass
        // whose queries do not fit the batch's pool is timed whole.
        let counting = prepared.iter().filter_map(|(_, p)| p.query()).map(|(set, _)| set);
        let mut occlusion = match (counting.clone().next(), counting.count() as u32) {
            // (a query of a multiview pass takes a slot per view)
            (Some(set), draws) if !pick && views == 1 => {
                let set = self.buf.get(s.id, set.index).filter(|b| b.gen == set.gen).ok_or("stale occlusion query set")?.buffer.clone();
                Some(super::occlusion::Counting::new(&self.dev, set, draws, batch)?)
            }
            _ => None,
        };
        // a query lies within one render pass: a pass that counts is timed whole
        let runs = if occlusion.is_some() { Vec::new() } else { gpu_prof::split_runs(prof_key, pick, prepared, |(d, _)| draws[*d].pipeline) };
        let split_q = if runs.is_empty() { None } else { batch.prof.as_mut().and_then(|p| p.reserve(runs.len() as u32 + 1)) };
        let runs = if split_q.is_some() { runs } else { Vec::new() };
        let whole_q = if prof_key.is_some() && split_q.is_none() { batch.prof.as_mut().and_then(|p| p.reserve(1)) } else { None };
        let load_pass = match split_q {
            Some(_) => {
                let key = PassKey { color_load: [pass_load::LOAD; MAX_COLOR_ATTACHMENTS], depth_load: pass_load::LOAD, stencil_load: pass_load::LOAD, ..key };
                Some(if let Some(pass) = self.passes.get(&key) { pass.clone() } else {
                    let pass = RenderPass::new(self.dev.clone(), key)?; self.passes.insert(key, pass.clone()); pass
                })
            }
            None => None,
        };
        let viewport = vk::Viewport { x: v[0] - offset[0] as f32, y: v[1] + v[3] - offset[1] as f32, width: v[2], height: -v[3], min_depth: 0.0, max_depth: 1.0 };
        let pipe_map = self.pipe.session(s.id);
        let buf_map = self.buf.session(s.id);
        let run_shader = |s: &Session, d: &Draw| {
            pipe_map.and_then(|m| m.get(d.pipeline.index)).map_or_else(|| "?".to_string(), |p| gpu_prof::shader_name(s, &p.desc))
        };
        let mut split_runs = SplitRuns::<u32>::default();
        let mut records: Vec<gpu_prof::DrawRecord> = Vec::new();
        unsafe {
            if let (Some(q), Some(lp)) = (split_q, &load_pass) {
                batch.stamp(q);
                self.dev.raw.cmd_begin_render_pass(batch.cb, &vk::RenderPassBeginInfo::default().render_pass(lp.raw).framebuffer(framebuffer)
                    .render_area(area), vk::SubpassContents::INLINE);
                self.dev.raw.cmd_end_render_pass(batch.cb);
                batch.stamp(q + 1);
                split_runs.baseline = Some(q);
            }
            if let (Some(q), Some((d, _))) = (split_q, prepared.first()) {
                split_runs.run(run_shader(s, &draws[*d]), q + 2, 0);
                batch.stamp(q + 2);
            }
            if let Some(q) = whole_q { batch.stamp(q); }
            self.dev.raw.cmd_begin_render_pass(batch.cb, &vk::RenderPassBeginInfo::default().render_pass(render_pass.raw).framebuffer(framebuffer)
                .render_area(area).clear_values(&clear), vk::SubpassContents::INLINE);
            // The existing SPIR-V emitter already maps Vulkan's coordinate conventions.
            self.dev.raw.cmd_set_viewport(batch.cb, 0, &[viewport]);
            // the damage starts out as the clear colour, the way a whole repaint's clear leaves it
            if let Some(rects) = damage {
                clears.extend(rects.iter().filter(|r| r.extent.width > 0 && r.extent.height > 0)
                    .map(|r| vk::ClearRect { rect: *r, base_array_layer: 0, layer_count: 1 }));
                if !clears.is_empty() {
                    let color = vk::ClearAttachment { aspect_mask: vk::ImageAspectFlags::COLOR, color_attachment: 0, clear_value: clear[0] };
                    self.dev.raw.cmd_clear_attachments(batch.cb, &[color], clears);
                }
            }
            // The state the last draw bound in this render pass: a draw binds only what changed
            // (a run of one model's copies or layers shares the pipeline and often the buffers).
            let mut bound = Bound::default();
            let mut writes_storage = false;
            for (di, (d, p)) in prepared.drain(..).enumerate() {
                let d = &draws[d];
                if let (Some(q), Some(lp), Some(g)) = (split_q, &load_pass, runs.iter().position(|r| *r == di).filter(|g| *g > 0)) {
                    // the next run of a split pass: a render pass of its own, continuing the attachments
                    self.dev.raw.cmd_end_render_pass(batch.cb);
                    let q = q + 2 + 2 * g as u32;
                    batch.stamp(q - 1);
                    split_runs.run(run_shader(s, d), q, records.len() as u32);
                    batch.stamp(q);
                    self.dev.raw.cmd_begin_render_pass(batch.cb, &vk::RenderPassBeginInfo::default().render_pass(lp.raw).framebuffer(framebuffer)
                        .render_area(area), vk::SubpassContents::INLINE);
                    self.dev.raw.cmd_set_viewport(batch.cb, 0, &[viewport]);
                    // a new render pass starts with no state bound
                    bound = Bound::default();
                }
                scissors.clear();
                if viewed {
                    // once per view: its rect bounds the scissor (a guard-band rasteriser does not
                    // clip to the viewport), the draw's scissor is relative to the rect
                    for (vi, pv) in pviews.iter().enumerate() {
                        let r = pv.rect;
                        let (rx, ry) = (r[0] - offset[0] as f32, r[1] - offset[1] as f32);
                        let (x, y, w, h) = if d.scissor.iter().any(|n| n.is_nan()) { (rx, ry, r[2], r[3]) } else {
                            let [x, y, w, h] = d.scissor;
                            (rx + x, ry + y, w, h)
                        };
                        let x0 = x.max(rx).max(0.0).min(target_size[0] as f32) as u32;
                        let y0 = y.max(ry).max(0.0).min(target_size[1] as f32) as u32;
                        let x1 = (x + w).min(rx + r[2]).max(x0 as f32).min(target_size[0] as f32) as u32;
                        let y1 = (y + h).min(ry + r[3]).max(y0 as f32).min(target_size[1] as f32) as u32;
                        if x1 > x0 && y1 > y0 {
                            scissors.push((vi, vk::Rect2D { offset: vk::Offset2D { x: x0 as i32, y: y0 as i32 }, extent: vk::Extent2D { width: x1 - x0, height: y1 - y0 } }));
                        }
                    }
                } else {
                    let scissor = if d.scissor.iter().any(|n| n.is_nan()) { area } else {
                        // relative to the viewport origin, inside the render area
                        let [x, y, w, h] = d.scissor;
                        let (x, y) = if segment.is_some() { (x + v[0] - offset[0] as f32, y + v[1] - offset[1] as f32) }
                            else { (x + origin[0] as f32, y + origin[1] as f32) };
                        let x0 = x.max(origin[0] as f32).min(target_size[0] as f32) as u32;
                        let y0 = y.max(origin[1] as f32).min(target_size[1] as f32) as u32;
                        let x1 = (x + w).max(x0 as f32).min(target_size[0] as f32) as u32;
                        let y1 = (y + h).max(y0 as f32).min(target_size[1] as f32) as u32;
                        vk::Rect2D { offset: vk::Offset2D { x: x0 as i32, y: y0 as i32 }, extent: vk::Extent2D { width: x1 - x0, height: y1 - y0 } }
                    };
                    if scissor.extent.width == 0 || scissor.extent.height == 0 { continue; }
                    // a partial repaint draws once into each damaged rect the draw touches
                    match (damage, damage_mask) {
                        (Some(rects), Some(mask)) => scissors.extend(rects.iter().enumerate()
                            .filter(|(i, _)| d.damage & mask & 1 << i != 0).filter_map(|(_, rect)| intersect(&scissor, rect).map(|r| (0, r)))),
                        _ => scissors.push((0, scissor)),
                    }
                }
                if scissors.is_empty() { continue; }
                if prof_key.is_some() {
                    let program = &p.pipeline.program;
                    let geo = p.vertex.as_ref().map_or(0, |b| b.size) + p.index.as_ref().map_or(0, |b| b.size);
                    records.push(gpu_prof::DrawRecord::new(s, d, view.arena, v[2], v[3], depth.is_some(), program.desc.instance_stride as u64 * 4,
                        geo, program.code.textures.len()));
                }
                if bound.pipeline != p.pipeline.raw {
                    self.dev.raw.cmd_bind_pipeline(batch.cb, vk::PipelineBindPoint::GRAPHICS, p.pipeline.raw);
                    s.stats.binds += 1;
                    bound.pipeline = p.pipeline.raw;
                    batch.pipelines.push(p.pipeline.clone());
                }
                if let Some(vertex) = &p.vertex {
                    if bound.vertex != vertex.buffer {
                        self.dev.raw.cmd_bind_vertex_buffers(batch.cb, 0, &[vertex.buffer], &[0]);
                        s.stats.binds += 1;
                        bound.vertex = vertex.buffer;
                        batch.buffers.push(vertex.clone());
                    }
                }
                if let Some(index) = &p.index {
                    let index_type = if d.flags & Draw::INDEX_U32 != 0 { vk::IndexType::UINT32 } else { vk::IndexType::UINT16 };
                    if bound.index != (index.buffer, index_type) {
                        self.dev.raw.cmd_bind_index_buffer(batch.cb, index.buffer, 0, index_type);
                        s.stats.binds += 1;
                        bound.index = (index.buffer, index_type);
                        batch.buffers.push(index.clone());
                    }
                }
                if !viewed {
                    let has_vp = p.ext.is_some_and(|e| e.flags & (draw_ext_flags::HAS_VIEWPORT | draw_ext_flags::HAS_DEPTH_RANGE) != 0);
                    if has_vp {
                        let e = p.ext.unwrap();
                        let vp_r = if e.flags & draw_ext_flags::HAS_VIEWPORT != 0 { e.viewport_override } else { [v[0] - offset[0] as f32, v[1] - offset[1] as f32, v[2], v[3]] };
                        let dr = if e.flags & draw_ext_flags::HAS_DEPTH_RANGE != 0 { e.depth_range } else { [0.0, 1.0] };
                        let ov = vk::Viewport { x: vp_r[0], y: vp_r[1] + vp_r[3], width: vp_r[2], height: -vp_r[3], min_depth: dr[0], max_depth: dr[1] };
                        self.dev.raw.cmd_set_viewport(batch.cb, 0, &[ov]);
                        bound.viewport_overridden = true;
                    } else if bound.viewport_overridden {
                        self.dev.raw.cmd_set_viewport(batch.cb, 0, &[viewport]);
                        bound.viewport_overridden = false;
                    }
                }
                let dynamic = p.pipeline.program.dynamic.len();
                // (a view of the pass binds the set with its own pass block, below)
                if !viewed || p.pass_offset.is_none() {
                    self.dev.raw.cmd_bind_descriptor_sets(batch.cb, vk::PipelineBindPoint::GRAPHICS, p.pipeline.program.layout, 0, &[p.descriptors], &p.offsets[..dynamic]);
                    s.stats.binds += 1;
                }
                let storage = &p.pipeline.program.storage;
                writes_storage |= storage.iter().any(|b| b.writable != 0);
                if d.storage_buffers.len as usize != storage.len() { s.bad(); s.stats.skipped_draws += 1; continue; }
                push.clear();
                push.resize(p.pipeline.program.desc.storage_push_size as usize, 0);
                let mut valid = true;
                for (i, binding) in storage.iter().enumerate() {
                    let id = id_at(view.arena, d.storage_buffers, i);
                    let Some(buffer) = buf_map.and_then(|m| m.get(id.index)).filter(|b| b.gen == id.gen).map(|b| b.buffer.clone()) else { valid = false; break; };
                    let address = self.dev.raw.get_buffer_device_address(&vk::BufferDeviceAddressInfo::default().buffer(buffer.buffer));
                    push[binding.offset as usize..binding.offset as usize + 8].copy_from_slice(&address.to_le_bytes());
                    batch.buffers.push(buffer);
                    s.ledger.touch(Kind::Buffer, id.index, id.gen, s.frame, now);
                }
                if !valid { s.bad(); s.stats.skipped_draws += 1; continue; }
                if !push.is_empty() {
                    self.dev.raw.cmd_push_constants(batch.cb, p.pipeline.program.layout, vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT, 0, push);
                    s.stats.binds += 1;
                }
                if d.inst_ranges.len != 0 && read_pairs(view.arena, d.inst_ranges).count() != d.inst_ranges.len as usize { s.bad(); s.stats.skipped_draws += 1; continue; }
                if let Some(o) = &mut occlusion {
                    if !o.count(&self.dev, batch.cb, p.query().map(|(_, query)| query)) { s.bad(); }
                }
                let bad_before = s.stats.bad_args;
                let mut drew = false;
                for (vi, scissor) in scissors.iter() {
                    if viewed {
                        // the view's rect is its viewport, its block of the pass uniforms is bound
                        if bound.view != Some(*vi) {
                            let r = pviews[*vi].rect;
                            let viewport = vk::Viewport { x: r[0] - offset[0] as f32, y: r[1] + r[3] - offset[1] as f32, width: r[2], height: -r[3], min_depth: 0.0, max_depth: 1.0 };
                            self.dev.raw.cmd_set_viewport(batch.cb, 0, &[viewport]);
                            bound.view = Some(*vi);
                        }
                        if let Some(at) = p.pass_offset {
                            let mut offsets = p.offsets;
                            offsets[at] = view_at[*vi];
                            self.dev.raw.cmd_bind_descriptor_sets(batch.cb, vk::PipelineBindPoint::GRAPHICS, p.pipeline.program.layout, 0, &[p.descriptors], &offsets[..dynamic]);
                            s.stats.binds += 1;
                        }
                    }
                    let rect = (scissor.offset.x, scissor.offset.y, scissor.extent.width, scissor.extent.height);
                    if bound.scissor != Some(rect) {
                        self.dev.raw.cmd_set_scissor(batch.cb, 0, std::slice::from_ref(scissor));
                        bound.scissor = Some(rect);
                    }
                    let base_vertex = p.ext.map_or(0, |e| e.base_vertex);
                    let non_indexed = d.flags & Draw::NON_INDEXED != 0;
                    let whole = (d.inst_ranges.len == 0).then_some([0, d.inst.count]);
                    for [start, count] in whole.into_iter().chain(read_pairs(view.arena, d.inst_ranges)) {
                        if start.checked_add(count).is_none_or(|end| end > d.inst.count) { s.bad(); continue; }
                        let Some(first) = p.first_instance.checked_add(start) else { s.bad(); continue; };
                        if non_indexed {
                            self.dev.raw.cmd_draw(batch.cb, d.index[1], count, d.index[0], first);
                        } else {
                            self.dev.raw.cmd_draw_indexed(batch.cb, d.index[1], count, d.index[0], base_vertex, first);
                        }
                        drew |= count != 0;
                    }
                }
                if s.stats.bad_args != bad_before {
                    s.stats.skipped_draws += 1;
                } else if drew {
                    if let Some(counts) = pick_draws.as_deref_mut() { counts.issued += 1; }
                }
            }
            if let Some(o) = &mut occlusion { o.stop(&self.dev, batch.cb); }
            self.dev.raw.cmd_end_render_pass(batch.cb);
            if let Some(o) = occlusion { o.store(batch); }
            // whatever reads those buffers next (a draw, a dispatch, a copy) sees the writes
            if writes_storage { super::compute::barrier(batch); }
            for image in self.draw_memo.stored.drain(..) { image.transition(batch.cb, image.sampled_layout()); }
            if let Some(q) = split_q { batch.stamp(q + 2 + 2 * runs.len() as u32 - 1); }
            if let Some(q) = whole_q { batch.stamp(q + 1); }
        }
        split_runs.close(records.len() as u32);
        if let Some(key) = prof_key {
            let formats: Vec<(u8, u32)> = colors.iter().map(|(i, c)| (slots[*i].load, c.desc.format)).collect();
            let (attach, bytes) = prof::describe_attachments(pass, &formats, depth.as_ref().map(|d| d.desc.format), v[2] as u64 * v[3] as u64);
            let timed = split_q.is_some() || whole_q.is_some();
            let pi = gpu_prof::record_pass(key, s, s.id, pass.name, pick, v[2] as u32, v[3] as u32, &attach, bytes, &records, timed, |pipeline| {
                pipe_map.and_then(|m| m.get(pipeline.index)).map(|p| ShaderFacts { name: gpu_prof::shader_name(s, &p.desc), stats: None, source: None })
            });
            if let (Some(pi), Some(p)) = (pi.filter(|_| timed), batch.prof.as_mut()) {
                p.passes.push(ProfPass { pass: pi, query: whole_q, split: split_q.map(|_| split_runs) });
            }
        }
        // the kept image holds all of this frame now, unless some of its draws were left out
        if retained {
            if s.stats.skipped_draws == skipped_before && ablate.is_none() {
                self.damage_base.insert(base, (s.id, Arc::downgrade(&colors[0].1), s.frame));
            } else {
                self.damage_base.remove(&base);
            }
        }
        for (i, color) in colors {
            if !pick && slots[i].mip == 0 && color.desc.auto_mips() { self.generate_mips(&color, slots[i].layer, batch); }
            color.transition(batch.cb, color.sampled_layout());
            batch.rendered(&color);
        }
        if let Some(depth) = depth { depth.transition(batch.cb, depth.sampled_layout()); }
        if partial && damage_check() {
            if let Some(image) = window.clone() {
                self.check_partial_repaint(s, target, pass, frame_size, draws, view, uniforms, batch, now, deps, &image, damage_mask.unwrap_or(0));
            }
        }
        if hosted {
            self.win.insert(s.id, target.index, Texture { gen: target.gen, image: window.as_ref().unwrap().clone(), painted: 0 });
            self.hosted_sizes.insert((s.id, target.index), size);
        }
        #[cfg(target_os = "linux")]
        if window.is_some() { self.window_px = size; }
        Ok(window)
    }

    /// The damage check: the pass we just repainted partially into `image` is rendered whole into an image
    /// of its own too, and the two pictures are compared once the GPU is done with them.
    #[allow(clippy::too_many_arguments)]
    fn check_partial_repaint(&mut self, s: &mut Session, target: Id, pass: &Pass, frame_size: [u32; 2], draws: &[Draw], view: &CmdView, uniforms: PacketUniforms<'_>,
        batch: &mut Batch, now: u64, deps: &mut Vec<LentRef>, image: &Arc<Image>, damage_mask: u32) {
        let (w, h, fmt) = (image.desc.w, image.desc.h, image.desc.format);
        let len = w as u64 * h as u64 * format::texel_bytes(fmt);
        // an image and staging buffer an earlier check is done with, so checking every frame doesn't run the GPU out of memory
        let fits = |i: &Arc<Image>| [i.desc.w, i.desc.h, i.desc.format] == [w, h, fmt];
        self.damage_checks.retain(|(i, b)| fits(i) || Arc::strong_count(i) > 1 || Arc::strong_count(b) > 1);
        let free = self.damage_checks.iter().find(|(i, b)| fits(i) && Arc::strong_count(i) == 1 && Arc::strong_count(b) == 1).cloned();
        let (whole, staging) = match free {
            Some(pair) => pair,
            None if self.damage_checks.len() >= DAMAGE_CHECKS_IN_FLIGHT => {
                DAMAGE_SKIPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return;
            }
            None => {
                let whole = Image::new(self.dev.clone(), TextureObj { format: fmt, w, h, depth: 1, mips: 1,
                    usage: usage::RENDER_TARGET | usage::SAMPLED, bytes: 0, imported: false, uploaded: 0, lent: None });
                match (whole, Buffer::scratch(self.dev.clone(), crate::ledger::Pool::Staging, len * 2, vk::BufferUsageFlags::TRANSFER_DST)) {
                    (Ok(whole), Ok(staging)) => { self.damage_checks.push((whole.clone(), staging.clone())); (whole, staging) }
                    (Err(e), _) | (_, Err(e)) => { eprintln!("[hal-damage-check] {e}"); return; }
                }
            }
        };
        let full = Pass { damage: Range::default(), damage_since: 0, ..*pass };
        if let Err(e) = self.encode_pass(s, target, true, None, &full, frame_size, draws, view, uniforms, batch, now, deps, Some((&whole, [0, 0]))) {
            eprintln!("[hal-damage-check] whole repaint: {e}");
            return;
        }
        let layers = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
        for (i, source) in [image, &whole].into_iter().enumerate() {
            source.transition(batch.cb, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
            let copy = vk::BufferImageCopy::default().buffer_offset(i as u64 * len).image_subresource(layers)
                .image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
            unsafe { self.dev.raw.cmd_copy_image_to_buffer(batch.cb, source.image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, staging.buffer, &[copy]); }
            source.transition(batch.cb, source.sampled_layout());
        }
        unsafe {
            self.dev.raw.cmd_pipeline_barrier(batch.cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::HOST, vk::DependencyFlags::empty(),
                &[vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::HOST_READ)], &[], &[]);
        }
        batch.images.push(whole);
        batch.buffers.push(staging.clone());
        let (frame, damage) = (s.frame, read_rects(view.arena, pass.damage).collect::<Vec<_>>());
        // the draws the partial repaint left out, so a difference can name the ones over it
        let left_out: Vec<(String, u32, u32, [f32; 4])> = draws.iter().filter(|d| d.index[1] != 0 && d.inst.count != 0 && d.damage & damage_mask == 0)
            .map(|d| (self.pipe.get(s.id, d.pipeline.index).map_or_else(|| "?".into(), |p| gpu_prof::shader_name(s, &p.desc)), d.list, d.item, d.bounds))
            .collect();
        let texel = format::texel_bytes(fmt) as usize;
        batch.tickets.push(Ticket::FrameCap { staging, len: len as usize * 2, done: Box::new(move |bytes| {
            let Some(bytes) = bytes else { return };
            let (partial, whole) = bytes.split_at(bytes.len() / 2);
            let mut differ = 0u64;
            let mut bbox = [u32::MAX, u32::MAX, 0, 0];
            let mut first = None;
            if partial != whole {
                for (i, (a, b)) in partial.chunks_exact(texel).zip(whole.chunks_exact(texel)).enumerate() {
                    if a != b {
                        let (x, y) = (i as u32 % w, i as u32 / w);
                        first.get_or_insert((x, y, a.to_vec(), b.to_vec()));
                        differ += 1;
                        bbox = [bbox[0].min(x), bbox[1].min(y), bbox[2].max(x + 1), bbox[3].max(y + 1)];
                    }
                }
            }
            let checked = DAMAGE_CHECKED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            let wrong = DAMAGE_WRONG.fetch_add((differ != 0) as u64, std::sync::atomic::Ordering::Relaxed) + (differ != 0) as u64;
            if differ != 0 {
                let over: Vec<_> = left_out.iter().filter(|(.., b)| b.iter().any(|v| v.is_nan())
                    || (b[0] < bbox[2] as f32 && b[0] + b[2] > bbox[0] as f32 && b[1] < bbox[3] as f32 && b[1] + b[3] > bbox[1] as f32)).collect();
                eprintln!("[hal-damage-check] frame {frame}: {differ} pixels differ from a whole repaint, within {bbox:?} (x0, y0, x1, y1); damage {damage:?}");
                eprintln!("[hal-damage-check] first at {first:?} (x, y, partial, whole); left out over it (shader, list, item, bounds): {over:?}");
            }
            if differ != 0 || checked.is_multiple_of(120) {
                let skipped = DAMAGE_SKIPPED.load(std::sync::atomic::Ordering::Relaxed);
                eprintln!("[hal-damage-check] {checked} partial frames checked, {wrong} differed, {skipped} not checked while earlier checks ran");
            }
        }) });
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare(&mut self, s: &mut Session, pass: &Pass, d: &Draw, levels: Range, ext: Option<DrawExt>, arena: &[u8], pick: bool, render_pass: &RenderPass, attachments: &[Arc<Image>],
        uniforms: PacketUniforms<'_>, batch: &mut Batch, now: u64, deps: &mut Vec<LentRef>) -> Result<Option<Prepared>, String> {
        let (mut bins, mut images) = (std::mem::take(&mut self.draw_bins), std::mem::take(&mut self.draw_images));
        bins.clear(); images.clear();
        let prepared = self.prepare_with(s, pass, d, levels, ext, arena, pick, render_pass, attachments, uniforms, batch, now, deps, &mut bins, &mut images);
        (self.draw_bins, self.draw_images) = (bins, images);
        prepared
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_with(&mut self, s: &mut Session, pass: &Pass, d: &Draw, levels: Range, ext: Option<DrawExt>, arena: &[u8], pick: bool, render_pass: &RenderPass, attachments: &[Arc<Image>],
        uniforms: PacketUniforms<'_>, batch: &mut Batch, now: u64, deps: &mut Vec<LentRef>, bins: &mut Vec<BufferBinding>,
        images: &mut Vec<ImageBinding>) -> Result<Option<Prepared>, String> {
        let (tex_ids, tex_levels, pick_ids) = (id_bytes(arena, d.tex), id_bytes(arena, levels), id_bytes(arena, d.pick_tex));
        // an earlier draw of the pass named the same textures: their lent state is known and
        // their parents' frames are among the deps
        let memo = &self.draw_memo.images;
        let same_textures = memo.held && memo.tex == tex_ids && memo.levels == tex_levels && memo.pick_tex == pick_ids;
        if !same_textures {
            for id in read_ids(arena, d.tex).chain(read_ids(arena, d.pick_tex)) {
                match exec::lent_state(s, s.id, id) {
                    LentState::Own => {}, LentState::Lent(l) => { if !deps.contains(&l) { deps.push(l); } },
                    LentState::Dead => { s.stats.stale_lent_draws += 1; s.stale(); return Ok(None); }
                }
            }
        }
        let stencil_ref = ext.filter(|e| e.flags & draw_ext_flags::HAS_STENCIL_REF != 0).map_or(0, |e| (e.stencil_ref & 0xff) as u8);
        let blend_color = ext.filter(|e| e.flags & draw_ext_flags::HAS_BLEND_COLOR != 0).map_or([0.0; 4], |e| e.blend_color);
        let pipe_key = (d.pipeline, d.flags, render_pass.raw);
        let held = if ext.is_none() { self.draw_memo.pipeline.as_ref().filter(|m| m.key == pipe_key).map(|m| m.pipeline.clone()) } else { None };
        let same_pipeline = held.is_some();
        let pipeline = match held {
            Some(held) => held,
            None => {
                let Some(state) = self.pipe.get(s.id, d.pipeline.index).filter(|p| p.gen == d.pipeline.gen).map(|p| p.state.clone()) else { s.stale(); return Ok(None) };
                // video slots: the samplers their bound images need (a decoder's external-format
                // picture its conversion's) pick the program
                let mut video: Vec<super::device::VideoSampler> = Vec::new();
                for (i, shape) in state.src.code.textures.iter().enumerate() {
                    if *shape != super::pipeline::VIDEO_SHAPE { continue; }
                    let picture = self.resolve(s, id_at(arena, d.tex, i)).filter(|image| image.video.conversion != vk::SamplerYcbcrConversion::null());
                    video.push(match picture { Some(image) => image.video, None => self.dev.video_sampler(0, None)? });
                }
                let selected = if video.is_empty() { state.select_ext(render_pass, d.flags, stencil_ref, blend_color) } else { state.select_video(render_pass, d.flags, &video) };
                let Some(pipeline) = selected else {
                    // its program still compiles: it goes before the compiles no frame waits for
                    if state.program.get().is_none() { super::Compilers::waited(&state.rank); }
                    return Ok(None)
                };
                pipeline
            }
        };
        crate::compute::validate_draw(s, d, arena, &pipeline.program.storage)?;
        let p = &pipeline.program;
        // (a program with video slots picks its pipeline by the pictures bound: never kept)
        let keep = p.video.is_empty() && ext.is_none();
        let buf_map = self.buf.session(s.id);
        let buffer = |id: Id| buf_map.and_then(|m| m.get(id.index)).filter(|b| b.gen == id.gen).map(|b| b.buffer.clone());
        let same = |held: &Option<(Id, Arc<Buffer>)>, id: Id| held.as_ref().filter(|(at, _)| *at == id).map(|(_, b)| b.clone());
        let (held_vertex, held_index) = (same(&self.draw_memo.vb, d.vb), same(&self.draw_memo.ib, d.ib));
        let (same_vertex, same_index) = (held_vertex.is_some(), held_index.is_some());
        let held_inst = same(&self.draw_memo.inst, d.inst.id);
        let same_inst = held_inst.is_some();
        let mut new_inst = None;
        let vertex = if d.vb.is_none() {
            None
        } else {
            Some(match held_vertex { Some(b) => b, None => buffer(d.vb).ok_or("missing vertex buffer")? })
        };
        let index = if d.flags & Draw::NON_INDEXED != 0 {
            None
        } else {
            let idx = match held_index { Some(b) => b, None => buffer(d.ib).ok_or("missing index buffer")? };
            let width = if d.flags & Draw::INDEX_U32 != 0 { 4 } else { 2 };
            if (d.index[0] as u64 + d.index[1] as u64) * width > idx.size { return Err("index range exceeds buffer".into()); }
            Some(idx)
        };
        let mut first_instance = 0;
        let mut offsets = [0u32; MAX_DYNAMIC];
        if d.inst.id.is_none() && p.code.instance_binding != ABSENT { return Err("a draw without instance data for a pipeline that reads instances".into()); }
        if !d.inst.id.is_none() && p.code.instance_binding != ABSENT {
            let stride = p.desc.instance_stride as u64 * 4;
            let max_range = self.dev.properties.limits.max_storage_buffer_range as u64;
            let buffer = match held_inst {
                Some(b) => b,
                None => buffer(d.inst.id).ok_or_else(|| {
                    let held = buf_map.and_then(|m| m.get(d.inst.id.index)).map_or("nothing".to_string(), |b| format!("generation {}", b.gen));
                    format!("missing instance buffer {}.{} of session {}: the backend holds {held} at that index", d.inst.id.index, d.inst.id.gen, s.id)
                })?,
            };
            let end = (d.inst.off as u64 + d.inst.count as u64).checked_mul(stride).ok_or("instance range overflow")?;
            if stride == 0 || end > buffer.size { return Err("instance range exceeds storage".into()); }
            if buffer.size > max_range { return Err("instance storage exceeds device range".into()); }
            first_instance = d.inst.off;
            bins.push((p.code.instance_binding, vk::DescriptorType::STORAGE_BUFFER_DYNAMIC, vk::DescriptorBufferInfo::default().buffer(buffer.buffer).range(buffer.size), buffer.serial));
            // (the pass's first draw from this buffer put it in the batch)
            if !same_inst {
                batch.buffers.push(buffer.clone());
                new_inst = Some(buffer);
            }
        }
        let max_range = self.dev.properties.limits.max_uniform_buffer_range;
        let bind_range = |len: u32| -> Result<u64, String> {
            if len > max_range { return Err("invalid uniform block size".into()); }
            let stride = len.max(16).checked_next_multiple_of(uniforms.align).ok_or("uniform block size overflow")?;
            Ok(u64::from(stride.min(max_range)))
        };
        let mut pass_offset = None;
        if d.uniforms.iter().any(|&r| exec::uniform_slice(uniforms.stream, r, uniforms.align).is_none()) {
            return Err("invalid uniform range".into());
        }
        for (which, source) in [(pipeline_binding::PASS, pass.uniforms), (pipeline_binding::DRAW_CALL, d.uniforms[0]),
            (pipeline_binding::DRAW_LIST, d.uniforms[1]), (pipeline_binding::DYN, d.uniforms[2]), (pipeline_binding::SCOPE, d.uniforms[3])] {
            let slot = p.bindings[which]; if slot == ABSENT { continue; }
            let (buffer, serial, at, range) = if source.is_empty() {
                let zero = self.zero_uniform_buffer()?;
                let binding = (zero.buffer, zero.serial, 0, zero.size);
                batch.buffers.push(zero);
                binding
            } else {
                let placed = uniforms.placed;
                (placed.buffer, placed.serial, placed.at + u64::from(source.off), bind_range(source.len)?)
            };
            dynamic_offset(p, &mut offsets, slot, at)?;
            if which == pipeline_binding::PASS { pass_offset = p.dynamic.iter().position(|b| *b == slot); }
            bins.push((slot, vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC, vk::DescriptorBufferInfo::default().buffer(buffer).range(range), serial));
        }
        for (i, slot) in p.bindings[pipeline_binding::BUFFERS..].iter().enumerate() {
            if *slot == ABSENT { continue; }
            let id = if i < 4 { d.ubufs[i] } else { ext.map_or(Id::NONE, |e| id_at(arena, e.ubufs_extra, i - 4)) };
            let b = self.buf.get(s.id, id.index).filter(|b| b.gen == id.gen).ok_or("missing custom uniform buffer")?;
            if b.buffer.size > self.dev.properties.limits.max_uniform_buffer_range as u64 { return Err("uniform buffer exceeds device range".into()); }
            bins.push((*slot, vk::DescriptorType::UNIFORM_BUFFER, vk::DescriptorBufferInfo::default().buffer(b.buffer.buffer).range(b.buffer.size), b.buffer.serial));
            batch.buffers.push(b.buffer.clone());
        }
        // the image descriptors (textures, pick twins, the depth fallback, the samplers) of an
        // earlier draw of the pass with this program and these textures: resolved, readied
        // for sampling and kept by the batch then
        let program = Arc::as_ptr(p) as usize;
        let mut pick_mask = 0u32;
        let memo = &self.draw_memo.images;
        let same_images = keep && same_textures && memo.program == program && memo.pick == pick;
        if same_images {
            images.extend_from_slice(&memo.images);
            pick_mask = memo.pick_mask;
        } else {
            let mut video_slot = 0usize;
            // the bound textures whose format the device cannot filter (bit i: texture i; `high`:
            // one past bit 31): the samplers that read them read through their blend-free twins
            let (mut unfiltered, mut high) = (0u32, false);
            for (i, shape) in p.code.textures.iter().enumerate() {
                let id = id_at(arena, d.tex, i);
                let levels = pair_at(arena, levels, i).unwrap_or_default();
                let slot = p.code.texture_base + i as u32;
                if *shape == TEXTURE_SHAPE_STORAGE {
                    let image = self.resolve(s, id).ok_or("missing storage image")?;
                    self.bind_storage_image(s, id, image, levels[0], slot, attachments, batch, now, images)?;
                    continue;
                }
                // An imported texture without storage yet (a video/camera target before its first
                // frame, or its RGBA target while the frames come as YUV planes) samples the
                // fallback, as on Metal; failing the draw blanked the whole video.
                let image = match self.resolve(s, id) {
                    _ if id.is_none() => self.fallback_image(*shape, batch)?,
                    Some(image) => image,
                    None if s.textures.get(s.id, id).is_ok_and(|t| t.val.imported && t.val.lent.is_none()) => self.fallback_image(*shape, batch)?,
                    // a texture waiting for device memory (`gpu_pressure`) samples the fallback
                    // until its app makes it again
                    None if self.pressure.is_starved(s.id, id) => self.fallback_image(*shape, batch)?,
                    None => return Err("missing sampled texture".into()),
                };
                // a video slot: a combined image sampler with the program's (immutable) sampler
                let sampler = if *shape == super::pipeline::VIDEO_SHAPE {
                    video_slot += 1;
                    let v = p.video.get(video_slot - 1).ok_or("a video slot without its sampler")?;
                    if image.video != *v && image.video.conversion != vk::SamplerYcbcrConversion::null() { return Err("a video picture bound with another conversion's program".into()); }
                    Some(v.sampler)
                } else { None };
                if sampler.is_none() && !super::resources::format_features(&self.dev, image.desc.format).contains(vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR) {
                    if i < 32 { unfiltered |= 1 << i } else { high = true }
                }
                self.bind_image(s, id, image, (*shape, levels), slot, attachments, batch, now, images, sampler)?;
                if pick && p.code.pick_texture_base != ABSENT {
                    let twin_id = id_at(arena, d.pick_tex, i);
                    let twin = self.resolve(s, twin_id);
                    if twin.is_some() { pick_mask |= 1 << i; }
                    let twin = match twin { Some(t) => t, None => self.fallback_image(0, batch)? };
                    if !matches!(twin.desc.format, format::RGBA8 | format::BGRA8) { return Err("pick twins require RGBA8/BGRA8".into()); }
                    self.bind_image(s, twin_id, twin, (0, [0; 2]), p.code.pick_texture_base + i as u32, attachments, batch, now, images, None)?;
                }
            }
            if p.code.depth_binding != ABSENT {
                // the multiview stages declare the XR depth as an array (a layer per view)
                let shape = if pass_views(pass) > 1 { 4 } else { 3 };
                let image = self.fallback_image(shape, batch)?;
                images.push((p.code.depth_binding, vk::DescriptorType::SAMPLED_IMAGE, vk::DescriptorImageInfo::default().image_view(image.sample_view(shape, [0; 2])?).image_layout(image.sampled_layout()), image.serial));
                batch.images.push(image);
            }
            // a draw that names its samplers (a web page's) binds those in place of the program's
            let mut own = ext.map(|e| read_samplers(arena, e.samplers));
            for (i, sampler) in p.samplers.iter().enumerate() {
                let reads = p.code.sampler_textures.get(i).copied().unwrap_or(u32::MAX);
                let reads_unfiltered = reads & unfiltered != 0 || (high && reads == u32::MAX);
                let sampler = match (own.as_mut().and_then(Iterator::next), &p.code.samplers[i]) {
                    (Some(desc), code) => {
                        let desc = super::pipeline::draw_sampler_for(desc, code);
                        self.dev.draw_sampler(desc, reads_unfiltered && super::pipeline::draw_sampler_blends(&desc))?
                    }
                    (None, desc) if reads_unfiltered && super::pipeline::blends(desc) => self.dev.unfiltered_sampler(desc)?,
                    (None, _) => *sampler,
                };
                images.push((p.code.sampler_base + i as u32, vk::DescriptorType::SAMPLER, vk::DescriptorImageInfo::default().sampler(sampler), 0));
            }
        }
        if p.code.pick_binding != ABSENT {
            let mut bytes = [0u8; 16];
            bytes[..4].copy_from_slice(&d.pick.to_le_bytes());
            bytes[4..8].copy_from_slice(&pick_mask.to_le_bytes());
            let placed = batch.put_pick(bytes)?;
            dynamic_offset(p, &mut offsets, p.code.pick_binding, placed.at)?;
            bins.push((p.code.pick_binding, vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC, vk::DescriptorBufferInfo::default().buffer(placed.buffer).range(16), placed.serial));
        }
        // A set written for an earlier draw (this frame's or an earlier one's) with the same
        // buffers, images and samplers serves this draw too: the arena bindings differ only in
        // their dynamic offsets.
        let (set, fresh) = self.kept.set(&self.dev, &mut batch.generations, p, bins, images)?;
        if fresh { self.write_set(s, set, bins, images); }
        // (what an earlier draw of the pass named is touched this frame already)
        if !same_pipeline { s.ledger.touch(Kind::Pipeline, d.pipeline.index, d.pipeline.gen, s.frame, now); }
        let named = [(d.vb, same_vertex), (d.ib, same_index), (d.inst.id, same_inst)].into_iter().chain(d.ubufs.map(|id| (id, false)));
        for (id, _) in named.filter(|(id, same)| !*same && !id.is_none()) { s.ledger.touch(Kind::Buffer, id.index, id.gen, s.frame, now); }
        #[cfg(target_os = "linux")]
        if !same_images { for i in 0..p.code.textures.len() { self.native_apps.sample(s.id, id_at(arena, d.tex, i)); } }
        let memo = &mut self.draw_memo;
        if keep {
            if !same_pipeline { memo.pipeline = Some(PipelineMemo { key: pipe_key, pipeline: pipeline.clone() }); }
            if !same_images {
                let m = &mut memo.images;
                (m.held, m.program, m.pick, m.pick_mask) = (true, program, pick, pick_mask);
                m.tex.clear(); m.tex.extend_from_slice(tex_ids);
                m.levels.clear(); m.levels.extend_from_slice(tex_levels);
                m.pick_tex.clear(); m.pick_tex.extend_from_slice(pick_ids);
                m.images.clear(); m.images.extend_from_slice(images);
            }
        }
        if !same_vertex { if let Some(v) = &vertex { memo.vb = Some((d.vb, v.clone())); } }
        if !same_index { if let Some(idx) = &index { memo.ib = Some((d.ib, idx.clone())); } }
        if let Some(b) = new_inst { memo.inst = Some((d.inst.id, b)); }
        Ok(Some(Prepared { pipeline, vertex, index, descriptors: set, offsets, pass_offset, first_instance, ext }))
    }

    fn write_set(&self, s: &mut Session, set: vk::DescriptorSet, bins: &[BufferBinding], images: &[ImageBinding]) {
        // written from a stack chunk: one call for a usual draw, no allocation
        let writes = bins.iter().map(|(slot, ty, info, _)| vk::WriteDescriptorSet::default().dst_set(set).dst_binding(*slot)
            .descriptor_type(*ty).buffer_info(std::slice::from_ref(info)))
            .chain(images.iter().map(|(slot, ty, info, _)| vk::WriteDescriptorSet::default().dst_set(set).dst_binding(*slot)
            .descriptor_type(*ty).image_info(std::slice::from_ref(info))));
        let mut chunk = [vk::WriteDescriptorSet::default(); 32];
        let mut n = 0;
        for w in writes {
            chunk[n] = w; n += 1;
            if n == chunk.len() {
                unsafe { self.dev.raw.update_descriptor_sets(&chunk, &[]); }
                s.stats.set_writes += n as u64;
                n = 0;
            }
        }
        if n > 0 {
            unsafe { self.dev.raw.update_descriptor_sets(&chunk[..n], &[]); }
            s.stats.set_writes += n as u64;
        }
    }

    /// `sampler`: a video slot's (a combined image sampler), else a plain sampled image.
    #[allow(clippy::too_many_arguments)]
    fn bind_image(&self, s: &mut Session, id: Id, image: Arc<Image>, (shape, levels): (u32, [u32; 2]), slot: u32, attachments: &[Arc<Image>], batch: &mut Batch, now: u64,
        images: &mut Vec<ImageBinding>, sampler: Option<vk::Sampler>) -> Result<(), String> {
        if attachments.iter().any(|a| Arc::ptr_eq(a, &image)) { return Err("attachment feedback requires a separate pass".into()); }
        if self.draw_memo.stored.iter().any(|i| Arc::ptr_eq(i, &image)) { return Err("a pass samples an image it stores to".into()); }
        let view = image.sample_view(shape, levels)?;
        image.to_sampled(batch.cb);
        let info = vk::DescriptorImageInfo::default().image_view(view).image_layout(image.sampled_layout());
        match sampler {
            Some(sampler) => images.push((slot, vk::DescriptorType::COMBINED_IMAGE_SAMPLER, info.sampler(sampler), image.serial)),
            None => images.push((slot, vk::DescriptorType::SAMPLED_IMAGE, info, image.serial)),
        }
        batch.images.push(image);
        if !id.is_none() { s.ledger.touch(Kind::Texture, id.index, id.gen, s.frame, now); }
        Ok(())
    }

    /// Readies `level` of `image` for the pass's fragment stages to store into.
    #[allow(clippy::too_many_arguments)]
    fn bind_storage_image(&mut self, s: &mut Session, id: Id, image: Arc<Image>, level: u32, slot: u32, attachments: &[Arc<Image>], batch: &mut Batch, now: u64,
        images: &mut Vec<ImageBinding>) -> Result<(), String> {
        if attachments.iter().any(|a| Arc::ptr_eq(a, &image)) { return Err("a pass stores to its own attachment".into()); }
        let view = image.storage_view(level)?;
        if !self.draw_memo.stored.iter().any(|i| Arc::ptr_eq(i, &image)) {
            image.transition(batch.cb, vk::ImageLayout::GENERAL);
            self.draw_memo.stored.push(image.clone());
        }
        images.push((slot, vk::DescriptorType::STORAGE_IMAGE, vk::DescriptorImageInfo::default().image_view(view).image_layout(vk::ImageLayout::GENERAL), image.serial));
        batch.images.push(image);
        s.ledger.touch(Kind::Texture, id.index, id.gen, s.frame, now);
        Ok(())
    }

    pub(super) fn generate_mips(&self, image: &Image, layer: u32, batch: &mut Batch) {
        let features = super::resources::format_features(&self.dev, image.desc.format);
        let filter = if features.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR) { vk::Filter::LINEAR } else { vk::Filter::NEAREST };
        let (w, h) = (image.desc.w, image.desc.h);
        // every level reads the one above: about a third of level 0, read and written
        let bytes = w as u64 * h as u64 * format::texel_bytes(image.desc.format) * 2 / 3 * 2;
        timed_copy(batch, "mipmaps", w, h, bytes, |batch| {
            image.transition(batch.cb, vk::ImageLayout::GENERAL);
            for level in 1..image.desc.mips {
                let sub = |mip| vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).mip_level(mip).base_array_layer(layer).layer_count(1);
                let size = |mip: u32| vk::Offset3D { x: (w >> mip).max(1) as i32, y: (h >> mip).max(1) as i32, z: 1 };
                let blit = vk::ImageBlit::default().src_subresource(sub(level - 1)).src_offsets([vk::Offset3D::default(), size(level - 1)])
                    .dst_subresource(sub(level)).dst_offsets([vk::Offset3D::default(), size(level)]);
                unsafe { self.dev.raw.cmd_blit_image(batch.cb, image.image, vk::ImageLayout::GENERAL, image.image, vk::ImageLayout::GENERAL, &[blit], filter); }
                image.transition(batch.cb, vk::ImageLayout::GENERAL);
            }
        });
    }
}

static DAMAGE_CHECKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DAMAGE_WRONG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DAMAGE_SKIPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// About as many frames as the GPU has in flight.
const DAMAGE_CHECKS_IN_FLIGHT: usize = 3;

/// `MAKEPAD_DAMAGE_CHECK=1` (on Android, `setprop debug.makepad.damage_check 1`): every partial repaint
/// is rendered whole too and the two compared (`Vulkan::check_partial_repaint`).
fn damage_check() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        #[cfg(target_os = "android")]
        if let Some(value) = crate::backend::android::xr::system_property("debug.makepad.damage_check") {
            return value == "1";
        }
        relax_api::env::var_os("MAKEPAD_DAMAGE_CHECK").is_some_and(|v| v == "1")
    })
}

/// `MAKEPAD_FRAME_STAMP=1`: stamp every frame handed to a host compositor (`Vulkan::stamp_frame`).
#[cfg(target_os = "linux")]
fn frame_stamp() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| relax_api::env::var_os("MAKEPAD_FRAME_STAMP").is_some_and(|v| v == "1"))
}

/// Immutable pictures of the same submission as the eyes. Later draws can change a
/// texture or its layout before the presentation thread consumes this frame.
#[cfg(target_os = "android")]
pub struct XrImages {
    pub layers: crate::xr_layers::Layers,
    pub quads: [Option<Arc<Image>>; crate::xr_layers::MAX_XR_QUADS],
    pub depth: Option<Arc<Image>>,
    pub motion: Option<Arc<Image>>,
    pub warp_depth: Option<Arc<Image>>,
}

#[cfg(target_os = "android")]
#[derive(Default)]
pub(super) struct XrCopies {
    pub pending: Option<crate::xr_layers::Layers>,
    // A cached copy survives a dropped frame: the next frame still brings its pixels.
    quads: [Option<(Id, u64, Arc<Image>)>; crate::xr_layers::MAX_XR_QUADS],
    pools: [Vec<Arc<Image>>; crate::xr_layers::MAX_XR_QUADS + 3],
}

#[cfg(target_os = "android")]
impl XrCopies {
    fn capture(&mut self, gpu: &mut Vulkan, s: &mut Session, layers: crate::xr_layers::Layers, batch: &mut Batch) -> XrImages {
        use crate::xr_layers::{valid_planes, valid_pose, MAX_XR_QUADS};
        let mut snapshot = |slot: usize, id: Id, format: u32| -> Option<Arc<Image>> {
            let pool = &mut self.pools[slot];
            if id.is_none() { pool.clear(); return None; }
            let source = gpu.resolve(s, id)?;
            let t = &source.desc;
            if t.format != format || t.imported || t.usage & usage::RENDER_TARGET == 0
                || t.usage & usage::SAMPLED == 0 || t.depth > 2 || (slot < MAX_XR_QUADS && t.depth != 1) { return None; }
            pool.retain(|image| (image.desc.w, image.desc.h, image.desc.depth) == (t.w, t.h, t.depth));
            let image = if let Some(free) = pool.iter().find(|image| Arc::strong_count(image) == 1) {
                free.clone()
            } else {
                let image = Image::new(gpu.dev.clone(), TextureObj { format, w: t.w, h: t.h,
                    depth: t.depth, mips: 1, usage: usage::RENDER_TARGET | usage::SAMPLED, bytes: 0,
                    imported: false, uploaded: 0, lent: None }).map_err(|e| eprintln!("[hal-vulkan] XR image: {e}")).ok()?.in_pool(Pool::WindowCopies);
                pool.push(image.clone());
                image
            };
            trim_spares(pool, &image, SCANOUT_SPARES);
            gpu.copy_image("XR compositor copy", &source, &image, batch);
            Some(image)
        };
        let quads = std::array::from_fn(|i| {
            let q = layers.quads[i];
            let cached = &mut self.quads[i];
            if !valid_pose(q.pose) || !q.size_m.iter().all(|m| m.is_finite() && *m > 0.) || q.texture.is_none() {
                *cached = None;
                return snapshot(i, Id::NONE, format::BGRA8);
            }
            if let Some((id, revision, image)) = cached {
                if (*id, *revision) == (q.texture, q.revision) { return Some(image.clone()); }
            }
            let image = snapshot(i, q.texture, format::BGRA8)?;
            *cached = Some((q.texture, q.revision, image.clone()));
            Some(image)
        });
        let warp = valid_planes(layers.warp_planes) && valid_pose(layers.delta_pose) && !layers.warp_depth.is_none() && !layers.motion.is_none();
        let depth = snapshot(MAX_XR_QUADS, if valid_planes(layers.planes) { layers.depth } else { Id::NONE }, format::DEPTH32F);
        let motion = snapshot(MAX_XR_QUADS + 1, if warp { layers.motion } else { Id::NONE }, format::RGBA16F);
        let warp_depth = if warp && layers.warp_depth == layers.depth && depth.is_some() {
            depth.clone()
        } else {
            snapshot(MAX_XR_QUADS + 2, if warp { layers.warp_depth } else { Id::NONE }, format::DEPTH32F)
        };
        XrImages { layers, quads, depth, motion, warp_depth }
    }
}
