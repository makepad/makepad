// SPDX-License-Identifier: MIT OR Apache-2.0
//! Lower Makepad's scalar draw MIR (`MirProg`) to native Apple9 (`G16G` / `G17`) machine code.
//!
//! Register convention (`APPLE9_GPR_COUNT = 96`, `FIRST_VALUE = 14`):
//! - `r0..r3`: expression temporaries. `r0..r4` are blend temporaries (all `< 64`).
//! - `r4`: zero, the index of uniform loads, until a colour export overwrites it.
//! - `r5`: vertex `VERTEX_ID` (`sr::VERTEX_ID`), scaled to the word index of its geometry record
//!   unless the shader reads the ID; fragment `SAMPLE_MASK` (`sr::SAMPLE_MASK`).
//! - `r6`: vertex `INSTANCE_ID` (`sr::INSTANCE_ID`), scaled likewise; fragment `W = 1 / (1/W)`
//!   when perspective varyings are present.
//! - `r7..r10`: fragment output RGBA, and reads whose destinations are not consecutive.
//! - `r11`: blend `1 - a` / packed output word temp.
//! - `r12`: structured CFG next-block index.
//! - `r13`: structured CFG block comparison temp.
//! - `r14..r95`: linear-scan allocated scalar MIR values.
//!
//! Root pointer bindings (Apple9 256-byte graphics launch stub):
//! - `roots[0]` = texture descriptor table, `roots[1]` = sampler descriptor table.
//! - `roots[2]` (`binding = 2`) = geometry buffer, `roots[3]` (`binding = 3`) = instance buffer,
//!   `roots[4]` (`binding = 4`) = packed uniform bank.
//!
//! Scoreboard: device loads, publications and special registers complete on slot 1, texture
//! samples on slot 2. Reads land straight in allocated registers and stay outstanding until an
//! instruction touches one of them, the slot is full, or the block, export or stage ends. Their
//! index registers never change while a load is in flight, and each outstanding sample owns its
//! coordinate publications.
#![forbid(unsafe_code)]

use apple_agx::apple9::isa::{
    encode_branch, encode_coverage, encode_derivative, encode_device_load_uniform,
    encode_exec_mask_pop, encode_exec_mask_push, encode_f2i32, encode_ffma, encode_float2,
    encode_fmul_project, encode_fspecial, encode_get_sr32_lo, encode_half_conv, encode_halt,
    encode_i2f32, encode_iadd, encode_imad, encode_isub, encode_iter_flat, encode_iter_linear,
    encode_literal32, encode_logic_ext, encode_loop_mask_pop, encode_loop_mask_update,
    encode_minmax, encode_pack_rgb10a2, encode_pack_unorm_4x8, encode_pred_cmp_ext, encode_select,
    encode_shift_imm, encode_texture_sample_2d_implicit, encode_texture_sample_2d_lod0,
    encode_tile_access, encode_tile_fence,
    encode_tile_load, encode_tile_store, encode_unpack_norm, encode_vary_store, encode_wait,
    push_mov_gpr, push_pub_mov, push_shift_var, push_spill_load, push_spill_store, sr,
    unpack_mode, Apple9FSpecialOp, Apple9Float2Op, Apple9LogicOp, Apple9MinMaxOp,
    Apple9PredExtCond, Apple9SelectCond, Apple9ShiftOp, APPLE9_PREFETCH_PAD_BYTES,
};
use makepad_os_amd_isa::{InterpMode, MirAluOp, MirOp, MirProg, TexSampleKind, VReg};
use makepad_shader::shader_ir_draw::SassDrawInfo;

use crate::binary::{
    AgxStage, Blend, BlendEquation, BlendFactor, BlendOp, ColorTarget, DrawOptions, Export,
    APPLE9_GEOMETRY_BINDING, APPLE9_INSTANCE_BINDING, APPLE9_UNIFORM_BINDING,
};
use crate::encode::TileFormat;
use crate::regalloc::{op_uses, uniform_run, Allocation, Blocks, Location, Operands, MAX_IN_FLIGHT, SAMPLE_LIMIT};

const SPILL_TMPS: [u8; 4] = [92, 93, 94, 95];
/// Holds zero, the index register of uniform loads.
const ZERO_INDEX: u8 = 4;
/// Vertex and instance ID registers, in that order.
const IDS: [u8; 2] = [5, 6];

/// Scoreboard slots, as indices into `Apple9Emitter::pending`.
const LOADS: usize = 0;
const SAMPLES: usize = 1;

/// Results still outstanding on one scoreboard slot.
#[derive(Clone, Copy, Default)]
struct Pending { regs: u128, count: usize }

fn span(base: u8, n: u8) -> u128 { ((1u128 << n) - 1) << base }

/// Half results that something other than a widening conversion reads need a clear upper half.
fn packed_halves(mir: &MirProg) -> Vec<bool> {
    let mut packed = vec![false; mir.num_vregs as usize];
    for op in &mir.ops {
        if matches!(op, MirOp::Unary { op: MirAluOp::F16ToF32, .. }) { continue; }
        let (uses, n) = op_uses(op);
        for v in &uses[..n] { packed[v.0 as usize] = true; }
    }
    packed
}

fn isa_err(e: apple_agx::IsaError) -> String {
    format!("Apple9 ISA encode error: {e:?}")
}

/// When no lane enters a block, fallthrough cannot activate its successors.
/// The first possible active block is the nearest target of an earlier branch.
/// At the start of a new sweep some lanes may already be waiting at loop heads.
fn empty_mask_targets(ops: &[MirOp], blocks: &Blocks) -> Result<(Vec<usize>, bool), String> {
    use MirOp::*;
    let exit = blocks.starts.len() - 1;
    let mut pending = std::collections::BTreeSet::new();
    let mut forward = vec![None; exit];
    for (block, range) in blocks.starts.windows(2).enumerate() {
        if let Jump(l) | BranchIfZero { target: l, .. } | BranchIfNonZero { target: l, .. } = ops[range[1] - 1] {
            let target = blocks.target(l)?;
            if target <= block {
                pending.insert(target);
            } else {
                forward[block] = Some(target);
            }
        }
    }
    let has_loop = !pending.is_empty();
    let mut resume = Vec::with_capacity(exit);
    for (block, destination) in forward.into_iter().enumerate() {
        pending.remove(&block);
        resume.push(pending.first().copied().unwrap_or(exit));
        if let Some(target) = destination { pending.insert(target); }
    }
    Ok((resume, has_loop))
}

/// CF slot of `FragCoord.z`: the first one after the packed user varyings (`CF0` is `1/W`).
pub(crate) fn frag_coord_z_coefficient(varyings: &[(u8, u8)]) -> Result<u8, String> {
    u8::try_from(varyings.len() + 1)
        .ok()
        .filter(|&cf| cf < 128)
        .ok_or_else(|| "Apple9 FragCoord.z coefficient overflow".into())
}

pub(crate) fn emit_stage(
    mir: &MirProg,
    allocation: &Allocation,
    info: &SassDrawInfo,
    vertex: bool,
    options: DrawOptions,
    varyings: &[(u8, u8)],
) -> Result<AgxStage, String> {
    let loads_remaining = mir
        .ops
        .iter()
        .filter(|op| matches!(op, MirOp::LoadUniform { .. } | MirOp::LoadAttrVec4 { .. }))
        .count();
    let mut e = Apple9Emitter {
        code: Vec::with_capacity(mir.ops.len() * 10 + 128),
        pub_count: 0,
        loads_remaining,
        allocation,
        info,
        vertex,
        options,
        uses_discard: mir.uses_discard,
        varyings,
        src_map: [(0, 0); 4],
        src_map_len: 0,
        dst_map: [(0, 0, 0); 4],
        dst_map_len: 0,
        exports: Vec::new(),
        pending: Default::default(),
        operands: Operands::default(),
        zero_index: false,
        scaled: [false; 2],
        packed: packed_halves(mir),
    };
    e.emit(mir)?;
    e.drain()?;
    e.code.extend_from_slice(&encode_halt());
    let padded_len = (e.code.len() + APPLE9_PREFETCH_PAD_BYTES).next_multiple_of(128);
    while e.code.len() < padded_len {
        e.code.extend_from_slice(&0x0006u16.to_le_bytes());
    }
    let uses_derivatives = !vertex
        && mir.ops.iter().any(|op| {
            matches!(
                op,
                MirOp::Deriv { .. }
                    | MirOp::TexSample { kind: TexSampleKind::Implicit, .. }
            )
        });
    Ok(AgxStage {
        code: e.code,
        registers: allocation.count,
        uses_discard: mir.uses_discard,
        uses_derivatives,
        publication_count: e.pub_count,
        scratch_bytes: allocation.scratch_bytes(),
        exports: e.exports,
    })
}

struct Apple9Emitter<'a> {
    code: Vec<u8>,
    pub_count: u16,
    loads_remaining: usize,
    allocation: &'a Allocation,
    info: &'a SassDrawInfo,
    vertex: bool,
    options: DrawOptions,
    uses_discard: bool,
    varyings: &'a [(u8, u8)],
    src_map: [(u32, u8); 4],
    src_map_len: usize,
    dst_map: [(u32, u8, u16); 4],
    dst_map_len: usize,
    exports: Vec<Export>,
    pending: [Pending; 2],
    operands: Operands,
    /// `ZERO_INDEX` holds zero on every path to this point.
    zero_index: bool,
    /// The ID register of the geometry / instance stream holds its record's word index.
    scaled: [bool; 2],
    packed: Vec<bool>,
}

impl Apple9Emitter<'_> {
    fn packed_varying(&self, lane: u8) -> Option<u8> {
        self.varyings.iter().find_map(|&(old, packed)| (old == lane).then_some(packed))
    }

    /// Wait for scoreboard slots, retiring everything outstanding on them.
    fn wait(&mut self, mask: u8) -> Result<(), String> {
        self.code.extend_from_slice(&encode_wait(mask).map_err(isa_err)?);
        for (slot, p) in self.pending.iter_mut().enumerate() {
            if mask & (1 << slot) != 0 { *p = Pending::default(); }
        }
        Ok(())
    }

    /// Wait for the slots that still owe a result matching `due`, if any.
    fn wait_if(&mut self, due: impl Fn(&Pending) -> bool) -> Result<(), String> {
        let mask = (0..self.pending.len()).filter(|&s| due(&self.pending[s])).fold(0, |m, s| m | 1 << s);
        if mask != 0 { self.wait(mask)?; }
        Ok(())
    }

    /// Nothing may stay outstanding where control flow, tile access or HALT follows.
    fn drain(&mut self) -> Result<(), String> { self.wait_if(|p| p.count != 0) }

    /// Before `op` reads or overwrites a register, the read that writes it has to complete.
    fn settle(&mut self, op: &MirOp) -> Result<(), String> {
        if self.pending.iter().all(|p| p.regs == 0) { return Ok(()); }
        self.operands.read(op)?;
        let mut touched = 0;
        for &v in self.operands.uses.iter().chain(&self.operands.defs) {
            if let Location::Reg(r) = self.allocation.loc(v) { touched |= span(r.index(), 1); }
        }
        self.wait_if(|p| p.regs & touched != 0)
    }

    /// Make room for `n` more results on `slot`.
    fn reserve(&mut self, slot: usize, n: usize) -> Result<(), String> {
        if self.pending[slot].count + n > MAX_IN_FLIGHT { self.wait(1 << slot)?; }
        Ok(())
    }

    /// The instruction just emitted writes `regs` when `slot` completes. Spilling shaders store
    /// their results right away, so they cannot leave a read outstanding.
    fn issued(&mut self, slot: usize, regs: u128) -> Result<(), String> {
        let p = &mut self.pending[slot];
        p.regs |= regs;
        p.count += 1;
        if self.allocation.spill_words != 0 { self.wait(1 << slot)?; }
        Ok(())
    }

    fn publish(&mut self, cr: u8, src: u8) -> Result<(), String> {
        // An outstanding sample still reads its own pair.
        if usize::from(cr) < 2 * self.pending[SAMPLES].count { self.wait(1 << SAMPLES)?; }
        self.reserve(LOADS, 1)?;
        push_pub_mov(&mut self.code, cr, src, true, 1, 0).map_err(isa_err)?;
        self.pending[LOADS].count += 1;
        self.note_pub(u16::from(cr) + 1);
        Ok(())
    }

    fn prepare_inputs(&mut self, uses: &[VReg]) -> Result<(), String> {
        self.src_map_len = 0;
        self.dst_map_len = 0;
        if self.allocation.spill_words == 0 {
            return Ok(());
        }
        for &v in uses {
            if let Location::Spill(word) = self.allocation.loc(v) {
                if self.src_map[..self.src_map_len].iter().any(|&(id, _)| id == v.0) {
                    continue;
                }
                let tmp = SPILL_TMPS[self.src_map_len];
                push_spill_load(&mut self.code, tmp, word, 1, 0).map_err(isa_err)?;
                self.src_map[self.src_map_len] = (v.0, tmp);
                self.src_map_len += 1;
            }
        }
        if self.src_map_len != 0 { self.wait(0x01)?; }
        Ok(())
    }

    fn src_reg(&self, v: VReg) -> u8 {
        match self.allocation.loc(v) {
            Location::Reg(r) => r.index(),
            Location::Spill(_) => self.src_map[..self.src_map_len]
                .iter()
                .find_map(|&(id, r)| (id == v.0).then_some(r))
                .expect("spilled input reloaded by prepare_inputs"),
        }
    }

    fn dst_reg(&mut self, v: VReg) -> u8 {
        match self.allocation.loc(v) {
            Location::Reg(r) => r.index(),
            Location::Spill(word) => {
                if let Some(&(_, r, _)) = self.dst_map[..self.dst_map_len].iter().find(|&&(id, _, _)| id == v.0) {
                    return r;
                }
                let tmp = SPILL_TMPS[self.src_map_len + self.dst_map_len];
                self.dst_map[self.dst_map_len] = (v.0, tmp, word);
                self.dst_map_len += 1;
                tmp
            }
        }
    }

    fn flush_outputs(&mut self) -> Result<(), String> {
        if self.dst_map_len != 0 {
            for i in 0..self.dst_map_len {
                let (_, tmp, word) = self.dst_map[i];
                push_spill_store(&mut self.code, word, tmp, false, 1, 0).map_err(isa_err)?;
            }
            self.wait(0x01)?;
            self.dst_map_len = 0;
        }
        self.src_map_len = 0;
        Ok(())
    }

    fn emit_op<'m>(&mut self, op: &'m MirOp, rest: &mut core::slice::Iter<'m, MirOp>) -> Result<(), String> {
        self.settle(op)?;
        let (uses, len) = op_uses(op);
        self.prepare_inputs(&uses[..len])?;
        match *op {
            MirOp::LoadUniform { dst, byte_offset } => self.load_uniforms(dst, byte_offset, rest)?,
            MirOp::TexSample { .. } => self.sample_textures(op, rest)?,
            _ => self.op(op)?,
        }
        self.flush_outputs()
    }

    fn load_uniforms(&mut self, dst: VReg, byte_offset: u32, rest: &mut core::slice::Iter<'_, MirOp>) -> Result<(), String> {
        let mut regs = [self.dst_reg(dst); 4];
        let mut n = 1;
        let run = core::iter::once(MirOp::LoadUniform { dst, byte_offset })
            .chain(rest.as_slice().iter().take(3).cloned()).collect::<Vec<_>>();
        for op in &run[uniform_run(&run, 0)][1..] {
            let &MirOp::LoadUniform { dst, .. } = op else { break };
            if let Location::Spill(word) = self.allocation.loc(dst) {
                // Keep stores to a reused scratch word separated by the usual spill wait.
                if self.dst_map[..self.dst_map_len].iter().any(|&(_, _, w)| w == word) { break; }
            }
            self.settle(op)?;
            regs[n] = self.dst_reg(dst);
            n += 1;
            rest.next();
        }
        self.loads_remaining -= n;
        if let Ok(offset) = u16::try_from(byte_offset) {
            if !self.zero_index {
                self.emit_lit(ZERO_INDEX, 0)?;
                self.zero_index = true;
            }
            self.device_load(&regs[..n], APPLE9_UNIFORM_BINDING, ZERO_INDEX, offset)
        } else {
            self.emit_lit(1, byte_offset / 4)?;
            self.device_load(&regs[..n], APPLE9_UNIFORM_BINDING, 1, 0)?;
            self.drain()
        }
    }

    /// Load consecutive words into `regs`, through `r7..r10` unless they are consecutive too.
    /// `index` must keep its value until the load completes.
    fn device_load(&mut self, regs: &[u8], binding: u8, index: u8, byte_offset: u16) -> Result<(), String> {
        let n = regs.len() as u8;
        let direct = regs.windows(2).all(|pair| pair[0] + 1 == pair[1]);
        let base = if direct { regs[0] } else { 7 };
        let has_next = self.loads_remaining != 0;
        self.reserve(LOADS, 1)?;
        self.code.extend_from_slice(
            &encode_device_load_uniform(base, binding, index, true, 32, n, 2, byte_offset, 1, has_next, 0)
                .map_err(isa_err)?,
        );
        self.issued(LOADS, span(base, n))?;
        if !direct {
            self.wait_if(|p| p.regs & span(7, 4) != 0)?;
            for (lane, &reg) in (7..).zip(regs) { self.emit_mov(reg, lane, false)?; }
        }
        Ok(())
    }

    /// Registers of a sample that can write them directly.
    fn sample_base(&self, dsts: &[Option<VReg>; 4]) -> Option<u8> {
        let mut regs = [0; 4];
        for (r, v) in regs.iter_mut().zip(dsts) {
            let Location::Reg(reg) = self.allocation.loc((*v)?) else { return None };
            *r = reg.index();
        }
        // The narrow texture instruction writes a complete RGBA
        // tuple. A hole could clobber another live register.
        (regs[0] <= SAMPLE_LIMIT - 4 && regs.windows(2).all(|p| p[0] + 1 == p[1])).then_some(regs[0])
    }

    /// Issue `first` and the samples right behind it. One wait covers all their coordinates.
    fn sample_textures<'m>(&mut self, first: &'m MirOp, rest: &mut core::slice::Iter<'m, MirOp>) -> Result<(), String> {
        const GROUP: usize = MAX_IN_FLIGHT / 2; // two publications each
        let mut group = [first; GROUP];
        let mut n = 1;
        let MirOp::TexSample { dsts, .. } = first else { return Err("expected an Apple9 texture sample".into()) };
        // A spilling shader reloads and stores the operands of one sample at a time.
        let mut written = self.sample_base(dsts).filter(|_| self.allocation.spill_words == 0).map(|r| span(r, 4));
        while let (Some(busy), true) = (written, n < GROUP) {
            let Some(op @ MirOp::TexSample { coord_x, coord_y, dsts, .. }) = rest.as_slice().first() else { break };
            let Some(base) = self.sample_base(dsts) else { break };
            let coords = span(self.src_reg(*coord_x), 1) | span(self.src_reg(*coord_y), 1);
            if busy & (span(base, 4) | coords) != 0 { break; }
            self.settle(op)?;
            written = Some(busy | span(base, 4));
            group[n] = op;
            n += 1;
            rest.next();
        }
        self.reserve(SAMPLES, n)?;
        let first_pair = self.pending[SAMPLES].count;
        for (pair, op) in (first_pair..).zip(&group[..n]) {
            let MirOp::TexSample { coord_x, coord_y, .. } = op else { unreachable!() };
            let cr = 2 * pair as u8;
            self.publish(cr, self.src_reg(*coord_x))?;
            self.publish(cr + 1, self.src_reg(*coord_y))?;
        }
        self.wait(0x01)?;
        // The coordinates left their registers; free the spill temporaries for up to 4 results.
        self.src_map_len = 0;
        for (pair, op) in (first_pair..).zip(&group[..n]) {
            let MirOp::TexSample { kind, tex_slot, samp_slot, dsts, .. } = op else { unreachable!() };
            let tex = u8::try_from(*tex_slot).map_err(|_| "Apple9 texture slot overflow")?;
            let samp = u8::try_from(*samp_slot).map_err(|_| "Apple9 sampler slot overflow")?;
            let encode = match kind {
                TexSampleKind::Implicit => encode_texture_sample_2d_implicit,
                TexSampleKind::Lod => encode_texture_sample_2d_lod0,
                _ => return Err(format!("unsupported Apple9 draw operation: {op:?}")),
            };
            let direct = self.sample_base(dsts);
            let base = direct.unwrap_or(7);
            self.code.extend_from_slice(&encode(base, 2 * pair as u8, tex, samp, 2, 0).map_err(isa_err)?);
            self.issued(SAMPLES, span(base, 4))?;
            if direct.is_none() {
                self.wait_if(|p| p.regs & span(7, 4) != 0)?;
                for (lane, v) in (7..).zip(dsts) {
                    if let Some(v) = v {
                        let d = self.dst_reg(*v);
                        self.emit_mov(d, lane, false)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn note_pub(&mut self, slots: u16) {
        self.pub_count = self.pub_count.max(slots);
    }

    fn emit_lit(&mut self, dst: u8, bits: u32) -> Result<(), String> {
        self.code.extend_from_slice(&encode_literal32(dst, bits).map_err(isa_err)?);
        Ok(())
    }

    fn emit_mov(&mut self, dst: u8, src: u8, live: bool) -> Result<(), String> {
        if dst != src {
            push_mov_gpr(&mut self.code, dst, src, live, 0).map_err(isa_err)?;
        }
        Ok(())
    }

    fn emit_prologue(&mut self, mir: &MirProg) -> Result<(), String> {
        if self.vertex {
            let needs_vid = mir.ops.iter().any(|op| {
                matches!(op, MirOp::LoadVertexId { .. } | MirOp::LoadAttrVec4 { is_instance: false, .. })
            });
            let needs_iid = mir.ops.iter().any(|op| {
                matches!(op, MirOp::LoadInstanceId { .. } | MirOp::LoadAttrVec4 { is_instance: true, .. })
            });
            if needs_vid {
                self.code.extend_from_slice(&encode_get_sr32_lo(5, sr::VERTEX_ID, 1).map_err(isa_err)?);
            }
            if needs_iid {
                self.code.extend_from_slice(&encode_get_sr32_lo(6, sr::INSTANCE_ID, 1).map_err(isa_err)?);
            }
            if needs_vid || needs_iid { self.wait(0x01)?; }
            for (stream, words) in [self.info.geometry_words, self.info.instance_words].into_iter().enumerate() {
                let raw = mir.ops.iter().any(|op| match op {
                    MirOp::LoadVertexId { .. } => stream == 0,
                    MirOp::LoadInstanceId { .. } => stream == 1,
                    _ => false,
                });
                let fetched = mir.ops.iter()
                    .any(|op| matches!(op, MirOp::LoadAttrVec4 { is_instance, .. } if usize::from(*is_instance) == stream));
                if raw || !fetched { continue; }
                self.scaled[stream] = true;
                if words != 1 {
                    let id = IDS[stream];
                    self.emit_lit(1, words as u32)?;
                    self.emit_lit(2, 0)?;
                    self.code.extend_from_slice(&encode_imad(id, id, 1, 2, false, false, false, 0).map_err(isa_err)?);
                }
            }
        } else {
            // Load hardware sample coverage into r5 for TILE_STORE and optional discard.
            self.code.extend_from_slice(&encode_get_sr32_lo(5, sr::SAMPLE_MASK, 1).map_err(isa_err)?);
            self.wait(0x01)?;
            if !self.uses_discard {
                // Keep only the active sample bits [3:0] when discard does not need control bits [7:4].
                self.emit_lit(0, 0x0f)?;
                self.code.extend_from_slice(
                    &encode_logic_ext(Apple9LogicOp::And, 5, 5, 0, false, false, 0).map_err(isa_err)?,
                );
            }
            // Precompute W = 1 / (1/W) into r6 once if any perspective-interpolated varying is read.
            let needs_persp = mir.ops.iter().any(|op| {
                matches!(op, MirOp::InterpVarying { mode: InterpMode::Perspective, .. })
            });
            if needs_persp {
                self.code.extend_from_slice(&encode_iter_linear(6, 0).map_err(isa_err)?);
                self.code.extend_from_slice(
                    &encode_fspecial(Apple9FSpecialOp::Rcp, 6, 6, false, 0).map_err(isa_err)?,
                );
            }
        }
        Ok(())
    }

    fn emit(&mut self, mir: &MirProg) -> Result<(), String> {
        use MirOp::*;
        self.emit_prologue(mir)?;
        let ops = &mir.ops;
        let branches = ops.iter().any(|op| {
            matches!(op, Discard | Jump(_) | BranchIfZero { .. } | BranchIfNonZero { .. })
        });
        if !branches {
            let mut rest = ops.iter();
            while let Some(op) = rest.next() {
                self.emit_op(op, &mut rest)?;
            }
            return Ok(());
        }

        // Structured CFG reconvergence via r12 (next basic block), identical to AGX2 lowering.
        let blocks = Blocks::new(mir)?;
        let starts = &blocks.starts;
        let target = |l| u32::try_from(blocks.target(l)?).map_err(|_| String::from("too many Apple9 blocks"));
        let (resume, has_loop) = empty_mask_targets(ops, &blocks)?;
        let mut skips = Vec::with_capacity(starts.len() - 1);
        self.emit_lit(12, 0)?;
        let loop_head = self.code.len();
        let exit_block = u32::try_from(starts.len() - 1).map_err(|_| "too many Apple9 blocks")?;
        for (block, range) in starts.windows(2).enumerate() {
            let next = u32::try_from(block + 1).map_err(|_| "too many Apple9 blocks")?;
            self.zero_index = false;
            self.emit_lit(13, block as u32)?;
            self.code.extend_from_slice(
                &encode_pred_cmp_ext(Apple9PredExtCond::Ieq, 0, false, 12, 13, true, false, 0)
                    .map_err(isa_err)?,
            );
            self.code.extend_from_slice(&encode_exec_mask_push(0, false, 0).map_err(isa_err)?);
            let skip_at = self.code.len();
            self.code.extend_from_slice(&[0u8; 10]);
            if !matches!(ops[range[1] - 1], Jump(_) | Discard) {
                self.emit_lit(12, next)?;
            }
            let mut rest = ops[range[0]..range[1]].iter();
            while let Some(op) = rest.next() {
                match *op {
                    Discard => {
                        self.drain()?;
                        self.emit_discard()?;
                        self.emit_lit(12, exit_block)?;
                    }
                    Jump(l) => self.emit_lit(12, target(l)?)?,
                    BranchIfZero { cond, target: l } | BranchIfNonZero { cond, target: l } => {
                        self.settle(op)?;
                        self.prepare_inputs(&[cond])?;
                        let r_cond = self.src_reg(cond);
                        self.emit_lit(13, target(l)?)?;
                        self.emit_lit(0, 0)?;
                        let (yes, no) = if matches!(op, BranchIfZero { .. }) { (13, 12) } else { (12, 13) };
                        self.code.extend_from_slice(
                            &encode_select(
                                Apple9SelectCond::Ilt,
                                true,
                                12,
                                r_cond,
                                0,
                                yes,
                                no,
                                0b1101,
                                0,
                            )
                            .map_err(isa_err)?,
                        );
                        self.src_map_len = 0;
                    }
                    _ => self.emit_op(op, &mut rest)?,
                }
            }
            // Successors do not know what this block left outstanding.
            self.drain()?;
            skips.push((skip_at, self.code.len()));
            self.code.extend_from_slice(&encode_exec_mask_pop(0).map_err(isa_err)?);
        }
        for (block, &(skip_at, _)) in skips.iter().enumerate() {
            // Pop exactly the mask we pushed, immediately before the resume block.
            let disp = skips[resume[block] - 1].1 as i64 - skip_at as i64;
            self.code[skip_at..skip_at + 10]
                .copy_from_slice(&encode_branch(false, disp, 0).map_err(isa_err)?);
        }
        if has_loop {
            self.emit_lit(13, exit_block)?;
            self.code.extend_from_slice(
                &encode_pred_cmp_ext(Apple9PredExtCond::Ieq, 0, true, 12, 13, true, false, 0)
                    .map_err(isa_err)?,
            );
            self.code.extend_from_slice(&encode_loop_mask_update(0, false, 0).map_err(isa_err)?);
            let back_at = self.code.len();
            let disp = (loop_head as i64) - (back_at as i64);
            self.code.extend_from_slice(&encode_branch(true, disp, 0).map_err(isa_err)?);
            self.code.extend_from_slice(&encode_loop_mask_pop(0).map_err(isa_err)?);
        }
        Ok(())
    }

    fn emit_discard(&mut self) -> Result<(), String> {
        // Pack coverage control word from r5 (raw GET_SR(0x10c2)) with affected=mask, live=0:
        // r1 = r5 & 0x0f; r2 = r5 & 0xf0; r3 = (r1 << 4) & r2; r1 = r1 * 256 + r3.
        self.emit_lit(0, 0x0f)?;
        self.code.extend_from_slice(
            &encode_logic_ext(Apple9LogicOp::And, 1, 5, 0, true, false, 0).map_err(isa_err)?,
        );
        self.emit_lit(0, 0xf0)?;
        self.code.extend_from_slice(
            &encode_logic_ext(Apple9LogicOp::And, 2, 5, 0, true, false, 0).map_err(isa_err)?,
        );
        self.code.extend_from_slice(&encode_shift_imm(false, 3, 1, 4, 0, true, 0).map_err(isa_err)?);
        self.code.extend_from_slice(
            &encode_logic_ext(Apple9LogicOp::And, 3, 3, 2, false, false, 0).map_err(isa_err)?,
        );
        self.emit_lit(2, 256)?;
        self.code.extend_from_slice(
            &encode_imad(1, 1, 2, 3, false, false, false, 0).map_err(isa_err)?,
        );
        push_pub_mov(&mut self.code, 0, 1, false, 1, 0).map_err(isa_err)?;
        self.note_pub(1);
        self.wait(0x01)?;
        self.code.extend_from_slice(&encode_tile_access(0x600).map_err(isa_err)?);
        self.code.extend_from_slice(&encode_tile_access(0x001).map_err(isa_err)?);
        self.code.extend_from_slice(&encode_coverage(0, 0).map_err(isa_err)?);
        self.code.extend_from_slice(&encode_tile_fence(0x001, 0).map_err(isa_err)?);
        Ok(())
    }

    fn op(&mut self, op: &MirOp) -> Result<(), String> {
        use MirOp::*;
        match *op {
            Const { dst, bits } => {
                let d = self.dst_reg(dst);
                self.emit_lit(d, bits)
            }
            Mov { dst, src } => {
                let (d, s) = (self.dst_reg(dst), self.src_reg(src));
                self.emit_mov(d, s, true)
            }
            Unary { op, dst, src } => {
                let (d, s) = (self.dst_reg(dst), self.src_reg(src));
                if op == MirAluOp::F32ToF16 { return self.narrow(d, s, self.packed[dst.0 as usize]); }
                self.unary(op, d, s)
            }
            Binary { op, dst, a, b } => {
                let (d, ra, rb) = (self.dst_reg(dst), self.src_reg(a), self.src_reg(b));
                self.binary(op, d, ra, rb)
            }
            Fma { dst, a, b, c } => {
                let (d, ra, rb, rc) = (self.dst_reg(dst), self.src_reg(a), self.src_reg(b), self.src_reg(c));
                self.code.extend_from_slice(
                    &encode_ffma(d, ra, rb, rc, true, true, true, 0)
                        .map_err(isa_err)?,
                );
                Ok(())
            }
            Select { dst, cond, a, b } => {
                let (d, rc, ra, rb) = (self.dst_reg(dst), self.src_reg(cond), self.src_reg(a), self.src_reg(b));
                self.emit_lit(0, 0)?;
                self.code.extend_from_slice(
                    &encode_select(
                        Apple9SelectCond::Ilt,
                        true,
                        d,
                        rc,
                        0,
                        rb,
                        ra,
                        0b1101,
                        0,
                    )
                    .map_err(isa_err)?,
                );
                Ok(())
            }
            LoadVertexId { dst } => {
                let d = self.dst_reg(dst);
                self.emit_mov(d, 5, true)
            }
            LoadInstanceId { dst } => {
                let d = self.dst_reg(dst);
                self.emit_mov(d, 6, true)
            }
            LoadAttrVec4 { dsts, is_instance, word_offset, .. } => {
                let stream = usize::from(is_instance);
                let (binding, stride) = [
                    (APPLE9_GEOMETRY_BINDING, self.info.geometry_words),
                    (APPLE9_INSTANCE_BINDING, self.info.instance_words),
                ][stream];
                let n = dsts.iter().rposition(Option::is_some).ok_or("empty attribute fetch")? + 1;
                if usize::from(word_offset) + n > stride {
                    return Err("attribute crosses its record".into());
                }
                let mut regs = [7, 8, 9, 10];
                let named = dsts[..n].iter().all(Option::is_some);
                if named {
                    for (r, v) in regs.iter_mut().zip(dsts.iter().flatten()) { *r = self.dst_reg(*v); }
                }
                self.loads_remaining -= 1;
                if self.scaled[stream] {
                    let offset = u16::try_from(4 * u32::from(word_offset))
                        .map_err(|_| "Apple9 attribute offset exceeds 16 bits")?;
                    self.device_load(&regs[..n], binding, IDS[stream], offset)?;
                } else {
                    // The shader reads the ID itself, so its record index lives in a temporary.
                    self.emit_lit(1, stride as u32)?;
                    self.emit_lit(2, u32::from(word_offset))?;
                    self.code.extend_from_slice(
                        &encode_imad(1, IDS[stream], 1, 2, true, false, false, 0).map_err(isa_err)?,
                    );
                    self.device_load(&regs[..n], binding, 1, 0)?;
                    self.drain()?;
                }
                if !named {
                    self.drain()?;
                    for (lane, v) in (7..).zip(dsts) {
                        if let Some(v) = v {
                            let d = self.dst_reg(v);
                            self.emit_mov(d, lane, false)?;
                        }
                    }
                }
                Ok(())
            }
            LoadFragCoord { dsts } => {
                if let Some(vx) = dsts[0] {
                    let d = self.dst_reg(vx);
                    self.code.extend_from_slice(&encode_get_sr32_lo(1, sr::PIXEL_COORD_X, 1).map_err(isa_err)?);
                    self.wait(0x01)?;
                    self.code.extend_from_slice(&encode_i2f32(1, 1, false, false, 0).map_err(isa_err)?);
                    self.emit_lit(2, 0.5f32.to_bits())?;
                    self.code.extend_from_slice(
                        &encode_float2(Apple9Float2Op::Fadd, d, 1, 2, false, false, 0)
                            .map_err(isa_err)?,
                    );
                }
                if let Some(vy) = dsts[1] {
                    let d = self.dst_reg(vy);
                    self.code.extend_from_slice(&encode_get_sr32_lo(1, sr::PIXEL_COORD_Y, 1).map_err(isa_err)?);
                    self.wait(0x01)?;
                    self.code.extend_from_slice(&encode_i2f32(1, 1, false, false, 0).map_err(isa_err)?);
                    self.emit_lit(2, 0.5f32.to_bits())?;
                    self.code.extend_from_slice(
                        &encode_float2(Apple9Float2Op::Fadd, d, 1, 2, false, false, 0)
                            .map_err(isa_err)?,
                    );
                }
                if let Some(vz) = dsts[2] {
                    let d = self.dst_reg(vz);
                    let cf = frag_coord_z_coefficient(self.varyings)?;
                    self.code.extend_from_slice(&encode_iter_linear(d, cf).map_err(isa_err)?);
                }
                if let Some(vw) = dsts[3] {
                    let d = self.dst_reg(vw);
                    self.code.extend_from_slice(&encode_iter_linear(d, 0).map_err(isa_err)?);
                }
                Ok(())
            }
            InterpVarying { dst, param_idx, chan, mode } => {
                let lane = 4 * param_idx + chan;
                let packed = self
                    .packed_varying(lane)
                    .ok_or_else(|| format!("unmapped Apple9 varying lane {lane}"))?;
                let cf = 1 + packed;
                let d = self.dst_reg(dst);
                match mode {
                    InterpMode::ScreenLinear => {
                        self.code.extend_from_slice(&encode_iter_linear(d, cf).map_err(isa_err)?);
                    }
                    InterpMode::Flat => {
                        // ITER_FLAT writes 3 consecutive GPRs r1..r3 asynchronously; the flat scalar is r3.
                        self.code.extend_from_slice(&encode_iter_flat(1, cf, 1).map_err(isa_err)?);
                        self.wait(0x01)?;
                        self.emit_mov(d, 3, false)?;
                    }
                    InterpMode::Perspective => {
                        self.code.extend_from_slice(&encode_iter_linear(1, cf).map_err(isa_err)?);
                        self.code.extend_from_slice(
                            &encode_fmul_project(d, 1, 6, cf, false, true).map_err(isa_err)?,
                        );
                    }
                }
                Ok(())
            }
            Deriv { dy, dst, src } => {
                let (d, s) = (self.dst_reg(dst), self.src_reg(src));
                self.code.extend_from_slice(
                    &encode_derivative(dy, d, s, true, 0).map_err(isa_err)?,
                );
                Ok(())
            }
            ExportPos { xyzw } | ExportParam { xyzw, .. } => {
                let param = match op {
                    ExportParam { param_idx, .. } => Some(param_idx),
                    _ => None,
                };
                // `VARY_STORE` reads its publication register asynchronously without a producer
                // scoreboard slot, so each exported UVS slot owns its own disjoint `cr(uvs_slot)`.
                let mut published = [None; 4];
                let mut count = 0usize;
                for (i, v) in xyzw.iter().enumerate() {
                    if let Some(v) = v {
                        let uvs_slot = match param {
                            Some(p) => {
                                let Some(packed) = self.packed_varying(4 * p + i as u8) else {
                                    continue;
                                };
                                4u16 + u16::from(packed)
                            }
                            None => i as u16,
                        };
                        let cr = u8::try_from(uvs_slot)
                            .map_err(|_| format!("Apple9 UVS export slot {uvs_slot} exceeds cr0..cr255"))?;
                        let rv = self.src_reg(*v);
                        self.publish(cr, rv)?;
                        published[count] = Some((cr, uvs_slot));
                        count += 1;
                    }
                }
                if count != 0 {
                    self.wait(0x01)?;
                    for (cr, uvs_slot) in published.into_iter().flatten() {
                        self.code.extend_from_slice(
                            &encode_vary_store(cr, uvs_slot, 0).map_err(isa_err)?,
                        );
                    }
                }
                Ok(())
            }
            ExportMrt { target, rgba } => self.emit_export_mrt(target, rgba),
            Label(_) => Ok(()),
            _ => Err(format!("unsupported Apple9 draw operation: {op:?}")),
        }
    }

    fn emit_export_mrt(&mut self, target: u8, rgba: [Option<makepad_os_amd_isa::VReg>; 4]) -> Result<(), String> {
        if target >= 8 {
            return Err(format!("Apple9 colour target {target} out of range"));
        }
        self.drain()?;
        for (i, v) in rgba.into_iter().enumerate() {
            let d = 7 + i as u8;
            match v {
                Some(v) => self.emit_mov(d, self.src_reg(v), true)?,
                None => self.emit_lit(d, 0)?,
            }
        }
        let at = self.code.len();
        let word = target * self.options.format.words();
        emit_color_export(&mut self.code, &self.options.target(), word, self.uses_discard)?;
        self.zero_index = false;
        let span = |n: usize| u32::try_from(n).map_err(|_| "Apple9 stage exceeds u32".to_string());
        self.exports.push(Export { target, at: span(at)?, end: span(self.code.len())? });
        Ok(())
    }

    fn binary(&mut self, op: MirAluOp, d: u8, a: u8, b: u8) -> Result<(), String> {
        use MirAluOp::*;
        match op {
            Fadd | Fsub | Fmul => {
                let fop = match op {
                    Fadd => Apple9Float2Op::Fadd,
                    Fsub => Apple9Float2Op::Fsub,
                    _ => Apple9Float2Op::Fmul,
                };
                self.code.extend_from_slice(&encode_float2(fop, d, a, b, true, true, 0).map_err(isa_err)?);
            }
            Iadd => {
                self.code.extend_from_slice(&encode_iadd(d, a, b, 0, true, true, 0).map_err(isa_err)?);
            }
            Isub => {
                self.code.extend_from_slice(&encode_isub(d, a, b, 0, true, true, 0).map_err(isa_err)?);
            }
            Imul => {
                self.emit_lit(0, 0)?;
                self.code.extend_from_slice(&encode_imad(d, a, b, 0, true, true, false, 0).map_err(isa_err)?);
            }
            Iand | Ior | Ixor => {
                let lop = match op {
                    Iand => Apple9LogicOp::And,
                    Ior => Apple9LogicOp::Or,
                    _ => Apple9LogicOp::Xor,
                };
                self.code.extend_from_slice(&encode_logic_ext(lop, d, a, b, true, true, 0).map_err(isa_err)?);
            }
            Ishl | Ishr | Ushr => {
                let sop = match op {
                    Ishl => Apple9ShiftOp::Shl,
                    Ishr => Apple9ShiftOp::Ishr,
                    _ => Apple9ShiftOp::Ushr,
                };
                push_shift_var(&mut self.code, sop, d, a, b, true, true, 0).map_err(isa_err)?;
            }
            Fmin | Fmax | Imin | Imax | Umin | Umax => {
                let mop = match op {
                    Fmin => Apple9MinMaxOp::Fmin,
                    Fmax => Apple9MinMaxOp::Fmax,
                    Imin => Apple9MinMaxOp::Imin,
                    Imax => Apple9MinMaxOp::Imax,
                    Umin => Apple9MinMaxOp::Umin,
                    _ => Apple9MinMaxOp::Umax,
                };
                self.code.extend_from_slice(&encode_minmax(mop, d, a, b, true, true, 0).map_err(isa_err)?);
            }
            Feq | Fne | Flt | Fle | Ieq | Ine | Ilt | Ile | Ult | Ule => {
                self.emit_lit(1, u32::MAX)?;
                self.emit_lit(2, 0)?;
                let (cond, eq, ca, cb, yes, no) = match op {
                    Feq => (Apple9SelectCond::Feq, true, a, b, 1, 2),
                    Fne => (Apple9SelectCond::Feq, true, a, b, 2, 1),
                    Flt => (Apple9SelectCond::Flt, false, a, b, 1, 2),
                    Fle => (Apple9SelectCond::Fgt, true, b, a, 1, 2), // b >= a
                    Ieq => (Apple9SelectCond::Ilt, true, a, b, 1, 2), // T8132 ILT|EQ == IEQ
                    Ine => (Apple9SelectCond::Ilt, true, a, b, 2, 1),
                    Ilt => (Apple9SelectCond::Ilt, false, a, b, 1, 2),
                    Ile => (Apple9SelectCond::Igt, false, a, b, 2, 1), // !(a > b)
                    Ult => (Apple9SelectCond::Ult, false, a, b, 1, 2),
                    _ => (Apple9SelectCond::Ugt, false, a, b, 2, 1),   // !(a > b)
                };
                self.code.extend_from_slice(
                    &encode_select(cond, eq, d, ca, cb, yes, no, 0b0011, 0).map_err(isa_err)?,
                );
            }
            _ => return Err(format!("invalid Apple9 binary operator {op:?}")),
        }
        Ok(())
    }

    /// Convert to f16 in the low half of `d`. The conversion leaves the upper half alone, so
    /// clear it first when a bitwise operation reads the whole word.
    fn narrow(&mut self, d: u8, a: u8, clear: bool) -> Result<(), String> {
        let t = if clear && d == a { 1 } else { d };
        if clear { self.emit_lit(t, 0)?; }
        put(&mut self.code, encode_half_conv(t, a, false, false, false, true, 0))?;
        self.emit_mov(d, t, false)
    }

    fn unary(&mut self, op: MirAluOp, d: u8, a: u8) -> Result<(), String> {
        use MirAluOp::*;
        match op {
            Fmov => self.emit_mov(d, a, true)?,
            Fabs => {
                self.emit_lit(1, 0x7fff_ffff)?;
                self.code.extend_from_slice(
                    &encode_logic_ext(Apple9LogicOp::And, d, a, 1, true, false, 0).map_err(isa_err)?,
                );
            }
            Fneg => {
                self.emit_lit(1, 0x8000_0000)?;
                self.code.extend_from_slice(
                    &encode_logic_ext(Apple9LogicOp::Xor, d, a, 1, true, false, 0).map_err(isa_err)?,
                );
            }
            F16ToF32 => {
                self.code.extend_from_slice(
                    &encode_half_conv(d, a, true, false, false, true, 0).map_err(isa_err)?,
                );
            }
            Ffloor | Fceil | Fround | Ftrunc | Frcp | Frsqrt | Fexp2 | Flog2 => {
                let sop = match op {
                    Ffloor => Apple9FSpecialOp::Floor,
                    Fceil => Apple9FSpecialOp::Ceil,
                    Fround => Apple9FSpecialOp::RoundEven,
                    Ftrunc => Apple9FSpecialOp::Trunc,
                    Frcp => Apple9FSpecialOp::Rcp,
                    Frsqrt => Apple9FSpecialOp::Rsqrt,
                    Fexp2 => Apple9FSpecialOp::Exp2,
                    _ => Apple9FSpecialOp::Log2,
                };
                self.code.extend_from_slice(&encode_fspecial(sop, d, a, true, 0).map_err(isa_err)?);
            }
            Ffract => {
                self.code.extend_from_slice(
                    &encode_fspecial(Apple9FSpecialOp::Floor, 1, a, true, 0).map_err(isa_err)?,
                );
                self.code.extend_from_slice(
                    &encode_float2(Apple9Float2Op::Fsub, d, a, 1, true, false, 0).map_err(isa_err)?,
                );
            }
            Fsqrt => {
                self.code.extend_from_slice(
                    &encode_fspecial(Apple9FSpecialOp::SqrtFactor, 1, a, true, 0).map_err(isa_err)?,
                );
                self.code.extend_from_slice(
                    &encode_float2(Apple9Float2Op::Fmul, d, a, 1, true, false, 0).map_err(isa_err)?,
                );
            }
            Inot => {
                self.emit_lit(1, u32::MAX)?;
                self.code.extend_from_slice(
                    &encode_logic_ext(Apple9LogicOp::Xor, d, a, 1, true, false, 0).map_err(isa_err)?,
                );
            }
            F2i | F2u => {
                self.code.extend_from_slice(&encode_f2i32(d, a, op == F2i, true, 0).map_err(isa_err)?);
            }
            I2f | U2f => {
                self.code.extend_from_slice(&encode_i2f32(d, a, op == I2f, true, 0).map_err(isa_err)?);
            }
            FsinTurns | FcosTurns => self.sine(d, a, op == FcosTurns)?,
            _ => return Err(format!("invalid Apple9 unary operator {op:?}")),
        }
        Ok(())
    }

    // Fold turns into quadrant `p in [0, 1]` and evaluate native Apple9 SFU `FSIN_FACTOR`:
    // `FSIN_FACTOR(p) = sin(pi * p / 2) / p`, then restore the folded turn's sign bit.
    fn sine(&mut self, d: u8, a: u8, cosine: bool) -> Result<(), String> {
        self.code.extend_from_slice(
            &encode_fspecial(Apple9FSpecialOp::RoundEven, 1, a, true, 0).map_err(isa_err)?,
        );
        self.code.extend_from_slice(
            &encode_float2(Apple9Float2Op::Fsub, 1, a, 1, true, false, 0).map_err(isa_err)?,
        );
        if cosine {
            self.emit_lit(2, 0.25f32.to_bits())?;
            self.code.extend_from_slice(
                &encode_float2(Apple9Float2Op::Fadd, 1, 1, 2, false, false, 0).map_err(isa_err)?,
            );
            self.code.extend_from_slice(
                &encode_fspecial(Apple9FSpecialOp::RoundEven, 2, 1, true, 0).map_err(isa_err)?,
            );
            self.code.extend_from_slice(
                &encode_float2(Apple9Float2Op::Fsub, 1, 1, 2, false, false, 0).map_err(isa_err)?,
            );
        }
        // r2 = abs(r1) in [0, 0.5]
        self.emit_lit(0, 0x7fff_ffff)?;
        self.code.extend_from_slice(
            &encode_logic_ext(Apple9LogicOp::And, 2, 1, 0, true, false, 0).map_err(isa_err)?,
        );
        // r3 = 0.5 - r2; r2 = min(r2, r3) in [0, 0.25]
        self.emit_lit(0, 0.5f32.to_bits())?;
        self.code.extend_from_slice(
            &encode_float2(Apple9Float2Op::Fsub, 3, 0, 2, false, true, 0).map_err(isa_err)?,
        );
        self.code.extend_from_slice(
            &encode_minmax(Apple9MinMaxOp::Fmin, 2, 2, 3, false, false, 0).map_err(isa_err)?,
        );
        // p = r2 * 4.0 in [0, 1]; r3 = FSIN_FACTOR(p); r2 = p * r3
        self.emit_lit(0, 4.0f32.to_bits())?;
        self.code.extend_from_slice(
            &encode_float2(Apple9Float2Op::Fmul, 2, 2, 0, false, false, 0).map_err(isa_err)?,
        );
        self.code.extend_from_slice(
            &encode_fspecial(Apple9FSpecialOp::SinFactor, 3, 2, true, 0).map_err(isa_err)?,
        );
        self.code.extend_from_slice(
            &encode_float2(Apple9Float2Op::Fmul, 2, 2, 3, false, false, 0).map_err(isa_err)?,
        );
        // Restore sign bit from r1: d = r2 ^ (r1 & 0x8000_0000)
        self.emit_lit(0, 0x8000_0000)?;
        self.code.extend_from_slice(
            &encode_logic_ext(Apple9LogicOp::And, 1, 1, 0, false, false, 0).map_err(isa_err)?,
        );
        self.code.extend_from_slice(
            &encode_logic_ext(Apple9LogicOp::Xor, d, 2, 1, false, false, 0).map_err(isa_err)?,
        );
        Ok(())
    }
}

/// Tilebuffer words one sample may span (`TILE_LOAD` / `TILE_STORE` word offsets and the
/// 128-byte launch-stub tile size).
const APPLE9_TILE_WORDS: usize = 32;

fn put<const N: usize>(code: &mut Vec<u8>, bytes: Result<[u8; N], apple_agx::IsaError>) -> Result<(), String> {
    code.extend_from_slice(&bytes.map_err(isa_err)?);
    Ok(())
}

fn lit(code: &mut Vec<u8>, dst: u8, value: f32) -> Result<(), String> {
    put(code, encode_literal32(dst, value.to_bits()))
}

/// Blend, pack and store the colour output in `r7..r10` at tilebuffer word `word`. The destination
/// unpacks into `r1..r4`; `r0` and `r11` are temporaries and `r5` holds the sample mask.
pub(crate) fn emit_color_export(code: &mut Vec<u8>, target: &ColorTarget, word: u8, uses_discard: bool) -> Result<(), String> {
    let mask = target.write_mask & 0xf;
    if mask == 0 {
        return Ok(());
    }
    let format = target.format;
    if usize::from(word) + usize::from(format.words()) > APPLE9_TILE_WORDS {
        return Err("Apple9 colour targets exceed the 128-byte tile sample".into());
    }
    put(code, encode_tile_access(0x600))?;
    put(code, encode_tile_access(0x80c))?;
    if target.reads_tile() {
        load_destination(code, format, word)?;
        if target.blend == Some(Blend::ADD) && format.is_unorm() {
            // A UNORM source clamps before it blends. The pack clamps the sum, so only a
            // negative source could still take from the destination.
            lit(code, 11, 0.0)?;
            for s in 7..=10u8 { put(code, encode_minmax(Apple9MinMaxOp::Fmax, s, s, 11, true, true, 0))?; }
        }
        match target.blend {
            Some(blend) if mask == 0xf && over_fast_path(code, blend)? => {}
            Some(blend) => blend_channels(code, blend)?,
            None => {}
        }
        for c in (0..4u8).filter(|c| mask & (1 << c) == 0) {
            push_mov_gpr(code, 7 + c, 1 + c, true, 0).map_err(isa_err)?;
        }
    }
    let regs: &[u8] = match format {
        TileFormat::Unorm8 | TileFormat::R8 | TileFormat::Rg8 => {
            put(code, encode_pack_unorm_4x8(11, 7, 8, 9, 10, 0))?;
            &[11]
        }
        TileFormat::Rgb10A2 => {
            put(code, encode_pack_rgb10a2(11, 7, 8, 9, 10, 0, 0))?;
            &[11]
        }
        TileFormat::F16x4 => {
            // NEEDS-PROBE: HALF_CONV into the high half keeps the low half.
            for (c, (dst, hi)) in [(1, false), (1, true), (2, false), (2, true)].into_iter().enumerate() {
                put(code, encode_half_conv(dst, 7 + c as u8, false, hi, false, true, 0))?;
            }
            &[1, 2]
        }
        TileFormat::F32 => &[7],
        TileFormat::F32x4 => &[7, 8, 9, 10],
    };
    let mask_reg = if uses_discard {
        put(code, encode_literal32(0, 0x0f))?;
        put(code, encode_logic_ext(Apple9LogicOp::And, 0, 5, 0, true, false, 0))?;
        0u8
    } else {
        5u8
    };
    for (i, &r) in regs.iter().enumerate() {
        put(code, encode_tile_store(r, mask_reg, true, word + i as u8, 0))?;
    }
    put(code, encode_tile_fence(0x020c, 0))
}

/// Read the destination sample at `word` into FP32 `r1..r4`; absent channels read as `(0, 0, 1)`.
fn load_destination(code: &mut Vec<u8>, format: TileFormat, word: u8) -> Result<(), String> {
    let wait = |code: &mut Vec<u8>| put(code, encode_wait(0x01));
    match format {
        TileFormat::Unorm8 | TileFormat::R8 | TileFormat::Rg8 => {
            put(code, encode_tile_load(11, word, 1, 0))?;
            wait(code)?;
            put(code, encode_unpack_norm(1, 11, false, unpack_mode::UNORM8, true, 0))?;
            if format == TileFormat::Unorm8 {
                put(code, encode_unpack_norm(3, 11, true, unpack_mode::UNORM8, false, 0))?;
            } else {
                if format == TileFormat::R8 {
                    lit(code, 2, 0.0)?;
                }
                lit(code, 3, 0.0)?;
                lit(code, 4, 1.0)?;
            }
        }
        TileFormat::Rgb10A2 => {
            put(code, encode_tile_load(11, word, 1, 0))?;
            wait(code)?;
            unpack_rgb10a2_dst(code)?;
        }
        TileFormat::F16x4 => {
            put(code, encode_tile_load(11, word, 1, 0))?;
            put(code, encode_tile_load(0, word + 1, 1, 0))?;
            wait(code)?;
            for (c, (src, hi)) in [(11, false), (11, true), (0, false), (0, true)].into_iter().enumerate() {
                put(code, encode_half_conv(1 + c as u8, src, true, false, hi, true, 0))?;
            }
        }
        TileFormat::F32 => {
            put(code, encode_tile_load(1, word, 1, 0))?;
            wait(code)?;
            lit(code, 2, 0.0)?;
            lit(code, 3, 0.0)?;
            lit(code, 4, 1.0)?;
        }
        TileFormat::F32x4 => {
            for c in 0..4u8 {
                put(code, encode_tile_load(1 + c, word + c, 1, 0))?;
            }
            wait(code)?;
        }
    }
    Ok(())
}

fn unpack_rgb10a2_dst(code: &mut Vec<u8>) -> Result<(), String> {
    // Unpack packed R10G10B10A2 u32 in r11 into FP32 [r1=R, r2=G, r3=B, r4=A].
    put(code, encode_literal32(0, 0x3ff))?;
    put(code, encode_logic_ext(Apple9LogicOp::And, 1, 11, 0, true, true, 0))?;
    put(code, encode_shift_imm(true, 2, 11, 10, 0, true, 0))?;
    put(code, encode_logic_ext(Apple9LogicOp::And, 2, 2, 0, false, true, 0))?;
    put(code, encode_shift_imm(true, 3, 11, 20, 0, true, 0))?;
    put(code, encode_logic_ext(Apple9LogicOp::And, 3, 3, 0, false, false, 0))?;
    put(code, encode_shift_imm(true, 4, 11, 30, 0, false, 0))?;
    lit(code, 0, 1.0 / 1023.0)?;
    for c in 1..=3u8 {
        put(code, encode_i2f32(c, c, false, false, 0))?;
        put(code, encode_float2(Apple9Float2Op::Fmul, c, c, 0, false, c < 3, 0))?;
    }
    lit(code, 0, 1.0 / 3.0)?;
    put(code, encode_i2f32(4, 4, false, false, 0))?;
    put(code, encode_float2(Apple9Float2Op::Fmul, 4, 4, 0, false, false, 0))
}

/// `src * {1 | a} + dst * (1 - a)` per channel, the premultiplied and straight "over" blends.
/// Returns `false` (emitting nothing) for any other state.
fn over_fast_path(code: &mut Vec<u8>, blend: Blend) -> Result<bool, String> {
    use BlendFactor::{One, OneMinusSrcAlpha, SrcAlpha};
    let over = |eq: BlendEquation| eq.op == BlendOp::Add && eq.dst == OneMinusSrcAlpha && matches!(eq.src, One | SrcAlpha);
    if !over(blend.color) || !over(blend.alpha) {
        return Ok(false);
    }
    if blend.color.src == SrcAlpha {
        for i in 0..3u8 {
            put(code, encode_float2(Apple9Float2Op::Fmul, 7 + i, 7 + i, 10, false, true, 0))?;
        }
    }
    lit(code, 11, 1.0)?;
    put(code, encode_float2(Apple9Float2Op::Fsub, 11, 11, 10, false, true, 0))?;
    if blend.alpha.src == SrcAlpha {
        put(code, encode_float2(Apple9Float2Op::Fmul, 10, 10, 10, true, true, 0))?;
    }
    for i in 0..4u8 {
        put(code, encode_ffma(7 + i, 1 + i, 11, 7 + i, false, i < 3, false, 0))?;
    }
    Ok(true)
}

/// Any blend state, one channel at a time (alpha last: the colour factors may read it). The
/// source term goes to `r0`, the destination term to `r11`.
fn blend_channels(code: &mut Vec<u8>, blend: Blend) -> Result<(), String> {
    for c in 0..4u8 {
        let eq = if c < 3 { blend.color } else { blend.alpha };
        let (s, d) = (7 + c, 1 + c);
        let minmax = match eq.op {
            BlendOp::Min => Some(Apple9MinMaxOp::Fmin),
            BlendOp::Max => Some(Apple9MinMaxOp::Fmax),
            _ => None,
        };
        if let Some(op) = minmax {
            put(code, encode_minmax(op, s, s, d, true, true, 0))?;
            continue;
        }
        let src = blend_term(code, eq.src, c, s, 0)?;
        let dst = blend_term(code, eq.dst, c, d, 11)?;
        let (op, a, b) = match eq.op {
            BlendOp::Add => (Apple9Float2Op::Fadd, src, dst),
            BlendOp::Subtract => (Apple9Float2Op::Fsub, src, dst),
            _ => (Apple9Float2Op::Fsub, dst, src),
        };
        put(code, encode_float2(op, s, a, b, true, true, 0))?;
    }
    Ok(())
}

/// Register holding `value * factor` for channel `c`, computed in `tmp` unless the factor is one.
fn blend_term(code: &mut Vec<u8>, factor: BlendFactor, c: u8, value: u8, tmp: u8) -> Result<u8, String> {
    use BlendFactor::*;
    let (one_minus, x) = match factor {
        One => return Ok(value),
        Zero => {
            lit(code, tmp, 0.0)?;
            return Ok(tmp);
        }
        Src => (false, 7 + c),
        OneMinusSrc => (true, 7 + c),
        SrcAlpha => (false, 10),
        OneMinusSrcAlpha => (true, 10),
        Dst => (false, 1 + c),
        OneMinusDst => (true, 1 + c),
        DstAlpha => (false, 4),
        OneMinusDstAlpha => (true, 4),
        SrcAlphaSaturated if c == 3 => return Ok(value),
        SrcAlphaSaturated => {
            lit(code, tmp, 1.0)?;
            put(code, encode_float2(Apple9Float2Op::Fsub, tmp, tmp, 4, true, true, 0))?;
            put(code, encode_minmax(Apple9MinMaxOp::Fmin, tmp, tmp, 10, true, true, 0))?;
            put(code, encode_float2(Apple9Float2Op::Fmul, tmp, tmp, value, true, true, 0))?;
            return Ok(tmp);
        }
        Constant | OneMinusConstant => return Err("Apple9 blend constants need a blend-colour uniform".into()),
    };
    if one_minus {
        lit(code, tmp, 1.0)?;
        put(code, encode_float2(Apple9Float2Op::Fsub, tmp, tmp, x, true, true, 0))?;
        put(code, encode_float2(Apple9Float2Op::Fmul, tmp, tmp, value, true, true, 0))?;
    } else {
        put(code, encode_float2(Apple9Float2Op::Fmul, tmp, value, x, true, true, 0))?;
    }
    Ok(tmp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binary::AgxDrawBinary;
    use apple_agx::apple9::isa::{validate_apple9_stage, APPLE9_GPR_COUNT};

    #[test]
    fn empty_masks_skip_nested_arms_but_respect_pending_targets_and_loops() {
        use makepad_os_amd_isa::Label as L;
        use MirOp::*;
        let mut p = MirProg::default();
        let cond = p.vreg();
        p.num_labels = 3;
        p.push(Label(L(0)));
        p.push(BranchIfZero { cond, target: L(2) });
        p.push(BranchIfNonZero { cond, target: L(1) });
        p.push(Jump(L(2)));
        p.push(Label(L(1)));
        p.push(Discard);
        p.push(Label(L(2)));
        let targets = |p: &MirProg| empty_mask_targets(&p.ops, &Blocks::new(p).unwrap()).unwrap();
        assert_eq!(targets(&p), (vec![5, 4, 3, 4, 5], false));
        p.push(Jump(L(1)));
        assert_eq!(targets(&p), (vec![3, 3, 3, 4, 5], true));
    }

    fn uniform_fetch(dst: u8, word: u32, width: u8, has_next: bool) -> Vec<u8> {
        encode_device_load_uniform(dst, APPLE9_UNIFORM_BINDING, ZERO_INDEX, true, 32, width, 2, 4 * word as u16, 1, has_next, 0)
            .unwrap().to_vec()
    }

    #[test]
    fn texture_samples_target_only_complete_low_register_tuples() {
        for (padding, hole, direct) in [(0, false, true), (0, true, false), (50, false, false)] {
            let mut mir = MirProg::default();
            let coord = mir.vreg();
            mir.push(MirOp::Const { dst: coord, bits: 0 });
            let mut live = Vec::new();
            for bits in 0..padding {
                let dst = mir.vreg();
                mir.push(MirOp::Const { dst, bits });
                live.push(dst);
            }
            let mut dsts = std::array::from_fn(|_| Some(mir.vreg()));
            if hole { dsts[1] = None; }
            mir.push(MirOp::TexSample {
                kind: TexSampleKind::Implicit, tex_slot: 0, samp_slot: 0,
                coord_x: coord, coord_y: coord, extra: None, dsts,
            });
            for src in live { mir.push(MirOp::Mov { dst: coord, src }); }
            mir.push(MirOp::ExportMrt { target: 0, rgba: dsts });
            let alloc = Allocation::new_with_limit(&mir, APPLE9_GPR_COUNT).unwrap();
            let stage = emit_stage(&mir, &alloc, &SassDrawInfo::default(), false, DrawOptions::default(), &[]).unwrap();
            let base = if direct { alloc.get(dsts[0].unwrap()).index() } else { 7 };
            let sample = encode_texture_sample_2d_implicit(base, 0, 0, 0, 2, 0).unwrap();
            assert!(stage.code.windows(sample.len()).any(|bytes| bytes == sample));
            assert_eq!(validate_apple9_stage(&stage.code), Ok(()));
        }
    }

    #[test]
    fn apple9_groups_consecutive_uniform_words_without_reading_gaps() {
        let mut mir = MirProg::default();
        let values = [4, 8, 12, 16, 20, 24, 28, 36].map(|byte_offset| {
            let dst = mir.vreg();
            mir.push(MirOp::LoadUniform { dst, byte_offset });
            Some(dst)
        });
        mir.push(MirOp::ExportPos { xyzw: values[..4].try_into().unwrap() });
        mir.push(MirOp::ExportParam { param_idx: 0, xyzw: values[4..].try_into().unwrap() });
        let alloc = Allocation::new_with_spill(&mir, APPLE9_GPR_COUNT, 4).unwrap();
        let info = SassDrawInfo { cbuf0_bytes: 40, ..Default::default() };
        let stage = emit_stage(&mir, &alloc, &info, true, DrawOptions::default(), &[(0, 0), (1, 1), (2, 2), (3, 3)]).unwrap();
        let first = alloc.get(values[0].unwrap()).index();
        // One wait covers all three, before the first publication reads a result.
        let expected = [
            encode_literal32(ZERO_INDEX, 0).unwrap().to_vec(),
            uniform_fetch(first, 1, 4, true),
            uniform_fetch(first + 4, 5, 3, true),
            uniform_fetch(first + 7, 9, 1, false),
            encode_wait(1).unwrap().to_vec(),
        ].concat();
        assert!(stage.code.starts_with(&expected));
        assert_eq!(validate_apple9_stage(&stage.code), Ok(()));
    }

    #[test]
    fn apple9_waits_before_scattering_uniforms_in_a_branch_and_tracks_following_attribute() {
        let mut mir = MirProg::default();
        let [cond, live, x, y, attr] = core::array::from_fn(|_| mir.vreg());
        let skip = mir.label();
        mir.push(MirOp::Const { dst: cond, bits: 1 });
        mir.push(MirOp::Const { dst: live, bits: 0 });
        // `y` already holds a value here, so the pair cannot be placed as one tuple.
        mir.push(MirOp::Const { dst: y, bits: 0 });
        mir.push(MirOp::BranchIfZero { cond, target: skip });
        mir.push(MirOp::LoadUniform { dst: x, byte_offset: 0 });
        mir.push(MirOp::LoadUniform { dst: y, byte_offset: 4 });
        mir.push(MirOp::ExportParam { param_idx: 0, xyzw: [Some(x), Some(y), None, None] });
        mir.push(MirOp::Label(skip));
        mir.push(MirOp::LoadAttrVec4 { dsts: [Some(attr), None, None, None], attr_index: 0, is_instance: false, word_offset: 0 });
        mir.push(MirOp::ExportPos { xyzw: [Some(attr), Some(live), None, None] });
        let alloc = Allocation::new_with_spill(&mir, APPLE9_GPR_COUNT, 4).unwrap();
        let info = SassDrawInfo { cbuf0_bytes: 8, geometry_words: 1, ..Default::default() };
        let stage = emit_stage(&mir, &alloc, &info, true, DrawOptions::default(), &[(0, 0), (1, 1)]).unwrap();
        let (rx, ry) = (alloc.get(x).index(), alloc.get(y).index());
        assert_ne!(rx + 1, ry);
        let mut expected = uniform_fetch(7, 0, 2, true);
        expected.extend(encode_wait(1).unwrap());
        push_mov_gpr(&mut expected, rx, 7, false, 0).unwrap();
        push_mov_gpr(&mut expected, ry, 8, false, 0).unwrap();
        assert!(stage.code.windows(expected.len()).any(|w| w == expected));
        let attr = encode_device_load_uniform(alloc.get(attr).index(), APPLE9_GEOMETRY_BINDING, 5, true, 32, 1, 2, 0, 1, false, 0).unwrap();
        assert!(stage.code.windows(attr.len()).any(|w| w == attr));
        assert_eq!(validate_apple9_stage(&stage.code), Ok(()));
    }

    /// Offsets of every instruction equal to `bytes`, in order.
    fn at(code: &[u8], bytes: &[u8]) -> Vec<usize> {
        code.windows(bytes.len()).enumerate().filter(|(_, w)| *w == bytes).map(|(i, _)| i).collect()
    }

    fn tex(p: &mut MirProg, coord: VReg) -> [Option<VReg>; 4] {
        let dsts = std::array::from_fn(|_| Some(p.vreg()));
        p.push(MirOp::TexSample {
            kind: TexSampleKind::Lod, tex_slot: 0, samp_slot: 0, coord_x: coord, coord_y: coord, extra: None, dsts,
        });
        dsts
    }

    #[test]
    fn independent_samples_share_one_wait_and_dependent_samples_do_not() {
        let mut mir = MirProg::default();
        let uv = mir.vreg();
        mir.push(MirOp::Const { dst: uv, bits: 0 });
        let [a, b, c] = std::array::from_fn(|_| tex(&mut mir, uv));
        let d = tex(&mut mir, b[0].unwrap());
        mir.push(MirOp::ExportMrt { target: 0, rgba: [a[0], c[1], d[2], d[3]] });
        let alloc = Allocation::new_with_limit(&mir, APPLE9_GPR_COUNT).unwrap();
        let stage = emit_stage(&mir, &alloc, &SassDrawInfo::default(), false, DrawOptions::default(), &[]).unwrap();
        // Each outstanding sample owns its coordinates and its destination tuple.
        let inst = |dsts: [Option<VReg>; 4], cr| {
            encode_texture_sample_2d_lod0(alloc.get(dsts[0].unwrap()).index(), cr, 0, 0, 2, 0).unwrap()
        };
        let batch = [inst(a, 0), inst(b, 2), inst(c, 4)].concat();
        let issued = at(&stage.code, &batch);
        assert_eq!(issued.len(), 1);
        let end = issued[0] + batch.len();
        let sample_waits = at(&stage.code, &encode_wait(0x02).unwrap());
        // The fourth reads a result of the second: wait, publish, wait, sample, wait.
        assert_eq!(sample_waits[0], end);
        let last = at(&stage.code, &inst(d, 0));
        assert_eq!(last.len(), 1);
        assert_eq!(sample_waits[1..], [last[0] + 14]);
        assert_eq!(stage.publication_count, 6);
        assert_eq!(validate_apple9_stage(&stage.code), Ok(()));
    }

    #[test]
    fn an_export_does_not_overwrite_the_coordinates_of_an_outstanding_sample() {
        let mut mir = MirProg::default();
        let uv = mir.vreg();
        mir.push(MirOp::Const { dst: uv, bits: 0 });
        let texel = tex(&mut mir, uv);
        mir.push(MirOp::ExportPos { xyzw: [Some(uv); 4] });
        mir.push(MirOp::ExportParam { param_idx: 0, xyzw: texel });
        let alloc = Allocation::new_with_limit(&mir, APPLE9_GPR_COUNT).unwrap();
        let varyings = [(0, 0), (1, 1), (2, 2), (3, 3)];
        let stage = emit_stage(&mir, &alloc, &SassDrawInfo::default(), true, DrawOptions::default(), &varyings).unwrap();
        let mut expected = encode_texture_sample_2d_lod0(alloc.get(texel[0].unwrap()).index(), 0, 0, 0, 2, 0).unwrap().to_vec();
        expected.extend(encode_wait(0x02).unwrap());
        push_pub_mov(&mut expected, 0, alloc.get(uv).index(), true, 1, 0).unwrap();
        assert!(has(&stage.code, &expected));
    }

    #[test]
    fn overwriting_or_leaving_a_block_retires_an_outstanding_load() {
        let mut mir = MirProg::default();
        let [x, y] = std::array::from_fn(|_| mir.vreg());
        let end = mir.label();
        mir.push(MirOp::LoadUniform { dst: x, byte_offset: 0 });
        mir.push(MirOp::LoadUniform { dst: y, byte_offset: 16 });
        mir.push(MirOp::Const { dst: x, bits: 7 });
        mir.push(MirOp::LoadUniform { dst: y, byte_offset: 32 });
        mir.push(MirOp::Jump(end));
        mir.push(MirOp::Label(end));
        mir.push(MirOp::ExportMrt { target: 0, rgba: [Some(x), Some(y), None, None] });
        let alloc = Allocation::new_with_limit(&mir, APPLE9_GPR_COUNT).unwrap();
        let info = SassDrawInfo { cbuf0_bytes: 36, ..Default::default() };
        let stage = emit_stage(&mir, &alloc, &info, false, DrawOptions::default(), &[]).unwrap();
        let (rx, ry) = (alloc.get(x).index(), alloc.get(y).index());
        let wait = encode_wait(1).unwrap().to_vec();
        let expected = [
            uniform_fetch(rx, 0, 1, true), uniform_fetch(ry, 4, 1, true), wait.clone(),
            encode_literal32(rx, 7).unwrap().to_vec(), uniform_fetch(ry, 8, 1, false),
            encode_literal32(12, 1).unwrap().to_vec(), wait, encode_exec_mask_pop(0).unwrap().to_vec(),
        ].concat();
        assert!(has(&stage.code, &expected));
    }

    #[test]
    fn half_results_use_native_conversions_and_keep_the_other_half() {
        let mut mir = MirProg::default();
        let [x, y, h, wide, g, one, word] = std::array::from_fn(|_| mir.vreg());
        mir.push(MirOp::LoadUniform { dst: x, byte_offset: 0 });
        mir.push(MirOp::LoadUniform { dst: y, byte_offset: 4 });
        mir.push(MirOp::Unary { op: MirAluOp::F32ToF16, dst: h, src: x });
        mir.push(MirOp::Unary { op: MirAluOp::F16ToF32, dst: wide, src: h });
        mir.push(MirOp::Unary { op: MirAluOp::F32ToF16, dst: g, src: y });
        mir.push(MirOp::Const { dst: one, bits: 1 });
        mir.push(MirOp::Binary { op: MirAluOp::Ior, dst: word, a: g, b: one });
        mir.push(MirOp::ExportMrt { target: 0, rgba: [Some(wide), Some(word), Some(x), Some(y)] });
        let alloc = Allocation::new_with_limit(&mir, APPLE9_GPR_COUNT).unwrap();
        let info = SassDrawInfo { cbuf0_bytes: 8, ..Default::default() };
        let stage = emit_stage(&mir, &alloc, &info, false, DrawOptions::default(), &[]).unwrap();
        let r = |v| alloc.get(v).index();
        // Only the low half is read back, so whatever the upper one holds is irrelevant.
        let round = [
            encode_half_conv(r(h), r(x), false, false, false, true, 0).unwrap(),
            encode_half_conv(r(wide), r(h), true, false, false, true, 0).unwrap(),
        ].concat();
        assert!(has(&stage.code, &round));
        assert!(!has(&stage.code, &[&encode_literal32(r(h), 0).unwrap()[..], &round].concat()));
        // An integer operation reads the word: the upper half has to be zero.
        let packed = [
            &encode_literal32(r(g), 0).unwrap()[..],
            &encode_half_conv(r(g), r(y), false, false, false, true, 0).unwrap(),
        ].concat();
        assert!(has(&stage.code, &packed));
        assert_eq!(validate_apple9_stage(&stage.code), Ok(()));
    }

    #[test]
    fn frag_coord_z_iterates_the_slot_after_packed_varyings() {
        let mut mir = MirProg::default();
        let [x, z, w] = core::array::from_fn(|_| mir.vreg());
        mir.push(MirOp::LoadFragCoord { dsts: [Some(x), None, Some(z), Some(w)] });
        mir.push(MirOp::ExportMrt { target: 0, rgba: [Some(x), Some(z), Some(w), Some(z)] });
        let alloc = Allocation::new_with_limit(&mir, APPLE9_GPR_COUNT).unwrap();
        let varyings = [(0, 0), (1, 1), (4, 2)];
        let stage = emit_stage(&mir, &alloc, &SassDrawInfo::default(), false, DrawOptions::default(), &varyings).unwrap();
        let rz = alloc.get(z).index();
        let iter = encode_iter_linear(rz, 4).unwrap();
        assert!(stage.code.windows(iter.len()).any(|bytes| bytes == iter));
        let zero = encode_literal32(rz, 0).unwrap();
        assert!(!stage.code.windows(zero.len()).any(|bytes| bytes == zero));
        assert_eq!(validate_apple9_stage(&stage.code), Ok(()));
        assert_eq!(frag_coord_z_coefficient(&[]), Ok(1));
        assert!(frag_coord_z_coefficient(&[(0, 0); 127]).is_err());
    }

    #[test]
    fn apple9_emits_valid_stage_with_hardware_scratch_spilling() {
        let mut mir = MirProg::default();
        let mut vals = Vec::new();
        for i in 0..112u32 {
            let v = mir.vreg();
            mir.push(MirOp::LoadUniform { dst: v, byte_offset: i * 4 });
            vals.push(v);
        }
        let mut acc = vals[0];
        for &v in &vals[1..] {
            let next = mir.vreg();
            mir.push(MirOp::Binary { op: MirAluOp::Fadd, dst: next, a: acc, b: v });
            acc = next;
        }
        mir.push(MirOp::ExportMrt { target: 0, rgba: [Some(acc); 4] });
        let alloc = Allocation::new_with_spill(&mir, APPLE9_GPR_COUNT, 4).unwrap();
        assert!(alloc.spill_words > 0);
        let info = SassDrawInfo {
            vertex: 0,
            fragment: 0,
            geometry_words: 0,
            instance_words: 0,
            cbuf0_bytes: 112 * 4,
            geometry: Vec::new(),
            instance: Vec::new(),
            uniforms: Vec::new(),
            textures: Vec::new(),
            tex_sizes: Vec::new(),
            vs_in: Vec::new(),
            varyings: Vec::new(),
            fs_out: Vec::new(),
        };
        let stage = emit_stage(&mir, &alloc, &info, false, DrawOptions::default(), &[]).unwrap();
        let mut expected = uniform_fetch(SPILL_TMPS[0], 108, 4, false);
        expected.extend(encode_wait(1).unwrap());
        for (&v, tmp) in vals[108..].iter().zip(SPILL_TMPS) {
            let Location::Spill(word) = alloc.loc(v) else { panic!("expected the last four words to spill") };
            push_spill_store(&mut expected, word, tmp, false, 1, 0).unwrap();
        }
        expected.extend(encode_wait(1).unwrap());
        assert!(stage.code.windows(expected.len()).any(|w| w == expected));
        assert_eq!(stage.registers, APPLE9_GPR_COUNT);
        assert!(stage.scratch_bytes >= alloc.spill_words * 4 && stage.scratch_bytes % 16 == 0);
        assert_eq!(stage.code.len() % 128, 0);
        assert_eq!(validate_apple9_stage(&stage.code), Ok(()));
    }

    fn has(code: &[u8], bytes: &[u8]) -> bool { code.windows(bytes.len()).any(|w| w == bytes) }

    fn export(target: ColorTarget, word: u8, discard: bool) -> Result<Vec<u8>, String> {
        let mut code = Vec::new();
        emit_color_export(&mut code, &target, word, discard)?;
        Ok(code)
    }

    /// The premultiplied / straight RGBA8 export every hardware-verified shader carries.
    fn legacy_over(straight: bool) -> Vec<u8> {
        let mut c = Vec::new();
        c.extend(encode_tile_access(0x600).unwrap());
        c.extend(encode_tile_access(0x80c).unwrap());
        c.extend(encode_tile_load(11, 0, 1, 0).unwrap());
        c.extend(encode_wait(1).unwrap());
        c.extend(encode_unpack_norm(1, 11, false, unpack_mode::UNORM8, true, 0).unwrap());
        c.extend(encode_unpack_norm(3, 11, true, unpack_mode::UNORM8, false, 0).unwrap());
        if straight {
            for i in 0..3 { c.extend(encode_float2(Apple9Float2Op::Fmul, 7 + i, 7 + i, 10, false, true, 0).unwrap()); }
        }
        c.extend(encode_literal32(11, 1f32.to_bits()).unwrap());
        c.extend(encode_float2(Apple9Float2Op::Fsub, 11, 11, 10, false, true, 0).unwrap());
        for i in 0..4 { c.extend(encode_ffma(7 + i, 1 + i, 11, 7 + i, false, i < 3, false, 0).unwrap()); }
        c.extend(encode_pack_unorm_4x8(11, 7, 8, 9, 10, 0).unwrap());
        c.extend(encode_tile_store(11, 5, true, 0, 0).unwrap());
        c.extend(encode_tile_fence(0x020c, 0).unwrap());
        c
    }

    #[test]
    fn general_blend_states_lower_per_channel() {
        use BlendFactor::*;
        let rgba8 = |blend, write_mask| ColorTarget { format: TileFormat::Unorm8, blend, write_mask };
        assert_eq!(export(rgba8(Some(Blend::PREMULTIPLIED), 0xf), 0, false).unwrap(), legacy_over(false));
        assert_eq!(export(rgba8(Some(Blend::STRAIGHT), 0xf), 0, false).unwrap(), legacy_over(true));
        for (op, minmax) in [(BlendOp::Min, Apple9MinMaxOp::Fmin), (BlendOp::Max, Apple9MinMaxOp::Fmax)] {
            let code = export(rgba8(Some(Blend::uniform(One, One, op)), 0xf), 0, false).unwrap();
            for c in 0..4 { assert!(has(&code, &encode_minmax(minmax, 7 + c, 7 + c, 1 + c, true, true, 0).unwrap())); }
        }
        let code = export(rgba8(Some(Blend::uniform(One, One, BlendOp::ReverseSubtract)), 0xf), 0, false).unwrap();
        for c in 0..4 { assert!(has(&code, &encode_float2(Apple9Float2Op::Fsub, 7 + c, 1 + c, 7 + c, true, true, 0).unwrap())); }
        // red = src * dst_alpha - dst * (1 - src_alpha)
        let blend = Blend {
            color: BlendEquation { src: DstAlpha, dst: OneMinusSrcAlpha, op: BlendOp::Subtract },
            alpha: Blend::ADD.alpha,
        };
        let code = export(rgba8(Some(blend), 0xf), 0, false).unwrap();
        let mut red = encode_float2(Apple9Float2Op::Fmul, 0, 7, 4, true, true, 0).unwrap().to_vec();
        red.extend(encode_literal32(11, 1f32.to_bits()).unwrap());
        red.extend(encode_float2(Apple9Float2Op::Fsub, 11, 11, 10, true, true, 0).unwrap());
        red.extend(encode_float2(Apple9Float2Op::Fmul, 11, 11, 1, true, true, 0).unwrap());
        red.extend(encode_float2(Apple9Float2Op::Fsub, 7, 0, 11, true, true, 0).unwrap());
        assert!(has(&code, &red));
        assert!(has(&code, &encode_float2(Apple9Float2Op::Fadd, 10, 10, 4, true, true, 0).unwrap()));
        // A write mask keeps the destination's green and alpha, with or without blending.
        for blend in [Some(Blend::PREMULTIPLIED), None] {
            let code = export(rgba8(blend, 0b0101), 0, false).unwrap();
            assert!(has(&code, &encode_tile_load(11, 0, 1, 0).unwrap()));
            let mov = |d, s| { let mut m = Vec::new(); push_mov_gpr(&mut m, d, s, true, 0).unwrap(); m };
            assert!(has(&code, &mov(8, 2)) && has(&code, &mov(10, 4)));
            assert!(!has(&code, &mov(7, 1)) && !has(&code, &mov(9, 3)));
        }
        // Only a UNORM target clamps an additive source, after the load and before the sum.
        for format in TileFormat::ALL {
            let code = export(ColorTarget { format, blend: Some(Blend::ADD), write_mask: 0xf }, 0, false).unwrap();
            let clamp = encode_literal32(11, 0).unwrap().into_iter()
                .chain((7..=10).flat_map(|s| encode_minmax(Apple9MinMaxOp::Fmax, s, s, 11, true, true, 0).unwrap()));
            let sum = (0..4).flat_map(|c| encode_float2(Apple9Float2Op::Fadd, 7 + c, 7 + c, 1 + c, true, true, 0).unwrap());
            assert!(has(&code, &sum.clone().collect::<Vec<_>>()), "{format:?}");
            let unorm = !matches!(format, TileFormat::F16x4 | TileFormat::F32 | TileFormat::F32x4);
            assert_eq!(has(&code, &clamp.chain(sum).collect::<Vec<_>>()), unorm, "{format:?}");
        }
        assert!(export(rgba8(Some(Blend::ADD), 0), 0, false).unwrap().is_empty());
        assert!(export(rgba8(Some(Blend::uniform(Constant, Zero, BlendOp::Add)), 0xf), 0, false).is_err());
        assert_eq!(Blend::from_hal(Blend::STRAIGHT.to_hal()), Ok(Blend::STRAIGHT));
        assert_eq!(Blend::from_hal([1, 5, 0, 1, 5, 0]), Ok(Blend::PREMULTIPLIED));
        assert!(Blend::from_hal([13, 0, 0, 1, 0, 0]).is_err() && Blend::from_hal([1, 0, 5, 1, 0, 0]).is_err());
    }

    #[test]
    fn f16x4_exports_unpack_and_pack_two_tile_words() {
        let f16 = ColorTarget { format: TileFormat::F16x4, blend: Some(Blend::PREMULTIPLIED), write_mask: 0xf };
        let code = export(f16, 2, true).unwrap();
        for (dst, word) in [(11, 2), (0, 3)] { assert!(has(&code, &encode_tile_load(dst, word, 1, 0).unwrap())); }
        for (c, (src, hi)) in [(11, false), (11, true), (0, false), (0, true)].into_iter().enumerate() {
            assert!(has(&code, &encode_half_conv(1 + c as u8, src, true, false, hi, true, 0).unwrap()));
        }
        assert!(has(&code, &encode_ffma(7, 1, 11, 7, false, true, false, 0).unwrap()));
        for (c, (dst, hi)) in [(1, false), (1, true), (2, false), (2, true)].into_iter().enumerate() {
            assert!(has(&code, &encode_half_conv(dst, 7 + c as u8, false, hi, false, true, 0).unwrap()));
        }
        // the discard mask moves to r0 once the destination is consumed
        for (data, word) in [(1, 2), (2, 3)] { assert!(has(&code, &encode_tile_store(data, 0, true, word, 0).unwrap())); }
        let f32x4 = ColorTarget { format: TileFormat::F32x4, blend: None, write_mask: 0xf };
        let code = export(f32x4, 28, false).unwrap();
        for c in 0..4 { assert!(has(&code, &encode_tile_store(7 + c, 5, true, 28 + c, 0).unwrap())); }
        assert!(export(f32x4, 29, false).is_err());
    }

    #[test]
    fn two_colour_targets_export_at_their_own_tile_words_and_relink() {
        let mut mir = MirProg::default();
        let [a, b] = core::array::from_fn(|_| mir.vreg());
        mir.push(MirOp::Const { dst: a, bits: 1f32.to_bits() });
        mir.push(MirOp::Const { dst: b, bits: 0 });
        mir.push(MirOp::ExportMrt { target: 0, rgba: [Some(a), Some(b), Some(b), Some(a)] });
        mir.push(MirOp::ExportMrt { target: 1, rgba: [Some(b), Some(a), Some(b), Some(a)] });
        let alloc = Allocation::new_with_limit(&mir, APPLE9_GPR_COUNT).unwrap();
        let options = DrawOptions { blend: None, format: TileFormat::F16x4, ..Default::default() };
        let stage = emit_stage(&mir, &alloc, &SassDrawInfo::default(), false, options, &[]).unwrap();
        assert_eq!(validate_apple9_stage(&stage.code), Ok(()));
        assert_eq!(stage.exports.iter().map(|e| e.target).collect::<Vec<_>>(), [0, 1]);
        for (e, words) in stage.exports.iter().zip([[0, 1], [2, 3]]) {
            let region = &stage.code[e.at as usize..e.end as usize];
            assert_eq!(region, export(options.target(), words[0], false).unwrap());
            for (data, word) in [1, 2].into_iter().zip(words) {
                assert!(has(region, &encode_tile_store(data, 5, true, word, 0).unwrap()));
            }
        }
        let bin = AgxDrawBinary {
            options, vertex: stage.clone(), fragment: stage, geometry_words: 0, instance_words: 0, uniform_words: 0,
            geometry: Vec::new(), instances: Vec::new(), uniforms: Vec::new(), textures: Vec::new(),
            coefficients: Vec::new(), frag_coord_z: None, spirv: None,
        };
        assert_eq!(bin.fragment_variant(&[options.target(); 2]), Ok(None));
        // Target 0 grows (premultiplied RGBA8 runs from a tail); target 1 fits in place.
        let targets = [
            ColorTarget { format: TileFormat::Unorm8, blend: Some(Blend::PREMULTIPLIED), write_mask: 0xf },
            ColorTarget { format: TileFormat::F32x4, blend: None, write_mask: 0xf },
        ];
        let code = bin.fragment_variant(&targets).unwrap().unwrap();
        assert_eq!(validate_apple9_stage(&code), Ok(()));
        let (t0, t1) = (export(targets[0], 0, false).unwrap(), export(targets[1], 1, false).unwrap());
        let [e0, e1] = [bin.fragment.exports[0], bin.fragment.exports[1]];
        assert!(t0.len() > (e0.end - e0.at) as usize && t1.len() <= (e1.end - e1.at) as usize);
        assert_eq!(code[..e0.at as usize], bin.fragment.code[..e0.at as usize]);
        assert_eq!(code[e1.at as usize..e1.at as usize + t1.len()], t1[..]);
        assert!(has(&code[e1.end as usize..], &t0));
        assert!(bin.fragment_variant(&targets[..1]).is_err());
    }
}
