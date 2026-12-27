//! The two buffers: [`CmdWriter`] (Cx side: builds the CmdBuf, reusable every frame without
//! reallocation) and [`EventQueue`] / [`EventReader`] (HAL side queue, Cx side reader).
//! Typed arrays that ride in the byte arena (`DragItem`, `MenuItem`, `TouchPoint`, pipeline
//! blobs) are encoded field by field through [`Wire`], so no padding byte is ever read.

use crate::codec::ArenaSink;
use crate::events::HalEvent;
use crate::types::*;
use std::collections::VecDeque;

// ------------------------------------------------------------------ wire encoding

/// Little-endian field encoding of the small records that travel in the arena.
pub trait Wire: Sized + 'static {
    const SIZE: usize;
    fn write(&self, out: &mut Vec<u8>);
    fn read(b: &[u8]) -> Self;
}

fn w32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn w64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn r32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
fn r64(b: &[u8], at: usize) -> u64 {
    r32(b, at) as u64 | (r32(b, at + 4) as u64) << 32
}

impl Wire for BufferReadRange {
    const SIZE: usize = 24;
    fn write(&self, out: &mut Vec<u8>) { w32(out, self.id.index); w32(out, self.id.gen); w64(out, self.offset); w64(out, self.len); }
    fn read(b: &[u8]) -> Self { Self { id: Id::new(r32(b, 0), r32(b, 4)), offset: r64(b, 8), len: r64(b, 16) } }
}
impl Wire for crate::lease::Record {
    const SIZE: usize = 32;
    fn write(&self, out: &mut Vec<u8>) { w64(out, self.ptr); w64(out, self.len); w64(out, self.token); w32(out, self.order); w32(out, self.reserved); }
    fn read(b: &[u8]) -> Self { Self { ptr: r64(b, 0), len: r64(b, 8), token: r64(b, 16), order: r32(b, 24), reserved: r32(b, 28) } }
}

impl Wire for DragItem {
    const SIZE: usize = 8;
    fn write(&self, out: &mut Vec<u8>) {
        w32(out, self.kind);
        w32(out, self.str);
    }
    fn read(b: &[u8]) -> Self {
        DragItem { kind: r32(b, 0), str: r32(b, 4) }
    }
}

impl Wire for MenuItem {
    const SIZE: usize = 24;
    fn write(&self, out: &mut Vec<u8>) {
        w32(out, self.parent);
        w32(out, self.kind);
        w64(out, self.cmd);
        w32(out, self.key);
        w32(out, self.str);
    }
    fn read(b: &[u8]) -> Self {
        MenuItem { parent: r32(b, 0), kind: r32(b, 4), cmd: r64(b, 8), key: r32(b, 16), str: r32(b, 20) }
    }
}

impl Wire for TouchPoint {
    const SIZE: usize = 20;
    fn write(&self, out: &mut Vec<u8>) {
        w32(out, self.id);
        w32(out, self.phase);
        w32(out, self.x.to_bits());
        w32(out, self.y.to_bits());
        w32(out, self.force.to_bits());
    }
    fn read(b: &[u8]) -> Self {
        TouchPoint { id: r32(b, 0), phase: r32(b, 4), x: f32::from_bits(r32(b, 8)), y: f32::from_bits(r32(b, 12)), force: f32::from_bits(r32(b, 16)) }
    }
}

/// `XrEye`: orientation, position, fov, 4 bytes each (floats as their bits).
impl XrEye {
    fn write_wire(&self, bytes: &mut [u8]) {
        let values = self.pose.orientation.iter().chain(&self.pose.position).chain(&self.fov);
        for (slot, value) in bytes.chunks_exact_mut(4).zip(values) {
            slot.copy_from_slice(&value.to_le_bytes());
        }
    }
}

impl Wire for XrEye {
    const SIZE: usize = 11 * 4;
    fn write(&self, out: &mut Vec<u8>) {
        let mut bytes = [0; Self::SIZE];
        self.write_wire(&mut bytes);
        out.extend_from_slice(&bytes);
    }
    fn read(b: &[u8]) -> Self {
        let f = |i: usize| f32::from_bits(r32(b, i * 4));
        XrEye { pose: XrPose { orientation: [f(0), f(1), f(2), f(3)], position: [f(4), f(5), f(6)] }, fov: [f(7), f(8), f(9), f(10)] }
    }
}

impl ArFrameInfo {
    const CONFIDENCE_OFFSET: usize = 96 + XrDepth::SIZE;

    /// The same fixed-size record for an event and a waiting reader.
    pub(crate) fn wire_bytes(&self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        bytes[0..8].copy_from_slice(&self.seq.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.time_ns.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.tracking.to_le_bytes());
        self.camera.write_wire(&mut bytes[20..64]);
        for (slot, value) in bytes[64..80].chunks_exact_mut(4).zip(self.intrinsics) {
            slot.copy_from_slice(&value.to_le_bytes());
        }
        bytes[80..84].copy_from_slice(&self.image[0].to_le_bytes());
        bytes[84..88].copy_from_slice(&self.image[1].to_le_bytes());
        bytes[88..96].copy_from_slice(&self.picture.to_le_bytes());
        self.depth.write_wire(&mut bytes[96..Self::CONFIDENCE_OFFSET]);
        bytes[Self::CONFIDENCE_OFFSET..].copy_from_slice(&self.depth_confidence.to_le_bytes());
        bytes
    }
}

impl Wire for ArFrameInfo {
    const SIZE: usize = Self::CONFIDENCE_OFFSET + 8;
    fn write(&self, out: &mut Vec<u8>) { out.extend_from_slice(&self.wire_bytes()); }
    fn read(b: &[u8]) -> Self {
        Self {
            seq: r64(b, 0), time_ns: r64(b, 8), tracking: r32(b, 16),
            camera: XrEye::read(&b[20..64]), intrinsics: <[f32; 4]>::read(&b[64..80]),
            image: <[u32; 2]>::read(&b[80..88]), picture: r64(b, 88),
            depth: XrDepth::read(&b[96..Self::CONFIDENCE_OFFSET]),
            depth_confidence: r64(b, Self::CONFIDENCE_OFFSET),
        }
    }
}

/// `XrFrame`: its fields in declaration order, 4 bytes each (floats as their bits, integers as
/// u32; a hand's pinch strengths one u32 each).
impl Wire for XrFrame {
    const SIZE: usize = (7 + 2 * 11 + 2 * 19 + 2 * (1 + 21 * 7 + 5 + 1 + 7 + 4)) * 4;
    fn write(&self, out: &mut Vec<u8>) {
        let f = |out: &mut Vec<u8>, v: &[f32]| for x in v { w32(out, x.to_bits()); };
        let pose = |out: &mut Vec<u8>, p: &XrPose| { f(out, &p.orientation); f(out, &p.position); };
        pose(out, &self.head);
        for e in &self.eyes { pose(out, &e.pose); f(out, &e.fov); }
        for c in &self.controllers { pose(out, &c.grip_pose); pose(out, &c.aim_pose); f(out, &[c.trigger, c.grip]); w32(out, c.buttons); f(out, &c.stick); }
        for h in &self.hands {
            w32(out, h.flags);
            for j in &h.joints { pose(out, j); }
            f(out, &h.tips);
            w32(out, h.tips_active);
            pose(out, &h.aim_pose);
            for p in h.pinch { w32(out, p as u32); }
        }
    }
    fn read(b: &[u8]) -> Self {
        let mut at = 0;
        let mut u = || { let v = r32(b, at); at += 4; v };
        let pose = |u: &mut dyn FnMut() -> u32| {
            let mut f = || f32::from_bits(u());
            XrPose { orientation: [f(), f(), f(), f()], position: [f(), f(), f()] }
        };
        let f = |u: &mut dyn FnMut() -> u32| f32::from_bits(u());
        let head = pose(&mut u);
        let eye = |u: &mut dyn FnMut() -> u32| XrEye { pose: pose(u), fov: [f(u), f(u), f(u), f(u)] };
        let eyes = [eye(&mut u), eye(&mut u)];
        let controller = |u: &mut dyn FnMut() -> u32| XrController { grip_pose: pose(u), aim_pose: pose(u), trigger: f(u), grip: f(u), buttons: u(), stick: [f(u), f(u)] };
        let controllers = [controller(&mut u), controller(&mut u)];
        let hand = |u: &mut dyn FnMut() -> u32| {
            let mut h = XrHand { flags: u(), ..XrHand::default() };
            for j in &mut h.joints { *j = pose(u); }
            for t in &mut h.tips { *t = f(u); }
            h.tips_active = u();
            h.aim_pose = pose(u);
            for p in &mut h.pinch { *p = u() as u8; }
            h
        };
        let hands = [hand(&mut u), hand(&mut u)];
        XrFrame { head, eyes, controllers, hands }
    }
}

impl XrDepth {
    fn write_wire(&self, bytes: &mut [u8]) {
        let fields = [self.width, self.height, self.layers, self.near.to_bits(), self.far.to_bits()];
        for (slot, field) in bytes[..20].chunks_exact_mut(4).zip(fields) {
            slot.copy_from_slice(&field.to_le_bytes());
        }
        self.views[0].write_wire(&mut bytes[20..64]);
        self.views[1].write_wire(&mut bytes[64..108]);
        bytes[108..116].copy_from_slice(&self.image.to_le_bytes());
    }
}

impl Wire for XrDepth {
    const SIZE: usize = (5 + 2 * 11 + 2) * 4;
    fn write(&self, out: &mut Vec<u8>) {
        let mut bytes = [0; Self::SIZE];
        self.write_wire(&mut bytes);
        out.extend_from_slice(&bytes);
    }
    fn read(b: &[u8]) -> Self {
        let mut at = 0;
        let mut u = || { let v = r32(b, at); at += 4; v };
        let (width, height, layers) = (u(), u(), u());
        let mut f = || f32::from_bits(u());
        let (near, far) = (f(), f());
        let mut eye_view = || XrEye { pose: XrPose { orientation: [f(), f(), f(), f()], position: [f(), f(), f()] }, fov: [f(), f(), f(), f()] };
        let views = [eye_view(), eye_view()];
        let image = u() as u64 | (u() as u64) << 32;
        XrDepth { width, height, layers, near, far, views, image }
    }
}

impl Wire for [u32; 2] {
    const SIZE: usize = 8;
    fn write(&self, out: &mut Vec<u8>) {
        w32(out, self[0]);
        w32(out, self[1]);
    }
    fn read(b: &[u8]) -> Self {
        [r32(b, 0), r32(b, 4)]
    }
}

impl Wire for u32 {
    const SIZE: usize = 4;
    fn write(&self, out: &mut Vec<u8>) {
        w32(out, *self);
    }
    fn read(b: &[u8]) -> Self {
        r32(b, 0)
    }
}

impl Wire for [f32; 4] {
    const SIZE: usize = 16;
    fn write(&self, out: &mut Vec<u8>) {
        for v in self { w32(out, v.to_bits()); }
    }
    fn read(b: &[u8]) -> Self {
        std::array::from_fn(|i| f32::from_bits(r32(b, i * 4)))
    }
}

impl Wire for Layer {
    const SIZE: usize = 148;
    fn write(&self, out: &mut Vec<u8>) {
        for v in [self.kind, self.draws.off, self.draws.len, self.native.index, self.native.gen] {
            w32(out, v);
        }
        for v in self.rect.iter().chain(&self.clip).chain(&self.radius).chain(&self.transform) {
            w32(out, v.to_bits());
        }
        w32(out, self.opacity.to_bits());
        for v in [self.flags, self.occluders.off, self.occluders.len] { w32(out, v); }
    }
    fn read(b: &[u8]) -> Self {
        let floats = |at| std::array::from_fn(|i| f32::from_bits(r32(b, at + i * 4)));
        Self {
            kind: r32(b, 0),
            draws: Range { off: r32(b, 4), len: r32(b, 8) },
            native: Id::new(r32(b, 12), r32(b, 16)),
            rect: floats(20), clip: floats(36), radius: floats(52),
            transform: std::array::from_fn(|i| f32::from_bits(r32(b, 68 + i * 4))),
            opacity: f32::from_bits(r32(b, 132)), flags: r32(b, 136),
            occluders: Range { off: r32(b, 140), len: r32(b, 144) },
        }
    }
}

impl Wire for PipelineDesc {
    const SIZE: usize = 100;
    fn write(&self, out: &mut Vec<u8>) {
        for r in [self.code, self.bindings, self.vertex_layout] {
            w32(out, r.off);
            w32(out, r.len);
        }
        for f in self.color_formats {
            w32(out, f);
        }
        for v in [self.blend, self.flags, self.shader, self.name, self.source, self.instance_stride, self.varyings, self.outputs] {
            w32(out, v);
        }
        for r in [self.storage_buffers, self.compute] { w32(out, r.off); w32(out, r.len); }
        w32(out, self.storage_push_size);
        w32(out, self.render_state.off);
        w32(out, self.render_state.len);
    }
    fn read(b: &[u8]) -> Self {
        let rg = |at| Range { off: r32(b, at), len: r32(b, at + 4) };
        PipelineDesc {
            code: rg(0),
            bindings: rg(8),
            vertex_layout: rg(16),
            color_formats: [r32(b, 24), r32(b, 28), r32(b, 32), r32(b, 36)],
            blend: r32(b, 40),
            flags: r32(b, 44),
            shader: r32(b, 48),
            name: r32(b, 52),
            source: r32(b, 56),
            instance_stride: r32(b, 60),
            varyings: r32(b, 64),
            outputs: r32(b, 68),
            storage_buffers: rg(72),
            compute: rg(80),
            storage_push_size: r32(b, 88),
            render_state: rg(92),
        }
    }
}

impl Wire for RenderStateDesc {
    const SIZE: usize = 112;
    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&[
            self.topology, self.front_face, self.cull, self.state_flags,
            self.depth_compare, self.stencil_read_mask, self.stencil_write_mask, self._pad0,
        ]);
        out.extend_from_slice(&self.stencil_front);
        out.extend_from_slice(&self.stencil_back);
        w32(out, self.depth_bias as u32);
        w32(out, self.depth_bias_slope_bits);
        w32(out, self.depth_bias_clamp_bits);
        out.extend_from_slice(&self.color_write_mask);
        out.extend_from_slice(&self.blend_enable);
        for p in &self.blend_params {
            out.extend_from_slice(p);
        }
        w32(out, self.sample_mask);
        for f in self.color_formats_extra { w32(out, f); }
    }
    fn read(b: &[u8]) -> Self {
        Self {
            topology: b[0],
            front_face: b[1],
            cull: b[2],
            state_flags: b[3],
            depth_compare: b[4],
            stencil_read_mask: b[5],
            stencil_write_mask: b[6],
            _pad0: b[7],
            stencil_front: [b[8], b[9], b[10], b[11]],
            stencil_back: [b[12], b[13], b[14], b[15]],
            depth_bias: r32(b, 16) as i32,
            depth_bias_slope_bits: r32(b, 20),
            depth_bias_clamp_bits: r32(b, 24),
            color_write_mask: std::array::from_fn(|i| b[28 + i]),
            blend_enable: std::array::from_fn(|i| b[36 + i]),
            blend_params: std::array::from_fn(|i| std::array::from_fn(|k| b[44 + i * 6 + k])),
            sample_mask: r32(b, 92),
            color_formats_extra: std::array::from_fn(|i| r32(b, 96 + i * 4)),
        }
    }
}

impl RenderStateDesc {
    /// The size of the record before eight colour targets: four write masks, blend enables and
    /// blend parameters, the sample mask and eight bytes of padding.
    pub const LEGACY_SIZE: usize = 72;

    /// A record of [`Self::LEGACY_SIZE`] (older captures' pipelines): its four targets as the
    /// first four, the rest unused.
    pub fn read_legacy(b: &[u8]) -> Self {
        let mut wide = [0u8; Self::SIZE];
        wide[..28].copy_from_slice(&b[..28]);
        wide[28..32].copy_from_slice(&b[28..32]);
        wide[36..40].copy_from_slice(&b[32..36]);
        wide[44..68].copy_from_slice(&b[36..60]);
        wide[92..96].copy_from_slice(&b[60..64]);
        Self::read(&wide)
    }
}

impl Wire for PassColorExtra {
    const SIZE: usize = 124;
    fn write(&self, out: &mut Vec<u8>) {
        for id in self.color { w32(out, id.index); w32(out, id.gen); }
        out.extend_from_slice(&self.load);
        for c in self.clear { for v in c { w32(out, v.to_bits()); } }
        for l in self.layer { w32(out, l); }
        for m in self.color_mip { out.extend_from_slice(&m.to_le_bytes()); }
    }
    fn read(b: &[u8]) -> Self {
        Self {
            color: std::array::from_fn(|i| Id { index: r32(b, i * 8), gen: r32(b, i * 8 + 4) }),
            load: [b[32], b[33], b[34], b[35]],
            clear: std::array::from_fn(|i| std::array::from_fn(|k| f32::from_bits(r32(b, 36 + i * 16 + k * 4)))),
            layer: std::array::from_fn(|i| r32(b, 100 + i * 4)),
            color_mip: std::array::from_fn(|i| u16::from_le_bytes([b[116 + i * 2], b[117 + i * 2]])),
        }
    }
}

/// Every colour attachment slot of `pass`: its four, then its [`Pass::color_extra`] record's
/// ([`Id::NONE`] when it has none, or the record leaves `arena`).
pub fn pass_colors(arena: &[u8], pass: &Pass) -> [ColorSlot; MAX_COLOR_ATTACHMENTS] {
    let extra = pass_color_extra(arena, pass).map_or_else(PassColorExtra::default, PassColorExtra::read);
    std::array::from_fn(|i| match i.checked_sub(4) {
        None => ColorSlot { id: pass.color[i], load: pass.load[i], clear: pass.clear[i], layer: pass.layer[i], mip: pass.color_mip[i] },
        Some(k) => ColorSlot { id: extra.color[k], load: extra.load[k], clear: extra.clear[k], layer: extra.layer[k], mip: extra.color_mip[k] },
    })
}

/// The bytes of a pass's [`PassColorExtra`] record: none without one, or when its range is not
/// one whole record inside `arena`.
fn pass_color_extra<'a>(arena: &'a [u8], pass: &Pass) -> Option<&'a [u8]> {
    let r = pass.color_extra;
    let start = r.off as usize;
    (r.len as usize == PassColorExtra::SIZE).then(|| arena.get(start..start.checked_add(PassColorExtra::SIZE)?)).flatten()
}

/// Whether a pass's colour attachments read as written: no record, or one whole record.
pub fn pass_colors_valid(arena: &[u8], pass: &Pass) -> bool {
    pass.color_extra.len == 0 || pass_color_extra(arena, pass).is_some()
}

impl Wire for HalSamplerDesc {
    const SIZE: usize = 8;
    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&[
            self.address_u, self.address_v, self.address_w, self.filter_flags,
            self.compare, self.max_anisotropy, self.lod_min_q4, self.lod_max_q2,
        ]);
    }
    fn read(b: &[u8]) -> Self {
        Self {
            address_u: b[0],
            address_v: b[1],
            address_w: b[2],
            filter_flags: b[3],
            compare: b[4],
            max_anisotropy: b[5],
            lod_min_q4: b[6],
            lod_max_q2: b[7],
        }
    }
}

impl Wire for DrawExt {
    const SIZE: usize = 84;
    fn write(&self, out: &mut Vec<u8>) {
        w32(out, self.draw_index);
        w32(out, self.flags);
        w32(out, self.ubufs_extra.off);
        w32(out, self.ubufs_extra.len);
        w32(out, self.samplers.off);
        w32(out, self.samplers.len);
        for v in self.blend_color { w32(out, v.to_bits()); }
        w32(out, self.stencil_ref);
        for v in self.viewport_override { w32(out, v.to_bits()); }
        for v in self.depth_range { w32(out, v.to_bits()); }
        w32(out, self.base_vertex as u32);
        w32(out, self.occlusion_set.index);
        w32(out, self.occlusion_set.gen);
        w32(out, self.occlusion_query);
    }
    fn read(b: &[u8]) -> Self {
        Self {
            draw_index: r32(b, 0),
            flags: r32(b, 4),
            ubufs_extra: Range { off: r32(b, 8), len: r32(b, 12) },
            samplers: Range { off: r32(b, 16), len: r32(b, 20) },
            blend_color: [
                f32::from_bits(r32(b, 24)), f32::from_bits(r32(b, 28)),
                f32::from_bits(r32(b, 32)), f32::from_bits(r32(b, 36)),
            ],
            stencil_ref: r32(b, 40),
            viewport_override: [
                f32::from_bits(r32(b, 44)), f32::from_bits(r32(b, 48)),
                f32::from_bits(r32(b, 52)), f32::from_bits(r32(b, 56)),
            ],
            depth_range: [f32::from_bits(r32(b, 60)), f32::from_bits(r32(b, 64))],
            base_vertex: r32(b, 68) as i32,
            occlusion_set: Id { index: r32(b, 72), gen: r32(b, 76) },
            occlusion_query: r32(b, 80),
        }
    }
}

impl Wire for TextureCopyParams {
    const SIZE: usize = 52;
    fn write(&self, out: &mut Vec<u8>) {
        w32(out, self.src_mip);
        w32(out, self.src_layer);
        for v in self.src_origin { w32(out, v); }
        w32(out, self.dst_mip);
        w32(out, self.dst_layer);
        for v in self.dst_origin { w32(out, v); }
        for v in self.extent { w32(out, v); }
    }
    fn read(b: &[u8]) -> Self {
        Self {
            src_mip: r32(b, 0),
            src_layer: r32(b, 4),
            src_origin: [r32(b, 8), r32(b, 12), r32(b, 16)],
            dst_mip: r32(b, 20),
            dst_layer: r32(b, 24),
            dst_origin: [r32(b, 28), r32(b, 32), r32(b, 36)],
            extent: [r32(b, 40), r32(b, 44), r32(b, 48)],
        }
    }
}

/// Reads the [`DrawExt`] wire records in `r` (byte range into `arena`).
pub fn read_draw_exts(arena: &[u8], r: Range) -> impl Iterator<Item = DrawExt> + '_ {
    let a = r.off as usize;
    let bytes = a.checked_add(r.len as usize).and_then(|e| arena.get(a..e)).unwrap_or(&[]);
    bytes.chunks_exact(DrawExt::SIZE).map(DrawExt::read)
}

/// Finds the [`DrawExt`] record for `draw_index` within a pass's `draw_exts` range.
pub fn draw_ext_for(arena: &[u8], r: Range, draw_index: u32) -> Option<DrawExt> {
    if r.is_empty() {
        return None;
    }
    read_draw_exts(arena, r).find(|e| e.draw_index == draw_index)
}

/// Reads dynamic [`HalSamplerDesc`] records in `r` (byte range into `arena`).
pub fn read_samplers(arena: &[u8], r: Range) -> impl Iterator<Item = HalSamplerDesc> + '_ {
    let a = r.off as usize;
    let bytes = a.checked_add(r.len as usize).and_then(|e| arena.get(a..e)).unwrap_or(&[]);
    bytes.chunks_exact(HalSamplerDesc::SIZE).map(HalSamplerDesc::read)
}

/// The items a range of the arena holds (`count` records); a truncated range yields fewer.
pub fn read_items<T: Wire>(bytes: &[u8], count: u32) -> impl Iterator<Item = T> + '_ {
    bytes.chunks_exact(T::SIZE).take(count as usize).map(T::read)
}

/// The strings a range holds (`count` of u32 length + utf8 bytes); a damaged tail ends the list.
pub fn read_strs(bytes: &[u8], count: u32) -> Vec<String> {
    let mut out = Vec::new();
    let mut at = 0usize;
    for _ in 0..count {
        let Some(head) = bytes.get(at..at + 4) else { break };
        let len = r32(head, 0) as usize;
        let Some(s) = bytes.get(at + 4..at + 4 + len) else { break };
        out.push(String::from_utf8_lossy(s).into_owned());
        at += 4 + len;
    }
    out
}

/// The pairs an element range of the arena names (see [`CmdWriter::put_pairs`]); a range that
/// leaves the arena yields none.
pub fn read_pairs(arena: &[u8], r: Range) -> impl Iterator<Item = [u32; 2]> + '_ {
    let (a, b) = (r.off as usize * 8, (r.off as usize).saturating_add(r.len as usize).saturating_mul(8));
    arena.get(a..b).unwrap_or(&[]).chunks_exact(8).map(<[u32; 2]>::read)
}

/// Native-layer occluders: an element range of 16-byte x, y, width, height rectangles.
pub fn read_rects(arena: &[u8], r: Range) -> impl Iterator<Item = [f32; 4]> + '_ {
    let a = (r.off as usize).saturating_mul(16);
    let b = (r.off as usize).saturating_add(r.len as usize).saturating_mul(16);
    arena.get(a..b).unwrap_or(&[]).chunks_exact(16).map(<[f32; 4]>::read)
}

/// The ids an element range of the arena names (see [`CmdWriter::put_ids`]); a range that leaves
/// the arena yields none.
pub fn read_ids(arena: &[u8], r: Range) -> impl Iterator<Item = Id> + '_ {
    read_pairs(arena, r).map(|[index, gen]| Id { index, gen })
}

/// Element `i` of an id range (see [`CmdWriter::put_ids`]); [`Id::NONE`] past its end.
pub fn id_at(arena: &[u8], r: Range, i: usize) -> Id {
    pair_at(arena, r, i).map_or(Id::NONE, |[index, gen]| Id { index, gen })
}

/// Element `i` of a pair range (see [`CmdWriter::put_pairs`]); `None` past its end.
pub fn pair_at(arena: &[u8], r: Range, i: usize) -> Option<[u32; 2]> {
    if i >= r.len as usize {
        return None;
    }
    let at = (r.off as usize).saturating_add(i).saturating_mul(8);
    at.checked_add(8).and_then(|end| arena.get(at..end)).map(<[u32; 2]>::read)
}

/// The payload of an event that carries dragged items: the `DragItem`s, then each item's string
/// record, `str` being the record's offset in the payload.
pub fn pack_drag_items(items: &[(u32, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut at = items.len() * DragItem::SIZE;
    for (kind, s) in items {
        DragItem { kind: *kind, str: at as u32 }.write(&mut out);
        at += 4 + s.len();
    }
    for (_, s) in items {
        w32(&mut out, s.len() as u32);
        out.extend_from_slice(s.as_bytes());
    }
    out
}

/// (kind, string) of the `count` items of an event payload; a damaged payload ends the list.
pub fn read_drag_items(payload: &[u8], count: u32) -> Vec<(u32, String)> {
    read_items::<DragItem>(payload, count)
        .map_while(|i| {
            let at = i.str as usize;
            let len = r32(payload.get(at..at + 4)?, 0) as usize;
            let s = payload.get(at + 4..at + 4 + len)?;
            Some((i.kind, String::from_utf8_lossy(s).into_owned()))
        })
        .collect()
}

/// Strings as a payload (u32 length + bytes each); read back with [`read_strs`].
pub fn pack_strs(strs: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for s in strs {
        w32(&mut out, s.len() as u32);
        out.extend_from_slice(s.as_bytes());
    }
    out
}

/// A `Forward` payload: the event field by field (tag, window, time, floats, words), then its
/// own payload bytes; `data` is rewritten by the HAL to name them in the child's arena.
pub fn pack_forward(e: &RawEvent, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(FORWARD_HEAD + payload.len());
    w32(&mut out, e.tag as u32);
    w32(&mut out, e.window.index);
    w32(&mut out, e.window.gen);
    w64(&mut out, e.time_ns);
    for f in e.a {
        w64(&mut out, f.to_bits());
    }
    for b in e.b {
        w64(&mut out, b);
    }
    out.extend_from_slice(payload);
    out
}

const FORWARD_HEAD: usize = 4 + 8 + 8 + 32 + 24;

/// The event and payload of a `Forward` command; `None` when it is shorter than its header.
/// The returned event has `window` and `data` unset (the HAL fills them for the child).
pub fn unpack_forward(b: &[u8]) -> Option<(RawEvent, &[u8])> {
    if b.len() < FORWARD_HEAD {
        return None;
    }
    let mut a = [0.0f64; 4];
    for (i, f) in a.iter_mut().enumerate() {
        *f = f64::from_bits(r64(b, 20 + 8 * i));
    }
    let words = [r64(b, 52), r64(b, 60), r64(b, 68)];
    let e = RawEvent { tag: r32(b, 0) as u16, window: Id::NONE, time_ns: r64(b, 12), a, b: words, data: Range::default() };
    Some((e, &b[FORWARD_HEAD..]))
}

/// One record of a `DomainListed` payload.
#[derive(Clone, Debug, PartialEq)]
pub struct DomainInfo {
    pub domain: u32,
    pub parent: u32,
    pub state: u32,
    pub phase: u32,
    pub pct: f32,
    pub app: String,
}

/// The records of a `DomainListed` event: five words and the app string each.
pub fn pack_domains(list: &[DomainInfo]) -> Vec<u8> {
    let mut out = Vec::new();
    for d in list {
        for v in [d.domain, d.parent, d.state, d.phase, d.pct.to_bits(), d.app.len() as u32] {
            w32(&mut out, v);
        }
        out.extend_from_slice(d.app.as_bytes());
    }
    out
}

/// The `count` records of a `DomainListed` payload; a damaged tail ends the list.
pub fn read_domains(b: &[u8], count: u32) -> Vec<DomainInfo> {
    let mut out = Vec::new();
    let mut at = 0usize;
    for _ in 0..count {
        let Some(head) = b.get(at..at + 24) else { break };
        let len = r32(head, 20) as usize;
        let Some(app) = b.get(at + 24..at + 24 + len) else { break };
        out.push(DomainInfo {
            domain: r32(head, 0),
            parent: r32(head, 4),
            state: r32(head, 8),
            phase: r32(head, 12),
            pct: f32::from_bits(r32(head, 16)),
            app: String::from_utf8_lossy(app).into_owned(),
        });
        at += 24 + len;
    }
    out
}

/// A parsed `PipelineCreate` blob.
pub struct PipelineBlob<'a> {
    pub raw: &'a [u8],
    pub desc: PipelineDesc,
    pub code: &'a [u8],
    pub bindings: Vec<u32>,
    pub vertex_layout: Vec<u32>,
    pub render_state: Option<RenderStateDesc>,
}

impl<'a> PipelineBlob<'a> {
    /// `None` when the blob is shorter than its header or a range leaves it.
    pub fn parse(blob: &'a [u8]) -> Option<PipelineBlob<'a>> {
        if blob.len() < PipelineDesc::SIZE {
            return None;
        }
        let desc = PipelineDesc::read(blob);
        let part = |r: Range| {
            let a = r.off as usize;
            blob.get(a..a.checked_add(r.len as usize)?)
        };
        let words = |r: Range| part(r).map(|b| b.chunks_exact(4).map(|c| r32(c, 0)).collect::<Vec<u32>>());
        let render_state = if desc.flags & pipeline_flags::EXTENDED_STATE != 0 {
            let b = part(desc.render_state)?;
            match b.len() {
                RenderStateDesc::SIZE => Some(RenderStateDesc::read(b)),
                RenderStateDesc::LEGACY_SIZE => Some(RenderStateDesc::read_legacy(b)),
                _ => return None,
            }
        } else {
            None
        };
        Some(PipelineBlob {
            raw: blob,
            desc,
            code: part(desc.code)?,
            bindings: words(desc.bindings)?,
            vertex_layout: words(desc.vertex_layout)?,
            render_state,
        })
    }
}

// ------------------------------------------------------------------ CmdWriter

fn intersect_rect(a: [f32; 4], b: [f32; 4]) -> Option<[f32; 4]> {
    if !a.iter().chain(&b).all(|v| v.is_finite()) { return None; }
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = (a[0] + a[2]).min(b[0] + b[2]);
    let y1 = (a[1] + a[3]).min(b[1] + b[3]);
    (x1 > x0 && y1 > y0).then_some([x0, y0, x1 - x0, y1 - y0])
}

fn union_rect(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let x = a[0].min(b[0]);
    let y = a[1].min(b[1]);
    [x, y, (a[0] + a[2]).max(b[0] + b[2]) - x, (a[1] + a[3]).max(b[1] + b[3]) - y]
}

fn merge_closest(rects: &mut [[f32; 4]; 9]) {
    let mut best = (f64::INFINITY, f64::INFINITY, 0, 1);
    for i in 0..rects.len() {
        for j in i + 1..rects.len() {
            let (a, b) = (rects[i], rects[j]);
            let dx = (a[0] as f64 - b[0] as f64 - b[2] as f64).max(b[0] as f64 - a[0] as f64 - a[2] as f64).max(0.0);
            let dy = (a[1] as f64 - b[1] as f64 - b[3] as f64).max(b[1] as f64 - a[1] as f64 - a[3] as f64).max(0.0);
            let union = union_rect(a, b);
            let score = (dx * dx + dy * dy, union[2] as f64 * union[3] as f64, i, j);
            if score < best { best = score; }
        }
    }
    rects[best.2] = union_rect(rects[best.2], rects[best.3]);
    rects[best.3] = rects[8];
}

/// Runs copied into writer-owned storage. Chunks never grow after allocation, so earlier
/// commands keep valid addresses through submission. Runs start 16-byte aligned.
#[derive(Default)]
struct UploadChunks {
    chunks: Vec<Vec<u8>>,
    at: usize,
}

/// The first chunk retains storage for small uploads such as glyph rectangles.
const UPLOAD_CHUNK: usize = 256 << 10;

impl UploadChunks {
    fn keep(&mut self, bytes: &[u8]) -> Slice {
        self.keep_rows(bytes.len(), std::iter::once(bytes))
    }

    fn keep_rows<'a>(&mut self, len: usize, rows: impl Iterator<Item = &'a [u8]>) -> Slice {
        if len == 0 {
            return Slice::EMPTY;
        }
        loop {
            if self.at == self.chunks.len() {
                // Geometric growth, with no relocation of runs already encoded in this turn.
                let used: usize = self.chunks.iter().map(Vec::len).sum();
                let capacity = len.saturating_add(15).max(UPLOAD_CHUNK).max(used);
                self.chunks.push(Vec::with_capacity(capacity));
            }
            let dst = &mut self.chunks[self.at];
            let base = dst.as_ptr() as usize;
            let start = (base + dst.len()).next_multiple_of(16) - base;
            if len <= dst.capacity().saturating_sub(start) {
                dst.resize(start, 0);
                for row in rows {
                    // Even a malformed iterator must never grow a chunk with earlier live runs.
                    assert!(row.len() <= start + len - dst.len());
                    dst.extend_from_slice(row);
                }
                assert_eq!(dst.len() - start, len);
                return Slice { ptr: dst[start..].as_ptr(), len };
            }
            self.at += 1;
        }
    }

    fn clear(&mut self, keep_all: bool) {
        let mut first = true;
        self.chunks.retain_mut(|chunk| {
            let keep = keep_all || !chunk.is_empty() || (first && chunk.capacity() <= UPLOAD_CHUNK);
            first = false;
            chunk.clear();
            keep
        });
        self.at = 0;
    }
}

/// Cx's builder of one loop turn's CmdBuf. Every vector keeps its capacity across [`clear`], so a
/// steady-state frame allocates nothing.
///
/// Nothing the writer encodes points at the caller's memory unless the caller built that
/// [`Slice`] itself (unsafe [`Slice::of`]): upload bytes are copied in at the call.
///
/// [`clear`]: CmdWriter::clear
#[derive(Default)]
pub struct CmdWriter {
    session: u32,
    cmds: Vec<Cmd>,
    arena: Vec<u8>,
    uniforms: Vec<u8>,
    uniform_align: u32,
    uploads: UploadChunks,
    /// A quiet frame retains the high-water storage for volume edits.
    volume_uploads: UploadChunks,
    owned_uploads: Vec<Vec<u8>>,
    frames: Vec<FramePacket>,
    passes: Vec<Pass>,
    draws: Vec<Draw>,
    draw_exts: Vec<DrawExt>,
    layers: Vec<Layer>,
    // Optional precise input bounds, only for draws following a native slot. CPU-side
    // builder scratch: the wire contract still carries the resulting Layer.occluders.
    input_draws: Vec<(usize, Range)>,
    input_rects: Vec<[f32; 4]>,
    open_frame: Option<OpenFrame>,
}

struct OpenFrame {
    uniform_base: usize,
    frame: u64,
    meta: FrameMeta,
    pass0: u32,
    draw0: u32,
    layer0: u32,
    pass_draw0: Option<u32>,
    pass_ext0: usize,
    split_pass: Option<usize>,
    segment_draw0: u32,
}

impl CmdWriter {
    pub fn new(session: u32) -> CmdWriter {
        CmdWriter { session, ..Default::default() }
    }

    pub fn session(&self) -> u32 {
        self.session
    }

    pub fn push(&mut self, cmd: Cmd) {
        self.cmds.push(cmd);
    }

    pub fn len(&self) -> usize {
        self.cmds.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cmds.is_empty()
    }

    pub fn cmds(&self) -> &[Cmd] {
        &self.cmds
    }

    pub fn arena(&self) -> &[u8] {
        &self.arena
    }

    /// Copies `v` into upload memory and returns a slice valid until [`CmdWriter::clear`].
    /// For a pass or draw uniform block, use [`CmdWriter::put_uniform`].
    pub fn keep<T: Scalar>(&mut self, v: &[T]) -> Slice {
        // SAFETY: a `Scalar` has no padding: every byte of `v` is initialized
        let bytes = unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, std::mem::size_of_val(v)) };
        self.uploads.keep(bytes)
    }

    fn own_upload(&mut self, bytes: Vec<u8>) -> Slice {
        // Moving the Vec leaves its payload at the address the command will read.
        let run = Slice { ptr: bytes.as_ptr(), len: bytes.len() };
        self.owned_uploads.push(bytes);
        run
    }

    /// [`CmdWriter::buffer_update`] with bytes the writer takes: they move in without a copy.
    pub fn buffer_update_owned(&mut self, id: Id, off: u64, bytes: Vec<u8>) {
        let bytes = self.own_upload(bytes);
        self.push(Cmd::buffer_update(id, off, bytes));
    }

    /// [`CmdWriter::texture_update`] with bytes the writer takes: they move in without a copy.
    pub fn texture_update_owned(&mut self, id: Id, mip: u16, rect: [u32; 4], layer: u32, mut bytes: Vec<u8>) {
        // the run's length is one word (`k::slice32`)
        bytes.truncate(u32::MAX as usize);
        let bytes = self.own_upload(bytes);
        self.push(Cmd::texture_update(id, mip, rect, layer, bytes));
    }

    /// [`CmdWriter::buffer_update`] without the copy: the command points at `bytes`.
    ///
    /// # Safety
    /// `bytes` must stay alive and unchanged until this batch has been submitted.
    pub unsafe fn buffer_update_borrowed(&mut self, id: Id, off: u64, bytes: &[u8]) {
        self.push(Cmd::buffer_update(id, off, Slice::from_bytes(bytes)));
    }

    /// [`CmdWriter::buffer_update_parts`] without the copies: each part's record points at its
    /// bytes. Nothing is sent for no parts.
    ///
    /// # Safety
    /// Every part's bytes must stay alive and unchanged until this batch has been submitted.
    pub unsafe fn buffer_update_parts_borrowed<'b>(&mut self, id: Id, parts: impl IntoIterator<Item = (u64, &'b [u8])>) {
        let off = self.arena.len();
        for (dst, bytes) in parts {
            BufferParts::put_record(&mut self.arena, dst, bytes.as_ptr(), bytes.len());
        }
        if self.arena.len() > off {
            let table = PartsTable(self.range_from(off));
            self.push(Cmd::buffer_update_parts(id, table));
        }
    }

    /// [`CmdWriter::texture_update`] without the copy: the command points at `bytes`.
    ///
    /// # Safety
    /// As [`CmdWriter::buffer_update_borrowed`].
    pub unsafe fn texture_update_borrowed(&mut self, id: Id, mip: u16, rect: [u32; 4], layer: u32, bytes: &[u8]) {
        self.push(Cmd::texture_update(id, mip, rect, layer, Slice::from_bytes(&bytes[..bytes.len().min(u32::MAX as usize)])));
    }

    /// A packed 3D box whose storage the writer takes through submission.
    pub fn texture_update_3d_owned(&mut self, id: Id, rect: [u32; 4], z_depth: [u16; 2], bytes: Vec<u8>) {
        assert!(u32::try_from(bytes.len()).is_ok(), "split volume uploads before encoding");
        let bytes = self.own_upload(bytes);
        self.push(Cmd::texture_update_3d(id, rect, z_depth, bytes));
    }

    /// Pack the rows of one volume box directly into writer storage held through submission.
    pub fn texture_update_3d_rows<'a>(&mut self, id: Id, rect: [u32; 4], z_depth: [u16; 2],
        length: usize, rows: impl Iterator<Item = &'a [u8]>) {
        assert!(u32::try_from(length).is_ok(), "split volume uploads before encoding");
        let bytes = self.volume_uploads.keep_rows(length, rows);
        self.push(Cmd::texture_update_3d(id, rect, z_depth, bytes));
    }

    /// A contiguous box of a retained volume.
    ///
    /// # Safety
    /// The bytes must stay alive and unchanged until this batch has been submitted.
    pub unsafe fn texture_update_3d_borrowed(&mut self, id: Id, rect: [u32; 4], z_depth: [u16; 2], bytes: &[u8]) {
        assert!(u32::try_from(bytes.len()).is_ok(), "split volume uploads before encoding");
        self.push(Cmd::texture_update_3d(id, rect, z_depth, unsafe { Slice::from_bytes(bytes) }));
    }

    /// One ordered buffer-read request; only its range metadata is copied into the command.
    pub fn read_buffers(&mut self, req: u32, ranges: &[BufferReadRange]) {
        let mut bytes = Vec::with_capacity(ranges.len() * BufferReadRange::SIZE);
        for range in ranges { range.write(&mut bytes); }
        self.buffer_readbacks(req, &bytes);
    }

    /// Copies a typed record array into the arena.
    pub fn put_items<T: Wire>(&mut self, items: &[T]) -> Range {
        let off = self.arena.len();
        for i in items {
            i.write(&mut self.arena);
        }
        self.range_from(off)
    }

    /// Sets the colour attachments of `pass` to `slots` (at most [`MAX_COLOR_ATTACHMENTS`]): the
    /// first four in the pass, the rest in a [`PassColorExtra`] record in the arena (what
    /// [`pass_colors`] reads back).
    pub fn put_pass_colors(&mut self, pass: &mut Pass, slots: &[ColorSlot]) {
        assert!(slots.len() <= MAX_COLOR_ATTACHMENTS, "CmdWriter: {} colour attachments", slots.len());
        let mut extra = PassColorExtra::default();
        // the inline slots past `slots` are cleared: a pass written again keeps none of before
        for i in slots.len()..4 {
            (pass.color[i], pass.load[i], pass.clear[i], pass.layer[i], pass.color_mip[i]) = (Id::NONE, 0, [0.0; 4], 0, 0);
        }
        for (i, c) in slots.iter().enumerate() {
            match i.checked_sub(4) {
                None => (pass.color[i], pass.load[i], pass.clear[i], pass.layer[i], pass.color_mip[i]) = (c.id, c.load, c.clear, c.layer, c.mip),
                Some(k) => (extra.color[k], extra.load[k], extra.clear[k], extra.layer[k], extra.color_mip[k]) = (c.id, c.load, c.clear, c.layer, c.mip),
            }
        }
        pass.color_extra = if slots.len() > 4 { self.put_items(&[extra]) } else { Range::default() };
    }

    /// Copies (first, count) pairs into the arena at an 8-aligned offset and returns their
    /// ELEMENT range (offset and length in pairs), as `Draw::inst_ranges` names them.
    pub fn put_pairs(&mut self, pairs: &[[u32; 2]]) -> Range {
        while self.arena.len() % 8 != 0 {
            self.arena.push(0);
        }
        let off = (self.arena.len() / 8) as u32;
        for p in pairs {
            p.write(&mut self.arena);
        }
        Range { off, len: pairs.len() as u32 }
    }

    /// Copies ids into the arena as (index, gen) pairs and returns their ELEMENT range, as
    /// `Draw::tex` / `Draw::pick_tex` name them.
    pub fn put_ids(&mut self, ids: &[Id]) -> Range {
        while self.arena.len() % 8 != 0 {
            self.arena.push(0);
        }
        let off = (self.arena.len() / 8) as u32;
        for id in ids {
            [id.index, id.gen].write(&mut self.arena);
        }
        Range { off, len: ids.len() as u32 }
    }

    /// Copies x, y, width, height rectangles and returns their ELEMENT range in the arena.
    pub fn put_rects(&mut self, rects: &[[f32; 4]]) -> Range {
        while self.arena.len() % 16 != 0 { self.arena.push(0); }
        let off = (self.arena.len() / 16) as u32;
        for rect in rects { rect.write(&mut self.arena); }
        Range { off, len: rects.len() as u32 }
    }

    /// Copies strings (u32 length + bytes each) into the arena; read back with [`read_strs`].
    pub fn put_strs(&mut self, strs: &[&str]) -> Range {
        let off = self.arena.len();
        for s in strs {
            w32(&mut self.arena, s.len() as u32);
            self.arena.extend_from_slice(s.as_bytes());
        }
        self.range_from(off)
    }

    /// Builds the `PipelineCreate` blob (header, code, bindings, vertex layout) into a byte Vec.
    pub fn pipeline_blob(desc: PipelineDesc, code: &[u8], bindings: &[u32], vertex_layout: &[u32]) -> Vec<u8> {
        let mut d = desc;
        let mut at = PipelineDesc::SIZE as u32;
        d.code = Range { off: at, len: code.len() as u32 };
        at += code.len() as u32;
        d.bindings = Range { off: at, len: bindings.len() as u32 * 4 };
        at += bindings.len() as u32 * 4;
        d.vertex_layout = Range { off: at, len: vertex_layout.len() as u32 * 4 };
        let mut out = Vec::with_capacity(at as usize + vertex_layout.len() * 4);
        d.write(&mut out);
        out.extend_from_slice(code);
        bindings.iter().for_each(|v| w32(&mut out, *v));
        vertex_layout.iter().for_each(|v| w32(&mut out, *v));
        out
    }

    /// Builds a `PipelineCreate` blob with an appended extended [`RenderStateDesc`] payload
    /// and sets `pipeline_flags::EXTENDED_STATE`.
    pub fn pipeline_blob_with_state(
        mut desc: PipelineDesc,
        code: &[u8],
        bindings: &[u32],
        vertex_layout: &[u32],
        state: &RenderStateDesc,
    ) -> Vec<u8> {
        desc.flags |= pipeline_flags::EXTENDED_STATE;
        let mut at = PipelineDesc::SIZE as u32;
        desc.code = Range { off: at, len: code.len() as u32 };
        at += code.len() as u32;
        desc.bindings = Range { off: at, len: bindings.len() as u32 * 4 };
        at += bindings.len() as u32 * 4;
        desc.vertex_layout = Range { off: at, len: vertex_layout.len() as u32 * 4 };
        at += vertex_layout.len() as u32 * 4;
        desc.render_state = Range { off: at, len: RenderStateDesc::SIZE as u32 };
        let mut out = Vec::with_capacity(at as usize + RenderStateDesc::SIZE);
        desc.write(&mut out);
        out.extend_from_slice(code);
        bindings.iter().for_each(|v| w32(&mut out, *v));
        vertex_layout.iter().for_each(|v| w32(&mut out, *v));
        state.write(&mut out);
        out
    }

    /// Encodes a `TextureCopy` command from a typed [`TextureCopyParams`].
    pub fn texture_copy_params(&mut self, src: Id, dst: Id, params: TextureCopyParams) {
        let mut bytes = Vec::with_capacity(TextureCopyParams::SIZE);
        params.write(&mut bytes);
        self.texture_copy(src, dst, &bytes);
    }

    fn range_from(&self, off: usize) -> Range {
        Range { off: off as u32, len: (self.arena.len() - off) as u32 }
    }

    // ---- frames

    pub fn set_uniform_align(&mut self, align: u32) {
        assert!(self.open_frame.is_none(), "uniform alignment changed inside a frame");
        assert!(align.is_power_of_two() && (16..=256).contains(&align));
        self.uniform_align = align;
    }

    pub fn uniform_align(&self) -> u32 {
        if self.uniform_align == 0 { 256 } else { self.uniform_align }
    }

    /// Appends an already aligned stream and returns its packet-relative base.
    pub fn put_uniform_stream(&mut self, aligned_bytes: &[u8]) -> u32 {
        assert_eq!(aligned_bytes.len() % self.uniform_align() as usize, 0);
        let base = self.open_frame.as_ref().expect("uniform stream outside a frame").uniform_base;
        let off = (self.uniforms.len() - base).try_into().unwrap();
        self.uniforms.extend_from_slice(aligned_bytes);
        off
    }

    /// Takes an aligned stream and returns its packet-relative base. If the writer's uniform
    /// buffer is empty, the two buffers swap. Otherwise the bytes are appended and the source
    /// is cleared, retaining its capacity.
    pub fn take_uniform_stream(&mut self, aligned_bytes: &mut Vec<u8>) -> u32 {
        let align = self.uniform_align() as usize;
        assert_eq!(aligned_bytes.len() & (align - 1), 0);
        let base = self.open_frame.as_ref().expect("uniform stream outside a frame").uniform_base;
        let off = (self.uniforms.len() - base).try_into().unwrap();
        if self.uniforms.is_empty() {
            std::mem::swap(&mut self.uniforms, aligned_bytes);
        } else {
            self.uniforms.extend_from_slice(aligned_bytes);
            aligned_bytes.clear();
        }
        off
    }

    pub fn put_uniform_bytes(&mut self, bytes: &[u8]) -> Range {
        if bytes.is_empty() { return Range::default(); }
        let base = self.open_frame.as_ref().expect("uniform block outside a frame").uniform_base;
        let start = self.uniforms.len();
        let range = Range { off: (start - base).try_into().unwrap(), len: bytes.len().try_into().unwrap() };
        let mask = self.uniform_align() as usize - 1;
        let stride = (bytes.len().max(16) + mask) & !mask;
        self.uniforms.reserve(stride);
        self.uniforms.extend_from_slice(bytes);
        self.uniforms.resize(start + stride, 0);
        range
    }

    pub fn put_uniform<T: Scalar>(&mut self, slice: &[T]) -> Range {
        // SAFETY: Scalar has no padding. The bytes borrow the slice until the copy returns.
        self.put_uniform_bytes(unsafe { std::slice::from_raw_parts(slice.as_ptr().cast(), std::mem::size_of_val(slice)) })
    }

    pub fn put_pass_views_uniforms(&mut self, views: &[&[u8]]) -> (Range, u32) {
        let Some((first, rest)) = views.split_first() else { return (Range::default(), 0) };
        let range = self.put_uniform_bytes(first);
        if rest.is_empty() { return (range, 0); }
        for view in rest {
            assert_eq!(view.len(), first.len(), "pass views must have equal-sized uniforms");
            self.put_uniform_bytes(view);
        }
        if range.is_empty() { return (Range::default(), 0); }
        (range, range.len.max(16).next_multiple_of(self.uniform_align()))
    }

    /// Starts a FramePacket; passes and draws follow, then [`CmdWriter::frame_end`].
    pub fn frame_begin(&mut self, frame: u64, meta: FrameMeta) {
        assert!(self.open_frame.is_none(), "CmdWriter: frame_begin inside a frame");
        self.open_frame = Some(OpenFrame {
            uniform_base: self.uniforms.len(),
            frame, meta, pass0: self.passes.len() as u32, draw0: self.draws.len() as u32,
            layer0: self.layers.len() as u32, pass_draw0: None, pass_ext0: self.draw_exts.len(),
            split_pass: None, segment_draw0: 0,
        });
    }

    /// Stamps the open frame's `build_end_ns` (the builder knows it only after the walk).
    pub fn frame_set_build_end(&mut self, ns: u64) {
        if let Some(f) = self.open_frame.as_mut() {
            f.meta.build_end_ns = ns;
        }
    }

    fn close_pass(&mut self) {
        let f = self.open_frame.as_mut().expect("CmdWriter: no open frame");
        if let Some(d0) = f.pass_draw0.take() {
            let ext0 = f.pass_ext0;
            if f.split_pass == Some(self.passes.len() - 1) {
                self.layers.push(Layer { draws: Range { off: f.segment_draw0, len: self.draws.len() as u32 - f.segment_draw0 }, ..Default::default() });
            }
            let draw_exts = if self.draw_exts.len() > ext0 {
                let off = self.arena.len();
                for ext in &self.draw_exts[ext0..] {
                    ext.write(&mut self.arena);
                }
                self.range_from(off)
            } else {
                Range::default()
            };
            let last = self.passes.last_mut().expect("open pass");
            last.draws = Range { off: d0, len: self.draws.len() as u32 - d0 };
            if last.draw_exts.is_empty() && !draw_exts.is_empty() {
                last.draw_exts = draw_exts;
            }
        }
    }

    /// Starts a pass (its `draws` range is filled in by the writer); the draws that follow belong to it.
    pub fn pass(&mut self, pass: Pass) {
        self.close_pass();
        let d0 = self.draws.len() as u32;
        let ext0 = self.draw_exts.len();
        let f = self.open_frame.as_mut().expect("CmdWriter: pass outside a frame");
        f.pass_draw0 = Some(d0);
        f.pass_ext0 = ext0;
        self.passes.push(pass);
    }

    pub fn draw(&mut self, draw: Draw) {
        assert!(self.open_frame.as_ref().is_some_and(|f| f.pass_draw0.is_some()), "CmdWriter: draw outside a pass");
        self.draws.push(draw);
    }

    /// Appends a draw together with an extended 3D [`DrawExt`] record (fills `ext.draw_index`).
    pub fn draw_ext(&mut self, draw: Draw, mut ext: DrawExt) {
        let d0 = self.open_frame.as_ref().and_then(|f| f.pass_draw0).expect("CmdWriter: draw_ext outside a pass");
        ext.draw_index = self.draws.len() as u32 - d0;
        self.draws.push(draw);
        self.draw_exts.push(ext);
    }

    pub fn pass_has_native_layers(&self) -> bool {
        self.open_frame.as_ref().is_some_and(|f| f.pass_draw0.is_some() && f.split_pass == Some(self.passes.len() - 1))
    }

    /// Preserve the holes between a batched draw's instances for native hit testing,
    /// without splitting its GPU draw call or changing the surface's union bounds.
    pub fn draw_with_input_rects(&mut self, draw: Draw, rects: impl Iterator<Item = [f32; 4]>) {
        let off = self.input_rects.len() as u32;
        self.input_rects.extend(rects);
        self.input_draws.push((self.draws.len(), Range { off, len: self.input_rects.len() as u32 - off }));
        self.draw(draw);
    }

    /// Splits the open window pass at this draw position. A frame may split only one pass;
    /// attempts to split a second pass are ignored (and diagnosed in debug builds).
    pub fn pass_native_layer(&mut self, native: Id, geom: NativeLayerGeom) {
        let f = self.open_frame.as_mut().expect("CmdWriter: native layer outside a frame");
        let d0 = f.pass_draw0.expect("CmdWriter: native layer outside a pass");
        let pass = self.passes.len() - 1;
        if f.split_pass.is_some_and(|previous| previous != pass) {
            debug_assert!(false, "CmdWriter: native layers in a second pass");
            return;
        }
        if f.split_pass.is_none() {
            f.split_pass = Some(pass);
            f.segment_draw0 = d0;
        }
        let end = self.draws.len() as u32;
        self.layers.push(Layer { draws: Range { off: f.segment_draw0, len: end - f.segment_draw0 }, ..Default::default() });
        self.layers.push(Layer {
            kind: Layer::NATIVE, native, rect: geom.rect, clip: geom.clip, radius: geom.radius,
            transform: geom.transform, opacity: geom.opacity, flags: geom.flags,
            ..Default::default()
        });
        f.segment_draw0 = end;
    }

    fn layer_occluders(&mut self, start: usize) {
        for index in start..self.layers.len() {
            if self.layers[index].kind != Layer::NATIVE { continue; }
            let clip = self.layers[index].clip;
            // Streaming closest-pair union keeps the temporary set bounded as well as the
            // wire payload: O(input rects * 8^2) per native layer; the reduction allocates nothing.
            let mut rects = [[0.0; 4]; 9];
            let mut count = 0;
            for later in index + 1..self.layers.len() {
                let layer = &self.layers[later];
                if layer.kind != Layer::DRAWS { continue; }
                let a = layer.draws.off as usize;
                let mut precise = self.input_draws.partition_point(|(index, _)| *index < a);
                for (draw_index, draw) in self.draws[a..a + layer.draws.len as usize].iter().enumerate() {
                    if draw.flags & Draw::INPUT_TRANSPARENT != 0 { continue; }
                    while self.input_draws.get(precise).is_some_and(|(index, _)| *index < a + draw_index) { precise += 1; }
                    let bounds = match self.input_draws.get(precise).filter(|(index, _)| *index == a + draw_index) {
                        Some((_, range)) => &self.input_rects[range.off as usize..(range.off + range.len) as usize],
                        None => std::slice::from_ref(&draw.bounds),
                    };
                    for &bound in bounds {
                        let Some(rect) = intersect_rect(bound, clip) else { continue; };
                        let contains = |a: [f32; 4], b: [f32; 4]| a[0] <= b[0] && a[1] <= b[1]
                            && a[0] + a[2] >= b[0] + b[2] && a[1] + a[3] >= b[1] + b[3];
                        if rects[..count].iter().any(|&r| contains(r, rect)) { continue; }
                        let mut keep = 0;
                        for i in 0..count {
                            if !contains(rect, rects[i]) { rects[keep] = rects[i]; keep += 1; }
                        }
                        count = keep;
                        rects[count] = rect;
                        count += 1;
                        if count == rects.len() {
                            merge_closest(&mut rects);
                            count -= 1;
                        }
                    }
                }
            }
            self.layers[index].occluders = self.put_rects(&rects[..count]);
        }
    }

    /// Closes the packet and writes the `Frame` command that renders it to `target`
    /// (`target::WINDOW` / `target::TEXTURE`).
    pub fn frame_end(&mut self, target_id: Id, target_kind: u32) {
        self.close_pass();
        let f = self.open_frame.take().expect("CmdWriter: frame_end without frame_begin");
        self.layer_occluders(f.layer0 as usize);
        let packet = self.frames.len() as u32;
        self.frames.push(FramePacket {
            frame: f.frame,
            uniforms: Range { off: f.uniform_base.try_into().unwrap(), len: (self.uniforms.len() - f.uniform_base).try_into().unwrap() },
            passes: Range { off: f.pass0, len: self.passes.len() as u32 - f.pass0 },
            draws: Range { off: f.draw0, len: self.draws.len() as u32 - f.draw0 },
            layers: Range { off: f.layer0, len: self.layers.len() as u32 - f.layer0 },
            meta: f.meta,
        });
        self.push(Cmd::frame(target_id, target_kind, packet));
    }

    /// The CmdBuf over this writer's memory: valid until the writer is next changed; pass it to
    /// `hal_submit` and [`clear`](CmdWriter::clear).
    pub fn buf(&self) -> CmdBuf {
        assert!(self.open_frame.is_none(), "CmdWriter: buf inside a frame");
        // SAFETY: the writer's own memory, valid until it is next changed (the contract above)
        unsafe {
            CmdBuf {
                session: self.session,
                cmds: Slice::of(&self.cmds),
                arena: Slice::from_bytes(&self.arena),
                uniforms: Slice::from_bytes(&self.uniforms),
                frames: Slice::of(&self.frames),
                passes: Slice::of(&self.passes),
                draws: Slice::of(&self.draws),
                layers: Slice::of(&self.layers),
            }
        }
    }

    /// Empties the writer for the next turn, keeping every allocation.
    pub fn clear(&mut self) {
        self.cmds.clear();
        self.uniforms.clear();
        self.arena.clear();
        self.uploads.clear(false);
        self.volume_uploads.clear(true);
        self.owned_uploads.clear();
        self.frames.clear();
        self.passes.clear();
        self.draws.clear();
        self.draw_exts.clear();
        self.layers.clear();
        self.input_draws.clear();
        self.input_rects.clear();
        self.open_frame = None;
    }

    /// Capacities (cmds, arena bytes, uniforms, frames, passes, draws, layers, upload bytes): tests show a
    /// steady state does not grow.
    pub fn capacities(&self) -> [usize; 8] {
        let uploads = self.uploads.chunks.iter().chain(&self.volume_uploads.chunks).map(Vec::capacity).sum();
        [self.cmds.capacity(), self.arena.capacity(), self.uniforms.capacity(), self.frames.capacity(), self.passes.capacity(), self.draws.capacity(), self.layers.capacity(), uploads]
    }
}

impl ArenaSink for CmdWriter {
    fn put_bytes(&mut self, bytes: &[u8]) -> Range {
        let off = self.arena.len();
        self.arena.extend_from_slice(bytes);
        self.range_from(off)
    }
    fn keep_bytes(&mut self, bytes: &[u8]) -> Slice {
        self.uploads.keep(bytes)
    }
}

/// The slices of a CmdBuf read as typed arrays, valid for the `hal_submit` call it came from.
pub struct CmdView<'a> {
    pub session: u32,
    pub cmds: &'a [Cmd],
    pub arena: &'a [u8],
    pub uniforms: &'a [u8],
    pub frames: &'a [FramePacket],
    pub passes: &'a [Pass],
    pub draws: &'a [Draw],
    pub layers: &'a [Layer],
}

impl CmdBuf {
    /// Reads the borrowed slices; `None` when one is misaligned or not a whole number of
    /// elements (the batch is then rejected as a whole).
    ///
    /// # Safety
    /// The slices must still be alive: call only inside the `hal_submit` call that received `self`.
    pub unsafe fn view(&self) -> Option<CmdView<'_>> {
        Some(CmdView {
            session: self.session,
            cmds: self.cmds.as_slice()?,
            arena: self.arena.as_bytes(),
            uniforms: self.uniforms.as_bytes(),
            frames: self.frames.as_slice()?,
            passes: self.passes.as_slice()?,
            draws: self.draws.as_slice()?,
            layers: self.layers.as_slice()?,
        })
    }
}

// ------------------------------------------------------------------ events

/// The HAL's pending events for one session, plus the arena their payloads live in.
#[derive(Default)]
pub struct EventQueue {
    events: VecDeque<RawEvent>,
    arena: Vec<u8>,
    now_ns: u64,
    /// events delivered without their whole payload because the caller's arena stayed too small
    /// after `PayloadSize` (lease records must fit whole)
    pub truncated: u64,
    leases: std::collections::HashSet<u64>,
    /// the front event (tag, payload range) `drain_into` announced with `PayloadSize`
    announced: Option<(u16, u32, u32)>,
    /// the display beat the newest `FrameReady` predicted (HAL ns), 0 before one did
    beat_ns: u64,
}

#[relax_api::relax_api(marked)]
impl EventQueue {
    #[relax_api::relax_api(loader = "the HAL's backends queue leases: JIT code receives them as events")]
    pub fn buffer_leases(&mut self, req: u32, status: u32, leases: Vec<crate::lease::Lease>) {
        let mut records = Vec::with_capacity(leases.len() * crate::lease::Record::SIZE);
        for lease in leases {
            let record = lease.into_record();
            self.leases.insert(record.token);
            record.write(&mut records);
        }
        self.buffer_lease_records(req, status, &records);
    }

    #[relax_api::relax_api(loader = "the HAL's backends queue readbacks: JIT code receives them as events")]
    pub fn readback(&mut self, req: u32, status: u32, rect: [u32; 4], lease: Option<crate::lease::Lease>) {
        let mut records = Vec::new();
        if let Some(lease) = lease {
            let record = lease.into_record();
            self.leases.insert(record.token);
            record.write(&mut records);
        }
        self.readback_record(req, status, rect, &records);
    }

    fn delivered_leases(leases: &mut std::collections::HashSet<u64>, tag: u16, payload: &[u8]) {
        if matches!(tag, crate::events::event_tag::BufferLeases | crate::events::event_tag::Readback) {
            for record in payload.chunks_exact(crate::lease::Record::SIZE).map(crate::lease::Record::read) { leases.remove(&record.token); }
        }
    }

    pub fn new() -> EventQueue {
        EventQueue::default()
    }

    /// The time stamped on events pushed from now on (events built with a time keep it).
    pub fn set_time(&mut self, ns: u64) {
        self.now_ns = ns;
    }

    pub fn push(&mut self, mut e: RawEvent) {
        if e.time_ns == 0 {
            e.time_ns = self.now_ns;
        }
        if e.tag == crate::events::event_tag::FrameReady {
            if let Some(HalEvent::FrameReady { next_ns, .. }) = e.decode(&[]) {
                if next_ns != 0 { self.beat_ns = next_ns; }
            }
        }
        if e.tag == crate::events::event_tag::ChildFrame {
            // Append the replacement after intervening surface announcements, so a resize's
            // new texture is known before the parent hears that it presented.
            if let Some(HalEvent::ChildFrame { child, window, .. }) = e.decode(&[]) {
                if let Some(at) = self.events.iter().position(|old| {
                    old.tag == e.tag && matches!(old.decode(&[]), Some(HalEvent::ChildFrame { child: c, window: w, .. }) if c == child && w == window)
                }) {
                    self.events.remove(at);
                }
            }
        }
        self.events.push_back(e);
    }

    /// Pushes `e` with `payload` copied into this queue's arena (an event moved from another
    /// queue, whose payload range pointed into that queue's arena).
    pub fn push_with_payload(&mut self, mut e: RawEvent, payload: &[u8]) {
        let off = self.arena.len();
        self.arena.extend_from_slice(payload);
        e.data.off = off as u32;
        e.data.len = payload.len() as u32;
        self.push(e);
    }

    pub(crate) fn discard_pending(&mut self, tag: u16) -> Option<Range> {
        let at = self.events.iter().rposition(|event| event.tag == tag)?;
        self.events.remove(at).map(|event| event.data)
    }

    /// A reader can drain just part of a pump. Reuse the undelivered sample's arena space
    /// and put its replacement after any intervening status events.
    pub(crate) fn push_latest_with_payload(&mut self, mut event: RawEvent, payload: &[u8]) {
        if let Some(range) = self.discard_pending(event.tag) {
            let offset = range.off as usize;
            if range.len as usize == payload.len() {
                if let Some(slot) = self.arena.get_mut(offset..offset.saturating_add(payload.len())) {
                    slot.copy_from_slice(payload);
                    event.data = range;
                    self.push(event);
                    return;
                }
            }
        }
        self.push_with_payload(event, payload);
    }

    /// The display beat the newest `FrameReady` of this queue predicted (HAL ns), 0 before one
    /// did: the phase of the session's display clock.
    pub fn beat_ns(&self) -> u64 {
        self.beat_ns
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Deliver native notifications through the world's ownership routing, retaining
    /// their original stamps and payloads (including text and composition input).
    pub fn drain_with(&mut self, mut deliver: impl FnMut(RawEvent, &[u8])) {
        for event in self.events.drain(..) {
            let start = event.data.off as usize;
            let payload = start.checked_add(event.data.len as usize)
                .and_then(|end| self.arena.get(start..end)).unwrap_or(&[]);
            Self::delivered_leases(&mut self.leases, event.tag, payload);
            deliver(event, payload);
        }
        self.arena.clear();
        self.announced = None;
    }

    /// Moves every event of `other` to the end of this queue (payloads follow into this arena).
    /// Events keep the time they were stamped with.
    pub fn append(&mut self, other: &mut EventQueue) {
        let base = self.arena.len() as u32;
        self.arena.extend_from_slice(&other.arena);
        for mut e in other.events.drain(..) {
            if e.data.len > 0 {
                e.data.off += base;
            }
            self.events.push_back(e);
        }
        self.leases.extend(other.leases.drain());
        other.arena.clear();
    }

    /// Moves every event of `other` behind this queue's as [`EventQueue::push`] queues them: a
    /// newer `ChildFrame` of a child window replaces the older one and an `@latest` sample the
    /// older sample. A `PayloadSize` announcement of `other`'s front event holds when that event
    /// becomes this queue's front; events pushed from now on take the newer of the two times.
    pub(crate) fn merge(&mut self, other: &mut EventQueue) {
        if self.events.is_empty() {
            self.arena.clear();
            self.announced = None;
        }
        let front = self.events.is_empty();
        self.now_ns = self.now_ns.max(other.now_ns);
        let announced = other.announced.take();
        let EventQueue { events, arena, leases, .. } = other;
        for (i, e) in events.drain(..).enumerate() {
            let a = e.data.off as usize;
            let payload = a.checked_add(e.data.len as usize).and_then(|end| arena.get(a..end)).unwrap_or(&[]);
            let held = front && i == 0 && announced == Some((e.tag, e.data.off, e.data.len));
            if Self::LATEST_TAGS.contains(&e.tag) {
                self.push_latest_with_payload(e, payload);
            } else {
                self.push_with_payload(e, payload);
            }
            if held {
                self.announced = self.events.front().map(|f| (f.tag, f.data.off, f.data.len));
            }
        }
        self.leases.extend(leases.drain());
        arena.clear();
    }

    /// A quit request is queued here, not yet delivered.
    pub fn quit_queued(&self) -> bool {
        self.lifecycle_queued(lifecycle::QUIT_REQUESTED)
    }

    /// A lifecycle event of this kind is queued here, not yet delivered.
    pub fn lifecycle_queued(&self, kind: u32) -> bool {
        self.events.iter().any(|e| e.tag == crate::events::event_tag::Lifecycle
            && matches!(e.decode(&[]), Some(HalEvent::Lifecycle { kind: k }) if k == kind))
    }

    /// A key, a touch, typed text or a paste is queued here, not yet delivered.
    pub fn input_queued(&self) -> bool {
        use crate::events::event_tag;
        self.events.iter().any(|e| matches!(e.tag, event_tag::KeyDown | event_tag::Touch | event_tag::Text))
    }

    /// Moves queued events into the caller's buffer while they fit (events and arena); returns
    /// how many were delivered. An event whose payload alone exceeds the caller's arena is
    /// announced first, alone in its pump (`PayloadSize`), and held for the next pump, which
    /// takes it whole from an arena the caller grew. A caller that pumps again with the same
    /// arena gets its payload cut, loudly (logged with both sizes, counted in
    /// `truncated`). Buffer and texture lease records must fit whole and are never cut;
    /// every other event advances even when its payload is cut.
    pub fn drain_into(&mut self, out: &mut EventBuf) -> u32 {
        let mut n = 0u32;
        let mut used = 0usize;
        while n < out.cap {
            let Some(&front) = self.events.front() else { break };
            let mut e = front;
            let a = e.data.off as usize;
            let mut payload = a.checked_add(e.data.len as usize).and_then(|end| self.arena.get(a..end)).unwrap_or(&[]);
            if used + payload.len() > out.arena_cap as usize {
                if n > 0 {
                    break;
                }
                let key = (e.tag, e.data.off, e.data.len);
                if self.announced != Some(key) {
                    self.announced = Some(key);
                    let mut size = RawEvent::payload_size(payload.len() as u32);
                    size.time_ns = e.time_ns;
                    // SAFETY: the caller's EventBuf names `cap` events it owns for this call
                    // (hal_pump contract); 0 < cap
                    unsafe { out.events.write(size); }
                    out.arena_len = 0;
                    return 1;
                }
                assert!(!matches!(e.tag, crate::events::event_tag::BufferLeases | crate::events::event_tag::Readback), "lease records must never be truncated");
                self.truncated += 1;
                let name = crate::events::EVENT_TABLE.iter().find(|t| t.0 == e.tag).map_or("?", |t| t.1);
                eprintln!("[hal] event {name}: its {} byte payload does not fit the caller's event arena of {} bytes, which did not grow after PayloadSize: it is cut", payload.len(), out.arena_cap);
                payload = &payload[..out.arena_cap as usize];
            }
            let len = payload.len();
            Self::delivered_leases(&mut self.leases, e.tag, payload);
            // SAFETY: the caller's EventBuf names `cap` events and `arena_cap` bytes it owns
            // for this call (hal_pump contract); n < cap and used + len <= arena_cap
            unsafe {
                if len > 0 {
                    std::ptr::copy_nonoverlapping(payload.as_ptr(), out.arena.add(used), len);
                }
                e.data = Range { off: used as u32, len: len as u32 };
                out.events.add(n as usize).write(e);
            }
            used += len;
            n += 1;
            self.events.pop_front();
            self.announced = None;
        }
        out.arena_len = used as u32;
        if self.events.is_empty() {
            self.arena.clear();
        }
        n
    }
}

impl Drop for EventQueue {
    fn drop(&mut self) { for token in self.leases.drain() { crate::hal_lease_release(token); } }
}

impl ArenaSink for EventQueue {
    fn put_bytes(&mut self, bytes: &[u8]) -> Range {
        let off = self.arena.len();
        self.arena.extend_from_slice(bytes);
        Range { off: off as u32, len: bytes.len() as u32 }
    }
    fn keep_bytes(&mut self, _bytes: &[u8]) -> Slice {
        unreachable!("the event table has no upload field (asserted by hal_events!)")
    }
}

/// Memory for `hal_pump` to write events into, kept by Cx between turns.
pub struct EventStore {
    events: Vec<RawEvent>,
    arena: Vec<u8>,
    session: u32,
}

impl EventStore {
    pub fn new(session: u32, cap: usize, arena_cap: usize) -> EventStore {
        EventStore { events: vec![RawEvent::default(); cap], arena: vec![0; arena_cap], session }
    }

    /// The EventBuf over this store (borrowed: valid while the store is not moved or changed).
    pub fn buf(&mut self) -> EventBuf {
        EventBuf {
            session: self.session,
            events: self.events.as_mut_ptr(),
            cap: self.events.len() as u32,
            arena: self.arena.as_mut_ptr(),
            arena_cap: self.arena.len() as u32,
            arena_len: 0,
        }
    }

    /// The first `n` events `hal_pump` delivered, to decode.
    pub fn reader(&self, n: u32, arena_len: u32) -> EventReader<'_> {
        EventReader { events: &self.events[..(n as usize).min(self.events.len())], arena: &self.arena[..(arena_len as usize).min(self.arena.len())], at: 0 }
    }

    /// Pumps events from the process-wide HAL (`hal_pump`) and yields each decoded event with its
    /// owned readback leases (`Readback` -> 0..=1 [`crate::lease::Held`], `BufferLeases` -> 0..=N
    /// [`crate::lease::Held`]). Safe for `#![forbid(unsafe_code)]` callers and JIT-compiled code.
    pub fn pump_hal_events(
        &mut self,
        timeout_ns: u64,
        on_event: impl FnMut(u64, HalEvent<'_>, Vec<crate::lease::Held>),
    ) -> u32 {
        // SAFETY: `crate::hal_pump` writes only events and lease records minted by the HAL
        // in this process for `self.session`.
        unsafe { self.pump_with(|t, buf| crate::hal_pump(t, buf), timeout_ns, on_event) }
    }

    /// # Safety
    /// `pump` must write into `EventBuf` only events and lease records minted by the HAL in this
    /// process for `self.session`.
    unsafe fn pump_with(
        &mut self,
        mut pump: impl FnMut(u64, &mut EventBuf) -> u32,
        timeout_ns: u64,
        mut on_event: impl FnMut(u64, HalEvent<'_>, Vec<crate::lease::Held>),
    ) -> u32 {
        let mut buf = self.buf();
        let mut n = pump(timeout_ns, &mut buf);
        let mut arena_len = buf.arena_len;
        if n == 1 {
            if let Some(HalEvent::PayloadSize { bytes }) = self.events[0].decode(&self.arena[..0]) {
                let target = (bytes as usize).min(128 << 20);
                if target > self.arena.len() {
                    self.arena.resize(target, 0);
                    let mut buf2 = self.buf();
                    n = pump(0, &mut buf2);
                    arena_len = buf2.arena_len;
                }
            }
        }
        let count = (n as usize).min(self.events.len());
        let arena = &self.arena[..(arena_len as usize).min(self.arena.len())];
        for raw in &self.events[..count] {
            let Some(ev) = raw.decode(arena) else { continue };
            let mut held = Vec::new();
            match ev {
                HalEvent::Readback { lease, .. } => {
                    if lease.len() == crate::lease::Record::SIZE {
                        // SAFETY: `raw` and `arena` were just written by `pump` for this session
                        // and each record is taken exactly once here.
                        if let Some(h) = unsafe { crate::lease::Held::from_payload(lease) } {
                            held.push(h);
                        }
                    }
                }
                HalEvent::BufferLeases { records, .. } => {
                    for chunk in records.chunks_exact(crate::lease::Record::SIZE) {
                        // SAFETY: `raw` and `arena` were just written by `pump` for this session
                        // and each record is taken exactly once here.
                        if let Some(h) = unsafe { crate::lease::Held::from_payload(chunk) } {
                            held.push(h);
                        }
                    }
                }
                _ => {}
            }
            on_event(raw.time_ns, ev, held);
        }
        n
    }
}

#[relax_api::relax_api]
impl EventStore {
    /// Pumps events from `hal` and yields each decoded event with its owned readback leases
    /// (`Readback` -> 0..=1 [`crate::lease::Held`], `BufferLeases` -> 0..=N [`crate::lease::Held`]).
    /// Leases are minted exclusively by `hal.pump` into this store's private arena and released
    /// automatically when dropped, allowing `#![forbid(unsafe_code)]` callers to consume readbacks.
    #[relax_api::relax_api(loader = "JIT code pumps with `makepad_hal::hal_pump`")]
    pub fn pump_events(
        &mut self,
        hal: &crate::Hal,
        timeout_ns: u64,
        on_event: impl FnMut(u64, HalEvent<'_>, Vec<crate::lease::Held>),
    ) -> u32 {
        // SAFETY: `hal.pump` writes only events and lease records minted by this HAL for `self.session`.
        unsafe { self.pump_with(|t, buf| hal.pump(t, buf), timeout_ns, on_event) }
    }
}

/// Iterates the delivered events as [`HalEvent`]s; events with an unknown tag are skipped and counted.
pub struct EventReader<'a> {
    events: &'a [RawEvent],
    arena: &'a [u8],
    at: usize,
}

impl<'a> EventReader<'a> {
    pub fn new(events: &'a [RawEvent], arena: &'a [u8]) -> EventReader<'a> {
        EventReader { events, arena, at: 0 }
    }
}

impl<'a> Iterator for EventReader<'a> {
    /// (time_ns, event)
    type Item = (u64, HalEvent<'a>);
    fn next(&mut self) -> Option<Self::Item> {
        while let Some(e) = self.events.get(self.at) {
            self.at += 1;
            if let Some(d) = e.decode(self.arena) {
                return Some((e.time_ns, d));
            }
        }
        None
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[test]
    fn a_queued_lifecycle_event_is_found_by_its_kind() {
        let mut q = EventQueue::new();
        assert!(!q.lifecycle_queued(lifecycle::BACKGROUND));
        q.lifecycle(lifecycle::BACKGROUND);
        assert!(q.lifecycle_queued(lifecycle::BACKGROUND));
        assert!(!q.lifecycle_queued(lifecycle::DESTROYED) && !q.quit_queued());
        q.lifecycle(lifecycle::QUIT_REQUESTED);
        assert!(q.quit_queued());
    }
}
