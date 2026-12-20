// SPDX-License-Identifier: MIT OR Apache-2.0
//! Geometry, accelerator registers and work objects for G1b and G2 (§4.2).
use super::{work_alias, registers, timestamps, Clear3dPayload, TexturedQuadPayload, TvbPool,
    PayloadError, WorkLane, CONTEXT_BASE, RENDER_SLOT_BYTES};
use crate::desc::{IspBackgroundDesc, MAX_RT_DIM};
use crate::fw::FwError;
use crate::regs::UatMemory;
use crate::uat::{UatMapFlags, UatTableManager, TTBR0_MAX_VA};
use crate::wire::{put16, put32, put64};

pub const TA_WORK_BYTES: usize = 0x940;
pub const FRAGMENT_WORK_BYTES: usize = 0xcc0;
pub const TA_SEQUENCE_BYTES: usize = 0x300;
pub const FRAGMENT_SEQUENCE_BYTES: usize = 0x380;

pub struct RenderPass {
    pub width: u32,
    pub height: u32,
    pub vdm: u64,
    pub scissor: u64,
    pub bg: Option<IspBackgroundDesc>,
    pub eot: IspBackgroundDesc,
    pub ppp: u32,
    pub zls_pixels: u32,
    pub zls_ctrl: u64,
    pub merge: [u32; 2],
    pub process_empty_tiles: bool,
    /// When true (`Apple9` / `G16G`), `bg.usc` and `eot.usc` encode raw 64 B-aligned executable
    /// launch stub offsets (no `| 4` tag) with zero resource-spec words.
    pub apple9_raw_bg_eot: bool,
}

impl RenderPass {
    pub fn from_apple9_clear(p: &Clear3dPayload) -> Self {
        Self { apple9_raw_bg_eot: true, ..Self::from(p) }
    }

    pub fn from_apple9_quad(p: &TexturedQuadPayload) -> Self {
        Self { apple9_raw_bg_eot: true, ..Self::from(p) }
    }

    pub fn from_apple9_wm_scene(p: &crate::apple9::Apple9WmScenePayload) -> Self {
        Self {
            width: p.geom.width, height: p.geom.height, vdm: p.vdm_stream_va, scissor: p.scissor_va,
            bg: Some(p.bg), eot: p.eot, ppp: p.ppp_ctrl_word, zls_pixels: p.isp_zls_pixels_word,
            zls_ctrl: p.zls_ctrl_word, merge: [p.isp_merge_upper_x_bits, p.isp_merge_upper_y_bits],
            process_empty_tiles: true, apple9_raw_bg_eot: true,
        }
    }
}

impl From<&Clear3dPayload> for RenderPass {
    fn from(p: &Clear3dPayload) -> Self {
        Self {
            width: p.geom.width, height: p.geom.height, vdm: p.vdm_stream_va, scissor: p.scissor_va,
            bg: Some(p.bg), eot: p.eot, ppp: p.ppp_ctrl_word, zls_pixels: p.isp_zls_pixels_word,
            zls_ctrl: p.zls_ctrl_word, merge: [p.isp_merge_upper_x_bits,p.isp_merge_upper_y_bits],
            process_empty_tiles: true, apple9_raw_bg_eot: false,
        }
    }
}

impl From<&TexturedQuadPayload> for RenderPass {
    fn from(p: &TexturedQuadPayload) -> Self {
        Self {
            width: p.geom.width, height: p.geom.height, vdm: p.vdm_stream_va, scissor: p.scissor_va,
            bg: Some(p.bg), eot: p.eot, ppp: p.ppp_ctrl_word, zls_pixels: p.isp_zls_pixels_word,
            zls_ctrl: p.zls_ctrl_word, merge: [p.isp_merge_upper_x_bits,p.isp_merge_upper_y_bits],
            process_empty_tiles: false, apple9_raw_bg_eot: false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RenderScratch {
    pub tilemap: u64,
    pub tpc: u64,
    pub meta: u64,
    pub heapmeta: u64,
    size1: u64,
    size2: u64,
    size3: u64,
    tiles: u64,
    x_blocks: u64,
    y_blocks: u64,
    screen: u64,
    pixels: u64,
    dimensions: u64,
    macro_size: u64,
    utile_config: u64,
    pub tib: u64,
    tile_state: u64,
    tile_config: u64,
    layers: u32,
    samples: u32,
    sample_bytes: u32,
}

impl RenderScratch {
    pub fn plan(pass: &RenderPass, tilemap: u64, utile: (u32,u32), sample_bytes: u32, samples: u32, layers: u32)
        -> Result<Self, PayloadError>
    {
        if !(1..=MAX_RT_DIM).contains(&pass.width) || !(1..=MAX_RT_DIM).contains(&pass.height)
            || !matches!(utile,(32,32) | (32,16) | (16,16)) || !matches!(samples,1 | 2 | 4)
            || sample_bytes == 0 || layers == 0 || tilemap & 0x3fff != 0
            || !(CONTEXT_BASE..CONTEXT_BASE+(1 << 32)).contains(&tilemap) { return Err(PayloadError::InvalidWork); }
        let (w,h) = (u64::from(pass.width),u64::from(pass.height));
        let (tx,ty) = (w.div_ceil(32),h.div_ceil(32));
        let (mx,my) = (tx.div_ceil(4).next_multiple_of(4),ty.div_ceil(4).next_multiple_of(4));
        let (uw,uh) = (u64::from(utile.0),u64::from(utile.1));
        let units = mx*my*(32/uw)*(32/uh);
        let size1 = (5*units).div_ceil(4);
        let size3 = 2*units;
        let utile_config = ((uw/16)<<12) | ((uh/16)<<14) | u64::from(samples.ilog2());
        let blocks = (u64::from(sample_bytes)*uw*uh*u64::from(samples)).div_ceil(2048);
        if blocks > 128 { return Err(PayloadError::InvalidWork); }
        let banks = if blocks > 64 { 4 } else if blocks > 32 { 2 } else { 1 };
        let tib = (blocks & 63) | if samples > 1 { (u64::from(samples)*banks)<<16 } else { 0 };
        let multi = u64::from(layers > 1);
        let tpc = tilemap+(size1*64*u64::from(layers)).next_multiple_of(0x4000);
        let meta = tpc+(size3*64*u64::from(layers)).next_multiple_of(0x4000);
        if meta+0x14000 > CONTEXT_BASE+(1 << 32) { return Err(PayloadError::InvalidWork); }
        let blocks_word = |m| 3*m | ((2*m)<<9) | (m<<18);
        Ok(Self {
            tilemap,tpc,meta,heapmeta: meta+multi*0x100,size1,size2:mx*my,size3,tiles:tx*ty,
            x_blocks:blocks_word(mx),y_blocks:blocks_word(my), screen: ((ty-1)<<12) | (tx-1),
            pixels:(w-1) | ((h-1)<<16), dimensions:(h<<32)|w, macro_size:my*(32/uh) | ((mx*(32/uw))<<16),
            utile_config,tib,tile_state:0x3717f | ((tx-1)<<44) | ((ty-1)<<53) | (1<<37) | (multi<<32) | ((utile_config&0xf000)<<28),
            tile_config:0x280 | multi | (u64::from(pass.process_empty_tiles)<<16),layers,samples,sample_bytes,
        })
    }

    pub fn install(&self, uat: &mut UatTableManager, mem: &mut impl UatMemory, asid: u8) -> Result<(),FwError> {
        uat.allocate_buffer(mem,Some(asid),self.tilemap,self.meta+0x14000-self.tilemap,UatMapFlags::GPU_SHARED_RW)?;
        uat.write_virtual(mem,Some(asid),self.meta+0x10600,&0x0000_035b_6000_0000u64.to_le_bytes())?;
        Ok(())
    }
}

/// Uncompressed depth or stencil plane, bound to both its ZLS load and store registers (§4.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZlsBuffer {
    pub va: u64,
    /// Raw stride register word, as [`zls_plane`] computes it.
    pub stride: u64,
}

/// Lay out a GPU-tiled uncompressed ZLS plane of 1 (S8), 2 (Z16) or 4 (Z32F) bytes per sample.
/// Returns the buffer and its allocation bytes.
pub fn zls_plane(va: u64, width: u32, height: u32, bytes_per_sample: u32) -> Result<(ZlsBuffer, u64), PayloadError> {
    // [NEEDS-PROBE] §4.2 lists only the registers: 16 KiB tiles and the layer stride word
    // `((pages - 1) << 14) | 1` are assumptions.
    let (tw, th) = match bytes_per_sample { 1 => (128, 128), 2 => (128, 64), 4 => (64, 64), _ => return Err(PayloadError::InvalidWork) };
    if va == 0 || va & 0x3fff != 0 || !(1..=MAX_RT_DIM).contains(&width) || !(1..=MAX_RT_DIM).contains(&height) {
        return Err(PayloadError::InvalidWork);
    }
    let pages = u64::from(width.div_ceil(tw))*u64::from(height.div_ceil(th));
    if va > TTBR0_MAX_VA+1-pages*0x4000 { return Err(PayloadError::InvalidWork); }
    Ok((ZlsBuffer { va, stride: ((pages-1)<<14) | 1 }, pages*0x4000))
}

/// Kind 1 firmware dependency: the lane waits until `stamp_va` reaches `value` (§3.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FwDependency {
    pub stamp_va: u64,
    pub value: u32,
    pub event: u32,
}

/// Inner ring items of one lane in publish order: prelude, dependencies, work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorkItems {
    items: [u64; 4],
    len: usize,
}

impl WorkItems {
    pub fn as_slice(&self) -> &[u64] { &self.items[..self.len] }

    fn push(&mut self, va: u64) {
        self.items[self.len] = va;
        self.len += 1;
    }
}

pub struct RenderWork {
    pub va: u64,
    pub context: u8,
    pub scene: u8,
    pub tiling: WorkLane,
    pub fragment: WorkLane,
    pub msaa_ctrl: u64,
    pub support: u64,
    pub dbias: u64,
    pub oclqry: u64,
    pub aux_flags: u64,
    pub depth_clear: u32,
    pub stencil_clear: u8,
    pub depth: Option<ZlsBuffer>,
    pub stencil: Option<ZlsBuffer>,
    pub sampler_heap: u64,
    pub sampler_count: u32,
    pub timestamps: [u64; 2],
    /// Wait before tiling or fragment work; encoded at `+0x4040/+0x4080` and `+0xc040/+0xc080`.
    pub ta_deps: [Option<FwDependency>; 2],
    pub frag_deps: [Option<FwDependency>; 2],
}

impl RenderWork {
    /// TA lane items for `publish_work`. The `InitBM` prelude runs only on a pool's first render.
    pub fn tiling_items(&self, first_render: bool) -> WorkItems {
        let mut items = WorkItems::default();
        if first_render { items.push(self.va+0x4000); }
        self.push_deps(&mut items, 0x4000, &self.ta_deps);
        items.push(self.va+0x2940);
        items
    }

    /// 3D lane items for `publish_work`, behind the TA->3D prelude.
    pub fn fragment_items(&self) -> WorkItems {
        let mut items = WorkItems::default();
        items.push(self.va+0xc000);
        self.push_deps(&mut items, 0xc000, &self.frag_deps);
        items.push(self.va+0x9b40);
        items
    }

    fn push_deps(&self, items: &mut WorkItems, page: u64, deps: &[Option<FwDependency>; 2]) {
        for (i,dep) in deps.iter().enumerate() {
            if dep.is_some() { items.push(self.va+page+0x40*(i as u64+1)); }
        }
    }

    /// Write TA and 3D commands and microsequences, notifier, stamps and TVB preludes.
    pub fn encode_commands(&self, slot: &mut [u8; RENDER_SLOT_BYTES], tvb: &TvbPool, s: &RenderScratch,
        p: &RenderPass, first_render: bool) -> Result<(),PayloadError>
    {
        let w = self.va;
        let alias = work_alias(w,RENDER_SLOT_BYTES,0x72_0000_0000)?;
        if !(1..64).contains(&self.context) || self.scene >= 80 || p.scissor == 0
            || !(CONTEXT_BASE..CONTEXT_BASE+(1<<32)).contains(&p.vdm) || self.support == 0
            || self.tiling.queue.checked_add(0xc000).is_none() || self.fragment.queue.checked_add(0xc000).is_none()
            || tvb.base.checked_add(0x40000).is_none() || self.sampler_count == u32::MAX
            || s.dimensions != ((u64::from(p.height)<<32) | u64::from(p.width))
            || ((s.tile_config & 0x10000) != 0) != p.process_empty_tiles
            || [self.depth,self.stencil].iter().flatten().any(|b| b.va == 0 || b.va & 0x3fff != 0 || b.va > TTBR0_MAX_VA)
            || self.ta_deps.iter().chain(&self.frag_deps).flatten().any(|d| d.stamp_va == 0) {
            return Err(PayloadError::InvalidWork);
        }
        let (store_bind, store_pipe, load_bind, load_pipe) = if p.apple9_raw_bg_eot {
            let sp = (1 << 40) + u64::from(p.eot.usc_offset());
            let (lb, lp) = match p.bg {
                Some(bg) => (0xffff_8000_0000_0000, (1 << 40) + u64::from(bg.usc_offset())),
                None => (0, 0),
            };
            (0u64, sp, lb, lp)
        } else {
            let sb = u64::from(p.eot.rsrc_spec.encode_word()?);
            let sp = (1 << 40) + p.eot.tagged_usc_word();
            let (lb, lp) = match p.bg {
                Some(bg) => (0xffff_8000_0000_0000 | u64::from(bg.rsrc_spec.encode_word()?), (1 << 40) + bg.tagged_usc_word()),
                None => (0, 0),
            };
            (sb, sp, lb, lp)
        };
        let scene = u64::from(self.scene);
        let scene_off = 0x240000+scene*0x30;
        let thing = tvb.base+0x4000+scene*0x80;
        let ta = |addr| addr-CONTEXT_BASE;
        let target_layers = if s.layers > 1 { 0xe000 | u64::from(s.layers-1) } else { 0x8000 };
        let t = self.tiling;
        let f = self.fragment;
        let ctx = u32::from(self.context);
        let tagged = |va: u64| (1u64<<56) | (va>>8);
        let sampler_max = self.sampler_count+u32::from(self.sampler_count > 0);
        let empty = 0xffff_fc20_c060_2800;
        put64(slot,0x200,w+0x18080);
        for (off,v) in [(0x208,f.stamp),(0x20c,0),(0x210,0x50),(0x224,ctx),(0x18080,2),
            (0x18000,t.stamp.wrapping_sub(0x100)),(0x18040,f.stamp.wrapping_sub(0x100))] { put32(slot,off,v); }
        slot[0x4000..0x4040].fill(0);
        if first_render { slot[0x4000..0x4040].copy_from_slice(&tvb.init_bm(self.context,t.stamp)); }
        slot[0xc000..0xc040].copy_from_slice(&crate::ring::dependency(t.firmware_stamp(),t.stamp,
            u32::from(t.event),f.stamp,f.uuid,false));
        for (page,lane,deps) in [(0x4000,t,&self.ta_deps),(0xc000,f,&self.frag_deps)] {
            for (i,dep) in deps.iter().enumerate() {
                let Some(d) = dep else { continue };
                let off = page+0x40*(i+1);
                slot[off..off+0x40].copy_from_slice(&crate::ring::dependency(d.stamp_va,d.value,d.event,
                    lane.stamp,lane.uuid,true));
            }
        }
        let zls = |b: Option<ZlsBuffer>| b.map_or((0,0),|b| (b.va,b.stride));
        let ((depth,depth_stride),(stencil,stencil_stride)) = (zls(self.depth),zls(self.stencil));

        let regs: [(u32,u64); 71] = [
            (0x01748, 1),
            (0x10141, 512),
            (0x1c039, ta(s.tilemap)), (0x1c9c8, ta(s.tilemap)),
            (0x1c0a1, ta(s.tpc)),
            (0x1c031, ta(s.heapmeta)|(1<<63)), (0x1c9c0, ta(s.heapmeta)|(1<<63)),
            (0x1c051, 0x3a0012006b0003),
            (0x1c061, 1),
            (0x10149, s.utile_config),
            (0x10139, self.msaa_ctrl),
            (0x10111, ta(s.meta+0x42a0)), (0x1c9b0, ta(s.meta+0x42a0)),
            (0x10119, ta(s.meta+0x4020)), (0x1c9b8, ta(s.meta+0x4020)),
            (0x1c958, 1),
            (0x1c950, ta(s.meta+0x4000)|(1<<50)),
            (0x1c930, 0),
            (0x1c880, ta(p.vdm)),
            (0x1c079, ta(s.meta)), (0x1c9d8, ta(s.meta)),
            (0x10151, 0), (0x1c199, 0), (0x1c1a1, 0), (0x1c1a9, 0), (0x1c1b1, 0), (0x1c1b9, 0),
            (0x1c8f8, 0x8860),
            (0x1c0b1, s.size1), (0x1c850, s.size1),
            (0x10131, 0x88),
            (0x10121, u64::from(p.ppp)),
            (0x10129, s.pixels),
            (0x101b9, s.screen),
            (0x1c069, s.x_blocks),
            (0x1c071, s.y_blocks),
            (0x1c081, s.size2),
            (0x1c0a9, s.size3),
            (0x10171, 256),
            (0x10169, target_layers),
            (0x0a309, 0),
            (0x1c8e0, u64::MAX), (0x1c8e8, u64::MAX),
            (0x1c898, 0),
            (0x101e1, 28),
            (0x1c9e8, target_layers&0x4fff),
            (0x1a099, 0), (0x1a0a1, 0), (0x1a069, 0), (0x1a071, 0), (0x1a0c9, 0), (0x1a0d1, 0), (0x101c9, 0), (0x0d471, 0),
            (0x1a0f1, 8),
            (0x10799, 0xff0000),
            (0x1c830, u64::from(tvb.slot)),
            (0x1ca30, scene_off), (0x16c39, scene_off),
            (0x1c910, 0x80001+scene*4),
            (0x0a5a1, 0xa9_0040_0020),
            (0x0d419, 0x2_0000_0001),
            (0x1ca10, 0x0800_9f52_0900_a6bb), (0x014a1, 0x0800_9f52_0900_a6bb), (0x0a349, 0x0800_9f52_0900_a6bb),
            (0x10209, 0x120), (0x1c9f0, 0x120), (0x14320, 0x120),
            (0x14308, 4),
            (0x14318, (s.meta+0x8240)|1),
            (0x01740, 1),
        ];
        let work = &mut slot[0x2940..0x2940+TA_WORK_BYTES];
        work.fill(0);
        registers(work,0x40,&regs);
        for (off,v) in [(4,u64::from(t.counter)),(0x10,w+0x200),(0x18,u64::from(tvb.slot)),(0x20,tvb.base),
            (0x28,thing),(0x30,empty),(0x740,alias+0x2980),(0x760,s.tpc),(0x768,(s.size3<<6)*u64::from(s.layers)),
            (0x770,w+0x6340),(0x7a8,ta(s.meta+0x42a0)),(0x84c,self.sampler_heap),(0x878,w+0x18000),
            (0x880,t.firmware_stamp()),(0x8d8,self.timestamps[0]),(0x8e0,self.timestamps[0]),
            (0x8ff,tagged(self.support)),(0x908,0xdaa0 | (u64::from(s.layers>1)<<62)),(0x910,tagged(w+0x10000))] { put64(work,off,v); }
        for (off,v) in [(0xc,ctx),(0x778,0x300),(0x77c,u32::from(f.event)),(0x780,f.stamp),(0x840,0x0800_9f52),
            (0x848,u32::MAX),(0x854,self.sampler_count),(0x858,sampler_max),(0x888,t.stamp),(0x88c,u32::from(t.event)),
            (0x898,t.uuid),(0x8a0,s.layers-1)] { put32(work,off,v); }
        put16(work,0x748,65);
        put16(work,0x74a,65*12);
        work[0x864] = 1;

        let regs: [(u32,u64); 87] = [
            (0x01739, 1),
            (0x10009, s.utile_config),
            (0x15379, store_bind),
            (0x15381, store_pipe),
            (0x15369, load_bind),
            (0x15371, load_pipe),
            (0x15131, u64::from(p.merge[0])),
            (0x15139, u64::from(p.merge[1])),
            (0x100a1, 0), (0x15069, 0), (0x15071, 0), (0x16058, 0),
            (0x10019, self.msaa_ctrl),
            (0x100b1, s.macro_size), (0x16030, s.macro_size),
            (0x100d9, s.screen),
            (0x0a301, 0),
            (0x10791, 0xff0200),
            (0x16098, s.heapmeta),
            (0x15109, p.scissor),
            (0x15101, self.dbias),
            (0x15021, 0xc000 | self.aux_flags),
            (0x15211, s.dimensions),
            (0x15049, 0x100000),
            (0x10051, s.tib),
            (0x15321, u64::from(p.zls_pixels)),
            (0x15301, u64::from(self.depth_clear)),
            (0x15309, u64::from(self.stencil_clear)|0x300),
            (0x15311, self.oclqry),
            (0x15319, p.zls_ctrl),
            (0x15349, 0x04040404),
            (0x15351, 0),
            (0x15329, depth), (0x15331, depth),
            (0x15339, stencil), (0x15341, stencil),
            (0x15231, 0), (0x15221, 0), (0x15239, 0), (0x15229, 0),
            (0x15401, depth_stride), (0x15421, depth_stride),
            (0x15409, stencil_stride), (0x15429, stencil_stride),
            (0x153c1, 0), (0x153c9, 0),
            (0x15411, 0), (0x15431, 0),
            (0x153d1, 0), (0x153d9, 0),
            (0x15419, 0), (0x15439, 0),
            (0x16429, s.tilemap),
            (0x16060, s.meta),
            (0x16431, (4*s.size1)<<24),
            (0x10039, s.tile_config),
            (0x16020, 0), (0x16451, 0), (0x15359, 0),
            (0x100b8, 0x8860),
            (0x16461, s.meta+0x10000), (0x16090, s.meta+0x10000),
            (0x101e9, 28),
            (0x160a8, 0),
            (0x16068, s.tile_state),
            (0x1a0a9, 0), (0x1a0b1, 0), (0x1a079, 0), (0x1a081, 0), (0x1a0d9, 0), (0x1a0e1, 0), (0x101c1, 0), (0x0d469, 0),
            (0x1a0f9, 8),
            (0x0a5a9, 0xd5_0040_0020),
            (0x0d429, 0x2_0000_0001),
            (0x160e0, 0x0800_9f52_0900_a6ba), (0x01499, 0x0800_9f52_0900_a6ba), (0x0a341, 0x0800_9f52_0900_a6ba),
            (0x1c838, u64::from(tvb.slot)),
            (0x1ca28, scene_off),
            (0x10211, 0x121), (0x10420, 0x121),
            (0x14048, 4),
            (0x14080, (s.meta+0xc2c0)|1),
            (0x01731, 1), (0x01731, 1),
        ];
        let work = &mut slot[0x9b40..0x9b40+FRAGMENT_WORK_BYTES];
        work.fill(0);
        registers(work,0x80,&regs);
        for (i,v) in [0x8c020001dddc00,0xa0001de1800,0x8c020200029800,0x220200039520].into_iter().enumerate() {
            put64(work,0x680+i*8,v);
        }
        for (off,v) in [(4,u64::from(f.counter)),(0x14,w+0xd680),(0x20,w+0x200),(0x28,tvb.base),(0x30,thing),
            (0x38,empty),(0x40,s.tilemap),(0x48,self.msaa_ctrl),(0x78,s.tiles),(0x780,alias+0x5bc0),(0x7a0,self.dbias),
            (0x7b0,p.scissor),(0x7c0,self.oclqry),(0x8f8,load_bind),(0x900,load_pipe),(0x938,p.zls_ctrl),
            (0x940,0x04040404),(0x9c0,0xc000 | self.aux_flags),(0x9c8,s.dimensions),(0x9d0,0x100000),(0x9d8,s.tile_config),
            (0x9f8,(store_pipe & 0xffff_ffff)<<32),(0x9fc,store_pipe),(0xa30,u64::from(s.sample_bytes)),
            (0xa50,u64::from(p.zls_pixels)),(0xb94,self.sampler_heap),(0xbc0,w+0x18040),(0xbc8,f.firmware_stamp()),
            (0xc18,f.queue+0x6080),(0xc20,self.timestamps[1]),(0xc28,self.timestamps[1]),
            (0xc47,tagged(self.support)),(0xc50,0x113a0 | (u64::from(s.layers>1)<<62)),(0xc58,tagged(w+0x14000)),
            (0xc80,1<<32)] { put64(work,off,v); }
        for (off,v) in [(0,1),(0xc,ctx),(0x1c,0x380),(0x50,s.samples),(0x54,s.macro_size as u32),
            (0x68,p.merge[0]),(0x6c,p.merge[1]),(0x9b8,s.tib as u32),(0x9f4,store_bind as u32),
            (0xa28,self.depth_clear),(0xa2c,u32::from(self.stencil_clear)|0x300),(0xb88,0x0800_9f52),
            (0xb90,u32::MAX),(0xb9c,self.sampler_count),(0xba0,sampler_max),(0xba4,u32::from(p.process_empty_tiles)),
            (0xba8,1),(0xbac,u32::from(s.samples>1)),(0xbd0,f.stamp),(0xbd4,u32::from(f.event)),
            (0xbdc,1),(0xbe0,f.uuid),(0xbe8,s.layers-1)] { put32(work,off,v); }
        put16(work,0x788,81);
        put16(work,0x78a,81*12);

        let seq = &mut slot[0x6340..0x6340+TA_SEQUENCE_BYTES];
        seq.fill(0);
        let work = w+0x2940;
        let stats = 0xffff_fc20_c04d_a684;
        for (off,v) in [(0,5),(0x44,ctx),(0x48,t.counter),(0x7c,t.uuid),(0x1c0,u32::from(t.event)),
            (0x218,1),(0x268,6),(0x294,ctx),(0x2a8,t.uuid),(0x2b8,t.stamp),(0x2e8,(-0x268i32) as u32)] { put32(seq,off,v); }
        for (off,v) in [(0x14,work+0x40),(0x1c,tvb.base),(0x24,thing),(0x2c,stats),(0x34,t.queue),
            (0x3c,work+0x85c),(0x50,u64::from(tvb.slot)),(0x64,work+0x784),(0x6c,work+0x8a8),
            (0x190,self.support),(0x1a8,s.meta+0x8000),(0x1b8,1),(0x26c,thing),(0x274,tvb.base),
            (0x27c,stats),(0x284,t.queue),(0x28c,work+0x85c),(0x29c,work+0x784),(0x2b0,t.firmware_stamp()),
            (0x2e0,w+0x6340+0x190),(0x2ed,work+0x918),(0x2f5,0x0200_0000_0000_0001)] { put64(seq,off,v); }
        put32(seq,0x2fc,0x4000_0002);
        for (off,update,start) in [(0x1cc,0x8c8,true),(0x21c,0x8d0,false)] {
            timestamps(seq,off,[work+0x8c0,work+0x8c8,work+update,t.queue,
                if self.timestamps[0] == 0 { 0 } else { work+0x8d8 },work+0x928,work+0x83c],t.uuid,start);
        }
        let seq = &mut slot[0xd680..0xd680+FRAGMENT_SEQUENCE_BYTES];
        seq.fill(0);
        let work = w+0x9b40;
        let frag_stats = 0xffff_fc20_c04d_b2c8;
        for (off,v) in [(0,7),(0x5c,ctx),(0x60,t.counter),(0xa0,f.uuid),(0x1e0,u32::from(f.event)),
            (0x1e4,1),(0x238,1)] { put32(seq,off,v); }
        for (off,v) in [(0x14,work+0x80),(0x1c,thing),(0x24,frag_stats),(0x2c,work+0xb70),
            (0x34,thing+0x54),(0x3c,work+0xbb0),(0x44,work+0xbb4),(0x4c,f.queue),(0x54,work),
            (0x68,u64::from(tvb.slot)),(0x7c,work+0xa58),(0x84,work+0xbf0),(0x1b0,self.support),
            (0x1c8,s.meta+0xc000)] { put64(seq,off,v); }
        for (off,update,start) in [(0x1ec,0xc10,true),(0x23c,0xc18,false)] {
            timestamps(seq,off,[work+0xc08,work+0xc10,work+update,f.queue,
                if self.timestamps[1] == 0 { 0 } else { work+0xc20 },work+0xc70,work+0xb84],f.uuid,start);
        }
        for (off,v) in [(0x288,8),(0x28c,f.uuid),(0x29c,f.stamp),(0x2b4,1),(0x2e8,ctx),
            (0x328,(-0x288i32) as u32),(0x344,0x4000_0002)] { put32(seq,off,v); }
        for (off,v) in [(0x294,f.firmware_stamp()),(0x2a4,thing),(0x2ac,tvb.base),(0x2b8,frag_stats),
            (0x2c0,work+0xbb0),(0x2c8,work+0xbb4),(0x2d0,work+0xb70),(0x2d8,f.queue),(0x2e0,work),(0x2ec,work+0xa58),
            (0x320,w+0xd680+0x1b0),(0x32d,work+0xc60),(0x335,0x1101_0000_0001)] { put64(seq,off,v); }
        Ok(())
    }
}
