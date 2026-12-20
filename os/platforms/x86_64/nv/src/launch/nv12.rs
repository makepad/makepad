//! SM120 BGRA8 to NV12. Desktop capture samples the completed block-linear front
//! through a TIC and COPY4 tiles the two output planes. The pitch-input kernels
//! also support linear buffers in the isolated conversion and encoder trials.
//! The caller owns the display and encode lifetimes. No encoder commands are issued here.
#![forbid(unsafe_code)]

use super::{compile, layout_params, wm_guard, CompiledSass, ComputeLayout, Kb, NvKernel};
use crate::ce::{self, BlockLinearCopy};
use crate::nvenc::Nv12VramSurface;
use crate::nvenc_gb202::{Mapping, Nv12Layout, GOB_HEIGHT_LOG2};
use crate::pushbuf::{PushBuf, SUBCH_COMPUTE};
use crate::qmd_gb202::{self, Gb202QmdV5};
use crate::surface::{Surface3d, SurfaceFormat, SurfaceLayout, GOB_HEIGHT, GOB_WIDTH_BYTES, PITCH_TARGET_ALIGN};
use crate::tic::{self, Tic, Tsc, TscAddress, TscFilter, TIC_BYTES};
use crate::{GpuPtr, NvDevice, NvError, NvTransport};
use makepad_os_nv_sass::isa::{ICmp, Inst, MemWidth, Opc, Round, ShfKind, SpecialReg, Src, TexDim, TexLod};
use makepad_os_nv_sass::mir::{MNode, MirFunc, VRef};
use makepad_os_nv_sass::{compile_mir, isa_for, CompileOptions, QmdKernelDesc};
use makepad_shader::shader_ir::*;
use std::collections::VecDeque;

const GROUP: [u32; 3] = [16, 8, 1];

const Y_WEIGHTS: [i32; 3] = [47, 157, 16];
const U_WEIGHTS: [i32; 3] = [-26, -87, 112];
const V_WEIGHTS: [i32; 3] = [112, -102, -10];

// Compute texture instructions use the same SM120 MIR as draw programs.
// Each thread owns two adjacent pixels in each of two rows, so even widths
// that leave a half word at the right edge need no read-modify-write.
#[derive(Default)]
struct Conversion(MirFunc);

impl Conversion {
    fn emit(&mut self, opc: Opc, a: Option<VRef>, b: Src<VRef>, c: Option<VRef>) -> VRef {
        let d = VRef { v: self.0.vreg(opc.widths().d), c: 0 };
        self.0.body.push(MNode::Inst(Inst { d: Some(d), a, b, c, ..Inst::new(opc) }));
        d
    }

    fn pair(&mut self, u: VRef, v: VRef) -> VRef {
        let pair = self.0.vreg(2);
        for (c, src) in [(0, u), (1, v)] {
            self.0.body.push(MNode::Inst(Inst {
                d: Some(VRef { v: pair, c }), b: Src::Reg(src), ..Inst::new(Opc::Mov)
            }));
        }
        VRef { v: pair, c: 0 }
    }

    fn axis(&mut self, cta: SpecialReg, tid: SpecialReg, size: u32, limit: VRef) -> VRef {
        let group = self.emit(Opc::S2R(cta), None, Src::Zero, None);
        let lane = self.emit(Opc::S2R(tid), None, Src::Zero, None);
        let index = self.emit(Opc::IMad { signed: false }, Some(group), Src::Imm(size), Some(lane));
        self.0.body.push(MNode::IfCmp {
            a: index, b: Src::Reg(limit), cmp: ICmp::Ge, signed: false,
            then_: vec![MNode::Return], else_: Vec::new(),
        });
        index
    }

    fn centers(&mut self, index: VRef, inv: VRef) -> [VRef; 2] {
        let f = self.emit(Opc::I2F { signed: false }, None, Src::Reg(index), None);
        [0.5f32, 1.5].map(|offset| {
            let bias = self.emit(Opc::Mov, None, Src::Imm(offset.to_bits()), None);
            let center = self.emit(Opc::FFma { neg: false }, Some(f), Src::Imm(2.0f32.to_bits()), Some(bias));
            self.emit(Opc::FMul { rz: false }, Some(center), Src::Reg(inv), None)
        })
    }

    fn rgb(&mut self, handle: VRef, u: VRef, v: VRef) -> [VRef; 3] {
        let uv = self.pair(u, v);
        let tex = self.emit(Opc::Tex { dim: TexDim::D2, lod: TexLod::Zero, shadow: false }, Some(uv), Src::Reg(handle), None);
        [0, 1, 2].map(|c| {
            let byte = self.emit(Opc::FMul { rz: false }, Some(VRef { c, ..tex }), Src::Imm(255.0f32.to_bits()), None);
            self.emit(Opc::F2I { signed: false, rnd: Round::Rn }, None, Src::Reg(byte), None)
        })
    }

    fn component(&mut self, rgb: [VRef; 3], factors: [i32; 3], bias: u32, shift: u32) -> VRef {
        let round = (bias << shift) + (1 << (shift - 1));
        let mut sum = self.emit(Opc::Mov, None, Src::Imm(round), None);
        for (channel, weight) in rgb.into_iter().zip(factors) {
            sum = self.emit(Opc::IMad { signed: true }, Some(channel), Src::Imm(weight as u32), Some(sum));
        }
        self.emit(Opc::Shf(ShfKind::RightU32), None, Src::Imm(shift), Some(sum))
    }

    fn store(&mut self, plane: VRef, pitch: VRef, x: VRef, row: VRef, lo: VRef, hi: VRef) {
        let col = self.emit(Opc::IMad { signed: false }, Some(x), Src::Imm(2), None);
        let index = self.emit(Opc::IMad { signed: false }, Some(row), Src::Reg(pitch), Some(col));
        let addr = self.emit(Opc::IMadWide { signed: false }, Some(index), Src::Imm(1), Some(plane));
        let data = self.emit(Opc::IMad { signed: false }, Some(hi), Src::Imm(256), Some(lo));
        self.0.body.push(MNode::Inst(Inst {
            a: Some(addr), b: Src::Reg(data), ..Inst::new(Opc::Stg { width: MemWidth::U16, offset: 0 })
        }));
    }
}

pub(crate) fn bgra_blocklinear_to_nv12_sass() -> Result<(CompiledSass, ComputeLayout), NvError> {
    let mut args = Kb::new();
    args.storage("luma", true, TY_U32);
    args.storage("chroma", true, TY_U32);
    for name in ["cols", "rows", "pitch", "bgra_handle"] { args.uniform(name, TY_U32); }
    for name in ["inv_w", "inv_h"] { args.uniform(name, TY_F32); }
    let (_, _, layout) = args.finish(Vec::new(), GROUP)?;
    let opts = CompileOptions::default();
    let isa = isa_for(opts.arch).map_err(NvError::SassCompile)?;
    let mut k = Conversion::default();
    k.0.body.push(MNode::Inst(Inst::new(Opc::LdcuDesc { offset: isa.mem_desc_cbank_offset() })));
    let mut load = |name| -> Result<VRef, NvError> {
        let slot = layout.slot(super::id(name)).ok_or(NvError::InvalidArg("missing NV12 parameter"))?;
        let offset = isa.param_cbank_offset() + slot.offset as u16;
        Ok(k.emit(Opc::Ldc { offset, wide: slot.size == 8 }, None, Src::Zero, None))
    };
    let (luma, chroma, pitch) = (load("luma")?, load("chroma")?, load("pitch")?);
    let (cols, rows, inv_w, inv_h, handle) = (load("cols")?, load("rows")?, load("inv_w")?, load("inv_h")?, load("bgra_handle")?);
    let x = k.axis(SpecialReg::CtaIdX, SpecialReg::TidX, GROUP[0], cols);
    let y = k.axis(SpecialReg::CtaIdY, SpecialReg::TidY, GROUP[1], rows);
    let u = k.centers(x, inv_w);
    let v = k.centers(y, inv_h);
    let mut sums = [None; 3];
    for (dy, v) in v.into_iter().enumerate() {
        let [lo, hi] = u.map(|u| {
            let rgb = k.rgb(handle, u, v);
            for (sum, c) in sums.iter_mut().zip(rgb) {
                *sum = Some(match *sum {
                    None => c,
                    Some(acc) => k.emit(Opc::IAdd3, Some(acc), Src::Reg(c), None),
                });
            }
            k.component(rgb, Y_WEIGHTS, 16, 8)
        });
        let row = k.emit(Opc::IAdd3, Some(y), Src::Imm(dy as u32), Some(y));
        k.store(luma, pitch, x, row, lo, hi);
    }
    let rgb = sums.map(Option::unwrap);
    let cb = k.component(rgb, U_WEIGHTS, 128, 10);
    let floor = k.emit(Opc::Mov, None, Src::Imm(16), None);
    let cb = k.emit(Opc::IMnmx { signed: false, max: true }, Some(cb), Src::Reg(floor), None);
    let cr = k.component(rgb, V_WEIGHTS, 128, 10);
    k.store(chroma, pitch, x, y, cb, cr);
    let sass = compile_mir(k.0, &layout, opts).map_err(NvError::SassCompile)?;
    Ok((sass, layout))
}

// One TIC and one TSC follow the constant bank, protected by the same slot's
// completion fence. See gb202-compute-3d §2.1, NVCEC0 texture methods.
pub(crate) fn prepare_conversion(
    pb: &mut PushBuf, bank: u64, desc: &QmdKernelDesc, layout: &ComputeLayout,
    src: &Surface3d, surface: Nv12Layout, [luma, chroma]: [u64; 2],
) -> Result<([u32; 3], Vec<u8>), NvError> {
    let [w, h] = surface.dimensions();
    if [src.w, src.h] != [w, h] || src.format != SurfaceFormat::Bgra8 ||
        !matches!(src.layout, SurfaceLayout::BlockLinear { .. }) || (luma | chroma) % 2 != 0
    {
        return Err(NvError::InvalidArg("invalid block-linear BGRA8 conversion dimensions or stride"));
    }
    let (cols, rows) = (w / 2, h / 2);
    let grid = [cols.div_ceil(GROUP[0]), rows.div_ceil(GROUP[1]), 1];
    let params = layout_params(layout, &[
        ("luma", luma), ("chroma", chroma), ("cols", cols.into()), ("rows", rows.into()),
        ("pitch", surface.pitch().into()), ("bgra_handle", tic::handle(0, 0).into()),
        ("inv_w", (1.0 / w as f32).to_bits().into()), ("inv_h", (1.0 / h as f32).to_bits().into()),
    ])?;
    let mut cbuf = super::build_cbuf0(desc, grid, &params)?;
    cbuf.resize(cbuf.len().next_multiple_of(TIC_BYTES), 0);
    let header = bank + cbuf.len() as u64;
    let sampler = header + TIC_BYTES as u64;
    cbuf.extend_from_slice(&tic::entry_bytes(&Tic::from_surface(src).encode()?));
    cbuf.extend_from_slice(&tic::entry_bytes(&Tsc::new(TscFilter::Point, TscAddress::ClampToEdge).encode()));
    pb.inc(SUBCH_COMPUTE, 0x07ac, &[1]); // SET_TEXTURE_HEADER_VERSION
    pb.inc(SUBCH_COMPUTE, 0x1574, &[(header >> 32) as u32, header as u32, 0]);
    pb.inc(SUBCH_COMPUTE, 0x0244, &[0]); // INVALIDATE_TEXTURE_HEADER_CACHE_NO_WFI
    pb.inc(SUBCH_COMPUTE, 0x155c, &[(sampler >> 32) as u32, sampler as u32, 0]);
    pb.inc(SUBCH_COMPUTE, 0x1424, &[0]); // INVALIDATE_SAMPLER_CACHE_NO_WFI
    Ok((grid, cbuf))
}

pub(crate) fn encode_conversion_dispatch(
    pb: &mut PushBuf, qmd_va: GpuPtr, program: GpuPtr, desc: &QmdKernelDesc, grid: [u32; 3], bank: GpuPtr,
) -> Result<[u8; qmd_gb202::QMD_BYTES], NvError> {
    let mut qmd = Gb202QmdV5::from_desc_sm120(program, desc, grid, bank, desc.cbuf0_size, None)?;
    qmd.set(qmd_gb202::INVALIDATE_TEXTURE_DATA_CACHE, 1)?;
    crate::gb202_runtime::encode_graph_qmd(pb, qmd_va, qmd)
}

/// COPY4 uses BL_8 for Y and BL_16 for interleaved UV. Copy the active
/// rectangle only, leaving the coded plane's alignment padding untouched.
pub(crate) fn tile_planes(pb: &mut PushBuf, surface: Nv12Layout, [luma, uv]: [u64; 2], input: u64) {
    let [width, height] = surface.dimensions();
    let pitch = surface.pitch();
    for (src, dst, lines, block) in [
        (luma, input, height, ce::CAB5_BLOCK_2GOBS_BL8),
        (uv, input + surface.uv_offset() as u64, height / 2, ce::CAB5_BLOCK_2GOBS_BL16),
    ] {
        ce::ce_copy_pitch_to_bl(pb, BlockLinearCopy {
            pitch_va: src, pitch_stride: pitch, bl_va: dst, bl_pitch: pitch,
            bl_height_aligned: lines.next_multiple_of(GOB_HEIGHT << GOB_HEIGHT_LOG2), bl_block_size: block,
            width_bytes: width, height_lines: lines, origin_y: 0,
        });
    }
}

fn immediate(k: &mut Kb, op: BinOp, value: ExprId, n: u32) -> ExprId {
    let c = k.u(n);
    k.bin(op, value, c)
}

// BT.709 limited range, with chroma averaged before rounding. Bias before
// subtracting so even the most negative chroma term needs no signed shifts.
fn component(k: &mut Kb, rgb: [LocalId; 3], factors: [i32; 3], bias: u32, shift: u32) -> ExprId {
    let mut sum = k.u((bias << shift) + (1 << (shift - 1)));
    for (channel, weight) in rgb.into_iter().zip(factors) {
        let c = k.get(channel);
        let term = immediate(k, BinOp::Mul, c, weight.unsigned_abs());
        sum = k.bin(if weight < 0 { BinOp::Sub } else { BinOp::Add }, sum, term);
    }
    immediate(k, BinOp::Shr, sum, shift)
}

fn pack(k: &mut Kb, bytes: [ExprId; 4]) -> ExprId {
    let mut word = bytes[0];
    for i in 1..4 {
        let part = immediate(k, BinOp::Shl, bytes[i], i as u32 * 8);
        word = k.bin(BinOp::BitOr, word, part);
    }
    word
}

// Emit the eight loads and BT.709 arithmetic only inside the active rectangle.
fn convert_quad(
    k: &mut Kb, inner: &mut Vec<Stmt>, src: GlobalId, src_pitch: GlobalId, x: LocalId, y: LocalId,
) -> [[ExprId; 4]; 3] {
    let src_rows = [0, 1].map(|dy| {
        let (xv, yv, stride) = (k.get(x), k.get(y), k.g(src_pitch));
        let col = immediate(k, BinOp::Shl, xv, 2);
        let row = immediate(k, BinOp::Shl, yv, 1);
        let row = immediate(k, BinOp::Add, row, dy);
        let base = k.bin(BinOp::Mul, row, stride);
        let start = k.local("src_row", TY_U32);
        inner.push(Stmt::Local(start, k.bin(BinOp::Add, base, col)));
        start
    });
    let mut ys = [[NO_EXPR; 4]; 2];
    let mut uv = [NO_EXPR; 4];
    for pair in 0..2 {
        let mut sums = [k.u(0), k.u(0), k.u(0)];
        for dy in 0..2 {
            for dx in pair * 2..pair * 2 + 2 {
                let base = k.get(src_rows[dy]);
                let index = immediate(k, BinOp::Add, base, dx as u32);
                let pixel = k.local("bgra_pixel", TY_U32);
                inner.push(Stmt::Local(pixel, k.index(src, TY_U32, index)));
                let rgb = [16, 8, 0].map(|shift| {
                    let value = k.get(pixel);
                    let byte = immediate(k, BinOp::Shr, value, shift);
                    let channel = k.local("channel", TY_U32);
                    inner.push(Stmt::Local(channel, immediate(k, BinOp::BitAnd, byte, 255)));
                    channel
                });
                ys[dy][dx] = component(k, rgb, Y_WEIGHTS, 16, 8);
                for i in 0..3 {
                    let c = k.get(rgb[i]);
                    sums[i] = k.bin(BinOp::Add, sums[i], c);
                }
            }
        }
        let rgb = sums.map(|sum| {
            let total = k.local("total", TY_U32);
            inner.push(Stmt::Local(total, sum));
            total
        });
        let u = component(k, rgb, U_WEIGHTS, 128, 10);
        // Saturated yellow rounds down to 15 with these fixed-point coefficients.
        let floor = k.u(16);
        uv[pair * 2] = k.f.expr(ExprKind::Builtin(Builtin::Max, vec![u, floor]), TY_U32);
        uv[pair * 2 + 1] = component(k, rgb, V_WEIGHTS, 128, 10);
    }
    [ys[0], ys[1], uv]
}

/// One thread reads 4 by 2 pixels and owns three aligned words: two luma rows
/// and two interleaved CbCr pairs. No atomics or read-modify-write at row edges.
pub fn bgra_to_nv12_sass() -> Result<(CompiledSass, ComputeLayout), NvError> {
    let mut k = Kb::new();
    let (src, _) = k.storage("bgra", false, TY_U32);
    let (luma, _) = k.storage("luma", true, TY_U32);
    let (chroma, _) = k.storage("chroma", true, TY_U32);
    let [cols, rows, src_pitch, y_pitch, uv_pitch] =
        ["cols", "rows", "src_words", "y_words", "uv_words"].map(|n| k.uniform(n, TY_U32));
    let (x, y) = (k.local("x", TY_U32), k.local("y", TY_U32));
    let mut body = vec![
        Stmt::Local(x, k.axis(Builtin::GlobalId, 0)),
        Stmt::Local(y, k.axis(Builtin::GlobalId, 1)),
    ];
    let mut inner = Vec::new();
    let [y0, y1, uv] = convert_quad(&mut k, &mut inner, src, src_pitch, x, y);
    for (plane, pitch, scale, dy, bytes) in [
        (luma, y_pitch, 2, 0, y0), (luma, y_pitch, 2, 1, y1), (chroma, uv_pitch, 1, 0, uv),
    ] {
        let (xv, yv, stride) = (k.get(x), k.get(y), k.g(pitch));
        let row = immediate(&mut k, BinOp::Mul, yv, scale);
        let row = immediate(&mut k, BinOp::Add, row, dy);
        let base = k.bin(BinOp::Mul, row, stride);
        let at = k.bin(BinOp::Add, base, xv);
        inner.push(Stmt::Assign(k.index(plane, TY_U32, at), pack(&mut k, bytes)));
    }
    body.push(wm_guard(&mut k, x, y, cols, rows, inner));
    compile(k.finish(body, GROUP)?)
}

// The bit positions below depend on the exact GB202 input geometry.
const _: () = assert!(GOB_WIDTH_BYTES == 64 && GOB_HEIGHT == 8 && GOB_HEIGHT_LOG2 == 1);

// Two GOBs per block, 256 words. BL_8 uses two words per strip row,
// BL_16 four. Keep the low column bits below the three intra-GOB row bits.
fn blocklinear_word(k: &mut Kb, x: LocalId, row: LocalId, blocks_per_row: GlobalId, strip_log2: u32) -> ExprId {
    let (xv, yr, stride) = (k.get(x), k.get(row), k.g(blocks_per_row));
    let block_x = immediate(k, BinOp::Shr, xv, 4);
    let block_y = immediate(k, BinOp::Shr, yr, 4);
    let base = k.bin(BinOp::Mul, block_y, stride);
    let block = k.bin(BinOp::Add, base, block_x);
    let mut word = immediate(k, BinOp::Shl, block, 8);
    let low = (1 << strip_log2) - 1;
    for (coord, mask, shift) in [
        (row, 8, 4), (x, 15 ^ low, 3), (row, 7, strip_log2), (x, low, 0),
    ] {
        let value = k.get(coord);
        let bits = immediate(k, BinOp::BitAnd, value, mask);
        let field = immediate(k, BinOp::Shl, bits, shift);
        word = k.bin(BinOp::BitOr, word, field);
    }
    word
}

/// One dispatch fills the entire GB202 NV12 allocation, including the right
/// margin and each plane's independently padded final block row.
pub fn bgra_to_nv12_blocklinear_sass() -> Result<(CompiledSass, ComputeLayout), NvError> {
    let mut k = Kb::new();
    let (src, _) = k.storage("bgra", false, TY_U32);
    let (luma, _) = k.storage("luma", true, TY_U32);
    let (chroma, _) = k.storage("chroma", true, TY_U32);
    let [cols, active_uv_rows, pitch_cols, blocks_per_row, src_pitch, luma_rows, chroma_rows] = [
        "cols", "active_uv_rows", "pitch_cols", "blocks_per_row", "src_words",
        "luma_padded_rows", "chroma_padded_rows",
    ].map(|n| k.uniform(n, TY_U32));
    let (x, y) = (k.local("x", TY_U32), k.local("y", TY_U32));
    let mut body = vec![
        Stmt::Local(x, k.axis(Builtin::GlobalId, 0)),
        Stmt::Local(y, k.axis(Builtin::GlobalId, 1)),
    ];
    let mut inner = Vec::new();
    let words = ["y0", "y1", "uv"].map(|name| {
        let word = k.local(name, TY_U32);
        inner.push(Stmt::Local(word, k.u(0)));
        word
    });
    let mut active = Vec::new();
    let bytes = convert_quad(&mut k, &mut active, src, src_pitch, x, y);
    for (word, bytes) in words.into_iter().zip(bytes) {
        active.push(Stmt::Assign(k.get(word), pack(&mut k, bytes)));
    }
    inner.push(wm_guard(&mut k, x, y, cols, active_uv_rows, active));

    // Chroma can extend past the last pair of padded luma rows. In that
    // region an extra luma store would overwrite the start of chroma.
    let row = k.local("luma_row", TY_U32);
    let yv = k.get(y);
    inner.push(Stmt::Local(row, immediate(&mut k, BinOp::Shl, yv, 1)));
    let (yr, limit) = (k.get(row), k.g(luma_rows));
    let in_luma = k.bin(BinOp::Lt, yr, limit);
    let at = k.local("luma_word", TY_U32);
    let even = blocklinear_word(&mut k, x, row, blocks_per_row, 1);
    // In a BL_8 strip the odd row of a pair starts two words later.
    let (first, paired) = (k.get(at), k.get(at));
    let second = immediate(&mut k, BinOp::BitOr, paired, 2);
    inner.push(Stmt::If(in_luma, vec![
        Stmt::Local(at, even),
        Stmt::Assign(k.index(luma, TY_U32, first), k.get(words[0])),
        Stmt::Assign(k.index(luma, TY_U32, second), k.get(words[1])),
    ], Vec::new()));
    let (yv, limit) = (k.get(y), k.g(chroma_rows));
    let in_chroma = k.bin(BinOp::Lt, yv, limit);
    let uv = blocklinear_word(&mut k, x, y, blocks_per_row, 2);
    inner.push(Stmt::If(in_chroma, vec![
        Stmt::Assign(k.index(chroma, TY_U32, uv), k.get(words[2])),
    ], Vec::new()));
    let (xv, limit) = (k.get(x), k.g(pitch_cols));
    let in_pitch = k.bin(BinOp::Lt, xv, limit);
    body.push(Stmt::If(in_pitch, inner, Vec::new()));
    compile(k.finish(body, GROUP)?)
}

/// A capture owns a read hold on a completed front and exclusive use of an
/// offscreen output allocation. Sizes are bytes available from each base.
/// The UV plane lies in the same allocation as Y, with an optional gap.
pub trait Capture {
    fn source(&self) -> (Surface3d, u64);
    fn destination(&self) -> (Nv12VramSurface, u64);
    /// Keep both allocations unavailable until shutdown if the submission
    /// owner goes away before the device has reported completion.
    fn quarantine(self);
}

fn parameters(layout: &ComputeLayout, capture: &impl Capture) -> Result<([u32; 3], Vec<u8>), NvError> {
    let (src, src_len) = capture.source();
    let (dst, dst_len) = capture.destination();
    let (w, h) = (src.w, src.h);
    if src.format != SurfaceFormat::Bgra8 || src.layout != SurfaceLayout::Pitch ||
        (dst.width, dst.height) != (w, h) || w == 0 || h == 0 || w % 4 != 0 || h % 2 != 0 ||
        src.pitch / 4 < w || dst.y_pitch < w || dst.uv_pitch < w ||
        [src.pitch, dst.y_pitch, dst.uv_pitch].iter().any(|pitch| pitch % 4 != 0) ||
        [src.ptr, dst.y_va, dst.uv_va].iter().any(|ptr| ptr.0 == 0 || ptr.0 % 4 != 0)
    {
        return Err(NvError::InvalidArg("invalid pitched BGRA8 to NV12 geometry"));
    }
    let y_len = u64::from(dst.y_pitch) * u64::from(h);
    let uv_len = u64::from(dst.uv_pitch) * u64::from(h / 2);
    let invalid = NvError::InvalidArg("BGRA8 to NV12 surface out of bounds or overlapping");
    let src_end = src.ptr.0.checked_add(src.byte_len()).ok_or_else(|| invalid.clone())?;
    let y_end = dst.y_va.0.checked_add(y_len).ok_or_else(|| invalid.clone())?;
    let uv_end = dst.uv_va.0.checked_add(uv_len).ok_or_else(|| invalid.clone())?;
    if src.byte_len() > src_len || y_end > dst.uv_va.0 || uv_end - dst.y_va.0 > dst_len ||
        src.ptr.0 < uv_end && dst.y_va.0 < src_end ||
        [src.byte_len(), y_len, uv_len].iter().any(|n| n / 4 > u64::from(u32::MAX))
    {
        return Err(invalid);
    }
    let (cols, rows) = (w / 4, h / 2);
    let params = layout_params(layout, &[
        ("bgra", src.ptr.0), ("luma", dst.y_va.0), ("chroma", dst.uv_va.0),
        ("cols", cols.into()), ("rows", rows.into()), ("src_words", (src.pitch / 4).into()),
        ("y_words", (dst.y_pitch / 4).into()), ("uv_words", (dst.uv_pitch / 4).into()),
    ])?;
    Ok(([cols.div_ceil(GROUP[0]), rows.div_ceil(GROUP[1]), 1], params))
}

/// Contiguous Y and UV in one CFB7 input mapping. Keep the allocation
/// alive from compute submission through the encoder's own release.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockLinearNv12Surface {
    base_va: GpuPtr,
    layout: Nv12Layout,
}

impl BlockLinearNv12Surface {
    pub fn new(base_va: GpuPtr, layout: Nv12Layout) -> Result<Self, NvError> {
        if base_va.0 == 0 || base_va.0 % 256 != 0 || base_va.0.checked_add(layout.bytes() as u64).is_none() {
            return Err(NvError::InvalidArg("invalid block-linear NV12 mapping"));
        }
        Ok(Self { base_va, layout })
    }

    pub fn layout(self) -> Nv12Layout { self.layout }
    pub fn y_va(self) -> GpuPtr { self.base_va }
    pub fn uv_va(self) -> GpuPtr { GpuPtr(self.base_va.0 + self.layout.uv_offset() as u64) }
    pub fn bytes(self) -> usize { self.layout.bytes() }

    pub fn mapping(self) -> Mapping {
        Mapping { va: self.base_va, bytes: self.bytes() }
    }
}

/// Holds a completed pitch-layout front for reading and a block-linear
/// destination exclusively. Lengths are available bytes from each base.
/// The source address and stride follow Surface3d's 128-byte alignment.
pub trait BlockLinearCapture {
    fn source(&self) -> (Surface3d, u64);
    fn destination(&self) -> (BlockLinearNv12Surface, u64);
    /// Keep both holds unavailable until shutdown on lost completion.
    fn quarantine(self);
}

fn blocklinear_parameters(layout: &ComputeLayout, capture: &impl BlockLinearCapture) -> Result<([u32; 3], Vec<u8>), NvError> {
    let (src, src_len) = capture.source();
    let (dst, dst_len) = capture.destination();
    let (w, h) = (src.w, src.h);
    let surface = Nv12Layout::new(w, h)?;
    if src.format != SurfaceFormat::Bgra8 || src.layout != SurfaceLayout::Pitch ||
        src.ptr.0 == 0 || src.ptr.0 % u64::from(PITCH_TARGET_ALIGN) != 0 ||
        src.pitch % PITCH_TARGET_ALIGN != 0 || src.pitch / 4 < w || w % 4 != 0 ||
        dst.layout() != surface
    {
        return Err(NvError::InvalidArg("invalid BGRA8 to block-linear NV12 geometry"));
    }
    let invalid = NvError::InvalidArg("block-linear NV12 capture out of bounds or overlapping");
    let src_end = src.ptr.0.checked_add(src.byte_len()).ok_or_else(|| invalid.clone())?;
    let dst_end = dst.y_va().0 + dst.bytes() as u64; // checked at construction
    if src.byte_len() > src_len || dst.bytes() as u64 > dst_len ||
        src.ptr.0 < dst_end && dst.y_va().0 < src_end ||
        src.byte_len() / 4 > u64::from(u32::MAX)
    {
        return Err(invalid);
    }

    let pitch_cols = surface.pitch() / 4;
    let luma_rows = surface.uv_offset() as u32 / surface.pitch();
    let chroma_rows = (surface.bytes() - surface.uv_offset()) as u32 / surface.pitch();
    let rows = (luma_rows / 2).max(chroma_rows);
    let params = layout_params(layout, &[
        ("bgra", src.ptr.0), ("luma", dst.y_va().0), ("chroma", dst.uv_va().0),
        ("cols", (w / 4).into()), ("active_uv_rows", (h / 2).into()), ("pitch_cols", pitch_cols.into()),
        ("blocks_per_row", (surface.pitch() / GOB_WIDTH_BYTES).into()), ("src_words", (src.pitch / 4).into()),
        ("luma_padded_rows", luma_rows.into()), ("chroma_padded_rows", chroma_rows.into()),
    ])?;
    Ok(([pitch_cols.div_ceil(GROUP[0]), rows.div_ceil(GROUP[1]), 1], params))
}

// Both kernels use the same channel-zero submission and retirement rules.
struct ConversionQueue<C> {
    kernel: Option<NvKernel>,
    layout: ComputeLayout,
    pending: VecDeque<(u64, C)>,
}

impl<C> ConversionQueue<C> {
    fn new<T: NvTransport>(dev: &mut NvDevice<'_, T>, (sass, layout): (CompiledSass, ComputeLayout)) -> Result<Self, NvError> {
        let kernel = dev.upload_sass(&sass)?;
        Ok(Self { kernel: Some(kernel), layout, pending: VecDeque::new() })
    }

    fn quarantine(&mut self, quarantine: impl Fn(C)) {
        for (_, capture) in self.pending.drain(..) { quarantine(capture); }
    }

    fn submit<T: NvTransport>(
        &mut self, dev: &mut NvDevice<'_, T>, capture: C,
        parameters: impl FnOnce(&ComputeLayout, &C) -> Result<([u32; 3], Vec<u8>), NvError>,
    ) -> Result<u64, (NvError, C)> {
        let Some(kernel) = &self.kernel else { return Err((NvError::NoDevice, capture)) };
        self.pending.reserve(1);
        let result = parameters(&self.layout, &capture)
            .and_then(|(grid, params)| dev.launch_kernel(kernel, grid, &params));
        match result {
            Ok(fence) => {
                self.pending.push_back((fence, capture));
                Ok(fence)
            }
            Err(error) => Err((error, capture)),
        }
    }

    fn retire<T: NvTransport>(&mut self, dev: &NvDevice<'_, T>) -> Option<C> {
        let (fence, _) = self.pending.front()?;
        if dev.completed_fence() < *fence { return None; }
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        self.pending.pop_front().map(|(_, capture)| capture)
    }

    fn close<T: NvTransport>(&mut self, dev: &mut NvDevice<'_, T>) -> Result<(), NvError> {
        if !self.pending.is_empty() {
            return Err(NvError::InvalidArg("NV12 captures still in flight"));
        }
        if let Some(kernel) = self.kernel.take() { dev.free_kernel(kernel)?; }
        Ok(())
    }
}

/// A channel-zero converter. Keep one per device, on the submission owner.
/// The caller's surface pool supplies the available captures and backpressure.
#[must_use = "retire all captures and close the converter before releasing the device"]
pub struct Converter<C: Capture> {
    queue: ConversionQueue<C>,
}

impl<C: Capture> Drop for Converter<C> {
    fn drop(&mut self) { self.queue.quarantine(C::quarantine); }
}

impl<C: Capture> Converter<C> {
    pub fn new<T: NvTransport>(dev: &mut NvDevice<'_, T>) -> Result<Self, NvError> {
        Ok(Self { queue: ConversionQueue::new(dev, bgra_to_nv12_sass()?)? })
    }

    /// Return the capture on refusal. On success both holds travel with the fence.
    pub fn submit<T: NvTransport>(&mut self, dev: &mut NvDevice<'_, T>, capture: C) -> Result<u64, (NvError, C)> {
        self.queue.submit(dev, capture, parameters)
    }

    /// Only completion transfers ownership back. A timeout releases nothing.
    /// Hand off the destination to the encoder until its own completion.
    pub fn retire<T: NvTransport>(&mut self, dev: &NvDevice<'_, T>) -> Option<C> {
        self.queue.retire(dev)
    }

    pub fn close<T: NvTransport>(&mut self, dev: &mut NvDevice<'_, T>) -> Result<(), NvError> {
        self.queue.close(dev)
    }
}

/// A channel-zero converter for GB202 CFB7 input surfaces.
#[must_use = "retire all captures and close the converter before releasing the device"]
pub struct BlockLinearConverter<C: BlockLinearCapture> {
    queue: ConversionQueue<C>,
}

impl<C: BlockLinearCapture> Drop for BlockLinearConverter<C> {
    fn drop(&mut self) { self.queue.quarantine(C::quarantine); }
}

impl<C: BlockLinearCapture> BlockLinearConverter<C> {
    pub fn new<T: NvTransport>(dev: &mut NvDevice<'_, T>) -> Result<Self, NvError> {
        Ok(Self { queue: ConversionQueue::new(dev, bgra_to_nv12_blocklinear_sass()?)? })
    }

    /// Return both holds on refusal, otherwise retain them through completion.
    pub fn submit<T: NvTransport>(&mut self, dev: &mut NvDevice<'_, T>, capture: C) -> Result<u64, (NvError, C)> {
        self.queue.submit(dev, capture, blocklinear_parameters)
    }

    /// A retired destination can be handed directly to the CFB7 session.
    pub fn retire<T: NvTransport>(&mut self, dev: &NvDevice<'_, T>) -> Option<C> {
        self.queue.retire(dev)
    }

    pub fn close<T: NvTransport>(&mut self, dev: &mut NvDevice<'_, T>) -> Result<(), NvError> {
        self.queue.close(dev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nvenc::rgbx_to_nv12;
    use crate::{GpuPtr, NvConfig, SimNvTransport};

    #[derive(Debug)]
    struct Frame {
        src: Surface3d,
        src_len: u64,
        dst: Nv12VramSurface,
        dst_len: u64,
        quarantined: std::rc::Rc<std::cell::Cell<bool>>,
    }

    impl Capture for Frame {
        fn source(&self) -> (Surface3d, u64) { (self.src, self.src_len) }
        fn destination(&self) -> (Nv12VramSurface, u64) { (self.dst, self.dst_len) }
        fn quarantine(self) { self.quarantined.set(true); }
    }

    #[test]
    fn scanout_pitch_and_native_geometry_are_checked_before_launch() {
        let (_, layout) = bgra_to_nv12_sass().unwrap();
        let (w, h) = (3440, 1440);
        let mut src = Surface3d::color(GpuPtr(0x1000), w, h, SurfaceFormat::Bgra8).unwrap();
        src.pitch = 4096 * 4;
        let dst = Nv12VramSurface::from_vram_base(GpuPtr(0x2000000), w, h);
        let mut frame = Frame { src, src_len: src.byte_len(), dst, dst_len: Nv12VramSurface::layout_bytes(w, h).2, quarantined: Default::default() };
        assert_eq!(parameters(&layout, &frame).unwrap().0, [54, 90, 1]);
        frame.src_len -= 1;
        assert!(parameters(&layout, &frame).is_err());
        frame.src_len += 1;
        frame.dst_len = u64::from(dst.y_pitch) * 2160 - 1;
        assert!(parameters(&layout, &frame).is_err());
        frame.dst_len += 1;
        frame.dst.uv_va = dst.y_va;
        assert!(parameters(&layout, &frame).is_err());
        frame.dst = Nv12VramSurface::from_vram_base(src.ptr, w, h);
        assert!(parameters(&layout, &frame).is_err());
        frame.dst = dst;
        frame.src.ptr = GpuPtr(u64::MAX - 3);
        assert!(parameters(&layout, &frame).is_err());
        frame.src = src;
        frame.src.format = SurfaceFormat::Rgba8;
        assert!(parameters(&layout, &frame).is_err());
        frame.src = src;
        frame.src.pitch -= 1;
        assert!(parameters(&layout, &frame).is_err());
    }

    #[test]
    fn sm120_samples_native_bgra_blocks_for_nv12_and_preserves_padding() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let (sass, layout) = bgra_blocklinear_to_nv12_sass().unwrap();
        let kernel = dev.upload_sass(&sass).unwrap();
        let bank = dev.alloc_vram(4096, 4096).unwrap();
        let qmd = dev.alloc_vram(4096, 4096).unwrap();
        for (w, h) in [(68, 18), (22, 130)] {
            let bytes = Surface3d::blocklinear_bytes(w, h, SurfaceFormat::Bgra8);
            let va = dev.alloc_surface_vram(bytes, 4096).unwrap();
            let src = Surface3d::color_blocklinear(va, w, h, SurfaceFormat::Bgra8).unwrap();
            // Pad the CPU reference to full words. SM120 uses halfword stores.
            let ref_width = w.next_multiple_of(4);
            let mut pixels = vec![0; (ref_width * h) as usize];
            for y in 0..h {
                for x in 0..w {
                    let color = match x / 2 {
                        0 => 0x00ff_ff00, 1 => 0xffff_ffff, 2 => 0x2200_0000,
                        _ => (y * w + x).wrapping_mul(0x9e37_79b9),
                    };
                    pixels[(y * ref_width + x) as usize] = color;
                }
            }
            let input: Vec<_> = pixels.iter().flat_map(|x| x.to_le_bytes()).collect();
            let staging = dev.alloc_vram(input.len() as u64, 4096).unwrap();
            dev.dma_h2d(staging, &input).unwrap();
            let mut upload = PushBuf::new();
            ce::ce_copy_pitch_to_bl(&mut upload, BlockLinearCopy::image(&src, staging.0, ref_width * 4).unwrap());
            let fence = dev.submit(upload).unwrap();
            dev.wait_fence(fence, 1000).unwrap();
            dev.free_vram(staging).unwrap();
            let surface = Nv12Layout::new(w, h).unwrap();
            let pitch = surface.pitch();
            let len = pitch as usize * h as usize * 3 / 2;
            let out = dev.alloc_vram(len as u64, 4096).unwrap();
            let mut expected = vec![0xad; len];
            dev.dma_h2d(out, &expected).unwrap();
            rgbx_to_nv12(&pixels, ref_width, h, pitch, &mut expected).unwrap();
            for row in expected.chunks_exact_mut(pitch as usize) {
                row[w as usize..].fill(0xad);
            }
            let planes = [out.0, out.0 + u64::from(pitch * h)];
            let desc = &kernel.desc;
            let mut pb = PushBuf::new();
            for bad in [
                Surface3d::color(va, w, h, SurfaceFormat::Bgra8).unwrap(),
                Surface3d { h: h - 2, ..src },
                Surface3d { format: SurfaceFormat::Rgba8, ..src },
                Surface3d { pitch: src.pitch + 64, ..src },
            ] {
                assert!(prepare_conversion(&mut pb, bank.0, desc, &layout, &bad, surface, planes).is_err());
                assert!(pb.words.is_empty());
            }
            let (grid, cbuf) = prepare_conversion(&mut pb, bank.0, desc, &layout, &src, surface, planes).unwrap();
            let header_off = (desc.cbuf0_size as usize).next_multiple_of(TIC_BYTES);
            assert_eq!(cbuf.len(), header_off + TIC_BYTES + tic::TSC_BYTES);
            assert!(cbuf.len() <= 4096);
            let header = tic::entry_words(cbuf[header_off..header_off + TIC_BYTES].try_into().unwrap());
            assert_eq!(header[3] >> 28, 3);
            assert_eq!(Tic::decode(&header).unwrap(), Tic::from_surface(&src));
            let tic_va = bank.0 + header_off as u64;
            let tsc_va = tic_va + TIC_BYTES as u64;
            let expected_methods = [
                (0x07ac, 1),
                (0x1574, (tic_va >> 32) as u32), (0x1578, tic_va as u32), (0x157c, 0), (0x0244, 0),
                (0x155c, (tsc_va >> 32) as u32), (0x1560, tsc_va as u32), (0x1564, 0), (0x1424, 0),
            ];
            assert_eq!(crate::pushbuf::decode_methods(&pb.words).unwrap(), expected_methods.map(|(m, d)| (SUBCH_COMPUTE, m, d)));
            let native = encode_conversion_dispatch(&mut PushBuf::new(), qmd, kernel.program_va, desc, grid, bank).unwrap();
            assert_eq!(Gb202QmdV5::from_bytes(&native).get(qmd_gb202::INVALIDATE_TEXTURE_DATA_CACHE).unwrap(), 1);
            // Launch the same SM120 words and texture methods with the simulator's QMD ABI.
            let launch = crate::qmd::QmdV5::from_desc(kernel.program_va, desc, grid, bank, desc.cbuf0_size, None).unwrap();
            dev.dma_h2d(bank, &cbuf).unwrap();
            dev.dma_h2d(qmd, &launch.to_bytes()).unwrap();
            pb.launch_qmd(qmd.0);
            let before = tx.with_hw(|hw, _| hw.stats);
            let fence = dev.submit(pb).unwrap();
            dev.wait_fence(fence, 1000).unwrap();
            let after = tx.with_hw(|hw, _| hw.stats);
            assert_eq!(after.launches, before.launches + 1);
            assert_eq!(after.ce_launches, before.ce_launches);
            let mut output = vec![0; len];
            dev.dma_d2h(&mut output, out).unwrap();
            for (i, (&a, &b)) in output.iter().zip(&expected).enumerate() {
                assert_eq!(a, b, "block-linear {w}x{h} to NV12 byte {i:#x}");
            }
            let tiled = dev.alloc_surface_vram(surface.bytes() as u64, 4096).unwrap();
            let mut packed = vec![0; surface.bytes()];
            dev.dma_h2d(tiled, &packed).unwrap();
            surface.pack(&expected, pitch as usize, &mut packed).unwrap();
            let mut tile = PushBuf::new();
            tile_planes(&mut tile, surface, planes, tiled.0);
            let fence = dev.submit(tile).unwrap();
            dev.wait_fence(fence, 1000).unwrap();
            let mut got = vec![0; packed.len()];
            dev.dma_d2h(&mut got, tiled).unwrap();
            assert_eq!(got, packed);
            dev.free_vram(tiled).unwrap();
            dev.free_vram(va).unwrap();
            dev.free_vram(out).unwrap();
        }
        dev.free_vram(bank).unwrap();
        dev.free_vram(qmd).unwrap();
        dev.free_kernel(kernel).unwrap();
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn sm120_converts_padded_bgra_and_preserves_every_guard_byte() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let before = dev.vram_live_allocs();
        let mut converter = Converter::new(&mut dev).unwrap();
        // Partial workgroups in both dimensions, different Y and UV pitches.
        let (w, h) = (68u32, 18u32);
        let src_len = 384 * u64::from(h);
        let src_ptr = dev.alloc_vram(src_len, 256).unwrap();
        let src = Surface3d::color(src_ptr, w, h, SurfaceFormat::Bgra8).unwrap();
        let mut input = vec![0xDB; src_len as usize];
        let mut pixels = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let color = match x / 2 {
                    0 => 0x00FF_FF00, 1 => 0x11FF_FFFF, 2 => 0x2200_0000, 3 => 0x3300_00FF,
                    4 => 0x44FF_0000, 5 => 0x5500_FF00,
                    _ => (y * w + x).wrapping_mul(0x9E37_79B9),
                };
                let i = (src.pitch * y + x * 4) as usize;
                input[i..i + 4].copy_from_slice(&color.to_le_bytes());
                pixels.push(color);
            }
        }
        dev.dma_h2d(src.ptr, &input).unwrap();
        let dst_len = 16384;
        let dst_ptr = dev.alloc_vram(dst_len, 4096).unwrap();
        let mut dst = Nv12VramSurface::from_vram_base(dst_ptr, w, h);
        dst.uv_va.0 += 256;
        dst.uv_pitch = 512;
        let mut reference = vec![0xAD; dst_len as usize];
        dev.dma_h2d(dst_ptr, &reference).unwrap();
        let mut tight = vec![0; (w * h * 3 / 2) as usize];
        rgbx_to_nv12(&pixels, w, h, w, &mut tight).unwrap();
        for (i, row) in tight.chunks_exact(w as usize).enumerate() {
            let at = if i < h as usize {
                i * dst.y_pitch as usize
            } else {
                (dst.uv_va.0 - dst.y_va.0) as usize + (i - h as usize) * dst.uv_pitch as usize
            };
            reference[at..at + row.len()].copy_from_slice(row);
        }
        let frame = Frame { src, src_len, dst, dst_len, quarantined: Default::default() };
        let fence = converter.submit(&mut dev, frame).unwrap();
        assert!(converter.close(&mut dev).is_err());
        dev.wait_fence(fence, 1000).unwrap();
        let frame = converter.retire(&dev).unwrap();
        assert!(!frame.quarantined.get());
        assert!(converter.retire(&dev).is_none());
        let mut output = vec![0; dst_len as usize];
        dev.dma_d2h(&mut output, frame.dst.y_va).unwrap();
        for (i, (actual, expected)) in output.iter().zip(&reference).enumerate() {
            assert_eq!(actual, expected, "NV12 byte {i}");
        }
        let mut readback = vec![0; src_len as usize];
        dev.dma_d2h(&mut readback, frame.src.ptr).unwrap();
        assert_eq!(readback, input);
        converter.close(&mut dev).unwrap();
        dev.free_vram(frame.src.ptr).unwrap();
        dev.free_vram(frame.dst.y_va).unwrap();
        assert_eq!(dev.vram_live_allocs(), before);
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn a_lost_completion_keeps_both_surface_holds_until_shutdown() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let mut converter = Converter::new(&mut dev).unwrap();
        let src = Surface3d::color(dev.alloc_vram(4096, 256).unwrap(), 16, 16, SurfaceFormat::Bgra8).unwrap();
        let dst = Nv12VramSurface::from_vram_base(dev.alloc_vram(8192, 256).unwrap(), 16, 16);
        let mut frame = Frame { src, src_len: 4096, dst, dst_len: 1, quarantined: Default::default() };
        let before = dev.last_fence();
        (_, frame) = converter.submit(&mut dev, frame).unwrap_err();
        assert_eq!(dev.last_fence(), before);
        frame.dst_len = 8192;
        let quarantined = frame.quarantined.clone();
        converter.submit(&mut dev, frame).unwrap();
        // The simulator normally posts the fence inside the doorbell write.
        dev.mock().unwrap().chan.sem.buf.write_u64(0, before).unwrap();
        assert!(converter.retire(&dev).is_none());
        assert!(converter.close(&mut dev).is_err());
        assert!(!quarantined.get());
        drop(converter);
        assert!(quarantined.get());
        let last = dev.last_fence();
        dev.mock().unwrap().chan.sem.buf.write_u64(0, last).unwrap();
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }
}

#[cfg(test)]
mod blocklinear_tests {
    use super::*;
    use crate::nvenc::rgbx_to_nv12;
    use crate::nvenc_gb202::{
        BufferSpec, FrameKind, Gb202NvencMemoryPlan, Gb202NvencSession, NvencBuffers, SETUP_BYTES, STATUS_RECORD_BYTES,
    };
    use crate::{NvConfig, SimNvTransport};

    #[derive(Debug)]
    struct Frame {
        src: Surface3d,
        src_len: u64,
        dst: BlockLinearNv12Surface,
        dst_len: u64,
        quarantined: std::rc::Rc<std::cell::Cell<bool>>,
    }

    impl Frame {
        fn new(src: Surface3d, dst: BlockLinearNv12Surface) -> Self {
            Self { src, src_len: src.byte_len(), dst, dst_len: dst.bytes() as u64, quarantined: Default::default() }
        }
    }

    impl BlockLinearCapture for Frame {
        fn source(&self) -> (Surface3d, u64) { (self.src, self.src_len) }
        fn destination(&self) -> (BlockLinearNv12Surface, u64) { (self.dst, self.dst_len) }
        fn quarantine(self) { self.quarantined.set(true); }
    }

    #[test]
    fn scanout_grid_includes_the_last_sixteen_chroma_rows_and_checks_both_ranges() {
        let (_, layout) = bgra_to_nv12_blocklinear_sass().unwrap();
        let (w, h) = (3440, 1440);
        let mut src = Surface3d::color(GpuPtr(0x2000000), w, h, SurfaceFormat::Bgra8).unwrap();
        assert_eq!(src.pitch, 13824);
        let surface = Nv12Layout::new(w, h).unwrap();
        assert_eq!((surface.pitch(), surface.uv_offset(), surface.bytes()), (3456, 0x4bf000, 0x72c000));
        // Adjacent mappings are legal, including a destination below the source.
        let base = GpuPtr(src.ptr.0 - 0x72c000);
        let dst = BlockLinearNv12Surface::new(base, surface).unwrap();
        let params = |frame: &Frame| blocklinear_parameters(&layout, frame);
        assert!(params(&Frame::new(src, dst)).is_ok());
        src.pitch = 4096 * 4;
        let frame = Frame::new(src, dst);
        let (grid, packed) = params(&frame).unwrap();
        assert_eq!(grid, [54, 92, 1]);
        assert_eq!((grid[0] * layout.workgroup[0], grid[1] * layout.workgroup[1]), (864, 736));
        assert_eq!(packed, layout_params(&layout, &[
            ("bgra", src.ptr.0), ("luma", base.0), ("chroma", base.0 + 0x4bf000),
            ("cols", 860), ("active_uv_rows", 720), ("pitch_cols", 864), ("blocks_per_row", 54),
            ("src_words", 4096), ("luma_padded_rows", 1440), ("chroma_padded_rows", 736),
        ]).unwrap());

        assert!(params(&Frame { src_len: frame.src_len - 1, ..Frame::new(src, dst) }).is_err());
        assert!(params(&Frame { dst_len: frame.dst_len - 1, ..Frame::new(src, dst) }).is_err());
        for va in [0, base.0 + 128, u64::MAX - 255] {
            assert!(BlockLinearNv12Surface::new(GpuPtr(va), surface).is_err());
        }
        for va in [base.0 + 256, src.ptr.0, src.ptr.0 + src.byte_len() - 256] {
            let overlap = BlockLinearNv12Surface::new(GpuPtr(va), surface).unwrap();
            assert!(params(&Frame::new(src, overlap)).is_err());
        }
        for bad in [
            Surface3d { ptr: GpuPtr(0), ..src },
            Surface3d { ptr: GpuPtr(src.ptr.0 + 1), ..src },
            Surface3d { ptr: GpuPtr(u64::MAX - 127), ..src },
            Surface3d { pitch: src.pitch - 1, ..src },
            Surface3d { pitch: 13696, ..src },
            Surface3d { pitch: 1 << 24, ..src }, // word index overflows
            Surface3d { format: SurfaceFormat::Rgba8, ..src },
            Surface3d { layout: SurfaceLayout::BlockLinear { gob_height_log2: 2 }, ..src },
            Surface3d { w: w - 4, ..src }, // same padded size, different active rectangle
            Surface3d { h: h - 1, ..src },
            Surface3d { h: 4098, ..src },
            Surface3d { w: 12, ..src },
        ] {
            assert!(params(&Frame::new(bad, dst)).is_err(), "{bad:?}");
        }
        let narrow = Nv12Layout::new(w - 2, h).unwrap();
        let dst = BlockLinearNv12Surface::new(base, narrow).unwrap();
        assert!(params(&Frame::new(Surface3d { w: w - 2, ..src }, dst)).is_err());
    }

    fn with_converted_frame(w: u32, h: u32, check: impl FnOnce(BlockLinearNv12Surface)) {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let mut converter = BlockLinearConverter::new(&mut dev).unwrap();
        const GUARD: usize = 256;
        let size = Surface3d::color_bytes(w, h, SurfaceFormat::Bgra8) as usize;
        let mut input = vec![0xdb; GUARD + size + GUARD];
        let src_alloc = dev.alloc_vram(input.len() as u64, 256).unwrap();
        let src = Surface3d::color(GpuPtr(src_alloc.0 + GUARD as u64), w, h, SurfaceFormat::Bgra8).unwrap();
        let mut pixels = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let color = match x / 2 {
                    0 => 0x00ff_ff00, // saturated yellow needs the Cb floor
                    1 => 0xffff_ffff,
                    2 => 0x8800_0000,
                    _ => (y * w + x).wrapping_mul(0x9e37_79b9),
                };
                let i = GUARD + (y * src.pitch + x * 4) as usize;
                input[i..i + 4].copy_from_slice(&color.to_le_bytes());
                pixels.push(color);
            }
        }
        dev.dma_h2d(src_alloc, &input).unwrap();

        let layout = Nv12Layout::new(w, h).unwrap();
        let mut expected = vec![0xad; GUARD + layout.bytes() + GUARD];
        let dst_alloc = dev.alloc_vram(expected.len() as u64, 4096).unwrap();
        let dst = BlockLinearNv12Surface::new(GpuPtr(dst_alloc.0 + GUARD as u64), layout).unwrap();
        dev.dma_h2d(dst_alloc, &expected).unwrap();
        let mut tight = vec![0; (w * h * 3 / 2) as usize];
        rgbx_to_nv12(&pixels, w, h, w, &mut tight).unwrap();
        layout.pack(&tight, w as usize, &mut expected[GUARD..GUARD + dst.bytes()]).unwrap();

        let before = tx.with_hw(|hw, _| hw.stats);
        let fence = converter.submit(&mut dev, Frame::new(src, dst)).unwrap();
        assert!(converter.close(&mut dev).is_err());
        dev.wait_fence(fence, 1000).unwrap();
        let frame = converter.retire(&dev).unwrap();
        assert!(!frame.quarantined.get());
        assert!(converter.retire(&dev).is_none());
        let after = tx.with_hw(|hw, _| hw.stats);
        assert_eq!(after.launches, before.launches + 1);
        assert_eq!(after.ce_launches, before.ce_launches);
        assert_eq!(after.mmu_faults, 0);
        assert!(after.sass_insts > before.sass_insts);

        let mut output = vec![0; expected.len()];
        dev.dma_d2h(&mut output, dst_alloc).unwrap();
        for (i, (&actual, &want)) in output.iter().zip(&expected).enumerate() {
            assert_eq!(actual, want, "guarded block-linear NV12 byte {i:#x}");
        }
        let mut readback = vec![0; input.len()];
        dev.dma_d2h(&mut readback, src_alloc).unwrap();
        assert_eq!(readback, input);
        check(frame.dst);
        converter.close(&mut dev).unwrap();
        dev.free_vram(src_alloc).unwrap();
        dev.free_vram(dst_alloc).unwrap();
        assert_eq!(dev.vram_live_allocs(), 0);
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn sm120_swizzles_partial_blocks_and_zeros_only_the_padding() {
        assert_eq!(Surface3d::color_pitch(68, SurfaceFormat::Bgra8), 384);
        with_converted_frame(68, 18, |dst| {
            assert_eq!((dst.layout().pitch(), dst.layout().uv_offset(), dst.bytes()), (128, 4096, 8192));
        });
    }

    #[test]
    fn sm120_output_binds_directly_to_both_cfb7_pictures() {
        with_converted_frame(256, 256, |dst| {
            assert_eq!((dst.layout().pitch(), dst.layout().uv_offset(), dst.bytes()), (256, 0x10000, 0x18000));
            let b = Gb202NvencMemoryPlan::new(256, 256).unwrap().buffers;
            // Only the input is a live compute mapping. The session builds
            // commands offline against disjoint synthetic ancillary mappings.
            let mut next = 0x1_0000_0000u64;
            let mut map = |spec: BufferSpec| {
                let va = GpuPtr(next);
                next += spec.bytes.next_multiple_of(256) as u64;
                Mapping { va, bytes: spec.bytes }
            };
            let maps = NvencBuffers {
                input: dst.mapping(), dpb: b.dpb.map(&mut map), scratch: map(b.scratch),
                coloc: map(b.coloc), me_aux: b.me_aux.map(&mut map), setup: map(b.setup),
                status: map(b.status), rc: map(b.rc), zero_aux: map(b.zero_aux),
                bitstream: map(b.bitstream), semaphore: map(b.semaphore),
            };
            let mut encoder = Gb202NvencSession::new(256, 256, 30, maps).unwrap();
            assert_eq!(encoder.plan().surface, dst.layout());
            let mut setup = vec![0; SETUP_BYTES];
            for (index, kind) in [FrameKind::Idr, FrameKind::P].into_iter().enumerate() {
                let frame = encoder.prepare_frame(kind, 23, &mut setup).unwrap();
                assert_eq!((frame.picture.index, frame.picture.kind), (index as u32, kind));
                for (offset, value) in [(0x28, 0x01000100u32), (0x34, 128), (0x3c, 64), (0x40, 2)] {
                    assert_eq!(&setup[offset..offset + 4], &value.to_le_bytes());
                }
                let writes = crate::pushbuf::decode_methods(&frame.pushbuffer.words).unwrap();
                for (method, va) in [(0x734, dst.y_va()), (0x740, dst.uv_va()), (0x744, dst.uv_va())] {
                    let words: Vec<_> = writes.iter().filter(|&&(s, m, _)| s == 4 && m == method)
                        .map(|&(_, _, word)| word).collect();
                    assert_eq!(words, [(va.0 >> 8) as u32, (va.0 >> 40) as u32]);
                }
                // Simulate the release and a single-slice completion so the
                // IDR becomes a reference before preparing the P picture.
                assert!(encoder.observe_release(frame.release_payload).unwrap());
                let idr = kind == FrameKind::Idr;
                let slice = [0, 0, 0, 1, if idr { 0x65 } else { 0x61 }, 1, 2, 3];
                let mut status = [0; STATUS_RECORD_BYTES];
                for (offset, value) in [
                    (0, index as u32), (8, 64), (0xc, 32), (0x10, if idr { 0x10003 } else { 0x10000 }),
                    (0x14, 23 << 16), (0x24, 8), (0x28, 256),
                ] {
                    status[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
                }
                assert!(encoder.finish_frame(&status, &slice).unwrap().ends_with(&slice));
            }
        });
    }

    #[test]
    fn refusal_returns_the_capture_and_drop_quarantines_every_pending_pair() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let mut converter = BlockLinearConverter::new(&mut dev).unwrap();
        let layout = Nv12Layout::new(16, 16).unwrap();
        let before = dev.last_fence();
        let mut holds = Vec::new();
        for _ in 0..2 {
            let src = Surface3d::color(dev.alloc_vram(2048, 256).unwrap(), 16, 16, SurfaceFormat::Bgra8).unwrap();
            let dst = BlockLinearNv12Surface::new(dev.alloc_vram(layout.bytes() as u64, 256).unwrap(), layout).unwrap();
            let mut frame = Frame::new(src, dst);
            holds.push(frame.quarantined.clone());
            frame.dst_len -= 1;
            let last = dev.last_fence();
            let (error, mut frame) = converter.submit(&mut dev, frame).unwrap_err();
            assert!(matches!(error, NvError::InvalidArg(_)));
            assert_eq!(dev.last_fence(), last);
            frame.dst_len += 1;
            assert_eq!(converter.submit(&mut dev, frame).unwrap(), last + 1);
        }
        dev.mock().unwrap().chan.sem.buf.write_u64(0, before).unwrap();
        assert!(converter.retire(&dev).is_none());
        assert!(converter.close(&mut dev).is_err());
        assert!(holds.iter().all(|hold| !hold.get()));
        drop(converter);
        assert!(holds.iter().all(|hold| hold.get()));
        let last = dev.last_fence();
        dev.mock().unwrap().chan.sem.buf.write_u64(0, last).unwrap();
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }
}
