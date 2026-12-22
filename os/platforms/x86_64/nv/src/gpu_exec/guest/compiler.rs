// SPDX-License-Identifier: MIT OR Apache-2.0
//! Guest programs come exclusively from the SM120 compiler paired with
//! this context. Check addresses *after* inlining and lowering, before
//! register allocation, while the definitions and their widths are known.
#![forbid(unsafe_code)]

use super::*;
use makepad_os_nv_sass::{compile_mir, isa_for, lower_ir, mir::{MNode, MirFunc, VRef}, Opc, Src};
use makepad_shader::shader_ir_compute::ComputeSlotKind;

pub(super) enum Receipt {
    Kernel(NativeKernel, ComputeLayout),
    Draw(NativeDraw, Vec<(u32, Option<u32>)>),
}

// VkExec compiles then installs synchronously on one context worker. A
// failed pipeline plan, superseded compiler result or foreign byte array
// cannot authorize an upload. Retain the compiler's own metadata as well.
#[derive(Default)]
pub(super) struct Compiler(Mutex<Option<Receipt>>);

impl Compiler {
    pub(super) fn take(&self) -> Result<Receipt, GpuError> {
        self.0.lock().map_err(|_| lost())?.take().ok_or(GpuError::Unsupported)
    }
}

impl IsaBackend for Compiler {
    fn compile_compute(&self, ir: &IrModule, entry: FuncId) -> Result<(NativeKernel, ComputeLayout), String> {
        if ir.functions.get(entry as usize).and_then(|f| f.entry.as_ref()).map(|e| e.stage) != Some(IrStage::Compute) {
            return Err("invalid compute entry".into());
        }
        let options = CompileOptions::default();
        let layout = compute_target_layout(ir, ComputeTarget::Ptx)?;
        let mir = lower_ir(ir, entry, &layout, options.arch)?;
        let isa = isa_for(options.arch)?;
        check_compute(&mir, &layout, isa.param_cbank_offset(), isa.mem_desc_cbank_offset())?;
        let sass = compile_mir(mir, &layout, options)?;
        if sass.local_mem_bytes != 0 { return Err("guest local memory unavailable".into()); }
        let kernel = NvIsaBackend.native_kernel(&sass.to_qmd_desc()?, Arc::from(sass.code_bytes()));
        *self.0.lock().map_err(|_| "guest compiler stopped")? = Some(Receipt::Kernel(kernel.clone(), layout.clone()));
        Ok((kernel, layout))
    }

    fn compile_draw(&self, ir: &IrModule, info: &SassDrawInfo) -> Result<NativeDraw, String> {
        // The graphics compiler rejects compute memory opcodes. Only the
        // host encoder may assign a texture or sampler handle in bank 0.
        let draw = NvIsaBackend.compile_draw(ir, info)?;
        let mut slots: Vec<_> = info.textures.iter().map(|t| (t.offset, None)).collect();
        for &(tex, off) in &info.tex_sizes {
            let slot = slots.get_mut(tex as usize).ok_or("invalid texture size slot")?;
            if slot.1.replace(off).is_some() { return Err("duplicate texture size slot".into()); }
        }
        *self.0.lock().map_err(|_| "guest compiler stopped")? = Some(Receipt::Draw(draw.clone(), slots));
        Ok(draw)
    }
}

fn check_compute(mir: &MirFunc, layout: &ComputeLayout, params: u16, desc: u16) -> Result<(), String> {
    let mut roots = std::collections::BTreeSet::new();
    for slot in &layout.slots {
        if !matches!(slot.kind, ComputeSlotKind::Buffer { .. }) { continue; }
        let off = u16::try_from(slot.offset).ok().and_then(|n| params.checked_add(n));
        if slot.size != 8 || slot.offset.checked_add(8).is_none_or(|end| end > layout.push_size)
            || !layout.buffers.iter().any(|b| b.global == slot.global && b.offset == slot.offset && b.alignment.is_power_of_two())
            || !roots.insert(off.ok_or("invalid guest address slot")?) {
            return Err("invalid guest buffer layout".into());
        }
    }
    if roots.len() != layout.buffers.len() { return Err("incomplete guest buffer layout".into()); }
    let mut defs = vec![0u8; mir.vsize.len()];
    count_defs(&mir.body, &mut defs)?;
    let mut check = AddressCheck {
        roots, desc, defs, bounds: vec![None; mir.vsize.len()], defined: Vec::new(),
    };
    check.block(&mir.body)
}

// The two halves of an address must be defined together exactly once.
// A later write to either component disqualifies the entire tuple.
fn count_defs(nodes: &[MNode], defs: &mut [u8]) -> Result<(), String> {
    for node in nodes {
        match node {
            MNode::Inst(i) => if let Some(d) = i.d {
                let n = defs.get_mut(d.v as usize).ok_or("invalid guest register")?;
                *n = n.saturating_add(1);
            },
            MNode::If { then_, else_, .. } | MNode::IfCmp { then_, else_, .. }
                | MNode::Loop { body: then_, cont: else_ } => {
                count_defs(then_, defs)?;
                count_defs(else_, defs)?;
            }
            MNode::Continue | MNode::Break | MNode::Return => {}
        }
    }
    Ok(())
}

struct AddressCheck {
    roots: std::collections::BTreeSet<u16>,
    desc: u16,
    defs: Vec<u8>,
    bounds: Vec<Option<u64>>,
    defined: Vec<usize>,
}

impl AddressCheck {
    fn bound(&self, reg: Option<VRef>) -> Option<u64> {
        let r = reg.filter(|r| r.c == 0)?;
        *self.bounds.get(r.v as usize)?
    }

    fn block(&mut self, nodes: &[MNode]) -> Result<(), String> {
        let entry = self.defined.len();
        for node in nodes {
            let i = match node {
                MNode::Inst(i) => i,
                MNode::If { then_, else_, .. } | MNode::IfCmp { then_, else_, .. }
                    | MNode::Loop { body: then_, cont: else_ } => {
                    self.block(then_)?;
                    self.block(else_)?;
                    continue;
                }
                MNode::Continue | MNode::Break | MNode::Return => continue,
            };
            let bound = match i.opc {
                Opc::Ldc { wide: true, offset } if self.roots.contains(&offset) => Some(0),
                Opc::IMadWide { .. } => match i.b {
                    // A fixed small stride times ANY 32-bit value, signed
                    // or unsigned. Do not rely on an IR bounds check.
                    Src::Imm(n) if n <= i32::MAX as u32 =>
                        self.bound(i.c).and_then(|v| v.checked_add(u64::from(n) << 32)),
                    _ => None,
                },
                Opc::Ldg { offset, .. } | Opc::Stg { offset, .. } | Opc::Atomg { offset, .. } => {
                    // Leave the entire low 8 GiB (including shared/local
                    // windows) unreachable even on a negative displacement.
                    let displacement = u64::from(offset.unsigned_abs()) + 16;
                    if self.bound(i.a).is_none_or(|n| n > hw::DATA - (8 << 30) - displacement) {
                        return Err("unbounded guest global address".into());
                    }
                    None
                }
                Opc::LdcuDesc { offset } if offset != self.desc => return Err("unknown memory descriptor".into()),
                Opc::Ldgsts { .. } | Opc::Tex { .. } | Opc::Txd { .. } => return Err("unsupported guest memory operation".into()),
                _ => None,
            };
            if let (Some((d, 2)), Some(limit)) = (i.reg_def(), bound) {
                let v = d.v as usize;
                if self.defs[v] == 1 && d.c == 0 && i.guard.is_none() {
                    self.bounds[v] = Some(limit);
                    self.defined.push(v);
                }
            }
        }
        // Definitions inside a branch or loop do not dominate its exit.
        for v in self.defined.drain(entry..) { self.bounds[v] = None; }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_nv_sass::{isa::MemWidth, mir::MInst};

    #[test]
    fn address_proof_requires_an_immutable_dominating_root_and_bounded_stride() {
        let (_, _, layout) = launch::vec_add_ir().unwrap();
        let base = VRef { v: 0, c: 0 };
        let addr = VRef { v: 1, c: 0 };
        let mut load = MInst::new(Opc::Ldc { wide: true, offset: 0x380 + layout.buffers[0].offset as u16 });
        load.d = Some(base);
        let mut add = MInst::new(Opc::IMadWide { signed: true });
        add.d = Some(addr);
        add.a = Some(VRef { v: 2, c: 0 });
        add.b = Src::Imm(16);
        add.c = Some(base);
        let mut store = MInst::new(Opc::Stg { width: MemWidth::B32, offset: -4 });
        store.a = Some(addr);
        let check = |body| check_compute(&MirFunc { body, vsize: vec![2, 2, 1], ..MirFunc::default() }, &layout, 0x380, 0x358);
        let inst = MNode::Inst;
        check(vec![inst(load.clone()), inst(add.clone()), inst(store.clone())]).unwrap();
        let mut clobber = MInst::new(Opc::Mov);
        clobber.d = Some(VRef { v: 0, c: 1 });
        assert!(check(vec![inst(load.clone()), inst(clobber), inst(add.clone()), inst(store.clone())]).is_err());
        let branch = MNode::If { cond: VRef { v: 2, c: 0 }, then_: vec![inst(add.clone())], else_: vec![] };
        assert!(check(vec![inst(load.clone()), branch, inst(store.clone())]).is_err());
        let mut scalar = load.clone();
        scalar.opc = Opc::Ldc { wide: true, offset: 0x358 };
        assert!(check(vec![inst(scalar), inst(add.clone()), inst(store.clone())]).is_err());
        for stride in [Src::Reg(base), Src::Imm(32), Src::Imm(u32::MAX)] {
            add.b = stride;
            assert!(check(vec![inst(load.clone()), inst(add.clone()), inst(store.clone())]).is_err());
        }
    }
}
