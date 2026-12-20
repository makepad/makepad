//! A pure-Rust compiler from Makepad shader IR to NVIDIA SASS, for MakepadOS's bare-metal
//! GPU path. The first (and so far only) calibrated generation is Blackwell GB202, `sm_120`.
//!
//! Pipeline (`compile_ir`): inline the compute entry (`shader_ir_inline`) and lower precise
//! math (`shader_ir_precise`), lower the IR to a structured machine IR (`lower`), lay it out as
//! blocks with `BSSY`/`BSYNC` reconvergence (`cf_reconv`), allocate registers (`regalloc`),
//! set the control words (`sched`), encode (`isa::sm120`). Every stage's output is checked
//! (`verify_reconvergence`, `verify_regalloc`, `verify_schedule`) before the next.
//!
//! The result, `CompiledSass`, is the raw code plus what a QMD needs (`qmd_abi`). No driver,
//! assembler or ELF is involved; `cubin` wraps the code in an image only for the tests, which
//! load it through the CUDA driver as an oracle.
#![forbid(unsafe_code)]

pub mod cf_reconv;
pub mod cubin;
pub mod gfx;
pub mod isa;
pub mod lower;
pub mod mir;
pub mod opt;
pub mod qmd_abi;
pub mod regalloc;
pub mod sched;
pub mod shader_cache;
pub mod sph;

pub use gfx::{compile_draw, CompiledDraw, CompiledStage, DrawIo, Interp, IoLane, Stage};
pub use isa::{isa_for, CtrlWord, Inst, Opc, PhysInst, SassArch, SassIsa, SassWord, Src};
pub use qmd_abi::{Cbuf0Writer, QmdKernelDesc};
pub use shader_cache::{NvSassShaderCache, NV_SASS_COMPILER_ABI};

use makepad_shader::shader_ir::{FuncId, IrModule};
use makepad_shader::shader_ir_compute::ComputeLayout;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SchedMode {
    /// 15 cycles after every instruction and a wait on every scoreboard: the reference.
    Conservative,
    #[default]
    DependencyGraph,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompileOptions {
    pub arch: SassArch,
    pub sched_mode: SchedMode,
    /// The largest register count the kernel may declare (1..=255; R255 is RZ). The declared
    /// count includes the hardware's reserved top registers and the granularity rounding.
    pub max_regs: u8,
    pub emit_debug_text: bool,
}

impl Default for CompileOptions {
    fn default() -> Self {
        CompileOptions { arch: SassArch::Sm120, sched_mode: SchedMode::DependencyGraph, max_regs: 128, emit_debug_text: false }
    }
}

/// A compiled kernel: its code and everything a launch needs.
#[derive(Clone, Debug)]
pub struct CompiledSass {
    pub arch: SassArch,
    pub entry_name: String,
    /// Padded to a 128-byte multiple: the code, `BRA` to itself, `NOP`s.
    pub words: Vec<SassWord>,
    pub code_bytes_len: u32,
    /// The register count the kernel declares: its highest register + 1, plus the ISA's
    /// `reserved_top_regs()`, rounded up to the allocation granularity (at most 255). It already
    /// includes the reserved registers: a QMD takes it verbatim (`REGISTER_COUNT`), adding nothing.
    pub reg_count: u8,
    /// CTA barriers (`BAR.SYNC`).
    pub barrier_count: u8,
    /// Warp convergence barriers (`BSSY`/`BSYNC`).
    pub conv_barrier_count: u8,
    pub static_shared_bytes: u32,
    pub dynamic_shared_bytes: u32,
    pub local_mem_bytes: u32,
    pub workgroup: [u32; 3],
    pub param_cbank_offset: u16,
    pub param_size: u32,
    /// Byte offsets of every `EXIT`.
    pub exit_offsets: Vec<u32>,
    pub layout: ComputeLayout,
    pub debug_disasm: Option<String>,
}

/// Compiles the compute entry `entry` of `ir` (as `build_compute_entry` makes it), whose
/// parameter block is laid out by `layout` (`compute_target_layout(.., ComputeTarget::Ptx)`).
pub fn compile_ir(ir: &IrModule, entry: FuncId, layout: &ComputeLayout, opts: CompileOptions) -> Result<CompiledSass, String> {
    let mir = lower_ir(ir, entry, layout, opts.arch)?;
    compile_mir(mir, layout, opts)
}

/// The front half of `compile_ir`: the IR pre-passes (precise math, inlining the entry) and
/// the lowering to the structured machine IR.
pub fn lower_ir(ir: &IrModule, entry: FuncId, layout: &ComputeLayout, arch: SassArch) -> Result<mir::MirFunc, String> {
    let isa = isa_for(arch)?;
    if !layout.cooperative_matrices.is_empty() {
        let lanes = layout.workgroup.into_iter().try_fold(1u32, u32::checked_mul);
        if !lanes.is_some_and(|n| n != 0 && n % 32 == 0) {
            return Err("cooperative matrices require complete warps".into());
        }
        for &cm in &layout.cooperative_matrices { lower::validate_tile(cm)?; }
    }
    if !layout.textures.is_empty() || !layout.storage_textures.is_empty() {
        return Err("SASS (Slice 3A) lowers buffers and params only".into());
    }
    let mut m = ir.clone();
    makepad_shader::shader_ir_precise::lower_precise(&mut m, true);
    makepad_shader::shader_ir_inline::inline_entry(&mut m, entry, 262_144)?;
    makepad_shader::shader_ir_compute::prune_const_ifs(&mut m, entry);
    makepad_shader::shader_ir_opt::optimize_entry(
        &mut m,
        entry,
        makepad_shader::shader_ir_opt::IrOptOptions { fast_math: false },
    );
    lower::lower(&m, entry, layout, isa)
}

/// The back half of `compile_ir`: reconvergence, allocation, scheduling and encoding of a
/// lowered (or hand-built) machine IR whose parameter block is laid out by `layout`.
pub fn compile_mir(mir: mir::MirFunc, layout: &ComputeLayout, opts: CompileOptions) -> Result<CompiledSass, String> {
    compile_mir_pinned(mir, layout, opts, &[])
}

/// `compile_mir` with virtual registers held at fixed hardware registers to the end of the
/// program (`pins`: a virtual register and its first hardware register): how a fragment
/// program leaves colour target `k` in `R(4k)..R(4k+3)`. No pins is `compile_mir` itself.
pub fn compile_mir_pinned(mut mir: mir::MirFunc, layout: &ComputeLayout, opts: CompileOptions, pins: &[(u32, u8)]) -> Result<CompiledSass, String> {
    let isa = isa_for(opts.arch)?;
    if opts.max_regs == 0 {
        return Err("max_regs 0".into());
    }
    opt::licm(&mut mir);
    let relax_half_roundtrip = mir.relax_half_roundtrip;
    let mut flat = regalloc::dce_pinned(opt::optimize(cf_reconv::flatten(mir)?), pins);
    opt::coalesce_shared_stores(&mut flat, relax_half_roundtrip);
    let mut flat = regalloc::dce_pinned(flat, pins);
    opt::sink_ldc(&mut flat);
    opt::reduce_pressure(&mut flat, isa.reg_alloc_granularity(), isa.reserved_top_regs());
    opt::hide_load_latency(&mut flat, opts.max_regs, isa.reg_alloc_granularity(), isa.reserved_top_regs());
    cf_reconv::verify_reconvergence(&flat.blocks)?;
    let allocate = |code: &_| regalloc::allocate_pinned(code, opts.max_regs, isa.reg_alloc_granularity(), isa.reserved_top_regs(), pins);
    let (mut phys, alloc) = match allocate(&flat) {
        Err(_) if !pins.is_empty() && opt::reload_constants(&mut flat, pins) => {
            cf_reconv::verify_reconvergence(&flat.blocks)?;
            allocate(&flat)?
        }
        result => result?,
    };
    regalloc::verify_regalloc_pinned(&flat, &phys, &alloc, isa.reserved_top_regs(), pins)?;
    regalloc::strip_self_movs(&mut phys);
    let blocks = sched::schedule(&phys.blocks, isa, opts.sched_mode)?;
    sched::verify_schedule(&blocks, isa)?;

    // encode: block addresses first (a scheduled block may have grown NOPs)
    let mut offsets = Vec::with_capacity(blocks.len());
    let mut pc = 0u32;
    for b in &blocks {
        offsets.push(pc);
        pc += 16 * b.insts.len() as u32;
    }
    let mut words = Vec::new();
    let mut exit_offsets = Vec::new();
    for b in &blocks {
        for (i, c) in &b.insts {
            let at = 16 * words.len() as u32;
            if i.opc == Opc::Exit {
                exit_offsets.push(at);
            }
            words.push(isa.encode_inst(i, at, &offsets)?.with_ctrl(*c));
        }
    }
    let code_end = 16 * words.len() as u32;
    let idle = CtrlWord { stall: 0, yield_hint: false, wr_bar: isa::SB_NONE, rd_bar: isa::SB_NONE, wait_mask: 0, reuse: 0 };
    words.push(isa.encode_self_bra(code_end).with_ctrl(idle));
    while words.len() % 8 != 0 {
        words.push(isa.encode_nop(idle));
    }
    let dynamic = layout.dynamic_shared_bytes > 0;
    let debug_disasm = opts.emit_debug_text.then(|| isa::disasm::listing(&words));
    Ok(CompiledSass {
        arch: opts.arch,
        entry_name: "kernel_main".into(),
        code_bytes_len: 16 * words.len() as u32,
        words,
        reg_count: alloc.reg_count,
        barrier_count: phys.uses_bar as u8,
        conv_barrier_count: phys.conv_barriers,
        static_shared_bytes: if dynamic { 0 } else { phys.shared_bytes },
        dynamic_shared_bytes: if dynamic { phys.shared_bytes.max(layout.dynamic_shared_bytes) } else { 0 },
        local_mem_bytes: 0,
        workgroup: layout.workgroup,
        param_cbank_offset: isa.param_cbank_offset(),
        param_size: layout.push_size,
        exit_offsets,
        layout: layout.clone(),
        debug_disasm,
    })
}

impl CompiledSass {
    /// The kernel as a CUBIN the CUDA driver loads (`cuModuleLoadData`): the tests' oracle.
    pub fn to_cubin(&self) -> Result<Vec<u8>, String> {
        self.to_cubin_with(cubin::CubinExtras::default(), None)
    }

    /// `to_cubin` with optional driver sections and an explicit `(offset, size)` parameter
    /// list (default: one 4-byte parameter per word of the block): the probe's variants.
    pub fn to_cubin_with(&self, extras: cubin::CubinExtras, params: Option<Vec<(u32, u32)>>) -> Result<Vec<u8>, String> {
        let isa = isa_for(self.arch)?;
        let code = self.code_bytes();
        let params = params.unwrap_or_else(|| (0..self.param_size / 4).map(|k| (4 * k, 4)).collect());
        let image = cubin::KernelImage {
            name: &self.entry_name,
            text: &code,
            reg_count: self.reg_count,
            param_cbank_offset: self.param_cbank_offset,
            param_size: self.param_size,
            params,
            exit_offsets: &self.exit_offsets,
            shared_bytes: self.static_shared_bytes,
            reserved_shared: isa.shared_base(),
            barriers: self.barrier_count,
            abi_version: isa.elf_abi_version(),
            elf_flags: isa.elf_flags(),
        };
        Ok(cubin::emit_cubin(&image, extras))
    }
}
