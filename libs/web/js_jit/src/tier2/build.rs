use super::*;

fn classify(site: Site, spec: &Spec, methods: &[Option<(Intrinsic, usize)>], code: &FunctionBytecode) -> (Op, u8) {
    use Opcode::*;
    let Insn { op, a, b, c } = site.insn;
    if let Some((ic, access)) = prop_ic_site(&site.insn) {
        let write = access != PropAccess::Get;
        if let Some(p) = spec.hints[ic as usize].prop {
            if matches!(p, Property::Transition { .. }) {
                if write { return (Op::Property(p), WRITE_SLOT | CHANGE_SHAPE); }
                return (Op::Runtime, BARRIER);
            }
            // The same argument can be an array or a string. A live
            // lookup checks either current value without fixing a shape.
            if matches!(p, Property::Length) && op == GetPropIC && b < u32::from(code.param_count)
                && (spec.widened || !matches!(spec.registers[b as usize], Ty::Array(..)))
            {
                return (Op::Property(Property::Live(ic)), SAFEPOINT);
            }
            if matches!(p, Property::Live(_)) && !write { return (Op::Property(p), SAFEPOINT); }
            if matches!(p, Property::LiveStore(_)) {
                if access == PropAccess::Set { return (Op::Property(p), WRITE_SLOT | CHANGE_SHAPE | SAFEPOINT); }
                return (Op::Runtime, BARRIER);
            }
            let store = matches!(p, Property::Own { write: true, .. } | Property::Poly { write: true, .. });
            if access != PropAccess::Define && write == store {
                return (Op::Property(p), if write { WRITE_SLOT } else { 0 });
            }
        }
        return (Op::Runtime, BARRIER);
    }
    // Non-immediate constants can differ in a shared image. The string
    // host checks both live tags and declines before any coercion.
    if matches!(op, Add | AddK) {
        let right = if op == AddK { Some(code.consts[c as usize]) } else { code.const_reg(c) };
        if [code.const_reg(b), right].into_iter().flatten().any(|k| !verify::immediate(k)) {
            return (Op::Concat, SAFEPOINT);
        }
    }
    let effects = match op {
        NewObject | NewArray => SAFEPOINT,
        IncDec if a == b && c >= u32::from(inc_dec::POST_INC) => return (Op::Runtime, BARRIER),
        Mov | LoadConst | LoadI16 | LoadSpecial | Add | Sub | Mul | Div | Rem | Neg | IncDec
        | AddI8 | AddK | BitAnd | BitOr | BitXor | BitImm | BitAndK | Shl | Shr | UShr
        | Lt | Le | Gt | Ge | Eq | Neq | StrictEq | StrictNeq | JmpFalseLt | JmpFalseLe
        | JmpFalseGt | JmpFalseGe | JmpFalseEq | JmpFalseNeq | JmpFalseStrictEq | JmpFalseStrictNeq
        | Jmp | JmpTrue | JmpFalse | JmpBack | DecJmpBackGe0 | CheckTdz | CheckThis | ToElemKey
        | GetElem | GetGlobalIC | GetUpval | GetUpvalRaw | Ret | RetUndef => 0,
        IncJmpBackLt | IncJmpBackLe if a != b => 0,
        UnaryMisc if matches!(c as u8, unary_misc::NOT | unary_misc::TYPEOF
            | unary_misc::TO_NUMERIC | unary_misc::POS) => 0,
        Instanceof => 0,
        SetElem => WRITE_ELEMENT,
        SetGlobalIC => WRITE_SLOT | SAFEPOINT,
        Construct => {
            let plan = spec.direct_init.binary_search_by_key(&site.pc, |&(pc, _)| pc);
            if let Some(init) = plan.ok().and_then(|i| spec.direct_init[i].1) {
                return (Op::Allocate { init, field: None }, SAFEPOINT);
            }
            if c == 0 && plan.is_ok() { return (Op::Construct { direct: false }, SAFEPOINT); }
            return (Op::Construct { direct: plan.is_ok() }, BARRIER);
        }
        Call if methods[b as usize].is_some_and(|(f, _)| f.argc() == c) => {
            let (f, slot) = methods[b as usize].unwrap();
            let effects = match f {
                Intrinsic::Push | Intrinsic::Pop => WRITE_ELEMENT | CHANGE_LENGTH,
                Intrinsic::StringMethod => SAFEPOINT,
                _ => 0,
            };
            return (Op::Intrinsic(f, slot), effects);
        }
        Call => {
            if let Ok(index) = spec.calls.binary_search_by_key(&site.pc, |call| call.pc) {
                return (Op::Inline(index), spec.calls[index].effects);
            }
            if let Some(index) = spec.calls.iter().position(|c| c.factory.as_ref().is_some_and(|f| f.pc == site.pc)) {
                return (Op::Factory(index), 0);
            }
            return (Op::Runtime, BARRIER);
        }
        _ => return (Op::Runtime, BARRIER),
    };
    (Op::Bytecode, effects)
}

impl Tier2Ir {
    pub fn build(code: &FunctionBytecode, layout: &Layout, flow: &Flow, spec: &Spec, bodies: inline::Bodies) -> Option<Self> {
        // The general tier handles mapped locals and oversized expansions.
        // No compile-time cutoff changes what bytecode can execute.
        if flow.captured != 0 || layout.frame_size > MAX_TRACKED_REGS || flow.sites.len() > 384 { return None; }
        let mut starts = layout.entries.to_vec();
        let mut last_write = [0; MAX_TRACKED_REGS];
        let mut written = 0;
        for site in &flow.sites {
            let changed = verify::writes(&site.insn);
            for r in regs(changed) { last_write[r] = site.next; }
            written |= changed;
        }
        let mut methods = vec![None; layout.frame_size];
        let mut ops: Vec<(Site, Op, u8)> = Vec::new();
        for &site in &flow.sites {
            if let Some(to) = site.target() { starts[to] = true; }
        }
        let mut fields = 0u64;
        let mut reads = 0u64;
        let mut indices = 0u64;
        let mut advancing = 0u64;
        let mut scalar_end = None;
        for (index, &site) in flow.sites.iter().enumerate() {
            if starts[site.pc] {
                if scalar_end.is_some() { return None; }
                methods.fill(None);
                fields = 0;
                reads = 0;
                indices = 0;
                advancing = 0;
            }
            let i = site.insn;
            let indexed = i.op == Opcode::GetPropIC && code.ic_atoms[i.c as usize].as_index().is_some()
                && written & (1 << i.b) == 0 && matches!(spec.registers[i.b as usize], Ty::Array(..));
            // A write-only fill can extend an array or populate holes. Keep
            // the general store at such backedges, including its growth barrier.
            let fill = i.op == Opcode::SetElem && reads & (1 << i.a) == 0
                && indices & (1 << i.b) == 0 && written & (1 << i.a) != 0
                && flow.sites.get(index + 1).is_some_and(|s| matches!(s.insn.op, Opcode::DecJmpBackGe0 | Opcode::JmpBack));
            // Filling an array obtained from a field may append or replace
            // a hole. Keep this check in the VM, with no view surviving it.
            let field_fill = i.op == Opcode::SetElem && indices & (1 << i.b) == 0
                && (advancing & (1 << i.b) != 0
                    || fields & (1 << i.a) != 0 && reads & (1 << i.a) == 0);
            let projected = matches!(ops.last(), Some((_, Op::Inline(i), _)) if spec.calls[*i].projection.is_some());
            let (op, effects) = if projected {
                (Op::ProjectedRead, 0)
            } else if let Ok(i) = spec.scalars.binary_search_by_key(&site.pc, |&(pc, _)| pc) {
                (Op::Scalar(spec.scalars[i].1), 0)
            } else if indexed || flow.reads_arguments(i) || i.op == Opcode::BuildArguments && flow.arguments != 0 {
                (Op::Bytecode, 0)
            }
                else if field_fill { (Op::Bytecode, WRITE_ELEMENT | CHANGE_LENGTH | CHANGE_SHAPE | CHANGE_PROTO | SAFEPOINT) }
                else if fill { (Op::Runtime, BARRIER) }
                else { classify(site, spec, &methods, code) };
            if let Op::Scalar(escape::Step::Begin { last, .. }) = op { scalar_end = Some(last); }
            if scalar_end.is_some() {
                if effects != 0 { return None; }
                if scalar_end == Some(site.pc) { scalar_end = None; }
            }
            if i.op == Opcode::GetElem {
                reads |= 1 << i.b;
                indices |= 1 << i.c;
            }
            let writes = verify::writes(&i);
            reads &= !writes;
            indices &= !writes;
            advancing &= !writes;
            if i.op == Opcode::IncDec && i.c == 0 && i.a != i.b { advancing |= 1 << i.b; }
            fields &= !writes;
            if matches!(i.op, Opcode::GetPropIC | Opcode::GetThisPropIC) { fields |= 1 << i.a; }
            ops.push((site, op, effects));
            let Insn { op: bc, a, .. } = site.insn;
            for r in regs(writes) { methods[r] = None; }
            if let Some((ic, PropAccess::Get)) = prop_ic_site(&site.insn) {
                methods[a as usize] = spec.hints[ic as usize].intrinsic;
            }
            let fallback = matches!(op, Op::Inline(i) if spec.calls[i].fallback());
            if (fallback || effects == BARRIER || site.target().is_some() || bc.is_terminator()) && site.next < starts.len() {
                starts[site.next] = true;
            }
        }
        let mut types = vec![Ty::Any]; // zero is a dead register
        let mut alloc = |ty| { types.push(ty); types.len() - 1 };
        let mut constants = Vec::new();
        let mut initial = vec![0; layout.frame_size];
        for (r, slot) in initial.iter_mut().enumerate() {
            if let Some(k) = code.const_reg(r as u32) {
                *slot = alloc(Ty::literal(k));
                let index = code.consts.len() - code.const_regs as usize + (r - code.const_base as usize);
                constants.push((*slot, index));
            }
        }
        let mut blocks = Vec::new();
        let mut by_pc = vec![usize::MAX; layout.ops.len()];
        for (site, op, effects) in ops {
            let pc = site.pc;
            if starts[pc] {
                by_pc[pc] = blocks.len();
                let mut out = initial.clone().into_boxed_slice();
                let mut phis = Vec::new();
                for reg in regs(flow.live(pc)?) {
                    // Reuse a representation sampled after the last write.
                    // Numeric inputs are guarded on each edge. Every array
                    // still requires a checked view of the current receiver.
                    let ty = match spec.registers[reg] {
                        ty if pc == spec.pc => ty,
                        ty @ (Ty::Int | Ty::Array(..)) if last_write[reg] <= pc.min(spec.pc) => ty,
                        _ => Ty::Any,
                    };
                    let id = alloc(ty);
                    out[reg] = id;
                    phis.push(Phi { reg, id, inputs: Vec::new() });
                }
                let entry = if layout.entries[pc] { Entry::Vm } else { Entry::Unseen };
                blocks.push(BasicBlock { pc, entry, phis, nodes: Vec::new(), out });
            }
            let block = blocks.last_mut()?;
            let inputs = block.out.clone();
            let Insn { op: bc, a, b, .. } = site.insn;
            let mut result = 0;
            let mut second = 0;
            for r in regs(verify::writes(&site.insn)) {
                let id = match op {
                    // A field captures the value at its definition. Its source
                    // register may have been reused before this read.
                    Op::Scalar(escape::Step::Read { distance, reg }) => {
                        let at = block.nodes.len().checked_sub(distance)?;
                        let value = block.nodes.get(at)?.inputs[reg];
                        if value == 0 { return None; }
                        value
                    }
                    // Temporary object identities have no SSA value. As with
                    // a dead local, an attempt to pass one to a phi fails.
                    Op::Scalar(_) => 0,
                    Op::ProjectedRead => inputs[b as usize],
                    _ if bc == Opcode::Mov => inputs[b as usize],
                    _ => alloc(Ty::Any),
                };
                block.out[r] = id;
                if r == a as usize { result = id; } else { second = id; }
            }
            block.nodes.push(Node { site, op, inputs, result, second, effects, low_word: false });
        }
        // A pre-tested countdown jumps to its decrement before the
        // first iteration. Keep that entry for the zero-trip path and
        // duplicate the latch on the fallthrough edge. The hot body is
        // then a self edge, with the original poll PC and live state.
        for i in 1..blocks.len() {
            let site = blocks[i].nodes.first()?.site;
            if site.insn.op != Opcode::DecJmpBackGe0 { continue; }
            let body = &mut blocks[i - 1];
            let end = body.nodes.last()?.site;
            if site.target() != Some(body.pc) || end.next != site.pc || end.target().is_some()
                || end.insn.op.is_terminator() || !body.nodes.iter().all(|n| matches!(n.op, Op::Bytecode))
            { continue; }
            let inputs = body.out.clone();
            let result = alloc(Ty::Any);
            body.out[site.insn.a as usize] = result;
            body.nodes.push(Node { site, op: Op::Bytecode, inputs, result, second: 0, effects: 0, low_word: false });
        }
        for i in 0..blocks.len() {
            let last = blocks[i].nodes.last()?;
            let barrier = last.effects == BARRIER;
            let retry = matches!(last.op, Op::Inline(index) if spec.calls[index].fallback());
            for to in last.site.successors().collect::<Vec<_>>() {
                let dest = by_pc[to];
                let entry = &mut blocks[dest].entry;
                match entry {
                    _ if barrier || retry => *entry = Entry::Vm,
                    Entry::Vm => {}
                    Entry::Unseen => *entry = Entry::Edge(i),
                    Entry::Edge(first) => *entry = Entry::Join(vec![*first, i]),
                    Entry::Join(edges) => edges.push(i),
                }
                if barrier { continue; }
                for j in 0..blocks[dest].phis.len() {
                    let reg = blocks[dest].phis[j].reg;
                    let id = blocks[i].out[reg];
                    if id == 0 { return None; }
                    blocks[dest].phis[j].inputs.push(id);
                }
            }
        }
        Some(Self { blocks, by_pc, types, constants, written, bodies, regions: BTreeMap::new() })
    }
}
