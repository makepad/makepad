//! Inline small direct callees before committing to a machine-code layout.
//! The linker still follows every surviving relocation, including data roots.
#![forbid(unsafe_code)]

use super::{aot_kernel, FnKey, Linker, SymKind, Target, Unit};
use relax_backend::{passes, rir::{CallRef, Callee, Func, Inst}};
use relax_codegen::opt;
use std::collections::{BTreeMap, HashSet, VecDeque};

#[derive(Default)]
struct Bodies {
    lowered: BTreeMap<u32, Result<(Func, bool), String>>,
    calls: BTreeMap<u32, usize>,
}

impl Bodies {
    fn discover(&mut self, u: &mut Unit, entry: u32) {
        if self.lowered.contains_key(&entry) { return; }
        let mut queue = VecDeque::from([entry]);
        while let Some(id) = queue.pop_front() {
            if self.lowered.contains_key(&id) || Linker::abort_only(u, id) { continue; }
            let body = Linker::lower(u, id);
            if let Ok((f, _)) = &body {
                for inst in f.blocks.iter().flat_map(|b| b.insts) {
                    let (target, calls) = match inst {
                        _ if let Some(CallRef { callee: Callee::Fn(id), .. }) = f.ops.as_call(inst) => (id, 1),
                        // An address-taken or C ABI function needs a separate body.
                        _ => match f.ops.fn_slot(inst) { Some(id) => (id, 2), None => continue },
                    };
                    *self.calls.entry(target).or_default() += calls;
                    queue.push_back(target);
                }
            }
            self.lowered.insert(id, body);
        }
    }

    fn optimized(&mut self, u: &mut Unit, id: u32) -> Result<Func, String> {
        self.discover(u, id);
        let (mut f, _) = self.lowered[&id].clone()?;
        let options = &u.prog.session.options;
        // Keep shared callees out of line unless the call itself costs as
        // much as the body. Single direct callers get the normal inline budget.
        let lim = opt::InlineLimits {
            leaf_insts: 0, hint_insts: 0, chain_insts: 0, ..opt::InlineLimits::tier0(options)
        };
        let get = |c| {
            let (body, inline) = self.lowered.get(&c)?.as_ref().ok()?;
            if !inline { return None; }
            let attrs = if self.calls.get(&c) == Some(&1) { opt::ATTR_ALWAYS } else { opt::ATTR_HINT };
            Some((body as *const Func, attrs))
        };
        opt::inline_calls(options, &mut f, id, &get, &|_| true, &lim);
        passes::simplify(options, &mut f, None, true, true);
        opt::forward_slot_copies(&mut f);
        opt::forward_slot_loads(&mut f);
        opt::dead_slot_stores(&mut f);
        opt::sroa_post_inline(&mut f);
        passes::live_dce(&mut f);
        passes::dce(&mut f);
        opt::compact_slots(&mut f);
        // Use the target-independent parts of the kernel preset. addr_modes
        // would select indexed loads and stores for the build CPU.
        passes::simplify(options, &mut f, None, true, true);
        if passes::sroa(&mut f) {
            passes::live_dce(&mut f);
            passes::simplify(options, &mut f, None, true, true);
        }
        let hoisted = passes::licm(options, &mut f);
        let numbered = passes::gvn_pure(&mut f);
        if hoisted || numbered {
            passes::simplify(options, &mut f, None, true, true);
        }
        passes::sink_consts(&mut f);
        passes::relayout(&mut f);
        passes::bool_selects(&mut f);
        passes::unify_slot_addrs(&mut f);
        passes::fold_shift_masks(&mut f);
        passes::expand_small_copies(&mut f);
        passes::rotate_loops(&mut f);
        f.verify()?;
        Ok(f)
    }
}

/// Grow the candidate graph through optimized RIR and through initializer
/// pointers. Only the subsequent machine relocation walk commits an object
/// (or reports its lowering failure) to the image.
#[derive(Default)]
pub(super) struct Inputs {
    pub funcs: BTreeMap<u32, Func>,
    pub objects: BTreeMap<u32, (aot_kernel::MaterializedData, Vec<u32>)>,
    pub keep: HashSet<u32>,
    pub abort: HashSet<u32>,
    pub errors: BTreeMap<Target, String>,
}

impl Inputs {
    pub(super) fn prepare(u: &mut Unit, entry: u32, merge: bool) -> Self {
        let mut inputs = Self::default();
        let mut bodies = Bodies::default();
        let mut queue = VecDeque::from([Target::Function(entry)]);
        let mut seen = HashSet::new();
        inputs.keep.insert(entry);
        while let Some(t) = queue.pop_front() {
            if !seen.insert(t) { continue; }
            let result = match t {
                Target::Function(id) if Linker::abort_only(u, id) => {
                    inputs.abort.insert(id);
                    continue;
                }
                Target::Function(id) => bodies.optimized(u, id).map(|f| {
                    inputs.references(u, id, &f, &mut queue);
                    inputs.funcs.insert(id, f);
                }),
                Target::Data(id) => inputs.initializer(u, id, &mut queue),
                _ => unreachable!(),
            };
            if let Err(why) = result { inputs.errors.insert(t, why); }
        }
        let exports: HashSet<_> = crate::global_asm::exported_fns(&u.prog).into_values().collect();
        for &id in inputs.funcs.keys() {
            if matches!(u.fns[id as usize].key(), FnKey::Inst(d, _) if exports.contains(d)) {
                inputs.keep.insert(id);
            }
        }
        if merge {
            let mut next = u.fns.len() as u32;
            relax_backend::merge::merge_similar_arm64(&mut inputs.funcs, &inputs.keep, &mut next, 8);
        }
        inputs
    }

    fn references(&mut self, u: &Unit, id: u32, f: &Func, queue: &mut VecDeque<Target>) {
        if f.naked() || f.aux().cabi.is_some() { self.keep.insert(id); }
        let reach = relax_backend::regalloc::reachable(f);
        for (block, live) in f.blocks.iter().zip(reach) {
            if !live { continue; }
            for inst in block.insts {
                match inst {
                    _ if let Some(CallRef { callee: Callee::Fn(slot), .. }) = f.ops.as_call(inst) => queue.push_back(Target::Function(slot)),
                    _ if let Some(slot) = f.ops.fn_slot(inst) => {
                        self.keep.insert(slot);
                        queue.push_back(Target::Function(slot));
                    }
                    Inst::Addr(_, s) => self.reference(u, s.id, queue),
                    _ if let Some(CallRef { callee: Callee::Host(s) | Callee::CHost(s, _), .. }) = f.ops.as_call(inst) =>
                        self.reference(u, s.id, queue),
                    _ if let Some(CallRef { callee: Callee::Asm(asm), .. }) = f.ops.as_call(inst) => {
                        let asm = f.ops.asm(asm);
                        // Opaque instructions can observe their own PC.
                        if !asm.code.is_empty() { self.keep.insert(id); }
                        for &(_, _, s) in &asm.fixups { self.reference(u, s.id, queue); }
                    }
                    _ => {}
                }
            }
        }
    }

    fn reference(&mut self, u: &Unit, id: u32, queue: &mut VecDeque<Target>) {
        match u.syms.kind(id) {
            Some(SymKind::Thunk(slot)) => {
                self.keep.insert(slot);
                queue.push_back(Target::Function(slot));
            }
            Some(SymKind::Static(_) | SymKind::StaticAddr(_) | SymKind::Data(_) | SymKind::Rw(_)) =>
                queue.push_back(Target::Data(id)),
            _ => {} // Resolve actual runtime and import references after codegen.
        }
    }

    fn initializer(&mut self, u: &Unit, id: u32, queue: &mut VecDeque<Target>) -> Result<(), String> {
        let kind = u.syms.kind(id).ok_or("missing data")?;
        let (obj, section, refs) = aot_kernel::materialize_data(u, id, &kind)?;
        if refs.len() != obj.relocs.len() { return Err("missing data relocation".into()); }
        if section.is_some() { return Err(format!("unsupported data section {section:?}")); }
        for &child in &refs { self.reference(u, child, queue); }
        self.objects.insert(id, (obj, refs));
        Ok(())
    }
}
