//! Draw shaders: a vertex and a fragment entry of one shader IR module compiled to the two
//! stage programs a 3D pipeline binds.
//!
//! There is no second frontend. A stage entry goes through the same lowering as a compute
//! kernel (`lower::lower_stage` shares every expression and statement of `lower::lower`) and
//! the same back half (`compile_mir_pinned`). What differs is where its globals live, which
//! `DrawIo` says lane by lane:
//!
//! - a vertex input is an attribute word, read with `ALD`;
//! - a varying is an attribute word the vertex stage writes with `AST` as its last act and
//!   the fragment stage reads with `IPA` as its first (position at 0x70, generics from 0x80);
//! - a fragment output lane lives in the register the hardware reads it from at the
//!   program's exit, target `k` in `R(4k)..R(4k+3)` (`addr` is `16 * k + 4 * lane`);
//! - a uniform is words of constant bank 0, read with `LDC`;
//! - a texture is one bank-0 word holding its handle (header index in bits 19:0, sampler
//!   index from bit 20), read with `LDC` and handed to `TEX`/`TXD`.
//!
//! Each program comes with its header (`sph::Sph`), filled from the instructions that were
//! emitted: an attribute the optimiser dropped is not declared.

use crate::isa::{disasm, IpaMode, Opc, SassWord, ATTR_GENERIC, ATTR_POSITION};
use crate::sph::{Sph, SPH_BYTES, SPH_TARGETS};
use crate::{isa_for, lower, CompileOptions};
use makepad_shader::shader_ir::{FuncId, IrModule};
use makepad_shader::shader_ir_compute::ComputeLayout;
use makepad_shader::shader_ir_draw::{SassDrawInfo, SassInterp, SassLane};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Vertex,
    Fragment,
}

/// How the rasterizer hands a varying lane to the fragment stage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Interp {
    /// Perspective-correct.
    #[default]
    Perspective,
    /// Linear in window space (also how the position words themselves arrive).
    ScreenLinear,
    /// The provoking vertex's value, uninterpolated.
    Flat,
}

/// One 32-bit lane of an IR global and where the stage finds it: flat component `comp` of
/// `global` at attribute address `addr` (a fragment output: `16 * target + 4 * lane`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoLane {
    pub global: u32,
    pub comp: u8,
    pub addr: u16,
    pub interp: Interp,
}

/// Where a draw's globals live. A global none of these lists names is the stage's own scratch
/// (zero at its start) unless it is a resource, which is refused.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrawIo {
    pub vs_in: Vec<IoLane>,
    pub varyings: Vec<IoLane>,
    pub fs_out: Vec<IoLane>,
    /// Uniform globals: the global and the byte offset of its first word in bank 0; its flat
    /// components follow as tight 32-bit words.
    pub cbuf0: Vec<(u32, u32)>,
    /// Texture globals: the global and the bank-0 byte offset of its handle word.
    pub tex_handles: Vec<(u32, u32)>,
    /// Texture globals a stage reads the size of: the global and the bank-0 byte offset of
    /// its two f32 words (width, height).
    pub tex_sizes: Vec<(u32, u32)>,
}

impl DrawIo {
    /// The places `build_sass_entries` chose for its entries' globals.
    pub fn from_info(info: &SassDrawInfo) -> Result<DrawIo, String> {
        let lanes = |list: &[SassLane]| {
            list.iter()
                .map(|l| {
                    let interp = match l.interp {
                        SassInterp::Perspective => Interp::Perspective,
                        SassInterp::ScreenLinear => Interp::ScreenLinear,
                        SassInterp::Flat => Interp::Flat,
                    };
                    match (u8::try_from(l.comp), u16::try_from(l.addr)) {
                        (Ok(comp), Ok(addr)) => Ok(IoLane { global: l.global, comp, addr, interp }),
                        _ => Err(format!("lane {} of global {} at {:#x} is out of range", l.comp, l.global, l.addr)),
                    }
                })
                .collect::<Result<Vec<_>, String>>()
        };
        Ok(DrawIo {
            vs_in: lanes(&info.vs_in)?,
            varyings: lanes(&info.varyings)?,
            fs_out: lanes(&info.fs_out)?,
            cbuf0: info.uniforms.iter().map(|u| (u.global, u.offset)).collect(),
            tex_handles: info.textures.iter().map(|t| (t.global, t.offset)).collect(),
            tex_sizes: info
                .tex_sizes
                .iter()
                .map(|&(k, at)| info.textures.get(k as usize).map(|t| (t.global, at)).ok_or_else(|| format!("a texture size of texture {k}, which there is none of")))
                .collect::<Result<_, _>>()?,
        })
    }
}

/// One stage program: its header, and its code as `compile_ir` pads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledStage {
    pub words: Vec<SassWord>,
    pub reg_count: u8,
    pub sph: Sph,
    pub kills: bool,
}

impl CompiledStage {
    /// The program as it sits in VRAM: the header, then the code.
    pub fn image(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SPH_BYTES + 16 * self.words.len());
        out.extend_from_slice(&self.sph.to_bytes());
        for w in &self.words {
            out.extend_from_slice(&w.to_bytes());
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompiledDraw {
    pub vertex: CompiledStage,
    pub fragment: CompiledStage,
}

/// Compiles the vertex entry `vs` and the fragment entry `fs` of `ir` (parameterless void
/// functions that end by falling off their end, as `build_sass_entries` makes them).
pub fn compile_draw(ir: &IrModule, vs: FuncId, fs: FuncId, io: &DrawIo, opts: CompileOptions) -> Result<CompiledDraw, String> {
    let vertex = compile_stage(ir, vs, Stage::Vertex, io, opts).map_err(|e| format!("vertex stage: {e}"))?;
    let fragment = compile_stage(ir, fs, Stage::Fragment, io, opts).map_err(|e| format!("fragment stage: {e}"))?;
    // The rasterizer has nothing to interpolate for a word the vertex stage never wrote.
    for lane in &io.varyings {
        if lane.addr >= ATTR_GENERIC && fragment.sph.pixel_input(lane.addr).is_some() && !vertex.sph.vertex_output(lane.addr) {
            return Err(format!("the fragment stage reads a[{:#x}], which the vertex stage does not write", lane.addr));
        }
    }
    if !(0..4).all(|c| vertex.sph.vertex_output(ATTR_POSITION + 4 * c)) {
        return Err("the vertex stage does not write its position".into());
    }
    Ok(CompiledDraw { vertex, fragment })
}

/// One stage of `compile_draw`.
pub fn compile_stage(ir: &IrModule, entry: FuncId, stage: Stage, io: &DrawIo, opts: CompileOptions) -> Result<CompiledStage, String> {
    let isa = isa_for(opts.arch)?;
    let mut m = ir.clone();
    makepad_shader::shader_ir_precise::lower_precise(&mut m, true);
    makepad_shader::shader_ir_inline::inline_entry(&mut m, entry, 262_144)?;
    makepad_shader::shader_ir_compute::prune_const_ifs(&mut m, entry);
    makepad_shader::shader_ir_opt::optimize_entry(
        &mut m,
        entry,
        makepad_shader::shader_ir_opt::IrOptOptions { fast_math: true },
    );
    let lowered = lower::lower_stage(&m, entry, stage, io, isa)?;
    let sass = crate::compile_mir_pinned(lowered.mir, &ComputeLayout::default(), opts, &lowered.pins)?;
    let mut sph = Sph::for_stage(stage);
    let mut kills = false;
    for (k, w) in sass.words.iter().enumerate() {
        let opc = disasm::decode(*w, 16 * k as u32)?.inst.opc;
        match (stage, opc) {
            (Stage::Vertex, Opc::Ald { offset, comps }) => {
                for c in 0..u16::from(comps) {
                    sph.mark_vertex_input(offset + 4 * c)?;
                }
            }
            (Stage::Vertex, Opc::Ast { offset, comps }) => {
                for c in 0..u16::from(comps) {
                    sph.mark_vertex_output(offset + 4 * c)?;
                }
            }
            (Stage::Fragment, Opc::Ipa { offset, mode }) => {
                let listed = io.varyings.iter().find(|l| l.addr == offset).map(|l| l.interp);
                let interp = match (mode, listed) {
                    (IpaMode::Constant, _) => Interp::Flat,
                    (_, Some(Interp::Perspective)) => Interp::Perspective,
                    _ => Interp::ScreenLinear,
                };
                sph.mark_pixel_input(offset, interp)?;
            }
            (Stage::Fragment, Opc::Kill) => kills = true,
            (Stage::Fragment, Opc::Shfl { .. } | Opc::FSwzAdd { .. }) => {}
            (_, Opc::Tex { .. } | Opc::Txd { .. }) => {}
            (_, o) if o.is_stage_only() => return Err(format!("{o:?} in a {stage:?} program")),
            (_, o) if o.is_compute_only() => return Err(format!("{o:?}: a compute-only instruction in a {stage:?} program")),
            _ => {}
        }
    }
    if kills {
        sph.set_kills();
    }
    if stage == Stage::Fragment {
        for lane in &io.fs_out {
            let (target, comp) = (lane.addr / 16, lane.addr % 16 / 4);
            if lane.addr % 4 != 0 || target >= u16::from(SPH_TARGETS) {
                return Err(format!("fragment output address {:#x}", lane.addr));
            }
            sph.mark_target(target as u8, comp as u8)?;
        }
        if !sph.targets_dense() {
            return Err("the fragment stage writes colour targets with a gap between them".into());
        }
    }
    sph.validate(stage)?;
    Ok(CompiledStage { words: sass.words, reg_count: sass.reg_count, sph, kills })
}
