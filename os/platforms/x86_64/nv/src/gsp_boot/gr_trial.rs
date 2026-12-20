// SPDX-License-Identifier: MIT OR Apache-2.0
//! GB202 GR0 compute (0xcec0 SM120) + 3D (0xce97 Blackwell B) + BGRA->NV12->0xcfb7
//! end-to-end physical silicon proof (nvidia.gb202-compute-3d r1).
#![forbid(unsafe_code)]

use super::m1d::{flush_tlb, method_buffer_capacity};
use super::nvenc_trial::{
    activate_nvenc_channel, encode_base64, resolve_nvenc_falcon, vram_nvenc_base, CeChannel,
    NvencChannel,
};
use super::{crc32, validate_dma, DmaBuf, NvError, NvTransport, R570Boot, R570StaticInfo, PAGE};
use crate::ce::{self, BlockLinearCopy, CAB5_BLOCK_2GOBS_BL16, CAB5_BLOCK_2GOBS_BL8};
use crate::eng3d::{Compare, Cull, Push3d, RasterState, Stage, StageCode, VertexAttr, VertexStream};
use crate::gb202_copy::VA_BASE;
use crate::gsp_rpc::gb202::mmu_v3::{Aperture, SparsePageTables, LARGE_VA_BASE};
use crate::gsp_rpc::gb202::rm::{
    work_submit_token, Allocation, ChannelMemory, ChannelParent, MemoryList, Objects, FIRST_HW_CHID,
};
use crate::gsp_rpc::gb202::wire::{GrCtxBufSpec, PromoteCtxEntry, PROMOTE_CTX_PHYS_ATTR_CONTIG_VRAM};
use crate::launch::{self, nv12};
use crate::mmu::FRAME_BYTES;
use crate::nvenc_gb202::{
    self, FrameKind, Gb202NvencMemoryPlan, Gb202NvencSession, Mapping, NvencBuffers, RC_BYTES,
    SETUP_BYTES, STATUS_BYTES,
};
use crate::pushbuf::{PushBuf, SUBCH_COMPUTE, SUBCH_COPY, USERD_GP_GET, USERD_GP_PUT};
use crate::qmd_gb202::{
    self, ChannelInit, Gb202QmdV5, PcasAction, PcasSignal, INVALIDATE_SKED_CACHES,
};
use crate::regs::{
    BLACKWELL_DMA_COPY_B, NV2080_ENGINE_TYPE_GR0, NV_USERMODE_NOTIFY_CHANNEL_PENDING,
};
use crate::surface::{Surface3d, SurfaceFormat};
use crate::tic::{self, Tic, Tsc, TscAddress, TscFilter};
use crate::GpuPtr;
use makepad_os_nv_sass::gfx::{compile_draw, CompiledDraw, DrawIo, Interp, IoLane};
use makepad_os_nv_sass::{CompileOptions, SassArch};
use makepad_shader::makepad_live_id::LiveId;
use makepad_shader::shader_ir::*;
use makepad_shader::shader_ir_draw::SassTexture;
use makepad_shader::shader_output::TextureType;
use std::sync::atomic::{fence, Ordering};

const CLIENT: u32 = 0xc1d0_0001;
const DEVICE: u32 = 1;
const SUBDEVICE: u32 = 2;
const VASPACE: u32 = 3;
const USERMODE: u32 = 4;
const MEM_CE_RING: u32 = 5;
const MEM_CE_PUSH: u32 = 6;
const MEM_CE_USERD: u32 = 7;
const MEM_NV_RING: u32 = 8;
const MEM_NV_PUSH: u32 = 9;
const MEM_NV_USERD: u32 = 10;
const CE_CHANNEL: u32 = 11;
const CE_OBJ: u32 = 12;
const MEM_GR_RING: u32 = 13;
const MEM_GR_PUSH: u32 = 14;
const MEM_GR_USERD: u32 = 15;
const GOLDEN_VASPACE: u32 = 16;
const GOLDEN_CHANNEL: u32 = 17;
const GOLDEN_3D: u32 = 18;
const GR_CHANNEL: u32 = 19;
const GR_COMPUTE: u32 = 20;
const GR_3D: u32 = 21;
// NV_CHANNEL = 22, NV_OBJ = 23 inside activate_nvenc_channel

const WIDTH: u32 = 3440;
const HEIGHT: u32 = 1440;
const NV12_PITCH: u32 = 3456;
const BGRA_BYTES: usize = (Surface3d::blocklinear_bytes(WIDTH, HEIGHT, SurfaceFormat::Bgra8) as usize).next_multiple_of(PAGE);
const PITCH_NV12_Y_BYTES: usize = ((NV12_PITCH as usize) * (HEIGHT as usize)).next_multiple_of(PAGE);
const PITCH_NV12_UV_BYTES: usize = ((NV12_PITCH as usize) * ((HEIGHT / 2) as usize)).next_multiple_of(PAGE);
const PITCH_NV12_BYTES: usize = PITCH_NV12_Y_BYTES + PITCH_NV12_UV_BYTES;
const FPS: u32 = 60;
const CANARY: u32 = 0x1337_BEEF;

const VA_SIZE: u64 = 1 << 40;
const GPFIFO_ENTRIES: u32 = 128;
const USERMODE_BASE: u32 = 0x00bb_0000;
const GR_FENCE_BASE: u64 = 0xcafe_9000_0000_0000;
const TIMEOUT_NS: u64 = 3_000_000_000;
const CE_STAGE_BYTES: usize = 0x10_0000; // 1 MiB staging
const GR_PUSH_BYTES: usize = 4 * PAGE;   // 16 KiB GR0 pushbuffer
const BS_CHUNK_BYTES: usize = 0x20_0000; // 2 MiB coherent chunks (4 x 2 MiB = 8 MiB)
const MAX_FALCON_CTX_BYTES: u32 = 8 * 1024 * 1024;
const MAX_B64_DUMP_BYTES: usize = 20 * 1024;
const SHADER_SHARED_WINDOW: u64 = 0x0000_0001_0000_0000; // 4 GiB aligned (gb202-compute-3d Section 2.1)
const SHADER_LOCAL_WINDOW: u64 = 0x0000_0000_ff00_0000;  // 32-bit SLM window
const GR_VA_LIMIT: u64 = 0xf000_0000;                    // strictly below 0xff00_0000

// Coherent SYSMEM VAs in [0x0020_0000, 0x00c0_0000)
const VA_CE_SRC: u64 = VA_BASE;
const VA_CE_DST: u64 = VA_BASE + 0x10_0000;
const VA_CE_SEM: u64 = VA_BASE + 0x10_1000;
const VA_CE_RING: u64 = VA_BASE + 0x10_2000;
const VA_CE_PUSH: u64 = VA_BASE + 0x10_3000;
const VA_CE_USERD: u64 = VA_BASE + 0x10_4000;

const VA_NV_RING: u64 = VA_BASE + 0x11_0000;
const VA_NV_PUSH: u64 = VA_BASE + 0x11_1000;
const VA_NV_USERD: u64 = VA_BASE + 0x11_2000;
const VA_NV_SETUP: u64 = VA_BASE + 0x12_0000;
const VA_NV_STATUS: u64 = VA_BASE + 0x13_0000;
const VA_NV_RC: u64 = VA_BASE + 0x13_1000;
const VA_NV_ZERO_AUX: u64 = VA_BASE + 0x13_4000;
const VA_NV_SEM: u64 = VA_BASE + 0x14_0000;

const VA_GR_RING: u64 = VA_BASE + 0x15_0000;
const VA_GR_PUSH: u64 = VA_BASE + 0x15_4000; // 16 KiB
const VA_GR_USERD: u64 = VA_BASE + 0x15_8000;
const VA_GR_SEM: u64 = VA_BASE + 0x15_9000;
const VA_GR_QMD: u64 = VA_BASE + 0x15_a000;
const VA_GR_CBUF0: u64 = VA_BASE + 0x15_b000;

const VA_NV_BITSTREAM: u64 = VA_BASE + 0x20_0000; // 4 x 2 MiB = 8 MiB
const VA_VRAM_START: u64 = 0x0100_0000;

struct Bump {
    cursor: u64,
    limit: u64,
}

impl Bump {
    fn alloc(&mut self, bytes: u64, align: u64) -> Result<u64, NvError> {
        let align = align.max(PAGE as u64);
        let size = bytes.next_multiple_of(PAGE as u64);
        let base = self.cursor.next_multiple_of(align);
        let end = base.checked_add(size).ok_or(NvError::FirmwareBad("GB202 M4B bump overflow"))?;
        if end > self.limit {
            return Err(NvError::FirmwareBad("GB202 M4B bump space exhausted"));
        }
        self.cursor = end;
        Ok(base)
    }
}

struct GrChannel {
    ring: usize,
    push: usize,
    userd: usize,
    sem: usize,
    va_push: u64,
    va_sem: u64,
    token: u32,
    gp_put: u32,
    fence_seq: u64,
}

impl GrChannel {
    fn submit_and_wait<T: NvTransport>(
        &mut self,
        tx: &T,
        rm: &mut Objects<'_, '_, T>,
        pinned: &[DmaBuf<'_, T>],
        pb: &mut PushBuf,
        step_name: &str,
        log: Option<fn(&str)>,
    ) -> Result<u64, NvError> {
        self.fence_seq += 1;
        let target = GR_FENCE_BASE + self.fence_seq;
        pb.sem_release(self.va_sem, target, true);
        let bytes = pb.bytes();
        if bytes.len() > GR_PUSH_BYTES {
            return Err(NvError::InvalidArg("GB202 GR0 pushbuffer exceeds 16 KiB"));
        }
        let push = &pinned[self.push];
        let ring = &pinned[self.ring];
        let userd = &pinned[self.userd];
        let sem = &pinned[self.sem];

        push.write(0, &bytes)?;
        push.sync_range(0, bytes.len())?;

        let slot = (self.gp_put % GPFIFO_ENTRIES) as usize;
        ring.write_u32(slot * 8, self.va_push as u32)?;
        ring.write_u32(slot * 8 + 4, (self.va_push >> 32) as u32 | (pb.words.len() as u32) << 10)?;
        ring.sync_range(slot * 8, 8)?;

        let t0 = tx.monotonic_ns();
        fence(Ordering::SeqCst);
        rm.set_pending(true);
        self.gp_put = (self.gp_put + 1) % GPFIFO_ENTRIES;
        userd.write_u32(USERD_GP_PUT, self.gp_put)?;
        userd.sync_range(USERD_GP_PUT, 4)?;
        fence(Ordering::SeqCst);
        let _flush = userd.read_u32(0)?;
        tx.bar0_write32(USERMODE_BASE + NV_USERMODE_NOTIFY_CHANNEL_PENDING, self.token);

        let deadline = t0.saturating_add(TIMEOUT_NS);
        loop {
            rm.check_channel_events()?;
            sem.sync_range(0, 8)?;
            let val = sem.read_u64(0)?;
            if val == target {
                rm.set_pending(false);
                rm.check_channel_events()?;
                return Ok(tx.monotonic_ns().saturating_sub(t0) / 1_000);
            }
            if tx.monotonic_ns() >= deadline {
                let _ = userd.sync_range(USERD_GP_GET, 8);
                let g = userd.read_u32(USERD_GP_GET).unwrap_or(u32::MAX);
                let p = userd.read_u32(USERD_GP_PUT).unwrap_or(u32::MAX);
                if let Some(log) = log {
                    log(&format!(
                        "[nv-gr] {step_name} timeout sem={val:#018x} want={target:#018x} GPGet={g:#x} GPPut={p:#x}"
                    ));
                }
                let _ = rm.check_channel_events();
                return Err(NvError::GspTimeout("GB202 GR0 submission fence"));
            }
            tx.delay_us(50);
        }
    }
}

/// Compile a minimal SM120 textured quad VS+PS pair (`Sph v4` + `ALD`/`AST`/`IPA`/`LDC`/`TEX`)
/// using Makepad's clean-room `makepad-os-nv-sass` compiler.
pub(crate) fn compile_textured_quad_draw() -> Result<CompiledDraw, NvError> {
    let mut m = IrModule::new();
    let v2f = m.ty(IrTy::Vec(2, IrScalar::F32));
    let v4f = m.ty(IrTy::Vec(4, IrScalar::F32));
    let tex2d = m.ty(IrTy::Texture(TextureType::Texture2d));

    let g_geom = m.global(IrGlobalKind::Io(IrIo::Geometry), LiveId::from_str("geom"), v4f);
    let g_pos = m.global(IrGlobalKind::VertexPosition, LiveId::from_str("vertex_pos"), v4f);
    let g_uv = m.global(IrGlobalKind::Io(IrIo::Varying), LiveId::from_str("uv"), v2f);
    let g_tex = m.global(IrGlobalKind::Io(IrIo::Texture(TextureType::Texture2d)), LiveId::from_str("tex"), tex2d);
    let g_out = m.global(IrGlobalKind::Io(IrIo::FragmentOutput(0)), LiveId::from_str("pixel"), v4f);

    // Vertex: uv = geom.zw; vertex_pos = vec4f(geom.x, geom.y, 0.0, 1.0);
    let mut vs = IrFunction::new("vs_main".to_string(), TY_VOID);
    let e_geom_uv = vs.expr(ExprKind::Global(g_geom), v4f);
    let e_zw = vs.expr(ExprKind::Swizzle(e_geom_uv, [2, 3, 0, 0], 2), v2f);
    let e_uv_dst = vs.expr(ExprKind::Global(g_uv), v2f);
    let e_geom_x = vs.expr(ExprKind::Global(g_geom), v4f);
    let e_x = vs.expr(ExprKind::Swizzle(e_geom_x, [0, 0, 0, 0], 1), TY_F32);
    let e_geom_y = vs.expr(ExprKind::Global(g_geom), v4f);
    let e_y = vs.expr(ExprKind::Swizzle(e_geom_y, [1, 0, 0, 0], 1), TY_F32);
    let e_zero = vs.expr(ExprKind::Lit(IrLit::F32(0.0)), TY_F32);
    let e_one = vs.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
    let e_pos_val = vs.expr(ExprKind::Construct(vec![e_x, e_y, e_zero, e_one]), v4f);
    let e_pos_dst = vs.expr(ExprKind::Global(g_pos), v4f);
    vs.body = vec![
        Stmt::Assign(e_uv_dst, e_zw),
        Stmt::Assign(e_pos_dst, e_pos_val),
    ];
    let vs_id = m.functions.len() as FuncId;
    m.functions.push(vs);

    // Fragment: pixel = sample(tex, sampler=0, uv);
    let mut fs = IrFunction::new("fs_main".to_string(), TY_VOID);
    let e_tex = fs.expr(ExprKind::Global(g_tex), tex2d);
    let e_uv = fs.expr(ExprKind::Global(g_uv), v2f);
    let e_col = fs.expr(ExprKind::Sample(Box::new(IrSample {
        tex: e_tex,
        tex_type: TextureType::Texture2d,
        sampler: 0,
        kind: SampleKind::Implicit,
        method: LiveId::from_str("sample"),
        coord: e_uv,
        lod: NO_EXPR,
        dx: NO_EXPR,
        dy: NO_EXPR,
        reference: NO_EXPR,
    })), v4f);
    let e_out = fs.expr(ExprKind::Global(g_out), v4f);
    fs.body = vec![
        Stmt::Assign(e_out, e_col),
    ];
    let fs_id = m.functions.len() as FuncId;
    m.functions.push(fs);

    let io = DrawIo {
        vs_in: (0..4u8).map(|c| IoLane { global: g_geom, comp: c, addr: 0x80 + 4 * u16::from(c), interp: Interp::Perspective }).collect(),
        varyings: [
            IoLane { global: g_pos, comp: 0, addr: 0x70, interp: Interp::ScreenLinear },
            IoLane { global: g_pos, comp: 1, addr: 0x74, interp: Interp::ScreenLinear },
            IoLane { global: g_pos, comp: 2, addr: 0x78, interp: Interp::ScreenLinear },
            IoLane { global: g_pos, comp: 3, addr: 0x7c, interp: Interp::ScreenLinear },
            IoLane { global: g_uv, comp: 0, addr: 0x80, interp: Interp::Perspective },
            IoLane { global: g_uv, comp: 1, addr: 0x84, interp: Interp::Perspective },
        ].to_vec(),
        fs_out: (0..4u8).map(|c| IoLane { global: g_out, comp: c, addr: 4 * u16::from(c), interp: Interp::Perspective }).collect(),
        cbuf0: Vec::new(),
        tex_handles: vec![SassTexture { io: 0, global: g_tex, offset: 0, sampler: Some(0) }],
        tex_sizes: Vec::new(),
    };
    compile_draw(&m, vs_id, fs_id, &io, CompileOptions { arch: SassArch::Sm120, ..Default::default() })
        .map_err(NvError::SassCompile)
}

/// 6 vertices (2 CCW triangles) for a quad in NDC `[x0, x1] x [y_bot, y_top]`,
/// with `y_top` -> `v = 0.0` and `y_bot` -> `v = 1.0`.
fn quad_vertices(x0: f32, x1: f32, y_bot: f32, y_top: f32) -> [u8; 96] {
    let verts: [[f32; 4]; 6] = [
        [x0, y_top, 0.0, 0.0],
        [x0, y_bot, 0.0, 1.0],
        [x1, y_bot, 1.0, 1.0],
        [x0, y_top, 0.0, 0.0],
        [x1, y_bot, 1.0, 1.0],
        [x1, y_top, 1.0, 0.0],
    ];
    let mut out = [0u8; 96];
    for (i, v) in verts.iter().enumerate() {
        for (j, f) in v.iter().enumerate() {
            let at = i * 16 + j * 4;
            out[at..at + 4].copy_from_slice(&f.to_le_bytes());
        }
    }
    out
}

/// 64x64 RGBA8 calibration texture with 4 crisp solid 32x32 color quadrants:
/// TL=Red(240,32,32), TR=Green(32,224,48), BL=Blue(32,80,240), BR=Amber(240,192,32).
fn calibration_texture_rgba8() -> Vec<u8> {
    let mut out = vec![0u8; 64 * 64 * 4];
    for y in 0..64usize {
        for x in 0..64usize {
            let rgba: [u8; 4] = match (x >= 32, y >= 32) {
                (false, false) => [240, 32, 32, 255],
                (true, false) => [32, 224, 48, 255],
                (false, true) => [32, 80, 240, 255],
                (true, true) => [240, 192, 32, 255],
            };
            let at = (y * 64 + x) * 4;
            out[at..at + 4].copy_from_slice(&rgba);
        }
    }
    out
}

fn check_pixel_bgra(label: &str, got: [u8; 4], want: [u8; 4], tol: u8, log: Option<fn(&str)>) -> Result<(), NvError> {
    let ok = got.iter().zip(want).all(|(&g, w)| g.abs_diff(w) <= tol);
    if let Some(log) = log {
        log(&format!(
            "[nv-gr] pixel {label}: got BGRA={got:?} want={want:?} {}",
            if ok { "OK" } else { "MISMATCH" }
        ));
    }
    if !ok {
        return Err(NvError::FirmwareBad("GB202 3D pixel readback mismatch"));
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct CtxSlice {
    spec: GrCtxBufSpec,
    phys: u64,
    va: u64,
}

pub(super) fn run<'a, T: NvTransport>(
    tx: &'a T,
    state: &mut R570Boot<'a, T>,
    info: &R570StaticInfo,
    log: Option<fn(&str)>,
) -> Result<(), NvError> {
    let R570Boot { rpc, logs, pinned, sparse_tables, .. } = state;
    let plan = Gb202NvencMemoryPlan::new(WIDTH, HEIGHT)?;

    // Compile all SM120 compute & 3D shaders on CPU before touching GPU channels.
    let canary_sass = launch::canary_sass(CANARY)?;
    let canary_desc = canary_sass.to_qmd_desc().map_err(NvError::SassCompile)?;
    let canary_code = canary_sass.code_bytes();

    let (nv12_sass, nv12_layout) = nv12::bgra_blocklinear_to_nv12_sass()?;
    let nv12_desc = nv12_sass.to_qmd_desc().map_err(NvError::SassCompile)?;
    let nv12_code = nv12_sass.code_bytes();

    let quad_draw = compile_textured_quad_draw()?;
    let vs_img = quad_draw.vertex.image();
    let ps_img = quad_draw.fragment.image();
    if let Some(log) = log {
        log(&format!(
            "[nv-gr] SM120 shaders ready: canary={}B(r={}) bgra2nv12={}B(r={}) quad_vs={}B(r={}) quad_ps={}B(r={})",
            canary_code.len(), canary_desc.reg_count,
            nv12_code.len(), nv12_desc.reg_count,
            vs_img.len(), quad_draw.vertex.reg_count,
            ps_img.len(), quad_draw.fragment.reg_count,
        ));
    }

    Objects::with_client(rpc, CLIENT, |rm| {
        rm.alloc_root()?;
        rm.alloc(CLIENT, DEVICE, Allocation::Device {
            id: 0, client_share: 0, target_client: 0, target_device: 0, flags: 0,
            va_size: 0, va_start_internal: 0, va_limit_internal: 0, va_mode: 0,
        })?;
        rm.alloc(DEVICE, SUBDEVICE, Allocation::Subdevice)?;

        // 1. Discover GR0 topology, context buffers, runlist, and NVENC0 Falcon info.
        let (gpcs, tpcs, sms) = rm.gr_topology(SUBDEVICE)?;
        let gr_runlist_id = rm.gr_runlist_id(SUBDEVICE)?;
        let ctx_specs = rm.gr_ctxbuf_info(SUBDEVICE)?;
        if let Some(log) = log {
            log(&format!(
                "[nv-gr] GR0 topology gpcs={gpcs} tpcs={tpcs} sms={sms} rl={gr_runlist_id:#06x} ctxbufs={}",
                ctx_specs.len()
            ));
            for s in &ctx_specs {
                log(&format!(
                    "[nv-gr]   ctx idx={:#04x} id={:2} global={} init={} ro={} golden_only={} size={:#x} align={:#x}",
                    s.query_idx, s.buffer_id, s.global, s.init, s.ro, s.golden_only, s.alloc_size, s.va_align
                ));
            }
        }

        let nvencs = rm.nvenc_engines(SUBDEVICE)?;
        let (nvenc, nv_runlist_id, _) = nvencs[0];
        let falcons = rm.constructed_falcons(SUBDEVICE)?;
        let (falcon, _) = resolve_nvenc_falcon(&nvencs, &falcons)?;
        let nv_ctx_bytes = falcon.ctx_buffer_size;
        if nv_ctx_bytes == 0 || nv_ctx_bytes > MAX_FALCON_CTX_BYTES {
            return Err(NvError::FirmwareBad("GB202 invalid NVENC Falcon context size"));
        }
        let nv_ctx_mapped = (nv_ctx_bytes as usize).next_multiple_of(PAGE);
        let method_bytes = rm.fault_method_buffer_size(SUBDEVICE)?;
        let method_cap = method_buffer_capacity(method_bytes)?;

        // 2. Plan FB[1] VRAM layout (reserve 256 MiB inside FB[1]).
        const VRAM_BUDGET: u64 = 256 << 20;
        let vram_base = vram_nvenc_base(info, VRAM_BUDGET)?;
        let mut vram = Bump { cursor: vram_base, limit: vram_base + VRAM_BUDGET };
        let mut uva = Bump { cursor: VA_VRAM_START, limit: GR_VA_LIMIT };
        let mut gva = Bump { cursor: VA_VRAM_START, limit: GR_VA_LIMIT };

        // Allocate GR0 context buffers: 6 shared globals + golden per-channel + user per-channel.
        let mut golden_slices: Vec<CtxSlice> = Vec::new();
        let mut user_slices: Vec<CtxSlice> = Vec::new();
        let mut golden_only_temp: Vec<(u64, u64, usize)> = Vec::new(); // (temp_va, phys, bytes) for CE zeroing

        for &spec in &ctx_specs {
            if spec.global {
                let phys = vram.alloc(spec.alloc_size, spec.va_align.min(2 << 20))?;
                if spec.golden_only {
                    // UNRESTRICTED_PRIV_ACCESS_MAP (id=11): mapped in golden VAS only.
                    let va_g = gva.alloc(spec.alloc_size, spec.va_align)?;
                    let va_tmp = uva.alloc(spec.alloc_size, PAGE as u64)?;
                    golden_slices.push(CtxSlice { spec, phys, va: va_g });
                    golden_only_temp.push((va_tmp, phys, spec.alloc_size as usize));
                } else {
                    // Shared global buffer (ids 3,4,5,6,9,10): mapped in user VAS; in golden VAS
                    // PRIV_ACCESS_MAP (id=10) is bNonmapped=1 (va=0).
                    let va_u = uva.alloc(spec.alloc_size, spec.va_align)?;
                    let va_g = if spec.buffer_id == 10 { 0 } else { gva.alloc(spec.alloc_size, spec.va_align)? };
                    golden_slices.push(CtxSlice { spec, phys, va: va_g });
                    user_slices.push(CtxSlice { spec, phys, va: va_u });
                }
            } else {
                // Per-channel MAIN (id=0) and PATCH (id=2): separate VRAM for golden vs user.
                let phys_g = vram.alloc(spec.alloc_size, PAGE as u64)?;
                let va_g = gva.alloc(spec.alloc_size, spec.va_align)?;
                let va_tmp = uva.alloc(spec.alloc_size, PAGE as u64)?;
                golden_slices.push(CtxSlice { spec, phys: phys_g, va: va_g });
                golden_only_temp.push((va_tmp, phys_g, spec.alloc_size as usize));

                let phys_u = vram.alloc(spec.alloc_size, PAGE as u64)?;
                let va_u = uva.alloc(spec.alloc_size, spec.va_align)?;
                user_slices.push(CtxSlice { spec, phys: phys_u, va: va_u });
            }
        }

        // Allocate compute / 3D / NVENC working VRAM buffers.
        let mut alloc_vram_va = |bytes: usize, align: u64| -> Result<(u64, u64), NvError> {
            let p = vram.alloc(bytes as u64, align)?;
            let v = uva.alloc(bytes as u64, align)?;
            Ok((v, p))
        };
        let (va_zero_page, pa_zero_page) = alloc_vram_va(PAGE, PAGE as u64)?;
        let (va_canary_out, pa_canary_out) = alloc_vram_va(PAGE, PAGE as u64)?;
        let (va_canary_code, pa_canary_code) = alloc_vram_va(canary_code.len().next_multiple_of(PAGE), PAGE as u64)?;
        let (va_nv12_code, pa_nv12_code) = alloc_vram_va(nv12_code.len().next_multiple_of(PAGE), PAGE as u64)?;
        let (va_3d_vs, pa_3d_vs) = alloc_vram_va(vs_img.len().next_multiple_of(PAGE), PAGE as u64)?;
        let (va_3d_ps, pa_3d_ps) = alloc_vram_va(ps_img.len().next_multiple_of(PAGE), PAGE as u64)?;
        let (va_3d_vb, pa_3d_vb) = alloc_vram_va(PAGE, PAGE as u64)?;
        let (va_3d_tic, pa_3d_tic) = alloc_vram_va(PAGE, PAGE as u64)?;
        let (va_3d_tsc, pa_3d_tsc) = alloc_vram_va(PAGE, PAGE as u64)?;
        let (va_3d_cb0, pa_3d_cb0) = alloc_vram_va(PAGE, PAGE as u64)?;
        let (va_pitch_nv12, pa_pitch_nv12) = alloc_vram_va(PITCH_NV12_BYTES, 0x10_0000)?;

        let (va_nv_input, pa_nv_input) = alloc_vram_va(plan.buffers.input.bytes, 0x10_0000)?;
        let (va_nv_dpb0, pa_nv_dpb0) = alloc_vram_va(plan.buffers.dpb[0].bytes, 0x10_0000)?;
        let (va_nv_dpb1, pa_nv_dpb1) = alloc_vram_va(plan.buffers.dpb[1].bytes, 0x10_0000)?;
        let (va_nv_scratch, pa_nv_scratch) = alloc_vram_va(plan.buffers.scratch.bytes, 0x10_0000)?;
        let (va_nv_coloc, pa_nv_coloc) = alloc_vram_va(plan.buffers.coloc.bytes, 0x10_0000)?;
        let (va_nv_me0, pa_nv_me0) = alloc_vram_va(plan.buffers.me_aux[0].bytes, 0x10_0000)?;
        let (va_nv_me1, pa_nv_me1) = alloc_vram_va(plan.buffers.me_aux[1].bytes, 0x10_0000)?;
        let (va_nv_ctx, pa_nv_ctx) = alloc_vram_va(nv_ctx_mapped, PAGE as u64)?;

        // The render target and sampled texture share the last large page.
        let va_bgra_rt = LARGE_VA_BASE;
        let va_3d_tex = va_bgra_rt + BGRA_BYTES as u64;
        let tex_bytes = Surface3d::blocklinear_bytes(64, 64, SurfaceFormat::Rgba8);
        let image_bytes = (BGRA_BYTES as u64 + tex_bytes).next_multiple_of(FRAME_BYTES);
        let image_phys = vram.alloc(image_bytes, FRAME_BYTES)?;
        let image_frames: Vec<_> = (image_phys..image_phys + image_bytes).step_by(FRAME_BYTES as usize).collect();

        if let Some(log) = log {
            log(&format!(
                "[nv-gr] VRAM used={:.1} MiB user_va_top={:#010x} golden_va_top={:#010x}",
                (vram.cursor - vram_base) as f64 / (1024.0 * 1024.0),
                uva.cursor, gva.cursor
            ));
        }

        // 3. Allocate all coherent host DMA buffers and user SparsePageTables.
        let mut user_tables = SparsePageTables::new(tx)?;

        let ce_src = DmaBuf::new(tx, CE_STAGE_BYTES, 0)?;
        let ce_dst = DmaBuf::new(tx, PAGE, 0)?;
        let ce_sem = DmaBuf::new(tx, PAGE, 0)?;
        let ce_ring = DmaBuf::new(tx, PAGE, 0)?;
        let ce_push = DmaBuf::new(tx, PAGE, 0)?;
        let ce_userd = DmaBuf::new(tx, PAGE, 0)?;
        let ce_inst = DmaBuf::new(tx, PAGE, 0)?;
        let ce_mthd = DmaBuf::new(tx, method_cap, 0)?;

        let nv_ring = DmaBuf::new(tx, PAGE, 0)?;
        let nv_push = DmaBuf::new(tx, PAGE, 0)?;
        let nv_userd = DmaBuf::new(tx, PAGE, 0)?;
        let nv_inst = DmaBuf::new(tx, PAGE, 0)?;
        let nv_mthd = DmaBuf::new(tx, method_cap, 0)?;
        let nv_setup = DmaBuf::new(tx, SETUP_BYTES, 0)?;
        let nv_status = DmaBuf::new(tx, STATUS_BYTES, 0)?;
        let nv_rc = DmaBuf::new(tx, RC_BYTES, 0)?;
        let nv_zero_aux = DmaBuf::new(tx, plan.buffers.zero_aux.bytes, 0)?;
        let nv_sem = DmaBuf::new(tx, PAGE, 0)?;
        let bs0 = DmaBuf::new(tx, BS_CHUNK_BYTES, 0)?;
        let bs1 = DmaBuf::new(tx, BS_CHUNK_BYTES, 0)?;
        let bs2 = DmaBuf::new(tx, BS_CHUNK_BYTES, 0)?;
        let bs3 = DmaBuf::new(tx, BS_CHUNK_BYTES, 0)?;

        let g_inst = DmaBuf::new(tx, PAGE, 0)?;
        let g_userd = DmaBuf::new(tx, PAGE, 0)?;
        let g_mthd = DmaBuf::new(tx, method_cap, 0)?;

        let gr_ring = DmaBuf::new(tx, PAGE, 0)?;
        let gr_push = DmaBuf::new(tx, GR_PUSH_BYTES, 0)?;
        let gr_userd = DmaBuf::new(tx, PAGE, 0)?;
        let gr_inst = DmaBuf::new(tx, PAGE, 0)?;
        let gr_mthd = DmaBuf::new(tx, method_cap, 0)?;
        let gr_sem = DmaBuf::new(tx, PAGE, 0)?;
        let gr_qmd = DmaBuf::new(tx, PAGE, 0)?;
        let gr_cbuf0 = DmaBuf::new(tx, PAGE, 0)?;

        let new_bufs = [
            &ce_src, &ce_dst, &ce_sem, &ce_ring, &ce_push, &ce_userd, &ce_inst, &ce_mthd,
            &nv_ring, &nv_push, &nv_userd, &nv_inst, &nv_mthd,
            &nv_setup, &nv_status, &nv_rc, &nv_zero_aux, &nv_sem, &bs0, &bs1, &bs2, &bs3,
            &g_inst, &g_userd, &g_mthd,
            &gr_ring, &gr_push, &gr_userd, &gr_inst, &gr_mthd, &gr_sem, &gr_qmd, &gr_cbuf0,
        ];
        validate_dma(
            &tx.pci_desc(),
            pinned.iter().chain(logs.iter()).chain(user_tables.buffers()).chain([rm.shared_dma()?]).chain(new_bufs),
        )?;
        for buf in new_bufs {
            buf.fill(0, buf.len(), 0)?;
            buf.sync()?;
        }

        // Map coherent SYSMEM into user VASpace.
        for (va, phys, len) in [
            (VA_CE_SRC, ce_src.dma(), CE_STAGE_BYTES),
            (VA_CE_DST, ce_dst.dma(), PAGE),
            (VA_CE_SEM, ce_sem.dma(), PAGE),
            (VA_CE_RING, ce_ring.dma(), PAGE),
            (VA_CE_PUSH, ce_push.dma(), PAGE),
            (VA_CE_USERD, ce_userd.dma(), PAGE),
            (VA_NV_RING, nv_ring.dma(), PAGE),
            (VA_NV_PUSH, nv_push.dma(), PAGE),
            (VA_NV_USERD, nv_userd.dma(), PAGE),
            (VA_NV_SETUP, nv_setup.dma(), SETUP_BYTES),
            (VA_NV_STATUS, nv_status.dma(), STATUS_BYTES),
            (VA_NV_RC, nv_rc.dma(), RC_BYTES),
            (VA_NV_ZERO_AUX, nv_zero_aux.dma(), plan.buffers.zero_aux.bytes),
            (VA_NV_SEM, nv_sem.dma(), PAGE),
            (VA_NV_BITSTREAM, bs0.dma(), BS_CHUNK_BYTES),
            (VA_NV_BITSTREAM + BS_CHUNK_BYTES as u64, bs1.dma(), BS_CHUNK_BYTES),
            (VA_NV_BITSTREAM + 2 * BS_CHUNK_BYTES as u64, bs2.dma(), BS_CHUNK_BYTES),
            (VA_NV_BITSTREAM + 3 * BS_CHUNK_BYTES as u64, bs3.dma(), BS_CHUNK_BYTES),
            (VA_GR_RING, gr_ring.dma(), PAGE),
            (VA_GR_PUSH, gr_push.dma(), GR_PUSH_BYTES),
            (VA_GR_USERD, gr_userd.dma(), PAGE),
            (VA_GR_SEM, gr_sem.dma(), PAGE),
            (VA_GR_QMD, gr_qmd.dma(), PAGE),
            (VA_GR_CBUF0, gr_cbuf0.dma(), PAGE),
        ] {
            user_tables.map(va, phys, len, Aperture::Coherent)?;
        }

        // Temporarily map ALL GR0 context buffers as RW Aperture::Vram so COPY4 can zero them.
        for &(va_tmp, phys, bytes) in &golden_only_temp {
            user_tables.map(va_tmp, phys, bytes, Aperture::Vram)?;
        }
        for s in &user_slices {
            user_tables.map(s.va, s.phys, s.spec.alloc_size as usize, Aperture::Vram)?;
        }

        // Map compute, 3D and NVENC resources with KIND 0x6 for image planes.
        for (va, pa, len, ap) in [
            (va_zero_page, pa_zero_page, PAGE, Aperture::Vram),
            (va_canary_out, pa_canary_out, PAGE, Aperture::Vram),
            (va_canary_code, pa_canary_code, canary_code.len().next_multiple_of(PAGE), Aperture::Vram),
            (va_nv12_code, pa_nv12_code, nv12_code.len().next_multiple_of(PAGE), Aperture::Vram),
            (va_3d_vs, pa_3d_vs, vs_img.len().next_multiple_of(PAGE), Aperture::Vram),
            (va_3d_ps, pa_3d_ps, ps_img.len().next_multiple_of(PAGE), Aperture::Vram),
            (va_3d_vb, pa_3d_vb, PAGE, Aperture::Vram),
            (va_3d_tic, pa_3d_tic, PAGE, Aperture::Vram),
            (va_3d_tsc, pa_3d_tsc, PAGE, Aperture::Vram),
            (va_3d_cb0, pa_3d_cb0, PAGE, Aperture::Vram),
            (va_pitch_nv12, pa_pitch_nv12, PITCH_NV12_BYTES, Aperture::Vram),
            (va_nv_input, pa_nv_input, plan.buffers.input.bytes, Aperture::VramBlockLinear),
            (va_nv_dpb0, pa_nv_dpb0, plan.buffers.dpb[0].bytes, Aperture::VramBlockLinear),
            (va_nv_dpb1, pa_nv_dpb1, plan.buffers.dpb[1].bytes, Aperture::VramBlockLinear),
            (va_nv_scratch, pa_nv_scratch, plan.buffers.scratch.bytes, Aperture::Vram),
            (va_nv_coloc, pa_nv_coloc, plan.buffers.coloc.bytes, Aperture::Vram),
            (va_nv_me0, pa_nv_me0, plan.buffers.me_aux[0].bytes, Aperture::Vram),
            (va_nv_me1, pa_nv_me1, plan.buffers.me_aux[1].bytes, Aperture::Vram),
            (va_nv_ctx, pa_nv_ctx, nv_ctx_mapped, Aperture::Vram),
        ] {
            user_tables.map(va, pa, len, ap)?;
        }
        user_tables.prepare_large(va_bgra_rt, &image_frames)?;
        user_tables.write_large(va_bgra_rt, &image_frames, Aperture::VramBlockLinear, true)?;
        let user_pgd = user_tables.root_dma();

        let ce_backing = ChannelMemory { instance: ce_inst.dma(), userd: ce_userd.dma(), methods: ce_mthd.dma(), method_bytes };
        let nv_backing = ChannelMemory { instance: nv_inst.dma(), userd: nv_userd.dma(), methods: nv_mthd.dma(), method_bytes };
        let g_backing = ChannelMemory { instance: g_inst.dma(), userd: g_userd.dma(), methods: g_mthd.dma(), method_bytes };
        let gr_backing = ChannelMemory { instance: gr_inst.dma(), userd: gr_userd.dma(), methods: gr_mthd.dma(), method_bytes };

        let reg_pages = [
            (MEM_CE_RING, ce_ring.dma(), PAGE),
            (MEM_CE_PUSH, ce_push.dma(), PAGE),
            (MEM_CE_USERD, ce_userd.dma(), PAGE),
            (MEM_NV_RING, nv_ring.dma(), PAGE),
            (MEM_NV_PUSH, nv_push.dma(), PAGE),
            (MEM_NV_USERD, nv_userd.dma(), PAGE),
            (MEM_GR_RING, gr_ring.dma(), PAGE),
            (MEM_GR_PUSH, gr_push.dma(), GR_PUSH_BYTES),
            (MEM_GR_USERD, gr_userd.dma(), PAGE),
        ];

        let base_idx = pinned.len();
        pinned.extend([
            ce_src, ce_dst, ce_sem, ce_ring, ce_push, ce_userd, ce_inst, ce_mthd,
            nv_ring, nv_push, nv_userd, nv_inst, nv_mthd,
            nv_setup, nv_status, nv_rc, nv_zero_aux, nv_sem, bs0, bs1, bs2, bs3,
            g_inst, g_userd, g_mthd,
            gr_ring, gr_push, gr_userd, gr_inst, gr_mthd, gr_sem, gr_qmd, gr_cbuf0,
        ]);
        let user_tables_idx = sparse_tables.len();
        sparse_tables.push(user_tables);

        let idx_ce_src = base_idx;
        let idx_ce_dst = base_idx + 1;
        let idx_ce_sem = base_idx + 2;
        let idx_ce_ring = base_idx + 3;
        let idx_ce_push = base_idx + 4;
        let idx_ce_userd = base_idx + 5;
        let idx_nv_ring = base_idx + 8;
        let idx_nv_push = base_idx + 9;
        let idx_nv_userd = base_idx + 10;
        let idx_nv_inst = base_idx + 11;
        let idx_nv_mthd = base_idx + 12;
        let idx_nv_setup = base_idx + 13;
        let idx_nv_status = base_idx + 14;
        let idx_nv_rc = base_idx + 15;
        let idx_nv_zero_aux = base_idx + 16;
        let idx_nv_sem = base_idx + 17;
        let idx_bs = vec![base_idx + 18, base_idx + 19, base_idx + 20, base_idx + 21];
        let idx_gr_ring = base_idx + 25;
        let idx_gr_push = base_idx + 26;
        let idx_gr_userd = base_idx + 27;
        let idx_gr_sem = base_idx + 30;
        let idx_gr_qmd = base_idx + 31;
        let idx_gr_cbuf0 = base_idx + 32;

        // 4. Bind user VASpace, register memory lists, bring up COPY4, and zero VRAM buffers.
        rm.bind_vaspace(DEVICE, VASPACE, user_pgd, (VA_BASE, VA_SIZE))?;
        flush_tlb(tx, user_pgd, log)?;
        for (handle, phys, bytes) in reg_pages {
            rm.register_memory(DEVICE, handle, MemoryList::System, phys, bytes)?;
        }
        rm.alloc(SUBDEVICE, USERMODE, Allocation::Usermode)?;

        let ce_engine = rm.copy_engine(SUBDEVICE)?;
        let ce_runlist_id = rm.runlist_id(SUBDEVICE, ce_engine)?;
        let direct = ChannelParent::Device { device: DEVICE, vaspace: VASPACE };
        rm.alloc(DEVICE, CE_CHANNEL, Allocation::Channel {
            memory: ce_backing, ring_va: VA_CE_RING, parent: direct, engine_type: ce_engine, admin: false,
        })?;
        rm.bind_channel(CE_CHANNEL, ce_engine)?;
        rm.schedule(CE_CHANNEL)?;
        rm.alloc(CE_CHANNEL, CE_OBJ, Allocation::CopyEngine { engine_type: ce_engine })?;
        let mut ce = CeChannel {
            src: idx_ce_src, dst: idx_ce_dst, sem: idx_ce_sem, ring: idx_ce_ring,
            push: idx_ce_push, userd: idx_ce_userd, va_src: VA_CE_SRC, va_dst: VA_CE_DST,
            va_sem: VA_CE_SEM, va_push: VA_CE_PUSH,
            token: work_submit_token(ce_runlist_id, FIRST_HW_CHID), gp_put: 0, fence_seq: 0,
        };

        // Zero every GR0 context buffer (golden + user), zero page, canary out, pitch NV12, NVENC ctx/linear.
        for &(va_tmp, _, bytes) in &golden_only_temp {
            ce.zero_vram_region(tx, rm, pinned, va_tmp, bytes)?;
        }
        for s in &user_slices {
            ce.zero_vram_region(tx, rm, pinned, s.va, s.spec.alloc_size as usize)?;
        }
        for (va, bytes) in [
            (va_zero_page, PAGE),
            (va_canary_out, PAGE),
            (va_pitch_nv12, PITCH_NV12_BYTES),
            (va_nv_scratch, plan.buffers.scratch.bytes),
            (va_nv_coloc, plan.buffers.coloc.bytes),
            (va_nv_me0, plan.buffers.me_aux[0].bytes),
            (va_nv_me1, plan.buffers.me_aux[1].bytes),
            (va_nv_ctx, nv_ctx_mapped),
        ] {
            ce.zero_vram_region(tx, rm, pinned, va, bytes)?;
        }
        // Zero KIND=0x6 NVENC DPB0 and DPB1 via pitch-to-BL using the zeroed 1 MiB ce_src.
        let zero_bl_surface = |ce: &mut CeChannel, rm: &mut Objects<'_, '_, T>, dst_bl_va: u64| -> Result<(), NvError> {
            let uv_off = plan.surface.uv_offset() as u64;
            pinned[ce.src].fill(0, CE_STAGE_BYTES, 0)?;
            pinned[ce.src].sync_range(0, CE_STAGE_BYTES)?;
            let mut pb = PushBuf::new();
            pb.set_object(SUBCH_COPY, BLACKWELL_DMA_COPY_B);
            for band in 0..(HEIGHT / 240) {
                ce::ce_copy_pitch_to_bl(&mut pb, BlockLinearCopy {
                    pitch_va: ce.va_src, pitch_stride: NV12_PITCH, bl_va: dst_bl_va,
                    bl_pitch: NV12_PITCH, bl_height_aligned: HEIGHT,
                    bl_block_size: CAB5_BLOCK_2GOBS_BL8, width_bytes: NV12_PITCH,
                    height_lines: 240, origin_y: band * 240,
                });
            }
            for band in 0..((HEIGHT / 2) / 240) {
                ce::ce_copy_pitch_to_bl(&mut pb, BlockLinearCopy {
                    pitch_va: ce.va_src, pitch_stride: NV12_PITCH, bl_va: dst_bl_va + uv_off,
                    bl_pitch: NV12_PITCH, bl_height_aligned: HEIGHT / 2,
                    bl_block_size: CAB5_BLOCK_2GOBS_BL16, width_bytes: NV12_PITCH,
                    height_lines: 240, origin_y: band * 240,
                });
            }
            ce.submit_and_wait(tx, rm, pinned, &mut pb)
        };
        zero_bl_surface(&mut ce, rm, va_nv_dpb0)?;
        zero_bl_surface(&mut ce, rm, va_nv_dpb1)?;

        // 5. Upgrade user VASpace GR0 context buffers to PRIVILEGE PTEs (| 0x91 RW, | 0xb1 RO)
        // and unmap the temporary golden-only aliases before GR0 bring-up.
        {
            let ut = &mut sparse_tables[user_tables_idx];
            for &(va_tmp, _, bytes) in &golden_only_temp {
                ut.unmap(va_tmp, bytes)?;
            }
            for s in &user_slices {
                let ap = if s.spec.ro { Aperture::VramPrivRo } else { Aperture::VramPrivRw };
                ut.remap_aperture(s.va, s.spec.alloc_size as usize, ap)?;
            }
            ut.sync()?;
        }
        flush_tlb(tx, user_pgd, log)?;

        // 6. STAGE A: One-time GR0 Golden Context Init (gb202-compute-3d Section 1.6 step 2).
        let mut golden_tables = SparsePageTables::new(tx)?;
        for s in &golden_slices {
            if s.va == 0 { continue; } // PRIV_ACCESS_MAP (id=10) is bNonmapped=1 on golden init
            let ap = if s.spec.ro { Aperture::VramPrivRo } else { Aperture::VramPrivRw };
            golden_tables.map(s.va, s.phys, s.spec.alloc_size as usize, ap)?;
        }
        golden_tables.sync()?;
        let golden_pgd = golden_tables.root_dma();
        sparse_tables.push(golden_tables);

        rm.bind_vaspace(DEVICE, GOLDEN_VASPACE, golden_pgd, (VA_BASE, VA_SIZE))?;
        flush_tlb(tx, golden_pgd, log)?;
        let golden_parent = ChannelParent::Device { device: DEVICE, vaspace: GOLDEN_VASPACE };
        rm.alloc(DEVICE, GOLDEN_CHANNEL, Allocation::ChannelPinned {
            memory: g_backing, ring_va: 0, parent: golden_parent,
            engine_type: NV2080_ENGINE_TYPE_GR0, hw_chid: FIRST_HW_CHID, admin: true,
        })?;
        let golden_entries: Vec<PromoteCtxEntry> = golden_slices.iter().map(|s| {
            let init = s.spec.init;
            let nonmapped = s.spec.buffer_id == 10;
            PromoteCtxEntry {
                gpu_phys_addr: if init { s.phys } else { 0 },
                gpu_virt_addr: if nonmapped { 0 } else { s.va },
                size: if init { s.spec.alloc_size } else { 0 },
                phys_attr: if init { PROMOTE_CTX_PHYS_ATTR_CONTIG_VRAM } else { 0 },
                buffer_id: s.spec.buffer_id,
                initialize: init,
                nonmapped,
            }
        }).collect();
        rm.promote_ctx_multi(SUBDEVICE, NV2080_ENGINE_TYPE_GR0, FIRST_HW_CHID, GOLDEN_CHANNEL, &golden_entries)?;
        rm.alloc(GOLDEN_CHANNEL, GOLDEN_3D, Allocation::ThreeD)?;
        // Retire temporary golden channel & VASpace while keeping the 6 global VRAM buffers resident.
        rm.free_last(GOLDEN_CHANNEL, GOLDEN_3D)?;
        rm.free_last(DEVICE, GOLDEN_CHANNEL)?;
        rm.unset_pdb_last(DEVICE, GOLDEN_VASPACE)?;
        rm.free_last(DEVICE, GOLDEN_VASPACE)?;
        if let Some(log) = log {
            log("[nv-gr] Stage A1 PASS: GR0 golden context captured and temporary golden channel retired");
        }

        // 7. Create User GR0 channel, promote 8 buffers, bind/schedule, allocate 0xcec0 + 0xce97.
        rm.alloc(DEVICE, GR_CHANNEL, Allocation::ChannelPinned {
            memory: gr_backing, ring_va: VA_GR_RING, parent: direct,
            engine_type: NV2080_ENGINE_TYPE_GR0, hw_chid: FIRST_HW_CHID, admin: false,
        })?;
        let user_entries: Vec<PromoteCtxEntry> = user_slices.iter().map(|s| {
            let init = !s.spec.global; // only per-channel MAIN (0) and PATCH (2)
            PromoteCtxEntry {
                gpu_phys_addr: if init { s.phys } else { 0 },
                gpu_virt_addr: s.va,
                size: if init { s.spec.alloc_size } else { 0 },
                phys_attr: if init { PROMOTE_CTX_PHYS_ATTR_CONTIG_VRAM } else { 0 },
                buffer_id: s.spec.buffer_id,
                initialize: init,
                nonmapped: false,
            }
        }).collect();
        rm.promote_ctx_multi(SUBDEVICE, NV2080_ENGINE_TYPE_GR0, FIRST_HW_CHID, GR_CHANNEL, &user_entries)?;
        rm.bind_channel(GR_CHANNEL, NV2080_ENGINE_TYPE_GR0)?;
        rm.schedule(GR_CHANNEL)?;
        rm.alloc(GR_CHANNEL, GR_COMPUTE, Allocation::Compute)?;
        rm.alloc(GR_CHANNEL, GR_3D, Allocation::ThreeD)?;
        let gr_token = work_submit_token(gr_runlist_id, FIRST_HW_CHID);
        let mut gr = GrChannel {
            ring: idx_gr_ring, push: idx_gr_push, userd: idx_gr_userd, sem: idx_gr_sem,
            va_push: VA_GR_PUSH, va_sem: VA_GR_SEM, token: gr_token, gp_put: 0, fence_seq: 0,
        };
        if let Some(log) = log {
            log(&format!("[nv-gr] Stage A2 PASS: user GR0 channel ready (0xcec0 + 0xce97, token={gr_token:#010x})"));
        }

        // 8. STAGE B: 0xcec0 SM120 compute canary (0x1337_BEEF).
        ce.upload_bytes(tx, rm, pinned, va_canary_code, &canary_code)?;
        ce.upload_bytes(tx, rm, pinned, va_nv12_code, &nv12_code)?;
        {
            let mut pb = PushBuf::new();
            qmd_gb202::push_channel_init(&mut pb, ChannelInit {
                qmd_version: None,
                spa_version: None,
                shared_window: Some(GpuPtr(SHADER_SHARED_WINDOW)),
                local_window: Some(GpuPtr(SHADER_LOCAL_WINDOW)),
                local_memory: None,
            })?;
            pb.inc(SUBCH_COMPUTE, INVALIDATE_SKED_CACHES, &[0]);
            let us = gr.submit_and_wait(tx, rm, pinned, &mut pb, "0xcec0_init", log)?;
            if let Some(log) = log { log(&format!("[nv-gr] 0xcec0 channel init ok ({us} us)")); }
        }
        {
            let cbuf = launch::build_cbuf0(&canary_desc, [1, 1, 1], &va_canary_out.to_le_bytes())?;
            pinned[idx_gr_cbuf0].write(0, &cbuf)?;
            pinned[idx_gr_cbuf0].sync_range(0, cbuf.len())?;
            let qmd = Gb202QmdV5::from_desc_sm120(
                GpuPtr(va_canary_code), &canary_desc, [1, 1, 1],
                GpuPtr(VA_GR_CBUF0), canary_desc.cbuf0_size, None,
            )?;
            let qmd_bytes = qmd.to_bytes();
            pinned[idx_gr_qmd].write(0, &qmd_bytes)?;
            pinned[idx_gr_qmd].sync_range(0, qmd_bytes.len())?;

            let mut pb = PushBuf::new();
            pb.inc(SUBCH_COMPUTE, INVALIDATE_SKED_CACHES, &[0]);
            qmd_gb202::push_send_pcas(&mut pb, GpuPtr(VA_GR_QMD), PcasSignal::Pcas2 {
                action: PcasAction::InvalidateCopySchedule, select: 0, offset_minus_one: 0,
            })?;
            let us = gr.submit_and_wait(tx, rm, pinned, &mut pb, "sm120_canary", log)?;
            let mut got_bytes = [0u8; 4];
            ce.read_bytes(tx, rm, pinned, va_canary_out, &mut got_bytes)?;
            let got = u32::from_le_bytes(got_bytes);
            if let Some(log) = log {
                log(&format!("[nv-gr] Stage B SM120 canary: got={got:#010x} want={CANARY:#010x} ({us} us)"));
            }
            if got != CANARY {
                return Err(NvError::FirmwareBad("GB202 SM120 canary value mismatch"));
            }
        }

        // 9. STAGE C: 0xce97 Blackwell 3D Init + 3440x1440 CLEAR_SURFACE + Textured Quad!
        let rt_surface = Surface3d::color_blocklinear(GpuPtr(va_bgra_rt), WIDTH, HEIGHT, SurfaceFormat::Bgra8)?;
        let read_pixel = |ce: &mut CeChannel, rm: &mut Objects<'_, '_, T>, x: u32, y: u32| -> Result<[u8; 4], NvError> {
            // The large, idle upload slot can hold a complete readback row.
            let mut pb = PushBuf::new();
            pb.set_object(SUBCH_COPY, BLACKWELL_DMA_COPY_B);
            ce::ce_copy_bl_to_pitch(&mut pb, BlockLinearCopy {
                origin_y: y, height_lines: 1, ..BlockLinearCopy::image(&rt_surface, ce.va_src, rt_surface.pitch)?
            });
            ce.submit_and_wait(tx, rm, pinned, &mut pb)?;
            let offset = x as usize * 4;
            pinned[ce.src].sync_range(offset, 4)?;
            let mut pixel = [0; 4];
            pinned[ce.src].read(offset, &mut pixel)?;
            Ok(pixel)
        };
        let clear_rgba = [0.10f32, 0.35, 0.55, 1.0];
        let want_bg = [140u8, 89, 26, 255]; // BGRA8 of (0.10, 0.35, 0.55, 1.0)
        {
            let mut pb = PushBuf::new();
            Push3d::new(&mut pb).init_state_gb202(GpuPtr(va_zero_page));
            let us = gr.submit_and_wait(tx, rm, pinned, &mut pb, "0xce97_init", log)?;
            if let Some(log) = log { log(&format!("[nv-gr] 0xce97 init_state_gb202 ok ({us} us)")); }
        }
        {
            let mut pb = PushBuf::new();
            let mut p3 = Push3d::new(&mut pb);
            p3.set_targets(&[&rt_surface], None);
            p3.clear(Some((0, clear_rgba)), None);
            let us = gr.submit_and_wait(tx, rm, pinned, &mut pb, "0xce97_clear", log)?;
            if let Some(log) = log { log(&format!("[nv-gr] 0xce97 CLEAR_SURFACE 3440x1440 ok ({us} us)")); }
            for (name, x, y) in [("TL", 0u32, 0u32), ("CTR", 1720, 720), ("BR", WIDTH - 1, HEIGHT - 1)] {
                let px = read_pixel(&mut ce, rm, x, y)?;
                check_pixel_bgra(name, px, want_bg, 2, log)?;
            }
        }

        // Upload 3D VS/PS, 64x64 texture, TIC v2, TSC, CB0, and quad VB.
        let tex_bytes = calibration_texture_rgba8();
        let tex = Surface3d::color_blocklinear(GpuPtr(va_3d_tex), 64, 64, SurfaceFormat::Rgba8)?;
        let tic_entry = tic::entry_bytes(&Tic::from_surface(&tex).encode()?);
        let tsc_entry = tic::entry_bytes(&Tsc::new(TscFilter::Point, TscAddress::ClampToEdge).encode());
        let mut cb0_bytes = [0u8; 256];
        cb0_bytes[..4].copy_from_slice(&tic::handle(0, 0).to_le_bytes());

        ce.upload_bytes(tx, rm, pinned, va_3d_vs, &vs_img)?;
        ce.upload_bytes(tx, rm, pinned, va_3d_ps, &ps_img)?;
        pinned[ce.src].write(0, &tex_bytes)?;
        pinned[ce.src].sync_range(0, tex_bytes.len())?;
        let mut upload = PushBuf::new();
        upload.set_object(SUBCH_COPY, BLACKWELL_DMA_COPY_B);
        ce::ce_copy_pitch_to_bl(&mut upload, BlockLinearCopy::image(&tex, ce.va_src, tex.pitch)?);
        ce.submit_and_wait(tx, rm, pinned, &mut upload)?;
        ce.upload_bytes(tx, rm, pinned, va_3d_tic, &tic_entry)?;
        ce.upload_bytes(tx, rm, pinned, va_3d_tsc, &tsc_entry)?;
        ce.upload_bytes(tx, rm, pinned, va_3d_cb0, &cb0_bytes)?;

        let draw_quad = |ce: &mut CeChannel, gr: &mut GrChannel, rm: &mut Objects<'_, '_, T>, x0: f32, x1: f32, y_bot: f32, y_top: f32, tag: &str| -> Result<u64, NvError> {
            let vb = quad_vertices(x0, x1, y_bot, y_top);
            ce.upload_bytes(tx, rm, pinned, va_3d_vb, &vb)?;
            let mut pb = PushBuf::new();
            let mut p3 = Push3d::new(&mut pb);
            p3.set_targets(&[&rt_surface], None);
            p3.clear(Some((0, clear_rgba)), None);
            p3.set_raster(&RasterState {
                viewport: [0.0, 0.0, WIDTH as f32, HEIGHT as f32],
                scissor: None,
                cull: Cull::None,
                depth_test: false,
                depth_write: false,
                depth_func: Compare::Always,
                blend: None,
                color_mask: 0xf,
            });
            p3.set_pools(GpuPtr(va_3d_tic), 16, GpuPtr(va_3d_tsc), 16);
            p3.set_cbuf0(Stage::Fragment, GpuPtr(va_3d_cb0), 256);
            p3.set_programs(
                &StageCode { addr: GpuPtr(va_3d_vs), reg_count: u32::from(quad_draw.vertex.reg_count) },
                &StageCode { addr: GpuPtr(va_3d_ps), reg_count: u32::from(quad_draw.fragment.reg_count) },
            );
            p3.set_pipeline_prefetch(Stage::Vertex, vs_img.len());
            p3.set_pipeline_prefetch(Stage::Fragment, ps_img.len());
            p3.invalidate_shader_caches();
            p3.set_streams(
                &[VertexStream { ptr: GpuPtr(va_3d_vb), len: vb.len() as u64, stride: 16, per_instance: false }],
                &[VertexAttr { stream: 0, offset: 0, lanes: 4 }],
            );
            p3.draw(0, 6, 0, 1);
            gr.submit_and_wait(tx, rm, pinned, &mut pb, tag, log)
        };

        let draw0_us = draw_quad(&mut ce, &mut gr, rm, -0.5, 0.5, -0.5, 0.5, "0xce97_quad_f0")?;
        if let Some(log) = log { log(&format!("[nv-gr] 0xce97 textured quad Frame 0 ok ({draw0_us} us)")); }
        for (name, x, y, want) in [
            ("bg", 100u32, 100u32, want_bg),
            ("quad_TL_red", 1200, 500, [32, 32, 240, 255]),
            ("quad_TR_green", 2200, 500, [48, 224, 32, 255]),
            ("quad_BL_blue", 1200, 900, [240, 80, 32, 255]),
            ("quad_BR_amber", 2200, 900, [32, 192, 240, 255]),
        ] {
            let px = read_pixel(&mut ce, rm, x, y)?;
            check_pixel_bgra(name, px, want, 2, log)?;
        }
        if let Some(log) = log {
            log("[nv-gr] Stage C PASS: 0xce97 3440x1440 CLEAR_SURFACE + SM120 SPHv4/TICv2 textured quad verified");
        }

        // 10. STAGE D: Full GPU Pipeline: 0xce97 BGRA -> 0xcec0 SM120 bgra_to_nv12 -> 0xcab5 BL_8/BL_16 -> 0xcfb7 Level 5.2 IDR + P!
        let nv_hw_chid = activate_nvenc_channel(
            rm, pinned, idx_nv_inst, idx_nv_userd, idx_nv_mthd,
            nv_backing, VA_NV_RING, nvenc, va_nv_ctx, nv_ctx_bytes, log,
        )?;
        let mut nv = NvencChannel {
            ring: idx_nv_ring, push: idx_nv_push, userd: idx_nv_userd,
            setup: idx_nv_setup, status: idx_nv_status, rc: idx_nv_rc,
            zero_aux: idx_nv_zero_aux, bitstream: idx_bs,
            bitstream_cap: plan.buffers.bitstream.bytes, last_bs_dirty: 0,
            sem: idx_nv_sem, va_push: VA_NV_PUSH, va_sem: VA_NV_SEM,
            token: work_submit_token(nv_runlist_id, nv_hw_chid), gp_put: 0,
        };
        nv.submit_init(tx, rm, pinned, log)?;
        let mut rc_init = vec![0u8; RC_BYTES];
        nvenc_gb202::initialize_rc(&mut rc_init)?;
        pinned[nv.rc].write(0, &rc_init)?;
        pinned[nv.rc].sync()?;
        pinned[nv.zero_aux].fill(0, pinned[nv.zero_aux].len(), 0)?;
        pinned[nv.zero_aux].sync()?;
        pinned[nv.sem].write_u32(0, 0)?;
        pinned[nv.sem].sync_range(0, 4)?;

        let b = plan.buffers;
        let maps = NvencBuffers {
            input: Mapping { va: GpuPtr(va_nv_input), bytes: b.input.bytes },
            dpb: [
                Mapping { va: GpuPtr(va_nv_dpb0), bytes: b.dpb[0].bytes },
                Mapping { va: GpuPtr(va_nv_dpb1), bytes: b.dpb[1].bytes },
            ],
            scratch: Mapping { va: GpuPtr(va_nv_scratch), bytes: b.scratch.bytes },
            coloc: Mapping { va: GpuPtr(va_nv_coloc), bytes: b.coloc.bytes },
            me_aux: [
                Mapping { va: GpuPtr(va_nv_me0), bytes: b.me_aux[0].bytes },
                Mapping { va: GpuPtr(va_nv_me1), bytes: b.me_aux[1].bytes },
            ],
            setup: Mapping { va: GpuPtr(VA_NV_SETUP), bytes: b.setup.bytes },
            status: Mapping { va: GpuPtr(VA_NV_STATUS), bytes: b.status.bytes },
            rc: Mapping { va: GpuPtr(VA_NV_RC), bytes: b.rc.bytes },
            zero_aux: Mapping { va: GpuPtr(VA_NV_ZERO_AUX), bytes: b.zero_aux.bytes },
            bitstream: Mapping { va: GpuPtr(VA_NV_BITSTREAM), bytes: b.bitstream.bytes },
            semaphore: Mapping { va: GpuPtr(VA_NV_SEM), bytes: b.semaphore.bytes },
        };
        let mut session = Gb202NvencSession::new(WIDTH, HEIGHT, FPS, maps)?;

        // Prepare SM120 bgra_to_nv12 cbuf0 + QMD once (addresses stay fixed across frames).
        let va_pitch_uv = va_pitch_nv12 + PITCH_NV12_Y_BYTES as u64;
        let mut convert = PushBuf::new();
        let (nv12_grid, nv12_cbuf) = nv12::prepare_conversion(
            &mut convert, VA_GR_CBUF0, &nv12_desc, &nv12_layout, &rt_surface, plan.surface, [va_pitch_nv12, va_pitch_uv],
        )?;
        pinned[idx_gr_cbuf0].write(0, &nv12_cbuf)?;
        pinned[idx_gr_cbuf0].sync_range(0, nv12_cbuf.len())?;
        let nv12_qmd_bytes = nv12::encode_conversion_dispatch(
            &mut convert, GpuPtr(VA_GR_QMD), GpuPtr(va_nv12_code), &nv12_desc, nv12_grid, GpuPtr(VA_GR_CBUF0),
        )?;
        pinned[idx_gr_qmd].write(0, &nv12_qmd_bytes)?;
        pinned[idx_gr_qmd].sync_range(0, nv12_qmd_bytes.len())?;

        let mut stream = Vec::new();
        for (frame_idx, kind, label) in [(0u32, FrameKind::Idr, "IDR"), (1u32, FrameKind::P, "P")] {
            let draw_us = if frame_idx == 0 {
                draw0_us
            } else {
                draw_quad(&mut ce, &mut gr, rm, -0.25, 0.75, -0.25, 0.75, "0xce97_quad_f1")?
            };

            // Step 1: SM120 0xcec0 BGRA8 -> pitch NV12 in VRAM.
            let csc_us = gr.submit_and_wait(tx, rm, pinned, &mut convert.clone(), "sm120_bgra2nv12", log)?;
            if frame_idx == 0 {
                let mut y_bg = [0u8; 4];
                let mut y_red = [0u8; 4];
                let mut uv_red = [0u8; 4];
                ce.read_bytes(tx, rm, pinned, va_pitch_nv12 + 100u64 * u64::from(NV12_PITCH) + 100, &mut y_bg)?;
                ce.read_bytes(tx, rm, pinned, va_pitch_nv12 + 500u64 * u64::from(NV12_PITCH) + 1200, &mut y_red)?;
                ce.read_bytes(tx, rm, pinned, va_pitch_uv + 250u64 * u64::from(NV12_PITCH) + 1200, &mut uv_red)?;
                if let Some(log) = log {
                    log(&format!("[nv-gr] sm120 bgra2nv12 sample: y_bg={y_bg:?} y_red={y_red:?} uv_red={uv_red:?}"));
                }
                // Limited-range BT.709 for the clear colour and the uniform red quadrant.
                if y_bg.iter().any(|y| y.abs_diff(84) > 2) || y_red.iter().any(|y| y.abs_diff(82) > 2) ||
                    uv_red.iter().zip([107, 219, 107, 219]).any(|(c, expected)| c.abs_diff(expected) > 2)
                {
                    return Err(NvError::FirmwareBad("GB202 SM120 NV12 readback mismatch"));
                }
            }

            // Step 2: 0xcab5 VRAM-to-VRAM pitch NV12 -> KIND=0x6 block-linear NV12 (BL_8 Y + BL_16 UV).
            let t_ce = tx.monotonic_ns();
            let mut ce_pb = PushBuf::new();
            ce_pb.set_object(SUBCH_COPY, BLACKWELL_DMA_COPY_B);
            nv12::tile_planes(&mut ce_pb, plan.surface, [va_pitch_nv12, va_pitch_uv], va_nv_input);
            ce.submit_and_wait(tx, rm, pinned, &mut ce_pb)?;
            let tile_us = tx.monotonic_ns().saturating_sub(t_ce) / 1_000;

            // Step 3: 0xcfb7 hardware H.264 Level 5.2 encode!
            let (pkt, enc_us, _) = nv.submit_frame(tx, rm, pinned, &mut session, kind, label, log)?;
            stream.extend_from_slice(&pkt);
            if let Some(log) = log {
                log(&format!(
                    "[nv-gr] Stage D pic={frame_idx} ({label}) 3d={draw_us}us bgra2nv12={csc_us}us tile_bl={tile_us}us nvenc={enc_us}us pkt={}B",
                    pkt.len()
                ));
            }
        }

        if let Some(log) = log {
            log(&format!(
                "[nv-gr] Stage D PASS: 2-frame 3440x1440 3D->SM120->CE->NVENC stream={}B crc32={:#010x}",
                stream.len(), crc32(&stream)
            ));
            let dump_len = stream.len().min(MAX_B64_DUMP_BYTES);
            let b64 = encode_base64(&stream[..dump_len]);
            for chunk in b64.as_bytes().chunks(120) {
                if let Ok(line) = core::str::from_utf8(chunk) {
                    log(&format!("[nv-gr-h264] {line}"));
                }
            }
            log(&format!("[nv-gr-h264] END dumped={dump_len}/{}", stream.len()));
        }

        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_nv_sass::isa::{disasm, Opc};

    #[test]
    fn textured_quad_draw_compiles_cleanly_to_sm120_sph_v4() {
        let draw = compile_textured_quad_draw().unwrap();
        let vs_img = draw.vertex.image();
        let ps_img = draw.fragment.image();
        assert!(vs_img.len() > 128 && ps_img.len() > 128);
        assert_eq!(draw.vertex.sph.words[0] & 0x1f_ffff, 1 | (4 << 5) | (1 << 10) | (1 << 17));
        assert_eq!(draw.fragment.sph.words[0] & 0x1f_ffff, 2 | (4 << 5) | (5 << 10) | (1 << 14) | (1 << 17));
        let vs_ops: Vec<Opc> = draw.vertex.words.iter().enumerate()
            .map(|(k, w)| disasm::decode(*w, 16 * k as u32).unwrap().inst.opc).collect();
        let ps_ops: Vec<Opc> = draw.fragment.words.iter().enumerate()
            .map(|(k, w)| disasm::decode(*w, 16 * k as u32).unwrap().inst.opc).collect();
        assert!(vs_ops.iter().any(|o| matches!(o, Opc::Ald { .. })), "VS must read vertex stream");
        let ast_pos = vs_ops.iter().position(|o| matches!(o, Opc::Ast { offset: 0x70, .. }))
            .expect("VS must store Position");
        let exit_pos = vs_ops.iter().position(|o| matches!(o, Opc::Exit))
            .expect("VS must end with EXIT");
        assert!(ast_pos < exit_pos, "VS AST must execute before EXIT");
        assert!(ps_ops.iter().any(|o| matches!(o, Opc::Ipa { offset: 0x80, .. })), "PS must interpolate UV");
        assert!(ps_ops.iter().any(|o| matches!(o, Opc::Tex { .. })), "PS must sample texture");
    }
}
