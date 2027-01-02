//! RIR into bitvector terms: the RIR side of translation validation. [`crate::verify_sem`] lifts a
//! function before and after an optimiser pass into one [`Dag`] and proves the two equivalent;
//! native code checked against its RIR builds on the same lift. The semantics are
//! [`crate::rir_eval`]'s, bit for bit:
//! - an I register is 64 bits, narrow types extended by their type after every op; an F32 is 32
//!   bits, an F64 64, a V128 128 and a V256 two 128-bit halves (a V512 is not modelled: a body
//!   with one refuses);
//! - float arithmetic is exact-IEEE atoms ([`FpOpKind`]), never bit-blasted; negation, absolute
//!   value, compares, selects and min / max around them are exact, and so are the NaNs of the
//!   vector ops that pin them (`NanBits::Intel`, `NanBits::Neon`);
//! - a remainder is `a - (a / b) * b` of its own quotient (exact, also for a zero divisor), so a
//!   pass that computes it from a quotient meets it in one node;
//! - a register never written on a path is poison: it flows through copies and pure ops, and a
//!   lift that would branch on it, address memory, divide, store or return with it refuses;
//! - memory is disjoint regions: each pointer parameter's caller buffer (its length a variable,
//!   its first [`RirLimits::param_bytes`] bytes modelled), each stack slot, and in a block lift
//!   each live-in pointer's memory. An access must stay inside what its region models (else the
//!   lift refuses) and inside the region's length (else it is undefined behaviour);
//! - undefined behaviour (a division by zero or overflowing, an access outside its region,
//!   `Term::Unreachable`) is a 1-bit term per lift: assumed absent from the first function, an
//!   obligation of the second.
//!
//! Two granularities: a whole function ([`func_obligation`]: acyclic, no calls; paths that meet at
//! a block with the same memory merge through `Ite`, every return is a leaf), and one block
//! ([`block_obligation`]: the registers it reads before writing are variables; its exit, the
//! registers live after it and the bytes it stores are the outputs). Fail-closed: an instruction,
//! terminator, value or memory shape not modelled bit for bit refuses ([`LiftErr::Unsupported`],
//! its offset the block), which callers read as "not proven".

use relax_base::fxhash::HashMap as FxHashMap;
use std::collections::HashMap;
use std::sync::Arc;

use super::dag::{from_signed, mask, BvId, Dag, FpOpKind, MemId, SymPtr};
use super::LiftErr;
use crate::rir::{HAS_DEREF, NOALIAS, NONNULL, OpPool, any_call, any_ret, BitOp, Cls, Cmp, Cond, Conv, FOp, FUn, Func, IOp, Inst, IntTy, Mem, NanBits, RoundTo, SwitchTable, Term, VReg, VW, VX};
use crate::rir_eval::{Arg, EvalInput};

/// Bounds of one lift; past any of them it refuses
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RirLimits {
    /// Blocks of a function lifted whole
    pub max_blocks: usize,
    /// Paths pending or finished at once (paths that reach a block with one memory state merge)
    pub max_paths: usize,
    /// Instructions run over every path together
    pub max_steps: usize,
    /// Bytes of a caller buffer modelled from the pointer the function gets: an access farther,
    /// or before it, refuses
    pub param_bytes: u32,
    /// The largest stack slot, and the longest `Copy`
    pub max_slot: u32,
}

impl Default for RirLimits {
    fn default() -> RirLimits {
        RirLimits { max_blocks: 32, max_paths: 64, max_steps: 8192, param_bytes: 256, max_slot: 4096 }
    }
}

/// A register's value during a lift
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RVal {
    /// A block lift's register the block has not written: its live-in variable once read
    Entry,
    /// Not written on this path (RIR's poison), or a value the lift cannot represent (a select
    /// between pointers into two regions): pure ops pass it on, observing it refuses
    Unset,
    /// An I, F32, F64 or V128 register's bits (64, 32, 64 or 128)
    Bits(BvId),
    /// A V256 register's low and high halves
    Wide(BvId, BvId),
    /// An address inside a region
    Ptr(SymPtr),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RegionKind {
    /// The caller buffer parameter `k` points to the start of
    Param(usize),
    Slot(u32),
    /// The memory a block's live-in pointer register points to the start of
    LiveIn(VReg),
}

#[derive(Clone, Copy, Debug)]
struct Region {
    /// The dag's region id
    id: u16,
    kind: RegionKind,
    /// Its first byte's variable
    base_var: u16,
    /// Bytes modelled
    cap: u32,
    /// Its length in bytes (64 bits), and that length's variable when it is one
    len: BvId,
    len_var: Option<u16>,
    /// No other pointer of the function reaches it
    noalias: bool,
}

impl Region {
    fn name(&self) -> String {
        match self.kind {
            RegionKind::Param(k) => format!("*param{}", k),
            RegionKind::Slot(s) => format!("slot{}", s),
            RegionKind::LiveIn(v) => format!("*v{}", v.0),
        }
    }
}

/// A function lift's parameter as the variables that give it its value
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ParamVars {
    /// An integer: its 64-bit variable
    Int(u16),
    /// A caller buffer
    Buf(BufVars),
    /// An F32, F64 or V128: its variable of the class's width
    Bits(u16),
    /// A V256: its low and high halves' 128-bit variables
    Wide(u16, u16),
}

/// The memory a caller buffer parameter points to the start of
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BufVars {
    /// The dag's region
    pub region: u16,
    /// Its first byte's variable (byte `k` is `base_var + k`), for `cap` bytes
    pub base_var: u16,
    pub cap: u32,
    /// Its length in bytes: a 64-bit variable
    pub len_var: u16,
}

/// What the two lifts of one comparison share: their inputs (parameters or a block's live-in
/// registers), the memory regions those point to, and the facts every input satisfies
pub struct Layout {
    limits: RirLimits,
    regions: Vec<Region>,
    /// A function lift's parameters' entry values, in order
    params: Vec<RVal>,
    /// The first function's parameter registers and their variables, in order
    param_in: Vec<(VReg, ParamVars)>,
    /// A block lift's live-in values, by register and class
    live_in: FxHashMap<(u32, Cls), RVal>,
    /// Registers whose value reaches an address (those of them that are inputs are pointers)
    roots: Vec<bool>,
    /// Stack slots' regions, by slot and size
    slots: FxHashMap<(u32, u32), u16>,
    next_var: u32,
    /// Every variable's name for reports: first variable, count, name
    names: Vec<(u32, u32, String)>,
    /// 1-bit facts of every input: declared parameter ranges, dereferenceable bytes and non-null
    /// pointers, the declared ranges and non-null marks of the first function's loads and offsets
    /// (each implied by its path)
    facts: Vec<BvId>,
}

impl Layout {
    fn new(limits: RirLimits, roots: Vec<bool>) -> Layout {
        Layout { limits, regions: Vec::new(), params: Vec::new(), param_in: Vec::new(), live_in: FxHashMap::default(), roots, slots: FxHashMap::default(), next_var: 0, names: Vec::new(), facts: Vec::new() }
    }

    fn take_vars(&mut self, n: u32, name: String) -> Result<u16, LiftErr> {
        let first = self.next_var;
        if first + n > u16::MAX as u32 {
            return Err(LiftErr::unsupported(0, format!("more than {} variables", u16::MAX)));
        }
        self.next_var += n;
        self.names.push((first, n, name));
        Ok(first as u16)
    }

    fn var(&mut self, dag: &mut Dag, width: u16, name: String) -> Result<BvId, LiftErr> {
        let id = self.take_vars(1, name)?;
        Ok(dag.mk_var(id, width))
    }

    /// A new region of `cap` modelled bytes, `len` long (None: a fresh length variable)
    fn add_region(&mut self, dag: &mut Dag, kind: RegionKind, cap: u32, len: Option<BvId>, noalias: bool) -> Result<SymPtr, LiftErr> {
        let mut r = Region { id: 0, kind, base_var: 0, cap, len: BvId::NONE, len_var: None, noalias };
        r.len = match len {
            Some(l) => l,
            None => {
                let id = self.take_vars(1, format!("len({})", r.name()))?;
                r.len_var = Some(id);
                dag.mk_var(id, 64)
            }
        };
        r.base_var = self.take_vars(cap, r.name())?;
        r.id = dag.add_region(r.base_var, cap as u16);
        self.regions.push(r);
        let off = dag.mk_const(64, 0);
        Ok(SymPtr { region: r.id, off })
    }

    fn info(&self, region: u16) -> Region {
        *self.regions.iter().find(|r| r.id == region).expect("every region is the layout's")
    }

    fn slot(&mut self, dag: &mut Dag, f: &Func, s: u32) -> Result<SymPtr, LiftErr> {
        let Some(size) = f.slots.get(s as usize).map(|x| x.size) else {
            return Err(LiftErr::unsupported(0, format!("{}: slot {} does not exist", f.name(), s)));
        };
        if size > self.limits.max_slot {
            return Err(LiftErr::unsupported(0, format!("{}: slot {} of {} bytes", f.name(), s, size)));
        }
        if let Some(&region) = self.slots.get(&(s, size)) {
            let off = dag.mk_const(64, 0);
            return Ok(SymPtr { region, off });
        }
        let len = dag.mk_const(64, size as u128);
        let p = self.add_region(dag, RegionKind::Slot(s), size, Some(len), true)?;
        self.slots.insert((s, size), p.region);
        Ok(p)
    }

    /// Fresh variables for a register of class `cls`, and which they are
    fn fresh(&mut self, dag: &mut Dag, cls: Cls, name: String) -> Result<(RVal, ParamVars), LiftErr> {
        let width = match cls {
            Cls::I | Cls::F64 => 64,
            Cls::F32 => 32,
            Cls::V128 => 128,
            Cls::V512 => return Err(LiftErr::unsupported(0, format!("{}: a 512-bit vector", name))),
            Cls::V256 => {
                let lo = self.take_vars(1, format!("{}.lo", name))?;
                let hi = self.take_vars(1, format!("{}.hi", name))?;
                return Ok((RVal::Wide(dag.mk_var(lo, 128), dag.mk_var(hi, 128)), ParamVars::Wide(lo, hi)));
            }
        };
        let id = self.take_vars(1, name)?;
        Ok((RVal::Bits(dag.mk_var(id, width)), ParamVars::Bits(id)))
    }

    /// A block lift's register `v` at the block's entry (a pointer when it reaches an address)
    fn live_in(&mut self, dag: &mut Dag, v: VReg, cls: Cls) -> Result<RVal, LiftErr> {
        if let Some(&x) = self.live_in.get(&(v.0, cls)) {
            return Ok(x);
        }
        let x = if cls == Cls::I && self.roots.get(v.0 as usize) == Some(&true) {
            RVal::Ptr(self.add_region(dag, RegionKind::LiveIn(v), self.limits.param_bytes, None, false)?)
        } else {
            self.fresh(dag, cls, format!("v{}", v.0))?.0
        };
        self.live_in.insert((v.0, cls), x);
        Ok(x)
    }

    /// The parameters both functions start from: a pointer (a caller buffer) when either function
    /// reaches an address with it, else fresh variables; with the facts `before` declares
    fn enter_params(&mut self, dag: &mut Dag, before: &Func, after: &Func) -> Result<(), LiftErr> {
        if before.params.len() != after.params.len() {
            return Err(LiftErr::unsupported(0, "the parameter lists differ"));
        }
        for (k, (&p, &q)) in before.params.iter().zip(&after.params).enumerate() {
            let cls = before.cls(p.vreg);
            if after.cls(q.vreg) != cls {
                return Err(LiftErr::unsupported(0, format!("parameter {} changed class", k)));
            }
            let root = |v: VReg| self.roots.get(v.0 as usize) == Some(&true);
            if cls == Cls::I && (root(p.vreg) || root(q.vreg)) {
                let noalias = before.has(p.vreg, NOALIAS) || before.sret() == Some(p.vreg);
                let ptr = self.add_region(dag, RegionKind::Param(k), self.limits.param_bytes, None, noalias)?;
                if let Some(n) = before.deref_of(p.vreg) {
                    let c = dag.mk_const(64, n as u128);
                    let fact = dag.mk_ule(c, self.info(ptr.region).len);
                    self.facts.push(fact);
                }
                let r = self.info(ptr.region);
                let Some(len_var) = r.len_var else { return Err(LiftErr::unsupported(0, format!("parameter {} has no length variable", k))) };
                self.params.push(RVal::Ptr(ptr));
                self.param_in.push((p.vreg, ParamVars::Buf(BufVars { region: r.id, base_var: r.base_var, cap: r.cap, len_var })));
            } else if cls == Cls::I {
                let id = self.take_vars(1, format!("v{}", p.vreg.0))?;
                let x = dag.mk_var(id, 64);
                if let Some((bytes, signed)) = p.int().filter(|t| (1..8).contains(&t.0)) {
                    let e = ext_ty(dag, x, IntTy { bits: 8 * bytes, signed });
                    let fact = dag.mk_eq(x, e);
                    self.facts.push(fact);
                }
                // a reference nothing here reads through (a slice's pointer passed on)
                if before.has(p.vreg, NONNULL) || before.has(p.vreg, HAS_DEREF) {
                    let z = dag.mk_const(64, 0);
                    let fact = dag.mk_ne(x, z);
                    self.facts.push(fact);
                }
                self.params.push(RVal::Bits(x));
                self.param_in.push((p.vreg, ParamVars::Int(id)));
            } else {
                let (x, vars) = self.fresh(dag, cls, format!("v{}", p.vreg.0))?;
                self.params.push(x);
                self.param_in.push((p.vreg, vars));
            }
        }
        Ok(())
    }

    /// Refuses a store into memory another region may overlap: in a function lift, a caller
    /// buffer neither `noalias` nor the only one; in a block lift, any store once a live-in
    /// pointer's memory sits beside another region (a live-in pointer may point anywhere)
    fn check_aliasing(&self, writes: &[&Writes], block: bool) -> Result<(), LiftErr> {
        let params = self.regions.iter().filter(|r| matches!(r.kind, RegionKind::Param(_))).count();
        let live_ins = self.regions.iter().filter(|r| matches!(r.kind, RegionKind::LiveIn(_))).count();
        for r in &self.regions {
            if !writes.iter().any(|w| w.contains_key(&r.id)) {
                continue;
            }
            let exact = if block { live_ins == 0 || self.regions.len() == 1 } else { !matches!(r.kind, RegionKind::Param(_)) || r.noalias || params == 1 };
            if !exact {
                return Err(LiftErr::unsupported(0, format!("a store into {}, which another pointer may reach", r.name())));
            }
        }
        Ok(())
    }

    /// A function lift's parameter `k` as its variables
    pub fn param(&self, k: usize) -> Option<ParamVars> {
        self.param_in.get(k).map(|p| p.1)
    }

    /// The variables of the parameter the first function takes in register `v`
    pub fn param_of(&self, v: VReg) -> Option<ParamVars> {
        self.param_in.iter().find(|p| p.0 == v).map(|p| p.1)
    }

    /// Variables the lift took: each one's id is below this
    pub fn var_count(&self) -> u32 {
        self.next_var
    }

    /// The inputs `env` sets, by name (region bytes by offset)
    pub fn describe(&self, env: &HashMap<u16, u128>) -> String {
        let mut parts = Vec::new();
        for (first, n, name) in &self.names {
            if *n == 1 {
                if let Some(v) = env.get(&(*first as u16)) {
                    parts.push(format!("{} = {:#x}", name, v));
                }
                continue;
            }
            let bytes: Vec<String> = (0..*n).filter_map(|k| env.get(&((first + k) as u16)).map(|b| format!("[{}]={:#04x}", k, b))).take(32).collect();
            if !bytes.is_empty() {
                parts.push(format!("{} {}", name, bytes.join(" ")));
            }
        }
        if parts.is_empty() {
            return "(any)".into();
        }
        parts.join(", ")
    }

    /// A function lift's inputs under `env` as the reference evaluator takes them (each caller
    /// buffer as long as its length, at most the bytes modelled: no access reaches past those);
    /// None when a parameter is not an integer or a buffer
    pub fn eval_input(&self, env: &HashMap<u16, u128>) -> Option<EvalInput> {
        let mut input = EvalInput::default();
        for &(_, p) in &self.param_in {
            match p {
                ParamVars::Int(v) => input.args.push(Arg::I(env.get(&v).copied().unwrap_or(0) as u64)),
                ParamVars::Buf(b) => {
                    let len = env.get(&b.len_var).copied().unwrap_or(b.cap as u128).min(b.cap as u128) as u32;
                    let bytes = (0..len).map(|k| env.get(&(b.base_var + k as u16)).copied().unwrap_or(0) as u8).collect();
                    input.args.push(Arg::Buf { buf: input.bufs.len(), off: 0 });
                    input.bufs.push(bytes);
                }
                ParamVars::Bits(_) | ParamVars::Wide(..) => return None,
            }
        }
        Some(input)
    }
}

/// Registers whose value reaches an address operand of `insts` through copies, additions,
/// subtractions of an offset and selects (of an addition, the operand not made as an integer)
fn address_roots(n: usize, insts: &[(&OpPool, &Inst)]) -> Vec<bool> {
    let mut r = vec![false; n];
    // per register: its definitions, and those that make a plain integer
    let mut defs = vec![(0u32, 0u32); n];
    for &(ops, i) in insts {
        let int = match *i {
            Inst::IBin(op, ..) | Inst::IBinI(op, ..) => !matches!(op, IOp::Add | IOp::Sub),
            Inst::Load(Mem::Int(b, _), ..) | Inst::LoadX(Mem::Int(b, _), ..) => b < 8,
            Inst::VX(op, ..) => op.scalar_result(),
            Inst::Iconst(..) | Inst::INeg(..) | Inst::INot(..) | Inst::IBit(..) | Inst::ICmp(..) | Inst::ICmpI(..) | Inst::FCmp(..) | Inst::Conv(..) | Inst::VExtract(..) | Inst::VAny(..) => true,
            _ => false,
        };
        i.for_defs(ops, |d| {
            if let Some(x) = defs.get_mut(d.0 as usize) {
                x.0 += 1;
                x.1 += int as u32;
            }
        });
    }
    let int_only = |v: VReg| defs.get(v.0 as usize).is_some_and(|x| x.0 > 0 && x.0 == x.1);
    fn mark(r: &mut [bool], v: VReg) -> bool {
        match r.get_mut(v.0 as usize) {
            Some(x) if !*x => {
                *x = true;
                true
            }
            _ => false,
        }
    }
    for (_, i) in insts {
        match **i {
            Inst::Load(_, _, b, _) | Inst::Store(_, b, _, _) | Inst::LoadX(_, _, b, ..) | Inst::StoreX(_, b, ..) | Inst::VLoad(_, b, _) | Inst::VStore(b, ..) | Inst::VLoadX(_, b, ..) | Inst::VStoreX(b, ..)
            | Inst::VMaskLoad(_, b, ..) | Inst::VMaskStore(b, ..) => {
                mark(&mut r, b);
            }
            Inst::Copy(a, b, _) => {
                mark(&mut r, a);
                mark(&mut r, b);
            }
            _ => {}
        }
    }
    loop {
        let mut grew = false;
        for (_, i) in insts {
            let on = |r: &[bool], d: VReg| r.get(d.0 as usize) == Some(&true);
            match **i {
                Inst::Mov(d, s) if on(&r, d) => grew |= mark(&mut r, s),
                Inst::IBinI(IOp::Add | IOp::Sub, _, d, a, _) | Inst::IBin(IOp::Sub, _, d, a, _) if on(&r, d) => grew |= mark(&mut r, a),
                Inst::IBin(IOp::Add, _, d, a, b) if on(&r, d) && int_only(a) != int_only(b) => grew |= mark(&mut r, if int_only(a) { b } else { a }),
                Inst::IBin(IOp::Add, _, d, a, b) | Inst::Sel(d, _, a, b) if on(&r, d) => {
                    grew |= mark(&mut r, a);
                    grew |= mark(&mut r, b);
                }
                _ => {}
            }
        }
        if !grew {
            return r;
        }
    }
}

// ---- semantics shared by every lift (free functions over the dag)

fn ext_ty(d: &mut Dag, x: BvId, it: IntTy) -> BvId {
    let bits = it.bits as u16;
    if bits == 0 || bits >= 64 {
        return x;
    }
    let lo = d.mk_extract(x, 0, bits);
    if it.signed {
        d.mk_sext(lo, 64)
    } else {
        d.mk_zext(lo, 64)
    }
}

fn int_cond(d: &mut Dag, c: Cond, signed: bool, a: BvId, b: BvId) -> BvId {
    match (c, signed) {
        (Cond::Eq, _) => d.mk_eq(a, b),
        (Cond::Ne, _) => d.mk_ne(a, b),
        (Cond::Lt, true) => d.mk_slt(a, b),
        (Cond::Lt, false) => d.mk_ult(a, b),
        (Cond::Le, true) => d.mk_sle(a, b),
        (Cond::Le, false) => d.mk_ule(a, b),
        (Cond::Gt, true) => d.mk_slt(b, a),
        (Cond::Gt, false) => d.mk_ult(b, a),
        (Cond::Ge, true) => d.mk_sle(b, a),
        (Cond::Ge, false) => d.mk_ule(b, a),
    }
}

/// A float compare (1 bit), `>` and `>=` as `<` and `<=` swapped, `==` and `!=` with ordered
/// operands, so equal compares meet in one atom
fn fcmp(d: &mut Dag, c: Cond, a: BvId, b: BvId) -> BvId {
    let (c, a, b) = match c {
        Cond::Gt => (Cond::Lt, b, a),
        Cond::Ge => (Cond::Le, b, a),
        Cond::Eq | Cond::Ne if b < a => (c, b, a),
        _ => (c, a, b),
    };
    d.mk_fp(FpOpKind::FCmp(c), 1, &[a, b])
}

fn is_nan(d: &mut Dag, x: BvId) -> BvId {
    fcmp(d, Cond::Ne, x, x)
}

fn quiet_bit(bits: u16) -> u128 {
    if bits == 32 {
        1 << 22
    } else {
        1 << 51
    }
}

/// The NaN a vector float op with NaN encoding `nb` gives around its exact result `r` (Host: the
/// atom's own, unspecified); Intel: the first NaN operand quieted, else the negative default NaN;
/// Neon: signalling NaNs first (quieted), then quiet ones, else the positive default NaN
fn pin_nan(d: &mut Dag, nb: NanBits, bits: u16, args: &[BvId], r: BvId) -> BvId {
    let dflt = match (nb, bits) {
        (NanBits::Host, _) => return r,
        (NanBits::Intel, 32) => 0xffc0_0000,
        (NanBits::Intel, _) => 0xfff8_0000_0000_0000,
        (NanBits::Neon, 32) => 0x7fc0_0000,
        (NanBits::Neon, _) => 0x7ff8_0000_0000_0000,
    };
    let q = d.mk_const(bits, quiet_bit(bits));
    let dn = d.mk_const(bits, dflt);
    let rn = is_nan(d, r);
    let mut out = d.mk_ite(rn, dn, r);
    if nb == NanBits::Neon {
        for &x in args.iter().rev() {
            let n = is_nan(d, x);
            out = d.mk_ite(n, x, out);
        }
    }
    for &x in args.iter().rev() {
        let mut n = is_nan(d, x);
        if nb == NanBits::Neon {
            let qb = d.mk_and(x, q);
            let z = d.mk_const(bits, 0);
            let signalling = d.mk_eq(qb, z);
            n = d.mk_and(n, signalling);
        }
        let qx = d.mk_or(x, q);
        out = d.mk_ite(n, qx, out);
    }
    out
}

fn fp_bin(d: &mut Dag, op: FOp, bits: u16, a: BvId, b: BvId) -> BvId {
    let kind = match op {
        FOp::Add => FpOpKind::FAdd,
        FOp::Sub => FpOpKind::FSub,
        FOp::Mul => FpOpKind::FMul,
        FOp::Div => FpOpKind::FDiv,
        FOp::Min => FpOpKind::FMinNum,
        FOp::Max => FpOpKind::FMaxNum,
        FOp::MinLt => {
            let lt = fcmp(d, Cond::Lt, a, b);
            return d.mk_ite(lt, a, b);
        }
        FOp::MaxGt => {
            let gt = fcmp(d, Cond::Gt, a, b);
            return d.mk_ite(gt, a, b);
        }
    };
    d.mk_fp(kind, bits, &[a, b])
}

fn fp_round(r: RoundTo) -> FpOpKind {
    match r {
        RoundTo::Floor => FpOpKind::FFloor,
        RoundTo::Ceil => FpOpKind::FCeil,
        RoundTo::Trunc => FpOpKind::FTrunc,
        RoundTo::Away => FpOpKind::FRoundAway,
        RoundTo::Even => FpOpKind::FRoundEven,
    }
}

fn fp_un(d: &mut Dag, op: FUn, bits: u16, a: BvId) -> BvId {
    let kind = match op {
        FUn::Neg => return d.mk_fneg(a),
        FUn::Abs => return d.mk_fabs(a),
        FUn::Sqrt => FpOpKind::FSqrt,
        FUn::Floor => FpOpKind::FFloor,
        FUn::Ceil => FpOpKind::FCeil,
        FUn::Trunc => FpOpKind::FTrunc,
        FUn::RoundEven => FpOpKind::FRoundEven,
        FUn::RoundAway => FpOpKind::FRoundAway,
    };
    d.mk_fp(kind, bits, &[a])
}

/// NEON fmin / fmax: a NaN operand gives that NaN (the first first); equal values give `a | b`
/// (min) or `a & b` (max), so -0.0 orders below 0.0
fn neon_min_max(d: &mut Dag, min: bool, a: BvId, b: BvId) -> BvId {
    let (na, nb) = (is_nan(d, a), is_nan(d, b));
    let eq = fcmp(d, Cond::Eq, a, b);
    let lt = fcmp(d, Cond::Lt, a, b);
    let tie = if min { d.mk_or(a, b) } else { d.mk_and(a, b) };
    let pick = if min { d.mk_ite(lt, a, b) } else { d.mk_ite(lt, b, a) };
    let r = d.mk_ite(eq, tie, pick);
    let r = d.mk_ite(nb, b, r);
    d.mk_ite(na, a, r)
}

/// `x` negated (the sign bit flipped) when `on`; with `keep_nan` a NaN stays as it is
fn fneg_if(d: &mut Dag, x: BvId, on: bool, keep_nan: bool) -> BvId {
    if !on {
        return x;
    }
    let n = d.mk_fneg(x);
    if !keep_nan {
        return n;
    }
    let nan = is_nan(d, x);
    d.mk_ite(nan, x, n)
}

fn fw(wide: bool) -> u16 {
    if wide {
        64
    } else {
        32
    }
}

fn class_bits(c: Cls) -> u16 {
    match c {
        Cls::F32 => 32,
        Cls::V128 => 128,
        Cls::V256 => 256,
        Cls::V512 => 512,
        Cls::I | Cls::F64 => 64,
    }
}

/// `v`'s lanes of `bits` bits, lowest first
fn lanes(d: &mut Dag, v: BvId, bits: u16) -> Vec<BvId> {
    (0..d.width(v) / bits).map(|i| d.mk_extract(v, i * bits, bits)).collect()
}

/// Lanes (lowest first) as one value
fn join(d: &mut Dag, l: &[BvId]) -> BvId {
    let mut acc = l[0];
    for &x in &l[1..] {
        acc = d.mk_concat(x, acc);
    }
    acc
}

fn map1(d: &mut Dag, a: BvId, bits: u16, mut f: impl FnMut(&mut Dag, BvId) -> BvId) -> BvId {
    let la = lanes(d, a, bits);
    let mut out = Vec::with_capacity(la.len());
    for x in la {
        out.push(f(d, x));
    }
    join(d, &out)
}

fn map2(d: &mut Dag, a: BvId, b: BvId, bits: u16, mut f: impl FnMut(&mut Dag, BvId, BvId) -> BvId) -> BvId {
    let (la, lb) = (lanes(d, a, bits), lanes(d, b, bits));
    let mut out = Vec::with_capacity(la.len());
    for (x, y) in la.into_iter().zip(lb) {
        out.push(f(d, x, y));
    }
    join(d, &out)
}

/// `v` with lane `k` of `bits` bits replaced by `x`
fn with_lane(d: &mut Dag, v: BvId, bits: u16, k: usize, x: BvId) -> BvId {
    let mut l = lanes(d, v, bits);
    l[k] = x;
    join(d, &l)
}

/// The signed `x` clamped to `dst` signed bits
fn sat_s(d: &mut Dag, x: BvId, dst: u16) -> BvId {
    let w = d.width(x);
    let (lo, hi) = (-(1i128 << (dst - 1)), (1i128 << (dst - 1)) - 1);
    let (lw, hw) = (d.mk_const(w, from_signed(lo, w)), d.mk_const(w, hi as u128));
    let (below, above) = (d.mk_slt(x, lw), d.mk_slt(hw, x));
    let (ld, hd) = (d.mk_const(dst, from_signed(lo, dst)), d.mk_const(dst, hi as u128));
    let xl = d.mk_extract(x, 0, dst);
    let r = d.mk_ite(above, hd, xl);
    d.mk_ite(below, ld, r)
}

/// The signed `x` clamped to `dst` unsigned bits
fn sat_u(d: &mut Dag, x: BvId, dst: u16) -> BvId {
    let w = d.width(x);
    let z = d.mk_const(w, 0);
    let hw = d.mk_const(w, mask(dst));
    let (below, above) = (d.mk_slt(x, z), d.mk_slt(hw, x));
    let (zd, hd) = (d.mk_const(dst, 0), d.mk_const(dst, mask(dst)));
    let xl = d.mk_extract(x, 0, dst);
    let r = d.mk_ite(above, hd, xl);
    d.mk_ite(below, zd, r)
}

fn abs_diff(d: &mut Dag, x: BvId, y: BvId) -> BvId {
    let lt = d.mk_ult(x, y);
    let (a, b) = (d.mk_sub(y, x), d.mk_sub(x, y));
    d.mk_ite(lt, a, b)
}

/// `items[idx]` for a 4-bit `idx` (16 items)
fn mux16(d: &mut Dag, items: &[BvId], idx: BvId) -> BvId {
    let mut level = items.to_vec();
    for bit in 0..4 {
        let c = d.mk_extract(idx, bit, 1);
        let mut next = Vec::with_capacity(level.len() / 2);
        for p in level.chunks(2) {
            next.push(d.mk_ite(c, p[1], p[0]));
        }
        level = next;
    }
    level[0]
}

fn rotl(d: &mut Dag, a: BvId, b: BvId, bits: u16) -> BvId {
    if bits == 64 {
        let m = d.mk_const(64, 63);
        let k = d.mk_and(b, m);
        let w = d.mk_const(64, 64);
        let (l, rk) = (d.mk_shl(a, k), d.mk_sub(w, k));
        let r = d.mk_lshr(a, rk);
        return d.mk_or(l, r);
    }
    let m = d.mk_const(64, mask(bits));
    let x = d.mk_and(a, m);
    let n = d.mk_const(64, bits as u128);
    let k = d.mk_urem(b, n);
    let (l, rk) = (d.mk_shl(x, k), d.mk_sub(n, k));
    let r = d.mk_lshr(x, rk);
    let o = d.mk_or(l, r);
    d.mk_and(o, m)
}

/// CRC-32 (`castagnoli`: CRC-32C) of the low `bits` of `b` folded into the 32-bit crc in `a`
fn crc32(d: &mut Dag, bits: u16, castagnoli: bool, a: BvId, b: BvId) -> BvId {
    let poly = d.mk_const(32, if castagnoli { 0x82F6_3B78 } else { 0xEDB8_8320 });
    let (zero, one) = (d.mk_const(32, 0), d.mk_const(32, 1));
    let mut r = d.mk_extract(a, 0, 32);
    for i in 0..bits {
        let bit = d.mk_extract(b, i, 1);
        let lo = d.mk_extract(r, 0, 1);
        let lsb = d.mk_xor(lo, bit);
        r = d.mk_lshr(r, one);
        let p = d.mk_ite(lsb, poly, zero);
        r = d.mk_xor(r, p);
    }
    d.mk_zext(r, 64)
}

/// `a / b` or `a % b` on the 64-bit registers (signed by `it`), and when that is undefined: a zero
/// divisor, or the type's minimum over −1
fn div_rem(d: &mut Dag, op: IOp, it: IntTy, a: BvId, b: BvId) -> (BvId, BvId) {
    let zero = d.mk_const(64, 0);
    let mut bad = d.mk_eq(b, zero);
    let q = if it.signed {
        let bits = (it.bits as u16).clamp(1, 64);
        let min = d.mk_const(64, from_signed(-(1i128 << (bits - 1)), 64));
        let m1 = d.mk_const(64, mask(64));
        let (x, y) = (d.mk_eq(a, min), d.mk_eq(b, m1));
        let ov = d.mk_and(x, y);
        bad = d.mk_or(bad, ov);
        d.mk_sdiv(a, b)
    } else {
        // operands known to fit 32 bits divide in 32 (exact; the prover blasts it exactly)
        let hi = 0xffff_ffff_0000_0000u128;
        if d.known(a).zero & hi == hi && d.known(b).zero & hi == hi {
            let (x, y) = (d.mk_extract(a, 0, 32), d.mk_extract(b, 0, 32));
            let q = d.mk_udiv(x, y);
            d.mk_zext(q, 64)
        } else {
            d.mk_udiv(a, b)
        }
    };
    if op == IOp::Div {
        return (q, bad);
    }
    let p = d.mk_mul(q, b);
    (d.mk_sub(a, p), bad)
}

/// A lane-typed V128 op on 128-bit `a` and `b` (`b` repeats `a` for a unary op)
fn vx128(d: &mut Dag, op: VX, a: BvId, b: BvId) -> Result<BvId, String> {
    let flane = |w: VW| match w {
        VW::S => Ok(32u16),
        VW::D => Ok(64),
        _ => Err(format!("{:?} on integer lanes", op)),
    };
    Ok(match op {
        VX::FAdd(w, n) | VX::FSub(w, n) | VX::FMul(w, n) | VX::FDiv(w, n) => {
            let bits = flane(w)?;
            let kind = match op {
                VX::FAdd(..) => FpOpKind::FAdd,
                VX::FSub(..) => FpOpKind::FSub,
                VX::FMul(..) => FpOpKind::FMul,
                _ => FpOpKind::FDiv,
            };
            map2(d, a, b, bits, |d, x, y| {
                let r = d.mk_fp(kind, bits, &[x, y]);
                pin_nan(d, n, bits, &[x, y], r)
            })
        }
        VX::FMinLt(w) => map2(d, a, b, flane(w)?, |d, x, y| fp_bin(d, FOp::MinLt, 0, x, y)),
        VX::FMaxGt(w) => map2(d, a, b, flane(w)?, |d, x, y| fp_bin(d, FOp::MaxGt, 0, x, y)),
        VX::FMinNeon(w) => map2(d, a, b, flane(w)?, |d, x, y| neon_min_max(d, true, x, y)),
        VX::FMaxNeon(w) => map2(d, a, b, flane(w)?, |d, x, y| neon_min_max(d, false, x, y)),
        VX::FMinNum(w) | VX::FMaxNum(w) => {
            let bits = flane(w)?;
            let kind = if matches!(op, VX::FMinNum(_)) { FpOpKind::FMinNum } else { FpOpKind::FMaxNum };
            map2(d, a, b, bits, |d, x, y| d.mk_fp(kind, bits, &[x, y]))
        }
        VX::FCmp(c, w) => {
            let bits = flane(w)?;
            map2(d, a, b, bits, |d, x, y| {
                let t = fcmp(d, c, x, y);
                d.mk_sext(t, bits)
            })
        }
        VX::ICmp(c, w) | VX::UCmp(c, w) => {
            let bits = w.bits() as u16;
            let signed = matches!(op, VX::ICmp(..));
            map2(d, a, b, bits, |d, x, y| {
                let t = int_cond(d, c, signed, x, y);
                d.mk_sext(t, bits)
            })
        }
        VX::ShlV(w) => map2(d, a, b, w.bits() as u16, |d, x, y| d.mk_shl(x, y)),
        VX::ShrUV(w) => map2(d, a, b, w.bits() as u16, |d, x, y| d.mk_lshr(x, y)),
        VX::ShrSV(w) => map2(d, a, b, w.bits() as u16, |d, x, y| d.mk_ashr(x, y)),
        VX::Narrow(w) => {
            let bits = w.bits() as u16;
            if bits < 16 {
                return Err(format!("{:?}", op));
            }
            let mut out = lanes(d, a, bits);
            out.extend(lanes(d, b, bits));
            let half: Vec<BvId> = out.into_iter().map(|x| d.mk_extract(x, 0, bits / 2)).collect();
            join(d, &half)
        }
        VX::FCvtNarrow => {
            let mut out = Vec::with_capacity(4);
            for v in [a, b] {
                for x in lanes(d, v, 64) {
                    out.push(d.mk_fp(FpOpKind::F64ToF32, 32, &[x]));
                }
            }
            join(d, &out)
        }
        VX::Add(w) => map2(d, a, b, w.bits() as u16, |d, x, y| d.mk_add(x, y)),
        VX::Sub(w) => map2(d, a, b, w.bits() as u16, |d, x, y| d.mk_sub(x, y)),
        VX::MulLo(w) => map2(d, a, b, w.bits() as u16, |d, x, y| d.mk_mul(x, y)),
        VX::MinS(w) | VX::MaxS(w) | VX::MinU(w) | VX::MaxU(w) => {
            let signed = matches!(op, VX::MinS(_) | VX::MaxS(_));
            let min = matches!(op, VX::MinS(_) | VX::MinU(_));
            map2(d, a, b, w.bits() as u16, |d, x, y| {
                let lt = if signed { d.mk_slt(x, y) } else { d.mk_ult(x, y) };
                if min {
                    d.mk_ite(lt, x, y)
                } else {
                    let gt = if signed { d.mk_slt(y, x) } else { d.mk_ult(y, x) };
                    d.mk_ite(gt, x, y)
                }
            })
        }
        VX::CmpEq(w) => {
            let bits = w.bits() as u16;
            map2(d, a, b, bits, |d, x, y| {
                let t = d.mk_eq(x, y);
                d.mk_sext(t, bits)
            })
        }
        VX::CmpGtS(w) => {
            let bits = w.bits() as u16;
            map2(d, a, b, bits, |d, x, y| {
                let t = d.mk_slt(y, x);
                d.mk_sext(t, bits)
            })
        }
        VX::AddSatU(w) => {
            let bits = w.bits() as u16;
            map2(d, a, b, bits, |d, x, y| {
                let (xx, yy) = (d.mk_zext(x, bits + 1), d.mk_zext(y, bits + 1));
                let s = d.mk_add(xx, yy);
                let top = d.mk_extract(s, bits, 1);
                let (max, low) = (d.mk_const(bits, mask(bits)), d.mk_extract(s, 0, bits));
                d.mk_ite(top, max, low)
            })
        }
        VX::SubSatU(w) => map2(d, a, b, w.bits() as u16, |d, x, y| {
            let lt = d.mk_ult(x, y);
            let z = d.mk_const(d.width(x), 0);
            let s = d.mk_sub(x, y);
            d.mk_ite(lt, z, s)
        }),
        VX::AddSatS(w) | VX::SubSatS(w) => {
            let bits = w.bits() as u16;
            let add = matches!(op, VX::AddSatS(_));
            map2(d, a, b, bits, |d, x, y| {
                let (xx, yy) = (d.mk_sext(x, bits + 1), d.mk_sext(y, bits + 1));
                let s = if add { d.mk_add(xx, yy) } else { d.mk_sub(xx, yy) };
                sat_s(d, s, bits)
            })
        }
        VX::AvgU(w) => {
            let bits = w.bits() as u16;
            map2(d, a, b, bits, |d, x, y| {
                let (xx, yy) = (d.mk_zext(x, bits + 1), d.mk_zext(y, bits + 1));
                let one = d.mk_const(bits + 1, 1);
                let s = d.mk_add(xx, yy);
                let s = d.mk_add(s, one);
                d.mk_extract(s, 1, bits)
            })
        }
        VX::And => d.mk_and(a, b),
        VX::Or => d.mk_or(a, b),
        VX::Xor => d.mk_xor(a, b),
        VX::AndNot => {
            let nb = d.mk_not(b);
            d.mk_and(a, nb)
        }
        VX::ZipLo(w) | VX::ZipHi(w) => {
            let bits = w.bits() as u16;
            let (la, lb) = (lanes(d, a, bits), lanes(d, b, bits));
            let n = la.len();
            let first = if matches!(op, VX::ZipHi(_)) { n / 2 } else { 0 };
            let out: Vec<BvId> = (0..n / 2).flat_map(|i| [la[first + i], lb[first + i]]).collect();
            join(d, &out)
        }
        VX::MaddH => {
            let (la, lb) = (lanes(d, a, 16), lanes(d, b, 16));
            let mut out = Vec::with_capacity(4);
            for i in 0..4 {
                let mut s = d.mk_const(32, 0);
                for j in [2 * i, 2 * i + 1] {
                    let (x, y) = (d.mk_sext(la[j], 32), d.mk_sext(lb[j], 32));
                    let p = d.mk_mul(x, y);
                    s = d.mk_add(s, p);
                }
                out.push(s);
            }
            join(d, &out)
        }
        VX::MaddUbs => {
            let (la, lb) = (lanes(d, a, 8), lanes(d, b, 8));
            let mut out = Vec::with_capacity(8);
            for i in 0..8 {
                let mut s = d.mk_const(32, 0);
                for j in [2 * i, 2 * i + 1] {
                    let (x, y) = (d.mk_zext(la[j], 32), d.mk_sext(lb[j], 32));
                    let p = d.mk_mul(x, y);
                    s = d.mk_add(s, p);
                }
                out.push(sat_s(d, s, 16));
            }
            join(d, &out)
        }
        VX::SadU8 => {
            let (la, lb) = (lanes(d, a, 8), lanes(d, b, 8));
            let mut out = Vec::with_capacity(2);
            for h in 0..2 {
                let mut s = d.mk_const(64, 0);
                for k in 8 * h..8 * h + 8 {
                    let ad = abs_diff(d, la[k], lb[k]);
                    let z = d.mk_zext(ad, 64);
                    s = d.mk_add(s, z);
                }
                out.push(s);
            }
            join(d, &out)
        }
        VX::PackUsH | VX::PackSsH | VX::PackSsS | VX::PackUsS => {
            let (src, dst, signed) = match op {
                VX::PackUsH => (16, 8, false),
                VX::PackSsH => (16, 8, true),
                VX::PackSsS => (32, 16, true),
                _ => (32, 16, false),
            };
            let mut out = Vec::with_capacity(16);
            for v in [a, b] {
                for x in lanes(d, v, src) {
                    out.push(if signed { sat_s(d, x, dst) } else { sat_u(d, x, dst) });
                }
            }
            join(d, &out)
        }
        VX::ByteShuffle => {
            let (la, lb) = (lanes(d, a, 8), lanes(d, b, 8));
            let zero = d.mk_const(8, 0);
            let mut out = Vec::with_capacity(16);
            for &x in &lb {
                let msb = d.mk_extract(x, 7, 1);
                let idx = d.mk_extract(x, 0, 4);
                let v = mux16(d, &la, idx);
                out.push(d.mk_ite(msb, zero, v));
            }
            join(d, &out)
        }
        VX::Clmul(sel) => {
            let x = d.mk_extract(a, 64 * (sel & 1) as u16, 64);
            let y = d.mk_extract(b, 64 * ((sel >> 1) & 1) as u16, 64);
            let xz = d.mk_zext(x, 128);
            let zero = d.mk_const(128, 0);
            let mut r = zero;
            for i in 0..64 {
                let bit = d.mk_extract(y, i, 1);
                let k = d.mk_const(128, i as u128);
                let sh = d.mk_shl(xz, k);
                let t = d.mk_ite(bit, sh, zero);
                r = d.mk_xor(r, t);
            }
            r
        }
        VX::ArmUShl(w) | VX::ArmSShl(w) => {
            let bits = w.bits() as u16;
            let signed = matches!(op, VX::ArmSShl(_));
            map2(d, a, b, bits, |d, x, y| {
                let n = d.mk_extract(y, 0, 8);
                let z8 = d.mk_const(8, 0);
                let neg = d.mk_slt(n, z8);
                let mag = d.mk_neg(n);
                let (n, mag) = (d.mk_zext(n, bits), d.mk_zext(mag, bits));
                let left = d.mk_shl(x, n);
                let right = if signed { d.mk_ashr(x, mag) } else { d.mk_lshr(x, mag) };
                d.mk_ite(neg, right, left)
            })
        }
        VX::FNeg(w) => map1(d, a, flane(w)?, |d, x| d.mk_fneg(x)),
        VX::FAbs(w) => map1(d, a, flane(w)?, |d, x| d.mk_fabs(x)),
        VX::FSqrt(w, n) => {
            let bits = flane(w)?;
            map1(d, a, bits, |d, x| {
                let r = d.mk_fp(FpOpKind::FSqrt, bits, &[x]);
                pin_nan(d, n, bits, &[x], r)
            })
        }
        VX::FRound(w, r) => {
            let bits = flane(w)?;
            map1(d, a, bits, |d, x| d.mk_fp(fp_round(r), bits, &[x]))
        }
        VX::FToI(w) => {
            let bits = flane(w)?;
            map1(d, a, bits, |d, x| d.mk_fp(FpOpKind::FToI { dst_bits: bits as u8, signed: true }, bits, &[x]))
        }
        VX::IToF(w) => {
            let bits = flane(w)?;
            map1(d, a, bits, |d, x| d.mk_fp(FpOpKind::IToF { src_bits: bits as u8, signed: true }, bits, &[x]))
        }
        VX::Neg(w) => map1(d, a, w.bits() as u16, |d, x| d.mk_neg(x)),
        VX::Abs(w) => map1(d, a, w.bits() as u16, |d, x| {
            let z = d.mk_const(d.width(x), 0);
            let lt = d.mk_slt(x, z);
            let n = d.mk_neg(x);
            d.mk_ite(lt, n, x)
        }),
        VX::FCvtLo => {
            let l = lanes(d, a, 32);
            let out = [d.mk_fp(FpOpKind::F32ToF64, 64, &[l[0]]), d.mk_fp(FpOpKind::F32ToF64, 64, &[l[1]])];
            join(d, &out)
        }
        VX::ShlI(w, k) | VX::ShrUI(w, k) | VX::ShrSI(w, k) => {
            let bits = w.bits() as u16;
            let s = d.mk_const(bits, (k as u128).min(mask(bits)));
            map1(d, a, bits, |d, x| match op {
                VX::ShlI(..) => d.mk_shl(x, s),
                VX::ShrUI(..) => d.mk_lshr(x, s),
                _ => d.mk_ashr(x, s),
            })
        }
        VX::ShufS(sel) => {
            let l = lanes(d, a, 32);
            let out: Vec<BvId> = (0..4).map(|i| l[((sel >> (2 * i)) & 3) as usize]).collect();
            join(d, &out)
        }
        VX::BytesShrI(k) => {
            let s = d.mk_const(128, 8 * k as u128);
            d.mk_lshr(a, s)
        }
        VX::BytesShlI(k) => {
            let s = d.mk_const(128, 8 * k as u128);
            d.mk_shl(a, s)
        }
        VX::WidenLoU(w) | VX::WidenHiU(w) | VX::WidenLoS(w) | VX::WidenHiS(w) => {
            let bits = w.bits() as u16;
            if bits >= 64 {
                return Err(format!("{:?}", op));
            }
            let l = lanes(d, a, bits);
            let n = l.len() / 2;
            let first = if matches!(op, VX::WidenHiU(_) | VX::WidenHiS(_)) { n } else { 0 };
            let signed = matches!(op, VX::WidenLoS(_) | VX::WidenHiS(_));
            let out: Vec<BvId> = (0..n).map(|i| if signed { d.mk_sext(l[first + i], 2 * bits) } else { d.mk_zext(l[first + i], 2 * bits) }).collect();
            join(d, &out)
        }
        VX::PairAddLongU(w) => {
            let bits = w.bits() as u16;
            if bits >= 64 {
                return Err(format!("{:?}", op));
            }
            let l = lanes(d, a, bits);
            let mut out = Vec::with_capacity(l.len() / 2);
            for p in l.chunks(2) {
                let (x, y) = (d.mk_zext(p[0], 2 * bits), d.mk_zext(p[1], 2 * bits));
                out.push(d.mk_add(x, y));
            }
            join(d, &out)
        }
        _ => return Err(format!("vector op {:?}", op)),
    })
}

/// A V128 op with an I result (64 bits, the lane zero-extended)
fn vx_scalar(d: &mut Dag, op: VX, a: BvId) -> Result<BvId, String> {
    let r = match op {
        VX::Extract(w, k) => {
            let bits = w.bits() as u16;
            if k as u16 >= 128 / bits {
                return Err(format!("{:?}", op));
            }
            d.mk_extract(a, k as u16 * bits, bits)
        }
        VX::MoveMaskB | VX::MoveMask(_) => {
            let bits = if let VX::MoveMask(w) = op { w.bits() as u16 } else { 8 };
            let tops: Vec<BvId> = (0..128 / bits).map(|i| d.mk_extract(a, i * bits + bits - 1, 1)).collect();
            join(d, &tops)
        }
        VX::AddAcross(w) => {
            let l = lanes(d, a, w.bits() as u16);
            let mut s = l[0];
            for &x in &l[1..] {
                s = d.mk_add(s, x);
            }
            s
        }
        VX::MaxAcrossU(w) => {
            let l = lanes(d, a, w.bits() as u16);
            let mut m = l[0];
            for &x in &l[1..] {
                let lt = d.mk_ult(m, x);
                m = d.mk_ite(lt, x, m);
            }
            m
        }
        _ => return Err(format!("vector op {:?}", op)),
    };
    Ok(d.mk_zext(r, 64))
}

/// Arm's `sdot` / `udot`: per 32-bit lane, `acc` plus the dot product of `a`'s and `b`'s four
/// bytes there, wrapping in 32 bits
fn dot(d: &mut Dag, signed: bool, acc: BvId, a: BvId, b: BvId) -> BvId {
    let (lc, la, lb) = (lanes(d, acc, 32), lanes(d, a, 8), lanes(d, b, 8));
    let mut out = Vec::with_capacity(4);
    for (i, &c) in lc.iter().enumerate() {
        let mut s = c;
        for j in 4 * i..4 * i + 4 {
            let (x, y) = if signed { (d.mk_sext(la[j], 32), d.mk_sext(lb[j], 32)) } else { (d.mk_zext(la[j], 32), d.mk_zext(lb[j], 32)) };
            let p = d.mk_mul(x, y);
            s = d.mk_add(s, p);
        }
        out.push(s);
    }
    join(d, &out)
}

/// `x` when the 1-bit `c` holds, else `y`; Unset where the two cannot merge
fn merge_val(d: &mut Dag, c: BvId, x: RVal, y: RVal) -> RVal {
    match (x, y) {
        _ if x == y => x,
        (RVal::Bits(a), RVal::Bits(b)) if d.width(a) == d.width(b) => RVal::Bits(d.mk_ite(c, a, b)),
        (RVal::Wide(a1, a2), RVal::Wide(b1, b2)) => RVal::Wide(d.mk_ite(c, a1, b1), d.mk_ite(c, a2, b2)),
        (RVal::Ptr(p), RVal::Ptr(q)) if p.region == q.region => RVal::Ptr(SymPtr { region: p.region, off: d.mk_ite(c, p.off, q.off) }),
        _ => RVal::Unset,
    }
}

// ---- the lift

#[derive(Clone)]
struct PathState {
    regs: Vec<RVal>,
    mem: MemId,
    /// In a function lift, the bytes of each stack slot the path wrote at a known offset (the
    /// rest are poison, as a fresh frame's slots); absent: none
    written: FxHashMap<u16, Vec<bool>>,
}

/// The bytes a lift stored into one region: by offset, or somewhere (a symbolic offset)
#[derive(Clone, Default)]
struct WriteSet {
    bytes: Vec<bool>,
    symbolic: bool,
}

type Writes = FxHashMap<u16, WriteSet>;

/// How a lifted block ends
enum Exit {
    Jump(u32),
    /// `cond` (1 bit) picks `taken`
    Branch { cond: BvId, taken: u32, other: u32 },
    Switch { val: BvId, table: Arc<SwitchTable> },
    Ret(Vec<RVal>),
    Unreachable,
}

struct Lift<'a> {
    dag: &'a mut Dag,
    lay: &'a mut Layout,
    f: &'a Func,
    /// The first function: its loads' declared ranges are facts
    facts: bool,
    /// A function lift: stack slots start unwritten (poison); a block lift's are as they were
    fresh_slots: bool,
    /// 1 bit: the path taken has undefined behaviour
    ub: BvId,
    writes: Writes,
    steps: usize,
    block: usize,
}

impl<'a> Lift<'a> {
    fn new(dag: &'a mut Dag, lay: &'a mut Layout, f: &'a Func, facts: bool, fresh_slots: bool) -> Lift<'a> {
        let ub = dag.mk_bool(false);
        Lift { dag, lay, f, facts, fresh_slots, ub, writes: FxHashMap::default(), steps: 0, block: 0 }
    }

    fn err(&self, what: impl std::fmt::Display) -> LiftErr {
        LiftErr::unsupported(self.block, format!("{}: block {}: {}", self.f.name(), self.block, what))
    }

    fn cls(&self, v: VReg) -> Cls {
        self.f.cls(v)
    }

    fn halves_of(&self, d: VReg) -> usize {
        if self.cls(d) == Cls::V256 {
            2
        } else {
            1
        }
    }

    fn read(&mut self, st: &mut PathState, v: VReg) -> Result<RVal, LiftErr> {
        let i = v.0 as usize;
        let Some(&x) = st.regs.get(i) else { return Err(self.err(format_args!("v{} does not exist", v.0))) };
        if x != RVal::Entry {
            return Ok(x);
        }
        let x = self.lay.live_in(self.dag, v, self.f.vregs[i].cls())?;
        st.regs[i] = x;
        Ok(x)
    }

    /// `v`'s bits, `width` wide (None: poison)
    fn bits(&mut self, st: &mut PathState, v: VReg, width: u16) -> Result<Option<BvId>, LiftErr> {
        match self.read(st, v)? {
            RVal::Bits(x) if self.dag.width(x) == width => Ok(Some(x)),
            RVal::Unset => Ok(None),
            other => Err(self.err(format_args!("v{} holds {:?} where {} bits are read", v.0, other, width))),
        }
    }

    /// `v`'s bits where they are observed (an address, a divisor, a branch, a stored value):
    /// poison refuses
    fn observe_bits(&mut self, st: &mut PathState, v: VReg, width: u16) -> Result<BvId, LiftErr> {
        match self.bits(st, v, width)? {
            Some(x) => Ok(x),
            None => Err(self.err(format_args!("v{} is observed unwritten (poison)", v.0))),
        }
    }

    /// The low 32 bits of an I or F32 register (None: poison)
    fn word(&mut self, st: &mut PathState, v: VReg) -> Result<Option<BvId>, LiftErr> {
        match self.cls(v) {
            Cls::I => Ok(self.bits(st, v, 64)?.map(|x| self.dag.mk_extract(x, 0, 32))),
            Cls::F32 => self.bits(st, v, 32),
            c => Err(self.err(format_args!("a lane from a {:?} register", c))),
        }
    }

    /// A vector register's halves: one for a V128, two for a V256 (None: poison); `n` the count
    /// the reader expects
    fn halves(&mut self, st: &mut PathState, v: VReg, n: usize) -> Result<Option<Vec<BvId>>, LiftErr> {
        let h = match self.read(st, v)? {
            RVal::Bits(x) if self.dag.width(x) == 128 => vec![x],
            RVal::Wide(lo, hi) => vec![lo, hi],
            RVal::Unset => return Ok(None),
            other => return Err(self.err(format_args!("v{} holds {:?} where a vector is read", v.0, other))),
        };
        if h.len() != n {
            return Err(self.err(format_args!("v{} is a {}-bit vector where a {}-bit one is read", v.0, 128 * h.len(), 128 * n)));
        }
        Ok(Some(h))
    }

    fn note_ub(&mut self, path: BvId, bad: BvId) {
        let x = self.dag.mk_and(path, bad);
        self.ub = self.dag.mk_or(self.ub, x);
    }

    /// An access of `bytes` at `p`: refused past what its region models, undefined past its length
    fn access(&mut self, p: SymPtr, bytes: u32, path: BvId) -> Result<(), LiftErr> {
        let r = self.lay.info(p.region);
        let hi = !self.dag.known(p.off).zero & mask(64);
        if hi + bytes as u128 > r.cap as u128 {
            return Err(self.err(format_args!("{} bytes at an offset up to {:#x} into {} ({} bytes modelled)", bytes, hi, r.name(), r.cap)));
        }
        let ok = self.dag.assert_safe_access(p.off, bytes, r.len);
        let bad = self.dag.mk_not(ok);
        self.note_ub(path, bad);
        Ok(())
    }

    /// Which of the `n` bytes at `p` (inside its region) the path wrote, when that is not all of
    /// them: only a function lift's stack slots start unwritten
    fn unwritten(&self, st: &PathState, p: SymPtr, n: u32) -> Result<Option<Vec<bool>>, LiftErr> {
        let r = self.lay.info(p.region);
        if !self.fresh_slots || !matches!(r.kind, RegionKind::Slot(_)) {
            return Ok(None);
        }
        let w = st.written.get(&p.region);
        let at = |k: usize| w.is_some_and(|w| w[k]);
        if let Some(c) = self.dag.as_const(p.off) {
            let bits: Vec<bool> = (c as usize..c as usize + n as usize).map(at).collect();
            return Ok(if bits.iter().all(|&b| b) { None } else { Some(bits) });
        }
        if (0..r.cap as usize).all(at) {
            return Ok(None);
        }
        Err(self.err(format_args!("an access at a variable offset into {}, not all of it written", r.name())))
    }

    /// `n` bytes at `p`: one value per 16 bytes, lowest first (None: one of them is unwritten,
    /// poison)
    fn load_bytes(&mut self, st: &PathState, p: SymPtr, n: u32, path: BvId) -> Result<Option<Vec<BvId>>, LiftErr> {
        self.access(p, n, path)?;
        if self.unwritten(st, p, n)?.is_some() {
            return Ok(None);
        }
        Ok(Some(self.read_mem(st, p, n)))
    }

    fn read_mem(&mut self, st: &PathState, p: SymPtr, n: u32) -> Vec<BvId> {
        let mut out = Vec::new();
        let mut k = 0;
        while k < n {
            let c = (n - k).min(16);
            let kc = self.dag.mk_const(64, k as u128);
            let off = self.dag.mk_add(p.off, kc);
            out.push(self.dag.mk_load(st.mem, SymPtr { region: p.region, off }, c as u8));
            k += c;
        }
        out
    }

    /// `vals` (whole bytes, each at most 16) one after another from `p`
    fn store_vals(&mut self, st: &mut PathState, p: SymPtr, vals: &[BvId], path: BvId) -> Result<(), LiftErr> {
        let n: u32 = vals.iter().map(|&v| self.dag.width(v) as u32 / 8).sum();
        self.access(p, n, path)?;
        let r = self.lay.info(p.region);
        let cap = r.cap as usize;
        let at = self.dag.as_const(p.off);
        let ws = self.writes.entry(p.region).or_insert_with(|| WriteSet { bytes: vec![false; cap], symbolic: false });
        match at {
            Some(c) => ws.bytes[c as usize..c as usize + n as usize].iter_mut().for_each(|b| *b = true),
            None => ws.symbolic = true,
        }
        // a store at a variable offset leaves a slot's bytes as unwritten as they were (reading
        // one then refuses)
        if let (Some(c), true) = (at, self.fresh_slots && matches!(r.kind, RegionKind::Slot(_))) {
            let w = st.written.entry(p.region).or_insert_with(|| vec![false; cap]);
            w[c as usize..c as usize + n as usize].iter_mut().for_each(|b| *b = true);
        }
        let mut k = 0;
        for &v in vals {
            let kc = self.dag.mk_const(64, k as u128);
            let off = self.dag.mk_add(p.off, kc);
            st.mem = self.dag.mk_store(st.mem, SymPtr { region: p.region, off }, v);
            k += self.dag.width(v) as u32 / 8;
        }
        Ok(())
    }

    /// `base + (idx << sh) + off`
    fn addr(&mut self, st: &mut PathState, base: VReg, idx: Option<(VReg, u8)>, off: i32) -> Result<SymPtr, LiftErr> {
        let p = match self.read(st, base)? {
            RVal::Ptr(p) => p,
            other => return Err(self.err(format_args!("an access through v{} ({:?}), not a pointer the lift knows", base.0, other))),
        };
        let mut o = p.off;
        if let Some((i, sh)) = idx {
            let x = self.observe_bits(st, i, 64)?;
            let s = self.dag.mk_const(64, sh as u128);
            let t = self.dag.mk_shl(x, s);
            o = self.dag.mk_add(o, t);
        }
        let k = self.dag.mk_const(64, off as i64 as u64 as u128);
        o = self.dag.mk_add(o, k);
        Ok(SymPtr { region: p.region, off: o })
    }

    fn load_mem(&mut self, st: &mut PathState, m: Mem, d: VReg, p: SymPtr, path: BvId) -> Result<(), LiftErr> {
        let n = match m {
            Mem::Int(n, _) => n as u32,
            Mem::F32 => 4,
            Mem::F64 => 8,
        };
        if !(1..=8).contains(&n) {
            return Err(self.err(format_args!("a {}-byte load", n)));
        }
        let Some(x) = self.load_bytes(st, p, n, path)? else {
            st.regs[d.0 as usize] = RVal::Unset;
            return Ok(());
        };
        let x = x[0];
        let v = match m {
            Mem::Int(_, true) => self.dag.mk_sext(x, 64),
            Mem::Int(_, false) => self.dag.mk_zext(x, 64),
            _ => x,
        };
        if self.facts {
            self.load_facts(m, d, v, path);
        }
        st.regs[d.0 as usize] = RVal::Bits(v);
        Ok(())
    }

    /// What the first function declares of the value its load into `d` gives (a niche's range,
    /// a non-null pointer), implied by the load's path
    fn load_facts(&mut self, m: Mem, d: VReg, v: BvId, path: BvId) {
        let f = self.f;
        let mut facts = Vec::new();
        if let Mem::Int(n, false) = m {
            if let Some(&(_, _, lo, hi)) = f.aux().ranged.iter().find(|r| r.0 == d && r.1 == n) {
                let (l, h) = (self.dag.mk_const(64, lo as u128), self.dag.mk_const(64, hi as u128));
                let (a, b) = (self.dag.mk_ule(l, v), self.dag.mk_ule(v, h));
                facts.push(self.dag.mk_and(a, b));
            }
        }
        if f.has(d, NONNULL) {
            let z = self.dag.mk_const(64, 0);
            facts.push(self.dag.mk_ne(v, z));
        }
        for fact in facts {
            let off_path = self.dag.mk_not(path);
            let implied = self.dag.mk_or(off_path, fact);
            self.lay.facts.push(implied);
        }
    }

    fn store_mem(&mut self, st: &mut PathState, m: Mem, p: SymPtr, src: VReg, path: BvId) -> Result<(), LiftErr> {
        let n = match m {
            Mem::Int(n, _) => n as u16,
            Mem::F32 => 4,
            Mem::F64 => 8,
        };
        let w = match self.cls(src) {
            Cls::F32 => 32,
            Cls::I | Cls::F64 => 64,
            c => return Err(self.err(format_args!("a scalar store of a {:?} register", c))),
        };
        if !(1..=8).contains(&n) {
            return Err(self.err(format_args!("a {}-byte store", n)));
        }
        let x = self.observe_bits(st, src, w)?;
        let x = self.dag.mk_zext(x, 64);
        let v = self.dag.mk_extract(x, 0, 8 * n);
        self.store_vals(st, p, &[v], path)
    }

    fn copy(&mut self, st: &mut PathState, dst: VReg, src: VReg, n: u32, path: BvId) -> Result<(), LiftErr> {
        if n > self.lay.limits.max_slot {
            return Err(self.err(format_args!("a copy of {} bytes", n)));
        }
        let (s, t) = (self.addr(st, src, None, 0)?, self.addr(st, dst, None, 0)?);
        if n == 0 {
            self.access(s, 0, path)?;
            return self.access(t, 0, path);
        }
        self.access(s, n, path)?;
        let unwritten = self.unwritten(st, s, n)?;
        let vals = self.read_mem(st, s, n);
        self.store_vals(st, t, &vals, path)?;
        let Some(bits) = unwritten else { return Ok(()) };
        // unwritten bytes land unwritten: tracked in a slot at a known offset, else refused
        let r = self.lay.info(t.region);
        let (Some(c), true) = (self.dag.as_const(t.off), self.fresh_slots && matches!(r.kind, RegionKind::Slot(_))) else {
            return Err(self.err(format_args!("a copy of unwritten bytes into {}", r.name())));
        };
        let w = st.written.get_mut(&t.region).expect("the store marked the slot");
        for (k, b) in bits.into_iter().enumerate() {
            w[c as usize + k] = b;
        }
        Ok(())
    }

    /// A compare (1 bit; None: poison): integers, or pointers into one region for equality
    fn icmp(&mut self, st: &mut PathState, c: Cond, signed: bool, a: VReg, y: RVal) -> Result<Option<BvId>, LiftErr> {
        let x = self.read(st, a)?;
        match (x, y) {
            (RVal::Unset, _) | (_, RVal::Unset) => Ok(None),
            (RVal::Bits(p), RVal::Bits(q)) if self.dag.width(p) == 64 && self.dag.width(q) == 64 => Ok(Some(int_cond(self.dag, c, signed, p, q))),
            (RVal::Ptr(p), RVal::Ptr(q)) if p.region == q.region && matches!(c, Cond::Eq | Cond::Ne) => Ok(Some(int_cond(self.dag, c, false, p.off, q.off))),
            _ => Err(self.err(format_args!("a {:?} compare of {:?} and {:?}", c, x, y))),
        }
    }

    fn cmp(&mut self, st: &mut PathState, c: Cmp) -> Result<Option<BvId>, LiftErr> {
        match c {
            Cmp::R(cc, s, a, b) => {
                let y = self.read(st, b)?;
                self.icmp(st, cc, s, a, y)
            }
            Cmp::K(cc, s, a, k) => {
                let y = RVal::Bits(self.dag.mk_const(64, k as u64 as u128));
                self.icmp(st, cc, s, a, y)
            }
            Cmp::F(cc, w, a, b) => match (self.bits(st, a, fw(w))?, self.bits(st, b, fw(w))?) {
                (Some(x), Some(y)) => Ok(Some(fcmp(self.dag, cc, x, y))),
                _ => Ok(None),
            },
            Cmp::O(..) => Err(self.err("an overflow branch")),
        }
    }

    fn ibin(&mut self, st: &mut PathState, op: IOp, it: IntTy, d: VReg, a: VReg, y: RVal, path: BvId) -> Result<(), LiftErr> {
        let x = self.read(st, a)?;
        let wide = it.bits == 0 || it.bits >= 64;
        let r = match (x, y) {
            (RVal::Ptr(p), RVal::Bits(k)) if wide && matches!(op, IOp::Add | IOp::Sub) => {
                let off = if op == IOp::Add { self.dag.mk_add(p.off, k) } else { self.dag.mk_sub(p.off, k) };
                RVal::Ptr(SymPtr { region: p.region, off })
            }
            (RVal::Bits(k), RVal::Ptr(p)) if wide && op == IOp::Add => RVal::Ptr(SymPtr { region: p.region, off: self.dag.mk_add(p.off, k) }),
            (RVal::Ptr(p), RVal::Ptr(q)) if wide && op == IOp::Sub && p.region == q.region => RVal::Bits(self.dag.mk_sub(p.off, q.off)),
            (_, RVal::Unset) if matches!(op, IOp::Div | IOp::Rem) => return Err(self.err(format_args!("a division by poison into v{}", d.0))),
            (RVal::Unset, RVal::Bits(_) | RVal::Unset) | (RVal::Bits(_), RVal::Unset) => RVal::Unset,
            (RVal::Bits(p), RVal::Bits(q)) if self.dag.width(p) == 64 && self.dag.width(q) == 64 => RVal::Bits(self.int_bin(op, it, p, q, path)),
            _ => return Err(self.err(format_args!("{:?} of {:?} and {:?}", op, x, y))),
        };
        if let (RVal::Bits(base), RVal::Bits(v)) = (x, r) {
            if self.facts && it.bits == 64 && matches!(op, IOp::Add | IOp::Sub) {
                self.offset_fact(d, base, v, path);
            }
        }
        st.regs[d.0 as usize] = r;
        Ok(())
    }

    /// An offset marked non-null (`ptr.add`: in bounds of what `base` points to, its only
    /// definition) from a base that is: what passes::fold_nonnull reads of the mark
    fn offset_fact(&mut self, d: VReg, base: BvId, v: BvId, path: BvId) {
        let f = self.f;
        if !f.has(d, NONNULL) {
            return;
        }
        let mut defs = f.params.iter().filter(|p| p.vreg == d).count();
        for i in f.blocks.iter().flat_map(|b| b.insts) {
            i.for_defs(&f.ops, |x| defs += (x == d) as usize);
        }
        if defs != 1 {
            return;
        }
        let z = self.dag.mk_const(64, 0);
        let (null, some) = (self.dag.mk_eq(base, z), self.dag.mk_ne(v, z));
        let off_path = self.dag.mk_not(path);
        let implied = self.dag.mk_or(null, some);
        let implied = self.dag.mk_or(off_path, implied);
        self.lay.facts.push(implied);
    }

    fn int_bin(&mut self, op: IOp, it: IntTy, a: BvId, b: BvId, path: BvId) -> BvId {
        let d = &mut *self.dag;
        let bits = (it.bits as u16).clamp(1, 64);
        let mut bad = None;
        let r = match op {
            IOp::Add => d.mk_add(a, b),
            IOp::Sub => d.mk_sub(a, b),
            IOp::Mul => d.mk_mul(a, b),
            IOp::And => d.mk_and(a, b),
            IOp::Or => d.mk_or(a, b),
            IOp::Xor => d.mk_xor(a, b),
            IOp::Shl | IOp::Shr => {
                let m = d.mk_const(64, 63);
                let s = d.mk_and(b, m);
                match (op, it.signed) {
                    (IOp::Shl, _) => d.mk_shl(a, s),
                    (_, true) => d.mk_ashr(a, s),
                    _ => d.mk_lshr(a, s),
                }
            }
            IOp::MulHi if it.signed => d.mk_smulhi(a, b),
            IOp::MulHi => d.mk_umulhi(a, b),
            IOp::Rotl => rotl(d, a, b, bits),
            IOp::Bzhi => {
                let m = d.mk_const(64, 63);
                let n = d.mk_and(b, m);
                let one = d.mk_const(64, 1);
                let s = d.mk_shl(one, n);
                let low = d.mk_sub(s, one);
                d.mk_and(a, low)
            }
            IOp::Div | IOp::Rem => {
                let (r, u) = div_rem(d, op, it, a, b);
                bad = Some(u);
                r
            }
            _ => {
                let (k, castagnoli) = op.crc32().expect("the remaining ops are CRCs");
                crc32(d, k as u16, castagnoli, a, b)
            }
        };
        let r = ext_ty(d, r, it);
        if let Some(u) = bad {
            self.note_ub(path, u);
        }
        r
    }

    fn conv(&mut self, st: &mut PathState, c: Conv, d: VReg, a: VReg) -> Result<(), LiftErr> {
        let r = match c {
            Conv::IntToInt(it) => self.bits(st, a, 64)?.map(|x| ext_ty(self.dag, x, it)),
            Conv::IntToF(from, w) => self.bits(st, a, 64)?.map(|x| {
                let bits = if from.bits == 0 || from.bits >= 64 { 64 } else { from.bits as u16 };
                let s = self.dag.mk_extract(x, 0, bits);
                self.dag.mk_fp(FpOpKind::IToF { src_bits: bits as u8, signed: from.signed }, fw(w), &[s])
            }),
            Conv::FToInt(w, it) => self.bits(st, a, fw(w))?.map(|x| {
                // Rust `as`: 8, 16 and 32 bits by their type, anything else as 64
                let bits = if matches!(it.bits, 8 | 16 | 32) { it.bits as u16 } else { 64 };
                let r = self.dag.mk_fp(FpOpKind::FToI { dst_bits: bits as u8, signed: it.signed }, bits, &[x]);
                if it.signed {
                    self.dag.mk_sext(r, 64)
                } else {
                    self.dag.mk_zext(r, 64)
                }
            }),
            Conv::F32ToF64 => self.bits(st, a, 32)?.map(|x| self.dag.mk_fp(FpOpKind::F32ToF64, 64, &[x])),
            Conv::F64ToF32 => self.bits(st, a, 64)?.map(|x| self.dag.mk_fp(FpOpKind::F64ToF32, 32, &[x])),
            Conv::BitsToF(w) => self.bits(st, a, 64)?.map(|x| if w { x } else { self.dag.mk_extract(x, 0, 32) }),
            Conv::FToBits(w) => self.bits(st, a, fw(w))?.map(|x| self.dag.mk_zext(x, 64)),
        };
        st.regs[d.0 as usize] = r.map_or(RVal::Unset, RVal::Bits);
        Ok(())
    }

    fn set_vec(st: &mut PathState, d: VReg, h: Vec<BvId>) {
        st.regs[d.0 as usize] = if h.len() == 2 { RVal::Wide(h[0], h[1]) } else { RVal::Bits(h[0]) };
    }

    fn vx(&mut self, st: &mut PathState, op: VX, d: VReg, a: VReg, b: VReg) -> Result<(), LiftErr> {
        macro_rules! or_poison {
            ($e:expr) => {
                match $e {
                    Some(x) => x,
                    None => {
                        st.regs[d.0 as usize] = RVal::Unset;
                        return Ok(());
                    }
                }
            };
        }
        match op {
            VX::Splat(w) => {
                let x = or_poison!(self.bits(st, a, 64)?);
                let bits = w.bits() as u16;
                let l = self.dag.mk_extract(x, 0, bits);
                let v = join(self.dag, &vec![l; (128 / bits) as usize]);
                Self::set_vec(st, d, vec![v; self.halves_of(d)]);
            }
            VX::FromLo64 => {
                let x = or_poison!(self.bits(st, a, 64)?);
                st.regs[d.0 as usize] = RVal::Bits(self.dag.mk_zext(x, 128));
            }
            VX::Insert(w, k) => {
                let h = or_poison!(self.halves(st, a, 1)?);
                let x = or_poison!(self.bits(st, b, 64)?);
                let bits = w.bits() as u16;
                if k as u16 >= 128 / bits {
                    return Err(self.err(format_args!("{:?}", op)));
                }
                let l = self.dag.mk_extract(x, 0, bits);
                st.regs[d.0 as usize] = RVal::Bits(with_lane(self.dag, h[0], bits, k as usize, l));
            }
            VX::Join => {
                let lo = or_poison!(self.halves(st, a, 1)?);
                let hi = or_poison!(self.halves(st, b, 1)?);
                st.regs[d.0 as usize] = RVal::Wide(lo[0], hi[0]);
            }
            VX::Half(high) => {
                let h = or_poison!(self.halves(st, a, 2)?);
                st.regs[d.0 as usize] = RVal::Bits(h[high as usize]);
            }
            _ if op.scalar_result() => {
                let h = or_poison!(self.halves(st, a, 1)?);
                let r = vx_scalar(self.dag, op, h[0]).map_err(|e| self.err(e))?;
                st.regs[d.0 as usize] = RVal::Bits(r);
            }
            _ => {
                let n = self.halves_of(d);
                let ha = or_poison!(self.halves(st, a, n)?);
                let hb = if op.arity() == 1 { ha.clone() } else { or_poison!(self.halves(st, b, n)?) };
                let mut out = Vec::with_capacity(n);
                for (&x, &y) in ha.iter().zip(&hb) {
                    out.push(vx128(self.dag, op, x, y).map_err(|e| self.err(e))?);
                }
                Self::set_vec(st, d, out);
            }
        }
        Ok(())
    }

    /// One instruction, `path` (1 bit) the condition of the path it runs on
    fn step(&mut self, st: &mut PathState, i: &Inst, path: BvId) -> Result<(), LiftErr> {
        self.steps += 1;
        if self.steps > self.lay.limits.max_steps {
            return Err(self.err(format_args!("more than {} instructions", self.lay.limits.max_steps)));
        }
        macro_rules! or_poison {
            ($e:expr, $d:expr) => {
                match $e {
                    Some(x) => x,
                    None => {
                        st.regs[$d.0 as usize] = RVal::Unset;
                        return Ok(());
                    }
                }
            };
        }
        match *i {
            Inst::Iconst(d, k) => st.regs[d.0 as usize] = RVal::Bits(self.dag.mk_const(64, k as u64 as u128)),
            Inst::Fconst(d, b, w) => {
                let x = if w { self.dag.mk_const(64, b as u128) } else { self.dag.mk_const(32, b as u32 as u128) };
                st.regs[d.0 as usize] = RVal::Bits(x);
            }
            Inst::Mov(d, s) => st.regs[d.0 as usize] = self.read(st, s)?,
            Inst::IBin(op, it, d, a, b) => {
                let y = self.read(st, b)?;
                self.ibin(st, op, it, d, a, y, path)?;
            }
            Inst::IBinI(op, it, d, a, k) => {
                let y = RVal::Bits(self.dag.mk_const(64, k as u64 as u128));
                self.ibin(st, op, it, d, a, y, path)?;
            }
            Inst::INeg(it, d, a) | Inst::INot(it, d, a) => {
                let x = or_poison!(self.bits(st, a, 64)?, d);
                let r = if matches!(i, Inst::INeg(..)) { self.dag.mk_neg(x) } else { self.dag.mk_not(x) };
                st.regs[d.0 as usize] = RVal::Bits(ext_ty(self.dag, r, it));
            }
            Inst::IBit(op, d, a) => {
                let x = or_poison!(self.bits(st, a, 64)?, d);
                let r = match op {
                    BitOp::Popcnt => self.dag.mk_popcnt(x),
                    BitOp::Clz => self.dag.mk_clz(x),
                    BitOp::Ctz => self.dag.mk_ctz(x),
                    BitOp::Bswap => self.dag.mk_bswap(x),
                    BitOp::Rev => self.dag.mk_bitrev(x),
                };
                st.regs[d.0 as usize] = RVal::Bits(r);
            }
            Inst::ICmp(c, s, d, a, b) => {
                let y = self.read(st, b)?;
                let t = or_poison!(self.icmp(st, c, s, a, y)?, d);
                st.regs[d.0 as usize] = RVal::Bits(self.dag.mk_zext(t, 64));
            }
            Inst::ICmpI(c, s, d, a, k) => {
                let y = RVal::Bits(self.dag.mk_const(64, k as u64 as u128));
                let t = or_poison!(self.icmp(st, c, s, a, y)?, d);
                st.regs[d.0 as usize] = RVal::Bits(self.dag.mk_zext(t, 64));
            }
            Inst::FBin(op, w, d, a, b) => {
                let x = or_poison!(self.bits(st, a, fw(w))?, d);
                let y = or_poison!(self.bits(st, b, fw(w))?, d);
                st.regs[d.0 as usize] = RVal::Bits(fp_bin(self.dag, op, fw(w), x, y));
            }
            Inst::FUnary(op, w, d, a) => {
                let x = or_poison!(self.bits(st, a, fw(w))?, d);
                st.regs[d.0 as usize] = RVal::Bits(fp_un(self.dag, op, fw(w), x));
            }
            Inst::FCmp(c, w, d, a, b) => {
                let x = or_poison!(self.bits(st, a, fw(w))?, d);
                let y = or_poison!(self.bits(st, b, fw(w))?, d);
                let t = fcmp(self.dag, c, x, y);
                st.regs[d.0 as usize] = RVal::Bits(self.dag.mk_zext(t, 64));
            }
            Inst::FMulAdd(np, na, w, d, a, b, c) => {
                let x = or_poison!(self.bits(st, a, fw(w))?, d);
                let y = or_poison!(self.bits(st, b, fw(w))?, d);
                let z = or_poison!(self.bits(st, c, fw(w))?, d);
                let (x, z) = (fneg_if(self.dag, x, np, false), fneg_if(self.dag, z, na, false));
                st.regs[d.0 as usize] = RVal::Bits(self.dag.mk_fp(FpOpKind::Fma { neg_prod: false, neg_add: false }, fw(w), &[x, y, z]));
            }
            Inst::Conv(c, d, a) => self.conv(st, c, d, a)?,
            Inst::Load(m, d, base, off) => {
                let p = self.addr(st, base, None, off)?;
                self.load_mem(st, m, d, p, path)?;
            }
            Inst::LoadX(m, d, base, idx, sh, off) => {
                let p = self.addr(st, base, Some((idx, sh)), off)?;
                self.load_mem(st, m, d, p, path)?;
            }
            Inst::Store(m, base, off, src) => {
                let p = self.addr(st, base, None, off)?;
                self.store_mem(st, m, p, src, path)?;
            }
            Inst::StoreX(m, base, idx, sh, off, src) => {
                let p = self.addr(st, base, Some((idx, sh)), off)?;
                self.store_mem(st, m, p, src, path)?;
            }
            Inst::SlotAddr(d, s) => st.regs[d.0 as usize] = RVal::Ptr(self.lay.slot(self.dag, self.f, s)?),
            Inst::Copy(dst, src, n) => self.copy(st, dst, src, n, path)?,
            Inst::Sel(d, c, a, b) => {
                let cb = match self.read(st, c)? {
                    RVal::Bits(x) if self.dag.width(x) == 64 => {
                        let z = self.dag.mk_const(64, 0);
                        self.dag.mk_ne(x, z)
                    }
                    RVal::Unset => {
                        st.regs[d.0 as usize] = RVal::Unset;
                        return Ok(());
                    }
                    other => return Err(self.err(format_args!("a select on {:?}", other))),
                };
                let (x, y) = (self.read(st, a)?, self.read(st, b)?);
                st.regs[d.0 as usize] = merge_val(self.dag, cb, x, y);
            }
            Inst::SelCmp(d, c, a, b) => {
                let cb = or_poison!(self.cmp(st, self.f.ops.cmp(c))?, d);
                let (x, y) = (self.read(st, a)?, self.read(st, b)?);
                st.regs[d.0 as usize] = merge_val(self.dag, cb, x, y);
            }
            Inst::StorageDead(_) => {}
            Inst::VSel(d, m, a, b) => {
                let n = self.halves_of(d);
                let hm = or_poison!(self.halves(st, m, n)?, d);
                let ha = or_poison!(self.halves(st, a, n)?, d);
                let hb = or_poison!(self.halves(st, b, n)?, d);
                let mut out = Vec::with_capacity(n);
                for k in 0..n {
                    let t = self.dag.mk_and(hm[k], ha[k]);
                    let nm = self.dag.mk_not(hm[k]);
                    let e = self.dag.mk_and(nm, hb[k]);
                    out.push(self.dag.mk_or(t, e));
                }
                Self::set_vec(st, d, out);
            }
            Inst::VFma(np, na, keep, w, d, a, b, c) => {
                let n = self.halves_of(d);
                let ha = or_poison!(self.halves(st, a, n)?, d);
                let hb = or_poison!(self.halves(st, b, n)?, d);
                let hc = or_poison!(self.halves(st, c, n)?, d);
                let bits = fw(w);
                let mut out = Vec::with_capacity(n);
                for k in 0..n {
                    let (la, lb, lc) = (lanes(self.dag, ha[k], bits), lanes(self.dag, hb[k], bits), lanes(self.dag, hc[k], bits));
                    let mut r = Vec::with_capacity(la.len());
                    for j in 0..la.len() {
                        let x = fneg_if(self.dag, la[j], np, keep);
                        let z = fneg_if(self.dag, lc[j], na, keep);
                        r.push(self.dag.mk_fp(FpOpKind::Fma { neg_prod: false, neg_add: false }, bits, &[x, lb[j], z]));
                    }
                    out.push(join(self.dag, &r));
                }
                Self::set_vec(st, d, out);
            }
            Inst::VSplat(d, s) => {
                let x = or_poison!(self.word(st, s)?, d);
                let v = join(self.dag, &[x; 4]);
                Self::set_vec(st, d, vec![v; self.halves_of(d)]);
            }
            Inst::VConst(d, k) => {
                let x = self.dag.mk_const(32, k as u128);
                let v = join(self.dag, &[x; 4]);
                Self::set_vec(st, d, vec![v; self.halves_of(d)]);
            }
            Inst::VExtract(d, v, l) => {
                let h = or_poison!(self.halves(st, v, 1)?, d);
                let x = self.dag.mk_extract(h[0], 32 * (l & 3) as u16, 32);
                st.regs[d.0 as usize] = RVal::Bits(if self.cls(d) == Cls::F32 { x } else { self.dag.mk_sext(x, 64) });
            }
            Inst::VInsert(d, v, l, s) => {
                let h = or_poison!(self.halves(st, v, 1)?, d);
                let x = or_poison!(self.word(st, s)?, d);
                st.regs[d.0 as usize] = RVal::Bits(with_lane(self.dag, h[0], 32, (l & 3) as usize, x));
            }
            Inst::VLoad(d, base, off) => {
                let p = self.addr(st, base, None, off)?;
                let n = self.halves_of(d) as u32;
                match self.load_bytes(st, p, 16 * n, path)? {
                    Some(h) => Self::set_vec(st, d, h),
                    None => st.regs[d.0 as usize] = RVal::Unset,
                }
            }
            Inst::VLoadX(d, base, idx, sh, off) => {
                let p = self.addr(st, base, Some((idx, sh)), off)?;
                let n = self.halves_of(d) as u32;
                match self.load_bytes(st, p, 16 * n, path)? {
                    Some(h) => Self::set_vec(st, d, h),
                    None => st.regs[d.0 as usize] = RVal::Unset,
                }
            }
            Inst::VStore(base, off, src) | Inst::VStoreX(base, _, _, off, src) => {
                let idx = if let Inst::VStoreX(_, x, sh, ..) = *i { Some((x, sh)) } else { None };
                let p = self.addr(st, base, idx, off)?;
                let n = self.halves_of(src);
                let Some(h) = self.halves(st, src, n)? else { return Err(self.err(format_args!("a store of poison v{}", src.0))) };
                self.store_vals(st, p, &h, path)?;
            }
            Inst::VAny(d, v) => {
                let n = self.halves_of(v);
                let h = or_poison!(self.halves(st, v, n)?, d);
                let z = self.dag.mk_const(128, 0);
                let mut any = self.dag.mk_bool(false);
                for x in h {
                    let nz = self.dag.mk_ne(x, z);
                    any = self.dag.mk_or(any, nz);
                }
                st.regs[d.0 as usize] = RVal::Bits(self.dag.mk_zext(any, 64));
            }
            Inst::VShuffle(d, a, b, idx) => {
                let n = self.halves_of(d);
                let ha = or_poison!(self.halves(st, a, n)?, d);
                let hb = or_poison!(self.halves(st, b, n)?, d);
                let zero = self.dag.mk_const(8, 0);
                let mut out = Vec::with_capacity(n);
                for k in 0..n {
                    let mut bytes = lanes(self.dag, ha[k], 8);
                    bytes.extend(lanes(self.dag, hb[k], 8));
                    let r: Vec<BvId> = self.f.ops.shuffle(idx).iter().map(|&j| if j < 32 { bytes[j as usize] } else { zero }).collect();
                    out.push(join(self.dag, &r));
                }
                Self::set_vec(st, d, out);
            }
            Inst::VX(op, d, a, b) => self.vx(st, op, d, a, b)?,
            Inst::VX3(op @ (VX::SDot | VX::UDot), d, c, a, b) => {
                let n = self.halves_of(d);
                let hc = or_poison!(self.halves(st, c, n)?, d);
                let ha = or_poison!(self.halves(st, a, n)?, d);
                let hb = or_poison!(self.halves(st, b, n)?, d);
                let out = (0..n).map(|k| dot(self.dag, op == VX::SDot, hc[k], ha[k], hb[k])).collect();
                Self::set_vec(st, d, out);
            }
            any_call!() => return Err(self.err("a call")),
            Inst::VX3(..)
            | Inst::Coverage { .. }
            | Inst::Addr(..)
            | Inst::FnAddr(..)
            | Inst::TlsAddr(..)
            | Inst::TlsStatic(..)
            | Inst::AtomicLoad(..)
            | Inst::AtomicStore(..)
            | Inst::AtomicRmw(..)
            | Inst::AtomicCas(..)
            | Inst::Fence(..)
            | Inst::FpEnv(..)
            | Inst::Cpuid(..)
            | Inst::Xgetbv(..)
            | Inst::VGather(..)
            | Inst::VTbl(..)
            // masked lanes read and write conditionally: not modelled
            | Inst::VMaskLoad(..)
            | Inst::VMaskStore(..) => return Err(self.err(format_args!("{:?}", i))),
        }
        Ok(())
    }

    fn exit(&mut self, st: &mut PathState, t: &Term, path: BvId) -> Result<Exit, LiftErr> {
        Ok(match t {
            Term::Jump(t) => Exit::Jump(*t),
            Term::Branch(c, t, e) => {
                let x = self.observe_bits(st, *c, 64)?;
                let z = self.dag.mk_const(64, 0);
                Exit::Branch { cond: self.dag.mk_ne(x, z), taken: *t, other: *e }
            }
            Term::BranchCmp(c, t, e) => match self.cmp(st, self.f.ops.cmp(*c))? {
                Some(cond) => Exit::Branch { cond, taken: *t, other: *e },
                None => return Err(self.err("a branch on poison")),
            },
            Term::Switch(v, table) => Exit::Switch { val: self.observe_bits(st, *v, 64)?, table: Arc::new(self.f.ops.switch(*table).clone()) },
            any_ret!() => {
                let vs = self.f.ops.as_ret(t).unwrap();
                let mut out = Vec::with_capacity(vs.len());
                for &v in vs {
                    match self.read(st, v)? {
                        RVal::Unset => return Err(self.err(format_args!("a return of poison v{}", v.0))),
                        x => out.push(x),
                    }
                }
                Exit::Ret(out)
            }
            Term::Unreachable => {
                let yes = self.dag.mk_bool(true);
                self.note_ub(path, yes);
                Exit::Unreachable
            }
            Term::Invoke(..) | Term::Resume => return Err(self.err("unwinding (Invoke / Resume)")),
        })
    }
}

/// The blocks reachable from the entry in topological order; a loop refuses
fn acyclic_order(f: &Func) -> Result<Vec<usize>, LiftErr> {
    let nb = f.blocks.len();
    if nb == 0 {
        return Err(LiftErr::unsupported(0, format!("{}: no blocks", f.name())));
    }
    let mut state = vec![0u8; nb];
    let mut post = Vec::with_capacity(nb);
    let mut stack: Vec<(usize, Vec<u32>, usize)> = vec![(0, f.blocks[0].term.succs(&f.ops).collect(), 0)];
    state[0] = 1;
    while let Some(top) = stack.last_mut() {
        let Some(&t) = top.1.get(top.2) else {
            let b = top.0;
            stack.pop();
            state[b] = 2;
            post.push(b);
            continue;
        };
        top.2 += 1;
        let t = t as usize;
        match state.get(t) {
            None => return Err(LiftErr::unsupported(0, format!("{}: a branch to block {} of {}", f.name(), t, nb))),
            Some(0) => {
                state[t] = 1;
                stack.push((t, f.blocks[t].term.succs(&f.ops).collect(), 0));
            }
            Some(1) => return Err(LiftErr::unsupported(t, format!("{}: a loop at block {}", f.name(), t))),
            Some(_) => {}
        }
    }
    post.reverse();
    Ok(post)
}

/// Paths reaching one block, those with the same memory merged (registers through `Ite` on
/// their disjoint path conditions)
fn merge_paths(d: &mut Dag, entries: Vec<(BvId, PathState)>) -> Vec<(BvId, PathState)> {
    let mut groups: Vec<(BvId, PathState)> = Vec::new();
    for (c, st) in entries {
        match groups.iter_mut().find(|g| g.1.mem == st.mem) {
            Some(g) => {
                for (x, &y) in g.1.regs.iter_mut().zip(&st.regs) {
                    *x = merge_val(d, c, y, *x);
                }
                for (r, w) in g.1.written.iter_mut() {
                    match st.written.get(r) {
                        Some(v) => w.iter_mut().zip(v).for_each(|(a, b)| *a &= *b),
                        None => w.fill(false),
                    }
                }
                g.0 = d.mk_or(g.0, c);
            }
            None => groups.push((c, st)),
        }
    }
    groups
}

/// Each distinct target of a jump table and when it is taken
fn switch_arms(d: &mut Dag, val: BvId, t: &SwitchTable) -> Vec<(u32, BvId)> {
    let min = d.mk_const(64, t.min as u64 as u128);
    let x = d.mk_sub(val, min);
    let n = d.mk_const(64, t.targets.len() as u128);
    let inside = d.mk_ult(x, n);
    let outside = d.mk_not(inside);
    let mut arms = Vec::with_capacity(t.succ.len());
    for &s in &t.succ {
        let mut c = if s == t.default { outside } else { d.mk_bool(false) };
        for (k, &tk) in t.targets.iter().enumerate() {
            if tk == s {
                let kc = d.mk_const(64, k as u128);
                let e = d.mk_eq(x, kc);
                c = d.mk_or(c, e);
            }
        }
        arms.push((s, c));
    }
    arms
}

/// A lifted function: every return (its path condition, values and memory), its undefined
/// behaviour and its stores
struct FuncLift {
    leaves: Vec<(BvId, Vec<RVal>, MemId)>,
    ub: BvId,
    writes: Writes,
}

fn lift_func(dag: &mut Dag, lay: &mut Layout, f: &Func, facts: bool) -> Result<FuncLift, LiftErr> {
    let limits = lay.limits;
    if f.blocks.len() > limits.max_blocks {
        return Err(LiftErr::unsupported(0, format!("{}: {} blocks", f.name(), f.blocks.len())));
    }
    let order = acyclic_order(f)?;
    let mut regs = vec![RVal::Unset; f.vregs.len()];
    for (k, p) in f.params.iter().enumerate() {
        regs[p.vreg.0 as usize] = lay.params[k];
    }
    let yes = dag.mk_bool(true);
    let mut pending: Vec<Vec<(BvId, PathState)>> = vec![Vec::new(); f.blocks.len()];
    pending[0].push((yes, PathState { regs, mem: MemId::INIT, written: FxHashMap::default() }));
    let mut leaves = Vec::new();
    let mut lift = Lift::new(dag, lay, f, facts, true);
    for b in order {
        let entries = std::mem::take(&mut pending[b]);
        for (path, mut st) in merge_paths(lift.dag, entries) {
            lift.block = b;
            for i in f.blocks.insts(b) {
                lift.step(&mut st, i, path)?;
            }
            match lift.exit(&mut st, &f.blocks[b].term, path)? {
                Exit::Jump(t) => pending[t as usize].push((path, st)),
                Exit::Branch { cond, taken, other } => {
                    let nc = lift.dag.mk_not(cond);
                    let (pt, po) = (lift.dag.mk_and(path, cond), lift.dag.mk_and(path, nc));
                    if lift.dag.as_const(po) != Some(0) {
                        pending[other as usize].push((po, st.clone()));
                    }
                    if lift.dag.as_const(pt) != Some(0) {
                        pending[taken as usize].push((pt, st));
                    }
                }
                Exit::Switch { val, table } => {
                    for (t, c) in switch_arms(lift.dag, val, &table) {
                        let pc = lift.dag.mk_and(path, c);
                        if lift.dag.as_const(pc) != Some(0) {
                            pending[t as usize].push((pc, st.clone()));
                        }
                    }
                }
                Exit::Ret(vals) => leaves.push((path, vals, st.mem)),
                Exit::Unreachable => {}
            }
        }
        if pending.iter().map(|p| p.len()).sum::<usize>() + leaves.len() > limits.max_paths {
            return Err(lift.err(format_args!("more than {} paths", limits.max_paths)));
        }
    }
    Ok(FuncLift { leaves, ub: lift.ub, writes: lift.writes })
}

/// A lifted block: its registers at the exit (`Entry` where it wrote none), memory, undefined
/// behaviour, exit and stores
struct BlockLift {
    regs: Vec<RVal>,
    mem: MemId,
    ub: BvId,
    exit: Exit,
    writes: Writes,
}

fn lift_block(dag: &mut Dag, lay: &mut Layout, f: &Func, b: usize, facts: bool) -> Result<BlockLift, LiftErr> {
    let Some(blk) = f.blocks.get(b) else { return Err(LiftErr::unsupported(b, format!("{}: no block {}", f.name(), b))) };
    let yes = dag.mk_bool(true);
    let mut st = PathState { regs: vec![RVal::Entry; f.vregs.len()], mem: MemId::INIT, written: FxHashMap::default() };
    let mut lift = Lift::new(dag, lay, f, facts, false);
    lift.block = b;
    for i in blk.insts {
        lift.step(&mut st, i, yes)?;
    }
    let exit = lift.exit(&mut st, &blk.term, yes)?;
    Ok(BlockLift { regs: st.regs, mem: st.mem, ub: lift.ub, exit, writes: lift.writes })
}

// ---- obligations

/// What proves two lifts equivalent: `goal` holds for every input satisfying `pre`
pub struct Obligation {
    /// 1-bit facts assumed: the inputs' declared ranges, and the first function defined
    pub pre: Vec<BvId>,
    /// 1 bit: the second function is defined and every output equals the first's
    pub goal: BvId,
    /// The outputs compared, for reports: what, the first function's, the second's
    pub outputs: Vec<(String, BvId, BvId)>,
    /// 1 bit: the second function's undefined behaviour
    pub ub_after: BvId,
}

fn compare(d: &mut Dag, outs: &mut Vec<(String, BvId, BvId)>, what: String, x: RVal, y: RVal) -> Result<(), LiftErr> {
    match (x, y) {
        (RVal::Bits(a), RVal::Bits(b)) if d.width(a) == d.width(b) => outs.push((what, a, b)),
        (RVal::Wide(a1, a2), RVal::Wide(b1, b2)) => {
            outs.push((format!("{} (low half)", what), a1, b1));
            outs.push((format!("{} (high half)", what), a2, b2));
        }
        (RVal::Ptr(p), RVal::Ptr(q)) if p.region == q.region => outs.push((format!("{} (offset)", what), p.off, q.off)),
        _ => return Err(LiftErr::unsupported(0, format!("{}: {:?} and {:?} do not compare", what, x, y))),
    }
    Ok(())
}

/// One value over every leaf: the value of the leaf whose path condition holds (zero bits when
/// there is none: no input returns)
fn merge_leaf_vals(d: &mut Dag, vals: &[(BvId, RVal)], cls: Cls) -> Result<RVal, LiftErr> {
    let Some((last, rest)) = vals.split_last() else {
        let z = d.mk_const(class_bits(cls).min(128), 0);
        return Ok(if cls == Cls::V256 { RVal::Wide(z, z) } else { RVal::Bits(z) });
    };
    let mut acc = last.1;
    for &(c, v) in rest.iter().rev() {
        acc = merge_val(d, c, v, acc);
    }
    if acc == RVal::Unset {
        return Err(LiftErr::unsupported(0, "return values that do not merge"));
    }
    Ok(acc)
}

/// The bytes of `r` either side stored compared, over each side's memories at its exits (path
/// condition, memory): by offset, or at one probe offset (a free variable) once a store's offset
/// is symbolic
fn compare_mem(d: &mut Dag, lay: &mut Layout, outs: &mut Vec<(String, BvId, BvId)>, r: Region, w: &WriteSet, mb: &[(BvId, MemId)], ma: &[(BvId, MemId)]) -> Result<(), LiftErr> {
    fn merged(d: &mut Dag, mems: &[(BvId, MemId)], p: SymPtr, n: u8) -> BvId {
        let Some((last, rest)) = mems.split_last() else { return d.mk_load(MemId::INIT, p, n) };
        let mut acc = d.mk_load(last.1, p, n);
        for &(c, m) in rest.iter().rev() {
            let v = d.mk_load(m, p, n);
            acc = d.mk_ite(c, v, acc);
        }
        acc
    }
    if w.symbolic {
        let q = lay.var(d, 64, format!("probe offset into {}", r.name()))?;
        let cap = d.mk_const(64, r.cap as u128);
        let inside = d.mk_ult(q, cap);
        lay.facts.push(inside);
        let p = SymPtr { region: r.id, off: q };
        let (x, y) = (merged(d, mb, p, 1), merged(d, ma, p, 1));
        outs.push((format!("{} at the probe offset", r.name()), x, y));
        return Ok(());
    }
    let mut k = 0;
    while k < w.bytes.len() {
        if !w.bytes[k] {
            k += 1;
            continue;
        }
        let start = k;
        while k < w.bytes.len() && w.bytes[k] && k - start < 16 {
            k += 1;
        }
        let off = d.mk_const(64, start as u128);
        let p = SymPtr { region: r.id, off };
        let (x, y) = (merged(d, mb, p, (k - start) as u8), merged(d, ma, p, (k - start) as u8));
        outs.push((format!("{}[{}..{}]", r.name(), start, k), x, y));
    }
    Ok(())
}

/// The two lifts' stores, region by region
fn union_writes(a: &Writes, b: &Writes) -> Vec<(u16, WriteSet)> {
    let mut out: Vec<(u16, WriteSet)> = Vec::new();
    for (&r, w) in a.iter().chain(b) {
        match out.iter_mut().find(|x| x.0 == r) {
            Some(x) => {
                x.1.symbolic |= w.symbolic;
                x.1.bytes.iter_mut().zip(&w.bytes).for_each(|(p, q)| *p |= *q);
            }
            None => out.push((r, w.clone())),
        }
    }
    out.sort_by_key(|x| x.0);
    out
}

fn finish(d: &mut Dag, lay: Layout, outputs: Vec<(String, BvId, BvId)>, ub_before: BvId, ub_after: BvId) -> (Obligation, Layout) {
    let mut goal = d.mk_not(ub_after);
    for &(_, x, y) in &outputs {
        let e = d.mk_eq(x, y);
        goal = d.mk_and(goal, e);
    }
    let mut pre = lay.facts.clone();
    pre.push(d.mk_not(ub_before));
    (Obligation { pre, goal, outputs, ub_after }, lay)
}

/// 512-bit vectors are not modelled (`RVal::Wide` holds two 128-bit halves): a body with one refuses
fn no_v512(before: &Func, after: &Func) -> Result<(), LiftErr> {
    match [before, after].iter().find(|f| f.vregs.iter().any(|i| i.cls() == Cls::V512)) {
        Some(f) => Err(LiftErr::unsupported(0, format!("{}: a 512-bit vector", f.name()))),
        None => Ok(()),
    }
}

/// `before` and `after` lifted whole into `dag` (each acyclic, without calls, at most
/// [`RirLimits::max_blocks`] blocks), and what makes them equivalent: `after` defined wherever
/// `before` is, the same return values, the same bytes in every caller buffer
pub fn func_obligation(dag: &mut Dag, before: &Func, after: &Func, limits: RirLimits) -> Result<(Obligation, Layout), LiftErr> {
    no_v512(before, after)?;
    if before.rets() != after.rets() {
        return Err(LiftErr::unsupported(0, "the return classes differ"));
    }
    let insts: Vec<(&OpPool, &Inst)> = [before, after].into_iter().flat_map(|f| f.blocks.iter().flat_map(|b| b.insts).map(|i| (&f.ops, i))).collect();
    let mut lay = Layout::new(limits, address_roots(before.vregs.len().max(after.vregs.len()), &insts));
    lay.enter_params(dag, before, after)?;
    let b = lift_func(dag, &mut lay, before, true)?;
    let a = lift_func(dag, &mut lay, after, false)?;
    lay.check_aliasing(&[&b.writes, &a.writes], false)?;
    if b.leaves.iter().chain(&a.leaves).any(|l| l.1.len() != before.rets().len()) {
        return Err(LiftErr::unsupported(0, "a return of another arity than the signature's"));
    }
    let mut outs = Vec::new();
    for (k, &cls) in before.rets().iter().enumerate() {
        let vb: Vec<(BvId, RVal)> = b.leaves.iter().map(|l| (l.0, l.1[k])).collect();
        let va: Vec<(BvId, RVal)> = a.leaves.iter().map(|l| (l.0, l.1[k])).collect();
        let (x, y) = (merge_leaf_vals(dag, &vb, cls)?, merge_leaf_vals(dag, &va, cls)?);
        compare(dag, &mut outs, format!("return value {}", k), x, y)?;
    }
    let (mb, ma): (Vec<(BvId, MemId)>, Vec<(BvId, MemId)>) = (b.leaves.iter().map(|l| (l.0, l.2)).collect(), a.leaves.iter().map(|l| (l.0, l.2)).collect());
    for (region, w) in union_writes(&b.writes, &a.writes) {
        let r = lay.info(region);
        if matches!(r.kind, RegionKind::Param(_)) {
            compare_mem(dag, &mut lay, &mut outs, r, &w, &mb, &ma)?;
        }
    }
    Ok(finish(dag, lay, outs, b.ub, a.ub))
}

/// Block `b` of `before` and of `after` lifted into `dag` from the same entry state (every
/// register it reads before writing a variable), and what makes them equivalent: `after`'s block
/// defined wherever `before`'s is, the same exit, the same values in `live_out` (the registers
/// `after` reads later) and the same bytes in everything either stores into
pub fn block_obligation(dag: &mut Dag, before: &Func, after: &Func, b: usize, live_out: &[VReg], limits: RirLimits) -> Result<(Obligation, Layout), LiftErr> {
    let (Some(xb), Some(xa)) = (before.blocks.get(b), after.blocks.get(b)) else { return Err(LiftErr::unsupported(b, "no such block")) };
    no_v512(before, after)?;
    let insts: Vec<(&OpPool, &Inst)> = xb.insts.iter().map(|i| (&before.ops, i)).chain(xa.insts.iter().map(|i| (&after.ops, i))).collect();
    let mut lay = Layout::new(limits, address_roots(before.vregs.len().max(after.vregs.len()), &insts));
    let lb = lift_block(dag, &mut lay, before, b, true)?;
    let la = lift_block(dag, &mut lay, after, b, false)?;
    lay.check_aliasing(&[&lb.writes, &la.writes], true)?;
    let mut outs = Vec::new();
    match (&lb.exit, &la.exit) {
        // undefined behaviour carries it
        (Exit::Unreachable, _) | (_, Exit::Unreachable) => {}
        (Exit::Jump(x), Exit::Jump(y)) if x == y => {}
        (&Exit::Branch { cond: c1, taken: t1, other: e1 }, &Exit::Branch { cond: c2, taken: t2, other: e2 }) => {
            if (t1, e1) == (t2, e2) {
                outs.push(("the branch".into(), c1, c2));
            } else if (t1, e1) == (e2, t2) {
                let n2 = dag.mk_not(c2);
                outs.push(("the branch".into(), c1, n2));
            } else {
                return Err(LiftErr::unsupported(b, "the block's branch targets differ"));
            }
        }
        (Exit::Switch { val: v1, table: t1 }, Exit::Switch { val: v2, table: t2 }) if t1 == t2 => outs.push(("the switch value".into(), *v1, *v2)),
        (Exit::Ret(r1), Exit::Ret(r2)) if r1.len() == r2.len() => {
            for (k, (&x, &y)) in r1.iter().zip(r2).enumerate() {
                compare(dag, &mut outs, format!("return value {}", k), x, y)?;
            }
        }
        _ => return Err(LiftErr::unsupported(b, "the block's exits differ")),
    }
    for &v in live_out {
        let i = v.0 as usize;
        let (Some(&cb), Some(&ca)) = (before.vregs.get(i), after.vregs.get(i)) else { return Err(LiftErr::unsupported(b, format!("v{} is live after the block in one function only", v.0))) };
        if cb.cls() != ca.cls() {
            return Err(LiftErr::unsupported(b, format!("v{} changed class", v.0)));
        }
        let at_exit = |dag: &mut Dag, lay: &mut Layout, x: RVal| if x == RVal::Entry { lay.live_in(dag, v, cb.cls()) } else { Ok(x) };
        let x = at_exit(dag, &mut lay, lb.regs[i])?;
        let y = at_exit(dag, &mut lay, la.regs[i])?;
        compare(dag, &mut outs, format!("v{} after block {}", v.0, b), x, y)?;
    }
    for (region, w) in union_writes(&lb.writes, &la.writes) {
        let r = lay.info(region);
        let yes = dag.mk_bool(true);
        compare_mem(dag, &mut lay, &mut outs, r, &w, &[(yes, lb.mem)], &[(yes, la.mem)])?;
    }
    Ok(finish(dag, lay, outs, lb.ub, la.ub))
}

/// Which blocks run, and the registers live into and out of each
pub struct Liveness {
    pub reach: Vec<bool>,
    pub live_in: Vec<Vec<VReg>>,
    pub live_out: Vec<Vec<VReg>>,
}

pub fn liveness(f: &Func) -> Liveness {
    let (nb, n) = (f.blocks.len(), f.vregs.len());
    let words = n.div_ceil(64);
    let (mut reach, mut stack) = (Vec::new(), Vec::new());
    crate::regalloc::reachable_into(f, &mut reach, &mut stack);
    let (mut gen, mut kill) = (vec![0u64; nb * words], vec![0u64; nb * words]);
    let mut tu = Vec::new();
    for (bi, b) in f.blocks.iter().enumerate() {
        let (g, k) = (&mut gen[bi * words..(bi + 1) * words], &mut kill[bi * words..(bi + 1) * words]);
        let bit = |x: &[u64], v: VReg| x[v.0 as usize / 64] >> (v.0 % 64) & 1 == 1;
        for i in b.insts {
            i.for_uses(&f.ops, |u| {
                if !bit(k, u) {
                    g[u.0 as usize / 64] |= 1 << (u.0 % 64);
                }
            });
            i.for_defs(&f.ops, |d| k[d.0 as usize / 64] |= 1 << (d.0 % 64));
        }
        crate::regalloc::term_uses(&f.ops, &b.term, &mut tu);
        for &u in &tu {
            if !bit(k, u) {
                g[u.0 as usize / 64] |= 1 << (u.0 % 64);
            }
        }
    }
    let (li, lo) = crate::regalloc::solve_liveness(f, &reach, words, &gen, &kill, true);
    let sets = |x: &[u64]| -> Vec<Vec<VReg>> {
        (0..nb).map(|b| (0..n).filter(|&v| x.get(b * words + v / 64).is_some_and(|w| w >> (v % 64) & 1 == 1)).map(|v| VReg(v as u32)).collect()).collect()
    };
    Liveness { live_in: sets(&li), live_out: sets(&lo), reach }
}
