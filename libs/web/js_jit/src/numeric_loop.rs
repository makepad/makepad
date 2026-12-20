//! Speculative numeric loops. The ordinary lowering stays reachable
//! at every PC, including OSR. A fast iteration cannot run script or grow the heap.
//! Start a recovery region at the header, after each store and at every
//! forward join. A failed guard can replay the pure prefix of its region
//! without repeating a write or a fuel tick.
use super::*;
use std::collections::BTreeMap;

fn bit(r: u32) -> u64 { 1 << r }

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Needs {
    numbers: u64,
    ints: u64,
    arrays: u64,
    writable: u64,
    objects: u64,
}

impl Needs {
    fn number(&mut self, r: u32, integer: bool) {
        self.numbers |= bit(r);
        if integer { self.ints |= bit(r); }
    }

    fn array(&mut self, r: u32, write: bool) {
        self.arrays |= bit(r);
        if write { self.writable |= bit(r); }
    }

    fn kill(&mut self, writes: u64) {
        self.numbers &= !writes;
        self.ints &= !writes;
        self.arrays &= !writes;
        self.writable &= !writes;
        self.objects &= !writes;
    }

    fn merge(&mut self, other: Self) {
        self.numbers |= other.numbers;
        self.ints |= other.ints;
        self.arrays |= other.arrays;
        self.writable |= other.writable;
        self.objects |= other.objects;
    }
}

#[derive(Clone, Default)]
struct Join {
    needs: Needs,
    block: Option<u32>,
    locals: Vec<(usize, Value)>,
}

#[derive(Clone)]
pub(super) struct Plan<'a> {
    sites: &'a [Site],
    inputs: Needs,
    /// Integer results needed for indexing, bit arithmetic and counters.
    integer: Vec<bool>,
    low_word: Vec<bool>,
    objects: Vec<bool>,
    writes_fields: bool,
    carried: u64,
    written: u64,
    joins: BTreeMap<usize, Join>,
}

impl<'a> Plan<'a> {
    fn analyze(code: &FunctionBytecode, flow: &Flow, sites: &'a [Site]) -> Option<Self> {
        use Opcode::*;
        let end = sites.last()?;
        let mut written = 0;
        let mut joins = BTreeMap::<usize, Join>::new();
        let mut fallthrough = true;
        for site in sites {
            if !fallthrough && !joins.contains_key(&site.pc) { return None; }
            fallthrough = site.insn.op != Jmp;
            if let Some((ic, _)) = prop_ic_site(&site.insn) {
                if code.ic_atoms[ic as usize].as_index().is_some() { return None; }
            }
            if let Some(to) = site.target().filter(|_| site.pc != end.pc) {
                if to < site.next || to > end.next { return None; }
                if to != end.next { joins.entry(to).or_default(); }
            }
            written |= verify::writes(&site.insn);
        }
        let carried = written & flow.live(sites[0].pc)?;
        let mut inputs = Needs { numbers: carried, ..Needs::default() };
        let mut integer = vec![false; sites.len()];
        let mut objects = vec![false; sites.len()];
        let writes_fields = sites.iter().any(|s| matches!(s.insn.op, SetPropIC | SetThisPropIC));
        // Follow integer consumers back through copies and arithmetic, including
        // the loop-carried definitions. All other arithmetic can use doubles.
        loop {
            let mut need = inputs;
            for ((site, word), object) in sites.iter().zip(&mut integer).zip(&mut objects).rev() {
                let Insn { op, a, b: x, c: y } = site.insn;
                if let Some(to) = site.target().filter(|_| site.pc != end.pc) {
                    if op == Jmp { need = Needs::default(); }
                    if to != end.next { need.merge(joins[&to].needs); }
                }
                let after = need;
                need.kill(verify::writes(&site.insn));
                *word = a < MAX_TRACKED_REGS as u32 && after.ints & bit(a) != 0;
                *object = a < MAX_TRACKED_REGS as u32 && after.objects & bit(a) != 0;
                match op {
                    IncJmpBackLt | IncJmpBackLe if site.pc == end.pc && a != x => {
                        need.number(a, true);
                        need.number(x, true);
                    }
                    DecJmpBackGe0 if site.pc == end.pc => need.number(a, true),
                    JmpBack if site.pc == end.pc => {}
                    Jmp => {}
                    JmpTrue | JmpFalse => need.number(a, false),
                    JmpFalseLt | JmpFalseLe | JmpFalseGt | JmpFalseGe
                    | JmpFalseEq | JmpFalseNeq | JmpFalseStrictEq | JmpFalseStrictNeq => {
                        need.number(a, false);
                        need.number(x, false);
                    }
                    Mov | Convert if op == Mov || y == u32::from(convert::CHECK_DEFINED) => {
                        // Propagate the use before assigning the destination.
                        // Both admitted representations are non-nullish, so
                        // CHECK_DEFINED is an identity even for a self-copy.
                        if after.arrays & bit(a) != 0 {
                            need.array(x, after.writable & bit(a) != 0);
                        } else if *object {
                            need.objects |= bit(x);
                        } else {
                            need.number(x, *word);
                        }
                    }
                    // A lexical initialization often starts with an unused
                    // TDZ write, immediately overwritten by its initializer.
                    LoadSpecial if x == u32::from(special::HOLE) && flow.live(site.next)? & bit(a) == 0 => {}
                    LoadI16 | LoadConst | GetUpval => {}
                    // A field store could alias a binding on the global object.
                    GetGlobalIC if !writes_fields && after.writable & bit(a) == 0 => {
                        *object = after.arrays & bit(a) != 0;
                    }
                    Add | Sub | Mul | Div | Rem | BitAnd | BitOr | BitXor | Shl | Shr | UShr => {
                        if op == Div && *word { return None; }
                        *word |= !matches!(op, Add | Sub | Mul | Div);
                        need.number(x, *word);
                        need.number(y, *word);
                    }
                    AddK | AddI8 | BitImm | BitAndK | Neg | IncDec => {
                        *word |= matches!(op, BitImm | BitAndK | IncDec);
                        need.number(x, *word);
                    }
                    GetElem => {
                        need.array(x, false);
                        need.number(y, true);
                    }
                    // Field rows are checked before the first iteration.
                    // No operation in the loop may replace the receiver.
                    GetPropIC if written & bit(x) == 0 => {}
                    GetPropIC => need.objects |= bit(x),
                    GetThisPropIC => {}
                    SetPropIC if written & bit(a) == 0 => need.number(x, false),
                    SetThisPropIC => need.number(a, false),
                    SetElem => {
                        need.array(a, true);
                        need.number(x, true);
                        need.number(y, false);
                    }
                    ToElemKey => {
                        need.array(x, false);
                        need.number(y, true);
                    }
                    _ => return None,
                }
                if let Some(join) = joins.get_mut(&site.pc) {
                    // A join can resume ordinary code at this PC, including
                    // when only a handler or loop exit reads a changed local.
                    need.numbers |= written & flow.live(site.pc)?;
                    join.needs = need;
                }
                if need.arrays & need.numbers != 0 || need.objects & (need.arrays | need.numbers) != 0 { return None; }
                if after.objects & verify::writes(&site.insn) != 0 && !matches!(op, GetElem | Mov | Convert) {
                    return None;
                }
                // Arrays must come from an invariant receiver through copies.
                if after.arrays & verify::writes(&site.insn) != 0 && !matches!(op, Mov | Convert | GetGlobalIC) {
                    return None;
                }
            }
            need.numbers |= carried;
            if need.arrays & (written | need.numbers) != 0 || need.objects != 0 { return None; }
            if inputs == need { break; }
            inputs = need;
        }
        for r in regs(inputs.numbers) {
            if let Some(k) = code.const_reg(r as u32) {
                if !k.is_number() || (inputs.ints >> r & 1 != 0 && !k.is_int()) { return None; }
            }
        }
        for (site, &word) in sites.iter().zip(&integer) {
            let Insn { op, b: x, c: y, .. } = site.insn;
            let index = match op {
                LoadConst => x,
                AddK | BitAndK => y,
                _ => continue,
            };
            let k = code.consts[index as usize];
            if !k.is_number() || (word && !k.is_int()) { return None; }
        }
        let low_word = if sites.iter().any(|s| s.insn.op == Mul) {
            Self::low_words(code, flow, sites, &integer, |pc| joins.contains_key(&pc))?
        } else { vec![false; sites.len()] };
        Some(Self { sites, inputs, integer, low_word, objects, writes_fields, carried, written, joins })
    }

    /// Products and sums feeding only bit operations can use wrapping
    /// arithmetic if every intermediate is exact in binary64. First bound
    /// magnitudes, then require a full value at each observable use and
    /// recovery boundary. A failed guard replays the entire pure region.
    pub(super) fn low_words(code: &FunctionBytecode, flow: &Flow, sites: &[Site], integer: &[bool],
        join: impl Fn(usize) -> bool) -> Option<Vec<bool>>
    {
        use Opcode::*;
        let mut low = vec![false; sites.len()];
        const WORD: u64 = 1 << 31;
        let mut bounds = [WORD; MAX_TRACKED_REGS];
        for (i, site) in sites.iter().enumerate() {
            if join(site.pc) { bounds.fill(WORD); }
            let Insn { op, a, b, c } = site.insn;
            let bound = match op {
                BitAndK => code.consts[c as usize].as_int().map_or(WORD, |k| k as u32 as u64),
                BitImm => match bit_operands(c) {
                    (Shr, k) => WORD >> (k & 31),
                    (BitAnd, k) if k >= 0 => k as u64,
                    _ => WORD,
                },
                Add | Sub => bounds[b as usize] + bounds[c as usize],
                Mul => bounds[b as usize].saturating_mul(bounds[c as usize]),
                _ => WORD,
            };
            for r in regs(verify::writes(&site.insn)) { bounds[r] = WORD; }
            if integer[i] && bound <= 1 << 53 {
                bounds[a as usize] = bound;
                low[i] = matches!(op, Add | Sub | Mul);
            }
        }
        let mut exact = 0;
        for (site, low) in sites.iter().zip(&mut low).rev() {
            let (reads, writes) = verify::effects(&site.insn)?;
            *low &= exact & writes == 0;
            exact &= !writes;
            let op = site.insn.op;
            if !*low && !matches!(op, BitAnd | BitOr | BitXor | Shl | Shr | UShr | BitAndK | BitImm) {
                exact |= reads;
            }
            if site.target().is_some() || join(site.pc) || matches!(op, SetElem | SetPropIC | SetThisPropIC) {
                exact |= flow.live(site.pc)?;
            }
        }
        Some(low)
    }
}

/// A value is either a signed machine word, a double or a checked view of
/// an invariant receiver. No view is live across a helper or a safepoint.
#[derive(Clone, Copy)]
pub(super) enum Value {
    Word(VReg),
    Double(VReg),
    Object { object: VReg },
    Array { object: VReg, data: VReg, len: VReg, kind: VReg },
}

impl Value {
    pub(super) fn word(self) -> VReg {
        let Self::Word(v) = self else { unreachable!("integer use propagated to definition") };
        v
    }

    pub(super) fn double(self, b: &mut Builder<'_>) -> VReg {
        match self {
            Self::Double(v) => v,
            Self::Word(i) => b.conv(Conv::IntToF(I64, true), Cls::F64, i),
            Self::Array { .. } | Self::Object { .. } => unreachable!("numeric use excludes objects"),
        }
    }

    fn boxed(self, b: &mut Builder<'_>) -> VReg {
        match self {
            Self::Double(v) => b.box_float(v),
            Self::Word(i) => b.boxed(i),
            Self::Array { object, .. } | Self::Object { object, .. } => object,
        }
    }
}

type Values = [Option<Value>; MAX_TRACKED_REGS];

/// Common inputs of every specialization. Only representation guards in
/// the preheader can select a different body. After the first iteration
/// every side exit resumes the original instructions.
struct LoopInputs<'a> {
    entry: Values,
    invariants: &'a [Value],
    fields: &'a [(VReg, VReg, Option<usize>, Option<Value>)],
    writer: Option<VReg>,
    induction: Option<(VReg, VReg)>,
    countdown: bool,
    fallback: u32,
}

#[derive(Clone, Copy, PartialEq)]
enum Storage {
    Mixed,
    Ordinary,
    Typed,
}

#[derive(Clone, Copy)]
struct Loaded {
    value: Value,
    address: Option<VReg>,
}

/// Array data, lengths and kinds are loop invariants. Values read through
/// those views are only reusable until the next store (which may alias any
/// receiver), or until another control-flow path joins the current one.
struct LoopState {
    storage: Storage,
    preheader: u32,
    fallback: u32,
    induction: Option<(VReg, VReg)>,
    literals: BTreeMap<u64, Value>,
    bounded: BTreeSet<u32>,
    checked: BTreeMap<(u32, bool), VReg>,
    loads: BTreeMap<(u32, u32), Loaded>,
}

impl Join {
    /// Only forward edges arrive here. The new registers cannot be sources
    /// of any incoming copy, even when two locals exchange places.
    fn incoming(&self, b: &mut Builder<'_>, values: &Values) {
        for &(r, dst) in &self.locals {
            let src = values[r].expect("live on edge");
            match dst {
                Value::Word(v) => b.mov(v, src.word()),
                Value::Double(v) => {
                    let f = src.double(b);
                    b.mov(v, f);
                }
                Value::Array { .. } | Value::Object { .. } => unreachable!("numeric join"),
            }
        }
        b.jump(self.block.unwrap());
    }
}

impl Builder<'_> {
    pub(super) fn unbox_number(&mut self, v: VReg, word: bool, slow: u32) -> Value {
        if word {
            // Compare just the complete tag word. Both the shift count
            // and the tag then fit in machine instruction immediates.
            let shift = TAG_FULL.trailing_zeros();
            let tag = self.imm(IOp::Shr, v, shift.into());
            self.guard_cmpi(Cond::Eq, tag, TAG_INT32 >> shift, slow);
            Value::Word(self.conv(Conv::IntToInt(I32), Cls::I, v))
        } else {
            Value::Double(self.float_core(v, Some(slow)))
        }
    }

    fn loop_view(&mut self, object: VReg, write: bool, slow: u32) -> Value {
        let view = self.view(self.dense.expect("loop with element accesses"), object);
        let field = if write { offset_of!(DenseView, write_len) } else { offset_of!(DenseView, read_len) };
        let direct = self.f.block();
        let done = self.f.block();
        let len = self.load(view, field, 4);
        self.guard_cmpi(Cond::Ne, len, 0, direct);
        let receiver = self.load(view, offset_of!(DenseView, receiver), 8);
        self.guard_cmp(Cond::Eq, false, receiver, object, direct);
        let data = self.load(view, offset_of!(DenseView, elements), 8);
        let kind = self.load(view, offset_of!(DenseView, kind), 4);
        self.jump(done);
        // Two invariant receivers may hash to the same slot. A dense array
        // can supply its storage directly, without displacing another view.
        self.bb = direct;
        let (ptr, n) = self.ordinary_storage(object, write, false, slow);
        self.mov(data, ptr);
        self.mov(len, n);
        self.emit(Inst::Iconst(kind, DenseView::ORDINARY.into()));
        self.jump(done);
        self.bb = done;
        Value::Array { object, data, len, kind }
    }

    fn loop_store(&mut self, addr: VReg, value: Value, typed: bool) {
        if !typed {
            let boxed = value.boxed(self);
            self.store(addr, 0, 8, boxed);
        } else if let Value::Word(v) = value {
            self.store(addr, 0, 4, v);
        } else {
            let f = value.double(self);
            let (_, bits) = self.canonical_bits(f);
            self.store(addr, 0, 8, bits);
        }
    }

    fn loop_element(&mut self, arrays: &mut LoopState, array: Value, idx: VReg, store: Option<Value>, word: bool, slow: u32) -> Value {
        let Value::Array { data, len, kind, .. } = array else { unreachable!("checked array") };
        let key = (data.0, idx.0);
        let prior = arrays.loads.get(&key).copied();
        if let Some(Loaded { value, address }) = prior {
            if matches!(value, Value::Word(_)) == word {
                let Some(v) = store else { return value };
                // Same live view and index, no intervening store or join.
                // Reuse the masked address, including its width dependency.
                if let Some(addr) = address {
                    self.loop_store(addr, v, arrays.storage == Storage::Typed);
                    arrays.loads.clear();
                    return v;
                }
            }
        }
        // All views and the upper bound are defined before the header. Each
        // receiver must be dense or have a compatible typed representation.
        std::mem::swap(&mut self.bb, &mut arrays.preheader);
        let len = *arrays.checked.entry((kind.0, word)).or_insert_with(|| {
            let expected = if word { DenseView::INT32 } else { DenseView::FLOAT64 };
            let valid = match arrays.storage {
                Storage::Typed => self.cmpi(Cond::Eq, kind, expected.into()),
                Storage::Ordinary => self.cmpi(Cond::Eq, kind, DenseView::ORDINARY.into()),
                Storage::Mixed => {
                    let typed = self.cmpi(Cond::Eq, kind, expected.into());
                    let dense = self.cmpi(Cond::Eq, kind, DenseView::ORDINARY.into());
                    self.alu(IOp::Or, U64, typed, dense)
                }
            };
            // A mispredicted width guard must force the index comparison
            // false. Mixed accesses mask each individual width below.
            let extent = if arrays.storage == Storage::Mixed { len } else {
                let zero = self.int(0);
                let mask = self.alu(IOp::Sub, U64, zero, valid);
                self.alu(IOp::And, U64, len, mask)
            };
            self.guard(valid, arrays.fallback);
            extent
        });
        let range = arrays.induction.filter(|&(i, _)| i == idx);
        if let Some((_, limit)) = range {
            if arrays.bounded.insert(len.0) {
                self.guard_cmp(Cond::Le, false, limit, len, arrays.fallback);
            }
        }
        std::mem::swap(&mut self.bb, &mut arrays.preheader);
        let inside = self.cmp(Cond::Lt, false, idx, len);
        if range.is_none() && prior.is_none() {
            self.guard(inside, slow);
        }
        let out = self.f.vreg(if word { Cls::I } else { Cls::F64 });
        let mut address = None;
        let split = if arrays.storage == Storage::Mixed {
            let typed = self.f.block();
            self.guard_cmpi(Cond::Eq, kind, DenseView::ORDINARY.into(), typed);
            Some((typed, self.f.block()))
        } else { None };
        if arrays.storage != Storage::Typed {
            let safe = if split.is_none() { inside } else {
                let ordinary = self.cmpi(Cond::Eq, kind, DenseView::ORDINARY.into());
                self.alu(IOp::And, U64, inside, ordinary)
            };
            let (data, idx) = self.masked_index(data, idx, safe);
            let offset = self.imm(IOp::Shl, idx, 3);
            let addr = self.alu(IOp::Add, U64, data, offset);
            if let Some(value) = store {
                if prior.is_none() {
                    let bits = self.load(addr, 0, 8);
                    self.guard_present(bits, slow);
                }
                self.loop_store(addr, value, false);
            } else {
                if split.is_none() { address = Some(addr); }
                // The numeric guard also rejects holes.
                let bits = self.load(addr, 0, 8);
                let value = self.unbox_number(bits, word, slow);
                let v = if word { value.word() } else { value.double(self) };
                self.mov(out, v);
            }
        }
        if let Some((typed, done)) = split {
            self.jump(done);
            self.bb = typed;
        }
        if arrays.storage != Storage::Ordinary {
            let safe = if split.is_none() { inside } else {
                let expected = if word { DenseView::INT32 } else { DenseView::FLOAT64 };
                let typed = self.cmpi(Cond::Eq, kind, expected.into());
                self.alu(IOp::And, U64, inside, typed)
            };
            let (data, idx) = self.masked_index(data, idx, safe);
            let offset = self.imm(IOp::Shl, idx, if word { 2 } else { 3 });
            let addr = self.alu(IOp::Add, U64, data, offset);
            if split.is_none() { address = Some(addr); }
            if let Some(value) = store {
                self.loop_store(addr, value, true);
            } else if word {
                self.emit(Inst::Load(Mem::Int(4, true), out, addr, 0));
            } else {
                self.emit(Inst::Load(Mem::F64, out, addr, 0));
            }
        }
        if let Some((_, done)) = split {
            self.jump(done);
            self.bb = done;
        }
        let value = if word { Value::Word(out) } else { Value::Double(out) };
        if store.is_some() {
            arrays.loads.clear();
        } else {
            arrays.loads.insert(key, Loaded { value, address });
        }
        value
    }

    pub(super) fn loop_binary(&mut self, op: Opcode, l: Value, r: Value, word: bool, slow: u32) -> Value {
        use Opcode::*;
        if !word {
            let (x, y) = (l.double(self), r.double(self));
            let out = self.f.vreg(Cls::F64);
            if op == Neg {
                self.emit(Inst::FUnary(FUn::Neg, true, out, y));
            } else {
                let f = match op { Add => FOp::Add, Sub => FOp::Sub, Mul => FOp::Mul, _ => FOp::Div };
                self.emit(Inst::FBin(f, true, out, x, y));
            }
            return Value::Double(out);
        }
        let (x, y) = (l.word(), r.word());
        let v = match op {
            Add | Sub | Mul | Neg => {
                let alu = match op { Add => IOp::Add, Mul => IOp::Mul, _ => IOp::Sub };
                let z = self.alu(alu, I64, x, y);
                self.guard_word(op, x, y, z, slow);
                z
            }
            Rem => self.word_rem(x, y, slow),
            _ => {
                let result = self.bit_word(op, x, y);
                if op == UShr {
                    self.guard_cmpi(Cond::Le, result, i32::MAX as u64, slow);
                }
                // bit_word already sign-extends signed operations. Only
                // the unsigned left shift can still have bit 31 set.
                if op == Shl { self.conv(Conv::IntToInt(I32), Cls::I, result) } else { result }
            }
        };
        Value::Word(v)
    }

    fn loop_spill(&mut self, values: &Values, set: u64) {
        for r in regs(set) {
            let v = values[r].expect("live loop value").boxed(self);
            self.put(r as u32, v);
        }
    }

    fn loop_exit(&mut self, values: &Values, set: u64, to: u32) -> u32 {
        if set == 0 { return to; }
        let saved = self.bb;
        let exit = self.f.block();
        self.bb = exit;
        self.loop_spill(values, set);
        self.jump(to);
        self.bb = saved;
        exit
    }

    pub(super) fn loop_constant(&mut self, value: JsValue) -> Value {
        if let Some(i) = value.as_int() {
            return Value::Word(self.blinded(i64::from(i) as u64));
        }
        let bits = self.blinded(value.bits());
        Value::Double(self.conv(Conv::BitsToF(true), Cls::F64, bits))
    }

    fn invariant_literal(&mut self, state: &mut LoopState, value: JsValue) -> Value {
        *state.literals.entry(value.bits()).or_insert_with(|| {
            // Unblind each distinct literal once on the way into the loop.
            std::mem::swap(&mut self.bb, &mut state.preheader);
            let v = self.loop_constant(value);
            std::mem::swap(&mut self.bb, &mut state.preheader);
            v
        })
    }

    /// Guard an unsampled scalar binding only where it is used. It
    /// might be reached solely on an untaken side of the loop.
    fn local_global_guard(&self, ic: u32, object: bool) -> bool {
        !object && self.profile.is_some_and(|p| p.cold(ic as u16))
    }

    fn numeric_loop(&mut self, plan: Plan<'_>) {
        use Opcode::*;
        let Plan { sites, inputs, ref integer, ref objects, writes_fields, written, .. } = plan;
        let last = *sites.last().unwrap();
        let fallback = self.f.block();
        let mut values: Values = [None; MAX_TRACKED_REGS];
        for r in regs(inputs.arrays) {
            let obj = self.local(r as u32);
            values[r] = Some(self.loop_view(obj, inputs.writable >> r & 1 != 0, fallback));
        }
        for r in regs(inputs.numbers) {
            let v = self.read(r as u32);
            let word = inputs.ints >> r & 1 != 0;
            let number = match v.k {
                Some(k) => self.loop_constant(k),
                None => self.unbox_number(v.v, word, fallback),
            };
            values[r] = Some(number);
        }
        // No callback can mutate an outer binding until the next safepoint.
        // Field writes only overwrite existing inline data. Check each site's
        // first way against the running receiver. Keep receiver IDs across
        // stores. Only a guarded displacement allows forwarding a value.
        let mut invariants = Vec::new();
        let mut receivers = BTreeMap::new();
        let mut fields = Vec::new();
        for ((site, &word), &object) in sites.iter().zip(integer).zip(objects) {
            if site.insn.op == GetUpval {
                let at = self.captured(site.insn.b, false);
                let v = self.load(at, 0, 8);
                invariants.push(self.unbox_number(v, word, fallback));
            }
            if site.insn.op == GetGlobalIC && !self.local_global_guard(site.insn.b, object) {
                let binding = self.global_value(site.insn.b, fallback);
                let value = if object {
                    self.loop_view(binding, false, fallback)
                } else {
                    self.unbox_number(binding, word, fallback)
                };
                invariants.push(value);
            }
            let Some((ic, access)) = prop_ic_site(&site.insn) else { continue };
            let receiver = match site.insn.op {
                GetPropIC if written & bit(site.insn.b) != 0 => continue,
                GetPropIC => Some(site.insn.b),
                SetPropIC => Some(site.insn.a),
                _ => None,
            };
            let (bits, header) = *receivers.entry(receiver).or_insert_with(|| {
                let bits = if let Some(r) = receiver { self.local(r) } else { self.below(1) };
                let obj = self.object(bits, fallback);
                (bits, self.load(obj, 0, 8))
            });
            let (mask, expected) = match access {
                PropAccess::Get => (JIT_READ_MASK, JitAccess::Own),
                PropAccess::Set => (JIT_WRITE_MASK, JitAccess::SetOwn),
                PropAccess::Define => unreachable!("no new properties in numeric loops"),
            };
            let row = self.imm(IOp::Add, self.ics, (ic as usize * JIT_IC_WAYS * size_of::<JitMonoIc>()) as u64);
            let key = self.load(row, offset_of!(JitMonoIc, key), 8);
            let masked = self.imm(IOp::And, header, mask);
            self.guard_cmp(Cond::Eq, false, masked, key, fallback);
            let kind = self.load(row, offset_of!(JitMonoIc, access), 4);
            self.guard_cmpi(Cond::Eq, kind, expected as u64, fallback);
            let slot = self.load(row, offset_of!(JitMonoIc, slot), 8);
            let offset = self.profile.and_then(|p| p.inline_offset(ic));
            if let Some(expected) = offset {
                self.guard_cmpi(Cond::Eq, slot, expected as u64, fallback);
            } else if access == PropAccess::Set {
                let index = self.imm(IOp::Sub, slot, INLINE_SLOTS_OFFSET as u64);
                let inside = self.cmpi(Cond::Lt, index, (INLINE_SLOTS * size_of::<JsValue>()) as u64);
                self.guard(inside, fallback);
                let low = self.imm(IOp::And, index, size_of::<JsValue>() as u64 - 1);
                let aligned = self.cmpi(Cond::Eq, low, 0);
                self.guard(aligned, fallback);
            }
            let invariant = (!writes_fields).then(|| {
                let obj = self.object(bits, fallback);
                let at = self.alu(IOp::Add, U64, obj, slot);
                let v = self.load(at, 0, 8);
                self.unbox_number(v, word, fallback)
            });
            fields.push((bits, slot, offset, invariant));
        }
        // A page read through its owner could invalidate the write view
        // even without a call. Require every property to have a checked
        // row on this same receiver. Exclude arrays and dynamic objects.
        // Captures are already copied above. Side exits leave this loop
        // before any further lookup, and reentry reacquires the barrier.
        let sole_receiver = writes_fields && receivers.len() == 1 && inputs.arrays == 0
            && !objects.contains(&true)
            && sites.iter().all(|s| s.insn.op != GetPropIC || written & bit(s.insn.b) == 0);
        let writer = sole_receiver.then(|| {
            let &(bits, _) = receivers.values().next().unwrap();
            self.object_view(bits, true, fallback).object
        });
        let entry = values;
        // A nonnegative counter strictly below an invariant int32 limit
        // can neither turn negative nor overflow on the final increment.
        let mut induction = None;
        if last.insn.op == IncJmpBackLt && inputs.arrays != 0 {
            let Insn { a, b, .. } = last.insn;
            if sites[..sites.len() - 1].iter().all(|s| verify::writes(&s.insn) & (bit(a) | bit(b)) == 0) {
                let i = entry[a as usize].unwrap().word();
                let limit = entry[b as usize].unwrap().word();
                let zero = self.int(0);
                self.guard_cmp(Cond::Ge, true, i, zero, fallback);
                self.guard_cmp(Cond::Lt, true, i, limit, fallback);
                induction = Some((i, limit));
            }
        }
        // After the first successful countdown test the carried input
        // is nonnegative. Only its initial decrement could underflow.
        let countdown = last.insn.op == DecJmpBackGe0
            && sites[..sites.len() - 1].iter().all(|s| verify::writes(&s.insn) & bit(last.insn.a) == 0);
        if countdown {
            let i = entry[last.insn.a as usize].unwrap().word();
            let fits = self.cmpi(Cond::Ne, i, i32::MIN as u64);
            self.guard(fits, fallback);
        }
        let shared = LoopInputs { entry, invariants: &invariants, fields: &fields, writer, induction, countdown, fallback };
        // In a straight-line kernel with several arrays, checking each
        // representation once also keeps kind registers out of the loop.
        // Keep the array views and barriers common to both preheaders.
        if inputs.arrays.count_ones() > 1 && inputs.writable != 0
            && plan.joins.is_empty() && !objects.contains(&true)
        {
            let typed = self.f.block();
            self.loop_body(plan.clone(), &shared, Storage::Ordinary, typed);
            self.bb = typed;
            self.loop_body(plan, &shared, Storage::Typed, fallback);
        } else {
            self.loop_body(plan, &shared, Storage::Mixed, fallback);
        }
        self.bb = fallback;
    }

    fn loop_body(&mut self, plan: Plan<'_>, shared: &LoopInputs<'_>, storage: Storage, other: u32) {
        use Opcode::*;
        let Plan { sites, integer, low_word, objects, carried, written, mut joins, .. } = plan;
        let LoopInputs { entry, invariants, fields, writer, induction, countdown, fallback } = *shared;
        let last = *sites.last().unwrap();
        let mut values = entry;
        let mut invariants = invariants.iter().copied();
        let mut fields = fields.iter().copied();
        let mut stored = BTreeMap::new();
        let mut arrays = LoopState {
            storage,
            preheader: self.bb,
            fallback: other,
            induction,
            literals: BTreeMap::new(),
            bounded: BTreeSet::new(),
            checked: BTreeMap::new(),
            loads: BTreeMap::new(),
        };
        let header = self.f.block();
        self.bb = header;
        let mut dirty = carried;
        let mut slow = self.loop_exit(&values, dirty, fallback);
        let mut taken = None;
        let mut fallthrough = true;
        for (i, ((site, word), object)) in sites.iter().zip(integer).zip(objects).enumerate() {
            let Insn { op, a, b, c } = site.insn;
            if let Some(join) = joins.get(&site.pc) {
                arrays.loads.clear();
                stored.clear();
                if fallthrough { join.incoming(self, &values); }
                self.bb = join.block.unwrap();
                values = entry;
                for &(r, dst) in &join.locals { values[r] = Some(dst); }
                dirty = written & self.live(site.pc);
                slow = self.loop_exit(&values, dirty, self.blocks[site.pc]);
            }
            fallthrough = op != Jmp;
            if let Some(to) = site.target().filter(|_| site.pc != last.pc) {
                let target = if let Some(join) = joins.get_mut(&to) {
                    if join.block.is_none() {
                        join.block = Some(self.f.block());
                        for r in regs(written & self.live(to)) {
                            let dst = if join.needs.ints & bit(r as u32) != 0 {
                                Value::Word(self.f.vreg(Cls::I))
                            } else {
                                Value::Double(self.f.vreg(Cls::F64))
                            };
                            join.locals.push((r, dst));
                        }
                    }
                    let edge = self.f.block();
                    let saved = std::mem::replace(&mut self.bb, edge);
                    join.incoming(self, &values);
                    self.bb = saved;
                    edge
                } else {
                    self.loop_exit(&values, dirty & self.live(to), self.blocks[to])
                };
                if op == Jmp {
                    self.jump(target);
                } else {
                    let l = values[a as usize].unwrap();
                    let test = match op {
                        JmpFalse | JmpTrue => match l {
                            Value::Word(v) => self.cmpi(Cond::Ne, v, 0),
                            Value::Double(v) => {
                                let zero = self.f.vreg(Cls::F64);
                                self.emit(Inst::Fconst(zero, 0, true));
                                let ordered = self.fcmp(Cond::Eq, v, v);
                                let nz = self.fcmp(Cond::Ne, v, zero);
                                self.alu(IOp::And, U64, ordered, nz)
                            }
                            Value::Array { .. } | Value::Object { .. } => unreachable!("numeric test"),
                        },
                        _ => {
                            let cond = comparison_condition(op);
                            let r = values[b as usize].unwrap();
                            match (l, r) {
                                (Value::Word(x), Value::Word(y)) => self.cmp(cond, true, x, y),
                                _ => {
                                    let (l, r) = (l.double(self), r.double(self));
                                    self.fcmp(cond, l, r)
                                }
                            }
                        }
                    };
                    if op == JmpTrue {
                        let next = self.f.block();
                        self.term(Term::Branch(test, target, next));
                        self.bb = next;
                    } else {
                        self.guard(test, target);
                    }
                }
                continue;
            }
            let input = |r: u32| values[r as usize].expect("loop input");
            let result = match op {
                LoadSpecial => continue,
                LoadI16 => self.invariant_literal(&mut arrays, JsValue::from_i32(site.insn.offset())),
                LoadConst => self.invariant_literal(&mut arrays, self.code.consts[b as usize]),
                GetGlobalIC if self.local_global_guard(b, object) => {
                    let binding = self.global_value(b, slow);
                    self.unbox_number(binding, word, slow)
                }
                GetUpval | GetGlobalIC => invariants.next().unwrap(),
                GetPropIC if written & bit(b) != 0 => {
                    let Value::Object { object } = input(b) else { unreachable!("object input") };
                    let addr = self.object(object, slow);
                    let header = self.load(addr, 0, 8);
                    let key = self.imm(IOp::And, header, JIT_READ_MASK);
                    let hit = self.f.block();
                    let row = self.probe_rows(key, c as u16, hit, slow);
                    self.bb = hit;
                    let kind = self.load(row, offset_of!(JitMonoIc, access), 4);
                    self.guard_cmpi(Cond::Eq, kind, JitAccess::Own as u64, slow);
                    let slot = self.load(row, offset_of!(JitMonoIc, slot), 8);
                    let at = self.alu(IOp::Add, U64, addr, slot);
                    let v = self.load(at, 0, 8);
                    self.unbox_number(v, word, slow)
                }
                GetPropIC | GetThisPropIC => {
                    let (bits, slot, offset, invariant) = fields.next().unwrap();
                    if let Some(v) = invariant {
                        v
                    } else if let Some(&v) = offset.and_then(|at| stored.get(&(bits.0, at))) {
                        Value::Word(v)
                    } else {
                        let obj = writer.unwrap_or_else(|| self.object(bits, slow));
                        let at = self.alu(IOp::Add, U64, obj, slot);
                        let v = self.load(at, 0, 8);
                        self.unbox_number(v, word, slow)
                    }
                }
                Mov | Convert => input(b),
                ToElemKey => {
                    let index = input(c);
                    let Value::Array { data, .. } = input(b) else { unreachable!("checked array") };
                    let prior = arrays.loads.contains_key(&(data.0, index.word().0));
                    if !prior && !induction.is_some_and(|(i, _)| i == index.word()) {
                        self.guard_cmpi(Cond::Le, index.word(), i32::MAX as u64, slow);
                    }
                    index
                }
                GetElem if object => {
                    let Value::Array { data, len, kind, .. } = input(b) else { unreachable!("array input") };
                    let ordinary = self.cmpi(Cond::Eq, kind, DenseView::ORDINARY.into());
                    self.guard(ordinary, slow);
                    let index = input(c).word();
                    let inside = self.cmp(Cond::Lt, false, index, len);
                    let valid = self.alu(IOp::And, U64, inside, ordinary);
                    let (data, index) = self.masked_index(data, index, valid);
                    self.guard(inside, slow);
                    let offset = self.imm(IOp::Shl, index, 3);
                    let at = self.alu(IOp::Add, U64, data, offset);
                    let object = self.load(at, 0, 8);
                    // The checked lookup and header load belong together
                    // at the field access, after any intervening stores.
                    let tag = self.tag(object);
                    let is_object = self.cmpi(Cond::Eq, tag, TAG_OBJ);
                    self.guard(is_object, slow);
                    Value::Object { object }
                }
                GetElem => self.loop_element(&mut arrays, input(b), input(c).word(), None, word, slow),
                SetElem | SetPropIC | SetThisPropIC => {
                    if op == SetElem {
                        stored.clear();
                        let value = input(c);
                        self.loop_element(&mut arrays, input(a), input(b).word(), Some(value), matches!(value, Value::Word(_)), slow);
                    } else {
                        let value = input(if op == SetPropIC { b } else { a });
                        let boxed = value.boxed(self);
                        let (bits, slot, offset, _) = fields.next().unwrap();
                        let at = if let Some(obj) = writer {
                            self.alu(IOp::Add, U64, obj, slot)
                        } else {
                            let at = self.fast_host(FastHost::WriteInline, vec![bits, slot]);
                            self.guard_cmpi(Cond::Ne, at, 0, slow);
                            at
                        };
                        self.store(at, 0, 8, boxed);
                        // Different bases may alias. Only other displacements
                        // on this exact base are known to be disjoint.
                        stored.retain(|&(base, at), _| base == bits.0 && offset.is_some_and(|o| at != o));
                        if let (Value::Word(v), Some(offset)) = (value, offset) {
                            let signed = self.conv(Conv::IntToInt(I32), Cls::I, v);
                            stored.insert((bits.0, offset), signed);
                        }
                        arrays.loads.clear();
                    }
                    let resume = self.blocks[site.next];
                    slow = self.loop_exit(&values, dirty & self.live(site.next), resume);
                    continue;
                }
                Add | Sub | Mul if low_word[i] => {
                    let alu = match op { Add => IOp::Add, Sub => IOp::Sub, _ => IOp::Mul };
                    Value::Word(self.alu(alu, I32, input(b).word(), input(c).word()))
                }
                Add | Sub | AddK | AddI8 if word && self.mask_after(*site).is_some() => {
                    // Only the low word survives the following mask. Every
                    // sum of two int32s is exactly representable in a double.
                    let y = match op {
                        AddI8 => self.invariant_literal(&mut arrays, JsValue::from_i32(c as u8 as i8 as i32)).word(),
                        AddK => self.invariant_literal(&mut arrays, self.code.consts[c as usize]).word(),
                        _ => input(c).word(),
                    };
                    let alu = if op == Sub { IOp::Sub } else { IOp::Add };
                    Value::Word(self.alu(alu, I32, input(b).word(), y))
                }
                AddI8 | AddK | BitAndK | BitImm | Neg | IncDec => {
                    let left = input(b);
                    let (op, k) = arithmetic_constant(self.code, op, c).expect("constant arithmetic operand");
                    let right = self.invariant_literal(&mut arrays, k);
                    if op == Neg {
                        self.loop_binary(op, right, left, word, slow)
                    } else {
                        let z = self.loop_binary(op, left, right, word, slow);
                        if site.insn.op == IncDec && c >= u32::from(inc_dec::POST_INC) {
                            values[b as usize] = Some(z);
                            left
                        } else { z }
                    }
                }
                Add | Sub | Mul | Div | Rem | BitAnd | BitOr | BitXor | Shl | Shr | UShr => {
                    self.loop_binary(op, input(b), input(c), word, slow)
                }
                JmpBack => {
                    self.charge(slow);
                    continue;
                }
                IncJmpBackLt | IncJmpBackLe | DecJmpBackGe0 => {
                    let down = op == DecJmpBackGe0;
                    let step = self.invariant_literal(&mut arrays, JsValue::from_i32(1));
                    let z = if induction.is_some() {
                        Value::Word(self.alu(IOp::Add, I64, input(a).word(), step.word()))
                    } else if countdown {
                        Value::Word(self.alu(IOp::Sub, I64, input(a).word(), step.word()))
                    } else {
                        self.loop_binary(if down { Sub } else { Add }, input(a), step, true, slow)
                    };
                    let bound = if down { self.int(0) } else { input(b).word() };
                    let cond = match op { IncJmpBackLt => Cond::Lt, IncJmpBackLe => Cond::Le, _ => Cond::Ge };
                    taken = Some(self.cmp(cond, true, z.word(), bound));
                    z
                }
                _ => unreachable!("checked numeric loop"),
            };
            dirty |= verify::writes(&site.insn);
            values[a as usize] = Some(result);
        }
        if let Some(taken) = taken {
            let exit = self.loop_exit(&values, dirty & self.live(last.next), self.blocks[last.next]);
            // Incrementing loops pay even for the final test. A decrement
            // that terminates the loop skips its safepoint entirely.
            if last.insn.op == DecJmpBackGe0 {
                self.guard(taken, exit);
                self.charge(slow);
            } else {
                self.charge(slow);
                self.guard(taken, exit);
            }
        }
        // Parallel copy. A body can swap two carried values or assign the old
        // counter to another local, so gather the sources before any write.
        let mut moves = Vec::new();
        for r in regs(carried) {
            let src = values[r].unwrap();
            let (dst, src, cls) = match entry[r].unwrap() {
                Value::Word(v) => (v, src.word(), Cls::I),
                Value::Double(v) => (v, src.double(self), Cls::F64),
                Value::Array { .. } | Value::Object { .. } => unreachable!("numeric loop variable"),
            };
            let tmp = self.f.vreg(cls);
            self.mov(tmp, src);
            moves.push((dst, tmp));
        }
        for (dst, src) in moves { self.mov(dst, src); }
        self.jump(header);
        self.bb = arrays.preheader;
        let reborrow = writer.is_some() && self.f.blocks[header as usize..].iter()
            .flat_map(|b| &b.insts).any(|i| matches!(i, Inst::Call(..)));
        self.jump(if reborrow { fallback } else { header });
    }
}

/// Emit the preheader at the normal loop entry, leaving the original header
/// instruction to be lowered into its fallback block by the caller.
pub(super) fn headers(b: &mut Builder<'_>, flow: &Flow) -> Option<Vec<u32>> {
    if b.layout.frame_size > MAX_TRACKED_REGS { return None; }
    let mut lowering = None;
    let mut after_edge = 0;
    for (i, end) in flow.sites.iter().enumerate() {
        if !matches!(end.insn.op, Opcode::IncJmpBackLt | Opcode::IncJmpBackLe | Opcode::DecJmpBackGe0 | Opcode::JmpBack) {
            continue;
        }
        let Some(pc) = end.target() else { continue };
        // Reject enclosing loops before scanning their bodies, visiting
        // each candidate instruction once.
        let first = std::mem::replace(&mut after_edge, i + 1);
        if pc >= end.pc || pc < flow.sites[first].pc { continue; }
        let start = first + flow.sites[first..i].partition_point(|s| s.pc < pc);
        let sites = &flow.sites[start..=i];
        // Numeric plans can only read or write data fields. A trained
        // accessor would miss every preheader and repeat the body checks.
        if b.profile.is_some_and(|p| sites.iter().any(|s| prop_ic_site(&s.insn)
            .is_some_and(|(ic, _)| matches!(p.access(ic), Some(JitAccess::Getter | JitAccess::Setter)))))
        {
            continue;
        }
        let Some(plan) = Plan::analyze(b.code, flow, sites) else { continue };
        if b.dense.is_none() && (plan.inputs.arrays != 0 || sites.iter().zip(&plan.objects)
            .any(|(s, &obj)| obj && s.insn.op == Opcode::GetGlobalIC)) { continue; }
        // The fallback still fills the view table for the next iteration.
        // Use compact hosts where the unboxed body does the work inline.
        b.loop_fallback.extend(sites.iter().map(|s| s.pc));
        b.bb = b.blocks[pc];
        b.numeric_loop(plan);
        // Keep OSR and all incoming edges targeting the preheader, and
        // reserve the fallback block for the original first instruction.
        lowering.get_or_insert_with(|| b.blocks.clone())[pc] = b.bb;
    }
    lowering
}

#[test]
fn conditional_accumulator_gets_an_unboxed_plan() {
    let mut rt = makepad_js::JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        function f(n) {
            var s = 0;
            for (var i = 0; i < n; ++i) {
                if (i < 17) s += i;
                else s -= i;
            }
            return s;
        }
    "#, "branch.js").unwrap();
    let f = rt.get_global("f").as_obj().unwrap();
    rt.with_context(None, |cx| {
        let code = cx.vm.heap.func(cx.vm.closure_func(f).unwrap());
        let (_, flow) = Layout::verify(code).unwrap();
        let end = flow.sites.iter().position(|s| verify::is_back_edge(s.insn.op)).unwrap();
        let pc = flow.sites[end].target().unwrap();
        let start = flow.sites.iter().position(|s| s.pc == pc).unwrap();
        let plan = Plan::analyze(code, &flow, &flow.sites[start..=end]).unwrap();
        assert!(!plan.joins.is_empty());
        assert!(plan.carried.count_ones() >= 2);
        Ok(())
    }).unwrap();
}
