//! The operand pools of a [`Func`]: what a 24-byte `Inst` or a 16-byte `Term` has no room for.
//!
//! `Inst`, `Term` and `Callee` are plain `Copy` values. The few operations with more operands
//! name an entry here by index. An entry never changes once made: a rename or an edit makes a new
//! one (`Inst::vregs_mut`, `OpPool::edit_call`), so any number of copies of an instruction may name
//! one entry. `Func::compact_ops` drops the entries nothing names any more.

use super::*;

macro_rules! ids {
    ($($(#[$doc:meta])* $name:ident),* $(,)?) => {$(
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
        pub struct $name(pub u32);
    )*};
}
ids! {
    /// a [`CallData`]
    CallId,
    /// a [`Cmp`]
    CmpId,
    /// a [`SwitchTable`]
    SwitchId,
    /// the byte indices of an `Inst::VShuffle`
    ShufId,
    /// a [`CoverageBit`]
    CovId,
    /// a [`CSig`]
    CSigId,
    /// an [`AsmBlock`]
    AsmId,
}

/// Consecutive vregs of `OpPool::vregs`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct VRegSpan {
    pub start: u32,
    pub len: u32,
}

impl VRegSpan {
    #[inline]
    fn range(self) -> std::ops::Range<usize> {
        self.start as usize..self.start as usize + self.len as usize
    }
}

/// The bitmap word and bit an `Inst::Coverage` sets, and the thread-local that turns it off.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct CoverageBit {
    pub word: u64,
    pub mask: u64,
    pub disabled: Sym,
}

/// Call flag: the callee returns its result in memory, through the call's first argument. It only
/// writes that buffer (noalias, nocapture; see `Func::sret`), so a slot passed there is written by
/// the call, not read (forward_slot_dests_x builds such a result straight where it is copied to).
pub const CALL_SRET: u8 = 1;

/// Vregs a call holds in the instruction itself.
pub const CALL_INLINE: usize = 4;

/// A call with more than `CALL_INLINE` vregs, or a callee other than `Fn` and `Indirect`.
#[derive(Clone, Copy, Debug)]
pub struct CallData {
    pub callee: Callee,
    pub flags: u8,
    pub args: VRegSpan,
    pub rets: VRegSpan,
}

/// A call instruction, however it is stored.
#[derive(Clone, Copy, Debug)]
pub struct CallRef<'a> {
    pub callee: Callee,
    /// `CALL_*` bits
    pub flags: u8,
    pub args: &'a [VReg],
    pub rets: &'a [VReg],
}

impl CallRef<'_> {
    /// The first argument is the result buffer (`CALL_SRET`).
    #[inline]
    pub fn sret(&self) -> bool {
        self.flags & CALL_SRET != 0
    }
    /// The function slot called.
    #[inline]
    pub fn slot(&self) -> Option<u32> {
        match self.callee {
            Callee::Fn(s) | Callee::CFn(s, _) => Some(s),
            _ => None,
        }
    }
    /// The register the callee's address is in.
    #[inline]
    pub fn target(&self) -> Option<VReg> {
        match self.callee {
            Callee::Indirect(v) | Callee::CIndirect(v, _) => Some(v),
            _ => None,
        }
    }
}

/// The pools few functions use.
#[derive(Clone, Default, Debug)]
struct RareOps {
    cmps: Vec<Cmp>,
    switches: Vec<SwitchTable>,
    shuffles: Vec<[u8; 16]>,
    covs: Vec<CoverageBit>,
    csigs: Vec<CSig>,
    asms: Vec<AsmBlock>,
}

/// The operand pools of one function. A field of its own in `Func`, so a pass can read operands
/// while it changes the blocks.
#[derive(Clone, Default, Debug)]
pub struct OpPool {
    vregs: Vec<VReg>,
    calls: Vec<CallData>,
    rare: Option<Box<RareOps>>,
}

/// Where `OpPool::append` put another pool's entries.
#[derive(Clone, Copy, Debug)]
pub struct OpBase {
    vregs: u32,
    calls: u32,
    cmps: u32,
    switches: u32,
    shuffles: u32,
    covs: u32,
    csigs: u32,
    asms: u32,
}

/// An instruction with its pool entries in place: what two functions' instructions are compared
/// and hashed by.
#[derive(Clone, Copy, PartialEq, Hash)]
pub enum InstView<'a> {
    Call(CalleeView<'a>, u8, &'a [VReg], &'a [VReg]),
    SelCmp(VReg, Cmp, VReg, VReg),
    VShuffle(VReg, VReg, VReg, &'a [u8; 16]),
    Cpuid(&'a [VReg]),
    Coverage(CoverageBit),
    /// an instruction that names no pool entry
    Plain(&'a Inst),
}

#[derive(Clone, Copy, PartialEq, Hash, Debug)]
pub enum CalleeView<'a> {
    Fn(u32),
    Indirect(VReg),
    Host(Sym),
    CHost(Sym, &'a CSig),
    CIndirect(VReg, &'a CSig),
    CFn(u32, &'a CSig),
    Asm(&'a AsmBlock),
    Part(Option<u32>),
}

/// A terminator with its pool entries in place (see `InstView`).
#[derive(Clone, Copy, PartialEq, Hash)]
pub enum TermView<'a> {
    Ret(&'a [VReg]),
    BranchCmp(Cmp, u32, u32),
    Switch(VReg, &'a SwitchTable),
    Plain(&'a Term),
}

impl std::fmt::Debug for InstView<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            InstView::Call(c, flags, a, r) => {
                f.debug_tuple("Call").field(&c).field(&a).field(&r).finish()?;
                if flags & CALL_SRET != 0 { f.write_str(" sret") } else { Ok(()) }
            }
            InstView::SelCmp(d, c, a, b) => f.debug_tuple("SelCmp").field(&d).field(&c).field(&a).field(&b).finish(),
            InstView::VShuffle(d, a, b, ix) => f.debug_tuple("VShuffle").field(&d).field(&a).field(&b).field(ix).finish(),
            InstView::Cpuid(v) => f.debug_tuple("Cpuid").field(&&v[..4]).field(&v[4]).field(&v[5]).finish(),
            InstView::Coverage(c) => c.fmt(f),
            InstView::Plain(i) => i.fmt(f),
        }
    }
}

impl std::fmt::Debug for TermView<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            TermView::Ret(v) => f.debug_tuple("Ret").field(&v).finish(),
            TermView::BranchCmp(c, t, e) => f.debug_tuple("BranchCmp").field(&c).field(&t).field(&e).finish(),
            TermView::Switch(v, t) => f.debug_tuple("Switch").field(&v).field(t).finish(),
            TermView::Plain(t) => t.fmt(f),
        }
    }
}

fn add<T>(pool: &mut Vec<T>, x: T) -> u32 {
    let id = pool.len() as u32;
    pool.push(x);
    id
}

impl OpPool {
    #[inline]
    fn rare(&self) -> &RareOps {
        static NONE: RareOps = RareOps { cmps: Vec::new(), switches: Vec::new(), shuffles: Vec::new(), covs: Vec::new(), csigs: Vec::new(), asms: Vec::new() };
        self.rare.as_deref().unwrap_or(&NONE)
    }
    fn rare_mut(&mut self) -> &mut RareOps {
        self.rare.get_or_insert_default()
    }

    fn span(&mut self, v: &[VReg]) -> VRegSpan {
        let start = self.vregs.len() as u32;
        self.vregs.extend_from_slice(v);
        VRegSpan { start, len: v.len() as u32 }
    }
    #[inline]
    pub fn vregs(&self, s: VRegSpan) -> &[VReg] {
        &self.vregs[s.range()]
    }

    // ---- entries

    #[inline]
    pub fn cmp(&self, c: CmpId) -> Cmp {
        self.rare().cmps[c.0 as usize]
    }
    pub fn new_cmp(&mut self, c: Cmp) -> CmpId {
        CmpId(add(&mut self.rare_mut().cmps, c))
    }
    #[inline]
    pub fn switch(&self, s: SwitchId) -> &SwitchTable {
        &self.rare().switches[s.0 as usize]
    }
    pub fn new_switch(&mut self, t: SwitchTable) -> SwitchId {
        SwitchId(add(&mut self.rare_mut().switches, t))
    }
    #[inline]
    pub fn shuffle(&self, s: ShufId) -> &[u8; 16] {
        &self.rare().shuffles[s.0 as usize]
    }
    pub fn new_shuffle(&mut self, ix: [u8; 16]) -> ShufId {
        ShufId(add(&mut self.rare_mut().shuffles, ix))
    }
    #[inline]
    pub fn coverage(&self, c: CovId) -> CoverageBit {
        self.rare().covs[c.0 as usize]
    }
    pub fn new_coverage(&mut self, word: u64, mask: u64, disabled: Sym) -> CovId {
        CovId(add(&mut self.rare_mut().covs, CoverageBit { word, mask, disabled }))
    }
    #[inline]
    pub fn csig(&self, s: CSigId) -> &CSig {
        &self.rare().csigs[s.0 as usize]
    }
    pub fn new_csig(&mut self, s: CSig) -> CSigId {
        CSigId(add(&mut self.rare_mut().csigs, s))
    }
    #[inline]
    pub fn asm(&self, a: AsmId) -> &AsmBlock {
        &self.rare().asms[a.0 as usize]
    }
    pub fn new_asm(&mut self, a: AsmBlock) -> AsmId {
        AsmId(add(&mut self.rare_mut().asms, a))
    }
    /// `Inst::Cpuid`: the four results, leaf and subleaf.
    pub fn cpuid(&mut self, ds: [VReg; 4], leaf: VReg, subleaf: VReg) -> Inst {
        Inst::Cpuid(self.span(&[ds[0], ds[1], ds[2], ds[3], leaf, subleaf]))
    }

    // ---- calls and returns

    /// A call instruction.
    #[inline]
    pub fn call(&mut self, callee: Callee, args: impl AsRef<[VReg]>, rets: impl AsRef<[VReg]>) -> Inst {
        self.call_with(callee, 0, args.as_ref(), rets.as_ref())
    }

    /// A call instruction with its `CALL_*` flags.
    pub fn call_with(&mut self, callee: Callee, flags: u8, args: &[VReg], rets: &[VReg]) -> Inst {
        let (na, nr) = (args.len(), rets.len());
        if na + nr <= CALL_INLINE && matches!(callee, Callee::Fn(_) | Callee::Indirect(_)) {
            // (unused places hold v0: equal calls are equal bytes)
            let mut vs = [VReg(0); CALL_INLINE];
            vs[..na].copy_from_slice(args);
            vs[na..na + nr].copy_from_slice(rets);
            let n = na as u8 | (nr as u8) << 4;
            return match callee {
                Callee::Fn(s) => Inst::CallFn(flags, n, s, vs),
                Callee::Indirect(v) => Inst::CallInd(flags, n, v, vs),
                _ => unreachable!(),
            };
        }
        let (args, rets) = (self.span(args), self.span(rets));
        Inst::CallExt(CallId(add(&mut self.calls, CallData { callee, flags, args, rets })))
    }

    #[inline]
    pub(crate) fn ext_call(&self, id: CallId) -> CallRef<'_> {
        let c = &self.calls[id.0 as usize];
        CallRef { callee: c.callee, flags: c.flags, args: self.vregs(c.args), rets: self.vregs(c.rets) }
    }

    /// The call `i` is. Most walks ask this of every instruction: the answer no is inline.
    #[inline(always)]
    pub fn as_call<'a>(&'a self, i: &'a Inst) -> Option<CallRef<'a>> {
        i.is_call().then(|| self.call_of(i))
    }

    fn call_of<'a>(&'a self, i: &'a Inst) -> CallRef<'a> {
        let (callee, flags, n, vs) = match i {
            Inst::CallFn(flags, n, s, vs) => (Callee::Fn(*s), *flags, *n, vs),
            Inst::CallInd(flags, n, v, vs) => (Callee::Indirect(*v), *flags, *n, vs),
            Inst::CallExt(id) => return self.ext_call(*id),
            _ => unreachable!(),
        };
        let (na, nr) = call_counts(n);
        let (args, rest) = vs.split_at(na);
        CallRef { callee, flags, args, rets: &rest[..nr] }
    }

    /// Rewrites a call through `edit` (callee, arguments, results); its flags stay.
    pub fn edit_call(&mut self, i: &mut Inst, edit: impl FnOnce(&mut Callee, &mut Vec<VReg>, &mut Vec<VReg>)) {
        let c = self.as_call(i).expect("edit_call of another instruction");
        let (mut callee, flags, mut args, mut rets) = (c.callee, c.flags, c.args.to_vec(), c.rets.to_vec());
        edit(&mut callee, &mut args, &mut rets);
        *i = self.call_with(callee, flags, &args, &rets);
    }

    /// The call `i` to another callee, its flags and vregs unchanged.
    pub fn set_callee(&mut self, i: &mut Inst, callee: Callee) {
        match (&mut *i, callee) {
            (Inst::CallFn(_, _, s, _), Callee::Fn(t)) => *s = t,
            (Inst::CallInd(_, _, v, _), Callee::Indirect(t)) => *v = t,
            (&mut Inst::CallInd(flags, n, _, vs), Callee::Fn(t)) => *i = Inst::CallFn(flags, n, t, vs),
            _ => self.edit_call(i, |c, _, _| *c = callee),
        }
    }

    /// Edits the C signature of the call `i`; nothing when it has none.
    pub fn edit_csig<E>(&mut self, i: &mut Inst, edit: impl FnOnce(&mut CSig) -> Result<(), E>) -> Result<(), E> {
        let Some(CallRef { mut callee, .. }) = self.as_call(i) else { return Ok(()) };
        let (Callee::CHost(_, id) | Callee::CIndirect(_, id) | Callee::CFn(_, id)) = &mut callee else { return Ok(()) };
        let mut sig = self.csig(*id).clone();
        edit(&mut sig)?;
        if sig != *self.csig(*id) {
            *id = self.new_csig(sig);
            self.set_callee(i, callee);
        }
        Ok(())
    }

    /// Sets a call's `CALL_*` flags.
    pub fn set_call_flags(&mut self, i: &mut Inst, to: u8) {
        match i {
            Inst::CallFn(flags, ..) | Inst::CallInd(flags, ..) => *flags = to,
            Inst::CallExt(id) => {
                let c = self.calls[id.0 as usize];
                if c.flags != to {
                    *id = CallId(add(&mut self.calls, CallData { flags: to, ..c }));
                }
            }
            _ => unreachable!("flags of an instruction that is no call"),
        }
    }

    /// The function slot `i` names: a direct call's, or `FnAddr`'s.
    #[inline]
    pub fn fn_slot(&self, i: &Inst) -> Option<u32> {
        match *i {
            Inst::CallFn(_, _, s, _) | Inst::FnAddr(_, s) => Some(s),
            Inst::CallExt(id) => match self.calls[id.0 as usize].callee {
                Callee::Fn(s) | Callee::CFn(s, _) => Some(s),
                _ => None,
            },
            _ => None,
        }
    }

    /// The function slot `i` names under the Relax ABI: a direct call's (no `CFn`), or `FnAddr`'s.
    #[inline]
    pub fn relax_slot(&self, i: &Inst) -> Option<u32> {
        match *i {
            Inst::CallExt(id) => match self.calls[id.0 as usize].callee {
                Callee::Fn(s) => Some(s),
                _ => None,
            },
            _ => self.fn_slot(i),
        }
    }

    /// Replaces the function slot `i` names, when it names one.
    pub fn set_fn_slot(&mut self, i: &mut Inst, to: u32) {
        match i {
            Inst::CallFn(_, _, s, _) | Inst::FnAddr(_, s) => *s = to,
            Inst::CallExt(id) => {
                let mut c = self.calls[id.0 as usize];
                if let Callee::Fn(s) | Callee::CFn(s, _) = &mut c.callee {
                    if *s != to {
                        *s = to;
                        *id = CallId(add(&mut self.calls, c));
                    }
                }
            }
            _ => {}
        }
    }

    /// The terminator that returns `v`.
    pub fn ret(&mut self, v: impl AsRef<[VReg]>) -> Term {
        match *v.as_ref() {
            [] => Term::Ret0,
            [a] => Term::Ret1(a),
            [a, b] => Term::Ret2([a, b]),
            [a, b, c] => Term::Ret3([a, b, c]),
            ref v => Term::RetSpan(self.span(v)),
        }
    }

    /// The values `t` returns; None when it is no return.
    #[inline]
    pub fn as_ret<'a>(&'a self, t: &'a Term) -> Option<&'a [VReg]> {
        Some(match t {
            Term::Ret0 => &[],
            Term::Ret1(a) => std::slice::from_ref(a),
            Term::Ret2(v) => v,
            Term::Ret3(v) => v,
            Term::RetSpan(s) => self.vregs(*s),
            _ => return None,
        })
    }

    // ---- renaming (new entries: a copy of the instruction may name the old one)

    pub(super) fn map_span(&mut self, s: &mut VRegSpan, f: &mut dyn FnMut(&mut VReg)) {
        // The new entry is written at the end of the pool and kept only if something changed.
        let at = self.vregs.len();
        self.vregs.extend_from_within(s.range());
        let mut changed = false;
        for k in 0..s.len as usize {
            let old = self.vregs[at + k];
            f(&mut self.vregs[at + k]);
            changed |= self.vregs[at + k] != old;
        }
        if changed {
            s.start = at as u32;
        } else {
            self.vregs.truncate(at);
        }
    }

    pub(super) fn map_call(&mut self, id: &mut CallId, f: &mut dyn FnMut(&mut VReg)) {
        let old = self.calls[id.0 as usize];
        let mut c = old;
        let mut target = None;
        if let Callee::Indirect(v) | Callee::CIndirect(v, _) = &mut c.callee {
            let was = *v;
            f(v);
            target = (*v != was).then_some(());
        }
        self.map_span(&mut c.args, f);
        self.map_span(&mut c.rets, f);
        if target.is_some() || c.args != old.args || c.rets != old.rets {
            *id = CallId(add(&mut self.calls, c));
        }
    }

    pub(super) fn map_cmp(&mut self, id: &mut CmpId, f: &mut dyn FnMut(&mut VReg)) {
        let old = self.cmp(*id);
        let mut c = old;
        c.vregs_mut(f);
        if c != old {
            *id = self.new_cmp(c);
        }
    }

    pub(super) fn map_switch(&mut self, id: &mut SwitchId, f: &mut dyn FnMut(u32) -> u32) {
        let old = self.switch(*id);
        let mut t = old.clone();
        for c in &mut t.targets {
            *c = f(*c);
        }
        t.default = f(t.default);
        if t.targets != old.targets || t.default != old.default {
            t.refresh();
            *id = self.new_switch(t);
        }
    }

    // ---- comparing

    pub fn callee(&self, c: Callee) -> CalleeView<'_> {
        match c {
            Callee::Fn(s) => CalleeView::Fn(s),
            Callee::Indirect(v) => CalleeView::Indirect(v),
            Callee::Host(s) => CalleeView::Host(s),
            Callee::CHost(s, g) => CalleeView::CHost(s, self.csig(g)),
            Callee::CIndirect(v, g) => CalleeView::CIndirect(v, self.csig(g)),
            Callee::CFn(s, g) => CalleeView::CFn(s, self.csig(g)),
            Callee::Asm(a) => CalleeView::Asm(self.asm(a)),
            Callee::Part(p) => CalleeView::Part(p),
        }
    }

    #[inline]
    pub fn same_callee(&self, a: Callee, b: Callee) -> bool {
        self.callee(a) == self.callee(b)
    }

    pub fn inst<'a>(&'a self, i: &'a Inst) -> InstView<'a> {
        match *i {
            Inst::SelCmp(d, c, a, b) => InstView::SelCmp(d, self.cmp(c), a, b),
            Inst::VShuffle(d, a, b, ix) => InstView::VShuffle(d, a, b, self.shuffle(ix)),
            Inst::Cpuid(s) => InstView::Cpuid(self.vregs(s)),
            Inst::Coverage(c) => InstView::Coverage(self.coverage(c)),
            _ => match self.as_call(i) {
                Some(c) => InstView::Call(self.callee(c.callee), c.flags, c.args, c.rets),
                None => InstView::Plain(i),
            },
        }
    }

    pub fn term<'a>(&'a self, t: &'a Term) -> TermView<'a> {
        match *t {
            Term::BranchCmp(c, a, b) => TermView::BranchCmp(self.cmp(c), a, b),
            Term::Switch(v, s) => TermView::Switch(v, self.switch(s)),
            _ => match self.as_ret(t) {
                Some(v) => TermView::Ret(v),
                None => TermView::Plain(t),
            },
        }
    }

    /// Two lists of this pool's instructions are the same operations on the same vregs.
    pub fn same_insts(&self, a: &[Inst], b: &[Inst]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| self.inst(x) == self.inst(y))
    }

    // ---- whole pools

    /// Takes in a copy of `o`'s entries, their vregs renamed by `m`. `OpBase::inst` and
    /// `OpBase::term` make an instruction of `o` name them.
    pub fn append(&mut self, o: &OpPool, m: impl Fn(VReg) -> VReg) -> OpBase {
        let r = self.rare();
        let base = OpBase {
            vregs: self.vregs.len() as u32,
            calls: self.calls.len() as u32,
            cmps: r.cmps.len() as u32,
            switches: r.switches.len() as u32,
            shuffles: r.shuffles.len() as u32,
            covs: r.covs.len() as u32,
            csigs: r.csigs.len() as u32,
            asms: r.asms.len() as u32,
        };
        self.vregs.extend(o.vregs.iter().map(|v| m(*v)));
        self.calls.extend(o.calls.iter().map(|c| {
            let callee = match base.callee(c.callee) {
                Callee::Indirect(v) => Callee::Indirect(m(v)),
                Callee::CIndirect(v, g) => Callee::CIndirect(m(v), g),
                c => c,
            };
            CallData { callee, flags: c.flags, args: base.span(c.args), rets: base.span(c.rets) }
        }));
        if let Some(o) = &o.rare {
            let r = self.rare_mut();
            r.cmps.extend(o.cmps.iter().map(|c| {
                let mut c = *c;
                c.vregs_mut(|v| *v = m(*v));
                c
            }));
            r.switches.extend_from_slice(&o.switches);
            r.shuffles.extend_from_slice(&o.shuffles);
            r.covs.extend_from_slice(&o.covs);
            r.csigs.extend_from_slice(&o.csigs);
            r.asms.extend_from_slice(&o.asms);
        }
        base
    }

    /// A callee of `from`'s in this pool.
    pub fn import_callee(&mut self, from: &OpPool, c: Callee) -> Callee {
        match c {
            Callee::CHost(s, g) => Callee::CHost(s, self.new_csig(from.csig(g).clone())),
            Callee::CIndirect(v, g) => Callee::CIndirect(v, self.new_csig(from.csig(g).clone())),
            Callee::CFn(s, g) => Callee::CFn(s, self.new_csig(from.csig(g).clone())),
            Callee::Asm(a) => Callee::Asm(self.new_asm(from.asm(a).clone())),
            Callee::Fn(_) | Callee::Indirect(_) | Callee::Host(_) | Callee::Part(_) => c,
        }
    }

    /// An instruction of `from`'s in this pool (its vregs unchanged). For a whole body `append`
    /// is cheaper.
    pub fn import_inst(&mut self, from: &OpPool, i: &Inst) -> Inst {
        match *i {
            Inst::SelCmp(d, c, a, b) => Inst::SelCmp(d, self.new_cmp(from.cmp(c)), a, b),
            Inst::VShuffle(d, a, b, ix) => Inst::VShuffle(d, a, b, self.new_shuffle(*from.shuffle(ix))),
            Inst::Cpuid(s) => Inst::Cpuid(self.span(from.vregs(s))),
            Inst::Coverage(c) => {
                let c = from.coverage(c);
                Inst::Coverage(self.new_coverage(c.word, c.mask, c.disabled))
            }
            Inst::CallExt(_) => {
                let c = from.as_call(i).expect("a call");
                let callee = self.import_callee(from, c.callee);
                self.call_with(callee, c.flags, c.args, c.rets)
            }
            i => i,
        }
    }

    pub fn import_term(&mut self, from: &OpPool, t: &Term) -> Term {
        match *t {
            Term::BranchCmp(c, a, b) => Term::BranchCmp(self.new_cmp(from.cmp(c)), a, b),
            Term::Switch(v, s) => Term::Switch(v, self.new_switch(from.switch(s).clone())),
            Term::RetSpan(s) => Term::RetSpan(self.span(from.vregs(s))),
            t => t,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.vregs.is_empty() && self.calls.is_empty() && self.rare.is_none()
    }

    pub fn shrink_to_fit(&mut self) {
        self.vregs.shrink_to_fit();
        self.calls.shrink_to_fit();
        if let Some(r) = &mut self.rare {
            r.cmps.shrink_to_fit();
            r.switches.shrink_to_fit();
            r.shuffles.shrink_to_fit();
            r.covs.shrink_to_fit();
            r.csigs.shrink_to_fit();
            r.asms.shrink_to_fit();
        }
    }

    /// The heap bytes the pools own.
    pub fn heap_bytes(&self) -> u64 {
        let mut b = vec_bytes(&self.vregs) + vec_bytes(&self.calls);
        if let Some(r) = &self.rare {
            b += std::mem::size_of::<RareOps>() as u64;
            b += vec_bytes(&r.cmps) + vec_bytes(&r.switches) + vec_bytes(&r.shuffles) + vec_bytes(&r.covs) + vec_bytes(&r.csigs) + vec_bytes(&r.asms);
            b += r.switches.iter().map(|t| vec_bytes(&t.targets) + vec_bytes(&t.succ)).sum::<u64>();
            b += r.csigs.iter().map(CSig::heap_bytes).sum::<u64>();
            b += r.asms.iter().map(|a| vec_bytes(&a.code) + vec_bytes(&a.fixups) + vec_bytes(&a.ins) + vec_bytes(&a.outs)).sum::<u64>();
        }
        b
    }

    // ---- verifying

    fn check_span(&self, s: VRegSpan) -> bool {
        s.start as u64 + s.len as u64 <= self.vregs.len() as u64
    }
    fn check_callee(&self, c: Callee) -> bool {
        let r = self.rare();
        match c {
            Callee::CHost(_, g) | Callee::CIndirect(_, g) | Callee::CFn(_, g) => (g.0 as usize) < r.csigs.len(),
            Callee::Asm(a) => (a.0 as usize) < r.asms.len(),
            Callee::Fn(_) | Callee::Indirect(_) | Callee::Host(_) | Callee::Part(_) => true,
        }
    }
    /// Every index `i` holds names an entry, and an inline call's counts fit it.
    pub(super) fn check_inst(&self, i: &Inst) -> bool {
        let r = self.rare();
        match *i {
            Inst::CallFn(_, n, ..) | Inst::CallInd(_, n, ..) => (n & 15) + (n >> 4) <= CALL_INLINE as u8,
            Inst::CallExt(id) => self.calls.get(id.0 as usize).is_some_and(|c| self.check_span(c.args) && self.check_span(c.rets) && self.check_callee(c.callee)),
            Inst::SelCmp(_, c, _, _) => (c.0 as usize) < r.cmps.len(),
            Inst::VShuffle(_, _, _, s) => (s.0 as usize) < r.shuffles.len(),
            Inst::Coverage(c) => (c.0 as usize) < r.covs.len(),
            Inst::Cpuid(s) => s.len == 6 && self.check_span(s),
            _ => true,
        }
    }
    pub(super) fn check_term(&self, t: &Term) -> bool {
        match *t {
            Term::RetSpan(s) => s.len > 3 && self.check_span(s),
            Term::BranchCmp(c, ..) => (c.0 as usize) < self.rare().cmps.len(),
            Term::Switch(_, s) => (s.0 as usize) < self.rare().switches.len(),
            _ => true,
        }
    }
}

impl OpBase {
    fn span(&self, s: VRegSpan) -> VRegSpan {
        VRegSpan { start: self.vregs + s.start, len: s.len }
    }
    /// The appended pool's callee `c` (its vreg unchanged).
    pub fn callee(&self, c: Callee) -> Callee {
        match c {
            Callee::CHost(s, g) => Callee::CHost(s, CSigId(self.csigs + g.0)),
            Callee::CIndirect(v, g) => Callee::CIndirect(v, CSigId(self.csigs + g.0)),
            Callee::CFn(s, g) => Callee::CFn(s, CSigId(self.csigs + g.0)),
            Callee::Asm(a) => Callee::Asm(AsmId(self.asms + a.0)),
            Callee::Fn(_) | Callee::Indirect(_) | Callee::Host(_) | Callee::Part(_) => c,
        }
    }
    /// The appended pool's instruction `i`, the vregs it holds itself renamed by `m` (`append`
    /// renamed those of its entries).
    pub fn inst(&self, i: &Inst, m: impl Fn(VReg) -> VReg) -> Inst {
        let mut i = *i;
        i.own_vregs_mut(|v| *v = m(*v));
        match &mut i {
            Inst::CallExt(id) => id.0 += self.calls,
            Inst::SelCmp(_, c, _, _) => c.0 += self.cmps,
            Inst::VShuffle(_, _, _, s) => s.0 += self.shuffles,
            Inst::Coverage(c) => c.0 += self.covs,
            Inst::Cpuid(s) => s.start += self.vregs,
            _ => {}
        }
        i
    }
    /// The appended pool's terminator `t`, as `inst` (its successors unchanged).
    pub fn term(&self, t: &Term, m: impl Fn(VReg) -> VReg) -> Term {
        let mut t = *t;
        t.own_vregs_mut(|v| *v = m(*v));
        match &mut t {
            Term::RetSpan(s) => s.start += self.vregs,
            Term::BranchCmp(c, ..) => c.0 += self.cmps,
            Term::Switch(_, s) => s.0 += self.switches,
            _ => {}
        }
        t
    }
}

pub(super) fn vec_bytes<T>(v: &Vec<T>) -> u64 {
    (v.capacity() * std::mem::size_of::<T>()) as u64
}

// ---- per-vreg, per-parameter and per-function records

/// A vreg's class and the facts passes ask of it, in one byte.
#[derive(Clone, Copy, Hash)]
pub struct VRegInfo(u8);

/// Values loaded from a field whose type cannot be null (references, Box, NonNull: the layout's
/// niche excludes 0) -- the Load that defines each is non-null; other definitions of the same vreg
/// prove nothing (fold_nonnull checks every definition)
pub const NONNULL: u8 = 1 << 3;
/// Parameters holding pointers no other pointer of this function aliases (`&mut T` params,
/// by-pointer aggregate copies); used by load/store forwarding
pub const NOALIAS: u8 = 1 << 4;
/// By-pointer aggregate params (each also `NOALIAS`): the private copy of a by-value argument that
/// the callee owns (Relax ABI). Nobody reads it after the call returns or unwinds out of it (the
/// caller moved it; a cleanup that drops it runs in this function, behind an Invoke), so a value
/// promoted to a register needs no store before a plain call
pub const OWNED: u8 = 1 << 5;
/// `FuncAux::ranged` has an entry of the vreg.
pub const HAS_RANGE: u8 = 1 << 6;
/// `Func::deref_of` knows a size for the vreg.
pub const HAS_DEREF: u8 = 1 << 7;

const CLASSES: [Cls; 6] = [Cls::I, Cls::F32, Cls::F64, Cls::V128, Cls::V256, Cls::V512];

impl VRegInfo {
    #[inline]
    pub fn cls(self) -> Cls {
        CLASSES[(self.0 & 7) as usize]
    }
    /// Any of the flags `f`.
    #[inline]
    pub fn has(self, f: u8) -> bool {
        self.0 & f != 0
    }
    #[inline]
    pub fn set(&mut self, f: u8) {
        debug_assert!(f & 7 == 0);
        self.0 |= f;
    }
    #[inline]
    pub fn clear(&mut self, f: u8) {
        debug_assert!(f & 7 == 0);
        self.0 &= !f;
    }
    /// Class and flags, to compare whole records (`cls` for the class alone).
    #[inline]
    pub fn bits(self) -> u8 {
        self.0
    }
    pub(super) fn valid(self) -> bool {
        ((self.0 & 7) as usize) < CLASSES.len()
    }
}

impl From<Cls> for VRegInfo {
    #[inline]
    fn from(c: Cls) -> VRegInfo {
        VRegInfo(c as u8)
    }
}

impl std::fmt::Debug for VRegInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.cls().fmt(f)?;
        for (bit, name) in [(NONNULL, "nonnull"), (NOALIAS, "noalias"), (OWNED, "owned"), (HAS_RANGE, "range"), (HAS_DEREF, "deref")] {
            if self.has(bit) {
                write!(f, "+{name}")?;
            }
        }
        Ok(())
    }
}

/// A parameter and what its declaration says of it.
#[derive(Clone, Copy, Hash, Debug)]
pub struct Param {
    pub vreg: VReg,
    /// dereferenceable bytes (`Func::deref_of`); `u16::MAX`: in `FuncAux::extra_deref`
    pub(super) deref_bytes: u16,
    /// `Param::int`: bytes, with bit 7 for signed; 0 = not declared
    int_ty: u8,
    /// `PARAM_*` bits
    pub flags: u8,
}

/// SPEC-V: a `NOALIAS` parameter of a body built without a clean borrow-check verdict: the fact
/// comes back when its verdict is clean and the body is promoted.
pub const PARAM_WITHHELD: u8 = 1;

impl Param {
    /// The declared integer or pointer type: (bytes, signed) -- the value is that type's, extended
    /// to the register (a wasm32 usize or pointer is 4 zero-extended bytes), whatever any caller
    /// computed it from (the wasm backend's signature narrowing).
    #[inline]
    pub fn int(&self) -> Option<(u8, bool)> {
        (self.int_ty != 0).then_some((self.int_ty & 0x7f, self.int_ty & 0x80 != 0))
    }
    pub fn set_int(&mut self, ty: Option<(u8, bool)>) {
        self.int_ty = ty.map_or(0, |(bytes, signed)| {
            assert!((1..0x80).contains(&bytes));
            bytes | (signed as u8) << 7
        });
    }
    /// Everything the record says, to compare whole records (`vreg` for the register alone).
    #[inline]
    pub fn key(&self) -> (VReg, u16, u8, u8) {
        (self.vreg, self.deref_bytes, self.int_ty, self.flags)
    }
}

impl From<VReg> for Param {
    #[inline]
    fn from(vreg: VReg) -> Param {
        Param { vreg, deref_bytes: 0, int_ty: 0, flags: 0 }
    }
}

/// A short list of classes in place; a longer one lives in `FuncAux::extra_rets`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct SmallCls {
    len: u8,
    cls: [Cls; 7],
}

impl SmallCls {
    pub(super) const EMPTY: SmallCls = SmallCls { len: 0, cls: [Cls::I; 7] };
    pub(super) const OVERFLOW: SmallCls = SmallCls { len: 0xff, cls: [Cls::I; 7] };
    /// None: too many.
    pub(super) fn new(c: &[Cls]) -> Option<SmallCls> {
        let mut s = SmallCls::EMPTY;
        s.cls.get_mut(..c.len())?.copy_from_slice(c);
        s.len = c.len() as u8;
        Some(s)
    }
    /// Appends `c`; false when there is no room in place, nothing changed then.
    #[inline]
    pub(super) fn push(&mut self, c: Cls) -> bool {
        let Some(at) = self.cls.get_mut(self.len as usize) else { return false };
        *at = c;
        self.len += 1;
        true
    }
    /// None: in the overflow list.
    #[inline]
    pub(super) fn get(&self) -> Option<&[Cls]> {
        self.cls.get(..self.len as usize)
    }
}

/// A stack slot of the frame.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Slot {
    pub size: u32,
    align_log2: u8,
    flags: u8,
}

const SLOT_ARG: u8 = 1;
const SLOT_BORN: u8 = 2;
const SLOT_RET: u8 = 4;

impl Slot {
    pub fn new(size: u32, align: u32) -> Slot {
        assert!(align.is_power_of_two(), "slot alignment {align}");
        Slot { size, align_log2: align.trailing_zeros() as u8, flags: 0 }
    }
    #[inline]
    pub fn align(&self) -> u32 {
        1 << self.align_log2
    }
    pub fn set_align(&mut self, align: u32) {
        assert!(align.is_power_of_two(), "slot alignment {align}");
        self.align_log2 = align.trailing_zeros() as u8;
    }
    /// made by lowering as one call's by-value argument copy (Relax ABI: an aggregate argument
    /// goes by pointer to a private copy the callee owns): the call keeps no pointer to it past
    /// its return. Only a lowering fact -- passes may give the slot other uses, so its readers
    /// check that the slot is still that (frame::slot_sets)
    #[inline]
    pub fn arg(&self) -> bool {
        self.flags & SLOT_ARG != 0
    }
    /// made by lowering with its one SlotAddr where its value begins (a temporary, a `let`, a
    /// call's result buffer or argument copy): its earlier contents are dead whenever that
    /// SlotAddr runs (rustc: StorageLive). True of lowering's output only -- passes move and
    /// duplicate SlotAddrs -- so only a baseline body's slots are read as such (opt::slot_colors)
    #[inline]
    pub fn born(&self) -> bool {
        self.flags & SLOT_BORN != 0
    }
    /// made by lowering as a call's result buffer (a result returned in memory), of the result
    /// type's size: that call writes all of it (opt::slot_colors checks it is still passed to
    /// one call only). Every call handed the slot as its result buffer writes all of it: a slot
    /// joined along a whole copy keeps the flag of either side, one that a smaller result buffer
    /// becomes the start of loses it (opt::coalesce_slot_copies).
    #[inline]
    pub fn ret(&self) -> bool {
        self.flags & SLOT_RET != 0
    }
    fn put(&mut self, bit: u8, on: bool) {
        self.flags = self.flags & !bit | if on { bit } else { 0 };
    }
    pub fn set_arg(&mut self, on: bool) {
        self.put(SLOT_ARG, on);
    }
    pub fn set_born(&mut self, on: bool) {
        self.put(SLOT_BORN, on);
    }
    pub fn set_ret(&mut self, on: bool) {
        self.put(SLOT_RET, on);
    }
}
