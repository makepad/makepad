//! Compute launch straight from Slice 3A's output: the raw SM120 words of a `CompiledSass`
//! go to VRAM by the copy engine (no `.cubin`), its `QmdKernelDesc` fills a `QMDV05_00`, and
//! its `Cbuf0Writer` lays out constant bank 0.
//!
//! A launch: constant bank 0 into its ring, the QMD into its ring, `SEND_PCAS_A` +
//! `SEND_SIGNALING_PCAS2_B` and a semaphore release (with wait-for-idle) into the pushbuffer,
//! a GPFIFO entry, `USERD.GP_PUT`, the doorbell. `wait_fence` sleeps on MSI-X entry 1.
//!
//! The two kernels the gates run are built here without Splash: `vec_add` as shader IR (the
//! same IR the Splash source lowers to; the test checks the SASS words match) and the canary
//! as machine IR (Slice 3A's Gate 1 kernel).

use crate::kernel_bin::{NvKernelBinary, ParamSlotDesc, ParamSlotKind};
use crate::{GpuPtr, NvDevice, NvError, NvTransport, Ring};
use crate::pushbuf::PushBuf;
use crate::qmd::QmdV5;
use makepad_os_nv_sass::{compile_ir, compile_mir, CompileOptions, CompiledSass, Cbuf0Writer, QmdKernelDesc, SassArch};
use makepad_shader::makepad_live_id::LiveId;
use makepad_shader::shader_ir::*;
use makepad_shader::shader_ir_compute::{build_compute_entry, compute_target_layout, prune_const_ifs, ComputeLayout, ComputeTarget};

pub mod nv12;

/// Where SM120 kernels read their global-memory descriptor (`LDCU.64 UR, c[0x0][0x358]`).
/// Measured on a live sm_120 Blackwell GPU by the Slice 3C Step 1 calibration.
pub const SM120_CBANK_MEM_DESC_OFFSET: usize = 0x358;
/// The descriptor's value there: 0 (the default generic-memory descriptor).
pub const SM120_CBANK_MEM_DESC_VALUE: u64 = 0x0000_0000_0000_0000;

/// Constant bank 0 for one launch of `desc`: grid and workgroup, the packed parameters, and
/// the calibrated memory descriptor at `0x358..0x360`. Refuses a layout whose parameters or
/// whose bank would overlap or not reach the descriptor.
pub fn build_cbuf0(desc: &QmdKernelDesc, grid: [u32; 3], packed_params: &[u8]) -> Result<Vec<u8>, NvError> {
    let desc_end = SM120_CBANK_MEM_DESC_OFFSET + 8;
    if (desc.param_cbank_offset as usize) < desc_end || (desc.cbuf0_size as usize) < desc_end {
        return Err(NvError::InvalidArg("a constant bank 0 layout that overlaps or misses the memory descriptor"));
    }
    let mut w = Cbuf0Writer::new(desc);
    w.write_grid_meta(grid).map_err(NvError::SassCompile)?;
    w.write_param_bytes(0, packed_params).map_err(NvError::SassCompile)?;
    let mut bytes = w.bytes().to_vec();
    bytes[SM120_CBANK_MEM_DESC_OFFSET..desc_end].copy_from_slice(&SM120_CBANK_MEM_DESC_VALUE.to_le_bytes());
    Ok(bytes)
}

/// A kernel in VRAM.
#[derive(Clone, Debug)]
pub struct NvKernel {
    pub program_va: GpuPtr,
    pub code_len: usize,
    pub desc: QmdKernelDesc,
}

impl<T: NvTransport> NvDevice<'_, T> {
    /// Copies the kernel's SASS words to VRAM.
    pub fn upload_sass(&mut self, sass: &CompiledSass) -> Result<NvKernel, NvError> {
        if sass.arch != SassArch::Sm120 {
            return Err(NvError::SassCompile(format!("{:?} code on an SM120 device", sass.arch)));
        }
        let desc = sass.to_qmd_desc().map_err(NvError::SassCompile)?;
        let code = sass.code_bytes();
        let program_va = self.alloc_vram(code.len() as u64, 256)?;
        if let Err(e) = self.dma_h2d(program_va, &code) {
            let _ = self.free_vram(program_va);
            return Err(e);
        }
        Ok(NvKernel { program_va, code_len: code.len(), desc })
    }

    /// Copies an `MKPSASS1` kernel's code to VRAM (after `validate`).
    pub fn upload_kernel_binary(&mut self, bin: &NvKernelBinary) -> Result<NvKernel, NvError> {
        bin.validate()?;
        let program_va = self.alloc_vram(bin.code_bytes.len() as u64, 256)?;
        if let Err(e) = self.dma_h2d(program_va, &bin.code_bytes) {
            let _ = self.free_vram(program_va);
            return Err(e);
        }
        Ok(NvKernel { program_va, code_len: bin.code_bytes.len(), desc: bin.desc.clone() })
    }

    pub fn free_kernel(&mut self, kernel: NvKernel) -> Result<(), NvError> {
        self.free_vram(kernel.program_va)
    }

    /// Launches `grid` CTAs of `kernel` with `packed_params` as its parameter block; returns
    /// the fence that completes with it.
    pub fn launch_kernel(&mut self, kernel: &NvKernel, grid: [u32; 3], packed_params: &[u8]) -> Result<u64, NvError> {
        self.launch_kernel_with_sem(kernel, grid, packed_params, None)
    }

    /// `launch_kernel` whose grid also releases the 64-bit `payload` at `sem` itself when it
    /// finishes (the QMD's `RELEASE0`), ahead of the channel's fence.
    pub fn launch_kernel_with_sem(&mut self, kernel: &NvKernel, grid: [u32; 3], packed_params: &[u8], inline_sem: Option<(GpuPtr, u64)>) -> Result<u64, NvError> {
        if let crate::DeviceBackend::Gb202(rt) = &mut self.backend {
            if inline_sem.is_some() {
                return Err(NvError::InvalidArg("GB202 launch_kernel_with_sem does not support inline_sem"));
            }
            return rt.launch_kernel(None, kernel, grid, packed_params);
        }
        if kernel.desc.local_mem_bytes > 0 {
            self.ensure_local_mem(kernel.desc.local_mem_bytes)?;
        }
        let desc = &kernel.desc;
        let cbuf0 = build_cbuf0(desc, grid, packed_params)?;
        let at = self.ring_room(Ring::Cbuf0, cbuf0.len())?;
        let cbuf0_va = {
            let m = self.mock_mut()?;
            m.cbuf0_ring.buf.write(at, &cbuf0)?;
            GpuPtr(m.cbuf0_ring.va + at as u64)
        };
        let qmd = QmdV5::from_desc(kernel.program_va, desc, grid, cbuf0_va, desc.cbuf0_size, inline_sem)?;
        let at = self.ring_room(Ring::Qmd, 256)?;
        let qmd_va = {
            let m = self.mock_mut()?;
            m.qmd_ring.buf.write(at, &qmd.to_bytes())?;
            m.qmd_ring.va + at as u64
        };
        let mut pb = PushBuf::new();
        pb.launch_qmd(qmd_va);
        self.submit(pb)
    }
}

// ---------------------------------------------------------------------------------------------
// The gate kernels
// ---------------------------------------------------------------------------------------------

/// Slice 3A's canary: stores `value` at the address in the first parameter (one thread).
pub fn canary_sass(value: u32) -> Result<CompiledSass, NvError> {
    use makepad_os_nv_sass::isa::{MemWidth, Opc, Src};
    use makepad_os_nv_sass::mir::{MNode, MirFunc, VRef};
    use makepad_os_nv_sass::{isa_for, Inst};
    let isa = isa_for(SassArch::Sm120).map_err(NvError::SassCompile)?;
    let mut m = MirFunc::default();
    let addr = VRef { v: m.vreg(2), c: 0 };
    let val = VRef { v: m.vreg(1), c: 0 };
    let desc = Inst::new(Opc::LdcuDesc { offset: isa.mem_desc_cbank_offset() });
    let mut ldc = Inst::new(Opc::Ldc { offset: isa.param_cbank_offset(), wide: true });
    ldc.d = Some(addr);
    let mut mov = Inst::new(Opc::Mov);
    mov.d = Some(val);
    mov.b = Src::Imm(value);
    let mut stg = Inst::new(Opc::Stg { width: MemWidth::B32, offset: 0 });
    stg.a = Some(addr);
    stg.b = Src::Reg(val);
    m.body = [desc, ldc, mov, stg].into_iter().map(MNode::Inst).collect();
    let layout = ComputeLayout { push_size: 8, workgroup: [1, 1, 1], ..Default::default() };
    compile_mir(m, &layout, CompileOptions::default()).map_err(NvError::SassCompile)
}

/// The canary's word that holds `value` as its immediate (`MOV R, value`).
pub fn canary_imm_word(sass: &CompiledSass, value: u32) -> Option<usize> {
    use makepad_os_nv_sass::isa::{disasm, Opc, Src};
    sass.words.iter().enumerate().position(|(i, w)| disasm::decode(*w, 16 * i as u32).map(|d| d.inst.opc == Opc::Mov && d.inst.b == Src::Imm(value)).unwrap_or(false))
}

fn id(s: &str) -> LiveId {
    LiveId::from_str(s)
}

/// `vec_add` as the Splash compiler lowers it:
/// ```text
/// vec_add: { workgroup_size: 256, a: shader.buffer(f32), b: shader.buffer(f32),
///            c: shader.buffer_rw(f32), n: shader.uniform(u32),
///            main: fn() { let i = global_id().x
///                         if i < self.n { self.c[i] = self.a[i] + self.b[i] } } }
/// ```
/// Returns the module, its compute entry and the parameter layout (`c`, `a`, `b`, `n`).
pub fn vec_add_ir() -> Result<(IrModule, FuncId, ComputeLayout), NvError> {
    let mut m = IrModule::new();
    let v3u = m.ty(IrTy::Vec(3, IrScalar::U32));
    let arr = m.ty(IrTy::Array(TY_F32, 0));
    let g_n = m.global(IrGlobalKind::Io(IrIo::Uniform), id("n"), TY_U32);
    let g_c = m.global(IrGlobalKind::Io(IrIo::Storage(true)), id("c"), arr);
    let g_a = m.global(IrGlobalKind::Io(IrIo::Storage(false)), id("a"), arr);
    let g_b = m.global(IrGlobalKind::Io(IrIo::Storage(false)), id("b"), arr);
    let mut f = IrFunction::new("io_main".to_string(), TY_VOID);
    let i = f.local(id("i"), 0, TY_U32, false, LocalKind::User);
    let gid = f.expr(ExprKind::Builtin(Builtin::GlobalId, Vec::new()), v3u);
    let gx = f.expr(ExprKind::Swizzle(gid, [0, 0, 0, 0], 1), TY_U32);
    f.expr(ExprKind::Local(i), TY_U32);
    let n = f.expr(ExprKind::Global(g_n), TY_U32);
    let li = f.expr(ExprKind::Local(i), TY_U32);
    let cond = f.expr(ExprKind::Binary(BinOp::Lt, li, n), TY_BOOL);
    let c = f.expr(ExprKind::Global(g_c), arr);
    f.expr(ExprKind::Local(i), TY_U32);
    let a = f.expr(ExprKind::Global(g_a), arr);
    f.expr(ExprKind::Local(i), TY_U32);
    let li = f.expr(ExprKind::Local(i), TY_U32);
    let ai = f.expr(ExprKind::Index(a, li), TY_F32);
    let b = f.expr(ExprKind::Global(g_b), arr);
    f.expr(ExprKind::Local(i), TY_U32);
    let li = f.expr(ExprKind::Local(i), TY_U32);
    let bi = f.expr(ExprKind::Index(b, li), TY_F32);
    let sum = f.expr(ExprKind::Binary(BinOp::Add, ai, bi), TY_F32);
    let li = f.expr(ExprKind::Local(i), TY_U32);
    let ci = f.expr(ExprKind::Index(c, li), TY_F32);
    f.expr(ExprKind::Nop, TY_VOID);
    f.body = vec![Stmt::Local(i, gx), Stmt::If(cond, vec![Stmt::Assign(ci, sum)], Vec::new()), Stmt::Return(NO_EXPR)];
    m.functions.push(f);
    let main = (m.functions.len() - 1) as FuncId;
    m.workgroup = [256, 1, 1];
    let entry = build_compute_entry(&mut m, main);
    prune_const_ifs(&mut m, entry);
    let layout = compute_target_layout(&m, ComputeTarget::Ptx).map_err(NvError::SassCompile)?;
    Ok((m, entry, layout))
}

pub fn vec_add_sass() -> Result<CompiledSass, NvError> {
    let (m, entry, layout) = vec_add_ir()?;
    compile_ir(&m, entry, &layout, CompileOptions::default()).map_err(NvError::SassCompile)
}

/// `vec_add`'s parameter block, by its layout's slot offsets.
pub fn vec_add_params(layout: &ComputeLayout, c: GpuPtr, a: GpuPtr, b: GpuPtr, n: u32) -> Result<Vec<u8>, NvError> {
    let mut p = vec![0u8; layout.push_size as usize];
    let mut put = |name: &str, bytes: &[u8]| -> Result<(), NvError> {
        let s = layout.slot(id(name)).ok_or(NvError::InvalidArg("a vec_add slot missing from its layout"))?;
        let at = s.offset as usize;
        p.get_mut(at..at + bytes.len()).ok_or(NvError::InvalidArg("a vec_add slot past its block"))?.copy_from_slice(bytes);
        Ok(())
    };
    put("c", &c.0.to_le_bytes())?;
    put("a", &a.0.to_le_bytes())?;
    put("b", &b.0.to_le_bytes())?;
    put("n", &n.to_le_bytes())?;
    Ok(p)
}

/// The inputs both gates feed `vec_add`: exact f32 sums, no two alike.
pub fn vec_add_inputs(n: u32) -> (Vec<f32>, Vec<f32>) {
    let a = (0..n).map(|i| i as f32 * 0.5 + 1.0 / 3.0).collect();
    let b = (0..n).map(|i| (n - i) as f32 * 0.25 - 7.125).collect();
    (a, b)
}

pub fn f32_bytes(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

// ---------------------------------------------------------------------------------------------
// Slice 3F workloads: RMS norm, SwiGLU and a framebuffer shader, as shader IR
// ---------------------------------------------------------------------------------------------

/// A small shader-IR builder: every call makes a fresh expression node (no node is shared).
struct Kb {
    m: IrModule,
    f: IrFunction,
}

impl Kb {
    fn new() -> Kb {
        Kb { m: IrModule::new(), f: IrFunction::new("io_main".to_string(), TY_VOID) }
    }
    fn storage(&mut self, name: &str, writable: bool, elem: TyId) -> (GlobalId, TyId) {
        let arr = self.m.ty(IrTy::Array(elem, 0));
        (self.m.global(IrGlobalKind::Io(IrIo::Storage(writable)), id(name), arr), arr)
    }
    fn uniform(&mut self, name: &str, ty: TyId) -> GlobalId {
        self.m.global(IrGlobalKind::Io(IrIo::Uniform), id(name), ty)
    }
    fn local(&mut self, name: &str, ty: TyId) -> LocalId {
        self.f.local(id(name), 0, ty, true, LocalKind::User)
    }
    fn get(&mut self, l: LocalId) -> ExprId {
        let ty = self.f.locals[l as usize].ty;
        self.f.expr(ExprKind::Local(l), ty)
    }
    fn g(&mut self, g: GlobalId) -> ExprId {
        let ty = self.m.globals[g as usize].ty;
        self.f.expr(ExprKind::Global(g), ty)
    }
    fn u(&mut self, v: u32) -> ExprId {
        self.f.expr(ExprKind::Lit(IrLit::U32(v)), TY_U32)
    }
    fn fl(&mut self, v: f32) -> ExprId {
        self.f.expr(ExprKind::Lit(IrLit::F32(v)), TY_F32)
    }
    fn bin(&mut self, op: BinOp, a: ExprId, b: ExprId) -> ExprId {
        let ty = if op.is_compare() { TY_BOOL } else { self.f.ty_of(a) };
        self.f.expr(ExprKind::Binary(op, a, b), ty)
    }
    fn index(&mut self, g: GlobalId, elem: TyId, i: ExprId) -> ExprId {
        let arr = self.g(g);
        self.f.expr(ExprKind::Index(arr, i), elem)
    }
    fn call(&mut self, b: Builtin, x: ExprId) -> ExprId {
        let ty = self.f.ty_of(x);
        self.f.expr(ExprKind::Builtin(b, vec![x]), ty)
    }
    /// Axis `axis` of a vec3u builtin (`GlobalId`, `LocalId`, `GroupId`).
    fn axis(&mut self, b: Builtin, axis: u8) -> ExprId {
        let v3u = self.m.ty(IrTy::Vec(3, IrScalar::U32));
        let v = self.f.expr(ExprKind::Builtin(b, Vec::new()), v3u);
        self.f.expr(ExprKind::Swizzle(v, [axis, 0, 0, 0], 1), TY_U32)
    }
    fn barrier(&mut self) -> Stmt {
        Stmt::Expr(self.f.expr(ExprKind::Builtin(Builtin::WorkgroupBarrier, Vec::new()), TY_VOID))
    }
    fn finish(mut self, body: Vec<Stmt>, workgroup: [u32; 3]) -> Result<(IrModule, FuncId, ComputeLayout), NvError> {
        let mut body = body;
        body.push(Stmt::Return(NO_EXPR));
        self.f.body = body;
        self.m.functions.push(self.f);
        let main = (self.m.functions.len() - 1) as FuncId;
        self.m.workgroup = workgroup;
        let entry = build_compute_entry(&mut self.m, main);
        prune_const_ifs(&mut self.m, entry);
        let layout = compute_target_layout(&self.m, ComputeTarget::Ptx).map_err(NvError::SassCompile)?;
        Ok((self.m, entry, layout))
    }
}

/// The parameter block of `layout` from named values (a buffer's address, a scalar's bits;
/// 4-byte slots take the low half).
pub fn layout_params(layout: &ComputeLayout, values: &[(&str, u64)]) -> Result<Vec<u8>, NvError> {
    let mut p = vec![0u8; layout.push_size as usize];
    for &(name, v) in values {
        let s = layout.slot(id(name)).ok_or(NvError::InvalidArg("a parameter missing from the kernel's layout"))?;
        let at = s.offset as usize;
        let dst = p.get_mut(at..at + s.size as usize).ok_or(NvError::InvalidArg("a parameter slot past its block"))?;
        match s.size {
            8 => dst.copy_from_slice(&v.to_le_bytes()),
            4 => dst.copy_from_slice(&(v as u32).to_le_bytes()),
            _ => return Err(NvError::InvalidArg("a parameter slot of a size it cannot hold")),
        }
    }
    Ok(p)
}

fn compile(ir: (IrModule, FuncId, ComputeLayout)) -> Result<(CompiledSass, ComputeLayout), NvError> {
    let (m, entry, layout) = ir;
    let sass = compile_ir(&m, entry, &layout, CompileOptions::default()).map_err(NvError::SassCompile)?;
    Ok((sass, layout))
}

/// Workgroup size of `rms_norm` (one workgroup per row).
pub const RMS_NORM_WG: u32 = 64;

/// RMS norm over the rows of `x` (`rows x dim`, one 64-thread workgroup per row):
/// ```text
/// rms_norm: { workgroup_size: 64, x: buffer(f32), w: buffer(f32), y: buffer_rw(f32),
///             dim: uniform(u32), inv_dim: uniform(f32), eps: uniform(f32),
///             s_sum: workgroup([f32; 64]),
///   main: fn() { let tid = local_id().x  let base = group_id().x * self.dim
///     var acc = 0.0  for k in 0..(dim + 63) >> 6 { let j = tid + (k << 6)
///                                               if j < dim { acc += x[base + j] * x[base + j] } }
///     s_sum[tid] = acc  barrier()
///     for stride in [32, 16, 8, 4, 2, 1] { if tid < stride { s_sum[tid] += s_sum[tid + stride] }
///                                          barrier() }
///     let scale = inverse_sqrt(s_sum[0] * inv_dim + eps)
///     for k in .. { if j < dim { y[base + j] = x[base + j] * scale * w[j] } } } }
/// ```
/// Shared memory, a tree reduction behind `BAR.SYNC`, and `MUFU.RSQ`.
pub fn rms_norm_ir() -> Result<(IrModule, FuncId, ComputeLayout), NvError> {
    let mut k = Kb::new();
    let (g_x, _) = k.storage("x", false, TY_F32);
    let (g_w, _) = k.storage("w", false, TY_F32);
    let (g_y, _) = k.storage("y", true, TY_F32);
    let g_dim = k.uniform("dim", TY_U32);
    let g_inv = k.uniform("inv_dim", TY_F32);
    let g_eps = k.uniform("eps", TY_F32);
    let shared = k.m.ty(IrTy::Array(TY_F32, RMS_NORM_WG));
    let g_s = k.m.global(IrGlobalKind::Io(IrIo::Workgroup), id("s_sum"), shared);

    let (tid, base, acc, iters) = (k.local("tid", TY_U32), k.local("base", TY_U32), k.local("acc", TY_F32), k.local("iters", TY_U32));
    let (kk, j, kk2, j2, scale) = (k.local("k", TY_U32), k.local("j", TY_U32), k.local("k2", TY_U32), k.local("j2", TY_U32), k.local("scale", TY_F32));
    let mut body = Vec::new();
    let e = k.axis(Builtin::LocalId, 0);
    body.push(Stmt::Local(tid, e));
    let (row, dim) = (k.axis(Builtin::GroupId, 0), k.g(g_dim));
    let e = k.bin(BinOp::Mul, row, dim);
    body.push(Stmt::Local(base, e));
    let e = k.fl(0.0);
    body.push(Stmt::Local(acc, e));
    let (dim, c63) = (k.g(g_dim), k.u(RMS_NORM_WG - 1));
    let sum = k.bin(BinOp::Add, dim, c63);
    let c6 = k.u(6);
    let e = k.bin(BinOp::Shr, sum, c6);
    body.push(Stmt::Local(iters, e));
    // j = tid + (k << 6), and `j < dim`, for one loop variable.
    let stride_j = |k: &mut Kb, var: LocalId| -> ExprId {
        let (t, kv, c6) = (k.get(tid), k.get(var), k.u(6));
        let sh = k.bin(BinOp::Shl, kv, c6);
        k.bin(BinOp::Add, t, sh)
    };
    let x_at = |k: &mut Kb, jl: LocalId| -> ExprId {
        let (b, jv) = (k.get(base), k.get(jl));
        let i = k.bin(BinOp::Add, b, jv);
        k.index(g_x, TY_F32, i)
    };
    // The sum of squares.
    let jv = stride_j(&mut k, kk);
    let (jj, dim) = (k.get(j), k.g(g_dim));
    let in_row = k.bin(BinOp::Lt, jj, dim);
    let (a, x1, x2) = (k.get(acc), x_at(&mut k, j), x_at(&mut k, j));
    let sq = k.bin(BinOp::Mul, x1, x2);
    let add = k.bin(BinOp::Add, a, sq);
    let dst = k.get(acc);
    let (zero, n) = (k.u(0), k.get(iters));
    body.push(Stmt::For(kk, zero, n, vec![Stmt::Local(j, jv), Stmt::If(in_row, vec![Stmt::Assign(dst, add)], Vec::new())]));
    // s_sum[tid] = acc, then the tree.
    let t = k.get(tid);
    let dst = k.index(g_s, TY_F32, t);
    let a = k.get(acc);
    body.push(Stmt::Assign(dst, a));
    body.push(k.barrier());
    let mut stride = RMS_NORM_WG / 2;
    while stride >= 1 {
        let (t, s) = (k.get(tid), k.u(stride));
        let lower = k.bin(BinOp::Lt, t, s);
        let t = k.get(tid);
        let mine = k.index(g_s, TY_F32, t);
        let (t, s) = (k.get(tid), k.u(stride));
        let other_i = k.bin(BinOp::Add, t, s);
        let other = k.index(g_s, TY_F32, other_i);
        let sum = k.bin(BinOp::Add, mine, other);
        let t = k.get(tid);
        let dst = k.index(g_s, TY_F32, t);
        body.push(Stmt::If(lower, vec![Stmt::Assign(dst, sum)], Vec::new()));
        body.push(k.barrier());
        stride /= 2;
    }
    // scale = inverse_sqrt(s_sum[0] * inv_dim + eps)
    let z = k.u(0);
    let total = k.index(g_s, TY_F32, z);
    let inv = k.g(g_inv);
    let mean = k.bin(BinOp::Mul, total, inv);
    let eps = k.g(g_eps);
    let v = k.bin(BinOp::Add, mean, eps);
    let e = k.call(Builtin::InverseSqrt, v);
    body.push(Stmt::Local(scale, e));
    // y[base + j] = x[base + j] * scale * w[j]
    let jv = stride_j(&mut k, kk2);
    let (jj, dim) = (k.get(j2), k.g(g_dim));
    let in_row = k.bin(BinOp::Lt, jj, dim);
    let (x, s) = (x_at(&mut k, j2), k.get(scale));
    let xs = k.bin(BinOp::Mul, x, s);
    let jw = k.get(j2);
    let w = k.index(g_w, TY_F32, jw);
    let val = k.bin(BinOp::Mul, xs, w);
    let (b, jy) = (k.get(base), k.get(j2));
    let yi = k.bin(BinOp::Add, b, jy);
    let dst = k.index(g_y, TY_F32, yi);
    let (zero, n) = (k.u(0), k.get(iters));
    body.push(Stmt::For(kk2, zero, n, vec![Stmt::Local(j2, jv), Stmt::If(in_row, vec![Stmt::Assign(dst, val)], Vec::new())]));
    k.finish(body, [RMS_NORM_WG, 1, 1])
}

pub fn rms_norm_sass() -> Result<(CompiledSass, ComputeLayout), NvError> {
    compile(rms_norm_ir()?)
}

/// `rms_norm` on the CPU, reducing in the kernel's order (per-thread strided sums, then the
/// halving tree).
pub fn rms_norm_cpu_ref(x: &[f32], w: &[f32], rows: usize, dim: usize, eps: f32) -> Vec<f32> {
    let wg = RMS_NORM_WG as usize;
    let inv_dim = 1.0 / dim as f32;
    let mut y = vec![0.0f32; rows * dim];
    for r in 0..rows {
        let row = &x[r * dim..(r + 1) * dim];
        let mut s: Vec<f32> = (0..wg).map(|t| row.iter().skip(t).step_by(wg).fold(0.0f32, |a, &v| a + v * v)).collect();
        let mut stride = wg / 2;
        while stride >= 1 {
            for t in 0..stride {
                s[t] += s[t + stride];
            }
            stride /= 2;
        }
        let scale = 1.0 / (s[0] * inv_dim + eps).sqrt();
        for j in 0..dim {
            y[r * dim + j] = row[j] * scale * w[j];
        }
    }
    y
}

pub fn rms_norm_params(layout: &ComputeLayout, x: GpuPtr, w: GpuPtr, y: GpuPtr, dim: u32, eps: f32) -> Result<Vec<u8>, NvError> {
    let inv = 1.0 / dim as f32;
    layout_params(layout, &[("x", x.0), ("w", w.0), ("y", y.0), ("dim", u64::from(dim)), ("inv_dim", u64::from(inv.to_bits())), ("eps", u64::from(eps.to_bits()))])
}

/// SwiGLU's gate: `out[i] = gate[i] / (1 + exp(-gate[i])) * up[i]` for `i < n` (`MUFU.EX2` and
/// a division), 64 threads a workgroup.
pub fn silu_mul_ir() -> Result<(IrModule, FuncId, ComputeLayout), NvError> {
    let mut k = Kb::new();
    let (g_gate, _) = k.storage("gate", false, TY_F32);
    let (g_up, _) = k.storage("up", false, TY_F32);
    let (g_out, _) = k.storage("out", true, TY_F32);
    let g_n = k.uniform("n", TY_U32);
    let (i, g) = (k.local("i", TY_U32), k.local("g", TY_F32));
    let e = k.axis(Builtin::GlobalId, 0);
    let mut body = vec![Stmt::Local(i, e)];
    let (iv, n) = (k.get(i), k.g(g_n));
    let cond = k.bin(BinOp::Lt, iv, n);
    let iv = k.get(i);
    let gv = k.index(g_gate, TY_F32, iv);
    let (gl, neg) = (k.get(g), k.fl(-1.0));
    let ng = k.bin(BinOp::Mul, gl, neg);
    let ex = k.call(Builtin::Exp, ng);
    let one = k.fl(1.0);
    let den = k.bin(BinOp::Add, one, ex);
    let gl = k.get(g);
    let silu = k.bin(BinOp::Div, gl, den);
    let iv = k.get(i);
    let up = k.index(g_up, TY_F32, iv);
    let val = k.bin(BinOp::Mul, silu, up);
    let iv = k.get(i);
    let dst = k.index(g_out, TY_F32, iv);
    body.push(Stmt::If(cond, vec![Stmt::Local(g, gv), Stmt::Assign(dst, val)], Vec::new()));
    k.finish(body, [64, 1, 1])
}

pub fn silu_mul_sass() -> Result<(CompiledSass, ComputeLayout), NvError> {
    compile(silu_mul_ir()?)
}

/// The CPU's `silu_mul`. `exp` is taken as `exp2(x * log2 e)` in f64, the way the kernel
/// lowers it (`FMUL` by log2 e, `MUFU.EX2`): no `expf`, which MakepadOS's C library lacks.
pub fn silu_mul_cpu_ref(gate: &[f32], up: &[f32]) -> Vec<f32> {
    gate.iter().zip(up).map(|(&g, &u)| g / (1.0 + (-f64::from(g) * core::f64::consts::LOG2_E).exp2() as f32) * u).collect()
}

pub fn silu_mul_params(layout: &ComputeLayout, gate: GpuPtr, up: GpuPtr, out: GpuPtr, n: u32) -> Result<Vec<u8>, NvError> {
    layout_params(layout, &[("gate", gate.0), ("up", up.0), ("out", out.0), ("n", u64::from(n))])
}

/// The corner markers `fb_gradient` paints (64 x 64 each): top-left, top-right, bottom-left,
/// bottom-right, as `(r, g, b)`.
pub const FB_MARKERS: [(u8, u8, u8); 4] = [(0xE0, 0x30, 0x40), (0x20, 0xC8, 0x60), (0x30, 0x70, 0xF0), (0xF0, 0xC0, 0x20)];
pub const FB_MARKER_SIZE: u32 = 64;

/// One 32-bit pixel: bytes `[r, g, b, 0]` in memory for RGBX, `[b, g, r, 0]` for BGRX.
pub fn pack_pixel(r: u8, g: u8, b: u8, is_rgbx: bool) -> u32 {
    if is_rgbx {
        u32::from(r) | u32::from(g) << 8 | u32::from(b) << 16
    } else {
        u32::from(b) | u32::from(g) << 8 | u32::from(r) << 16
    }
}

/// What `fb_gradient` writes at `(x, y)` of a `w x h` frame.
pub fn fb_gradient_pixel(x: u32, y: u32, w: u32, h: u32, seed: u32, is_rgbx: bool) -> u32 {
    let m = FB_MARKER_SIZE;
    let (left, right, top, bottom) = (x < m, x >= w.saturating_sub(m), y < m, y >= h.saturating_sub(m));
    let marker = match (top, bottom, left, right) {
        (true, _, true, _) => Some(0),
        (true, _, false, true) => Some(1),
        (false, true, true, _) => Some(2),
        (false, true, false, true) => Some(3),
        _ => None,
    };
    let (r, g, b) = match marker {
        Some(i) => FB_MARKERS[i],
        None => (((x ^ seed) & 0xFF) as u8, (y & 0xFF) as u8, (((x + y) >> 2) & 0xFF) as u8),
    };
    pack_pixel(r, g, b, is_rgbx)
}

/// A 16 x 16-thread framebuffer shader: four 64 x 64 corner markers over a gradient
/// (`r = (x ^ seed) & 0xff, g = y & 0xff, b = ((x + y) >> 2) & 0xff`), RGBX or BGRX, into
/// `fb[y * stride + x]` for every pixel inside `width x height`.
pub fn fb_gradient_ir() -> Result<(IrModule, FuncId, ComputeLayout), NvError> {
    let mut k = Kb::new();
    let (g_fb, _) = k.storage("fb", true, TY_U32);
    let (g_w, g_h, g_stride, g_seed, g_rgbx) = (k.uniform("width", TY_U32), k.uniform("height", TY_U32), k.uniform("stride", TY_U32), k.uniform("seed", TY_U32), k.uniform("is_rgbx", TY_U32));
    let (x, y, r, g, b, px) = (k.local("x", TY_U32), k.local("y", TY_U32), k.local("r", TY_U32), k.local("g", TY_U32), k.local("b", TY_U32), k.local("px", TY_U32));
    let mut body = Vec::new();
    let e = k.axis(Builtin::GlobalId, 0);
    body.push(Stmt::Local(x, e));
    let e = k.axis(Builtin::GlobalId, 1);
    body.push(Stmt::Local(y, e));

    let mut inner = Vec::new();
    // The gradient.
    let (xv, seed) = (k.get(x), k.g(g_seed));
    let xs = k.bin(BinOp::BitXor, xv, seed);
    let ff = k.u(0xFF);
    let e = k.bin(BinOp::BitAnd, xs, ff);
    inner.push(Stmt::Local(r, e));
    let (yv, ff) = (k.get(y), k.u(0xFF));
    let e = k.bin(BinOp::BitAnd, yv, ff);
    inner.push(Stmt::Local(g, e));
    let (xv, yv) = (k.get(x), k.get(y));
    let s = k.bin(BinOp::Add, xv, yv);
    let two = k.u(2);
    let sh = k.bin(BinOp::Shr, s, two);
    let ff = k.u(0xFF);
    let e = k.bin(BinOp::BitAnd, sh, ff);
    inner.push(Stmt::Local(b, e));
    // The markers.
    let paint = |k: &mut Kb, (cr, cg, cb): (u8, u8, u8)| -> Vec<Stmt> {
        let mut v = Vec::new();
        for (l, c) in [(r, cr), (g, cg), (b, cb)] {
            let (dst, val) = (k.get(l), k.u(u32::from(c)));
            v.push(Stmt::Assign(dst, val));
        }
        v
    };
    let lt = |k: &mut Kb, l: LocalId, n: u32| -> ExprId {
        let (a, b) = (k.get(l), k.u(n));
        k.bin(BinOp::Lt, a, b)
    };
    // `l >= dim - 64`
    let ge_edge = |k: &mut Kb, l: LocalId, dim: GlobalId| -> ExprId {
        let (a, d, m) = (k.get(l), k.g(dim), k.u(FB_MARKER_SIZE));
        let edge = k.bin(BinOp::Sub, d, m);
        k.bin(BinOp::Ge, a, edge)
    };
    let top_left = paint(&mut k, FB_MARKERS[0]);
    let top_right = paint(&mut k, FB_MARKERS[1]);
    let bottom_left = paint(&mut k, FB_MARKERS[2]);
    let bottom_right = paint(&mut k, FB_MARKERS[3]);
    let (x_left, x_right) = (lt(&mut k, x, FB_MARKER_SIZE), ge_edge(&mut k, x, g_w));
    let top_row = vec![Stmt::If(x_left, top_left, vec![Stmt::If(x_right, top_right, Vec::new())])];
    let (x_left, x_right) = (lt(&mut k, x, FB_MARKER_SIZE), ge_edge(&mut k, x, g_w));
    let bottom_row = vec![Stmt::If(x_left, bottom_left, vec![Stmt::If(x_right, bottom_right, Vec::new())])];
    let (y_top, y_bottom) = (lt(&mut k, y, FB_MARKER_SIZE), ge_edge(&mut k, y, g_h));
    inner.push(Stmt::If(y_top, top_row, vec![Stmt::If(y_bottom, bottom_row, Vec::new())]));
    // The packing.
    let pack = |k: &mut Kb, lo: LocalId, hi: LocalId| -> ExprId {
        let (gv, c8, lov, hiv, c16) = (k.get(g), k.u(8), k.get(lo), k.get(hi), k.u(16));
        let gs = k.bin(BinOp::Shl, gv, c8);
        let hs = k.bin(BinOp::Shl, hiv, c16);
        let a = k.bin(BinOp::BitOr, lov, gs);
        k.bin(BinOp::BitOr, a, hs)
    };
    let zero = k.u(0);
    inner.push(Stmt::Local(px, zero));
    let (flag, z) = (k.g(g_rgbx), k.u(0));
    let is_rgbx = k.bin(BinOp::Ne, flag, z);
    let (rgbx, bgrx) = (pack(&mut k, r, b), pack(&mut k, b, r));
    let (d1, d2) = (k.get(px), k.get(px));
    inner.push(Stmt::If(is_rgbx, vec![Stmt::Assign(d1, rgbx)], vec![Stmt::Assign(d2, bgrx)]));
    let (yv, st, xv) = (k.get(y), k.g(g_stride), k.get(x));
    let row = k.bin(BinOp::Mul, yv, st);
    let at = k.bin(BinOp::Add, row, xv);
    let dst = k.index(g_fb, TY_U32, at);
    let pv = k.get(px);
    inner.push(Stmt::Assign(dst, pv));

    let (xv, w) = (k.get(x), k.g(g_w));
    let in_x = k.bin(BinOp::Lt, xv, w);
    let (yv, h) = (k.get(y), k.g(g_h));
    let in_y = k.bin(BinOp::Lt, yv, h);
    body.push(Stmt::If(in_x, vec![Stmt::If(in_y, inner, Vec::new())], Vec::new()));
    k.finish(body, [16, 16, 1])
}

pub fn fb_gradient_sass() -> Result<(CompiledSass, ComputeLayout), NvError> {
    compile(fb_gradient_ir()?)
}

/// `fb_gradient`'s parameters; the grid for a `width x height` frame is
/// `[width.div_ceil(16), height.div_ceil(16), 1]`.
pub fn fb_gradient_params(layout: &ComputeLayout, fb: GpuPtr, width: u32, height: u32, stride_pixels: u32, seed: u32, is_rgbx: bool) -> Result<Vec<u8>, NvError> {
    layout_params(
        layout,
        &[("fb", fb.0), ("width", u64::from(width)), ("height", u64::from(height)), ("stride", u64::from(stride_pixels)), ("seed", u64::from(seed)), ("is_rgbx", u64::from(is_rgbx))],
    )
}

// ---------------------------------------------------------------------------------------------
// Slice 4A: the window manager's compositor kernels (integer only, 16 x 16 workgroups)
// ---------------------------------------------------------------------------------------------

/// One `0x00RRGGBB` pixel of `src` over `dst` at `alpha` (0..=255), per channel
/// `t = s * a + d * (255 - a) + 128; ((t + (t >> 8)) >> 8)`: the exact rounded division by 255,
/// so `alpha == 255` gives `src` and `alpha == 0` gives `dst` (both without their top byte).
/// `wm_blend_rect` computes the same integers on the GPU, bit for bit. Channel-order symmetric,
/// so it holds for `0x00BBGGRR` too.
pub const fn wm_blend_pixel(src: u32, dst: u32, alpha: u8) -> u32 {
    const fn blend_ch(src: u32, dst: u32, a: u32, inv: u32, shift: u32) -> u32 {
        let s = (src >> shift) & 0xFF;
        let d = (dst >> shift) & 0xFF;
        let t = s * a + d * inv + 128;
        ((t + (t >> 8)) >> 8) << shift
    }
    let a = alpha as u32;
    let inv = 255 - a;
    blend_ch(src, dst, a, inv, 0) | blend_ch(src, dst, a, inv, 8) | blend_ch(src, dst, a, inv, 16)
}

/// Workgroup edge of both compositor kernels; the grid for a `width x height` rectangle is
/// `[width.div_ceil(16), height.div_ceil(16), 1]`.
pub const WM_KERNEL_WG: u32 = 16;

/// `dst[(dst_y + y) * dst_stride + dst_x + x] = color` for every `x < width, y < height`:
/// ```text
/// wm_fill_rect: { workgroup_size: [16, 16, 1], dst: buffer_rw(u32), dst_x, dst_y, dst_stride,
///                 width, height, color: uniform(u32),
///   main: fn() { let x = global_id().x  let y = global_id().y
///     if x < width { if y < height { dst[(dst_y + y) * dst_stride + dst_x + x] = color } } } }
/// ```
pub fn wm_fill_rect_ir() -> Result<(IrModule, FuncId, ComputeLayout), NvError> {
    let mut k = Kb::new();
    let (g_dst, _) = k.storage("dst", true, TY_U32);
    let [g_dx, g_dy, g_ds, g_w, g_h, g_c] = ["dst_x", "dst_y", "dst_stride", "width", "height", "color"].map(|n| k.uniform(n, TY_U32));
    let (x, y) = (k.local("x", TY_U32), k.local("y", TY_U32));
    let mut body = Vec::new();
    let e = k.axis(Builtin::GlobalId, 0);
    body.push(Stmt::Local(x, e));
    let e = k.axis(Builtin::GlobalId, 1);
    body.push(Stmt::Local(y, e));
    let at = wm_index(&mut k, x, y, g_dx, g_dy, g_ds);
    let dst = k.index(g_dst, TY_U32, at);
    let c = k.g(g_c);
    let inner = vec![Stmt::Assign(dst, c)];
    body.push(wm_guard(&mut k, x, y, g_w, g_h, inner));
    k.finish(body, [WM_KERNEL_WG, WM_KERNEL_WG, 1])
}

/// `(base_y + y) * stride + base_x + x`.
fn wm_index(k: &mut Kb, x: LocalId, y: LocalId, base_x: GlobalId, base_y: GlobalId, stride: GlobalId) -> ExprId {
    let (by, yv) = (k.g(base_y), k.get(y));
    let row = k.bin(BinOp::Add, by, yv);
    let st = k.g(stride);
    let row = k.bin(BinOp::Mul, row, st);
    let (bx, xv) = (k.g(base_x), k.get(x));
    let col = k.bin(BinOp::Add, bx, xv);
    k.bin(BinOp::Add, row, col)
}

/// `if x < width { if y < height { inner } }`.
fn wm_guard(k: &mut Kb, x: LocalId, y: LocalId, width: GlobalId, height: GlobalId, inner: Vec<Stmt>) -> Stmt {
    let (xv, w) = (k.get(x), k.g(width));
    let in_x = k.bin(BinOp::Lt, xv, w);
    let (yv, h) = (k.get(y), k.g(height));
    let in_y = k.bin(BinOp::Lt, yv, h);
    Stmt::If(in_x, vec![Stmt::If(in_y, inner, Vec::new())], Vec::new())
}

pub fn wm_fill_rect_sass() -> Result<(CompiledSass, ComputeLayout), NvError> {
    compile(wm_fill_rect_ir()?)
}

/// `wm_fill_rect`'s parameters (`dst_stride` in pixels).
pub fn wm_fill_rect_params(layout: &ComputeLayout, dst: GpuPtr, dst_x: u32, dst_y: u32, dst_stride: u32, width: u32, height: u32, color: u32) -> Result<Vec<u8>, NvError> {
    layout_params(
        layout,
        &[("dst", dst.0), ("dst_x", u64::from(dst_x)), ("dst_y", u64::from(dst_y)), ("dst_stride", u64::from(dst_stride)), ("width", u64::from(width)), ("height", u64::from(height)), ("color", u64::from(color))],
    )
}

/// `wm_blend_pixel` of a `width x height` rectangle of `src` (from `(src_x, src_y)`, rows
/// `src_stride` pixels apart) over `dst` (at `(dst_x, dst_y)`, `dst_stride`), in place:
/// ```text
/// wm_blend_rect: { workgroup_size: [16, 16, 1], src: buffer(u32), dst: buffer_rw(u32),
///                  src_x, src_y, src_stride, dst_x, dst_y, dst_stride, width, height,
///                  alpha: uniform(u32),
///   main: fn() { let x = global_id().x  let y = global_id().y
///     if x < width { if y < height {
///       let s = src[(src_y + y) * src_stride + src_x + x]
///       let di = (dst_y + y) * dst_stride + dst_x + x  let d = dst[di]
///       let a = alpha  let inv = 255 - a
///       dst[di] = ch(0) | ch(8) | ch(16) } } } }   // ch: wm_blend_pixel's channel
/// ```
pub fn wm_blend_rect_ir() -> Result<(IrModule, FuncId, ComputeLayout), NvError> {
    let mut k = Kb::new();
    let (g_src, _) = k.storage("src", false, TY_U32);
    let (g_dst, _) = k.storage("dst", true, TY_U32);
    let [g_sx, g_sy, g_ss, g_dx, g_dy, g_ds, g_w, g_h, g_a] = ["src_x", "src_y", "src_stride", "dst_x", "dst_y", "dst_stride", "width", "height", "alpha"].map(|n| k.uniform(n, TY_U32));
    let (x, y) = (k.local("x", TY_U32), k.local("y", TY_U32));
    let (sp, di, dp, a, inv, out) = (k.local("s", TY_U32), k.local("di", TY_U32), k.local("d", TY_U32), k.local("a", TY_U32), k.local("inv", TY_U32), k.local("out", TY_U32));
    let mut body = Vec::new();
    let e = k.axis(Builtin::GlobalId, 0);
    body.push(Stmt::Local(x, e));
    let e = k.axis(Builtin::GlobalId, 1);
    body.push(Stmt::Local(y, e));

    let mut inner = Vec::new();
    let si = wm_index(&mut k, x, y, g_sx, g_sy, g_ss);
    let e = k.index(g_src, TY_U32, si);
    inner.push(Stmt::Local(sp, e));
    let e = wm_index(&mut k, x, y, g_dx, g_dy, g_ds);
    inner.push(Stmt::Local(di, e));
    let div = k.get(di);
    let e = k.index(g_dst, TY_U32, div);
    inner.push(Stmt::Local(dp, e));
    let e = k.g(g_a);
    inner.push(Stmt::Local(a, e));
    let (c255, av) = (k.u(255), k.get(a));
    let e = k.bin(BinOp::Sub, c255, av);
    inner.push(Stmt::Local(inv, e));
    // One channel: t = s * a + d * inv + 128 into a local, then ((t + (t >> 8)) >> 8) << shift.
    let ch = |k: &mut Kb, inner: &mut Vec<Stmt>, t: LocalId, shift: u32| -> ExprId {
        let byte = |k: &mut Kb, l: LocalId| -> ExprId {
            let (v, sh) = (k.get(l), k.u(shift));
            let v = k.bin(BinOp::Shr, v, sh);
            let ff = k.u(0xFF);
            k.bin(BinOp::BitAnd, v, ff)
        };
        let (s, av) = (byte(k, sp), k.get(a));
        let sa = k.bin(BinOp::Mul, s, av);
        let (d, iv) = (byte(k, dp), k.get(inv));
        let dv = k.bin(BinOp::Mul, d, iv);
        let e = k.bin(BinOp::Add, sa, dv);
        let half = k.u(128);
        let e = k.bin(BinOp::Add, e, half);
        inner.push(Stmt::Local(t, e));
        let (tv, tv2, c8) = (k.get(t), k.get(t), k.u(8));
        let hi = k.bin(BinOp::Shr, tv2, c8);
        let sum = k.bin(BinOp::Add, tv, hi);
        let c8 = k.u(8);
        let q = k.bin(BinOp::Shr, sum, c8);
        let sh = k.u(shift);
        k.bin(BinOp::Shl, q, sh)
    };
    let (t0, t1, t2) = (k.local("t0", TY_U32), k.local("t1", TY_U32), k.local("t2", TY_U32));
    let c0 = ch(&mut k, &mut inner, t0, 0);
    let c1 = ch(&mut k, &mut inner, t1, 8);
    let c2 = ch(&mut k, &mut inner, t2, 16);
    let e = k.bin(BinOp::BitOr, c0, c1);
    let e = k.bin(BinOp::BitOr, e, c2);
    inner.push(Stmt::Local(out, e));
    let div = k.get(di);
    let dst = k.index(g_dst, TY_U32, div);
    let ov = k.get(out);
    inner.push(Stmt::Assign(dst, ov));
    body.push(wm_guard(&mut k, x, y, g_w, g_h, inner));
    k.finish(body, [WM_KERNEL_WG, WM_KERNEL_WG, 1])
}

pub fn wm_blend_rect_sass() -> Result<(CompiledSass, ComputeLayout), NvError> {
    compile(wm_blend_rect_ir()?)
}

/// `wm_blend_rect`'s parameters (strides in pixels, `alpha` 0..=255).
pub fn wm_blend_rect_params(
    layout: &ComputeLayout,
    src: GpuPtr,
    dst: GpuPtr,
    src_x: u32,
    src_y: u32,
    src_stride: u32,
    dst_x: u32,
    dst_y: u32,
    dst_stride: u32,
    width: u32,
    height: u32,
    alpha: u32,
) -> Result<Vec<u8>, NvError> {
    layout_params(
        layout,
        &[
            ("src", src.0),
            ("dst", dst.0),
            ("src_x", u64::from(src_x)),
            ("src_y", u64::from(src_y)),
            ("src_stride", u64::from(src_stride)),
            ("dst_x", u64::from(dst_x)),
            ("dst_y", u64::from(dst_y)),
            ("dst_stride", u64::from(dst_stride)),
            ("width", u64::from(width)),
            ("height", u64::from(height)),
            ("alpha", u64::from(alpha)),
        ],
    )
}

// ---------------------------------------------------------------------------------------------
// Slice 4B: a rounded UI card (integer only, 16 x 16 workgroups) and the hostile probe container
// ---------------------------------------------------------------------------------------------

/// The card's canvas margin, and the radius of its rounded corners.
pub const CARD_MARGIN: u32 = 16;
pub const CARD_RADIUS: u32 = 16;
pub const CARD_CANVAS_BG: u32 = 0x0014_1922;
pub const CARD_BODY_BG: u32 = 0x001E_2533;
pub const CARD_TRACK_BG: u32 = 0x001E_293B;
pub const CARD_ACCENT_IDLE: u32 = 0x0038_BDF8;
pub const CARD_ACCENT_ACTIVE: u32 = 0x00F5_9E0B;
/// The pulse band's colour without its animated green bits.
pub const CARD_PULSE_BASE: u32 = 0x0018_2436;
/// The inner corner box starts this far in (margin plus radius).
const CARD_INNER: u32 = CARD_MARGIN + CARD_RADIUS;
/// The progress bar's and the pulse band's rows.
const CARD_PROGRESS_ROWS: (u32, u32) = (80, 104);
const CARD_PULSE_ROWS: (u32, u32) = (140, 156);

/// One pixel of the card at `(x, y)` in a `width x height` frame (all wrapping u32):
/// the squared distance `d2` to the inner corner box `[32, w-32) x [32, h-32)`, then in order
/// - `x < 16 || x >= w-16 || y < 16 || y >= h-16 || d2 > 256`: `CARD_CANVAS_BG`;
/// - `d2 > 196 || x < 18 || x >= w-18 || y < 18 || y >= h-18`: `accent` (a 2 px rounded border);
/// - `32 <= x < w-32 && 80 <= y < 104`: `accent` left of `32 + progress_px`, else `CARD_TRACK_BG`;
/// - `32 <= x < w-32 && 140 <= y < 156`: `0x0018_2436 | (((x + pulse) & 0x3F) << 8)`;
/// - else `CARD_BODY_BG`.
///
/// `wm_sdf_card` computes the same integers on the GPU, bit for bit.
pub fn wm_sdf_card_pixel(x: u32, y: u32, width: u32, height: u32, accent: u32, progress_px: u32, pulse: u32) -> u32 {
    let (er, eb) = (width.wrapping_sub(CARD_INNER), height.wrapping_sub(CARD_INNER));
    let dist = |v: u32, end: u32| if v < CARD_INNER { CARD_INNER - v } else if v >= end { v.wrapping_sub(end).wrapping_add(1) } else { 0 };
    let (dx, dy) = (dist(x, er), dist(y, eb));
    let d2 = dx.wrapping_mul(dx).wrapping_add(dy.wrapping_mul(dy));
    let edge = |m: u32| x < m || x >= width.wrapping_sub(m) || y < m || y >= height.wrapping_sub(m);
    let r_out = CARD_RADIUS * CARD_RADIUS;
    let r_in = (CARD_RADIUS - 2) * (CARD_RADIUS - 2);
    let in_cols = x >= CARD_INNER && x < er;
    if edge(CARD_MARGIN) || d2 > r_out {
        CARD_CANVAS_BG
    } else if d2 > r_in || edge(CARD_MARGIN + 2) {
        accent
    } else if in_cols && y >= CARD_PROGRESS_ROWS.0 && y < CARD_PROGRESS_ROWS.1 {
        if x < CARD_INNER.wrapping_add(progress_px) { accent } else { CARD_TRACK_BG }
    } else if in_cols && y >= CARD_PULSE_ROWS.0 && y < CARD_PULSE_ROWS.1 {
        CARD_PULSE_BASE | ((x.wrapping_add(pulse) & 0x3F) << 8)
    } else {
        CARD_BODY_BG
    }
}

/// `wm_sdf_card_pixel` for every pixel of a `width x height` frame into `fb[y * stride + x]`:
/// ```text
/// wm_sdf_card: { workgroup_size: [16, 16, 1], fb: buffer_rw(u32), width, height, stride,
///                accent, progress, pulse: uniform(u32),
///   main: fn() { let x = global_id().x  let y = global_id().y
///     if x < width { if y < height {
///       let er = width - 32  let eb = height - 32
///       let dx = 0  if x < 32 { dx = 32 - x } else { if x >= er { dx = x - er + 1 } }
///       let dy = 0  if y < 32 { dy = 32 - y } else { if y >= eb { dy = y - eb + 1 } }
///       let d2 = dx * dx + dy * dy
///       let px = BODY
///       if 32 <= x < er { if 140 <= y < 156 { px = PULSE | (((x + pulse) & 63) << 8) } }
///       if 32 <= x < er { if 80 <= y < 104 { px = TRACK  if x < 32 + progress { px = accent } } }
///       if d2 > 196 { px = accent }  if x < 18 { px = accent } ... (each edge)
///       if d2 > 256 { px = CANVAS }  if x < 16 { px = CANVAS } ... (each edge)
///       fb[y * stride + x] = px } } } }
/// ```
/// The rules apply lowest priority first, so the last one that holds wins; every `||` of the
/// reference is one `if` per term and every `&&` a nested `if`, so the kernel needs only
/// integer compares, adds, multiplies, shifts and masks.
pub fn wm_sdf_card_ir() -> Result<(IrModule, FuncId, ComputeLayout), NvError> {
    let mut k = Kb::new();
    let (g_fb, _) = k.storage("fb", true, TY_U32);
    let [g_w, g_h, g_stride, g_accent, g_progress, g_pulse] = ["width", "height", "stride", "accent", "progress", "pulse"].map(|n| k.uniform(n, TY_U32));
    let (x, y) = (k.local("x", TY_U32), k.local("y", TY_U32));
    let (er, eb, dx, dy, d2, px) = (k.local("er", TY_U32), k.local("eb", TY_U32), k.local("dx", TY_U32), k.local("dy", TY_U32), k.local("d2", TY_U32), k.local("px", TY_U32));
    let mut body = Vec::new();
    let e = k.axis(Builtin::GlobalId, 0);
    body.push(Stmt::Local(x, e));
    let e = k.axis(Builtin::GlobalId, 1);
    body.push(Stmt::Local(y, e));

    let mut inner = Vec::new();
    for (l, dim) in [(er, g_w), (eb, g_h)] {
        let (d, c) = (k.g(dim), k.u(CARD_INNER));
        let e = k.bin(BinOp::Sub, d, c);
        inner.push(Stmt::Local(l, e));
    }
    // `d = v < 32 ? 32 - v : (v >= end ? v - end + 1 : 0)`.
    for (d, v, end) in [(dx, x, er), (dy, y, eb)] {
        let zero = k.u(0);
        inner.push(Stmt::Local(d, zero));
        let (c, vv) = (k.u(CARD_INNER), k.get(v));
        let near = k.bin(BinOp::Sub, c, vv);
        let dst = k.get(d);
        let lo = vec![Stmt::Assign(dst, near)];
        let (vv, ev) = (k.get(v), k.get(end));
        let far = k.bin(BinOp::Sub, vv, ev);
        let one = k.u(1);
        let far = k.bin(BinOp::Add, far, one);
        let dst = k.get(d);
        let hi = vec![Stmt::Assign(dst, far)];
        let (vv, ev) = (k.get(v), k.get(end));
        let past = k.bin(BinOp::Ge, vv, ev);
        let (vv, c) = (k.get(v), k.u(CARD_INNER));
        let before = k.bin(BinOp::Lt, vv, c);
        inner.push(Stmt::If(before, lo, vec![Stmt::If(past, hi, Vec::new())]));
    }
    let (a, b) = (k.get(dx), k.get(dx));
    let xx = k.bin(BinOp::Mul, a, b);
    let (a, b) = (k.get(dy), k.get(dy));
    let yy = k.bin(BinOp::Mul, a, b);
    let e = k.bin(BinOp::Add, xx, yy);
    inner.push(Stmt::Local(d2, e));
    let e = k.u(CARD_BODY_BG);
    inner.push(Stmt::Local(px, e));

    // `px = value` as one statement.
    let set = |k: &mut Kb, value: ExprId| -> Stmt {
        let dst = k.get(px);
        Stmt::Assign(dst, value)
    };
    // `32 <= x < er && lo <= y < hi { then }` as nested ifs.
    let band = |k: &mut Kb, (lo, hi): (u32, u32), then: Vec<Stmt>| -> Stmt {
        let (yv, c) = (k.get(y), k.u(hi));
        let below = k.bin(BinOp::Lt, yv, c);
        let (yv, c) = (k.get(y), k.u(lo));
        let above = k.bin(BinOp::Ge, yv, c);
        let (xv, ev) = (k.get(x), k.get(er));
        let left_of_end = k.bin(BinOp::Lt, xv, ev);
        let (xv, c) = (k.get(x), k.u(CARD_INNER));
        let right_of_start = k.bin(BinOp::Ge, xv, c);
        let rows = Stmt::If(above, vec![Stmt::If(below, then, Vec::new())], Vec::new());
        Stmt::If(right_of_start, vec![Stmt::If(left_of_end, vec![rows], Vec::new())], Vec::new())
    };
    // The pulse band.
    let (xv, pv) = (k.get(x), k.g(g_pulse));
    let e = k.bin(BinOp::Add, xv, pv);
    let m = k.u(0x3F);
    let e = k.bin(BinOp::BitAnd, e, m);
    let c8 = k.u(8);
    let e = k.bin(BinOp::Shl, e, c8);
    let base = k.u(CARD_PULSE_BASE);
    let e = k.bin(BinOp::BitOr, base, e);
    let then = vec![set(&mut k, e)];
    inner.push(band(&mut k, CARD_PULSE_ROWS, then));
    // The progress bar: the track, then the accent left of `32 + progress`.
    let track = k.u(CARD_TRACK_BG);
    let mut then = vec![set(&mut k, track)];
    let (c, pr) = (k.u(CARD_INNER), k.g(g_progress));
    let end = k.bin(BinOp::Add, c, pr);
    let xv = k.get(x);
    let filled = k.bin(BinOp::Lt, xv, end);
    let accent = k.g(g_accent);
    then.push(Stmt::If(filled, vec![set(&mut k, accent)], Vec::new()));
    inner.push(band(&mut k, CARD_PROGRESS_ROWS, then));
    // The border, then the canvas: `d2 > r2` or within `m` of an edge.
    let outside = |k: &mut Kb, inner: &mut Vec<Stmt>, r2: u32, m: u32, value: &dyn Fn(&mut Kb) -> ExprId| {
        let (dv, c) = (k.get(d2), k.u(r2));
        let far = k.bin(BinOp::Gt, dv, c);
        let v = value(k);
        inner.push(Stmt::If(far, vec![set(k, v)], Vec::new()));
        for (l, dim) in [(x, g_w), (y, g_h)] {
            let (lv, c) = (k.get(l), k.u(m));
            let low = k.bin(BinOp::Lt, lv, c);
            let v = value(k);
            inner.push(Stmt::If(low, vec![set(k, v)], Vec::new()));
            let (lv, d, c) = (k.get(l), k.g(dim), k.u(m));
            let edge = k.bin(BinOp::Sub, d, c);
            let high = k.bin(BinOp::Ge, lv, edge);
            let v = value(k);
            inner.push(Stmt::If(high, vec![set(k, v)], Vec::new()));
        }
    };
    let r_in = (CARD_RADIUS - 2) * (CARD_RADIUS - 2);
    outside(&mut k, &mut inner, r_in, CARD_MARGIN + 2, &|k: &mut Kb| k.g(g_accent));
    outside(&mut k, &mut inner, CARD_RADIUS * CARD_RADIUS, CARD_MARGIN, &|k: &mut Kb| k.u(CARD_CANVAS_BG));

    let (yv, st, xv) = (k.get(y), k.g(g_stride), k.get(x));
    let row = k.bin(BinOp::Mul, yv, st);
    let at = k.bin(BinOp::Add, row, xv);
    let dst = k.index(g_fb, TY_U32, at);
    let pv = k.get(px);
    inner.push(Stmt::Assign(dst, pv));
    body.push(wm_guard(&mut k, x, y, g_w, g_h, inner));
    k.finish(body, [WM_KERNEL_WG, WM_KERNEL_WG, 1])
}

pub fn wm_sdf_card_sass() -> Result<(CompiledSass, ComputeLayout), NvError> {
    compile(wm_sdf_card_ir()?)
}

/// `wm_sdf_card`'s parameters (`stride` in pixels); the grid for a `width x height` frame is
/// `[width.div_ceil(16), height.div_ceil(16), 1]`.
pub fn wm_sdf_card_params(layout: &ComputeLayout, fb: GpuPtr, width: u32, height: u32, stride: u32, accent_color: u32, progress_px: u32, pulse: u32) -> Result<Vec<u8>, NvError> {
    layout_params(
        layout,
        &[
            ("fb", fb.0),
            ("width", u64::from(width)),
            ("height", u64::from(height)),
            ("stride", u64::from(stride)),
            ("accent", u64::from(accent_color)),
            ("progress", u64::from(progress_px)),
            ("pulse", u64::from(pulse)),
        ],
    )
}

/// The hostile probe: `canary_sass(value)` (stores `value` at the address in its parameter
/// block) in an MKPSASS1 container whose one 8-byte slot `addr` is declared a plain scalar.
/// It passes `NvKernelBinary::validate`, and a bridge that checks only buffer slots against a
/// domain's own allocations lets any address through: only the GPU's page tables stop it.
pub fn hostile_poke_kernel_binary(value: u32) -> Result<NvKernelBinary, NvError> {
    let sass = canary_sass(value)?;
    let desc = sass.to_qmd_desc().map_err(NvError::SassCompile)?;
    let slots = vec![ParamSlotDesc { name: "addr".into(), offset: 0, size: 8, kind: ParamSlotKind::ParamScalar }];
    let bin = NvKernelBinary { arch: sass.arch, entry_name: sass.entry_name.clone(), desc, slots, code_bytes: sass.code_bytes() };
    bin.validate()?;
    Ok(bin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regs::*;
    use crate::transport::SimNvTransport;
    use crate::{GpuArch, NvConfig};

    /// `vec_add` through the Splash compiler, as Slice 3A's tests lower it.
    fn splash_vec_add_sass() -> CompiledSass {
        use makepad_script::shader::{ShaderMode, ShaderType};
        use makepad_script::shader_lower::IrFnCompiler;
        use makepad_script::shader_output::ShaderOutput;
        use makepad_script::*;
        let src = "{\n    vec_add: {\n        workgroup_size: 256\n        a: shader.buffer(f32)\n        b: shader.buffer(f32)\n        c: shader.buffer_rw(f32)\n        n: shader.uniform(u32)\n        main: fn() {\n            let i = global_id().x\n            if i < self.n { self.c[i] = self.a[i] + self.b[i] }\n        }\n    }\n}";
        let mut host = ScriptVmHost::new(0i32, ());
        let mut vm = ScriptVm { host: host.host_context(), bx: Box::new(ScriptVmBase::new()) };
        vm.capture_errors();
        let code = format!("use mod.pod.*\nuse mod.math.*\nuse mod.shader\n{src}");
        let value = vm.with_instruction_limit(50_000_000, |vm| vm.eval(ScriptMod::new("", "", "test.splash", 0, 0, &code, &[])));
        let doc = value.as_object().expect("the document evaluates");
        let kernel = vm.bx.heap.value(doc, LiveId::from_str("vec_add").into(), NoTrap).as_object().unwrap();
        let mut output = ShaderOutput::default();
        output.compiled.use_vulkan = true;
        output.mode = ShaderMode::Compute;
        let main = vm.bx.heap.object_method(kernel, id!(main).into(), vm.thread().trap.pass()).as_object().unwrap();
        let (_, main) = IrFnCompiler::compile_shader_def(&mut vm, &mut output, NoTrap, id!(main), main, ShaderType::IoSelf(kernel), vec![]);
        assert!(!output.compiled.has_errors, "{}", output.compiled.errors.join("\n"));
        output.compiled.ir.refresh_struct_names(&vm.bx.heap);
        let mut ir = output.compiled.ir.clone();
        ir.workgroup = [256, 1, 1];
        let entry = build_compute_entry(&mut ir, main.unwrap());
        prune_const_ifs(&mut ir, entry);
        let layout = compute_target_layout(&ir, ComputeTarget::Ptx).unwrap();
        compile_ir(&ir, entry, &layout, CompileOptions::default()).unwrap()
    }

    #[test]
    fn sim_blackwell_end_to_end_sass_vec_add_and_zero_dma_leak() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).expect("the Mock-Blackwell boots");
        let info = dev.info().clone();
        assert_eq!((info.pci.vendor_id, info.pci.device_id, info.boot42, info.arch), (0x10DE, 0x2B85, MOCK_GB202_BOOT42, GpuArch::BlackwellGb20x));
        assert_eq!((info.cc_major, info.cc_minor, info.vram_bytes), (12, 0, 16 << 20));
        assert_eq!(
            (info.compute_class, info.copy_class, info.gpfifo_class, info.usermode_class),
            (BLACKWELL_COMPUTE_B, BLACKWELL_DMA_COPY_B, BLACKWELL_CHANNEL_GPFIFO_A, BLACKWELL_USERMODE_A),
            "the best class of each list"
        );
        let stats = dev.rpc_stats();
        assert!(stats.sequencer_ops >= 6 && stats.events >= 2, "the sequencer ran and INIT_DONE arrived: {stats:?}");
        assert!(dev.gsp_logs().contains("LOGINIT: GSP-FMC"), "the GSP wrote its boot line: {}", dev.gsp_logs());

        // The hand-built IR compiles to the very words the Splash source does.
        let (_, _, layout) = vec_add_ir().unwrap();
        let sass = vec_add_sass().unwrap();
        assert_eq!(sass.words, splash_vec_add_sass().words, "hand-built vec_add == Splash vec_add, word for word");

        let n = 1025u32;
        let (a, b) = vec_add_inputs(n);
        let k = dev.upload_sass(&sass).unwrap();
        let bytes = 4 * u64::from(n);
        let (pa, pb, pc) = (dev.alloc_vram(bytes, 256).unwrap(), dev.alloc_vram(bytes, 256).unwrap(), dev.alloc_vram(bytes + 64, 256).unwrap());
        dev.dma_h2d(pa, &f32_bytes(&a)).unwrap();
        dev.dma_h2d(pb, &f32_bytes(&b)).unwrap();
        let f = dev.memset32(pc, 0x7FC0_DEAD, n + 16).unwrap();
        dev.wait_fence(f, 1000).unwrap();
        let params = vec_add_params(&layout, pc, pa, pb, n).unwrap();
        let fence = dev.launch_kernel(&k, [n.div_ceil(256), 1, 1], &params).unwrap();
        dev.wait_fence(fence, 1000).unwrap();
        let mut out = vec![0u8; bytes as usize + 64];
        dev.dma_d2h(&mut out, pc).unwrap();
        for i in 0..n as usize {
            let got = f32::from_le_bytes(out[4 * i..4 * i + 4].try_into().unwrap());
            assert_eq!(got.to_bits(), (a[i] + b[i]).to_bits(), "c[{i}]");
        }
        assert!(out[bytes as usize..].chunks(4).all(|w| w == 0x7FC0_DEADu32.to_le_bytes()), "threads past n wrote nothing");
        let exec = tx.with_hw(|hw, _| hw.stats);
        assert_eq!(exec.ctas, 5, "ceil(1025 / 256) CTAs ran");
        assert_eq!(exec.threads, 5 * 256);
        assert!(exec.sass_insts > 5 * 256 * 5, "the SASS ran: {exec:?}");

        for p in [pa, pb, pc] {
            dev.free_vram(p).unwrap();
        }
        dev.free_kernel(k).unwrap();
        assert_eq!(dev.vram_live_allocs(), 0);
        dev.shutdown().expect("a clean shutdown");
        assert_eq!(tx.live_dma_allocs(), 0, "every DMA buffer went back");
        let (objects, halted) = tx.with_hw(|hw, _| (hw.rm_object_count(), hw.gsp_halted()));
        assert_eq!((objects, halted), (0, true), "GSP-RM holds no objects and the core is halted");
    }

    #[test]
    fn sim_blackwell_negative_control_rejects_corrupted_gmmu_and_mutated_sass() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let sass = canary_sass(0x1337_BEEF).unwrap();
        let k = dev.upload_sass(&sass).unwrap();
        let out = dev.alloc_vram(4, 4).unwrap();
        let run = |dev: &mut NvDevice<SimNvTransport>, dst: GpuPtr| -> Result<u32, NvError> {
            let f = dev.launch_kernel(&k, [1, 1, 1], &dst.0.to_le_bytes())?;
            dev.wait_fence(f, 1000)?;
            let mut v = [0u8; 4];
            dev.dma_d2h(&mut v, out)?;
            Ok(u32::from_le_bytes(v))
        };
        assert_eq!(run(&mut dev, out), Ok(0x1337_BEEF), "the canary's constant came back");

        // Patch the MOV's immediate in VRAM through BAR1: the output moves by the same delta,
        // so the words that ran are the words that were uploaded.
        let w = canary_imm_word(&sass, 0x1337_BEEF).expect("the canary's MOV 0x1337beef");
        let delta = 0x0102_0304u32;
        let at = dev.bar1_offset(GpuPtr(k.program_va.0 + 16 * w as u64)).unwrap() + 4;
        tx.bar1_write(at, &(0x1337_BEEFu32 + delta).to_le_bytes()).unwrap();
        assert_eq!(run(&mut dev, out), Ok(0x1337_BEEF + delta), "the patched immediate reached the output");

        // A store to an address the VAS does not map faults the channel; nothing passes silently.
        let unmapped = GpuPtr(0xDEAD_0000_0000);
        assert_eq!(dev.gpu_va_walk(unmapped.0), None);
        assert_eq!(run(&mut dev, unmapped), Err(NvError::Mmu("the channel stopped on a GPU MMU fault")));
        assert_eq!(dev.fault_va(), Some(unmapped.0), "RC_TRIGGERED named the faulting address");
        assert!(dev.launch_kernel(&k, [1, 1, 1], &out.0.to_le_bytes()).is_err(), "a faulted channel takes no more work");
        assert_eq!(tx.with_hw(|hw, _| hw.stats.mmu_faults), 1);

        dev.shutdown().expect("shutdown after a fault still frees everything");
        assert_eq!(tx.live_dma_allocs(), 0);
        assert_eq!(tx.with_hw(|hw, _| hw.rm_object_count()), 0);
    }

    #[test]
    fn fb_gradient_2d_workgroup_and_2d_ce_blit_exact() {
        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let (sass, layout) = fb_gradient_sass().unwrap();
        assert_eq!(sass.workgroup, [16, 16, 1]);
        let k = dev.upload_sass(&sass).unwrap();
        // A frame whose width is not a multiple of 16 (the edge CTAs guard) and big enough
        // for all four markers and a gradient between them.
        let (w, h, stride, seed) = (150u32, 140u32, 160u32, 0x5Au32);
        let fb_bytes = 4 * stride * h;
        let fb = dev.alloc_vram(u64::from(fb_bytes), 256).unwrap();
        let pitch = 4 * w + 64;
        let pinned = dev.alloc_pinned((pitch * h) as usize, 0).unwrap();
        for is_rgbx in [false, true] {
            let f = dev.memset32(fb, 0xDEAD_BEEF, stride * h).unwrap();
            dev.wait_fence(f, 1000).unwrap();
            dev.pinned_write(pinned.id, 0, &vec![0xEE; (pitch * h) as usize]).unwrap();
            let params = fb_gradient_params(&layout, fb, w, h, stride, seed, is_rgbx).unwrap();
            let f = dev.launch_kernel(&k, [w.div_ceil(16), h.div_ceil(16), 1], &params).unwrap();
            dev.wait_fence(f, 5000).unwrap();
            let f = dev.dma_copy_2d(fb, 4 * stride, pinned.gpu_va, pitch, 4 * w, h).unwrap();
            dev.wait_fence(f, 1000).unwrap();
            let mut img = vec![0u8; (pitch * h) as usize];
            dev.pinned_read(pinned.id, 0, &mut img).unwrap();
            for y in 0..h {
                for x in 0..w {
                    let at = (y * pitch + 4 * x) as usize;
                    let got = u32::from_le_bytes(img[at..at + 4].try_into().unwrap());
                    assert_eq!(got, fb_gradient_pixel(x, y, w, h, seed, is_rgbx), "pixel ({x}, {y}), rgbx {is_rgbx}");
                }
                let pad = (y * pitch + 4 * w) as usize;
                assert!(img[pad..pad + 64].iter().all(|&b| b == 0xEE), "row {y}: the blit wrote into the pitch padding");
            }
            // Pixels past the width in VRAM: the guard held.
            let mut raw = vec![0u8; fb_bytes as usize];
            dev.dma_d2h(&mut raw, fb).unwrap();
            for y in 0..h {
                for x in w..stride {
                    let at = (4 * (y * stride + x)) as usize;
                    assert_eq!(u32::from_le_bytes(raw[at..at + 4].try_into().unwrap()), 0xDEAD_BEEF, "({x}, {y}) past the width was written");
                }
            }
        }
        // The four markers and a gradient pixel, by name.
        let px = |x, y| fb_gradient_pixel(x, y, w, h, seed, false);
        assert_eq!(px(5, 5), 0x00E0_3040, "crimson, BGRX");
        assert_eq!(px(w - 1, 0), 0x0020_C860, "emerald");
        assert_eq!(px(0, h - 1), 0x0030_70F0, "azure");
        assert_eq!(px(w - 1, h - 1), 0x00F0_C020, "gold");
        assert_eq!(px(70, 70), pack_pixel((70 ^ seed) as u8, 70, 35, false), "the gradient");
        assert_eq!(fb_gradient_pixel(5, 5, w, h, seed, true), 0x0040_30E0, "crimson, RGBX");
        assert_eq!(tx.with_hw(|hw, _| hw.stats.ctas) >= 2 * 10 * 9, true);
        dev.free_pinned(pinned.id).unwrap();
        dev.free_vram(fb).unwrap();
        dev.free_kernel(k).unwrap();
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn cbuf0_writes_calibrated_sm120_mem_desc_zero_and_preserves_params() {
        let sass = vec_add_sass().unwrap();
        let desc = sass.to_qmd_desc().unwrap();
        let (_, _, layout) = vec_add_ir().unwrap();
        let params = vec_add_params(&layout, GpuPtr(0x80_0000_3000), GpuPtr(0x80_0000_1000), GpuPtr(0x80_0000_2000), 1025).unwrap();
        let grid = [5, 1, 1];
        let bytes = build_cbuf0(&desc, grid, &params).unwrap();
        assert_eq!(bytes.len(), desc.cbuf0_size as usize);
        assert_eq!(&bytes[0x358..0x360], &0u64.to_le_bytes(), "the calibrated SM120 memory descriptor");
        assert_eq!(desc.param_cbank_offset, 0x380, "SM120 parameters start at 0x380");
        assert_eq!(&bytes[0x380..0x380 + params.len()], &params[..], "the packed parameters are kept");
        for a in 0..3 {
            let (t, c) = (desc.ntid_offsets[a] as usize, desc.nctaid_offsets[a] as usize);
            assert_eq!(u32::from_le_bytes(bytes[t..t + 4].try_into().unwrap()), desc.workgroup[a], "ntid.{a}");
            assert_eq!(u32::from_le_bytes(bytes[c..c + 4].try_into().unwrap()), grid[a], "nctaid.{a}");
        }
        let mut low = desc.clone();
        low.param_cbank_offset = 0x350;
        assert!(build_cbuf0(&low, grid, &params).is_err(), "parameters over the memory descriptor are refused");
        let mut small = desc.clone();
        small.cbuf0_size = 0x358;
        assert!(build_cbuf0(&small, grid, &[]).is_err(), "a bank that ends before the descriptor is refused");
    }

    #[test]
    fn wm_fill_rect_and_wm_blend_rect_sass_bit_exact() {
        // The CPU reference's identities and the gate's pixel.
        for (sp, dp) in [(0x00E0_3040u32, 0x0020_2830u32), (0xFFFF_FFFF, 0), (0x0001_80FF, 0x00FE_7F00)] {
            assert_eq!(wm_blend_pixel(sp, dp, 255), sp & 0x00FF_FFFF);
            assert_eq!(wm_blend_pixel(sp, dp, 0), dp & 0x00FF_FFFF);
        }
        assert_eq!(wm_blend_pixel(0x00E0_3040, 0x0020_2830, 216), 0x00C3_2F3E);
        for v in 0..=255u32 {
            assert_eq!(wm_blend_pixel(v * 0x0001_0101, 0, 255), v * 0x0001_0101, "exact division by 255 at {v}");
        }

        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let (fill_sass, fill_l) = wm_fill_rect_sass().unwrap();
        let (blend_sass, blend_l) = wm_blend_rect_sass().unwrap();
        assert_eq!((fill_sass.workgroup, blend_sass.workgroup), ([16, 16, 1], [16, 16, 1]));
        let fill = dev.upload_sass(&fill_sass).unwrap();
        let blend = dev.upload_sass(&blend_sass).unwrap();
        // A destination of 160 x 100 and a source of 150 x 96, both patterned; a rectangle of
        // 137 x 89 (not a multiple of 16) at an offset in each.
        let (dw, dh, sw, sh) = (160u32, 100u32, 150u32, 96u32);
        let (rw, rh, (sx, sy), (dx, dy)) = (137u32, 89u32, (7u32, 3u32), (11u32, 5u32));
        let pat = |i: u32, k: u32| i.wrapping_mul(2_654_435_761).wrapping_add(k) & 0x00FF_FFFF;
        let src_px: Vec<u32> = (0..sw * sh).map(|i| pat(i, 0x1234)).collect();
        let dst0: Vec<u32> = (0..dw * dh).map(|i| pat(i, 0xBEEF) | 0xAB00_0000).collect();
        let to_bytes = |v: &[u32]| -> Vec<u8> { v.iter().flat_map(|p| p.to_le_bytes()).collect() };
        let src = dev.alloc_vram(u64::from(4 * sw * sh), 256).unwrap();
        let dst = dev.alloc_vram(u64::from(4 * dw * dh), 256).unwrap();
        dev.dma_h2d(src, &to_bytes(&src_px)).unwrap();
        let read = |dev: &mut NvDevice<SimNvTransport>| -> Vec<u32> {
            let mut raw = vec![0u8; (4 * dw * dh) as usize];
            dev.dma_d2h(&mut raw, dst).unwrap();
            raw.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect()
        };
        let inside = |x: u32, y: u32| x >= dx && x < dx + rw && y >= dy && y < dy + rh;
        for alpha in [0u32, 1, 128, 216, 255] {
            dev.dma_h2d(dst, &to_bytes(&dst0)).unwrap();
            let params = wm_blend_rect_params(&blend_l, src, dst, sx, sy, sw, dx, dy, dw, rw, rh, alpha).unwrap();
            let f = dev.launch_kernel(&blend, [rw.div_ceil(16), rh.div_ceil(16), 1], &params).unwrap();
            dev.wait_fence(f, 5000).unwrap();
            let got = read(&mut dev);
            for y in 0..dh {
                for x in 0..dw {
                    let i = (y * dw + x) as usize;
                    let want = if inside(x, y) { wm_blend_pixel(src_px[((y - dy + sy) * sw + x - dx + sx) as usize], dst0[i], alpha as u8) } else { dst0[i] };
                    assert_eq!(got[i], want, "blend alpha {alpha} at ({x}, {y})");
                }
            }
        }
        // The fill: inside the rectangle the colour, outside the canaries.
        dev.dma_h2d(dst, &to_bytes(&dst0)).unwrap();
        let params = wm_fill_rect_params(&fill_l, dst, dx, dy, dw, rw, rh, 0x0033_99FF).unwrap();
        let f = dev.launch_kernel(&fill, [rw.div_ceil(16), rh.div_ceil(16), 1], &params).unwrap();
        dev.wait_fence(f, 5000).unwrap();
        let got = read(&mut dev);
        for y in 0..dh {
            for x in 0..dw {
                let i = (y * dw + x) as usize;
                assert_eq!(got[i], if inside(x, y) { 0x0033_99FF } else { dst0[i] }, "fill at ({x}, {y})");
            }
        }
        for p in [src, dst] {
            dev.free_vram(p).unwrap();
        }
        dev.free_kernel(fill).unwrap();
        dev.free_kernel(blend).unwrap();
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);
    }

    #[test]
    fn wm_sdf_card_sass_bit_exact_and_hostile_poke_container_valid() {
        // The CPU reference at the gate's probes (demo_gpu_ui's 210 x 434 content).
        let (w, h) = (210u32, 434u32);
        assert_eq!(wm_sdf_card_pixel(17, 17, w, h, CARD_ACCENT_IDLE, 96, 0), CARD_CANVAS_BG, "outside the rounded corner");
        assert_eq!(wm_sdf_card_pixel(100, 16, w, h, CARD_ACCENT_IDLE, 96, 0), CARD_ACCENT_IDLE, "the top border");
        assert_eq!(wm_sdf_card_pixel(100, 200, w, h, CARD_ACCENT_IDLE, 96, 0), CARD_BODY_BG, "the body");
        assert_eq!(wm_sdf_card_pixel(50, 90, w, h, CARD_ACCENT_ACTIVE, 96, 0), CARD_ACCENT_ACTIVE, "the progress bar");

        let tx = SimNvTransport::default();
        let mut dev = NvDevice::probe_and_boot_with(&tx, None, NvConfig::mock()).unwrap();
        let (sass, layout) = wm_sdf_card_sass().unwrap();
        assert_eq!(sass.workgroup, [16, 16, 1]);
        // A domain's channel runs no kernel that needs local memory: the card needs none.
        assert_eq!(sass.to_qmd_desc().unwrap().local_mem_bytes, 0, "wm_sdf_card spills to local memory");
        let card = dev.upload_sass(&sass).unwrap();
        // 137 x 179 (neither a multiple of 16) in rows of 140 pixels; the stride's spare
        // columns keep their canary.
        let (w, h, stride, progress, pulse) = (137u32, 179u32, 140u32, 50u32, 7u32);
        let canary = 0xAB00_00ABu32;
        let fb = dev.alloc_vram(u64::from(4 * stride * h), 256).unwrap();
        let init: Vec<u8> = (0..stride * h).flat_map(|_| canary.to_le_bytes()).collect();
        dev.dma_h2d(fb, &init).unwrap();
        let params = wm_sdf_card_params(&layout, fb, w, h, stride, CARD_ACCENT_IDLE, progress, pulse).unwrap();
        let f = dev.launch_kernel(&card, [w.div_ceil(16), h.div_ceil(16), 1], &params).unwrap();
        dev.wait_fence(f, 5000).unwrap();
        let mut raw = vec![0u8; (4 * stride * h) as usize];
        dev.dma_d2h(&mut raw, fb).unwrap();
        let got: Vec<u32> = raw.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        let (mut canvas, mut border, mut bar, mut track, mut stripe, mut body) = (0, 0, 0, 0, 0, 0);
        for y in 0..h {
            for x in 0..stride {
                let g = got[(y * stride + x) as usize];
                if x >= w {
                    assert_eq!(g, canary, "the spare column at ({x}, {y})");
                    continue;
                }
                let want = wm_sdf_card_pixel(x, y, w, h, CARD_ACCENT_IDLE, progress, pulse);
                assert_eq!(g, want, "the card at ({x}, {y})");
                match want {
                    CARD_CANVAS_BG => canvas += 1,
                    CARD_ACCENT_IDLE if (80..104).contains(&y) && (32..w - 32).contains(&x) => bar += 1,
                    CARD_ACCENT_IDLE => border += 1,
                    CARD_TRACK_BG => track += 1,
                    CARD_BODY_BG => body += 1,
                    _ => stripe += 1,
                }
            }
        }
        // Every rule shows: the rounded canvas corner, the 2 px border, both halves of the
        // progress bar, the pulse band (one row of 73 columns) and the body.
        assert!(canvas > 0 && border > 0 && body > 0, "canvas {canvas}, border {border}, body {body}");
        assert_eq!((bar, track, stripe), (50 * 24, (w - 64 - 50) * 24, (w - 64) * 16), "the bar, the track and the pulse band");
        assert!(wm_sdf_card_pixel(16, 16, w, h, CARD_ACCENT_IDLE, progress, pulse) == CARD_CANVAS_BG && wm_sdf_card_pixel(22, 22, w, h, CARD_ACCENT_IDLE, progress, pulse) == CARD_ACCENT_IDLE, "the corner is rounded");
        dev.free_vram(fb).unwrap();
        dev.free_kernel(card).unwrap();
        dev.shutdown().unwrap();
        assert_eq!(tx.live_dma_allocs(), 0);

        // The hostile probe's container: valid, one 8-byte scalar slot, and it round-trips.
        let bin = hostile_poke_kernel_binary(0xDEAD_BEEF).unwrap();
        let back = NvKernelBinary::decode(&bin.encode().unwrap()).unwrap();
        back.validate().unwrap();
        assert_eq!(back, bin);
        assert_eq!(back.slots, vec![ParamSlotDesc { name: "addr".into(), offset: 0, size: 8, kind: ParamSlotKind::ParamScalar }]);
        assert_eq!((back.desc.param_size, back.desc.local_mem_bytes), (8, 0));
    }
}
