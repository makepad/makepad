//! Inline plans are structural. Each arm indexes its own part of the
//! installation table. Only verification and lowering borrow the heap.
use super::*;
use std::hash::{Hash, Hasher};

const MAX_DEPTH: usize = 3;
const MAX_WAYS: usize = 4;

// Indexed by call and arm. Only the structural plan survives compilation.
// Keep the verified flow and SSA here until the caller supplies argument types.
pub(crate) type Bodies = Vec<Vec<Body>>;

pub(crate) struct Body {
    pub(super) func: FuncId,
    pub(super) flow: Flow,
    pub(super) ir: Tier2Ir,
}

impl Body {
    /// There is exactly one successful return. Until its constructor
    /// commits, even a poll can resume at the original unpaid call.
    pub(super) fn returned_allocation(&self, spec: &Spec) -> Option<&Node> {
        if self.flow.loops() { return None; }
        let exit = self.ir.single_return()?;
        let (ret, body) = self.ir.blocks[exit].nodes.split_last()?;
        if ret.site.insn.op != Opcode::Ret { return None; }
        let result = ret.inputs[ret.site.insn.a as usize];
        let index = body.iter().rposition(|n| n.result == result && matches!(n.op, Op::Allocate { .. }))?;
        let ctor = &body[index];
        let rest = &body[index + 1..];
        if !rest.is_empty() {
            let Op::Allocate { init, field: None } = ctor.op else { return None };
            if self.ir.initial_writes(spec, ctor, rest, init)?.0 != rest.len() { return None; }
        }
        self.ir.blocks.iter().filter(|b| !b.nodes.last().is_some_and(|n|
            matches!(n.site.insn.op, Opcode::Throw | Opcode::ThrowError)))
            .flat_map(|b| &b.nodes).all(|n| match n.op {
            Op::Allocate { .. } => n.site.pc == ctor.site.pc,
            Op::Property(Property::Own { write: true, .. }) => n.site.pc > ctor.site.pc && n.site.pc < ret.site.pc,
            Op::Bytecode | Op::Property(_) => n.effects == 0 && n.site.insn.op != Opcode::Instanceof,
            Op::Runtime => matches!(n.site.insn.op, Opcode::Throw | Opcode::ThrowError),
            _ => false,
        }).then_some(ctor)
    }

    /// Count all call sites, even on disjoint paths, but only the largest
    /// arm of each. Nested dispatch has no residual or recursive arm.
    /// A live row invalidates storage views, but never calls script. A miss
    /// still resumes with the precisely paid frame chain.
    pub(super) fn entries(&self, blocked: u8) -> Option<u64> {
        if self.flow.loops() { return None; }
        let mut entries = 1;
        for n in self.ir.blocks.iter().flat_map(|b| &b.nodes) {
            if n.site.insn.op == Opcode::Instanceof { return None; }
            match n.op {
                Op::Property(Property::Live(_)) => {}
                Op::Inline(i) => {
                    let mut largest = 0;
                    for child in &self.ir.bodies[i] { largest = largest.max(child.entries(blocked)?); }
                    entries += largest;
                }
                _ if n.effects & blocked != 0 => return None,
                Op::Intrinsic(Intrinsic::AddMasked { .. }, _) => entries += 1,
                Op::Scalar(escape::Step::Begin { entries: charges, .. }) => entries += charges,
                _ => {}
            }
        }
        Some(entries)
    }
}

#[derive(PartialEq, Eq, Hash)]
pub(super) struct Call {
    pub pc: usize,
    pub base: usize,
    pub effects: u8,
    pub recursive: bool,
    pub residual: bool,
    /// The caller immediately extracts this slot and drops the receiver.
    pub projection: Option<u8>,
    pub factory: Option<Factory>,
    pub arms: Vec<Arm>,
}

#[derive(PartialEq, Eq)]
pub(super) struct Arm {
    pub layout: Layout,
    pub spec: Spec,
    pub offset: usize,
    pub by_func: bool,
    pub has_rows: bool,
    fingerprint: u64,
}

// A fingerprint can select an image but never establish equivalence.
// Derived equality also compares every verified child layout recursively.
impl Hash for Arm {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self.fingerprint, self.offset, self.by_func, self.has_rows).hash(state);
        self.spec.hash(state);
    }
}

impl Arm {
    pub const CLOSURE: usize = 0;
    pub const FUNC: usize = 1;
    pub const CONSTANTS: usize = 2;
    pub const ROWS: usize = 3;
    pub const DATA: usize = 4;
}

#[derive(PartialEq, Eq, Hash)]
pub(super) struct Factory {
    pub pc: usize,
    pub slot: usize,
    pub argument: usize,
    pub end: usize,
}

impl Call {
    pub fn fallback(&self) -> bool { self.recursive || self.residual }

    pub fn bytes(&self) -> usize {
        self.arms.capacity() * size_of::<Arm>()
            + self.arms.iter().map(|a| a.layout.retained_bytes() + a.spec.bytes()).sum::<usize>()
    }
}

/// Fuse a monomorphic constructor-returning leaf with its only observer.
/// A guard or poll still exits before construction in the child. After it
/// succeeds, the return and the caller's read have no intervening exit.
fn project(profile: Tier2Profile<'_>, flow: &Flow, index: usize, ir: &mut Tier2Ir, data: &Tier2Data) -> Option<u8> {
    let call = flow.sites[index];
    let read = *flow.sites.get(index + 1)?;
    let Insn { op: Opcode::GetPropIC, b, c, .. } = read.insn else { return None };
    if b != call.insn.a || read.pc != call.next || flow.captured != 0
        || flow.live(read.next)? & !verify::writes(&read.insn) & (1 << b) != 0
        || flow.sites.iter().any(|s| s.target() == Some(read.pc))
    { return None; }
    let exit = ir.single_return()?;
    let block = &mut ir.blocks[exit];
    let [.., ctor, ret] = &mut *block.nodes else { return None };
    let Op::Allocate { init, field } = &mut ctor.op else { return None };
    if ret.site.insn.op != Opcode::Ret || ret.inputs[ret.site.insn.a as usize] != ctor.result { return None; }
    let heap = &profile.vm.heap;
    let key = heap.func(profile.func()).ic_atoms[c as usize];
    let shape = spec::Init::shape(data.words[init.slot + spec::Init::HEADER]);
    let prop = heap.shapes.get(shape).props.iter().find(|p| p.atom == key)?;
    if prop.slot >= ctor.site.insn.c { return None; }
    *field = Some(u8::try_from(prop.slot).ok()?);
    *field
}

impl Spec {
    pub(super) fn headroom(&self) -> (usize, usize) {
        let mut depth = usize::from(self.hints.iter().any(|h| matches!(h.intrinsic, Some((Intrinsic::AddMasked { .. }, _)))));
        let mut slots = self.registers.len();
        for call in &self.calls {
            if let Some(factory) = &call.factory { slots = slots.max(factory.end); }
            for arm in &call.arms {
                let (d, s) = arm.spec.headroom();
                depth = depth.max(d + 1);
                slots = slots.max(call.base + s);
            }
        }
        (depth, slots)
    }

    pub(crate) fn arms(&self) -> usize {
        self.calls.iter().flat_map(|c| &c.arms).map(|a| 1 + a.spec.arms()).sum::<usize>()
            + self.calls.iter().filter(|c| c.factory.is_some()).count()
    }

    pub(super) fn expand(&mut self, profile: Tier2Profile<'_>, flow: &Flow, data: &mut Tier2Data,
        predicted: &[(usize, ObjId)], path: &mut Vec<FuncId>, budget: &mut usize) -> Bodies
    {
        let mut bodies = Vec::new();
        if path.len() > MAX_DEPTH || *budget == 0 { return bodies; }
        let caller = flow;
        let vm = profile.vm;
        let mut sources = vec![None; self.registers.len()];
        let mut words = std::mem::take(&mut data.words).into_vec();
        let mut deps = std::mem::take(&mut data.deps);
        let mut objects = deps.objects.into_vec();
        let mut shapes = deps.shapes.into_vec();
        let mut funcs = deps.funcs.into_vec();
        let mut factories = Vec::new();
        for (index, site) in flow.sites.iter().enumerate() {
            let Insn { op, a, b, c } = site.insn;
            let source = if op == Opcode::Mov { sources[b as usize] } else { Some(site.insn) };
            if op == Opcode::Call {
                let mut targets: Vec<(ObjId, bool)> = Vec::new();
                let mut add = |obj, dynamic| {
                    let Some(child) = profile.child(obj) else { return };
                    if let Some((old, by_func)) = targets.iter_mut().find(|t| vm.closure_func(t.0) == Some(child.func())) {
                        *by_func |= *old != obj || dynamic;
                    } else if targets.len() < MAX_WAYS {
                        targets.push((obj, dynamic));
                    }
                };
                let mut intrinsic = false;
                if let Some(insn) = sources[b as usize] {
                    if let Some((ic, PropAccess::Get)) = prop_ic_site(&insn) {
                        intrinsic = self.hints[ic as usize].intrinsic.is_some_and(|(f, _)| f.argc() == c);
                        if !intrinsic {
                            for obj in profile.method_targets(ic) { add(obj, false); }
                        }
                    }
                }
                if !intrinsic {
                    if let Ok(index) = predicted.binary_search_by_key(&site.pc, |&(pc, _)| pc) {
                        add(predicted[index].1, false);
                    }
                    for (id, dynamic) in profile.call_targets(site.pc) { add(id, dynamic); }
                }
                if path.len() == 1 && targets.len() == 1 && !targets[0].1 {
                    let obj = targets[0].0;
                    if vm.closure_func(obj).is_some_and(|f| !vm.heap.func(f).children.is_empty()) {
                        factories.push((index, obj));
                    }
                }
                let recursive = targets.len() == 1 && vm.closure_func(targets[0].0) == Some(profile.func());
                let mut call = Call { pc: site.pc, base: b as usize + 2, effects: if recursive { SAFEPOINT } else { 0 },
                    recursive, residual: false, projection: None, factory: None, arms: Vec::new() };
                let mut children = Vec::new();
                let ways = targets.len();
                // Coexisting dispatch arms compete for expansion space.
                // Keep room for the inexpensive direct calls that follow.
                let compact = ways > 1 && profile.retrying && path.len() == 1;
                let limit = if recursive || compact { 24 } else { 32 };
                let checkpoint = (words.len(), objects.len(), shapes.len(), funcs.len(), *budget);
                for (id, dynamic) in targets {
                    let Some(child) = profile.child(id) else { continue };
                    let func = child.func();
                    if path.contains(&func) && !(recursive && path.len() == 1) { continue; }
                    let code = vm.heap.func(func);
                    if !code.calls_inline() || code.uses_arguments() || !code.handlers().is_empty()
                        || !code.children.is_empty() || !code.mapped_params().is_empty()
                        || code.ops.len() > limit || *budget == 0 || code.frame_size as usize > MAX_TRACKED_REGS
                    { continue; }
                    let Some((layout, flow)) = Layout::verify(code) else { continue };
                    // Wide operands extend one instruction over multiple
                    // words. Charge only the operations being expanded.
                    // A fresh object filled immediately has no machine
                    // moves for SSA copies or overwritten dummy arguments.
                    let filled = flow.sites.iter().any(|s| s.insn.op == Opcode::Construct)
                        && flow.sites.iter().any(|s| s.insn.op == Opcode::SetPropIC);
                    let cost = if filled {
                        flow.sites.iter().filter(|s| !matches!(s.insn.op, Opcode::Mov | Opcode::LoadI16)).count()
                    } else { flow.sites.len() };
                    if cost > *budget { continue; }
                    // Loop polls can materialize a virtual frame. A return
                    // to pc zero would invalidate the entry argument facts.
                    let looping = flow.loops();
                    if looping && (recursive || flow.sites.iter().any(|s| s.target() == Some(0))) { continue; }
                    let Some((mut spec, mut child_data, predicted)) = Self::local(code, child, &flow, &shapes) else { continue };
                    let mut left = *budget - cost;
                    let nested = if recursive { Vec::new() } else {
                        path.push(func);
                        let nested = spec.expand(child, &flow, &mut child_data, &predicted, path, &mut left);
                        path.pop();
                        nested
                    };
                    let Some(mut ir) = Tier2Ir::build(code, &layout, &flow, &spec, nested) else { continue };
                    let mut effects = if looping { SAFEPOINT } else { 0 };
                    let mut unsupported = false;
                    for n in ir.blocks.iter().flat_map(|block| &block.nodes) {
                        if matches!(n.site.insn.op, Opcode::NewArray | Opcode::SetGlobalIC) {
                            unsupported = true;
                        }
                        if recursive && (n.site.insn.op == Opcode::Instanceof
                            || matches!(n.op, Op::Intrinsic(..) | Op::Scalar(escape::Step::Construct(_)
                                | escape::Step::Begin { entries: 1.., .. })))
                        {
                            unsupported = true;
                        }
                        if n.effects == BARRIER {
                            unsupported |= !matches!(n.site.insn.op, Opcode::Throw | Opcode::ThrowError)
                                && !(recursive && n.site.insn.op == Opcode::Call);
                        } else {
                            effects |= n.effects;
                        }
                    }
                    // Unroll a pure recursive base case. A recursive edge goes
                    // back to the original call before publishing any effect.
                    if unsupported || recursive && effects != 0 { continue; }
                    let by_func = !code.upvalue_descs.is_empty();
                    if dynamic && !by_func { continue; }
                    if ways == 1 && !recursive {
                        call.projection = project(profile, caller, index, &mut ir, &child_data);
                    }
                    let rows = vm.jit_mono_ics(func);
                    let offset = words.len();
                    let closure = if by_func { 0 } else {
                        objects.push(id);
                        JsValue::from_obj(id).bits()
                    };
                    words.extend([closure, u64::from(func.0), code.consts.as_ptr() as usize as u64, rows.as_ptr() as usize as u64]);
                    words.extend(child_data.words.into_vec());
                    objects.extend(child_data.deps.objects.into_vec());
                    shapes.extend(child_data.deps.shapes.into_vec());
                    funcs.push(func);
                    funcs.extend(child_data.deps.funcs.into_vec());
                    call.arms.push(Arm { offset, spec, layout, by_func, has_rows: !rows.is_empty(), fingerprint: verify::fingerprint(code) });
                    children.push(Body { func, flow, ir });
                    call.effects |= effects;
                    *budget = left;
                }
                // Only a physical caller can dispatch known outliers
                // directly. Its baseline call returns at a VM boundary,
                // reloading fresh state after any possible reentry.
                if !call.arms.is_empty() && (call.arms.len() == ways || path.len() == 1) {
                    if call.arms.len() < ways || path.len() == 1 && ways > 1 && profile.retrying {
                        call.residual = true;
                        call.effects |= SAFEPOINT;
                    }
                    bodies.push(children);
                    self.calls.push(call);
                } else if !call.arms.is_empty() {
                    // A partial dispatch would deopt on a known hot target.
                    words.truncate(checkpoint.0);
                    objects.truncate(checkpoint.1);
                    shapes.truncate(checkpoint.2);
                    funcs.truncate(checkpoint.3);
                    *budget = checkpoint.4;
                }
            }
            let written = verify::writes(&site.insn);
            for r in regs(written) { sources[r] = None; }
            if written != 0 && a < 64 && written & (1 << a) != 0 { sources[a as usize] = source; }
        }
        for (index, id) in factories {
            if let Some((consumer, factory)) = self.factory(profile, flow, index, id, &words) {
                words.push(JsValue::from_obj(id).bits());
                objects.push(id);
                self.calls[consumer].factory = Some(factory);
            }
        }
        deps.objects = objects.into();
        deps.shapes = shapes.into();
        deps.funcs = funcs.into();
        *data = Tier2Data { words: words.into(), deps };
        bodies
    }

    /// A returned closure can be represented by its single captured parameter
    /// until a pure call consumes its last alias. No edge may enter the region
    /// and every guard in it must be able to retry the original factory call.
    fn factory(&self, profile: Tier2Profile<'_>, flow: &Flow, start: usize, id: ObjId, words: &[u64])
        -> Option<(usize, Factory)>
    {
        use Opcode::*;
        let vm = profile.vm;
        let code = vm.heap.func(vm.closure_func(id)?);
        if !code.calls_inline() || code.uses_arguments() || !code.handlers().is_empty()
            || !code.mapped_params().is_empty() || code.ops.len() > 4 { return None; }
        let (_, body) = Layout::verify(code)?;
        let [make, ret] = &body.sites[..] else { return None };
        if make.insn.op != MakeClosure || ret.insn.op != Ret || make.insn.a != ret.insn.a { return None; }
        let child = code.children[make.insn.b as usize];
        let inner = vm.heap.func(child);
        let [desc] = &inner.upvalue_descs[..] else { return None };
        let first = flow.sites[start];
        let param = desc.index as usize;
        if !desc.is_local || param >= code.param_count as usize || param >= first.insn.c as usize
            || param == make.insn.a as usize { return None; }
        let mut aliases = verify::writes(&first.insn);
        for site in &flow.sites[start + 1..] {
            let Insn { op, a, b, c } = site.insn;
            let writes = verify::writes(&site.insn);
            match op {
                Mov => {
                    let alias = aliases & (1 << b) != 0;
                    aliases &= !writes;
                    if alias { aliases |= 1 << a; }
                }
                BitImm if aliases & (1 << b) == 0 => aliases &= !writes,
                LoadI16 | LoadConst => aliases &= !writes,
                LoadSpecial if b as u8 == special::UNDEFINED => aliases &= !writes,
                Call => {
                    if aliases & verify::span(b, c + 2) != 1 << b || aliases & !writes & flow.live(site.next)? != 0
                        || flow.sites.iter().filter_map(|s| s.target()).any(|p| p > first.pc && p <= site.pc)
                    { return None; }
                    let index = self.calls.binary_search_by_key(&site.pc, |call| call.pc).ok()?;
                    if self.calls[index].effects != 0 { return None; }
                    let [arm] = &self.calls[index].arms[..] else { return None };
                    if !arm.by_func || words[arm.offset + Arm::FUNC] != u64::from(child.0) { return None; }
                    let (_, body) = Layout::verify(inner)?;
                    if body.sites.iter().any(|s| !matches!(s.insn.op, GetUpval | GetUpvalRaw | Mov
                        | Add | AddI8 | AddK | Sub | Mul | Div | Neg | BitImm | BitAnd | BitOr | BitXor
                        | LoadConst | LoadI16 | Ret | RetUndef)) { return None; }
                    let base = first.insn.b as usize + 2;
                    return Some((index, Factory { pc: first.pc, slot: words.len(), argument: base + param,
                        end: base + code.frame_size as usize }));
                }
                _ => return None,
            }
        }
        None
    }
}
