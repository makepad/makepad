use super::*;

/// Type information is speculative at an OSR input. All incoming edges
/// convert to the chosen representation or leave at the destination pc.
impl Tier2Ir {
    /// A block ending at a branch has the same recovery boundaries as
    /// the baseline numeric loop. Its last branch accounts for all live
    /// words on both edges, including any operands a later guard needs.
    pub fn low_words(&mut self, code: &FunctionBytecode, flow: &Flow) {
        use Opcode::*;
        for block in &mut self.blocks {
            if block.nodes.last().is_none_or(|n| n.site.target().is_none())
                || !block.nodes.iter().any(|n| matches!(n.site.insn.op,
                    BitAnd | BitOr | BitXor | Shl | Shr | UShr | BitAndK | BitImm))
                || !block.nodes.iter().all(|n| matches!(n.op, Op::Bytecode)
                    && n.site.insn.op != Instanceof && (n.effects == 0 || n.site.insn.op == SetElem))
            { continue; }
            let sites: Vec<_> = block.nodes.iter().map(|n| n.site).collect();
            let integer: Vec<_> = block.nodes.iter().map(|n| self.types[n.result] == Ty::Int).collect();
            let Some(low) = numeric_loop::Plan::low_words(code, flow, &sites, &integer, |_| false) else { continue };
            if !low.contains(&true) { continue; }
            for (n, low) in block.nodes.iter_mut().zip(low) {
                n.low_word = low;
                // Word kernels already validate the selected cells. Other
                // holes in the array need not invalidate an integer loop.
                let i = n.site.insn;
                if i.op == GetElem {
                    let ty = &mut self.types[n.inputs[i.b as usize]];
                    if *ty == Ty::Array(DenseView::ORDINARY, true) {
                        *ty = Ty::Array(DenseView::ORDINARY, false);
                    }
                }
            }
        }
    }

    /// Look for work the baseline numeric loop does not already do.
    /// A floating-point expression alone is a poor predictor, especially
    /// when a branch or call would split the loop into boxed regions.
    pub fn can_specialize(&self) -> bool {
        use Opcode::*;
        if !self.regions.is_empty() { return true; }
        let loops = self.blocks.iter().any(|block| {
            block.nodes.last().is_some_and(|n| verify::is_back_edge(n.site.insn.op))
        });
        let mut reusable = false;
        let mut math = false;
        let mut barriers = 0;
        let mut receiver_reads = 0;
        let mut branch = false;
        let mut equality = false;
        let mut inline_sites = 0;
        let mut float_result = false;
        let mut allocations = 0;
        let mut assisted = 0;
        let mut literal = false;
        let mut definitions = 0;
        let mut growing = false;
        let mut keyed = false;
        let count = self.blocks.iter().map(|b| b.nodes.len()).sum::<usize>();
        for block in &self.blocks {
            branch |= block.nodes.last().is_some_and(|n| n.site.target().is_some());
            let mut guards = BTreeSet::new();
            let looping = block.nodes.last().is_some_and(|n| n.site.target() == Some(block.pc));
            let mut reads = 0;
            let mut store = false;
            let mut products = 0;
            let mut word = false;
            for n in &block.nodes {
                let Insn { op, a, b, .. } = n.site.insn;
                match n.op {
                    Op::Factory(_) | Op::Scalar(_) => return true,
                    Op::Allocate { .. } => allocations += 1,
                    Op::Construct { .. } if n.effects == SAFEPOINT => assisted += 1,
                    Op::Bytecode if op == NewObject => literal = true,
                    Op::Property(Property::Transition { .. }) => definitions += 1,
                    Op::Property(Property::Live(_)) if n.receiver() == 0 => receiver_reads += 1,
                    Op::Inline(_) => {
                        inline_sites += 1;
                        float_result |= self.types[n.result] == Ty::Double;
                    }
                    Op::Intrinsic(..) if !loops || looping => return true,
                    Op::Property(Property::Poly { write, .. }) => {
                        if looping { return true; }
                        if !write && n.receiver() == 0 { receiver_reads += 1; }
                    }
                    Op::Property(Property::Own { shape, write, .. }) => {
                        let id = n.receiver();
                        if id == 0 && !write { receiver_reads += 1; }
                        if looping && write && (id == 0 || block.invariant(id)) { return true; }
                        reusable |= !guards.insert((id, shape));
                    }
                    Op::Bytecode if op == ToElemKey => keyed = true,
                    Op::Bytecode if matches!(op, GetElem | SetElem) => {
                        if op == SetElem {
                            growing |= n.effects & CHANGE_LENGTH != 0;
                            store = true;
                        } else { reads += 1; }
                        let id = n.inputs[if op == SetElem { a } else { b } as usize];
                        if let Ty::Array(kind, _) = self.types[id] {
                            if kind != DenseView::ORDINARY { return true; }
                        }
                    }
                    Op::Bytecode if matches!(op, Add | Sub | Mul | Div) => { math = true; products += usize::from(op == Mul); }
                    Op::Bytecode if matches!(op, BitAnd | BitOr | BitXor | Shl | Shr | UShr | BitAndK | BitImm) => word |= products != 0,
                    Op::Bytecode if matches!(op, JmpFalseEq | JmpFalseNeq | JmpFalseStrictEq | JmpFalseStrictNeq) => equality = true,
                    // A terminal throw cannot force a reload on the
                    // successful path through an arithmetic leaf.
                    Op::Runtime if !loops && matches!(op, Throw | ThrowError) => {}
                    Op::Runtime => barriers += 1,
                    _ => {}
                }
            }
            // Keep a complete dense kernel in SSA. A run of products
            // can also pay for a synchronized call at the end of the
            // block. Count only operands in this uninterrupted prefix.
            if loops && count <= 125 && reads >= 2 && products != 0 {
                if store && (!word || block.nodes.iter().any(|n| n.low_word)) { return true; }
                if products > 1 && block.nodes.last().is_some_and(|n| n.site.insn.op == Call) { return true; }
            }
        }
        // An append and a compound indexed update can share the same
        // numeric locals even though only one needs the general store.
        if loops && count <= 125 && growing && keyed { return true; }
        if literal && definitions >= 2 { return true; }
        // An assisted initializer avoids a frame boundary but still runs
        // the allocation in the host. A loop with repeated synchronization
        // needs actual inline allocations to justify compiling its body.
        if !loops || barriers <= 1 { allocations += assisted; }
        // A chain of constructors can keep earlier receivers in SSA
        // through subsequent initialization, even in a call-heavy body.
        if allocations > 1 || allocations == 1 && (barriers <= 1 || math && inline_sites >= 2) {
            return true;
        }
        // Every remaining VM boundary forces a spill and a fresh dispatch.
        // Leave call-heavy wrappers to the baseline and inline their leaves
        // in a hotter caller instead.
        if inline_sites != 0 {
            if barriers <= inline_sites && self.contains_loop() { return true; }
            // Fully lowered field or element updates leave the rest of the
            // loop in SSA. Resizing a dense array still ends every view
            // and requires the next real entry to check fuel afresh.
            if inline_sites > 2 && loops && barriers <= 1 {
                let blocked = CHANGE_SHAPE | CHANGE_PROTO | SAFEPOINT;
                return self.bodies.iter().flatten().all(|body| body.entries(blocked).is_some());
            }
            let reuse = reusable && (math || inline_sites == 1);
            return inline_sites <= 2 && (barriers <= 1 || !loops && (reuse || float_result && math));
        }
        // Receiver-dependent branches can keep their fields in SSA right
        // through a final call. Internal VM returns would force a reload.
        if !loops && branch && receiver_reads >= 2 && barriers <= 1 {
            let tail = self.blocks.last().and_then(|b| b.nodes.first());
            let terminal = |n: &Node| n.site.insn.op == Call && tail.is_some_and(|ret| {
                ret.site.pc == n.site.next && ret.site.insn.op == Ret && ret.site.insn.a == n.site.insn.a
            });
            if self.blocks.iter().flat_map(|b| &b.nodes).all(|n| n.effects != BARRIER || terminal(n)) {
                return true;
            }
        }
        loops && equality && barriers == 0 && count <= 16 || !loops && reusable && math && barriers == 0
    }

    fn return_type(&self) -> Ty {
        let returns = self.blocks.iter().filter_map(|block| {
            let n = block.nodes.last()?;
            match n.site.insn.op {
                Opcode::Ret => Some(self.types[n.inputs[n.site.insn.a as usize]]),
                Opcode::RetUndef => Some(Ty::Any),
                _ => None,
            }
        });
        returns.reduce(Ty::join).unwrap_or_default()
    }

    pub fn optimize(&mut self, code: &FunctionBytecode, spec: &Spec, vm: &makepad_js::vm::Vm) {
        use Opcode::*;
        // For integer consumers try guarded word arithmetic through
        // property reads first. A widened retry uses the general numbers.
        let mut word = BTreeSet::new();
        let mut numeric = BTreeSet::new();
        if !spec.widened {
            for block in &self.blocks {
                for n in block.nodes.iter().rev() {
                    let Insn { op, b, c, .. } = n.site.insn;
                    if matches!(n.op, Op::Bytecode) && matches!(op, Add | Sub | Mul | Div) {
                        numeric.extend([n.inputs[b as usize], n.inputs[c as usize]]);
                    }
                    match op {
                        BitAnd | BitOr | BitXor | Shl | Shr | UShr => {
                            word.extend([n.inputs[b as usize], n.inputs[c as usize]]);
                        }
                        BitAndK | BitImm | IncDec => { word.insert(n.inputs[b as usize]); }
                        Add | Sub | Mul if word.contains(&n.result) => {
                            word.extend([n.inputs[b as usize], n.inputs[c as usize]]);
                        }
                        _ => {}
                    }
                }
                // A poll outside the loop can miss both induction values
                // of a recurrence. Give those inputs the same guarded
                // word representation that an integer OSR sample selects.
                if block.pc == spec.pc || !block.nodes.last().is_some_and(|n| n.site.target() == Some(block.pc))
                    || !block.nodes.iter().any(|n| n.site.insn.op == GetElem)
                { continue; }
                let mut indices = BTreeSet::new();
                for n in block.nodes.iter().rev() {
                    let Insn { op, a, b, c } = n.site.insn;
                    match op {
                        GetElem => { indices.insert(n.inputs[c as usize]); }
                        SetElem => { indices.insert(n.inputs[b as usize]); }
                        IncDec if indices.contains(&n.result) || indices.contains(&n.second) => {
                            indices.insert(n.inputs[b as usize]);
                        }
                        DecJmpBackGe0 => { indices.insert(n.inputs[a as usize]); }
                        IncJmpBackLt | IncJmpBackLe => {
                            indices.extend([n.inputs[a as usize], n.inputs[b as usize]]);
                        }
                        _ => {}
                    }
                }
                for phi in &block.phis {
                    if self.types[phi.id] == Ty::Any && (word.contains(&phi.id) || indices.contains(&phi.id)) {
                        self.types[phi.id] = Ty::Int;
                    }
                }
            }
        }
        let mut results = vec![None; self.bodies.len()];
        loop {
            let mut changed = false;
            for block in &self.blocks {
                for phi in &block.phis {
                    if self.types[phi.id] != Ty::Any { continue; }
                    let known = phi.inputs.iter().filter(|&&id| id != phi.id).map(|&id| self.types[id]);
                    let ty = known.reduce(Ty::join).unwrap_or_default();
                    if ty != Ty::Any {
                        self.types[phi.id] = ty;
                        changed = true;
                    }
                }
                for n in &block.nodes {
                    if n.result == 0 || self.types[n.result] != Ty::Any || n.effects == BARRIER { continue; }
                    let Insn { op, b, c, .. } = n.site.insn;
                    let ty = match n.op {
                        Op::Allocate { field: None, .. } | Op::Construct { .. } => Ty::Object,
                        Op::Concat => Ty::Any,
                        Op::Allocate { init, field: Some(arg) } => {
                            let ty = self.types[n.inputs[b as usize + 2 + usize::from(arg)]];
                            if init.zero_default && ty != Ty::Int { Ty::Any } else { ty }
                        }
                        Op::Inline(i) => *results[i].get_or_insert_with(|| {
                            let call = &spec.calls[i];
                            let mut result = None;
                            for (body, arm) in self.bodies[i].iter_mut().zip(&call.arms) {
                                let child = vm.heap.func(body.func);
                                let argc = usize::from(child.param_count).min(c as usize);
                                for phi in &body.ir.blocks[0].phis {
                                    if phi.reg < argc {
                                        body.ir.types[phi.id] = self.types[n.inputs[call.base + phi.reg]];
                                    }
                                }
                                body.ir.optimize(child, &arm.spec, vm);
                                let ty = body.ir.return_type();
                                result = Some(result.map_or(ty, |t| ty.join(t)));
                            }
                            if call.residual { Ty::Any } else { result.unwrap_or_default() }
                        }),
                        Op::Intrinsic(Intrinsic::Imul | Intrinsic::Clz | Intrinsic::AddMasked { .. }, _) => Ty::Int,
                        Op::Intrinsic(Intrinsic::Push | Intrinsic::Pop | Intrinsic::StringMethod, _) => Ty::Any,
                        Op::Intrinsic(Intrinsic::Unary(FUn::Abs), _)
                            if self.types[n.inputs[b as usize + 2]] == Ty::Int => Ty::Int,
                        Op::Intrinsic(Intrinsic::Min | Intrinsic::Max, _)
                            if self.types[n.inputs[b as usize + 2]] == Ty::Int
                                && self.types[n.inputs[b as usize + 3]] == Ty::Int => Ty::Int,
                        Op::Intrinsic(_, _) => Ty::Double,
                        Op::Property(Property::Length) => Ty::Int,
                        Op::Property(Property::Live(ic)) if matches!(spec.hints[ic as usize].prop, Some(Property::Length)) => Ty::Int,
                        Op::Property(Property::Own { write: false, .. } | Property::Poly { write: false, .. })
                            if word.contains(&n.result) => Ty::Int,
                        _ => match op {
                            LoadConst => Ty::literal(code.consts[b as usize]),
                            LoadI16 | BitAnd | BitOr | BitXor | Shl | Shr | UShr | BitAndK | BitImm | Rem
                            | IncJmpBackLt | IncJmpBackLe | DecJmpBackGe0 | ToElemKey => Ty::Int,
                            GetUpval | GetUpvalRaw => spec.upvalues[b as usize],
                            GetGlobalIC => spec.hints[b as usize].global,
                            GetElem | GetPropIC if matches!(n.op, Op::Bytecode) => match self.types[n.inputs[b as usize]] {
                                Ty::Array(DenseView::FLOAT32 | DenseView::FLOAT64, _) => Ty::Double,
                                Ty::Array(DenseView::UINT16 | DenseView::UINT8 | DenseView::INT32, _) => Ty::Int,
                                Ty::Array(DenseView::ORDINARY, _) if word.contains(&n.result) => Ty::Int,
                                Ty::Array(DenseView::ORDINARY, _) if numeric.contains(&n.result) => Ty::Double,
                                _ => Ty::Any,
                            },
                            StrictEq | StrictNeq | Eq | Neq | Lt | Le | Gt | Ge | Instanceof => Ty::Bool,
                            UnaryMisc if c as u8 == unary_misc::NOT => Ty::Bool,
                            UnaryMisc if matches!(c as u8, unary_misc::TO_NUMERIC | unary_misc::POS) => {
                                if self.types[n.inputs[b as usize]] == Ty::Int || word.contains(&n.result) {
                                    Ty::Int
                                } else { Ty::Double }
                            }
                            Div | Neg => Ty::Double,
                            AddI8 | IncDec | Add | AddK | Sub | Mul => {
                                let left = self.types[n.inputs[b as usize]];
                                let right = match op {
                                    AddI8 | IncDec => Ty::Int,
                                    AddK => Ty::literal(code.consts[c as usize]),
                                    _ => self.types[n.inputs[c as usize]],
                                };
                                if left == Ty::Int && right == Ty::Int
                                    || word.contains(&n.result) && left != Ty::Double && right != Ty::Double
                                { Ty::Int } else { Ty::Double }
                            }
                            _ => Ty::Any,
                        },
                    };
                    if ty != Ty::Any {
                        self.types[n.result] = ty;
                        if op == IncDec && n.second != 0 { self.types[n.second] = ty; }
                        changed = true;
                    }
                }
            }
            if !changed { break; }
        }
        // Unhinted receivers always use a checked ordinary view. Wait
        // until propagation finishes, including typed-array hints.
        if !spec.widened {
            for block in &self.blocks {
                if !block.nodes.last().is_some_and(|n| n.site.target() == Some(block.pc)) { continue; }
                for n in &block.nodes {
                    if n.site.insn.op != GetElem || !matches!(n.op, Op::Bytecode)
                        || self.types[n.result] != Ty::Any || self.types[n.inputs[n.site.insn.b as usize]] != Ty::Any
                    { continue; }
                    if word.contains(&n.result) { self.types[n.result] = Ty::Int; }
                    else if numeric.contains(&n.result) { self.types[n.result] = Ty::Double; }
                }
            }
        }
    }
}

/// A store through another receiver may alias the same physical slot.
/// A data overwrite cannot change the shape or the other slots.
#[derive(Default)]
pub(super) struct Available {
    pub shapes: BTreeSet<(Id, usize)>,
    /// Copied bits and whether a presence check dominates their use.
    pub slots: BTreeMap<(Id, u16), (VReg, bool)>,
    pub groups: BTreeMap<(Id, usize), VReg>,
    pub named: BTreeMap<(Id, u32), VReg>,
    /// Original SSA value, and whether the read checked its object tag.
    pub receivers: BTreeMap<Id, (Id, bool)>,
    /// SSA value and installation slot compared by the last combined
    /// method and field lookup in this block.
    pub checked_method: Option<(Id, usize)>,
    pub fields: BTreeMap<(Id, u16), VReg>,
    pub preloaded: BTreeMap<Id, (VReg, Option<(u16, VReg)>)>,
    pub plain_probe: Option<(Id, VReg)>,
    pub copied_store: Option<usize>,
    pub hoisted: BTreeSet<Id>,
    pub views: BTreeMap<Id, View>,
    pub prior: BTreeMap<Id, Id>,
    pub elements: BTreeMap<(u32, Id), Element>,
    pub epoch: bool,
    pub realm: bool,
    pub factory_retry: Option<u32>,
    pub replay: Option<u32>,
    /// Valid only on the field_loop self edge. All reads and writes in
    /// this block must use this view. Exits leave it behind, including
    /// polls, and any return to the block runs its preheader again.
    pub writer: Option<(Id, ObjectView)>,
    pub local_writer: Option<emit_rir::LocalWriter>,
    pub pending: Option<escape::Pending>,
    pub virtual_receivers: BTreeMap<Id, VReg>,
    pub constructors: BTreeMap<usize, Id>,
    pub bounded: BTreeSet<usize>,
    pub limits: BTreeMap<usize, emit_rir::ElementRange>,
    pub masks: BTreeMap<(u32, u32), (VReg, VReg)>,
    pub offsets: BTreeMap<(u32, u64), VReg>,
    pub poll: Option<(VReg, VReg)>,
    pub counted_poll: Option<emit_rir::CountedPoll>,
    pub literals: Option<(u32, BTreeMap<u64, Value>)>,
}

#[derive(Clone, Copy)]
pub(super) struct Element {
    pub address: VReg,
    /// Boxed bits for an ordinary slot, a decoded value for a typed view.
    pub value: VReg,
    pub word: Option<VReg>,
}

#[derive(Clone, Copy)]
pub(super) struct View {
    pub writable: bool,
    /// Wrapping displacement relative to the speculation sink.
    pub base: VReg,
    pub len: VReg,
    pub kind: u32,
    pub packed: bool,
}

impl Available {
    pub fn copy_fields(&mut self, source: &Self, from: Id, to: Id) {
        for &(_, shape) in source.shapes.range((from, 0)..=(from, usize::MAX)) {
            self.shapes.insert((to, shape));
        }
        for (&(_, slot), &v) in source.slots.range((from, 0)..=(from, u16::MAX)) {
            self.slots.insert((to, slot), v);
        }
        for (&(_, key), &v) in source.groups.range((from, 0)..=(from, usize::MAX)) {
            self.groups.insert((to, key), v);
        }
        for (&(_, key), &v) in source.named.range((from, 0)..=(from, u32::MAX)) {
            self.named.insert((to, key), v);
        }
    }

    /// Only copied cell contents and checks cross a branch. A receiver
    /// SSA name from a predecessor becomes a new block argument here.
    pub fn incoming(block: &BasicBlock, previous: &[Self]) -> Self {
        let mut av = Self::default();
        let edges = match &block.entry {
            Entry::Edge(i) => std::slice::from_ref(i),
            Entry::Join(edges) => edges,
            _ => return av,
        };
        // At a loop header the latch has not been emitted. Forward joins
        // retain only checks and identical value copies on every edge.
        if edges.iter().any(|&i| i >= previous.len()) { return av; }
        let source = &previous[edges[0]];
        av.epoch = source.epoch;
        av.realm = source.realm;
        av.copy_fields(source, 0, 0);
        for phi in &block.phis { av.copy_fields(source, phi.inputs[0], phi.id); }
        for n in &block.nodes {
            if let Some(&v) = source.preloaded.get(&n.result) { av.preloaded.insert(n.result, v); }
        }
        for (i, &edge) in edges.iter().enumerate().skip(1) {
            let other = &previous[edge];
            let incoming = |id| if id == 0 { 0 } else {
                block.phis.iter().find(|p| p.id == id).unwrap().inputs[i]
            };
            av.epoch &= other.epoch;
            av.realm &= other.realm;
            av.shapes.retain(|&(id, shape)| other.shapes.contains(&(incoming(id), shape)));
            av.slots.retain(|&(id, slot), v| other.slots.get(&(incoming(id), slot)) == Some(v));
            av.groups.retain(|&(id, key), v| other.groups.get(&(incoming(id), key)) == Some(v));
            av.named.retain(|&(id, key), v| other.named.get(&(incoming(id), key)) == Some(v));
            av.preloaded.retain(|id, v| other.preloaded.get(id) == Some(v));
        }
        av
    }

    pub fn kill(&mut self, n: &Node) {
        let effects = n.effects;
        if effects & CHANGE_PROTO != 0 { self.epoch = false; }
        if effects & !SAFEPOINT != 0 { self.named.clear(); }
        if effects & SAFEPOINT != 0 { self.realm = false; }
        if effects & (CHANGE_SHAPE | CHANGE_PROTO) != 0 { self.shapes.clear(); }
        if effects & (WRITE_SLOT | CHANGE_SHAPE | CHANGE_PROTO) != 0 {
            self.constructors.clear();
            self.groups.clear();
            if let Op::Property(Property::Own { slot, write: true, .. }) = n.op {
                self.slots.retain(|&(_, old), _| old != slot);
            } else if !self.virtual_receivers.is_empty() && matches!(n.op, Op::Inline(_)) {
                // In a proven region an inlined producer can only
                // write its own fresh result. No virtual alias escapes.
                self.slots.retain(|&(id, _), _| self.virtual_receivers.contains_key(&id));
            } else {
                self.slots.clear();
            }
            self.preloaded.clear();
            self.plain_probe = None;
        }
        // An ordinary element overwrite consumes its own address before
        // clearing the cache. Calls can write through any other alias.
        if effects != 0 && (n.site.insn.op != Opcode::SetElem || effects != WRITE_ELEMENT) {
            self.elements.clear();
        }
        if !matches!(n.op, Op::Bytecode | Op::Property(Property::Own { .. })) || effects & !WRITE_SLOT != 0 {
            self.local_writer = None;
        }
        if effects & (CHANGE_LENGTH | SAFEPOINT) != 0 {
            self.views.clear();
            self.bounded.clear();
            self.limits.clear();
            self.masks.clear();
            self.offsets.clear();
        }
    }
}

impl BasicBlock {
    /// Only one invariant object and machine arithmetic. No other lookup
    /// may reborrow its page between acquiring the write view and exiting.
    pub fn field_loop(&self, id: Id) -> bool {
        use Opcode::*;
        (id == 0 || self.invariant(id)) && self.nodes.iter().all(|n| match n.op {
            Op::Property(Property::Own { .. }) => n.receiver() == id,
            Op::Bytecode => matches!(n.site.insn.op, Mov | LoadConst | LoadI16 | LoadSpecial
                | Add | Sub | Mul | Div | Rem | Neg | IncDec | AddI8 | AddK | BitAnd | BitOr
                | BitXor | BitImm | BitAndK | Shl | Shr | UShr | IncJmpBackLt | IncJmpBackLe
                | DecJmpBackGe0 | JmpBack),
            _ => false,
        })
    }

    pub fn invariant(&self, id: Id) -> bool {
        self.phis.iter().any(|phi| phi.id == id && self.out[phi.reg] == id)
    }
}
