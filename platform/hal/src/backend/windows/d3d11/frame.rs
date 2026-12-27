//! FramePacket execution on the immediate context: no draw-list traversal (the shared builder
//! made the packet). Moved from os/windows/d3d11.rs (`render_view`, `setup_pass_render_targets`,
//! `draw_pass_to_window` / `draw_pass_to_texture`): what stays is binding and drawing.
//!
//! Each packet uploads its uniform stream once. Each pass uploads its pick and instance-base
//! windows to a separate constant buffer.

use super::complete::Ticket;
use super::device::lock;
use super::pipeline::Program;
use super::resources::{shape, Texture};
use super::{D3d11, Tex};
use crate::backend::exec::{self, LentState};
use super::chain::Layered;
use super::dcomp::{self, Item, Segment};
use crate::buffers::{id_at, read_ids, read_pairs, read_rects, CmdView};
use crate::gpu_prof::{self, ShaderFacts};
use crate::ledger::{Kind, Pool};
use crate::session::{LentRef, Session, TextureObj, HOST};
use crate::types::*;
use makepad_windows_sys::Win32::Foundation::RECT;
use makepad_windows_sys::Win32::Graphics::Direct3D::{D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_PRIMITIVE_TOPOLOGY};
use makepad_windows_sys::Win32::Graphics::Direct3D11::*;
use makepad_windows_sys::Win32::Graphics::Dxgi::Common::*;
use std::sync::Arc;

/// Constant-buffer windows are 256 bytes aligned (16 constants, D3D11.1).
const CB_ALIGN: usize = 256;
/// The register of the per-draw instance base (shader_ir_hlsl: `_mp_inst_base`).
const INST_BASE_SLOT: u32 = 13;
/// The register of a pick draw's (draw id, twin mask) (shader_ir_hlsl: `_pk`).
const PICK_SLOT: u32 = 12;
/// One constant-buffer window: 16 constants.
const WINDOW_CONSTANTS: u32 = 16;
const NO_SRV: Option<ID3D11ShaderResourceView> = None;
/// Unbinds every texture slot a pipeline can use before a pass binds its targets.
const NO_SRVS: [Option<ID3D11ShaderResourceView>; D3D11_COMMONSHADER_INPUT_RESOURCE_SLOT_COUNT as usize] =
    [NO_SRV; D3D11_COMMONSHADER_INPUT_RESOURCE_SLOT_COUNT as usize];

fn slice(range: Range, len: usize) -> Option<std::ops::Range<usize>> {
    let start = range.off as usize;
    start.checked_add(range.len as usize).filter(|end| *end <= len).map(|end| start..end)
}

fn cb_window(r: Range) -> (u32, u32) {
    (r.off / 16, r.len.max(16).next_multiple_of(CB_ALIGN as u32) / 16)
}

/// Per-pass instance bases and pick constants.
#[derive(Default)]
pub(super) struct FrameBytes {
    pub cb: Vec<u8>,
}

impl FrameBytes {
    fn put_window(&mut self, words: [u32; 4]) -> u32 {
        let at = self.cb.len();
        self.cb.extend_from_slice(words.map(u32::to_le_bytes).as_flattened());
        self.cb.resize(at + CB_ALIGN, 0);
        (at / 16) as u32
    }
}

/// One pass's draws, laid out: the bytes, the draws, and the lists each draw holds a window
/// of. Kept by the backend and cleared per pass, so a pass allocates nothing once warm.
#[derive(Default)]
pub(super) struct PassScratch {
    bytes: FrameBytes,
    prepared: Vec<Prepared>,
    /// (slot, first constant, constant count) windows into the frame constant buffer
    cbs: Vec<(u32, u32, u32)>,
    /// retained uniform buffers (custom ones)
    ubufs: Vec<(u32, Option<ID3D11Buffer>)>,
    srvs: Vec<Option<ID3D11ShaderResourceView>>,
    /// per instance range: (first instance in the bound words, count, the base's cb window)
    ranges: Vec<(u32, u32, u32)>,
}

impl PassScratch {
    fn clear(&mut self) {
        self.bytes.cb.clear();
        self.prepared.clear();
        self.cbs.clear();
        self.ubufs.clear();
        self.srvs.clear();
        self.ranges.clear();
    }
}

/// One draw, resolved and laid out; its lists are windows of the pass's `PassScratch`.
struct Prepared {
    program: Arc<Program>,
    vb: Option<ID3D11Buffer>,
    ib: Option<ID3D11Buffer>,
    non_indexed: bool,
    index_format: DXGI_FORMAT,
    cbs: std::ops::Range<usize>,
    ubufs: std::ops::Range<usize>,
    srvs: std::ops::Range<usize>,
    inst_words: Option<ID3D11ShaderResourceView>,
    ranges: std::ops::Range<usize>,
    blend: Option<ID3D11BlendState>,
    blend_color: [f32; 4],
    depth_state: usize,
    depth_ext: Option<ID3D11DepthStencilState>,
    stencil_ref: u32,
    cull: usize,
    raster_ext: Option<ID3D11RasterizerState>,
    topology: D3D_PRIMITIVE_TOPOLOGY,
    ext: Option<DrawExt>,
    scissor: RECT,
    /// the draw's own scissor (x, y, w, h), None: none. A pass's views clip it to each view.
    draw_scissor: Option<[f32; 4]>,
    /// the slot the program reads the pass block at (each view binds its own there)
    pass_slot: Option<u32>,
    pick_cb: Option<u32>,
    storage: Vec<(u32, Option<ID3D11ShaderResourceView>)>,
    index_first: u32,
    index_count: u32,
}

/// What the GPU profiler records of the pass being encoded ([`gpu_prof::record_pass`]).
#[derive(Default)]
pub(super) struct ProfRecords {
    records: Vec<gpu_prof::DrawRecord>,
    attach: String,
    bytes: u64,
}

/// The target of an upper segment's pass: its image and the window pixel of its top left.
#[derive(Clone)]
pub(super) struct SegTarget {
    pub origin: [f32; 2],
    pub tex: Arc<Texture>,
    /// the pass's depth format at the segment's size (D3D11 binds equal-sized targets only)
    pub depth: Option<Arc<Texture>>,
}

/// A window pass split around its native layers: what the present places and commits, and the
/// upper draw ranges the retained image gets once seg0 was presented.
pub(super) struct Split {
    pass: Pass,
    layers: Vec<(Layer, Vec<[f32; 4]>)>,
    uppers: Vec<(Segment, Arc<Texture>)>,
    order: Vec<Item>,
    retain: Vec<Range>,
}

/// The pixel bounds of a draw range in the window (`full` for a draw without finite bounds).
fn bounds(draws: &[Draw], full: [f32; 4]) -> Option<[f32; 4]> {
    let mut b = [f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];
    for d in draws {
        let r = d.bounds;
        if r.iter().any(|v| !v.is_finite()) { return Some(full); }
        if r[2] <= 0.0 || r[3] <= 0.0 { continue; }
        b[0] = b[0].min(r[0]); b[1] = b[1].min(r[1]);
        b[2] = b[2].max(r[0] + r[2]); b[3] = b[3].max(r[1] + r[3]);
    }
    let x = b[0].floor().max(0.0);
    let y = b[1].floor().max(0.0);
    let w = b[2].ceil().min(full[2]) - x;
    let h = b[3].ceil().min(full[3]) - y;
    (w > 0.0 && h > 0.0).then_some([x, y, w, h])
}

fn range_draws(all: &[Draw], r: Range) -> &[Draw] {
    slice(r, all.len()).map_or(&all[0..0], |r| &all[r])
}

/// At most this many native layers per window are composited.
const NATIVE_BUDGET: usize = 4;

impl D3d11 {
    /// A window pass with native layers: seg0's draws into the window's retained image, each
    /// non-empty upper segment's draws into its own image at its bounds (transparent, depth
    /// cleared). Records past the budget are answered unsupported and drawn as nothing.
    #[allow(clippy::too_many_arguments)]
    fn encode_split(&mut self, s: &mut Session, target: Id, pass: &Pass, records: &[Layer], view: &CmdView, stream: &[u8], now: u64,
        deps: &mut Vec<LentRef>) -> Result<(Option<Arc<Texture>>, Split), String> {
        let sid = s.id;
        let mut rejected = Vec::new();
        let (natives, ranges) = dcomp::split(records, pass.draws, NATIVE_BUDGET, |id| rejected.push(id));
        for id in rejected {
            if self.over_budget.insert((sid, id)) {
                eprintln!("[hal-d3d11] window {sid}:{} layer {} exceeds the four-layer compositor budget; unsupported placeholder", target.index, id.index);
                s.events.native_layer_state(id, crate::native_layer::state::REALIZED, crate::native_layer::mode::UNSUPPORTED, 0, b"composited native layer budget (4) exceeded");
            }
        }
        for g in &natives {
            self.over_budget.remove(&(sid, g.native));
        }
        let image = self.encode_pass(s, target, true, false, pass, range_draws(view.draws, ranges[0]), view, stream, now, deps)?;
        self.give_back_shared();
        let full = [0.0, 0.0, pass.viewport[2], pass.viewport[3]];
        let mut uppers = Vec::new();
        let mut order = Vec::new();
        let mut retain = Vec::new();
        for (gap, range) in ranges.iter().enumerate().skip(1) {
            order.push(Item::Native((sid, natives[gap - 1].native)));
            let draws = range_draws(view.draws, *range);
            let Some(mut rect) = bounds(draws, full) else { continue };
            // sizes in steps of 64 pixels: a growing popup does not remake its image every frame
            rect[2] = ((rect[2] / 64.0).ceil() * 64.0).min(full[2] - rect[0]);
            rect[3] = ((rect[3] / 64.0).ceil() * 64.0).min(full[3] - rect[1]);
            let size = [rect[2] as u32, rect[3] as u32];
            let key = (sid, target.index, gap);
            let tex = match self.segments.get(&key).filter(|t| [t.desc.w, t.desc.h] == size) {
                Some(t) => t.clone(),
                None => {
                    let t = Texture::new(self.dev.clone(), TextureObj { format: format::BGRA8, w: size[0], h: size[1], depth: 1, mips: 1,
                        usage: usage::RENDER_TARGET | usage::SAMPLED, bytes: 0, imported: false, uploaded: 0, lent: None })?.in_pool(Pool::WindowCopies);
                    self.segments.insert(key, t.clone());
                    t
                }
            };
            let depth = if pass.depth.is_none() {
                None
            } else {
                let source = self.resolve(s, pass.depth).ok_or("missing depth texture")?;
                match self.segment_depths.get(&key).filter(|t| [t.desc.w, t.desc.h] == size && t.desc.format == source.desc.format) {
                    Some(t) => Some(t.clone()),
                    None => {
                        let t = Texture::new(self.dev.clone(), TextureObj { w: size[0], h: size[1], depth: 1, mips: 1, bytes: 0, imported: false, uploaded: 0, lent: None, ..source.desc.clone() })?
                            .in_pool(Pool::WindowCopies);
                        self.segment_depths.insert(key, t.clone());
                        Some(t)
                    }
                }
            };
            let mut upper = *pass;
            upper.load[0] = pass_load::CLEAR;
            upper.clear[0] = [0.0; 4];
            upper.load[4] = pass_load::CLEAR;
            self.segment = Some(SegTarget { origin: [rect[0], rect[1]], tex: tex.clone(), depth });
            let encoded = self.encode_pass(s, target, true, false, &upper, draws, view, stream, now, deps);
            self.segment = None;
            self.give_back_shared();
            if let Err(e) = encoded {
                // seg0 still shows; this segment sits the frame out
                eprintln!("[hal-d3d11] window {sid}:{} segment {gap}: {e}", target.index);
                continue;
            }
            order.push(Item::Segment(gap));
            uppers.push((Segment { gap, rect }, tex));
            retain.push(*range);
        }
        let used = |k: &(u32, u32, usize)| (k.0, k.1) != (sid, target.index) || order.contains(&Item::Segment(k.2));
        self.segments.retain(|k, _| used(k));
        self.segment_depths.retain(|k, _| used(k));
        let layers = natives.iter().map(|g| (*g, read_rects(view.arena, g.occluders).collect())).collect();
        Ok((image, Split { pass: *pass, layers, uppers, order, retain }))
    }

    /// Takes a cross-process image for this pass (once); true for every other texture.
    fn take_shared(&mut self, t: &Arc<Texture>) -> bool {
        let Some(sh) = &t.shared else { return true };
        if self.acquired.iter().any(|a| Arc::ptr_eq(a, t)) {
            return true;
        }
        if !sh.acquire() {
            return false;
        }
        self.acquired.push(t.clone());
        true
    }

    /// Gives back the images the pass took, after its commands were issued.
    fn give_back_shared(&mut self) {
        for t in self.acquired.drain(..) {
            if let Some(sh) = &t.shared {
                sh.release();
            }
        }
    }

    /// A recorder is due this frame: the window's image is copied into a capture texture of
    /// even size from a small ring and handed to the app (`ScreenSurface`, one reference passes).
    /// With every ring texture still held by a sink the frame is not captured (never a wait).
    fn capture(&mut self, s: &mut Session, window: Id, image: &Texture) {
        let (w, h) = (image.desc.w & !1, image.desc.h & !1);
        if w == 0 || h == 0 || w > u16::MAX as u32 || h > u16::MAX as u32 {
            return;
        }
        // the ring's own reference is the only one: free to reuse
        let free = |t: &ID3D11Texture2D| unsafe {
            makepad_windows_sys::core::add_ref(t.as_raw());
            makepad_windows_sys::core::release(t.as_raw()) == 1
        };
        self.captures.retain(|(size, ..)| *size == [w, h]);
        let cap = match self.captures.iter().find(|(_, t, _)| free(t)) {
            Some((_, t, _)) => t.clone(),
            None if self.captures.len() < 3 => {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut t = None;
                if unsafe { self.dev.device.CreateTexture2D(&desc, None, Some(&mut t)) }.is_err() {
                    return;
                }
                let Some(t) = t else { return };
                self.captures.push(([w, h], t.clone(), self.dev.pools.charge(Pool::Capture, w as u64 * h as u64 * 4)));
                t
            }
            None => return,
        };
        let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
        unsafe { self.dev.ctx.CopySubresourceRegion(cap.as_ID3D11Resource(), 0, 0, 0, 0, image.res.as_ID3D11Resource(), 0, Some(&bx)) };
        // the app's reference: released when its sinks let the surface go
        let handle = cap.into_raw() as u64;
        s.events.screen_surface(window, [w as u16, h as u16], handle);
    }

    /// The storage of a texture a frame uses; an embedded window's target is made at first use.
    pub(super) fn resolve(&mut self, s: &mut Session, id: Id) -> Option<Arc<Texture>> {
        let object = s.textures.get(s.id, id).ok()?.val.clone();
        let (sid, real) = object.lent.map_or((s.id, id), |l| (l.child, l.tex));
        if let Some(t) = self.tex.get(sid, real.index).filter(|t| t.gen == real.gen && t.tex.desc.w == object.w && t.tex.desc.h == object.h) {
            return Some(t.tex.clone());
        }
        if object.lent.is_some() || object.imported {
            return None;
        }
        let tex = Texture::new(self.dev.clone(), object).map_err(|e| eprintln!("[hal-d3d11] target allocation: {e}")).ok()?;
        if let Ok(entry) = s.textures.get_mut(s.id, id) {
            entry.val.bytes = tex.bytes;
        }
        if let Some(row) = s.ledger.get_mut(Kind::Texture, id.index) {
            row.bytes = tex.bytes;
        }
        self.tex.insert(sid, id.index, Tex { gen: id.gen, tex: tex.clone() });
        Some(tex)
    }

    /// The retained image a window renders into (offscreen windows' only storage; native
    /// windows copy it into the swapchain).
    fn window_storage(&mut self, s: &mut Session, target: Id, size: [u32; 2], now: u64) -> Result<Arc<Texture>, String> {
        let (sid, id) = self.window_key(s.id, target);
        if let Some(t) = self.win.get(sid, id.index).filter(|t| t.gen == id.gen && [t.tex.desc.w, t.tex.desc.h] == size) {
            if sid == s.id {
                s.ledger.touch(Kind::Window, id.index, id.gen, s.frame, now);
            }
            return Ok(t.tex.clone());
        }
        let tex = Texture::new(self.dev.clone(), TextureObj { format: format::BGRA8, w: size[0], h: size[1], depth: 1, mips: 1,
            usage: usage::RENDER_TARGET | usage::SAMPLED, bytes: 0, imported: false, uploaded: 0, lent: None })?;
        if sid == s.id {
            s.ledger.add(super::window_row(id, &tex, now, s.frame));
        }
        self.win.insert(sid, id.index, Tex { gen: id.gen, tex: tex.clone() });
        Ok(tex)
    }

    /// A window with a badge layer reads as it was last presented: with the layer.
    pub(super) fn window_image(&mut self, s: &mut Session, id: Id) -> Option<Arc<Texture>> {
        self.window_image_for(HOST, s, id)
    }

    pub(super) fn window_image_for(&mut self, viewer: u32, s: &mut Session, id: Id) -> Option<Arc<Texture>> {
        if let Some(em) = s.windows.get(s.id, id).ok().and_then(|w| w.val.embedded) {
            return self.resolve(s, em.tex);
        }
        let (sid, id) = self.window_key(s.id, id);
        if let Some(Some(composed)) = self.badged.get(&id.index).filter(|_| sid == HOST && viewer == HOST) {
            if composed.gen == id.gen { return Some(composed.tex.clone()); }
        }
        self.win.get(sid, id.index).filter(|t| t.gen == id.gen).map(|t| t.tex.clone())
    }

    /// A badge layer draws at its window pass's size, which can change before the app draws
    /// its first frame after a resize. It copies the retained image where both images have
    /// pixels and clears the rest to transparent black. With no window pass the retained
    /// size is used. Returns `None` when there is no retained image to compose over.
    fn begin_compose(&mut self, key: (u32, Id), size: Option<[u32; 2]>) -> Option<Arc<Texture>> {
        let base = self.win.get(key.0, key.1.index).filter(|t| t.gen == key.1.gen)?.tex.clone();
        let [w, h] = size.unwrap_or([base.desc.w, base.desc.h]);
        let fits = |c: &Tex| c.gen == key.1.gen && [c.tex.desc.w, c.tex.desc.h] == [w, h];
        let composed = match self.badged.get(&key.1.index)?.as_ref().filter(|c| fits(c)) {
            Some(c) => c.tex.clone(),
            None => {
                let tex = Texture::new(self.dev.clone(), TextureObj { format: format::BGRA8, w, h, depth: 1, mips: 1,
                    usage: usage::RENDER_TARGET | usage::SAMPLED, bytes: 0, imported: false, uploaded: 0, lent: None })
                    .map_err(|e| eprintln!("[hal-d3d11] badge layer image: {e}")).ok()?.in_pool(Pool::WindowCopies);
                self.badged.insert(key.1.index, Some(Tex { gen: key.1.gen, tex: tex.clone() }));
                tex
            }
        };
        if w > base.desc.w || h > base.desc.h {
            unsafe { self.dev.ctx.ClearRenderTargetView(&composed.rtv[0], &[0.0; 4]) };
        }
        self.copy_overlap(&base, &composed);
        Some(composed)
    }

    fn copy_overlap(&self, source: &Texture, image: &Texture) {
        let area = D3D11_BOX { left: 0, top: 0, front: 0, right: source.desc.w.min(image.desc.w), bottom: source.desc.h.min(image.desc.h), back: 1 };
        unsafe { self.dev.ctx.CopySubresourceRegion(image.res.as_ID3D11Resource(), 0, 0, 0, 0, source.res.as_ID3D11Resource(), 0, Some(&area)) };
    }

    /// A composed window layer's texture `layer` takes the borrower's newest frame of host window
    /// `window` (`Gpu::layer_copy`): the window's retained image (every frame renders into it),
    /// over the area both have.
    pub(super) fn copy_into_layer(&mut self, s: &mut Session, window: Id, layer: Id) -> bool {
        let Some(source) = self.win.get(HOST, window.index).filter(|t| t.gen == window.gen).map(|t| t.tex.clone()) else { return true };
        let Some(image) = self.resolve(s, layer) else { return true };
        if source.desc.format != image.desc.format || Arc::ptr_eq(&source, &image) { return true }
        self.copy_overlap(&source, &image);
        true
    }

    /// A 1x1 texture of a shape, sampled where a draw names no texture.
    fn fallback(&mut self, shape: u32) -> Result<Arc<Texture>, String> {
        if let Some(t) = self.fallback.get(&shape) {
            return Ok(t.clone());
        }
        let fmt = match shape {
            shape::DEPTH | shape::DEPTH_ARRAY => format::DEPTH32F,
            shape::UINT => format::R32UINT,
            _ => format::RGBA8,
        };
        let layers = match shape {
            shape::CUBE => 6,
            shape::ARRAY | shape::DEPTH_ARRAY => 2,
            _ => 1,
        };
        let desc = TextureObj { format: fmt, w: 1, h: 1, depth: layers, mips: 1, usage: if format::is_depth(fmt) { usage::SAMPLED | usage::RENDER_TARGET } else { usage::SAMPLED },
            bytes: 0, imported: false, uploaded: 0, lent: None };
        let t = Texture::new(self.dev.clone(), desc)?.in_pool(Pool::Fallback);
        if format::is_depth(fmt) {
            for v in &t.dsv {
                unsafe { self.dev.ctx.ClearDepthStencilView(v, D3D11_CLEAR_DEPTH.0 as u32, 1.0, 0) };
            }
        } else {
            for layer in 0..layers {
                let zero = [0u8; 4];
                unsafe { self.dev.ctx.UpdateSubresource(t.res.as_ID3D11Resource(), t.sub(0, layer), None, zero.as_ptr() as _, 4, 4) };
            }
        }
        self.fallback.insert(shape, t.clone());
        Ok(t)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn encode_frame(&mut self, s: &mut Session, sid: u32, target: Id, kind: u32, packet: u32, view: &CmdView, now: u64) -> Option<exec::SubmittedFrame> {
        // a lost device takes no frames: the reset that follows makes the app paint again
        if self.dev.check_lost() {
            return None;
        }
        let Some(packet) = view.frames.get(packet as usize) else { s.bad(); return None };
        let Some(stream) = exec::packet_uniforms(view, packet) else { s.bad(); return None };
        let (Some(pr), Some(dr)) = (slice(packet.passes, view.passes.len()), slice(packet.draws, view.draws.len())) else { s.bad(); return None };
        if view.passes[pr.clone()].iter().any(|p| slice(p.draws, view.draws.len()).is_none_or(|r| r.start < dr.start || r.end > dr.end)) {
            s.bad();
            return None;
        }
        if !self.compute_ready(sid, &view.passes[pr.clone()], view) { return None; }
        s.frame = packet.frame;
        s.font_frames.submitted(packet.frame);
        s.stats.max_frame_ns = s.stats.max_frame_ns.max(packet.meta.build_end_ns.saturating_sub(packet.meta.build_start_ns));
        let is_window = kind & !target::FLAGS == target::WINDOW;
        let pick = kind & target::PICK != 0;
        let replay = kind & target::REPLAY != 0;
        let key = self.window_key(sid, target);
        // a window with a badge layer: its frames stay in the retained image, the layer's frame
        // (`target::BADGES`, from the executor right after) composes and presents it
        let layered = is_window && !pick && key.0 == HOST && self.badged.contains_key(&key.1.index);
        let badges = layered && kind & target::BADGES != 0;
        if badges {
            let window_pass = view.passes[pr.clone()].iter().find(|p| p.kind != crate::types::pass_kind::COMPUTE && p.color.iter().all(|c| c.is_none()));
            let size = window_pass.map(|p| p.viewport)
                .map(|v| [(v[0] + v[2]).ceil().max(1.0) as u32, (v[1] + v[3]).ceil().max(1.0) as u32]);
            self.compose = self.begin_compose(key, size);
            // an opaque panel or a window layer (`target::OVERLAY`) needs nothing under it: with
            // no frame of the window kept yet (an app parked before it drew under the layer) the
            // window's retained image is made at the window pass's size and composed over as it is
            if let Some(size) = size.filter(|_| self.compose.is_none() && kind & target::OVERLAY != 0) {
                if self.window_storage(s, target, size, now).is_ok() {
                    self.compose = self.begin_compose(key, Some(size));
                }
            }
            if self.compose.is_none() {
                // nothing rendered yet to draw the layer over
                if !replay {
                    let mut batch = std::mem::take(&mut self.batch);
                    batch.tickets.push(Ticket::Frame { token: Self::token(s), target, kind, frame: packet.frame, window: false, timer: None });
                    self.complete.submit(batch);
                }
                return Some(exec::SubmittedFrame { deps: Vec::new(), window: false });
            }
        }
        if !stream.is_empty() {
            if let Err(e) = self.cb_arena.fill(&self.dev, stream) {
                self.compose = None;
                eprintln!("[hal-d3d11] uniform stream: {e}");
                s.bad();
                return None;
            }
        }
        let mut deps = Vec::new();
        let mut window_image = None;
        let mut batch = std::mem::take(&mut self.batch);
        // the frame's GPU span: a disjoint query around two timestamps
        let mut timer = if replay { None } else { self.complete.timers.take(&self.dev) };
        // a frame the GPU profiler records times each pass between two more timestamps
        let prof_key = gpu_prof::current(sid);
        if let Some(key) = prof_key {
            gpu_prof::with_frame(key, |b| b.packet(packet.frame, is_window && !pick, &packet.meta));
            if let Some(t) = timer.as_mut() {
                t.prof = Some((key, Vec::new()));
            }
        }
        if let Some(t) = &timer {
            unsafe {
                self.dev.ctx.Begin(t.disjoint.as_ID3D11Asynchronous());
                self.dev.ctx.End(t.begin.as_ID3D11Asynchronous());
            }
        }
        // a window frame with native layers splits its window pass into segments (`dcomp`);
        // offscreen, embedded, hosted, lent and badged windows draw them all into seg0
        let records = slice(packet.layers, view.layers.len()).map_or(&[][..], |r| &view.layers[r]);
        // a lent window (`makepad run`) composites in its host's tree with its own layers
        let native = is_window && !pick && !replay && !layered && self.shell.is_some()
            && s.windows.get(sid, target).is_ok_and(|w| w.val.embedded.is_none() && !w.val.is_hosted());
        if !records.is_empty() && !native && self.native_fallback.insert((sid, target)) {
            eprintln!("[hal-d3d11] window {sid}:{} draws its native layers' slots only (offscreen, embedded, hosted or badged)", target.index);
        }
        // the window pass the records split: the colour-less pass whose draws hold every record's
        let split_pass = if native && !records.is_empty() {
            let inside = |p: &Pass| records.iter().all(|g| g.kind != Layer::DRAWS
                || (g.draws.off >= p.draws.off && g.draws.off as u64 + g.draws.len as u64 <= p.draws.off as u64 + p.draws.len as u64));
            let found = view.passes[pr.clone()].iter().position(|p| p.kind == crate::types::pass_kind::DRAW && p.color.iter().all(|c| c.is_none()) && inside(p));
            if found.is_none() {
                eprintln!("[hal-d3d11] window {sid}:{}: native layer records outside the window pass", target.index);
                s.bad();
            }
            found
        } else {
            None
        };
        let mut split: Option<Split> = None;
        for (pass_index, pass) in view.passes[pr].iter().enumerate() {
            let draws = &view.draws[slice(pass.draws, view.draws.len()).unwrap()];
            let before = s.stats.skipped_draws;
            let missing = pick && draws.iter().any(|d| read_ids(view.arena, d.pick_tex).any(|t| self.pick_pending.contains(&(sid, t))));
            let mut failed = false;
            let stamps = match (prof_key, timer.as_mut()) {
                (Some(_), Some(t)) => t.stamp_pair(&self.dev),
                _ => None,
            };
            if prof_key.is_some() {
                self.prof = Some(ProfRecords::default());
            }
            if let (Some(q), Some(t)) = (stamps, &timer) {
                unsafe { self.dev.ctx.End(t.stamp(q).as_ID3D11Asynchronous()) };
            }
            let encoded = if pass.kind == crate::types::pass_kind::COMPUTE {
                self.encode_compute(s, pass, view, timer.as_mut()).map(|_| None)
            } else if split_pass == Some(pass_index) {
                self.encode_split(s, target, pass, records, view, stream, now, &mut deps).map(|(image, sp)| { split = Some(sp); image })
            } else {
                self.encode_pass(s, target, is_window, pick, pass, draws, view, stream, now, &mut deps)
            };
            if let (Some(q), Some(t)) = (stamps, &timer) {
                unsafe { self.dev.ctx.End(t.stamp(q + 1).as_ID3D11Asynchronous()) };
            }
            if let (Some(key), Some(rec)) = (prof_key, self.prof.take()) {
                let timed = stamps.is_some() && encoded.is_ok();
                let v = pass.viewport;
                let (pipes, session): (_, &Session) = (&self.pipe, s);
                let pi = if pass.kind == crate::types::pass_kind::COMPUTE {
                    gpu_prof::with_frame(key, |b| {
                        if timed { b.expect(1); } else { b.untimed(1); }
                        b.pass(session.string(pass.name).unwrap_or("compute"), makepad_gpu_trace::kind::COMPUTE, 0, 0, "", 0)
                    })
                } else { gpu_prof::record_pass(key, session, sid, pass.name, pick, v[2] as u32, v[3] as u32, &rec.attach, rec.bytes, &rec.records, timed, |pipeline| {
                    pipes.get(sid, pipeline.index).map(|p| ShaderFacts { name: gpu_prof::shader_name(session, &p.state.src.desc), stats: None, source: None })
                }) };
                if let (Some(pi), Some(q), Some((_, passes))) = (pi.filter(|_| timed), stamps, timer.as_mut().and_then(|t| t.prof.as_mut())) {
                    passes.push((pi, q));
                }
            }
            // whatever happened, no shared image stays held past its pass
            self.give_back_shared();
            match encoded {
                Ok(image) => {
                    s.stats.passes += 1;
                    if image.is_some() {
                        window_image = image;
                        // a badge layer's pass doesn't clear, it draws over the app's picture
                        if let Some(native) = self.shell.filter(|_| pass.load[0] == pass_load::CLEAR).and_then(|s| s.native(key)) {
                            *lock(&native.clear) = Some(pass.clear[0]);
                        }
                    }
                }
                Err(e) => {
                    failed = true;
                    eprintln!("[hal-d3d11] pass: {e}");
                    s.bad();
                    s.stats.skipped_draws += draws.len() as u64;
                }
            }
            if pick {
                // a pick target with a draw left out (a pipeline still compiling) answers nothing
                let incomplete = failed || missing || before != s.stats.skipped_draws;
                for id in pass.color.into_iter().filter(|t| !t.is_none()) {
                    if incomplete {
                        self.pick_pending.insert((sid, id));
                    } else {
                        self.pick_pending.remove(&(sid, id));
                    }
                }
            }
        }
        let mut presented = false;
        if !pick {
            if let Some(image) = window_image {
                let embedded = s.windows.get(sid, target).is_ok_and(|w| w.val.embedded.is_some());
                let hosted = s.windows.get(sid, target).is_ok_and(|w| w.val.is_hosted());
                if embedded || (layered && !badges) {
                    presented = true;
                } else if !hosted {
                    // a native frame without layers still retires the window's previous ones;
                    // a badge composition (not native) keeps them as they were
                    let layers = match &split {
                        Some(sp) => Some(Layered { session: sid, layers: &sp.layers, uppers: &sp.uppers, order: &sp.order }),
                        None if native => Some(Layered { session: sid, layers: &[], uppers: &[], order: &[] }),
                        None => None,
                    };
                    presented = self.present(key, &image, layers);
                    batch.tickets.extend(self.chains.resized.take().filter(|_| presented));
                    if self.chains.take_retry() {
                        // the window didn't get all of this frame, short of a device loss: the app draws
                        // again on its next frame (the window keeps its last picture meanwhile)
                        s.events.redraw(target, false);
                    }
                }
                // the retained image holds every Makepad segment (what captures and snapshots
                // read): the upper segments' draws go over seg0 there once it was presented
                if let Some(sp) = split.take() {
                    for range in sp.retain {
                        let mut pass = sp.pass;
                        pass.load[0] = pass_load::LOAD;
                        pass.load[4] = pass_load::CLEAR;
                        let draws = &view.draws[slice(range, view.draws.len()).unwrap_or(0..0)];
                        let encoded = self.encode_pass(s, target, true, false, &pass, draws, view, stream, now, &mut deps);
                        self.give_back_shared();
                        if let Err(e) = encoded { eprintln!("[hal-d3d11] retained segment: {e}"); }
                    }
                }
                if kind & target::CAPTURE != 0 {
                    self.capture(s, target, &image);
                }
            }
        }
        if let Some(key) = prof_key.filter(|_| presented && !pick) {
            gpu_prof::with_frame(key, |b| b.present(crate::clock_ns()));
        }
        if let Some(t) = &timer {
            unsafe {
                self.dev.ctx.End(t.end.as_ID3D11Asynchronous());
                self.dev.ctx.End(t.disjoint.as_ID3D11Asynchronous());
            }
        }
        self.compose = None;
        if !replay {
            batch.tickets.push(Ticket::Frame { token: Self::token(s), target, kind, frame: packet.frame, window: presented, timer });
        }
        self.complete.submit(batch);
        Some(exec::SubmittedFrame { deps, window: presented })
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_pass(&mut self, s: &mut Session, target: Id, is_window: bool, pick: bool, pass: &Pass, draws: &[Draw], view: &CmdView, stream: &[u8],
        now: u64, deps: &mut Vec<LentRef>) -> Result<Option<Arc<Texture>>, String> {
        let v = pass.viewport;
        if v.iter().any(|v| !v.is_finite() || *v < 0.0) || v[2] <= 0.0 || v[3] <= 0.0 {
            return Err("invalid pass viewport".into());
        }
        // the views side by side (`Pass::view_rects`): each draw runs once per view in this pass
        let align = self.info.effective_uniform_align();
        let mut pviews = exec::pass_views(pass, view.arena, stream, align).map_err(|e| format!("pass not drawn: {e}"))?;
        let viewed = pass.view_rects.len != 0;
        let mut size = [(v[0] + v[2]).ceil() as u32, (v[1] + v[3]).ceil() as u32];
        // an upper segment renders the window's draws into its own image at its rect
        let segment = self.segment.clone().filter(|_| is_window && !pick);
        if let Some(seg) = &segment {
            for pv in &mut pviews {
                pv.rect[0] -= seg.origin[0];
                pv.rect[1] -= seg.origin[1];
            }
        }
        let v = match &segment {
            Some(seg) => {
                size = [seg.tex.desc.w, seg.tex.desc.h];
                [v[0] - seg.origin[0], v[1] - seg.origin[1], v[2], v[3]]
            }
            None => v,
        };
        // a badge layer is drawn into its composed image (the frame's size)
        if let Some(c) = self.compose.as_ref().filter(|_| is_window) {
            size = [size[0].min(c.desc.w), size[1].min(c.desc.h)];
        }
        let mut colors: Vec<(usize, Arc<Texture>)> = Vec::new();
        let mut window = None;
        let slots = crate::buffers::pass_colors(view.arena, pass);
        for (i, id) in slots.iter().map(|c| c.id).enumerate().filter(|(_, id)| !id.is_none()) {
            let tex = self.resolve(s, id).ok_or("missing pass color texture")?;
            if s.textures.get(s.id, id).is_ok_and(|t| t.val.lent.is_some()) {
                return Err("cannot render into a lent texture".into());
            }
            s.ledger.touch(Kind::Texture, id.index, id.gen, s.frame, now);
            colors.push((i, tex));
        }
        let hosted = is_window && !pick && s.windows.get(s.id, target).is_ok_and(|w| w.val.is_hosted());
        if hosted {
            window = Some(colors.iter().find(|(i, _)| *i == 0).ok_or("hosted window requires color attachment zero")?.1.clone());
        }
        if let Some(seg) = segment.as_ref().filter(|_| colors.is_empty()) {
            colors.push((0, seg.tex.clone()));
        } else if colors.is_empty() && is_window {
            let embedded = s.windows.get(s.id, target).ok().and_then(|w| w.val.embedded);
            let tex = match embedded {
                Some(em) => self.resolve(s, em.tex).ok_or("missing embedded window storage")?,
                None => match self.compose.clone() {
                    Some(composed) => composed,
                    None => self.window_storage(s, target, size, now)?,
                },
            };
            window = Some(tex.clone());
            colors.push((0, tex));
        }
        let depth = if pass.depth.is_none() {
            None
        } else if let Some(d) = segment.as_ref().and_then(|seg| seg.depth.clone()) {
            Some(d)
        } else {
            Some(self.resolve(s, pass.depth).ok_or("missing depth texture")?)
        };
        if colors.is_empty() && depth.is_none() {
            return Err("pass has no attachments".into());
        }
        for (i, color) in &colors {
            let [w, h] = plane_size(color, slots[*i].layer, slots[*i].mip);
            if color.desc.usage & usage::RENDER_TARGET == 0 || format::is_depth(color.desc.format) || slots[*i].layer >= color.desc.depth.max(1).max(format::planes(color.desc.format))
                || u32::from(slots[*i].mip) >= color.desc.mips.max(1) || size[0] > w || size[1] > h {
                return Err(format!("invalid color attachment {i}: pass {size:?} target {}x{}", color.desc.w, color.desc.h));
            }
        }
        if let Some(d) = &depth {
            let [w, h] = plane_size(d, 0, pass.depth_mip);
            if !format::is_depth(d.desc.format) || d.desc.usage & usage::RENDER_TARGET == 0 || pass.depth_layer >= d.desc.depth.max(1)
                || u32::from(pass.depth_mip) >= d.desc.mips.max(1) || size[0] > w || size[1] > h {
                return Err("invalid depth attachment".into());
            }
            s.ledger.touch(Kind::Texture, pass.depth.index, pass.depth.gen, s.frame, now);
        }
        // a cross-process image this pass renders into: taken without waiting
        for (_, c) in &colors {
            if !self.take_shared(c) {
                self.give_back_shared();
                return Err("a shared image is in use by the other process; the frame is retried".into());
            }
        }
        let sizes: Vec<[u32; 2]> = colors.iter().map(|(i, c)| plane_size(c, slots[*i].layer, slots[*i].mip))
            .chain(depth.iter().map(|d| plane_size(d, 0, pass.depth_mip))).collect();
        let target_size = [sizes.iter().map(|a| a[0]).min().unwrap(), sizes.iter().map(|a| a[1]).min().unwrap()];

        if let Some(rec) = self.prof.as_mut() {
            let pixels = v[2] as u64 * v[3] as u64;
            let load = |l: u8| match l { pass_load::LOAD => "load", pass_load::CLEAR => "clear", _ => "dontcare" };
            let mut parts = Vec::new();
            for (i, c) in &colors {
                let l = slots[*i].load;
                rec.bytes += pixels * format::texel_bytes(c.desc.format) * ((l == pass_load::LOAD) as u64 + 1);
                parts.push(format!("{} {}/store", format::name(c.desc.format).to_lowercase(), load(l)));
            }
            if let Some(d) = &depth {
                let l = pass.load[4];
                rec.bytes += pixels * format::texel_bytes(d.desc.format) * ((l == pass_load::LOAD) as u64 + 1);
                parts.push(format!("{} {}/store", format::name(d.desc.format).to_lowercase(), load(l)));
            }
            rec.attach = parts.join(", ");
        }
        // ---- lay out the draws' transient bytes
        if pass.uniforms.len > 4096 * 16 {
            return Err(format!("a {}-byte uniform block exceeds D3D11's 64 KiB constant buffer", pass.uniforms.len));
        }
        let mut sc = std::mem::take(&mut self.scratch);
        sc.clear();
        for (draw_idx, d) in draws.iter().enumerate() {
            let ext = crate::buffers::draw_ext_for(view.arena, pass.draw_exts, draw_idx as u32);
            s.stats.draws += 1;
            let Some(cull) = Draw::cull_mode(d.flags) else {
                s.bad();
                s.stats.skipped_draws += 1;
                continue;
            };
            if d.index[1] == 0 || d.inst.count == 0 {
                continue;
            }
            match self.prepare(s, pass, d, ext, cull, view.arena, stream, align, pick, &colors, &depth, target_size, &mut sc, now, deps) {
                Ok(Some(p)) => {
                    if let Some(rec) = self.prof.as_mut() {
                        let size = |id: Id| self.buf.get(s.id, id.index).filter(|b| b.gen == id.gen).map_or(0, |b| b.buf.size);
                        let geo = size(d.vb) + size(d.ib);
                        rec.records.push(gpu_prof::DrawRecord::new(s, d, view.arena, v[2], v[3], depth.is_some(), p.program.desc.instance_stride as u64 * 4, geo, p.program.textures.len()));
                    }
                    sc.prepared.push(p)
                }
                Ok(None) => s.stats.skipped_draws += 1,
                Err(e) => {
                    eprintln!("[hal-d3d11] draw: {e}");
                    s.bad();
                    s.stats.skipped_draws += 1;
                }
            }
        }
        if !sc.bytes.cb.is_empty() {
            if let Err(e) = self.tail_cb.fill(&self.dev, &sc.bytes.cb) {
                self.scratch = sc;
                return Err(e);
            }
        }

        // ---- the pass
        let ctx = self.dev.ctx.clone();
        let ctx1 = self.dev.ctx1.clone();
        let rtvs: Vec<Option<ID3D11RenderTargetView>> = {
            let n = colors.iter().map(|(i, _)| *i + 1).max().unwrap_or(0);
            let mut v = vec![None; n];
            for (i, c) in &colors {
                v[*i] = c.rtv.get(c.target_view(u32::from(slots[*i].mip), slots[*i].layer)).cloned();
            }
            v
        };
        let dsv = depth.as_ref().and_then(|d| d.dsv.get(d.target_view(u32::from(pass.depth_mip), pass.depth_layer)).cloned());
        unsafe {
            // nothing still bound for sampling may be a target of this pass
            ctx.PSSetShaderResources(0, Some(&NO_SRVS));
            ctx.VSSetShaderResources(0, Some(&NO_SRVS));
            ctx.OMSetRenderTargets(Some(&rtvs), dsv.as_ref());
            for (i, c) in &colors {
                if slots[*i].load == pass_load::CLEAR {
                    if let Some(rtv) = &rtvs[*i] {
                        // integer formats carry their values' bits; D3D11 converts the floats
                        let (f, v) = (c.desc.format, slots[*i].clear);
                        let v = if format::is_sint(f) { v.map(|v| v.to_bits() as i32 as f32) }
                            else if format::is_integer(f) { v.map(|v| v.to_bits() as f32) }
                            else { v };
                        ctx.ClearRenderTargetView(rtv, &v);
                    }
                }
            }
            if let Some(dsv) = &dsv {
                let mut clear_flags = 0u32;
                if pass.load[4] == pass_load::CLEAR { clear_flags |= D3D11_CLEAR_DEPTH.0 as u32; }
                if pass.effective_stencil_load() == pass_load::CLEAR { clear_flags |= D3D11_CLEAR_STENCIL.0 as u32; }
                if clear_flags != 0 {
                    ctx.ClearDepthStencilView(dsv, clear_flags, pass.clear_depth, pass.clear_stencil as u8);
                }
            }
            let base_vp = D3D11_VIEWPORT { TopLeftX: v[0], TopLeftY: v[1], Width: v[2], Height: v[3], MinDepth: 0.0, MaxDepth: 1.0 };
            ctx.RSSetViewports(Some(&[base_vp]));
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        }
        let mut shaders_bound: Option<*const Program> = None;
        let mut instance_slot = None;
        let mut cur_topo = D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
        let mut vp_overridden = false;
        let stream_cb = Some(self.cb_arena.buf.clone());
        let tail_cb = Some(self.tail_cb.buf.clone());
        for p in &sc.prepared {
            unsafe {
                if shaders_bound != Some(Arc::as_ptr(&p.program)) {
                    shaders_bound = Some(Arc::as_ptr(&p.program));
                    let next = p.program.instance_slot();
                    if let Some(old) = instance_slot.filter(|slot| Some(*slot) != next) {
                        ctx.VSSetShaderResources(old, Some(&[NO_SRV]));
                        s.stats.binds += 1;
                    }
                    instance_slot = next;
                    ctx.VSSetShader(Some(&p.program.vs), None);
                    ctx.PSSetShader(Some(&p.program.ps), None);
                    ctx.IASetInputLayout(p.program.layout.as_ref());
                    s.stats.binds += 3;
                    if !p.program.samplers.is_empty() {
                        ctx.VSSetSamplers(0, Some(&p.program.samplers));
                        ctx.PSSetSamplers(0, Some(&p.program.samplers));
                        s.stats.binds += 2;
                    }
                }
                if cur_topo != p.topology {
                    ctx.IASetPrimitiveTopology(p.topology);
                    cur_topo = p.topology;
                }
                ctx.OMSetBlendState(p.blend.as_ref(), Some(&p.blend_color), p.program.render_state.map_or(u32::MAX, |r| r.sample_mask));
                let ds = p.depth_ext.as_ref().unwrap_or(&self.dev.states.depth[p.depth_state]);
                ctx.OMSetDepthStencilState(Some(ds), p.stencil_ref);
                let rs = p.raster_ext.as_ref().unwrap_or(&self.dev.states.raster[p.cull]);
                ctx.RSSetState(Some(rs));
                if !viewed {
                    let has_vp = p.ext.is_some_and(|e| e.flags & (draw_ext_flags::HAS_VIEWPORT | draw_ext_flags::HAS_DEPTH_RANGE) != 0);
                    if has_vp {
                        let e = p.ext.unwrap();
                        let r = if e.flags & draw_ext_flags::HAS_VIEWPORT != 0 { e.viewport_override } else { v };
                        let dr = if e.flags & draw_ext_flags::HAS_DEPTH_RANGE != 0 { e.depth_range } else { [0.0, 1.0] };
                        ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { TopLeftX: r[0], TopLeftY: r[1], Width: r[2], Height: r[3], MinDepth: dr[0], MaxDepth: dr[1] }]));
                        vp_overridden = true;
                    } else if vp_overridden {
                        ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { TopLeftX: v[0], TopLeftY: v[1], Width: v[2], Height: v[3], MinDepth: 0.0, MaxDepth: 1.0 }]));
                        vp_overridden = false;
                    }
                    ctx.RSSetScissorRects(Some(&[p.scissor]));
                }
                let stride = p.program.stride;
                let offset = 0u32;
                ctx.IASetVertexBuffers(0, 1, Some(&p.vb as *const _), Some(&stride), Some(&offset));
                if let Some(ib) = &p.ib {
                    ctx.IASetIndexBuffer(Some(ib), p.index_format, 0);
                }
                s.stats.binds += 2;
                for (slot, first, count) in &sc.cbs[p.cbs.clone()] {
                    if *count == 0 {
                        ctx.VSSetConstantBuffers(*slot, Some(&[None]));
                        ctx.PSSetConstantBuffers(*slot, Some(&[None]));
                    } else {
                        ctx1.VSSetConstantBuffers1(*slot, 1, Some(&stream_cb), Some(first), Some(count));
                        ctx1.PSSetConstantBuffers1(*slot, 1, Some(&stream_cb), Some(first), Some(count));
                    }
                    s.stats.binds += 2;
                }
                if let Some(first) = p.pick_cb {
                    ctx1.VSSetConstantBuffers1(PICK_SLOT, 1, Some(&tail_cb), Some(&first), Some(&WINDOW_CONSTANTS));
                    ctx1.PSSetConstantBuffers1(PICK_SLOT, 1, Some(&tail_cb), Some(&first), Some(&WINDOW_CONSTANTS));
                    s.stats.binds += 2;
                }
                for (slot, buf) in &sc.ubufs[p.ubufs.clone()] {
                    ctx.VSSetConstantBuffers(*slot, Some(std::slice::from_ref(buf)));
                    ctx.PSSetConstantBuffers(*slot, Some(std::slice::from_ref(buf)));
                    s.stats.binds += 2;
                }
                let srvs = &sc.srvs[p.srvs.clone()];
                if !srvs.is_empty() {
                    ctx.VSSetShaderResources(0, Some(srvs));
                    ctx.PSSetShaderResources(0, Some(srvs));
                    s.stats.binds += 2;
                }
                if let Some(slot) = instance_slot {
                    ctx.VSSetShaderResources(slot, Some(std::slice::from_ref(&p.inst_words)));
                    s.stats.binds += 1;
                }
                for (slot, srv) in &p.storage {
                    ctx.VSSetShaderResources(*slot, Some(std::slice::from_ref(srv)));
                    ctx.PSSetShaderResources(*slot, Some(std::slice::from_ref(srv)));
                    s.stats.binds += 2;
                }
                for pv in &pviews {
                    if viewed {
                        // the view's rect is its viewport and bounds its scissor; the draw's
                        // scissor is relative to the rect
                        let r = pv.rect;
                        let (x, y, w, h) = match p.draw_scissor { Some([x, y, w, h]) => (r[0] + x, r[1] + y, w, h), None => (r[0], r[1], r[2], r[3]) };
                        let x0 = x.max(r[0]).max(0.0).min(target_size[0] as f32) as i32;
                        let y0 = y.max(r[1]).max(0.0).min(target_size[1] as f32) as i32;
                        let x1 = (x + w).min(r[0] + r[2]).max(x0 as f32).min(target_size[0] as f32) as i32;
                        let y1 = (y + h).min(r[1] + r[3]).max(y0 as f32).min(target_size[1] as f32) as i32;
                        if x1 <= x0 || y1 <= y0 {
                            continue;
                        }
                        ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { TopLeftX: r[0], TopLeftY: r[1], Width: r[2], Height: r[3], MinDepth: 0.0, MaxDepth: 1.0 }]));
                        ctx.RSSetScissorRects(Some(&[RECT { left: x0, top: y0, right: x1, bottom: y1 }]));
                    }
                    if let Some(slot) = p.pass_slot {
                        if pv.uniforms.is_empty() {
                            ctx.VSSetConstantBuffers(slot, Some(&[None]));
                            ctx.PSSetConstantBuffers(slot, Some(&[None]));
                        } else {
                            let (first, count) = cb_window(pv.uniforms);
                            ctx1.VSSetConstantBuffers1(slot, 1, Some(&stream_cb), Some(&first), Some(&count));
                            ctx1.PSSetConstantBuffers1(slot, 1, Some(&stream_cb), Some(&first), Some(&count));
                        }
                        s.stats.binds += 2;
                    }
                    let base_vertex = p.ext.map_or(0, |e| e.base_vertex);
                    for (_, count, base_cb) in &sc.ranges[p.ranges.clone()] {
                        if p.program.instance_slot().is_some() {
                            ctx1.VSSetConstantBuffers1(INST_BASE_SLOT, 1, Some(&tail_cb as *const _), Some(base_cb as *const u32), Some(&WINDOW_CONSTANTS as *const u32));
                            s.stats.binds += 1;
                        }
                        if p.non_indexed {
                            ctx.DrawInstanced(p.index_count, *count, p.index_first, 0);
                        } else {
                            ctx.DrawIndexedInstanced(p.index_count, *count, p.index_first, base_vertex, 0);
                        }
                    }
                }
            }
        }
        unsafe {
            ctx.OMSetRenderTargets(Some(&[]), None);
        }
        self.scratch = sc;
        self.give_back_shared();
        // render targets with a mip chain: the levels again from what this pass drew
        for (i, color) in &colors {
            if !pick && slots[*i].mip == 0 && color.desc.auto_mips() {
                if let Ok(view) = color.view(if color.desc.depth > 1 { shape::ARRAY } else { shape::TEX2D }) {
                    unsafe { ctx.GenerateMips(&view) };
                }
            }
        }
        if hosted {
            self.win.insert(s.id, target.index, Tex { gen: target.gen, tex: window.as_ref().unwrap().clone() });
        }
        Ok(window)
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare(&mut self, s: &mut Session, pass: &Pass, d: &Draw, ext: Option<DrawExt>, cull: CullMode, arena: &[u8], stream: &[u8], align: u32, pick: bool, colors: &[(usize, Arc<Texture>)], depth: &Option<Arc<Texture>>,
        target_size: [u32; 2], sc: &mut PassScratch, now: u64, deps: &mut Vec<LentRef>) -> Result<Option<Prepared>, String> {
        for id in read_ids(arena, d.tex).chain(read_ids(arena, d.pick_tex)) {
            match exec::lent_state(s, s.id, id) {
                LentState::Own => {}
                LentState::Lent(l) => {
                    if !deps.contains(&l) {
                        deps.push(l);
                    }
                }
                LentState::Dead => {
                    s.stats.stale_lent_draws += 1;
                    s.stale();
                    return Ok(None);
                }
            }
        }
        let Some(state) = self.pipe.get(s.id, d.pipeline.index).filter(|p| p.gen == d.pipeline.gen).map(|p| p.state.clone()) else {
            s.stale();
            return Ok(None);
        };
        // still compiling, or failed: the app paints again when it hears PipelineReady
        let Some(program) = state.ready().cloned() else { return Ok(None) };
        let sid = s.id;
        let buf_map = self.buf.session(sid);
        let buffer = |id: Id| buf_map.and_then(|m| m.get(id.index)).filter(|b| b.gen == id.gen).map(|b| b.buf.clone());
        let vb = if d.vb.is_none() { None } else { Some(buffer(d.vb).ok_or("missing vertex buffer")?) };
        let non_indexed = d.flags & Draw::NON_INDEXED != 0;
        let width = if d.flags & Draw::INDEX_U32 != 0 { 4 } else { 2 };
        let ib = if non_indexed {
            None
        } else {
            let idx = buffer(d.ib).ok_or("missing index buffer")?;
            if (d.index[0] as u64 + d.index[1] as u64) * width > idx.size {
                return Err("index range exceeds buffer".into());
            }
            Some(idx)
        };

        // instances: the word view and the first instance in it
        if d.inst.id.is_none() && program.instance_slot().is_some() { return Err("a draw without instance data for a pipeline that reads instances".into()); }
        let inst_words = if !d.inst.id.is_none() && program.instance_slot().is_some() {
            let b = buffer(d.inst.id).ok_or("missing instance buffer")?;
            let end = (d.inst.off as u64 + d.inst.count as u64) * program.desc.instance_stride as u64 * 4;
            if end > b.size {
                return Err("instance range exceeds storage".into());
            }
            b.words.clone()
        } else {
            None
        };

        // uniform blocks into the frame constant buffer
        let cbs_at = sc.cbs.len();
        // (the pass's block is laid out once for the pass, a block per view: bound at draw time)
        let pass_slot = program.slot(pipeline_binding::PASS);
        for (which, source) in [(pipeline_binding::DRAW_CALL, d.uniforms[0]),
            (pipeline_binding::DRAW_LIST, d.uniforms[1]), (pipeline_binding::DYN, d.uniforms[2]), (pipeline_binding::SCOPE, d.uniforms[3])] {
            exec::uniform_slice(stream, source, align).ok_or("invalid uniform range")?;
            let Some(slot) = program.slot(which) else { continue };
            if source.is_empty() {
                sc.cbs.push((slot, 0, 0));
                continue;
            }
            if source.len > 4096 * 16 {
                return Err(format!("a {}-byte uniform block exceeds D3D11's 64 KiB constant buffer", source.len));
            }
            let (at, count) = cb_window(source);
            sc.cbs.push((slot, at, count));
        }
        let ubufs_at = sc.ubufs.len();
        for (i, slot) in program.bindings.get(pipeline_binding::BUFFERS..).unwrap_or(&[]).iter().enumerate() {
            if *slot == pipeline_binding::NONE {
                continue;
            }
            let id = if i < 4 { d.ubufs[i] } else { ext.map_or(Id::NONE, |e| id_at(arena, e.ubufs_extra, i - 4)) };
            let b = if id.is_none() { None } else { buffer(id) };
            sc.ubufs.push((*slot, b.map(|b| b.buf.clone())));
        }

        // instance ranges, each with its base window
        if d.inst_ranges.len != 0 && read_pairs(arena, d.inst_ranges).count() != d.inst_ranges.len as usize {
            return Err("malformed instance ranges".into());
        }
        let whole = (d.inst_ranges.len == 0).then_some([0, d.inst.count]);
        let ranges_at = sc.ranges.len();
        for [start, count] in whole.into_iter().chain(read_pairs(arena, d.inst_ranges)) {
            if start.checked_add(count).is_none_or(|end| end > d.inst.count) {
                return Err("instance range exceeds the draw's instances".into());
            }
            if count == 0 {
                continue;
            }
            let base = d.inst.off + start;
            let at = if program.instance_slot().is_some() {
                sc.bytes.put_window([base, 0, 0, 0])
            } else { 0 };
            sc.ranges.push((base, count, at));
        }

        // textures, by the shapes the pipeline declares; never an attachment of this pass
        let srvs_at = sc.srvs.len();
        let ntex = program.slot(pipeline_binding::TEXTURES).unwrap_or(0) as usize;
        for (i, shp) in program.textures.iter().enumerate().take(ntex.max(program.textures.len())) {
            let id = id_at(arena, d.tex, i);
            let tex = if id.is_none() { self.fallback(*shp)? } else { self.resolve(s, id).ok_or("missing sampled texture")? };
            if colors.iter().any(|(_, c)| Arc::ptr_eq(c, &tex)) || depth.as_ref().is_some_and(|dt| Arc::ptr_eq(dt, &tex)) {
                return Err("a texture sampled by the pass it renders into".into());
            }
            if !self.take_shared(&tex) {
                // the other process holds this image: the draw waits for a later frame
                s.stale();
                return Ok(None);
            }
            sc.srvs.push(Some(tex.view(*shp)?));
            if !id.is_none() {
                s.ledger.touch(Kind::Texture, id.index, id.gen, s.frame, now);
            }
        }
        // a pick draw: its id and twin mask at b12, the id twin of texture i at t(textures + 1 + i)
        let pick_cb = if pick {
            let mut mask = 0u32;
            sc.srvs.resize(srvs_at + program.textures.len() + 1, None);
            for (i, shp) in program.textures.iter().enumerate() {
                if *shp != shape::TEX2D || i >= 32 {
                    sc.srvs.push(None);
                    continue;
                }
                let twin_id = id_at(arena, d.pick_tex, i);
                let twin = if twin_id.is_none() { None } else { self.resolve(s, twin_id) };
                let twin = match twin {
                    Some(t) => {
                        if !matches!(t.desc.format, format::RGBA8 | format::BGRA8) {
                            return Err("pick twins require RGBA8/BGRA8".into());
                        }
                        mask |= 1 << i;
                        t
                    }
                    None => self.fallback(shape::TEX2D)?,
                };
                sc.srvs.push(Some(twin.view(shape::TEX2D)?));
            }
            Some(sc.bytes.put_window([d.pick, mask, 0, 0]))
        } else { None };

        // fixed function: per-attachment blend/write, depth, cull, scissor
        let (blend, depth_ext, raster_ext, topology) = if let Some(rs) = program.render_state {
            let topo = D3D_PRIMITIVE_TOPOLOGY(match rs.topology { 0 => 1, 1 => 2, 2 => 3, 4 => 5, _ => 4 });
            (
                self.dev.blend_state_ext(&rs),
                self.dev.depth_state_ext(&rs, depth.is_some()),
                self.dev.raster_state_ext(&rs, d.flags & Draw::WIREFRAME != 0),
                topo,
            )
        } else {
            let raw = program.desc.blend & pipeline_blend::RAW != 0;
            let add = program.desc.blend & pipeline_blend::ADD != 0;
            let mut modes = 0u32;
            for (i, c) in colors {
                let written = program.desc.outputs & (1 << i) != 0 || (program.desc.outputs == 0 && *i == 0);
                if !written {
                    continue;
                }
                if d.flags & Draw::BLEND != 0 && !raw && add && self.dev.blendable & (1 << c.desc.format) == 0 {
                    state.fail(format!("blend_op: @Add requires D3D11_FORMAT_SUPPORT_BLENDABLE for target format {}", c.desc.format));
                    return Ok(None);
                }
                modes |= 1 << (2 * i + 1);
                if d.flags & Draw::BLEND != 0 && !raw && self.dev.blendable & (1 << c.desc.format) != 0
                    && (add || matches!(c.desc.format, format::BGRA8 | format::RGBA8 | format::RGBA16F)) {
                    modes |= 1 << (2 * i);
                }
            }
            let blend = self.dev.blend_state(modes, program.desc.blend & pipeline_blend::MAX != 0, add);
            if add && !raw && d.flags & Draw::BLEND != 0 && blend.is_none() {
                state.fail("blend_op: @Add could not create a D3D11 blend state".into());
                return Ok(None);
            }
            (blend, None, None, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST)
        };
        let blend_color = ext.filter(|e| e.flags & draw_ext_flags::HAS_BLEND_COLOR != 0).map_or([0.0; 4], |e| e.blend_color);
        let stencil_ref = ext.filter(|e| e.flags & draw_ext_flags::HAS_STENCIL_REF != 0).map_or(0, |e| e.stencil_ref);
        let depth_state = if depth.is_none() { 0 } else { (if d.flags & Draw::DEPTH_WRITE != 0 { 1 } else { 2 }) + if d.flags & Draw::DEPTH_GREATER != 0 { 2 } else { 0 } };
        let draw_scissor = (!d.scissor.iter().any(|n| n.is_nan())).then_some(d.scissor);
        let scissor = if d.scissor.iter().any(|n| n.is_nan()) || pass.view_rects.len != 0 {
            // (a pass's views clip the draw's scissor to each view at draw time)
            RECT { left: 0, top: 0, right: target_size[0] as i32, bottom: target_size[1] as i32 }
        } else {
            let [mut x, mut y, w, h] = d.scissor;
            if let Some(seg) = &self.segment {
                x -= seg.origin[0];
                y -= seg.origin[1];
            }
            let x0 = x.max(0.0).min(target_size[0] as f32) as i32;
            let y0 = y.max(0.0).min(target_size[1] as f32) as i32;
            let x1 = (x + w).max(x0 as f32).min(target_size[0] as f32) as i32;
            let y1 = (y + h).max(y0 as f32).min(target_size[1] as f32) as i32;
            RECT { left: x0, top: y0, right: x1, bottom: y1 }
        };
        if scissor.right <= scissor.left || scissor.bottom <= scissor.top {
            return Ok(None);
        }

        s.ledger.touch(Kind::Pipeline, d.pipeline.index, d.pipeline.gen, s.frame, now);
        for id in [d.vb, d.ib, d.inst.id].into_iter().chain(d.ubufs).filter(|i| !i.is_none()) {
            s.ledger.touch(Kind::Buffer, id.index, id.gen, s.frame, now);
        }
        let index_format = if width == 4 { DXGI_FORMAT_R32_UINT } else { DXGI_FORMAT_R16_UINT };
        crate::compute::validate_draw(s, d, arena, &program.storage)?;
        if d.storage_buffers.len as usize != program.storage.len() { return Err("draw storage count mismatch".into()); }
        let mut storage = Vec::new();
        if !program.storage.is_empty() {
            let buf_map = self.buf.session(sid).ok_or("stale draw storage buffer")?;
            for (i, binding) in program.storage.iter().enumerate() {
                let id = id_at(arena, d.storage_buffers, i);
                let b = buf_map.get(id.index).filter(|b| b.gen == id.gen).ok_or("stale draw storage buffer")?;
                storage.push((binding.index, b.buf.words.clone()));
                s.ledger.touch(Kind::Buffer, id.index, id.gen, s.frame, now);
            }
        }
        Ok(Some(Prepared {
            storage, program,
            vb: vb.map(|b| b.buf.clone()),
            ib: ib.map(|b| b.buf.clone()),
            non_indexed,
            index_format,
            cbs: cbs_at..sc.cbs.len(),
            ubufs: ubufs_at..sc.ubufs.len(),
            srvs: srvs_at..sc.srvs.len(),
            inst_words,
            ranges: ranges_at..sc.ranges.len(),
            blend,
            blend_color,
            depth_state,
            depth_ext,
            stencil_ref,
            cull: cull as usize,
            raster_ext,
            topology,
            ext,
            scissor,
            draw_scissor,
            pass_slot, pick_cb,
            index_first: d.index[0],
            index_count: d.index[1],
        }))
    }
}

/// The size of the plane a pass renders into: an NV12 texture's chroma (layer 1) is half its
/// size both ways; any other layer is the texture's size.
fn plane_size(t: &Texture, layer: u32, mip: u16) -> [u32; 2] {
    if t.desc.format == format::NV12 && layer == 1 {
        [t.desc.w / 2, t.desc.h / 2]
    } else {
        t.desc.mip_size(u32::from(mip))
    }
}
