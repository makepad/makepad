use super::*;

struct Lower<'a> {
    ir: &'a Tier2Ir,
    code: &'a FunctionBytecode,
    flow: &'a Flow,
    vm: &'a makepad_js::vm::Vm,
    frame: Option<VirtualFrame<'a>>,
    spec: &'a Spec,
    values: Vec<VReg>,
    indices: BTreeMap<Id, IndexValue>,
    fuel: Option<(IOp, VReg, VReg)>,
    data: VReg,
    entry: Vec<u32>,
    body: Vec<u32>,
    resume: Resume,
}

/// All synchronized guard and poll exits publish one precise pc and
/// status. Any inline frames are already restored when this block runs.
#[derive(Clone, Copy)]
struct Resume {
    block: u32,
    pc: VReg,
    status: VReg,
}

/// A short read/modify/write sequence may use one write barrier. Keep
/// this view local to the current SSA block and discard it after any
/// intervening call that could reborrow an object page.
pub(super) struct LocalWriter {
    id: Id,
    view: ObjectView,
    block: usize,
    offset: usize,
    new_blocks: usize,
}

impl LocalWriter {
    fn valid(&self, b: &Builder<'_>) -> bool {
        let local = &b.f.blocks[self.block].insts[self.offset..];
        let rest = b.f.blocks[self.new_blocks..].iter().flat_map(|bb| &bb.insts);
        // Cold snapshots box numbers and restore the caller's frames.
        // Neither kind of side exit can resume in the current block.
        let boxing = Callee::Host(FastHost::BoxNumber.sym());
        let push = Callee::Host(FastHost::DeoptPushFrame.sym());
        !local.iter().chain(rest).any(|i| matches!(i, Inst::Call(c, ..) if c != &boxing && c != &push))
    }
}

/// A failed guard and a due poll can often use the same frame image.
#[derive(Clone, Copy)]
struct Exits {
    fail: u32,
    poll: u32,
}

impl Exits {
    fn same(fail: u32) -> Self { Self { fail, poll: fail } }
}

fn min_len(b: &mut Builder<'_>, x: VReg, y: VReg) -> VReg {
    let ge = b.cmp(Cond::Ge, false, x, y);
    let mask = b.imm(IOp::Sub, ge, 1);
    let delta = b.alu(IOp::Sub, U64, x, y);
    let change = b.alu(IOp::And, U64, delta, mask);
    b.alu(IOp::Add, U64, y, change)
}

pub(super) struct ElementRange {
    len: VReg,
    /// Base relative to the sink at the first access, and number
    /// of iterations since that access.
    advancing: Option<(VReg, VReg)>,
}

impl View {
    fn shift(self) -> u64 {
        match self.kind {
            DenseView::UINT8 => 0,
            DenseView::UINT16 => 1,
            DenseView::INT32 | DenseView::FLOAT32 => 2,
            _ => 3,
        }
    }
}

/// View lengths fit in isize. With the high bit of idx clear,
/// the difference has that bit set exactly when idx < len.
fn index_mask(b: &mut Builder<'_>, idx: VReg, len: VReg, unsigned_word: bool) -> VReg {
    let delta = b.alu(IOp::Sub, U64, idx, len);
    let valid = if unsigned_word { delta } else {
        let inv = b.f.vreg(Cls::I);
        b.emit(Inst::INot(U64, inv, idx));
        b.alu(IOp::And, U64, delta, inv)
    };
    let mask = b.f.vreg(Cls::I);
    b.emit(Inst::IBinI(IOp::Shr, I64, mask, valid, 63));
    mask
}

/// In a counted loop the latch and the fuel check advance in
/// lockstep. Publish every debit, with no second induction variable.
pub(super) struct CountedPoll {
    bias: VReg,
    limit: VReg,
    stop: VReg,
}

struct IndexValue {
    start: VReg,
    progress: VReg,
    advanced: bool,
}

#[derive(Clone, Copy)]
enum Deferred {
    Producer,
    Observer,
    Publish { entries: u64, poll: u32 },
}

struct VirtualFrame<'a> {
    parent: &'a Lower<'a>,
    call: &'a Node,
    callee: VReg,
    this: VReg,
    func: VReg,
    rows: bool,
    done: u32,
    retry: Option<u32>,
    unpaid: Option<VReg>,
    allocation_poll: Option<u32>,
    capture: Option<VReg>,
    prechecked: bool,
    deferred: Option<Deferred>,
}

pub(super) fn lower(ir: &Tier2Ir, code: &FunctionBytecode, layout: &Layout, flow: &Flow, spec: &Spec,
    vm: &makepad_js::vm::Vm) -> Option<Func>
{
    let (mut b, start, target) = builder(code, layout, flow, None);
    let data = b.load(target, offset_of!(NativeTarget, tier2_data), 8);
    let values = ir.types.iter().map(|t| b.f.vreg(t.class())).collect();
    let entry = ir.blocks.iter().map(|_| b.f.block()).collect();
    let body = ir.blocks.iter().map(|_| b.f.block()).collect();
    let resume = Resume { block: b.f.block(), pc: b.f.vreg(Cls::I), status: b.f.vreg(Cls::I) };
    let mut e = Lower { ir, code, flow, vm, frame: None, spec, values, indices: BTreeMap::new(),
        fuel: None, data, entry, body, resume };
    for &(id, k) in &ir.constants {
        let v = e.literal(&mut b, id, k);
        b.mov(e.values[id], v);
    }
    prologue(&mut b, start, target);
    let room = (!spec.calls.is_empty()).then(|| spec.headroom());
    let shared = e.entry_views(&mut b)?;
    let local = e.local_views(&mut b);
    dispatch(&mut b, start);
    // A direct return already has its boxed value. Keep the store for
    // deopts, but bypass the dependent reload at the VM entry.
    for n in ir.blocks.iter().flat_map(|block| &block.nodes) {
        let site = n.site;
        if !matches!(site.insn.op, Opcode::Call | Opcode::Construct | Opcode::ForwardCall)
            || n.effects != BARRIER && !matches!(n.op, Op::Inline(i) if spec.calls[i].fallback())
        {
            continue;
        }
        let Some(next) = ir.by_pc.get(site.next).and_then(|&i| ir.blocks.get(i)) else { continue };
        let register = site.insn.a as usize;
        if next.pc == site.next && next.entry == Entry::Vm && next.phis.iter().any(|phi| phi.reg == register) {
            b.returned.insert(site.next, Returned { register, value: b.f.vreg(Cls::I), ready: b.f.block() });
        }
    }
    b.f.blocks[b.exit as usize].count = 0.0001;
    let mut exits = Vec::with_capacity(ir.blocks.len());
    for (i, block) in ir.blocks.iter().enumerate() {
        e.indices.clear();
        e.fuel = None;
        if block.entry == Entry::Vm {
            // Rust entry, OSR, or a full VM boundary. Internal edges pass
            // typed arguments directly without a trip through VM storage.
            b.bb = b.blocks[block.pc];
            let result = b.returned.get(&block.pc).copied();
            if let Some(out) = result {
                let v = b.load(b.stack, out.register * 8, 8);
                b.mov(out.value, v);
                b.jump(out.ready);
                b.bb = out.ready;
            }
            // VM entry and helper returns can supply different stack capacity
            // or depth limits. Internal SSA edges keep the original reservation.
            if let Some((depth, slots)) = room {
                let resume = e.exit(&mut b, block.pc, None, runtime::RESUME);
                b.guard_frame_room(depth as u64, resume);
                let high = b.imm(IOp::Add, b.stack, (slots * 8) as u64);
                let end = b.field(offset_of!(Ctx, stack_end), 8);
                b.guard_cmp(Cond::Le, false, high, end, resume);
            }
            let fail = e.exit(&mut b, block.pc, None, runtime::DEOPT);
            for phi in &block.phis {
                let v = match result {
                    Some(out) if out.register == phi.reg => out.value,
                    _ => b.load(b.stack, phi.reg * 8, 8),
                };
                let value = e.convert(&mut b, v, Ty::Any, ir.types[phi.id], fail);
                b.mov(e.values[phi.id], value);
            }
            // Every VM entry, including a poll in a nested loop, binds
            // fresh storage before its first internal edge.
            for phi in &block.phis {
                if let Some(view) = local.get(&phi.id) {
                    let actual = e.view(&mut b, phi.id, &mut Available::default(), true, fail)?;
                    b.mov(view.base, actual.base);
                    b.mov(view.len, actual.len);
                }
            }
            b.jump(e.entry[i]);
        }
        b.bb = e.entry[i];
        let mut available = Available::incoming(block, &exits);
        for phi in &block.phis {
            if let Some(&view) = shared.views.get(&phi.id).or_else(|| local.get(&phi.id)) {
                available.views.insert(phi.id, view);
            }
        }
        for n in &block.nodes {
            if shared.hoisted.contains(&n.result) {
                available.hoisted.insert(n.result);
                if let Some(&view) = shared.views.get(&n.result) {
                    available.views.insert(n.result, view);
                }
            }
        }
        if block.nodes.last()?.site.target() == Some(block.pc) {
            e.preheader(&mut b, block, &mut available)?;
        }
        b.jump(e.body[i]);
        b.bb = e.body[i];
        let first = b.f.blocks.len();
        e.nodes(&mut b, block, &mut available)?;
        if available.writer.is_some() || e.fuel.is_some() {
            // A cold exit may box doubles after publishing the balance.
            // Any other call could observe uncommitted fuel or reborrow
            // the page underlying a loop-carried write view.
            let blocks = std::iter::once(&b.f.blocks[e.body[i] as usize]).chain(&b.f.blocks[first..]);
            let box_number = Callee::Host(FastHost::BoxNumber.sym());
            if blocks.flat_map(|bb| &bb.insts).any(|i| matches!(i, Inst::Call(c, ..) if c != &box_number)) {
                return None;
            }
        }
        exits.push(available);
    }
    b.bb = resume.block;
    b.f.blocks[b.bb as usize].count = 0.0001;
    let frame = b.field(offset_of!(Ctx, frame), 8);
    b.store(frame, offset_of!(CallFrame, pc), 4, resume.pc);
    let none = b.int(0);
    b.term(Term::Ret(vec![none, resume.status]));
    Some(b.f)
}

impl Lower<'_> {
    /// Validate invariant receivers and captures once per native entry,
    /// including OSR. No view may cross reentry or backing storage changes.
    fn entry_views(&self, b: &mut Builder<'_>) -> Option<Available> {
        let mut av = Available::default();
        let mut stored = 0u64;
        let last = self.ir.blocks.last()?;
        let loops = self.flow.loops();
        let tail = loops && self.code.handlers().is_empty() && last.nodes.len() == 1
            && matches!(last.nodes[0].site.insn.op, Opcode::Ret | Opcode::RetUndef);
        for n in self.ir.blocks.iter().flat_map(|block| &block.nodes) {
            if n.effects & (SAFEPOINT | WRITE_SLOT | CHANGE_LENGTH) != 0 {
                // A final call can invalidate every view. Its only possible
                // continuation reads the return value from the live frame.
                if !(tail && n.site.insn.op == Opcode::Call && n.site.next == last.pc) { return Some(av); }
            }
            if n.site.insn.op == Opcode::SetElem { stored |= 1 << n.site.insn.a; }
        }
        let array = |id| matches!(self.ir.types[id], Ty::Array(..));
        let mut params = BTreeMap::new();
        let mut captures = BTreeMap::new();
        // The frame still names the entry PC. No instruction has executed.
        let save = b.bb;
        let fail = b.f.block();
        b.bb = fail;
        let none = b.int(0);
        b.leave(none, runtime::DEOPT);
        b.f.blocks[fail as usize].count = 0.0001;
        b.bb = save;
        for block in &self.ir.blocks {
            for phi in &block.phis {
                if array(phi.id) && self.ir.written & (1 << phi.reg) == 0 && b.live(0) & (1 << phi.reg) != 0 {
                    if let Some(&view) = params.get(&phi.reg) {
                        av.views.insert(phi.id, view);
                    } else {
                        let bits = b.load(b.stack, phi.reg * 8, 8);
                        b.mov(self.values[phi.id], bits);
                        // A writable dense view takes the array barrier before
                        // any loop store. Aliased reads still load live data.
                        let write = stored & (1 << phi.reg) != 0;
                        let view = self.view(b, phi.id, &mut av, write, fail)?;
                        params.insert(phi.reg, view);
                    }
                }
            }
            for n in &block.nodes {
                let i = n.site.insn;
                if loops && matches!(i.op, Opcode::GetUpval | Opcode::GetUpvalRaw) {
                    // Copy the value, never the address of an open capture.
                    let v = *captures.entry(i.b).or_insert_with(|| self.binding(b, n, fail));
                    b.mov(self.values[n.result], v);
                    av.hoisted.insert(n.result);
                    continue;
                }
                if i.op != Opcode::GetGlobalIC || !array(n.result) { continue; }
                let bits = self.binding(b, n, fail);
                b.mov(self.values[n.result], bits);
                av.hoisted.insert(n.result);
                self.view(b, n.result, &mut av, false, fail)?;
            }
        }
        Some(av)
    }

    /// A typed array initialized by a constructor is unavailable at
    /// function entry. Share its checked view within a call-free region
    /// when every incoming path goes through a synchronized VM entry.
    fn local_views(&self, b: &mut Builder<'_>) -> BTreeMap<Id, View> {
        use Opcode::*;
        let mut views = BTreeMap::new();
        let blocks = &self.ir.blocks;
        let Some(last) = blocks.iter().rposition(|block| {
            block.nodes.last().is_some_and(|n| verify::is_back_edge(n.site.insn.op))
        }) else { return views };
        let Some(before) = blocks[..=last].iter().rposition(|block| {
            block.nodes.iter().any(|n| !matches!(n.op, Op::Bytecode)
                || n.effects & !WRITE_ELEMENT != 0 || n.site.insn.op == Instanceof)
        }) else { return views };
        if before == last || blocks[before + 1].entry != Entry::Vm { return views; }
        let region = before + 1..=last;
        let mut stable = u64::MAX;
        let mut used = 0u64;
        for (i, block) in blocks.iter().enumerate() {
            if !region.contains(&i) {
                if block.nodes.last().is_some_and(|n| n.effects != BARRIER
                    && n.site.successors().any(|pc| region.contains(&self.ir.by_pc[pc])))
                { return views; }
                continue;
            }
            if block.entry == Entry::Vm { stable &= b.live(block.pc); }
            for n in &block.nodes {
                let insn = n.site.insn;
                stable &= !verify::writes(&insn);
                if insn.op == GetElem { used |= 1 << insn.b; }
                if insn.op == SetElem { used |= 1 << insn.a; }
            }
        }
        let blocks = &blocks[region];
        for reg in regs(stable & used) {
            let Ty::Array(kind, false) = self.spec.registers[reg] else { continue };
            if kind == DenseView::ORDINARY { continue; }
            let phis = || blocks.iter().flat_map(|b| &b.phis).filter(|p| p.reg == reg);
            if !phis().all(|p| self.ir.types[p.id] == Ty::Array(kind, false)) { continue; }
            let view = View { base: b.f.vreg(Cls::I), len: b.f.vreg(Cls::I),
                kind, packed: false, writable: true };
            for phi in phis() { views.insert(phi.id, view); }
        }
        views
    }

    fn literal(&self, b: &mut Builder<'_>, id: Id, k: usize) -> VReg {
        let value = self.code.consts[k];
        match self.ir.types[id] {
            Ty::Double => b.loop_constant(value).double(b),
            Ty::Int => b.blinded(value.as_int().unwrap() as i64 as u64),
            Ty::Bool => b.int(value.as_bool().unwrap().into()),
            _ if verify::immediate(value) => b.blinded(value.bits()),
            _ => b.load(b.consts, k * 8, 8),
        }
    }

    fn boxed(&self, b: &mut Builder<'_>, id: Id) -> VReg {
        debug_assert_ne!(id, 0);
        let v = self.values[id];
        match self.ir.types[id] {
            Ty::Int => b.boxed(v),
            Ty::Double => b.box_float(v),
            Ty::Bool => b.imm(IOp::Or, v, JsValue::FALSE.bits()),
            _ => v,
        }
    }

    fn convert(&self, b: &mut Builder<'_>, v: VReg, from: Ty, to: Ty, fail: u32) -> VReg {
        if from == to { return v; }
        if from == Ty::Int && to == Ty::Double { return b.conv(Conv::IntToF(I64, true), Cls::F64, v); }
        if from == Ty::Double && to == Ty::Int {
            let bits = b.conv(Conv::FToBits(true), Cls::I, v);
            let (word, exact) = b.exact_i32(v, bits);
            b.guard(exact, fail);
            return word;
        }
        let bits = match from {
            Ty::Int => b.boxed(v),
            Ty::Double => b.box_float(v),
            Ty::Bool => b.imm(IOp::Or, v, JsValue::FALSE.bits()),
            _ => v,
        };
        match to {
            Ty::Int => b.unbox_number(bits, true, fail).word(),
            Ty::Double => b.unbox_number(bits, false, fail).double(b),
            Ty::Bool => {
                let bit = b.imm(IOp::Sub, bits, JsValue::FALSE.bits());
                b.guard_cmpi(Cond::Le, bit, 1, fail);
                bit
            }
            // Object/array hints never substitute for their actual guards.
            _ => bits,
        }
    }

    fn number(&self, b: &mut Builder<'_>, id: Id, word: bool, fail: u32) -> Value {
        let ty = if word { Ty::Int } else { Ty::Double };
        let v = self.convert(b, self.values[id], self.ir.types[id], ty, fail);
        if word { Value::Word(v) } else { Value::Double(v) }
    }

    fn index_value(&self, b: &mut Builder<'_>, id: Id) -> Option<VReg> {
        let v = self.indices.get(&id)?;
        let value = b.alu(IOp::Add, U64, v.start, v.progress);
        Some(if v.advanced { b.imm(IOp::Add, value, 1) } else { value })
    }

    fn spill(&self, b: &mut Builder<'_>, pc: usize, state: &State, cold: bool) {
        if let Some((op, bias, counter)) = self.fuel {
            let fuel = b.alu(op, U64, bias, counter);
            b.store(b.ctx, offset_of!(Ctx, ops_left), 8, fuel);
        }
        let stack = if let Some(frame) = &self.frame {
            let site = frame.call.site;
            frame.parent.spill(b, site.pc, &frame.call.inputs, true);
            let Insn { a, b: window, c, .. } = site.insn;
            let args = [site.next as u64, a.into(), window.into(), c.into()].map(|v| b.int(v));
            b.host(FastHost::DeoptPushFrame, args.into());
            b.field(offset_of!(Ctx, stack_ptr), 8)
        } else { b.stack };
        // A physical frame already holds every unmodified local.
        // Restoring an inline call initializes those slots from the
        // caller's spilled window and fills missing values with undefined.
        // Tier 2 excludes captured and mapped slots.
        for r in regs(self.flow.live(pc).expect("tracked frame") & self.ir.written) {
            // Share canonicalization across cold snapshots instead of
            // duplicating the NaN, integer and signed-zero paths per slot.
            let id = state[r];
            let bits = if let Some(v) = self.index_value(b, id) {
                b.boxed(v)
            } else if cold && self.ir.types[id] == Ty::Double {
                let bits = b.f.vreg(Cls::I);
                b.emit(Inst::Call(Callee::Host(FastHost::BoxNumber.sym()), vec![b.ctx, self.values[id]], vec![bits]));
                b.check_panic();
                bits
            } else { self.boxed(b, id) };
            b.store(stack, r * 8, 8, bits);
        }
    }

    /// The failing instruction has not run. In particular a due poll
    /// leaves the counter, fuel and branch decision to the interpreter.
    fn exit(&self, b: &mut Builder<'_>, pc: usize, state: Option<&State>, status: u32) -> u32 {
        self.snapshot(b, pc, state, Some(status)).fail
    }

    fn snapshot(&self, b: &mut Builder<'_>, pc: usize, state: Option<&State>, status: Option<u32>) -> Exits {
        if let Some(retry) = self.frame.as_ref().and_then(|f| f.retry) { return Exits::same(retry); }
        let save = b.bb;
        let cold = b.f.block();
        b.bb = cold;
        let mut exits = Exits::same(cold);
        if status.is_none() {
            exits.poll = b.f.block();
            let spill = b.f.block();
            for (block, code) in [(cold, runtime::DEOPT), (exits.poll, runtime::RESUME)] {
                b.bb = block;
                b.emit(Inst::Iconst(self.resume.status, code.into()));
                b.jump(spill);
            }
            b.bb = spill;
        }
        if let Some(poll) = self.frame.as_ref().and_then(|f| f.allocation_poll) {
            // A guard in a constructor-returning leaf can still publish
            // its frame. Pay that entry before resuming inside the leaf.
            b.charge_entries(1, poll);
        }
        if let Some(state) = state { self.spill(b, pc, state, true); }
        if let Some(code) = status { b.emit(Inst::Iconst(self.resume.status, code.into())); }
        b.emit(Inst::Iconst(self.resume.pc, pc as i64));
        b.jump(self.resume.block);
        for block in &mut b.f.blocks[cold as usize..] { block.count = 0.0001; }
        b.bb = save;
        exits
    }

    fn guarded_edge(&self, src: Id, dest: Id) -> bool {
        let (from, to) = (self.ir.types[src], self.ir.types[dest]);
        from != to && !(from == Ty::Int && to == Ty::Double)
            && matches!(to, Ty::Int | Ty::Bool | Ty::Double)
    }

    fn edge(&self, b: &mut Builder<'_>, block: &BasicBlock, pc: usize) {
        let dest = self.ir.block(pc);
        let mut copies = Vec::new();
        let mut slow = None;
        for phi in &dest.phis {
            let src = block.out[phi.reg];
            // The preheader's initial index remains live until a side
            // exit or the edge out of the loop reconstructs its value.
            if src == phi.id || block.pc == pc && self.indices.contains_key(&phi.id) { continue; }
            let from = self.ir.types[src];
            let to = self.ir.types[phi.id];
            let fail = if self.guarded_edge(src, phi.id) {
                *slow.get_or_insert_with(|| self.exit(b, pc, Some(&block.out), runtime::DEOPT))
            } else { b.exit };
            let value = self.index_value(b, src).unwrap_or(self.values[src]);
            let mut value = self.convert(b, value, from, to, fail);
            // Convert everything before overwriting a source needed by a
            // cold exit. Only a self edge can permute live phi registers.
            if block.pc == pc && copies.iter().any(|&(dst, _)| dst == value) {
                let saved = b.f.vreg(to.class());
                b.mov(saved, value);
                value = saved;
            }
            copies.push((self.values[phi.id], value));
        }
        for (dst, src) in copies { b.mov(dst, src); }
        let i = self.ir.by_pc[pc];
        b.jump(if block.pc == pc && self.frame.is_none() { self.body[i] } else { self.entry[i] });
    }

    fn branch(&self, b: &mut Builder<'_>, block: &BasicBlock, site: Site, take: VReg) {
        let (yes, no) = (b.f.block(), b.f.block());
        b.term(Term::Branch(take, yes, no));
        b.bb = yes;
        self.edge(b, block, site.target().unwrap());
        b.bb = no;
        self.edge(b, block, site.next);
    }

    fn receiver(&self, b: &mut Builder<'_>) -> VReg {
        if let Some(frame) = &self.frame { frame.this } else { b.below(1) }
    }

    fn object_bits(&self, b: &mut Builder<'_>, id: Id) -> VReg {
        if id == 0 { self.receiver(b) } else { self.boxed(b, id) }
    }

    /// Reuse shape checks and values only. A host lookup can reborrow
    /// another object on the same arena page, even during a typed read.
    fn object(&self, b: &mut Builder<'_>, id: Id, fail: u32) -> ObjectView {
        let bits = self.object_bits(b, id);
        b.object_view(bits, false, fail)
    }

    fn guard_equal(&self, b: &mut Builder<'_>, actual: VReg, slot: usize, fail: u32) {
        let expected = b.load(self.data, slot * 8, 8);
        b.guard_cmp(Cond::Eq, false, actual, expected, fail);
    }

    fn shape(&self, b: &mut Builder<'_>, av: &mut Available, id: Id, shape: usize, write: bool, fail: u32) -> ObjectView {
        let obj = if let Some((_, obj)) = av.writer.filter(|&(base, _)| base == id) {
            obj
        } else {
            let prior = av.local_writer.take().filter(|w| w.id == id && w.valid(b));
            let view = if let Some(w) = &prior { w.view } else {
                let bits = self.object_bits(b, id);
                b.object_view(bits, write, fail)
            };
            if write || prior.is_some() {
                let block = b.bb as usize;
                av.local_writer = Some(LocalWriter {
                    id, view, block, offset: b.f.blocks[block].insts.len(), new_blocks: b.f.blocks.len(),
                });
            }
            view
        };
        if av.shapes.insert((id, self.spec.shape_label(shape))) {
            let flags = b.load(obj.object, SHAPE_FLAGS_OFFSET, 4);
            let actual = b.imm(IOp::And, flags, IC_OWN_MASK.into());
            self.guard_equal(b, actual, shape, fail);
        }
        obj
    }

    fn slot(&self, b: &mut Builder<'_>, obj: ObjectView, slot: u16) -> (VReg, usize) {
        let i = slot as usize;
        if i < INLINE_SLOTS { return (obj.object, INLINE_SLOTS_OFFSET + 8 * i); }
        (b.load(obj.overflow, OVERFLOW_PTR_OFFSET, 8), 8 * (i - INLINE_SLOTS))
    }

    /// Every inlined body was sampled in the same realm. An internal
    /// edge can reuse this check until the next VM boundary.
    fn realm(&self, b: &mut Builder<'_>, av: &mut Available, fail: u32) {
        if !av.realm {
            let realm = b.field(offset_of!(Ctx, realm_key), 8);
            self.guard_equal(b, realm, 1, fail);
            av.realm = true;
        }
    }

    fn proto(&self, b: &mut Builder<'_>, av: &mut Available, fail: u32) {
        if !av.epoch {
            let epoch = b.field(offset_of!(Ctx, proto_epoch), 8);
            self.guard_equal(b, epoch, 0, fail);
            av.epoch = true;
        }
    }

    /// Future reads of the same receiver, with every possible clobber.
    /// A shape proof permits copying bits even on an untaken edge. A
    /// unique SSA predecessor ensures that each copy dominates its use.
    fn field_uses<'a>(&'a self, block: &'a BasicBlock, pc: usize, id: Id) -> impl Iterator<Item = &'a Node> {
        let clobber = |r: &Node| r.effects & (WRITE_SLOT | CHANGE_SHAPE | CHANGE_PROTO) != 0;
        let local = block.nodes.iter().skip_while(move |r| r.site.pc <= pc)
            .filter(move |r| clobber(r) || matches!(r.op, Op::Property(_)) && r.receiver() == id);
        let parent = self.ir.by_pc[block.pc];
        let edges = block.nodes.last().into_iter().flat_map(|n| n.site.successors())
            .map(|pc| self.ir.block(pc)).filter(move |child| child.entry == Entry::Edge(parent))
            .flat_map(move |child| child.nodes.iter().take_while(move |r| !clobber(r)).filter(move |r| {
                if !matches!(r.op, Op::Property(_)) { return false; }
                let receiver = r.receiver();
                if receiver == 0 { return id == 0; }
                child.phis.iter().any(|phi| phi.id == receiver && phi.inputs.first() == Some(&id))
            }));
        // A common receiver field may be needed after the arms rejoin.
        // Only copied bits survive, intersected across all incoming edges.
        let joins = (block.pc == 0 && id == 0).then_some(()).into_iter()
            .flat_map(|_| &self.ir.blocks).filter(|b| matches!(b.entry, Entry::Join(_)))
            .flat_map(|b| &b.nodes).filter(|r| matches!(r.op,
                Op::Property(Property::Own { write: false, .. })) && r.receiver() == 0);
        local.chain(edges).chain(joins)
    }

    /// A checked field may feed a second read either directly or after
    /// testing for a missing receiver. Only copy data into a successor
    /// reached exclusively through this edge. Its guard stays at its use.
    fn chained_read<'a>(&'a self, block: &'a BasicBlock, n: &Node) -> Option<&'a Node> {
        use Opcode::*;
        if n.second != 0 || self.ir.types[n.result] != Ty::Any { return None; }
        let next = block.nodes.iter().find(|r| r.site.pc == n.site.next)?;
        let follows = |r: &Node, id| matches!(r.op, Op::Property(_)) && r.receiver() == id;
        if follows(next, n.result) { return Some(next); }
        if !matches!(next.op, Op::Bytecode) || !matches!(next.site.insn.op,
            JmpTrue | JmpFalse | JmpFalseEq | JmpFalseNeq | JmpFalseStrictEq | JmpFalseStrictNeq)
        { return None; }
        let Op::Property(property) = n.op else { return None };
        for pc in next.site.successors() {
            let child = self.ir.block(pc);
            if child.entry != Entry::Edge(self.ir.by_pc[block.pc]) { continue; }
            let first = &child.nodes[0];
            let Op::Property(p) = first.op else { continue };
            let receiver = first.receiver();
            let source = if receiver == 0 { 0 } else {
                child.phis.iter().find(|phi| phi.id == receiver)?.inputs[0]
            };
            if source == n.result { return Some(first); }
            if source == n.receiver() && p == property {
                if let Some(after) = child.nodes.get(1).filter(|r| follows(r, first.result)) {
                    return Some(after);
                }
            }
        }
        None
    }

    /// If this method is the next call, its first field can travel
    /// with the receiver in place of its checked closure identity.
    fn first_field(&self, r: &Node) -> Option<(&inline::Arm, &Node)> {
        if r.second == 0 { return None; }
        let next = self.ir.blocks.iter().flat_map(|b| &b.nodes).find(|n| n.site.pc > r.site.pc
            && !matches!(n.site.insn.op, Opcode::Mov | Opcode::LoadI16 | Opcode::LoadSpecial | Opcode::LoadConst))?;
        let Op::Inline(index) = next.op else { return None };
        let call = &self.spec.calls[index];
        if call.factory.is_some() || call.fallback()
            || next.inputs[call.base - 2] != r.result || next.inputs[call.base - 1] != r.second { return None; }
        let [arm] = &call.arms[..] else { return None };
        if arm.by_func { return None; }
        let first = self.ir.bodies[index][0].ir.blocks.first()?.nodes.first()?;
        (matches!(first.op, Op::Property(_)) && first.receiver() == 0).then_some((arm, first))
    }

    fn method_field(&self, r: &Node, receiver_shape: usize) -> Option<(usize, u16)> {
        let (arm, first) = self.first_field(r)?;
        let Op::Property(Property::Own { shape, slot, write: false }) = first.op else { return None };
        if self.spec.shape_label(receiver_shape) != arm.spec.shape_label(shape) { return None; }
        Some((arm.offset + inline::Arm::CLOSURE, slot))
    }

    fn live_field(&self, r: &Node) -> Option<(usize, u16, u32)> {
        let (arm, first) = self.first_field(r)?;
        let Op::Property(Property::Live(ic)) = first.op else { return None };
        let hint = &arm.spec.hints[ic as usize];
        if !hint.live_own { return None; }
        Some((arm.offset + inline::Arm::FUNC, ic, hint.live_name?))
    }

    /// A positive prototype test can return a copy of the first own
    /// field on its true branch. Keep the two exits separate, since a
    /// guard on that field may fail after the prototype ticks were paid.
    fn instance_field(&self, block: &BasicBlock, n: &Node, receiver: Id) -> Option<(Id, usize, u16, u16)> {
        use Opcode::*;
        let branch = block.nodes.last()?;
        let i = branch.site.insn;
        if branch.site.pc != n.site.next || !matches!(i.op, JmpFalse | JmpTrue)
            || branch.inputs[i.a as usize] != n.result { return None; }
        let pc = if i.op == JmpTrue { branch.site.target()? } else { branch.site.next };
        let child = self.ir.block(pc);
        if child.entry != Entry::Edge(self.ir.by_pc[block.pc]) { return None; }
        let id = child.phis.iter().find(|p| p.inputs.first() == Some(&receiver))?.id;
        for r in &child.nodes {
            if r.effects != 0 { break; }
            match r.op {
                Op::Property(Property::Own { shape, slot, write: false }) => {
                    if r.receiver() != id { continue; }
                    let second = self.field_uses(child, r.site.pc, id).take_while(|r| r.effects == 0)
                        .find_map(|r| match r.op {
                            Op::Property(Property::Own { shape: s, slot: f, write: false }) if s == shape && f != slot => Some(f),
                            _ => None,
                        }).unwrap_or(slot);
                    return Some((r.result, shape, slot, second));
                }
                Op::Bytecode if matches!(r.site.insn.op, Mov | LoadI16 | LoadSpecial | LoadConst | GetGlobalIC) => {}
                _ => break,
            }
        }
        None
    }

    /// One dispatch for a group of reads or a single checked write.
    /// Select each displacement only on the matching shape edge. Hole
    /// and type checks stay at the original read with its own snapshot.
    fn poly(&self, b: &mut Builder<'_>, block: &BasicBlock, av: &mut Available, n: &Node,
        index: usize, store: Option<VReg>, fail: u32)
    {
        let ways = &self.spec.poly[index];
        let receiver = n.receiver();
        let mut group = Vec::new();
        for read in std::iter::once(n).chain(self.field_uses(block, n.site.pc, receiver)) {
            if read.effects & (WRITE_SLOT | CHANGE_SHAPE | CHANGE_PROTO) != 0 { break; }
            let Op::Property(Property::Poly { index: i, write: false }) = read.op else { continue };
            let fields = &self.spec.poly[i];
            if fields.iter().map(|p| p.0).eq(ways.iter().map(|p| p.0)) {
                av.groups.entry((receiver, self.spec.poly_label(i))).or_insert_with(|| {
                    let dst = b.f.vreg(Cls::I);
                    group.push((dst, fields));
                    dst
                });
            }
        }
        let bits = self.object_bits(b, receiver);
        let obj = b.object_view(bits, store.is_some(), fail);
        let flags = b.load(obj.object, SHAPE_FLAGS_OFFSET, 4);
        let actual = b.imm(IOp::And, flags, IC_OWN_MASK.into());
        let done = b.f.block();
        for (i, &(shape, slot)) in ways.iter().enumerate() {
            let next = if i + 1 == ways.len() { fail } else { b.f.block() };
            self.guard_equal(b, actual, shape, next);
            if let Some(value) = store {
                let (base, offset) = self.slot(b, obj, slot);
                b.store(base, offset, 8, value);
            }
            for &(dst, fields) in &group {
                let (base, offset) = self.slot(b, obj, fields[i].1);
                let v = b.load(base, offset, 8);
                b.mov(dst, v);
            }
            b.jump(done);
            b.bb = next;
        }
        b.bb = done;
    }

    /// Two adjacent fields with no possible side exit between the
    /// checked read and the write. A miss leaves both bytecodes unpaid.
    fn copy_own(&self, b: &mut Builder<'_>, block: &BasicBlock, av: &mut Available, n: &Node) -> Option<VReg> {
        use Opcode::*;
        if n.second != 0 || self.ir.types[n.result] != Ty::Any || av.pending.is_some()
            || !av.virtual_receivers.is_empty() || av.writer.is_some() || !av.fields.is_empty()
        { return None; }
        let next = block.nodes.iter().find(|r| r.site.pc == n.site.next)?;
        let Op::Property(Property::Own { slot, write: true, .. }) = next.op else { return None };
        let i = next.site.insn;
        let src = match i.op { SetThisPropIC => i.a, SetPropIC => i.b, _ => return None };
        let dst = next.receiver();
        if next.effects != WRITE_SLOT || next.inputs[src as usize] != n.result || dst == n.result { return None; }
        let first = prop_ic_site(&n.site.insn)?.0;
        let second = prop_ic_site(&i)?.0;
        let pair = b.int(u64::from(first) | u64::from(second) << 16 | u64::from(slot) << 32);
        let func = if let Some(frame) = &self.frame { frame.func } else {
            let frame = b.field(offset_of!(Ctx, frame), 8);
            b.load(frame, offset_of!(CallFrame, func), 4)
        };
        let from = self.object_bits(b, n.receiver());
        let to = self.object_bits(b, dst);
        av.local_writer = None;
        av.copied_store = Some(next.site.pc);
        Some(b.fast_host(FastHost::CopyOwn, vec![func, pair, from, to]))
    }

    fn property(&self, b: &mut Builder<'_>, block: &BasicBlock, av: &mut Available, n: &Node, p: Property, fail: u32) {
        use Opcode::*;
        let Insn { op, a, b: src, .. } = n.site.insn;
        let this = matches!(op, GetThisPropIC | GetThisMethodIC | SetThisPropIC);
        let id = n.receiver();
        let mut checked = false;
        let v = match p {
            _ if av.preloaded.contains_key(&n.result) => {
                let (value, extra) = av.preloaded[&n.result];
                if let Some((field, callee)) = extra {
                    match p {
                        Property::Inherited { shape, .. } => {
                            let hit = b.cmpi(Cond::Ne, value, JsValue::HOLE.bits());
                            b.guard(hit, fail);
                            av.shapes.insert((id, self.spec.shape_label(shape)));
                            av.slots.insert((id, field), (value, true));
                            if let Some((offset, _)) = self.method_field(n, shape) {
                                av.checked_method = Some((n.result, offset));
                            }
                            callee
                        }
                        Property::Own { shape, slot, write: false } => {
                            av.shapes.insert((id, self.spec.shape_label(shape)));
                            av.slots.insert((id, slot), (value, true));
                            av.slots.insert((id, field), (callee, false));
                            value
                        }
                        _ => unreachable!(),
                    }
                } else { value }
            }
            Property::LiveStore(ic) => {
                debug_assert!(self.frame.is_none());
                let index = b.int(ic.into());
                let receiver = self.object_bits(b, id);
                let value = self.boxed(b, n.inputs[if this { a } else { src } as usize]);
                let ok = b.fast_host(FastHost::SetProp, vec![index, receiver, value]);
                let hit = b.cmpi(Cond::Ne, ok, 0);
                b.guard(hit, fail);
                return;
            }
            Property::Live(ic) => {
                let key = self.spec.hints[ic as usize].live_name.map(|name| (id, name));
                if let Some(value) = key.and_then(|k| av.named.get(&k)) {
                    *value
                } else {
                    let index = b.int(ic.into());
                    let receiver = self.object_bits(b, id);
                    let own = self.spec.hints[ic as usize].live_own;
                    let method = self.live_field(n).filter(|&(_, _, name)| !av.named.contains_key(&(id, name)));
                    let value = if method.is_some() || own || self.frame.is_some() {
                        let func = if let Some(frame) = &self.frame {
                            frame.func
                        } else {
                            let frame = b.field(offset_of!(Ctx, frame), 8);
                            b.load(frame, offset_of!(CallFrame, func), 4)
                        };
                        if let Some((offset, read, name)) = method {
                            // Only the copied value crosses the call. A
                            // missing row still resumes at its original
                            // instruction in the verified child frame.
                            let child = b.load(self.data, offset * 8, 8);
                            let pair = b.int(u64::from(ic) | u64::from(read) << 16);
                            let (callee, field) = (b.f.vreg(Cls::I), b.f.vreg(Cls::I));
                            let args = vec![b.ctx, receiver, func, child, pair];
                            b.emit(Inst::Call(Callee::Host(FastHost::LiveMethod.sym()), args, vec![callee, field]));
                            b.check_panic();
                            av.named.insert((id, name), field);
                            callee
                        } else {
                            let host = if own { FastHost::LiveOwn } else { FastHost::InlineProp };
                            b.fast_host(host, vec![func, index, receiver])
                        }
                    } else {
                        let refresh = b.int(0);
                        b.fast_host(FastHost::GetProp, vec![index, receiver, refresh])
                    };
                    if let Some(k) = key { av.named.insert(k, value); }
                    value
                }
            }
            Property::Transition { key, offset } => {
                self.proto(b, av, fail);
                let bits = self.object_bits(b, id);
                let value = self.boxed(b, n.inputs[if this { a } else { src } as usize]);
                let obj = b.object_view(bits, true, fail).object;
                let header = b.load(obj, 0, 8);
                let actual = b.imm(IOp::And, header, JIT_WRITE_MASK);
                self.guard_equal(b, actual, key, fail);
                let shape = b.load(self.data, (key + 1) * 8, 8);
                let flags = b.load(obj, SHAPE_FLAGS_OFFSET, 4);
                let flags = b.imm(IOp::And, flags, u64::from(!SHAPE_ID_MASK));
                let flags = b.alu(IOp::Or, U64, flags, shape);
                b.store(obj, offset, 8, value);
                b.store(obj, SHAPE_FLAGS_OFFSET, 4, flags);
                return;
            }
            Property::Poly { index, write } => {
                let key = (id, self.spec.poly_label(index));
                if write || !av.groups.contains_key(&key) {
                    let store = write.then(|| self.boxed(b, n.inputs[if this { a } else { src } as usize]));
                    self.poly(b, block, av, n, index, store, fail);
                    if write { return; }
                }
                av.groups[&key]
            }
            Property::Prototypes(index) => {
                self.proto(b, av, fail);
                let obj = self.object(b, id, fail);
                let actual = b.masked_header(obj.object, JIT_READ_MASK);
                let operand = b.f.vreg(Cls::I);
                let done = b.f.block();
                let ways = &self.spec.protos[index];
                for (i, &(header, cell)) in ways.iter().enumerate() {
                    let next = if i + 1 == ways.len() { fail } else { b.f.block() };
                    self.guard_equal(b, actual, header, next);
                    let slot = b.load(self.data, cell * 8, 8);
                    b.mov(operand, slot);
                    b.jump(done);
                    b.bb = next;
                }
                b.bb = done;
                b.fast_host(FastHost::ReadSlot, vec![operand])
            }
            Property::Length => {
                let bits = self.object_bits(b, id);
                let len = b.array_length(bits, fail);
                b.guard_cmpi(Cond::Le, len, i32::MAX as u64, fail);
                len
            }
            Property::Own { shape, slot, write } => {
                if write && av.copied_store.take() == Some(n.site.pc) {
                    // The host checked the sampled destination slot.
                    // kill() just invalidated all aliases to that slot.
                    let value = n.inputs[if this { a } else { src } as usize];
                    av.slots.insert((id, slot), (self.values[value], true));
                    return;
                }
                let label = self.spec.shape_label(shape);
                let guarded = !write && av.shapes.contains(&(id, label));
                if guarded && n.second == 0 && self.ir.types[n.result] == Ty::Int {
                    if let Some(&field) = av.fields.get(&(id, slot)) {
                        b.mov(self.values[n.result], field);
                        return;
                    }
                }
                let writable = write || av.writer.is_none() && block.nodes.iter().skip_while(|r| r.site.pc <= n.site.pc)
                    .take_while(|r| match r.op {
                        Op::Bytecode => r.effects == 0,
                        Op::Property(Property::Own { .. }) => r.receiver() == id,
                        _ => false,
                    }).any(|r| matches!(r.op, Op::Property(Property::Own { write: true, .. })));
                if let Some((v, present)) = av.slots.get_mut(&(id, slot)).filter(|_| guarded) {
                    // A miss exits here. Only the successful path can
                    // carry this fact to a later use of the same copy.
                    checked = *present;
                    *present = true;
                    *v
                } else if let Some(v) = (!writable).then(|| self.copy_own(b, block, av, n)).flatten() {
                    v
                } else if !writable && !guarded && av.writer.is_none()
                    && !self.field_uses(block, n.site.pc, id)
                        .take_while(|r| r.effects & (CHANGE_SHAPE | CHANGE_PROTO) == 0)
                        .any(|r| matches!(r.op, Op::Property(Property::Own {
                            shape: other, slot: field, write: false
                        }) if other == shape && field != slot))
                {
                    // A single field needs no raw descriptor. Keep the
                    // shape proof and copy the returned bits just as for
                    // a group. Never borrow over a loop-carried writer.
                    let receiver = self.object_bits(b, id);
                    let expected = b.load(self.data, shape * 8, 8);
                    let field = b.int(slot.into());
                    // A second direct data read can use the first value
                    // as its receiver without a round trip. Only copies
                    // survive. Check each result at its own bytecode site.
                    let mut extra = None;
                    let chain = self.chained_read(block, n)
                        .and_then(|r| {
                            let Op::Property(p) = r.op else { return None };
                            let (kind, key, slot) = match p {
                                Property::Own { shape, slot, write: false } =>
                                    (FastHost::OwnChain, b.load(self.data, shape * 8, 8), b.int(slot.into())),
                                Property::Inherited { header, operand, array: false, shape } => {
                                    self.proto(b, av, fail);
                                    extra = self.method_field(r, shape);
                                    (FastHost::InheritedChain, b.load(self.data, header * 8, 8), b.load(self.data, operand * 8, 8))
                                }
                                _ => return None,
                            };
                            Some((r.result, kind, key, slot))
                        });
                    let value = if let Some((id, kind, key, operand)) = chain {
                        let (child, data) = (b.f.vreg(Cls::I), b.f.vreg(Cls::I));
                        let (host, args, extra) = if let Some((closure, read)) = extra {
                            let callee = b.load(self.data, closure * 8, 8);
                            let row = b.imm(IOp::Shl, expected, 32);
                            let row = b.imm(IOp::Or, row, (u64::from(read) << 16) | u64::from(slot));
                            (FastHost::InheritedField, vec![b.ctx, receiver, row, key, operand, callee], Some((read, callee)))
                        } else {
                            (kind, vec![b.ctx, receiver, expected, field, key, operand], None)
                        };
                        b.emit(Inst::Call(Callee::Host(host.sym()), args, vec![child, data]));
                        b.check_panic();
                        if matches!(kind, FastHost::InheritedChain) {
                            av.plain_probe = Some((n.result, data));
                        }
                        av.preloaded.insert(id, (data, extra));
                        child
                    } else { b.fast_host(FastHost::OwnSlot, vec![receiver, expected, field]) };
                    av.shapes.insert((id, label));
                    av.slots.insert((id, slot), (value, true));
                    value
                } else {
                    let obj = self.shape(b, av, id, shape, writable, fail);
                    let (base, offset) = self.slot(b, obj, slot);
                    let v = if write {
                        let value = n.inputs[if this { a } else { src } as usize];
                        let v = self.boxed(b, value);
                        b.store(base, offset, 8, v);
                        if let Some(&field) = av.fields.get(&(id, slot)) {
                            b.mov(field, self.values[value]);
                        }
                        v
                    } else { b.load(base, offset, 8) };
                    av.slots.insert((id, slot), (v, !write));
                    // Copy other fields while the checked descriptor is live.
                    // Only the bits cross the next lookup. A known store
                    // clobbers the corresponding slot on any alias.
                    let mut changed = Vec::new();
                    for read in self.field_uses(block, n.site.pc, id) {
                        if let Op::Property(Property::Own { slot, write: true, .. }) = read.op {
                            changed.push(slot);
                            continue;
                        }
                        if read.effects & (WRITE_SLOT | CHANGE_SHAPE | CHANGE_PROTO) != 0 { break; }
                        let Op::Property(Property::Own { shape: other, slot, write: false }) = read.op else { continue };
                        if other != shape || changed.contains(&slot) { continue; }
                        av.slots.entry((id, slot)).or_insert_with(|| {
                            let (base, offset) = self.slot(b, obj, slot);
                            (b.load(base, offset, 8), false)
                        });
                    }
                    if write { return; }
                    v
                }
            }
            Property::Inherited { header, operand, array, shape } => {
                self.proto(b, av, fail);
                let slot = b.load(self.data, operand * 8, 8);
                if let Some(&actual) = av.virtual_receivers.get(&id) {
                    let actual = b.imm(IOp::And, actual, JIT_READ_MASK);
                    self.guard_equal(b, actual, header, fail);
                    b.fast_host(FastHost::ReadSlot, vec![slot])
                } else if let Some((closure, read)) = (!array).then(|| self.method_field(n, shape)).flatten() {
                    let receiver = self.object_bits(b, id);
                    let header = b.load(self.data, header * 8, 8);
                    let callee = b.load(self.data, closure * 8, 8);
                    let field = b.int(read.into());
                    let value = b.fast_host(FastHost::MethodField, vec![receiver, header, slot, callee, field]);
                    let hit = b.cmpi(Cond::Ne, value, JsValue::HOLE.bits());
                    b.guard(hit, fail);
                    av.shapes.insert((id, self.spec.shape_label(shape)));
                    av.slots.insert((id, read), (value, true));
                    av.checked_method = Some((n.result, closure));
                    callee
                } else {
                    let receiver = self.object_bits(b, id);
                    let header = b.load(self.data, header * 8, 8);
                    let array = b.int(array.into());
                    b.fast_host(FastHost::InheritedSlot, vec![receiver, header, slot, array])
                }
            }
        };
        let v = if matches!(p, Property::Length) {
            v
        } else if self.ir.types[n.result] == Ty::Int {
            b.unbox_number(v, true, fail).word()
        } else if checked || av.checked_method.is_some_and(|(id, _)| id == n.result) {
            v
        } else {
            b.guard_present(v, fail);
            v
        };
        b.mov(self.values[n.result], v);
        if n.second != 0 {
            let receiver = if this { self.receiver(b) } else { self.boxed(b, id) };
            b.mov(self.values[n.second], receiver);
            // Static data lookups have checked an object. A live IC
            // may also have succeeded on a primitive receiver.
            if matches!(p, Property::Own { .. } | Property::Poly { .. }
                | Property::Inherited { .. } | Property::Prototypes(_))
            {
                av.receivers.insert(n.second, (id, true));
            } else if matches!(p, Property::Live(_)) {
                av.receivers.insert(n.second, (id, false));
            }
        }
    }

    fn view(&self, b: &mut Builder<'_>, id: Id, av: &mut Available, write: bool, fail: u32) -> Option<View> {
        if let Some(&v) = av.views.get(&id) {
            if !write || v.writable { return Some(v); }
        }
        let (kind, packed) = match self.ir.types[id] {
            Ty::Array(kind, packed) => (kind, packed),
            _ => (DenseView::ORDINARY, false),
        };
        let bits = self.object_bits(b, id);
        let (data, len) = if kind == DenseView::ORDINARY {
            // The storage lookup checks packedness on the live receiver
            // before returning a view that can omit per-element hole checks.
            b.ordinary_storage(bits, write, packed, fail)
        } else {
            let kind = b.int(kind.into());
            let (ptr, len) = (b.f.vreg(Cls::I), b.f.vreg(Cls::I));
            b.emit(Inst::Call(Callee::Host(FastHost::TypedView.sym()), vec![b.ctx, bits, kind], vec![ptr, len]));
            b.check_panic();
            b.guard_cmpi(Cond::Ne, len, 0, fail);
            (ptr, len)
        };
        let sink = b.imm(IOp::Add, b.ctx, offset_of!(Ctx, sink) as u64);
        let base = b.alu(IOp::Sub, U64, data, sink);
        let view = View { base, len, kind, packed, writable: write };
        av.views.insert(id, view);
        Some(view)
    }

    fn charge(b: &mut Builder<'_>, av: &Available, poll: u32) {
        let Some((fuel, limit)) = av.poll else { return b.charge(poll) };
        let fast = b.cmp(Cond::Gt, false, fuel, limit);
        b.guard(fast, poll);
        let next = b.imm(IOp::Sub, fuel, 1);
        b.store(b.ctx, offset_of!(Ctx, ops_left), 8, next);
        b.mov(fuel, next);
    }

    fn preheader(&mut self, b: &mut Builder<'_>, block: &BasicBlock, av: &mut Available) -> Option<()> {
        let first = &block.nodes[0];
        let last = block.nodes.last()?;
        let effects = block.nodes.iter().fold(0, |mask, n| mask | n.effects);
        // A fresh object can request a poll but cannot mutate an
        // existing binding or invoke script. Only copy values and
        // constructor checks across its refill. No view may survive.
        let allocating = effects == SAFEPOINT && block.nodes.iter().all(|n| {
            matches!(n.op, Op::Allocate { .. }) || n.effects == 0 && matches!(n.op, Op::Bytecode)
        });
        if effects & SAFEPOINT != 0 && !allocating { return Some(()); }
        let fail = self.exit(b, block.pc, Some(&first.inputs), runtime::DEOPT);
        // A store through a different SSA receiver may alias every field.
        // Keep a loop-carried word only when all stores update that receiver
        // with words. Heap writes stay visible at every exit.
        let stores: BTreeSet<_> = block.nodes.iter().filter(|n| n.site.insn.op == Opcode::SetElem)
            .map(|n| n.inputs[n.site.insn.a as usize]).collect();
        let mut writer = None;
        let mut carry = !block.nodes.iter().any(|n| n.effects & WRITE_SLOT != 0
            && !matches!(n.op, Op::Property(Property::Own { write: true, .. })));
        for n in &block.nodes {
            if let Op::Property(Property::Own { write: true, .. }) = n.op {
                let i = n.site.insn;
                let this = i.op == Opcode::SetThisPropIC;
                let id = n.receiver();
                let value = n.inputs[if this { i.a } else { i.b } as usize];
                carry &= *writer.get_or_insert(id) == id && self.ir.types[value] == Ty::Int;
            }
        }
        // No other page lookup may intervene, including a direct read.
        // Entry hoists exclude slot writers. Keep that exclusion explicit
        // here too, before taking the only mutable view on this self edge.
        if let Some(id) = writer.filter(|&id| av.views.is_empty() && av.hoisted.is_empty() && block.field_loop(id)) {
            let bits = self.object_bits(b, id);
            av.writer = Some((id, b.object_view(bits, true, fail)));
        }
        for n in &block.nodes {
            let Insn { op, a, b: src, .. } = n.site.insn;
            if av.hoisted.contains(&n.result) { continue; }
            match n.op {
                Op::Scalar(step) if effects == 0 => {
                    let Some(init) = step.constructor() else { continue };
                    let id = n.inputs[src as usize];
                    if block.invariant(id) || av.hoisted.contains(&id) {
                        self.check_constructor(b, av, id, init, fail);
                    }
                }
                Op::Bytecode if matches!(op, Opcode::GetGlobalIC | Opcode::GetUpval | Opcode::GetUpvalRaw)
                    && effects & WRITE_SLOT == 0 => {
                    let v = self.binding(b, n, fail);
                    b.mov(self.values[n.result], v);
                    av.hoisted.insert(n.result);
                }
                Op::Allocate { init, .. } if allocating => {
                    let id = n.inputs[src as usize];
                    if block.invariant(id) || av.hoisted.contains(&id) {
                        self.check_constructor(b, av, id, init, fail);
                    }
                }
                _ if allocating => {}
                Op::Property(p @ (Property::Own { write: false, .. } | Property::Inherited { .. }))
                    if effects & (WRITE_SLOT | CHANGE_LENGTH) == 0
                        && (n.receiver() == 0 || block.invariant(n.receiver()) || av.hoisted.contains(&n.receiver())) => {
                    self.property(b, block, av, n, p, fail);
                    av.hoisted.insert(n.result);
                    if n.second != 0 { av.hoisted.insert(n.second); }
                }
                Op::Property(Property::Own { shape, slot, write }) if effects & CHANGE_SHAPE == 0 => {
                    let id = n.receiver();
                    if id == 0 || block.invariant(id) || av.hoisted.contains(&id) {
                        let obj = self.shape(b, av, id, shape, false, fail);
                        if carry && writer.is_none_or(|w| w == id) && !write && self.ir.types[n.result] == Ty::Int {
                            av.fields.entry((id, slot)).or_insert_with(|| {
                                let (base, offset) = self.slot(b, obj, slot);
                                let bits = b.load(base, offset, 8);
                                b.unbox_number(bits, true, fail).word()
                            });
                        }
                    }
                }
                Op::Property(Property::Inherited { .. }) if effects & CHANGE_PROTO == 0 => self.proto(b, av, fail),
                _ if matches!(op, Opcode::GetElem | Opcode::SetElem) && effects & CHANGE_LENGTH == 0
                    && !self.flow.reads_arguments(n.site.insn) => {
                    let id = n.inputs[if op == Opcode::SetElem { a } else { src } as usize];
                    if block.invariant(id) || av.hoisted.contains(&id) { self.view(b, id, av, stores.contains(&id), fail)?; }
                }
                _ => {}
            }
        }
        if allocating { return Some(()); }
        let counter = self.counter(block, av, last);
        if effects & CHANGE_LENGTH == 0 {
            if let Some((count, bound)) = counter {
                self.index_ranges(b, block, av, last, count, bound, fail);
            }
            self.word_sums(b, block, av);
        }
        // This block reenters at its body. With no calls or other fuel
        // charges the next poll cannot move while the loop runs.
        if block.nodes.iter().all(|n| matches!(n.op, Op::Bytecode) && n.site.insn.op != Opcode::Instanceof) {
            let fuel = b.field(offset_of!(Ctx, ops_left), 8);
            let threshold = b.field(offset_of!(Ctx, threshold), 4);
            if let Some((initial, bound)) = counter {
                let op = last.site.insn.op;
                let down = bound.is_none();
                let advance = if down { IOp::Sub } else { IOp::Add };
                // The signed distance can be negative when the next
                // latch already owes a poll. Both bounds fit in i64.
                let low = b.imm(IOp::And, fuel, POLL_MASK);
                let distance = b.alu(IOp::Sub, U64, low, threshold);
                let limit = b.alu(advance, U64, initial, distance);
                let bias = b.alu(advance, U64, fuel, initial);
                let bound = bound.unwrap_or_else(|| b.int(0));
                let bound = if op == Opcode::IncJmpBackLt { b.imm(IOp::Sub, bound, 1) } else { bound };
                let sooner = b.cmp(if down { Cond::Gt } else { Cond::Lt }, true, limit, bound);
                let stop = b.select(sooner, limit, bound);
                av.counted_poll = Some(CountedPoll { bias, limit, stop });
                // Keep the paid balance implicit if no exit can occur
                // after the latch charged it. Every other snapshot sees
                // exactly the distance covered at the top of this trip.
                if !self.indices.is_empty() && [block, self.ir.block(last.site.next)].iter().all(|dest| {
                    dest.phis.iter().all(|p| !self.guarded_edge(block.out[p.reg], p.id))
                }) {
                    self.fuel = Some((if down { IOp::Add } else { IOp::Sub }, bias, initial));
                }
            } else {
                let page = b.imm(IOp::And, fuel, !POLL_MASK);
                let within = b.cmpi(Cond::Le, threshold, POLL_MASK);
                let mask = b.int(POLL_MASK);
                let low = b.select(within, threshold, mask);
                let limit = b.alu(IOp::Or, U64, page, low);
                av.poll = Some((fuel, limit));
            }
        }
        // A self edge reuses this final preheader. Load the process
        // key and recover each blinded immediate once per loop entry.
        av.literals = Some((b.bb, BTreeMap::new()));
        Some(())
    }

    /// Keep a signed product wide when its only use is the following
    /// checked int32 sum. An int32 addend can cancel back to int32 only
    /// from a product within 2^32, exact in binary64. Adding an integer
    /// also erases a possible negative zero. Both guards replay together.
    fn word_sums(&self, b: &Builder<'_>, block: &BasicBlock, av: &mut Available) {
        use Opcode::*;
        // A right shift by at least one signed or two unsigned
        // places leaves enough headroom to add another such result.
        let small = |n: &Node| n.site.insn.op == BitImm
            && matches!(bit_operands(n.site.insn.c), (Shr, 1..=31) | (UShr, 2..=31));
        for triple in block.nodes.windows(3) {
            let (x, y, z) = (&triple[0], &triple[1], &triple[2]);
            let Insn { op: Add, b: lhs, c: rhs, .. } = z.site.insn else { continue };
            if !small(x) || !small(y) || self.ir.types[z.result] != Ty::Int { continue; }
            let ids = [z.inputs[lhs as usize], z.inputs[rhs as usize]];
            if ids.contains(&x.result) && ids.contains(&y.result) { av.bounded.insert(z.site.pc); }
        }
        for pair in block.nodes.windows(2) {
            let (mul, sum) = (&pair[0], &pair[1]);
            if mul.site.insn.op != Mul || sum.site.insn.op != Add
                || !matches!(mul.op, Op::Bytecode) || !matches!(sum.op, Op::Bytecode)
                || mul.low_word || sum.low_word || self.ir.types[mul.result] != Ty::Int
                || self.ir.types[sum.result] != Ty::Int || b.mask_after(sum.site).is_some()
            { continue; }
            let product = mul.site.insn.a;
            let Insn { a, b: lhs, c: rhs, .. } = sum.site.insn;
            if lhs == rhs || (lhs != product && rhs != product) { continue; }
            let addend = if lhs == product { rhs } else { lhs };
            if self.ir.types[sum.inputs[addend as usize]] != Ty::Int { continue; }
            if a == product || self.flow.live(sum.site.next).is_some_and(|live| live & (1 << product) == 0) {
                av.bounded.insert(mul.site.pc);
            }
        }
    }

    /// The latch changes a single int32 counter exactly once per
    /// iteration. A countdown has an implicit zero bound.
    fn counter(&self, block: &BasicBlock, av: &Available, last: &Node) -> Option<(VReg, Option<VReg>)> {
        use Opcode::*;
        let Insn { op, a, b: bound, .. } = last.site.insn;
        if !matches!(op, IncJmpBackLt | IncJmpBackLe | DecJmpBackGe0) { return None; }
        let count = last.inputs[a as usize];
        if self.ir.types[count] != Ty::Int || !block.phis.iter().any(|p| p.reg == a as usize && p.id == count) {
            return None;
        }
        let limit = if op == DecJmpBackGe0 { None } else {
            let id = last.inputs[bound as usize];
            if self.ir.types[id] != Ty::Int
                || !(block.invariant(id) || av.hoisted.contains(&id) || self.code.const_reg(bound).is_some())
            { return None; }
            Some(self.values[id])
        };
        Some((self.values[count], limit))
    }

    /// The counter and each independent index that advances exactly
    /// once per iteration have the same distance to travel. Guard all
    /// accesses relative to each index once, including any fixed offset.
    fn index_ranges(&mut self, b: &mut Builder<'_>, block: &BasicBlock, av: &mut Available, last: &Node,
        current: VReg, limit: Option<VReg>, fail: u32)
    {
        use Opcode::*;
        let count = last.inputs[last.site.insn.a as usize];
        let mut offsets = BTreeMap::from([(count, (count, 0i64))]);
        let mut steps = BTreeMap::new();
        for n in &block.nodes {
            let Insn { op, b: src, c, .. } = n.site.insn;
            if !matches!(op, IncDec if c & 1 == 0) && !(op == AddI8 && c == 1) { continue; }
            let index = n.inputs[src as usize];
            let next = if n.second != 0 { n.second } else { n.result };
            if self.ir.types[index] == Ty::Int && self.ir.types[next] == Ty::Int
                && block.out[src as usize] == next
                && block.phis.iter().any(|p| p.reg == src as usize && p.id == index)
            {
                steps.insert(index, n.site.pc);
                offsets.insert(index, (index, 0));
                if n.second != 0 { offsets.insert(n.result, (index, 0)); }
                offsets.insert(next, (index, 1));
            }
        }
        let mut ranges = BTreeMap::<_, (VReg, Vec<(usize, Id)>)>::new();
        for n in &block.nodes {
            let Insn { op, a, b: src, c } = n.site.insn;
            let (base, offset) = match op {
                GetElem => (src, c),
                SetElem => (a, src),
                AddI8 if self.ir.types[n.result] == Ty::Int => {
                    if let Some(&(index, delta)) = offsets.get(&n.inputs[src as usize]) {
                        offsets.insert(n.result, (index, delta + i64::from(c as u8 as i8)));
                    }
                    continue;
                }
                _ => continue,
            };
            let Some(&(index, delta)) = offsets.get(&n.inputs[offset as usize]) else { continue };
            let object = n.inputs[base as usize];
            let Some(view) = av.views.get(&object) else { continue };
            if !block.invariant(object) && !av.hoisted.contains(&object) { continue; }
            let (len, sites) = ranges.entry((index, delta)).or_insert_with(|| (view.len, Vec::new()));
            if *len != view.len { *len = min_len(b, view.len, *len); }
            sites.push((n.site.pc, object));
        }
        if ranges.is_empty() { return; }
        // The entry iteration still executes for an exhausted bound.
        let (low, high) = if let Some(limit) = limit {
            let end = if last.site.insn.op == IncJmpBackLe { limit } else { b.imm(IOp::Sub, limit, 1) };
            let more = b.cmp(Cond::Gt, true, end, current);
            let final_count = b.select(more, end, current);
            let fits = b.cmpi(Cond::Ne, final_count, i32::MAX as u64);
            b.guard(fits, fail);
            (current, final_count)
        } else {
            let positive = b.cmpi(Cond::Le, current, i32::MAX as u64);
            b.guard(positive, fail);
            (b.int(0), current)
        };
        av.bounded.insert(last.site.pc);
        let mut distance = None;
        let mut bounds = BTreeMap::from([(count, (low, high))]);
        let shared = ranges.keys().filter(|(index, _)| limit.is_some() || *index != count).count() > 1;
        let mut bases = BTreeMap::new();
        let mut remaining = None;
        for ((index, delta), (len, sites)) in ranges {
            let (start, end) = *bounds.entry(index).or_insert_with(|| {
                let distance = *distance.get_or_insert_with(|| b.alu(IOp::Sub, U64, high, low));
                let start = self.values[index];
                let end = b.alu(IOp::Add, U64, start, distance);
                let max = b.int(i32::MAX as u64);
                let fits = b.cmp(Cond::Lt, true, end, max);
                b.guard(fits, fail);
                av.bounded.insert(steps[&index]);
                (start, end)
            });
            let offset = (delta != 0).then(|| b.blinded(delta as u64));
            let mut add = |bound| offset.map_or(bound, |v| b.alu(IOp::Add, U64, bound, v));
            let (first, last) = (add(start), add(end));
            for index in [first, last] {
                let valid = b.cmp(Cond::Lt, false, index, len);
                b.guard(valid, fail);
            }
            if !shared || index == count && limit.is_none() {
                for (pc, _) in sites { av.limits.insert(pc, ElementRange { len, advancing: None }); }
                continue;
            }
            // Even on a misspeculated entry guard each view contributes
            // zero for an invalid start or its exact remaining capacity.
            let mask = index_mask(b, first, len, false);
            let room = b.alu(IOp::Sub, U64, len, first);
            let room = b.alu(IOp::And, U64, room, mask);
            remaining = Some(remaining.map_or(room, |n| min_len(b, n, room)));
            let mut shifted = BTreeMap::new();
            for (pc, object) in sites {
                let base = *shifted.entry(object).or_insert_with(|| {
                    let view = av.views[&object];
                    let offset = b.imm(IOp::Shl, first, view.shift());
                    b.alu(IOp::Add, U64, view.base, offset)
                });
                bases.insert(pc, base);
            }
        }
        if let Some(len) = remaining {
            // Derive every participating address from the same masked
            // progress, never from an independently advancing index.
            let origin = b.f.vreg(Cls::I);
            b.mov(origin, current);
            let header = std::mem::replace(&mut b.bb, self.body[self.ir.by_pc[block.pc]]);
            let (x, y) = if limit.is_some() { (current, origin) } else { (origin, current) };
            // The distance between two ordered i32 counters fits in u32.
            // Zero extension keeps the high bit clear even if the entry
            // guard is mispredicted. The same word indexes every view.
            let progress = b.alu(IOp::Sub, U32, x, y);
            b.bb = header;
            for (pc, base) in bases {
                av.limits.insert(pc, ElementRange { len, advancing: Some((base, progress)) });
            }
            // If every ordinary use of an induction variable already
            // addresses a rebased view, only its snapshots and outgoing
            // edges need its numeric value. Retain the immutable seed
            // and recover the pre- or post-increment form at those exits.
            if !block.nodes.iter().all(|n| matches!(n.op, Op::Bytecode)
                && n.site.insn.op != Instanceof && n.effects & !WRITE_ELEMENT == 0) { return; }
            for (index, pc) in steps {
                if !av.bounded.contains(&pc) { continue; }
                let Some(step) = block.nodes.iter().find(|n| n.site.pc == pc) else { continue };
                let ids = [index, step.result, step.second];
                if !block.nodes.iter().all(|n| {
                    let i = n.site.insn;
                    if n.site.pc == pc || i.op == Mov { return true; }
                    let Some((reads, _)) = verify::effects(&i) else { return false };
                    let key = match i.op {
                        GetElem if i.c != i.b => Some(i.c),
                        SetElem if i.b != i.a && i.b != i.c => Some(i.b),
                        _ => None,
                    };
                    regs(reads).all(|r| !ids.contains(&n.inputs[r])
                        || key == Some(r as u32) && av.limits.get(&n.site.pc).is_some_and(|v| v.advancing.is_some()))
                }) { continue; }
                let advanced = if step.second != 0 { step.second } else { step.result };
                for id in ids.into_iter().filter(|&id| id != 0) {
                    self.indices.insert(id, IndexValue { start: self.values[index], progress, advanced: id == advanced });
                }
            }
        }
    }

    /// The tag and payload are parts of one masked ordinary cell.
    /// No call, write or shared storage can intervene between loads.
    fn read_dense_number(b: &mut Builder<'_>, at: VReg, offset: usize, word: bool, fail: u32) -> VReg {
        const _: () = assert!(TAG_FULL == 0xffff_0000_0000_0000 && TAG_INT32 & !TAG_FULL == 0);
        let tag = b.load(at, offset + if cfg!(target_endian = "little") { 6 } else { 0 }, 2);
        if word {
            let yes = b.cmpi(Cond::Eq, tag, TAG_INT32 >> 48);
            b.guard(yes, fail);
            let out = b.f.vreg(Cls::I);
            let low = offset + if cfg!(target_endian = "little") { 0 } else { 4 };
            b.emit(Inst::Load(Mem::Int(4, true), out, at, low as i32));
            return out;
        }
        let double = b.cmpi(Cond::Lt, tag, TAG_INT32 >> 48);
        let (direct, tagged, done) = (b.f.block(), b.f.block(), b.f.block());
        let out = b.f.vreg(Cls::F64);
        b.term(Term::Branch(double, direct, tagged));
        b.bb = direct;
        b.emit(Inst::Load(Mem::F64, out, at, offset as i32));
        b.jump(done);
        b.bb = tagged;
        let bits = b.load(at, offset, 8);
        let int = b.unbox_number(bits, true, fail).double(b);
        b.mov(out, int);
        b.jump(done);
        b.bb = done;
        out
    }

    fn element(&self, b: &mut Builder<'_>, av: &mut Available, n: &Node, fail: u32) -> Option<()> {
        let Insn { op, a, b: src, c } = n.site.insn;
        let write = op == Opcode::SetElem;
        let object = n.inputs[if write { a } else { src } as usize];
        let view = self.view(b, object, av, write, fail)?;
        // A second load or update through this exact view can reuse the
        // masked address and presence check. Any intervening write through
        // an alias ends this proof, even if its SSA name differs.
        let key = if op != Opcode::GetPropIC {
            let index = n.inputs[if write { src } else { c } as usize];
            let index = av.prior.get(&index).copied().unwrap_or(index);
            Some((view.base.0, index))
        } else { None };
        let prior = key.and_then(|k| av.elements.get(&k)).copied();
        if write {
            av.elements.clear();
        } else if let Some(cell) = prior.filter(|_| view.kind != DenseView::ORDINARY) {
            // Fixed, unshared buffers cannot change between two reads.
            // Overlapping byte ranges are invalidated on every store.
            b.mov(self.values[n.result], cell.value);
            return Some(());
        }
        let shift = view.shift();
        let at = if let Some(cell) = prior { cell.address } else {
            let limit = av.limits.get(&n.site.pc);
            let (base, idx) = if let Some(pair) = limit.and_then(|r| r.advancing) { pair } else {
                let idx = if op == Opcode::GetPropIC {
                    b.blinded(self.code.ic_atoms[c as usize].as_index()?.into())
                } else {
                    let index = n.inputs[if write { src } else { c } as usize];
                    let index = av.prior.get(&index).copied().unwrap_or(index);
                    self.number(b, index, true, fail).word()
                };
                (view.base, idx)
            };
            let len = limit.map_or(view.len, |r| r.len);
            // Equal SSA inputs share a mask. Apply it separately to
            // each full displacement (base and index) even under a
            // proven trip count.
            let (outside, mask) = *av.masks.entry((idx.0, len.0)).or_insert_with(|| {
                let outside = b.cmp(Cond::Ge, false, idx, len);
                let mask = if limit.is_some() {
                    index_mask(b, idx, len, limit.is_some_and(|r| r.advancing.is_some()))
                } else { b.imm(IOp::Sub, outside, 1) };
                (outside, mask)
            });
            let offset = *av.offsets.entry((idx.0, shift)).or_insert_with(|| b.imm(IOp::Shl, idx, shift));
            let delta = b.alu(IOp::Add, U64, base, offset);
            let safe = b.alu(IOp::And, U64, delta, mask);
            if limit.is_none() {
                let ok = b.f.block();
                b.term(Term::Branch(outside, fail, ok));
                b.bb = ok;
            }
            b.alu(IOp::Add, U64, b.ctx, safe)
        };
        // Apply the shared sink displacement at the memory operation.
        // An out-of-range index addresses exactly the sink in this Ctx.
        let disp = offset_of!(Ctx, sink);
        let v = match view.kind {
            DenseView::ORDINARY => {
                let word = !write && self.ir.types[n.result] == Ty::Int;
                let old = prior.map(|cell| cell.value)
                    .or_else(|| (!write || !view.packed).then(|| b.load(at, disp, 8)));
                let double = !write && self.ir.types[n.result] == Ty::Double;
                if !view.packed && prior.is_none() && !word && !double {
                    b.guard_present(old?, fail);
                }
                if write {
                    let source = n.inputs[c as usize];
                    let val = self.boxed(b, source);
                    if !matches!(self.ir.types[source], Ty::Bool | Ty::Int | Ty::Double) {
                        b.guard_present(val, fail);
                    }
                    b.store(at, disp, 8, val);
                    return Some(());
                }
                let bits = old?;
                let mut checked = prior.and_then(|cell| cell.word);
                let value = if prior.is_none() && (word || double) {
                    let value = Self::read_dense_number(b, at, disp, word, fail);
                    if word { checked = Some(value); }
                    value
                } else if word {
                    *checked.get_or_insert_with(|| b.unbox_number(bits, true, fail).word())
                } else if double {
                    b.unbox_number(bits, false, fail).double(b)
                } else { bits };
                if let Some(key) = key {
                    av.elements.insert(key, Element { address: at, value: bits, word: checked });
                }
                value
            }
            DenseView::FLOAT32 | DenseView::FLOAT64 => {
                let double = view.kind == DenseView::FLOAT64;
                let mem = if double { Mem::F64 } else { Mem::F32 };
                if write {
                    let val = self.number(b, n.inputs[c as usize], false, fail).double(b);
                    let (_, bits) = b.canonical_bits(val);
                    if double {
                        b.store(at, disp, 8, bits);
                    } else {
                        let f = b.conv(Conv::BitsToF(true), Cls::F64, bits);
                        let single = b.conv(Conv::F64ToF32, Cls::F32, f);
                        b.emit(Inst::Store(mem, at, disp as i32, single));
                    }
                    return Some(());
                }
                let v = b.f.vreg(if double { Cls::F64 } else { Cls::F32 });
                b.emit(Inst::Load(mem, v, at, disp as i32));
                if double { v } else { b.conv(Conv::F32ToF64, Cls::F64, v) }
            }
            _ => {
                let width = 1 << shift;
                if write {
                    let val = self.number(b, n.inputs[c as usize], true, fail).word();
                    b.store(at, disp, width, val);
                    return Some(());
                }
                let v = b.load(at, disp, width);
                if width == 4 { b.conv(Conv::IntToInt(I32), Cls::I, v) } else { v }
            }
        };
        if let Some(key) = key.filter(|_| view.kind != DenseView::ORDINARY) {
            av.elements.insert(key, Element { address: at, value: v, word: None });
        }
        b.mov(self.values[n.result], v);
        Some(())
    }

    fn intrinsic(&self, b: &mut Builder<'_>, av: &mut Available, n: &Node, f: Intrinsic, slot: usize, exits: Exits) -> Option<VReg> {
        let Exits { fail, poll } = exits;
        use Intrinsic::*;
        let window = n.site.insn.b as usize;
        let callee = self.boxed(b, n.inputs[window]);
        self.guard_equal(b, callee, slot, fail);
        self.realm(b, av, fail);
        if let AddMasked { shape, field, mask } = f {
            let obj = self.shape(b, av, n.inputs[window + 1], shape, false, fail);
            let (base, offset) = self.slot(b, obj, field);
            let value = b.load(base, offset, 8);
            let x = b.unbox_number(value, true, fail).word();
            let y = self.number(b, n.inputs[window + 2], true, fail).word();
            b.guard_frame_room(1, fail);
            let fuel = self.entry_fuel(b, poll, 1);
            b.debit(fuel, 1);
            let sum = b.alu(IOp::Add, I32, x, y);
            let mask = b.blinded(mask as i64 as u64);
            return Some(b.alu(IOp::And, U64, sum, mask));
        }
        // As in the interpreter's call_in_place, native intrinsics do
        // not enter a JavaScript frame and do not charge a JS entry.
        if matches!(f, Push | Pop | StringMethod) {
            let this = self.boxed(b, n.inputs[window + 1]);
            if f == StringMethod {
                let tag = b.tag(this);
                let string = b.cmpi(Cond::Eq, tag, TAG_STR);
                b.guard(string, fail);
            }
            let arg = if f.argc() == 0 { b.int(JsValue::UNDEFINED.bits()) } else {
                let arg = self.boxed(b, n.inputs[window + 2]);
                let present = b.cmpi(Cond::Ne, arg, JsValue::HOLE.bits());
                b.guard(present, fail);
                arg
            };
            // InPlace checks the receiver before a mutation. Keep the
            // exact boxed result, including a push length beyond int32.
            let argc = b.int(f.argc().into());
            let result = b.fast_host(FastHost::InPlace, vec![callee, this, arg, argc]);
            let hit = b.cmpi(Cond::Ne, result, JsValue::HOLE.bits());
            b.guard(hit, fail);
            return Some(result);
        }
        let guarded = b.field(offset_of!(Ctx, index_guards), 4);
        b.guard_cmpi(Cond::Eq, guarded, 0, fail);
        let x = n.inputs[window + 2];
        if self.ir.types[n.result] == Ty::Int {
            let x = self.number(b, x, true, fail).word();
            if matches!(f, Unary(FUn::Abs)) {
                let zero = b.int(0);
                b.guard_cmpi(Cond::Ne, x, i32::MIN as u64, fail);
                let neg = b.alu(IOp::Sub, I64, zero, x);
                let negative = b.cmp(Cond::Lt, true, x, zero);
                return Some(b.select(negative, neg, x));
            }
            if matches!(f, Min | Max) {
                let y = self.number(b, n.inputs[window + 3], true, fail).word();
                let first = b.cmp(if f == Min { Cond::Lt } else { Cond::Gt }, true, x, y);
                return Some(b.select(first, x, y));
            }
            if f == Imul {
                let y = self.number(b, n.inputs[window + 3], true, fail).word();
                return Some(b.alu(IOp::Mul, I32, x, y));
            }
            if f != Clz { return None; }
            let x = b.conv(Conv::IntToInt(U32), Cls::I, x);
            let count = b.f.vreg(Cls::I);
            b.emit(Inst::IBit(BitOp::Clz, count, x));
            return Some(b.imm(IOp::Sub, count, 32));
        }
        let x = self.number(b, x, false, fail).double(b);
        Some(match f {
            Sin | Cos => {
                let op = if f == Sin { FastHost::Sin } else { FastHost::Cos };
                let result = b.f.vreg(Cls::F64);
                b.emit(Inst::Call(Callee::Host(op.sym()), vec![b.ctx, x], vec![result]));
                b.check_panic();
                result
            }
            Unary(op) => {
                let result = b.f.vreg(Cls::F64);
                b.emit(Inst::FUnary(op, true, result, x));
                result
            }
            Fround => {
                let single = b.conv(Conv::F64ToF32, Cls::F32, x);
                b.conv(Conv::F32ToF64, Cls::F64, single)
            }
            Min | Max => {
                let y = self.number(b, n.inputs[window + 3], false, fail).double(b);
                let x_ok = b.fcmp(Cond::Eq, x, x);
                let y_ok = b.fcmp(Cond::Eq, y, y);
                let ordered = b.alu(IOp::And, U64, x_ok, y_ok);
                let first = b.fcmp(if f == Min { Cond::Lt } else { Cond::Gt }, x, y);
                let equal = b.fcmp(Cond::Eq, x, y);
                let a = b.conv(Conv::FToBits(true), Cls::I, x);
                let z = b.conv(Conv::FToBits(true), Cls::I, y);
                // Only opposite zeroes compare equal with different bits.
                let tie = b.alu(if f == Min { IOp::Or } else { IOp::And }, U64, a, z);
                let best = b.select(first, a, z);
                let best = b.select(equal, tie, best);
                let nan = b.int(CANON_NAN);
                let bits = b.select(ordered, best, nan);
                b.conv(Conv::BitsToF(true), Cls::F64, bits)
            }
            _ => unreachable!(),
        })
    }

    fn arithmetic(&self, b: &mut Builder<'_>, n: &Node, av: &mut Available, fail: u32) -> Option<VReg> {
        use Opcode::*;
        let Insn { op, b: src, c, .. } = n.site.insn;
        let word = self.ir.types[n.result] == Ty::Int;
        let bounded = av.bounded.contains(&n.site.pc);
        let mut constant = |b: &mut Builder<'_>, k: JsValue| {
            let Some((preheader, values)) = &mut av.literals else { return b.loop_constant(k) };
            *values.entry(k.bits()).or_insert_with(|| {
                let body = std::mem::replace(&mut b.bb, *preheader);
                let value = b.loop_constant(k);
                b.bb = body;
                value
            })
        };
        let operand = |b: &mut Builder<'_>, id| {
            // Bitwise consumers truncate a double, unlike guarded integer
            // arithmetic. Preserve modulo 2^32 even for very large doubles.
            if matches!(op, BitImm | BitAnd | BitOr | BitXor | Shl | Shr | UShr | BitAndK)
                && self.ir.types[id] == Ty::Double
            {
                let v = self.values[id];
                let bits = b.conv(Conv::FToBits(true), Cls::I, v);
                let abs = b.imm(IOp::And, bits, i64::MAX as u64);
                b.guard_cmpi(Cond::Lt, abs, (9223372036854775808.0f64).to_bits(), fail);
                let whole = b.conv(Conv::FToInt(true, I64), Cls::I, v);
                Value::Word(b.conv(Conv::IntToInt(I32), Cls::I, whole))
            } else {
                self.number(b, id, word, fail)
            }
        };
        let left = operand(b, n.inputs[src as usize]);
        let (op, x, y) = match op {
            // These fixed operands are part of the opcode. Script
            // immediates still pass through the blinded literal path.
            IncDec => (if c & 1 == 0 { Add } else { Sub }, left, Value::Word(b.int(1))),
            Neg => (Neg, Value::Word(b.int(0)), left),
            _ => match arithmetic_constant(self.code, op, c) {
                Some((op, k)) => {
                    if !k.is_number() || (word && !k.is_int()) { return None; }
                    let count = constant(b, k);
                    // A BitImm shift carries a verified five-bit count. Keep
                    // it blinded, but omit a second mask after recovering it.
                    match op {
                        Shl => return Some(b.alu(IOp::Shl, I32, left.word(), count.word())),
                        // Arithmetic right shift preserves sign extension.
                        Shr => return Some(b.alu(IOp::Shr, I64, left.word(), count.word())),
                        UShr if k.as_int() != Some(0) => {
                            let x = b.conv(Conv::IntToInt(U32), Cls::I, left.word());
                            return Some(b.alu(IOp::Shr, U32, x, count.word()));
                        }
                        _ => (op, left, count),
                    }
                }
                None => (op, left, operand(b, n.inputs[c as usize])),
            },
        };
        if n.low_word {
            let alu = match op { Add => IOp::Add, Mul => IOp::Mul, _ => IOp::Sub };
            return Some(b.alu(alu, I32, x.word(), y.word()));
        }
        if word && self.frame.is_none() && b.mask_after(n.site).is_some() {
            let alu = if op == Sub { IOp::Sub } else { IOp::Add };
            return Some(b.alu(alu, I32, x.word(), y.word()));
        }
        let v = if bounded {
            debug_assert!(word && matches!(op, Add | Mul));
            let alu = if op == Mul { IOp::Mul } else { IOp::Add };
            Value::Word(b.alu(alu, I64, x.word(), y.word()))
        } else { b.loop_binary(op, x, y, word, fail) };
        let value = if word { v.word() } else { v.double(b) };
        if n.second != 0 {
            b.mov(self.values[n.second], value);
            Some(if word { left.word() } else { left.double(b) })
        } else { Some(value) }
    }

    fn compare(&self, b: &mut Builder<'_>, n: &Node, fail: u32) -> VReg {
        use Opcode::*;
        let Insn { op, a, b: src, c } = n.site.insn;
        let cond = comparison_condition(op);
        let (l, r) = if n.result == 0 { (a, src) } else { (src, c) };
        let left_null = self.code.const_reg(l).is_some_and(JsValue::is_nullish);
        let right_null = self.code.const_reg(r).is_some_and(JsValue::is_nullish);
        let [l, r] = [l, r].map(|r| n.inputs[r as usize]);
        if matches!(op, Eq | Neq | JmpFalseEq | JmpFalseNeq)
            && ![l, r].into_iter().all(|id| matches!(self.ir.types[id], Ty::Int | Ty::Double))
        {
            if left_null || right_null {
                let id = if left_null { r } else { l };
                let v = self.boxed(b, id);
                let tag = b.tag(v);
                let object = b.cmpi(Cond::Eq, tag, TAG_OBJ);
                let done = b.f.block();
                b.guard(object, done);
                b.object_truthy(v, fail);
                b.jump(done);
                b.bb = done;
                let nullish = b.nullish(v);
                return b.cmpi(cond, nullish, 1);
            }
            let (x, y) = (self.boxed(b, l), self.boxed(b, r));
            // Same-tag integers and objects need neither coercion nor
            // content comparison. Keep mixed operands on the general path.
            let (other, done) = (b.f.block(), b.f.block());
            let tag = b.tag(x);
            let rhs = b.tag(y);
            b.guard_cmp(Cond::Eq, false, tag, rhs, other);
            let int = b.cmpi(Cond::Eq, tag, TAG_INT32);
            let obj = b.cmpi(Cond::Eq, tag, TAG_OBJ);
            let simple = b.alu(IOp::Or, U64, int, obj);
            b.guard(simple, other);
            let equal = b.cmp(Cond::Eq, false, x, y);
            b.jump(done);
            b.bb = other;
            let value = b.fast_host(FastHost::LooseEquals, vec![x, y]);
            b.mov(equal, value);
            b.guard_cmpi(Cond::Lt, equal, 2, fail);
            b.jump(done);
            b.bb = done;
            return b.cmpi(cond, equal, 1);
        }
        // A guarded boolean, like a nullish constant, has unique boxed bits.
        if (left_null || right_null || self.ir.types[l] == Ty::Bool || self.ir.types[r] == Ty::Bool)
            && matches!(op, StrictEq | StrictNeq | JmpFalseStrictEq | JmpFalseStrictNeq)
        {
            let (x, y) = (self.boxed(b, l), self.boxed(b, r));
            return b.cmp(cond, false, x, y);
        }
        if matches!(op, StrictEq | StrictNeq | JmpFalseStrictEq | JmpFalseStrictNeq)
            && ![l, r].into_iter().all(|id| matches!(self.ir.types[id], Ty::Int | Ty::Double))
        {
            let (x, y) = (self.boxed(b, l), self.boxed(b, r));
            return b.strict_compare(cond, x, y);
        }
        let word = self.ir.types[l] == Ty::Int && self.ir.types[r] == Ty::Int;
        let x = self.number(b, l, word, fail);
        let y = self.number(b, r, word, fail);
        if word { b.cmp(cond, true, x.word(), y.word()) }
        else {
            let (x, y) = (x.double(b), y.double(b));
            b.fcmp(cond, x, y)
        }
    }

    fn truthy(&self, b: &mut Builder<'_>, id: Id) -> VReg {
        match self.ir.types[id] {
            Ty::Bool => self.values[id],
            Ty::Int => b.cmpi(Cond::Ne, self.values[id], 0),
            Ty::Double => {
                // Both zeros and all NaNs lie outside (0, +Infinity].
                let bits = b.conv(Conv::FToBits(true), Cls::I, self.values[id]);
                let magnitude = b.imm(IOp::And, bits, i64::MAX as u64);
                let offset = b.imm(IOp::Sub, magnitude, 1);
                b.cmpi(Cond::Lt, offset, f64::INFINITY.to_bits())
            }
            _ => {
                let bits = self.boxed(b, id);
                b.fast_host(FastHost::Truthy, vec![bits])
            }
        }
    }

    fn binding(&self, b: &mut Builder<'_>, n: &Node, fail: u32) -> VReg {
        let Insn { op, b: src, .. } = n.site.insn;
        let v = if op == Opcode::GetGlobalIC {
            // Collection and new globals invalidate the row even if the
            // binding still holds the same value. Refill it without a VM exit.
            let (miss, done) = (b.f.block(), b.f.block());
            let v = b.f.vreg(Cls::I);
            if let Some((epoch, slot)) = self.spec.hints[src as usize].binding {
                // A realm switch or a change to the binding invalidates
                // the epoch. Ordinary writes keep the slot and must be
                // observed through the live window on every read.
                let current = b.field(offset_of!(Ctx, global_epoch), 8);
                let expected = b.load(self.data, epoch * 8, 8);
                let live = b.cmp(Cond::Eq, false, current, expected);
                let base = offset_of!(Ctx, globals);
                let data = b.field(base + offset_of!(JitGlobalSlots, data), 8);
                let len = b.field(base + offset_of!(JitGlobalSlots, len), 4);
                let inside = b.cmpi(Cond::Gt, len, slot.into());
                let valid = b.alu(IOp::And, U64, live, inside);
                // Keep both the base and the constant offset behind
                // the speculation mask, even after a binding goes stale.
                let zero = b.int(0);
                let mask = b.alu(IOp::Sub, U64, zero, valid);
                let sink = b.imm(IOp::Add, b.ctx, offset_of!(Ctx, sink) as u64);
                let base = b.alu(IOp::Sub, U64, data, sink);
                let delta = b.imm(IOp::Add, base, u64::from(slot) * 8);
                let safe = b.alu(IOp::And, U64, delta, mask);
                let at = b.alu(IOp::Add, U64, sink, safe);
                b.guard(valid, miss);
                let value = b.load(at, 0, 8);
                b.mov(v, value);
            } else if self.frame.as_ref().is_none_or(|f| f.rows) {
                let value = b.global_value(src, miss);
                b.mov(v, value);
            } else {
                b.jump(miss);
                b.bb = b.f.block();
            }
            b.jump(done);
            b.bb = miss;
            let ic = b.int(src.into());
            let loaded = if let Some(frame) = &self.frame {
                b.fast_host(FastHost::InlineGlobal, vec![frame.func, ic])
            } else {
                b.fast_host(FastHost::GetGlobal, vec![ic])
            };
            b.mov(v, loaded);
            b.jump(done);
            b.bb = done;
            v
        } else if let Some(value) = self.frame.as_ref().and_then(|f| f.capture) {
            value
        } else {
            let at = b.captured(src, false);
            b.load(at, 0, 8)
        };
        // Numeric and boolean conversions reject holes at the same
        // snapshot. An object or array hint alone proves no such thing.
        let ty = self.ir.types[n.result];
        if !matches!(ty, Ty::Int | Ty::Double | Ty::Bool) {
            b.guard_present(v, fail);
        }
        self.convert(b, v, Ty::Any, ty, fail)
    }

    /// Before entering a bounded subtree, leave at the unpaid call if
    /// any path could reach a poll. Debit only entries actually taken.
    fn entry_fuel(&self, b: &mut Builder<'_>, poll: u32, entries: u64) -> VReg {
        let fuel = b.field(offset_of!(Ctx, ops_left), 8);
        if !self.frame.as_ref().is_some_and(|f| f.prechecked) {
            b.check_entries(fuel, entries, poll);
        }
        fuel
    }

    fn inline(&self, b: &mut Builder<'_>, available: &mut Available, n: &Node, index: usize, exits: Exits) -> Option<()> {
        let Exits { fail, poll } = exits;
        use inline::Arm;
        let call = &self.spec.calls[index];
        let window = n.site.insn.b as usize;
        let callee = self.boxed(b, n.inputs[window]);
        let receiver = self.boxed(b, n.inputs[window + 1]);
        self.realm(b, available, fail);
        let done = b.f.block();
        let capture = call.factory.as_ref().map(|_| callee);
        let unique = call.arms.len() == 1 && !call.fallback();
        let checked = available.checked_method.take();
        let fallback = call.fallback().then(|| b.f.block());
        let retry = fallback.filter(|_| call.recursive);
        for (i, arm) in call.arms.iter().enumerate() {
            let miss = if i + 1 == call.arms.len() { fallback.unwrap_or(fail) } else { b.f.block() };
            let at = arm.offset;
            let body = &self.ir.bodies[index][i];
            let code = self.vm.heap.func(body.func);
            let ir = &body.ir;
            let func = b.load(self.data, (at + Arm::FUNC) * 8, 8);
            let environment = if capture.is_some() {
                b.closure
            } else if arm.by_func {
                let ptr = b.fast_host(FastHost::ClosureEnvironment, vec![callee, func]);
                b.guard_cmpi(Cond::Ne, ptr, 0, miss);
                ptr
            } else {
                if checked != Some((n.inputs[window], at + Arm::CLOSURE)) {
                    self.guard_equal(b, callee, at + Arm::CLOSURE, miss);
                }
                callee
            };
            let original = available.receivers.get(&n.inputs[window + 1]).copied();
            let this = if code.strict() || code.is_arrow() || matches!(original, Some((_, true))) {
                receiver
            } else if original.is_some() {
                let tag = b.tag(receiver);
                let object = b.cmpi(Cond::Eq, tag, TAG_OBJ);
                b.guard(object, fail);
                receiver
            } else {
                let tag = b.tag(receiver);
                let object = b.cmpi(Cond::Eq, tag, TAG_OBJ);
                let nullish = b.nullish(receiver);
                let plain = b.alu(IOp::Or, U64, object, nullish);
                b.guard(plain, fail);
                let global = b.field(offset_of!(Ctx, global_this), 8);
                b.select(nullish, global, receiver)
            };
            // A pure leaf can exit at the original call without publishing
            // a virtual child frame. Check for a poll on entry, then charge
            // only once the last speculative guard has passed.
            let mut unpaid = None;
            // The producer can still publish its frame before construction
            // and pay just its own entry. Only the subsequent observers
            // must replay the producer to reconstruct a virtual object.
            let observing = !available.virtual_receivers.is_empty();
            let deferred = match available.pending.as_mut() {
                None => None,
                Some(pending) if !observing || n.effects != 0 && pending.last != n.site.pc => Some(Deferred::Producer),
                Some(_) if n.effects == 0 => Some(Deferred::Observer),
                Some(pending) => {
                    if pending.last != n.site.pc || body.returned_allocation(&arm.spec).is_none() { return None; }
                    // The last constructor rechecks the combined debit
                    // after any pool refill, before publishing its result.
                    let (_, entries) = pending.fuel.take()?;
                    Some(Deferred::Publish { entries, poll: pending.poll })
                }
            };
            let mut retry = retry.or(capture.map(|_| fail)).or(observing.then_some(fail));
            let mut prechecked = false;
            let mut allocation_poll = None;
            if retry.is_none() && body.returned_allocation(&arm.spec).is_some() {
                allocation_poll = Some(poll);
            } else if retry.is_none() {
                let entries = body.entries(CHANGE_LENGTH | SAFEPOINT);
                let fuel = self.entry_fuel(b, poll, entries.unwrap_or(1));
                if call.effects == 0 && entries == Some(1) {
                    retry = Some(fail);
                    unpaid = Some(fuel);
                } else {
                    b.debit(fuel, 1);
                    prechecked = entries.is_some();
                }
            }
            let frame = VirtualFrame { parent: self, call: n, callee, this, func, rows: arm.has_rows, done,
                retry, unpaid, allocation_poll, capture, prechecked, deferred };
            let data = b.imm(IOp::Add, self.data, ((at + Arm::DATA) * 8) as u64);
            let values = ir.types.iter().map(|t| b.f.vreg(t.class())).collect();
            let entry = ir.blocks.iter().map(|_| b.f.block()).collect();
            let child = Lower {
                ir, spec: &arm.spec, code, flow: &body.flow, frame: Some(frame), vm: self.vm,
                values, indices: BTreeMap::new(), fuel: None, data, entry, body: Vec::new(), resume: self.resume,
            };
            let saved = (b.consts, b.ics, b.closure);
            b.consts = b.load(self.data, (at + Arm::CONSTANTS) * 8, 8);
            b.ics = b.load(self.data, (at + Arm::ROWS) * 8, 8);
            b.closure = environment;
            for &(id, k) in &ir.constants {
                let v = child.literal(b, id, k);
                b.mov(child.values[id], v);
            }
            // Only a method receiver is known to be unchanged by sloppy
            // this conversion. A plain call can substitute the global.
            let mut aliases = Vec::new();
            if observing && !matches!(deferred, Some(Deferred::Producer)) {
                let args = &n.inputs[call.base..call.base + n.site.insn.c as usize];
                if !available.virtual_receivers.keys().any(|&id| original == Some((id, true)) || args.contains(&id)) {
                    return None;
                }
            }
            if let Some((id, _)) = original.filter(|_| !code.is_arrow()) {
                aliases.push((id, 0));
            }
            for phi in &ir.block(0).phis {
                let value = if phi.reg < usize::from(code.param_count) && phi.reg < n.site.insn.c as usize {
                    let arg = n.inputs[call.base + phi.reg];
                    aliases.push((arg, phi.id));
                    self.convert(b, self.values[arg], self.ir.types[arg], ir.types[phi.id], fail)
                } else { b.int(JsValue::UNDEFINED.bits()) };
                b.mov(child.values[phi.id], value);
            }
            b.jump(child.entry[0]);
            let mut exits = Vec::with_capacity(ir.blocks.len());
            for (j, block) in ir.blocks.iter().enumerate() {
                b.bb = child.entry[j];
                let mut av = Available::incoming(block, &exits);
                if j == 0 {
                    av.epoch = available.epoch;
                    av.realm = available.realm;
                    for &(from, to) in &aliases { av.copy_fields(available, from, to); }
                }
                child.nodes(b, block, &mut av)?;
                exits.push(av);
            }
            // Only one successful edge may supply facts to the caller.
            // A guard exit instead reconstructs the original frames.
            if unique {
                available.kill(n);
                if let Some(exit) = ir.single_return() {
                    let av = &exits[exit];
                    let ret = ir.blocks[exit].nodes.last()?;
                    if ret.site.insn.op == Opcode::Ret {
                        let source = ret.inputs[ret.site.insn.a as usize];
                        available.copy_fields(av, source, n.result);
                        if let Some(&header) = av.virtual_receivers.get(&source) {
                            available.virtual_receivers.insert(n.result, header);
                        }
                    }
                    for &(to, from) in &aliases { available.copy_fields(av, from, to); }
                    available.epoch = av.epoch;
                } else if body.entries(BARRIER).is_some() {
                    // The common prefix dominates every ordinary return.
                    // A read-only body cannot invalidate these copies.
                    for &(to, from) in &aliases { available.copy_fields(&exits[0], from, to); }
                    available.epoch = exits[0].epoch;
                }
            }
            (b.consts, b.ics, b.closure) = saved;
            b.bb = miss;
        }
        if !unique { available.kill(n); }
        if let Some(slow) = fallback {
            b.bb = slow;
            self.spill(b, n.site.pc, &n.inputs, false);
            b.call(n.site, false);
        }
        b.bb = done;
        Some(())
    }

    fn check_constructor(&self, b: &mut Builder<'_>, av: &mut Available, id: Id, init: spec::Init, fail: u32) {
        use spec::Init;
        let slot = init.slot;
        // Different call sites may share a plan. The live callee still
        // needs its own identity check until proved by the same SSA name.
        if let Some(&known) = av.constructors.get(&slot) {
            if known != id {
                let target = self.boxed(b, id);
                self.guard_equal(b, target, slot, fail);
            }
            return;
        }
        let target = self.boxed(b, id);
        self.guard_equal(b, target, slot, fail);
        self.realm(b, av, fail);
        self.proto(b, av, fail);
        let proto = b.fast_host(FastHost::ConstructorProto, vec![target]);
        self.guard_equal(b, proto, slot + 1, fail);
        if init.forward {
            let operand = b.load(self.data, (slot + Init::METHOD_SLOT) * 8, 8);
            let method = b.load(self.data, (slot + Init::METHOD) * 8, 8);
            let header = b.load(self.data, (slot + Init::METHOD_HEADER) * 8, 8);
            let apply = b.load(self.data, (slot + Init::APPLY_SLOT) * 8, 8);
            let apply = b.fast_host(FastHost::ForwardApply, vec![operand, method, header, apply]);
            self.guard_equal(b, apply, slot + Init::APPLY, fail);
        }
        av.constructors.insert(slot, id);
    }

    fn constructor_fuel(&self, b: &mut Builder<'_>, entries: u64, mut depth: u64, poll: u32) -> VReg {
        let mut frame = self.frame.as_ref();
        while let Some(f) = frame {
            depth += 1;
            frame = f.parent.frame.as_ref();
        }
        let caller = b.field(offset_of!(Ctx, frame), 8);
        let frame = b.imm(IOp::Add, caller, depth * FRAME as u64);
        let end = b.field(offset_of!(Ctx, frames_end), 8);
        let fits = b.cmp(Cond::Lt, false, frame, end);
        b.guard(fits, poll);
        let fuel = b.field(offset_of!(Ctx, ops_left), 8);
        b.check_entries(fuel, entries, poll);
        fuel
    }

    // Numeric x || 0 changes -0 and NaN to positive zero.
    fn defaults_to_zero(&self, b: &mut Builder<'_>, arg: Id, value: VReg, fail: u32) -> VReg {
        if self.ir.types[arg] != Ty::Double {
            let numeric = b.cmpi(Cond::Lt, value, TAG_SPECIAL);
            b.guard(numeric, fail);
        }
        let nan = b.cmpi(Cond::Eq, value, CANON_NAN);
        let neg = b.cmpi(Cond::Eq, value, (-0.0f64).to_bits());
        b.alu(IOp::Or, U64, nan, neg)
    }

    fn allocate(&self, b: &mut Builder<'_>, av: &mut Available, n: &Node,
        init: spec::Init, field: Option<u8>, replacements: Option<&[Id]>, exits: Exits) -> VReg
    {
        let fail = exits.fail;
        let window = n.site.insn.b as usize;
        self.check_constructor(b, av, n.inputs[window], init, fail);
        let outer = self.frame.as_ref().and_then(|f| f.allocation_poll);
        let deferred = self.frame.as_ref().and_then(|f| f.deferred);
        let (entries, poll) = match deferred {
            Some(Deferred::Publish { entries, poll }) => (entries, poll),
            _ => (init.entries() + u64::from(outer.is_some()), outer.unwrap_or(exits.poll)),
        };
        if let Some(slot) = field {
            let arg = n.inputs[window + 2 + usize::from(slot)];
            let mut value = self.values[arg];
            if init.zero_default && self.ir.types[arg] != Ty::Int {
                value = self.boxed(b, arg);
                let replace = self.defaults_to_zero(b, arg, value, fail);
                let zero = b.int(JsValue::ZERO.bits());
                value = b.select(replace, zero, value);
            } else if matches!(self.ir.types[arg], Ty::Any | Ty::Object | Ty::Array(..)) {
                let present = b.cmpi(Cond::Ne, value, JsValue::HOLE.bits());
                b.guard(present, fail);
            }
            let fuel = self.constructor_fuel(b, entries, init.entries(), poll);
            b.debit(fuel, entries);
            return value;
        }
        let count = n.site.insn.c as usize;
        let mut values = [VReg(0); INLINE_SLOTS];
        for (i, dst) in values[..count].iter_mut().enumerate() {
            if let Some(fields) = replacements {
                *dst = self.boxed(b, fields[i]);
                continue;
            }
            let arg = n.inputs[window + 2 + i];
            let mut value = self.boxed(b, arg);
            if init.zero_default && self.ir.types[arg] != Ty::Int {
                let replace = self.defaults_to_zero(b, arg, value, fail);
                let zero = b.int(JsValue::ZERO.bits());
                value = b.select(replace, zero, value);
            }
            *dst = value;
        }
        let header = b.load(self.data, (init.slot + spec::Init::HEADER) * 8, 8);
        av.shapes.insert((n.result, self.spec.shape_label(init.slot + spec::Init::HEADER)));
        for (i, &v) in values[..count].iter().enumerate() {
            av.slots.insert((n.result, i as u16), (v, false));
        }
        if av.pending.is_some() || matches!(deferred, Some(Deferred::Producer)) {
            av.virtual_receivers.insert(n.result, header);
            // The SSA name carries its header and field copies. Its
            // placeholder bits cannot be used or reach a VM snapshot.
            return b.int(JsValue::UNDEFINED.bits());
        }
        // A refill can change the poll limit. Check before committing.
        let (at, object) = b.fresh_object(poll);
        let fuel = self.constructor_fuel(b, entries, init.entries(), poll);
        b.initialize_object(at, header, &values[..count]);
        b.debit(fuel, entries);
        object
    }

    fn begin_region(&self, b: &mut Builder<'_>, n: &Node, region: escape::Region) -> escape::Pending {
        // Sequential calls share a depth reservation and a single
        // unpaid poll check. Any guard exit replays them all.
        let escape::Region { last, entries, depth } = region;
        let exits = self.snapshot(b, n.site.pc, Some(&n.inputs), (entries == 0).then_some(runtime::DEOPT));
        let fuel = (entries != 0).then(|| (self.constructor_fuel(b, entries, depth, exits.poll), entries));
        escape::Pending { last, retry: exits.fail, poll: exits.poll, fuel }
    }

    fn finish_region(&self, b: &mut Builder<'_>, av: &mut Available, pc: usize) {
        if let Some(pending) = av.pending.filter(|p| p.last == pc) {
            if let Some((fuel, entries)) = pending.fuel { b.debit(fuel, entries); }
            av.pending = None;
            av.virtual_receivers.clear();
        }
    }

    fn scalar(&self, b: &mut Builder<'_>, av: &mut Available, n: &Node, step: escape::Step) -> Option<()> {
        use escape::Step;
        av.replay = None;
        if let Step::Begin { last, entries, depth, .. } = step {
            av.pending = Some(self.begin_region(b, n, escape::Region { last, entries, depth }));
        }
        let pending = av.pending?;
        if let Some(init) = step.constructor() {
            let window = n.site.insn.b as usize;
            self.check_constructor(b, av, n.inputs[window], init, pending.retry);
            if init.zero_default {
                // Forward the original SSA value only when normalization
                // leaves it unchanged. No argument is modified in place.
                for &arg in &n.inputs[window + 2..window + 2 + n.site.insn.c as usize] {
                    if self.ir.types[arg] == Ty::Int { continue; }
                    let value = self.boxed(b, arg);
                    let changed = self.defaults_to_zero(b, arg, value, pending.retry);
                    let same = b.cmpi(Cond::Eq, changed, 0);
                    b.guard(same, pending.retry);
                }
            }
        }
        if matches!(step, Step::Read { .. })
            && matches!(self.ir.types[n.result], Ty::Any | Ty::Object | Ty::Array(..))
        {
            let present = b.cmpi(Cond::Ne, self.values[n.result], JsValue::HOLE.bits());
            b.guard(present, pending.retry);
        }
        self.finish_region(b, av, n.site.pc);
        Some(())
    }

    fn nodes(&self, b: &mut Builder<'_>, block: &BasicBlock, av: &mut Available) -> Option<()> {
        let mut rest = &block.nodes[..];
        while let Some((n, tail)) = rest.split_first() {
            if let Op::Allocate { init, field: None } = n.op {
                if let Some((end, fields)) = self.ir.initial_writes(self.spec, n, tail, init) {
                    if av.pending.is_some() || self.ir.regions.contains_key(&n.site.pc) { return None; }
                    // Calculate final values before obtaining a fresh
                    // object. Every failed guard replays construction.
                    let exits = self.snapshot(b, n.site.pc, Some(&n.inputs), None);
                    av.replay = None;
                    av.pending = Some(escape::Pending {
                        last: tail[end - 1].site.pc, retry: exits.fail, poll: exits.poll, fuel: None,
                    });
                    for read in &tail[..end] {
                        if read.effects & WRITE_SLOT == 0 && self.node(b, block, read, av)? { return None; }
                    }
                    av.pending = None;
                    av.kill(n);
                    let value = self.allocate(b, av, n, init, None, Some(&fields), exits);
                    b.mov(self.values[n.result], value);
                    rest = &tail[end..];
                    continue;
                }
            }
            if self.node(b, block, n, av)? { return Some(()); }
            rest = tail;
        }
        self.edge(b, block, block.nodes.last()?.site.next);
        Some(())
    }

    fn node(&self, b: &mut Builder<'_>, block: &BasicBlock, n: &Node, av: &mut Available) -> Option<bool> {
        use Opcode::*;
        let site = n.site;
        let Insn { op, a, b: src, c } = site.insn;
        let input = |r: u32| n.inputs[r as usize];
        // An inlined call can use the current facts before its first
        // write. Each child then invalidates aliases at the actual write.
        // Clobber the caller on return, before importing any new facts.
        if !matches!(n.op, Op::Inline(_)) { av.kill(n); }
        if matches!(n.op, Op::ProjectedRead) { return Some(false); }
        // A straight-line throw path can build an arbitrary message. Run
        // the whole block from its original snapshot, before any coercion,
        // so unsupported string arithmetic cannot veto a numeric hot path.
        if site.pc == block.pc && block.nodes.len() > 1
            && matches!(block.nodes.last()?.site.insn.op, Throw | ThrowError)
        {
            let slow = self.exit(b, site.pc, Some(&n.inputs), runtime::RESUME);
            b.jump(slow);
            return Some(true);
        }
        if let Op::Scalar(step) = n.op {
            self.scalar(b, av, n, step)?;
            return Some(false);
        }
        if av.hoisted.contains(&n.result) {
            return Some(false);
        }
        if n.effects == BARRIER {
            if self.frame.is_some() {
                let slow = self.exit(b, site.pc, Some(&n.inputs), runtime::RESUME);
                b.jump(slow);
                return Some(true);
            }
            self.spill(b, site.pc, &n.inputs, false);
            if let Op::Construct { direct } = n.op {
                b.call(site, direct);
            } else {
                b.instruction(site);
            }
            return Some(true);
        }
        match op {
            Mov => return Some(false),
            IncDec | AddI8 if self.indices.contains_key(&n.result) => {
                if n.second != 0 { av.prior.insert(n.result, input(src)); }
                return Some(false);
            }
            Ret | RetUndef => {
                let ty = self.frame.as_ref().map_or(Ty::Any, |f| f.parent.ir.types[f.call.result]);
                let value = if op == RetUndef { b.int(JsValue::UNDEFINED.bits()) }
                    else if ty == Ty::Any { self.boxed(b, input(a)) }
                    else if ty == Ty::Double && self.ir.types[input(a)] == Ty::Int {
                        b.conv(Conv::IntToF(I64, true), Cls::F64, self.values[input(a)])
                    } else { self.values[input(a)] };
                if let Some(frame) = &self.frame {
                    if let Some(fuel) = frame.unpaid {
                        b.debit(fuel, 1);
                    } else if let Some(retry) = frame.retry.filter(|_| frame.deferred.is_none()) {
                        b.charge_entries(if frame.capture.is_some() { 2 } else { 1 }, retry);
                    }
                    b.mov(frame.parent.values[frame.call.result], value);
                    b.jump(frame.done);
                } else {
                    b.ret(value);
                }
                return Some(true);
            }
            Jmp | JmpBack => {
                if op == JmpBack {
                    let poll = self.exit(b, site.pc, Some(&n.inputs), runtime::RESUME);
                    Self::charge(b, av, poll);
                }
                self.edge(b, block, site.target()?);
                return Some(true);
            }
            _ => {}
        }
        // All guards in a pure straight-line region can share the snapshot
        // before its first operation. A failed coercion or accessor guard
        // has not run script. Calls and instanceof can debit fuel even when
        // they write no slots, so neither belongs in a replayable region.
        let replayable = n.effects == 0 && op != Instanceof && matches!(n.op, Op::Bytecode | Op::Property(_));
        if !replayable { av.replay = None; }
        if let Some(&region) = self.ir.regions.get(&site.pc) {
            if av.pending.is_some() || self.frame.is_some() { return None; }
            av.pending = Some(self.begin_region(b, n, region));
        }
        let exits = if let Some(pending) = av.pending {
            Exits::same(pending.retry)
        } else if let Some(retry) = av.factory_retry {
            Exits::same(retry)
        } else if matches!(op, LoadConst | LoadI16 | NewObject | NewArray)
            || (op == LoadSpecial && src as u8 != special::THIS) {
            Exits::same(b.exit)
        } else if replayable {
            Exits::same(*av.replay.get_or_insert_with(|| self.exit(b, site.pc, Some(&n.inputs), runtime::DEOPT)))
        } else {
            let status = match n.op {
                Op::Inline(_) | Op::Allocate { .. } | Op::Factory(_) | Op::Intrinsic(Intrinsic::AddMasked { .. }, _) => None,
                // A cold IC or an accessor needs a synchronized VM step.
                // Cache expiry is independent of the inlined method.
                Op::Property(Property::Live(_) | Property::LiveStore(_)) | Op::Construct { .. } => Some(runtime::RESUME),
                Op::Bytecode if op == SetGlobalIC || op == SetElem && n.effects & CHANGE_LENGTH != 0 => Some(runtime::RESUME),
                _ => Some(runtime::DEOPT),
            };
            self.snapshot(b, site.pc, Some(&n.inputs), status)
        };
        let fail = exits.fail;
        let result = match n.op {
            Op::Bytecode if op == BuildArguments => b.int(JsValue::HOLE.bits()),
            Op::Bytecode if self.flow.reads_arguments(site.insn) => {
                // A previous miss may have exposed a mutable object to
                // a getter. Only the marker still denotes the saved list.
                let receiver = self.boxed(b, input(src));
                let deferred = b.cmpi(Cond::Eq, receiver, JsValue::HOLE.bits());
                b.guard(deferred, fail);
                let frame = b.field(offset_of!(Ctx, frame), 8);
                let key = (op == GetElem).then(|| self.boxed(b, input(c)));
                let value = b.saved_argument(site, frame, key, fail);
                self.convert(b, value, Ty::Any, self.ir.types[n.result], fail)
            }
            Op::Concat => {
                let left = self.boxed(b, input(src));
                let right = if op == AddK { b.load(b.consts, c as usize * 8, 8) } else { self.boxed(b, input(c)) };
                let value = b.fast_host(FastHost::Concat, vec![left, right]);
                let joined = b.cmpi(Cond::Ne, value, JsValue::HOLE.bits());
                b.guard(joined, fail);
                value
            }
            Op::Factory(index) => {
                let factory = self.spec.calls[index].factory.as_ref()?;
                let callee = self.boxed(b, input(src));
                self.guard_equal(b, callee, factory.slot, fail);
                self.realm(b, av, fail);
                let receiver = self.boxed(b, input(src + 1));
                let nullish = b.nullish(receiver);
                b.guard(nullish, fail);
                av.factory_retry = Some(exits.poll);
                self.boxed(b, n.inputs[factory.argument])
            }
            Op::Inline(index) => {
                if av.factory_retry.take().is_some() != self.spec.calls[index].factory.is_some() { return None; }
                self.inline(b, av, n, index, exits)?;
                self.finish_region(b, av, site.pc);
                return Some(false);
            }
            Op::Intrinsic(f, slot) => self.intrinsic(b, av, n, f, slot, exits)?,
            Op::Allocate { init, field } => self.allocate(b, av, n, init, field, None, exits),
            Op::Property(p) => {
                if let Property::Own { shape, slot, .. } = p {
                    let id = n.receiver();
                    if av.virtual_receivers.contains_key(&id) {
                        if !av.shapes.contains(&(id, self.spec.shape_label(shape)))
                            || !av.slots.contains_key(&(id, slot)) { return None; }
                    }
                }
                self.property(b, block, av, n, p, fail);
                self.finish_region(b, av, site.pc);
                return Some(false);
            }
            Op::Construct { .. } => {
                debug_assert_eq!(c, 0);
                let entries = makepad_js::vm::Vm::MAX_INIT_ENTRIES;
                self.constructor_fuel(b, entries, entries, fail);
                let callee = self.boxed(b, input(src));
                let value = b.fast_host(FastHost::EmptyInit, vec![callee]);
                let hit = b.cmpi(Cond::Ne, value, JsValue::HOLE.bits());
                b.guard(hit, fail);
                value
            }
            Op::Runtime | Op::Scalar(_) | Op::ProjectedRead => unreachable!(),
            Op::Bytecode => match op {
                NewArray => {
                    // This host reads a contiguous window in the active
                    // frame. Include constants omitted from SSA snapshots.
                    if self.frame.is_some() { return None; }
                    for r in src..src + c {
                        let value = self.boxed(b, input(r));
                        b.store(b.stack, r as usize * 8, 8, value);
                    }
                    let start = b.int(src.into());
                    let count = b.int(c.into());
                    b.fast_host(FastHost::NewArray, vec![start, count])
                }
                NewObject => {
                    let (slow, done) = (b.f.block(), b.f.block());
                    let (at, result) = b.fresh_object(slow);
                    let header = b.field(offset_of!(Ctx, literal), 8);
                    b.initialize_object(at, header, &[]);
                    b.jump(done);
                    b.bb = slow;
                    let object = b.fast_host(FastHost::NewObject, vec![]);
                    b.mov(result, object);
                    b.jump(done);
                    b.bb = done;
                    result
                }
                LoadConst => self.literal(b, n.result, src as usize),
                LoadI16 => b.blinded(site.insn.offset() as i64 as u64),
                LoadSpecial => match src as u8 {
                    special::UNDEFINED => b.int(JsValue::UNDEFINED.bits()),
                    special::NULL => b.int(JsValue::NULL.bits()),
                    special::TRUE => b.int(JsValue::TRUE.bits()),
                    special::FALSE => b.int(JsValue::FALSE.bits()),
                    special::HOLE => b.int(JsValue::HOLE.bits()),
                    special::THIS => {
                        let this = self.receiver(b);
                        b.guard_present(this, fail);
                        this
                    }
                    special::THIS_RAW => self.receiver(b),
                    special::NEW_TARGET if self.frame.is_some() => b.int(JsValue::UNDEFINED.bits()),
                    special::NEW_TARGET => {
                        let frame = b.field(offset_of!(Ctx, frame), 8);
                        b.load(frame, offset_of!(CallFrame, new_target), 8)
                    }
                    _ => if let Some(frame) = &self.frame { frame.callee } else { b.below(2) },
                },
                CheckTdz | CheckThis => {
                    let v = self.boxed(b, input(a));
                    b.guard_present(v, fail);
                    return Some(false);
                }
                ToElemKey => {
                    self.object(b, input(src), fail);
                    let key = self.number(b, input(c), true, fail).word();
                    b.guard_cmpi(Cond::Le, key, i32::MAX as u64, fail);
                    key
                }
                SetGlobalIC => {
                    // The running frame owns this binding IC. The VM
                    // performs the write barrier and declines before any
                    // effect on a stale row, a TDZ binding or an accessor.
                    debug_assert!(self.frame.is_none());
                    let ic = b.int(src.into());
                    let value = self.boxed(b, input(a));
                    let ok = b.fast_host(FastHost::SetGlobal, vec![ic, value]);
                    let hit = b.cmpi(Cond::Ne, ok, 0);
                    b.guard(hit, fail);
                    return Some(false);
                }
                GetGlobalIC | GetUpval | GetUpvalRaw => self.binding(b, n, fail),
                SetElem if n.effects & CHANGE_LENGTH != 0 => {
                    let receiver = self.boxed(b, input(a));
                    let index = self.boxed(b, input(src));
                    let value = self.boxed(b, input(c));
                    let none = b.int(0);
                    let ok = b.fast_host(FastHost::SetElem, vec![receiver, index, value, none]);
                    b.guard(ok, fail);
                    return Some(false);
                }
                GetElem | SetElem | GetPropIC => {
                    self.element(b, av, n, fail)?;
                    return Some(false);
                }
                Add | Sub | Mul | Div | Rem | Neg | IncDec | AddI8 | AddK | BitAnd | BitOr
                | BitXor | BitImm | BitAndK | Shl | Shr | UShr => {
                    let result = self.arithmetic(b, n, av, fail)?;
                    if op == IncDec && n.second != 0 && self.ir.types[n.result] == Ty::Int {
                        av.prior.insert(n.result, input(src));
                    }
                    result
                }
                UnaryMisc if c as u8 == unary_misc::NOT => {
                    let truth = self.truthy(b, input(src));
                    b.cmpi(Cond::Eq, truth, 0)
                }
                UnaryMisc if matches!(c as u8, unary_misc::TO_NUMERIC | unary_misc::POS) => {
                    let source = input(src);
                    self.convert(b, self.values[source], self.ir.types[source], self.ir.types[n.result], fail)
                }
                UnaryMisc if c as u8 == unary_misc::TYPEOF => {
                    let value = self.boxed(b, input(src));
                    b.fast_host(FastHost::TypeOf, vec![value])
                }
                Instanceof => {
                    let value = self.boxed(b, input(src));
                    let target = self.boxed(b, input(c));
                    let v = if let Some((id, shape, slot, other)) = self.instance_field(block, n, input(src)) {
                        let shape = b.load(self.data, shape * 8, 8);
                        let slots = b.int(u64::from(slot) | u64::from(other) << 16);
                        let (field, data) = (b.f.vreg(Cls::I), b.f.vreg(Cls::I));
                        b.emit(Inst::Call(Callee::Host(FastHost::InstanceField.sym()),
                            vec![b.ctx, value, target, shape, slots], vec![field, data]));
                        b.check_panic();
                        av.preloaded.insert(id, (field, Some((other, data))));
                        let hit = b.cmpi(Cond::Ne, field, JsValue::HOLE.bits());
                        let found = b.int(JsValue::TRUE.bits());
                        b.select(hit, found, data)
                    } else { b.fast_host(FastHost::InstanceOf, vec![value, target]) };
                    b.guard_present(v, fail);
                    b.cmpi(Cond::Eq, v, JsValue::TRUE.bits())
                }
                Lt | Le | Gt | Ge | Eq | Neq | StrictEq | StrictNeq => self.compare(b, n, fail),
                JmpFalseLt | JmpFalseLe | JmpFalseGt | JmpFalseGe | JmpFalseEq | JmpFalseNeq
                | JmpFalseStrictEq | JmpFalseStrictNeq | JmpTrue | JmpFalse => {
                    // A hit on an inherited chain proves a truthy,
                    // non-nullish object. A miss can still be a proxy,
                    // HTMLDDA, a primitive, or an ordinary IC miss.
                    if let Some((id, probe)) = av.plain_probe {
                        let null = |r| self.code.const_reg(r).is_some_and(JsValue::is_nullish);
                        let taken = match op {
                            JmpTrue | JmpFalse if input(a) == id => Some(op == JmpTrue),
                            JmpFalseEq | JmpFalseNeq | JmpFalseStrictEq | JmpFalseStrictNeq
                                if input(a) == id && null(src) || input(src) == id && null(a) =>
                                Some(matches!(op, JmpFalseEq | JmpFalseStrictEq)),
                            _ => None,
                        };
                        if let Some(taken) = taken {
                            let miss = b.f.block();
                            let hit = b.cmpi(Cond::Ne, probe, JsValue::HOLE.bits());
                            b.guard(hit, miss);
                            self.edge(b, block, if taken { site.target()? } else { site.next });
                            b.bb = miss;
                        }
                    }
                    let yes = if matches!(op, JmpFalse | JmpTrue) {
                        self.truthy(b, input(a))
                    } else { self.compare(b, n, fail) };
                    let take = if op == JmpTrue { yes } else { b.cmpi(Cond::Eq, yes, 0) };
                    self.branch(b, block, site, take);
                    return Some(true);
                }
                IncJmpBackLt | IncJmpBackLe | DecJmpBackGe0 => {
                    let down = op == DecJmpBackGe0;
                    let old = self.number(b, input(a), true, fail).word();
                    let bound = if down { b.int(0) } else { self.number(b, input(src), true, fail).word() };
                    let alu = if down { IOp::Sub } else { IOp::Add };
                    let next = b.imm(alu, old, 1);
                    if !av.bounded.contains(&site.pc) {
                        let sx = b.conv(Conv::IntToInt(I32), Cls::I, next);
                        b.guard_cmp(Cond::Eq, true, sx, next, fail);
                    }
                    b.mov(self.values[n.result], next);
                    let poll = self.exit(b, site.pc, Some(&n.inputs), runtime::RESUME);
                    if let Some(p) = &av.counted_poll {
                        let leave = b.f.block();
                        let paid = b.cmp(if down { Cond::Ge } else { Cond::Le }, true, next, p.stop);
                        b.guard(paid, leave);
                        let update = if down { IOp::Add } else { IOp::Sub };
                        if self.fuel.is_none() {
                            let fuel = b.alu(update, U64, p.bias, next);
                            b.store(b.ctx, offset_of!(Ctx, ops_left), 8, fuel);
                        }
                        self.edge(b, block, site.target()?);
                        b.bb = leave;
                        // Countdown charges only a taken edge. Both
                        // increasing forms also charge the final test.
                        if down {
                            let finished = b.cmp(Cond::Lt, true, next, bound);
                            b.guard(finished, poll);
                            if self.fuel.is_some() {
                                let fuel = b.alu(update, U64, p.bias, old);
                                b.store(b.ctx, offset_of!(Ctx, ops_left), 8, fuel);
                            }
                        } else {
                            let paid = b.cmp(Cond::Le, true, next, p.limit);
                            b.guard(paid, poll);
                            let fuel = b.alu(update, U64, p.bias, next);
                            b.store(b.ctx, offset_of!(Ctx, ops_left), 8, fuel);
                        }
                        self.edge(b, block, site.next);
                        return Some(true);
                    }
                    let cond = if down { Cond::Ge } else if op == IncJmpBackLt { Cond::Lt } else { Cond::Le };
                    let take = b.cmp(cond, true, next, bound);
                    if down {
                        let done = b.f.block();
                        b.guard(take, done);
                        Self::charge(b, av, poll);
                        self.edge(b, block, site.target()?);
                        b.bb = done;
                        self.edge(b, block, site.next);
                    } else {
                        Self::charge(b, av, poll);
                        self.branch(b, block, site, take);
                    }
                    return Some(true);
                }
                _ => return None,
            },
        };
        b.mov(self.values[n.result], result);
        Some(false)
    }
}

#[test]
fn adjacent_data_chains_preserve_the_receiver_and_recheck_getters() {
    use std::sync::atomic::Ordering::Relaxed;
    let mut rt = makepad_js::JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        function step() { return this.n+1; }
        var proto={step}, child=Object.create(proto), root={child}, calls=0;
        child.n=7;
        function read(o) { return o.child.n; }
        function call(o) { return o.child.step(); }
        function conditional(o) { return o.child ? o.child.n : 0; }
        function guarded(o) { let c=o.child; return c != null ? c.step() : 0; }
        read(root); call(root); conditional(root); guarded(root);
    "#, "chain.js").unwrap();
    let jit = Arc::new(crate::RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    let root = rt.get_global("root");
    for (name, value) in [("read", 7), ("call", 8), ("conditional", 7), ("guarded", 8)] {
        let f = rt.get_global(name).as_obj().unwrap();
        rt.set_budget(makepad_js::JsBudget { ops_remaining: POLL_MASK + 1, ..rt.budget() });
        let before = jit.stats.data_chains.load(Relaxed);
        for _ in 0..2 {
            assert_eq!(rt.call_function(f, JsValue::UNDEFINED, &[root], None).unwrap().as_int(), Some(value));
        }
        assert!(jit.stats.data_chains.load(Relaxed) > before, "{name} {:?}", jit.stats());
    }
    let result = rt.eval(r#"
        Object.defineProperty(child,'n',{get(){ ++calls; return 13; }});
        Object.defineProperty(proto,'step',{get(){ ++calls; return step; }});
        read(root)+call(root)
    "#, "changed.js").unwrap();
    assert_eq!(result.as_int(), Some(27));
    assert_eq!(rt.get_global("calls").as_int(), Some(3));
    let result = rt.eval(r#"
        let sum=conditional(root)+guarded(root);
        root.child=null;
        sum+conditional(root)+guarded(root)
    "#, "guarded.js").unwrap();
    assert_eq!(result.as_int(), Some(27));
    assert_eq!(rt.get_global("calls").as_int(), Some(6));
}
