//! The vregs of an [`Inst`], by table instead of by a match over every variant.
//!
//! Passes walk operands once per instruction, each with a closure of its own, so a walker has to
//! be small enough to inline at every one of those calls and must not branch on the variant.
//! `PLACES` says for each variant where in the 24 bytes its vregs are. It is computed when the
//! compiler is built, from borrows of the fields themselves. The few variants whose operands
//! depend on more than the variant (calls, a pool entry, a flag) list them out of line.

use super::*;
use std::mem::{align_of, size_of};
use std::slice::from_ref;

/// Bits of a `PLACES` entry. The low byte is the result, the next three what the instruction
/// reads, in operand order: each the 4-byte word of the `Inst` the vreg is in, or 0 for none (word
/// 0 holds the tag). `*_LISTED` in place of a word: `Inst::listed_*` names them.
const DEF: u32 = 0xff;
const USES: u32 = 8;
const DEF_LISTED: u32 = 0x80;
const USES_LISTED: u32 = 0x80 << USES;
const LISTED: u32 = DEF_LISTED | USES_LISTED;

const _: () = assert!(size_of::<VReg>() == 4 && align_of::<VReg>() == 4 && align_of::<Inst>() >= align_of::<VReg>());

/// An instruction's variant: its number in declaration order.
#[inline]
const fn tag(i: &Inst) -> usize {
    // SAFETY: `Inst` is `repr(u8)`: every variant starts with its `u8` discriminant (RFC 2195).
    unsafe { *(i as *const Inst).cast::<u8>() as usize }
}

/// The word of `i` that holds its field `v`.
const fn word_of(i: &Inst, v: &VReg) -> u32 {
    // SAFETY: `v` is a field of `i`: both pointers are into that one `Inst`.
    let at = unsafe { (v as *const VReg).cast::<u8>().offset_from((i as *const Inst).cast::<u8>()) };
    assert!(at >= 4 && at % 4 == 0 && at + size_of::<VReg>() as isize <= size_of::<Inst>() as isize && at / 4 < DEF_LISTED as isize);
    at as u32 / 4
}

/// The `PLACES` entry of `i` with the result `d` (at most one) and the operands `uses`.
const fn pack(i: &Inst, d: &[&VReg], uses: &[&VReg]) -> u32 {
    assert!(d.len() <= 1 && uses.len() <= 3);
    let mut p = if d.len() == 1 { word_of(i, d[0]) } else { 0 };
    let mut k = 0;
    while k < uses.len() {
        let w = word_of(i, uses[k]);
        assert!(w != p & DEF, "a vreg named twice");
        let mut j = 0;
        while j < k {
            assert!(w != p >> (USES + 8 * j as u32) & 0xff, "a vreg named twice");
            j += 1;
        }
        p |= w << (USES + 8 * k as u32);
        k += 1;
    }
    p
}

/// `places` and `SAMPLES` from one row per variant: its fields, a value of each, then the result
/// and the operands among the fields, and what `Inst::listed_*` names instead. The match has no
/// other arm, so a variant without a row does not compile.
macro_rules! variants {
    ($($name:ident($($field:tt),+) = ($($value:expr),+): [$($d:ident)?] [$($u:ident),*] $(| $listed:ident)?;)+) => {
        /// Where the variant of `i` keeps its vregs.
        const fn places(i: &Inst) -> u32 {
            match i {
                $(Inst::$name($($field),+) => pack(i, &[$($d)?], &[$($u),*]) $(| $listed)?,)+
            }
        }

        /// One instruction of every variant.
        const SAMPLES: &[Inst] = &[$(Inst::$name($($value),+)),+];
    };
}

const V: VReg = VReg(0);
const SYM: Sym = Sym { id: 0, off: 0 };

variants! {
    Coverage(_) = (CovId(0)): [] [];
    Iconst(d, _) = (V, 0): [d] [];
    Fconst(d, _, _) = (V, 0, false): [d] [];
    Mov(d, a) = (V, V): [d] [a];
    IBin(_, _, d, a, b) = (IOp::Add, U64, V, V, V): [d] [a, b];
    IBinI(_, _, d, a, _) = (IOp::Add, U64, V, V, 0): [d] [a];
    INeg(_, d, a) = (U64, V, V): [d] [a];
    INot(_, d, a) = (U64, V, V): [d] [a];
    IBit(_, d, a) = (BitOp::Popcnt, V, V): [d] [a];
    ICmp(_, _, d, a, b) = (Cond::Eq, false, V, V, V): [d] [a, b];
    ICmpI(_, _, d, a, _) = (Cond::Eq, false, V, V, 0): [d] [a];
    FBin(_, _, d, a, b) = (FOp::Add, false, V, V, V): [d] [a, b];
    FUnary(_, _, d, a) = (FUn::Neg, false, V, V): [d] [a];
    FCmp(_, _, d, a, b) = (Cond::Eq, false, V, V, V): [d] [a, b];
    Conv(_, d, a) = (Conv::F32ToF64, V, V): [d] [a];
    Load(_, d, a, _) = (Mem::F64, V, V, 0): [d] [a];
    Store(_, a, _, b) = (Mem::F64, V, 0, V): [] [a, b];
    LoadX(_, d, a, b, _, _) = (Mem::F64, V, V, V, 0, 0): [d] [a, b];
    StoreX(_, a, b, _, _, c) = (Mem::F64, V, V, 0, 0, V): [] [a, b, c];
    SlotAddr(d, _) = (V, 0): [d] [];
    Addr(d, _) = (V, SYM): [d] [];
    FnAddr(d, _) = (V, 0): [d] [];
    CallFn(_, _, _, _) = (0, 0, 0, [V; CALL_INLINE]): [] [] | LISTED;
    CallInd(_, _, _, _) = (0, 0, V, [V; CALL_INLINE]): [] [] | LISTED;
    CallExt(_) = (CallId(0)): [] [] | LISTED;
    Copy(a, b, _) = (V, V, 0): [] [a, b];
    Sel(d, a, b, c) = (V, V, V, V): [d] [a, b, c];
    // a compare's registers are in the pool
    SelCmp(d, _, _, _) = (V, CmpId(0), V, V): [d] [] | USES_LISTED;
    FMulAdd(_, _, _, d, a, b, c) = (false, false, false, V, V, V, V): [d] [a, b, c];
    AtomicLoad(_, _, d, a) = (Mem::F64, AtomOrd::Relaxed, V, V): [d] [a];
    AtomicStore(_, _, a, b) = (Mem::F64, AtomOrd::Relaxed, V, V): [] [a, b];
    AtomicRmw(_, _, _, d, a, b) = (RmwOp::Xchg, Mem::F64, AtomOrd::Relaxed, V, V, V): [d] [a, b];
    AtomicCas(_, _, _, d, a, b, c) = (Mem::F64, AtomOrd::Relaxed, AtomOrd::Relaxed, V, V, V, V): [d] [a, b, c];
    Fence(_, _) = (AtomOrd::Relaxed, false): [] [];
    StorageDead(_) = (0): [] [];
    FpEnv(_, _) = (false, V): [] [] | LISTED;
    Cpuid(_) = (VRegSpan { start: 0, len: 0 }): [] [] | LISTED;
    // `Inst::defs` counts what `Xgetbv` reads as written
    Xgetbv(_, a) = (V, V): [] [a] | DEF_LISTED;
    TlsAddr(d, _) = (V, SYM): [d] [];
    TlsStatic(d, _) = (V, SYM): [d] [];
    VSel(d, a, b, c) = (V, V, V, V): [d] [a, b, c];
    VFma(_, _, _, _, d, a, b, c) = (false, false, false, false, V, V, V, V): [d] [a, b, c];
    VSplat(d, a) = (V, V): [d] [a];
    VConst(d, _) = (V, 0): [d] [];
    VExtract(d, a, _) = (V, V, 0): [d] [a];
    VInsert(d, a, _, b) = (V, V, 0, V): [d] [a, b];
    VLoad(d, a, _) = (V, V, 0): [d] [a];
    VStore(a, _, b) = (V, 0, V): [] [a, b];
    VLoadX(d, a, b, _, _) = (V, V, V, 0, 0): [d] [a, b];
    VStoreX(a, b, _, _, c) = (V, V, 0, 0, V): [] [a, b, c];
    VMaskLoad(d, a, _, _, b) = (V, V, 0, VW::B, V): [d] [a, b];
    VMaskStore(a, _, b, _, c) = (V, 0, V, VW::B, V): [] [a, b, c];
    VAny(d, a) = (V, V): [d] [a];
    VGather(d, a, b) = (V, V, V): [d] [a, b];
    VTbl(d, a, b, _) = (V, V, V, 0): [d] [a, b];
    VShuffle(d, a, b, _) = (V, V, V, ShufId(0)): [d] [a, b];
    // a unary op repeats `a` in `b`
    VX(_, d, _, _) = (VX::And, V, V, V): [d] [] | USES_LISTED;
    VX3(_, d, a, b, c) = (VX::And, V, V, V, V): [d] [a, b, c];
}

pub(super) const VARIANTS: usize = SAMPLES.len();

/// `places` by tag.
const fn table() -> [u32; 256] {
    // (no variant has the tags past `VARIANTS`)
    let mut t = [LISTED; 256];
    let mut seen = [false; VARIANTS];
    let mut k = 0;
    while k < VARIANTS {
        let at = tag(&SAMPLES[k]);
        assert!(at < VARIANTS && !seen[at], "one row per variant");
        seen[at] = true;
        t[at] = places(&SAMPLES[k]);
        k += 1;
    }
    t
}

static PLACES: [u32; 256] = table();

impl Inst {
    #[inline]
    pub fn is_call(&self) -> bool {
        matches!(self, any_call!())
    }

    /// The vreg in word `k`, a place of this variant's `PLACES` entry.
    #[inline]
    fn word(&self, k: u32) -> VReg {
        debug_assert!(k != 0 && (k as usize) < size_of::<Inst>() / 4);
        // SAFETY: `k` is where `word_of` found a `VReg` field of this variant, inside the `Inst`.
        unsafe { *(self as *const Inst).cast::<VReg>().add(k as usize) }
    }

    /// The registers this instruction reads, in operand order.
    #[inline]
    pub fn for_uses(&self, ops: &OpPool, f: impl FnMut(VReg)) {
        self.uses_at(PLACES[tag(self)], ops, f);
    }

    /// `for_uses` by `p`, this variant's `PLACES` entry.
    #[inline]
    fn uses_at(&self, p: u32, ops: &OpPool, mut f: impl FnMut(VReg)) {
        if p & USES_LISTED != 0 {
            let (mut own, mut target) = ([VReg(0); 4], None);
            let list = self.listed_uses(ops, &mut own, &mut target);
            if let Some(v) = target { f(v); }
            for v in list {
                f(*v);
            }
            return;
        }
        let mut p = p >> USES;
        while p != 0 {
            f(self.word(p & 0xff));
            p >>= 8;
        }
    }

    /// The registers this instruction writes, exactly.
    #[inline]
    pub fn for_defs(&self, ops: &OpPool, f: impl FnMut(VReg)) {
        self.defs_at(PLACES[tag(self)], ops, f);
    }

    /// `for_defs` by `p`, this variant's `PLACES` entry.
    #[inline]
    fn defs_at(&self, p: u32, ops: &OpPool, mut f: impl FnMut(VReg)) {
        let d = p & DEF;
        if d & DEF_LISTED != 0 {
            for v in self.listed_defs(ops) {
                f(*v);
            }
        } else if d != 0 {
            f(self.word(d));
        }
    }

    /// `for_uses`, then `for_defs`.
    #[inline]
    pub fn for_uses_defs(&self, ops: &OpPool, on_use: impl FnMut(VReg), on_def: impl FnMut(VReg)) {
        let p = PLACES[tag(self)];
        self.uses_at(p, ops, on_use);
        self.defs_at(p, ops, on_def);
    }

    /// The registers this instruction writes (its results), conservatively: where a register
    /// is both read and written (a vector lane insert, the FP control register, Xgetbv) it
    /// counts as written.
    #[inline]
    pub fn defs(&self, ops: &OpPool, mut f: impl FnMut(VReg)) {
        let d = PLACES[tag(self)] & DEF;
        if d & DEF_LISTED != 0 {
            for v in self.listed_writes(ops, &mut [VReg(0); 2]) {
                f(*v);
            }
        } else if d != 0 {
            f(self.word(d));
        }
    }

    /// What a `USES_LISTED` instruction reads, in operand order: a call's `target` first, then the
    /// slice. `own` holds what is in no slice.
    #[inline(never)]
    fn listed_uses<'a>(&'a self, ops: &'a OpPool, own: &'a mut [VReg; 4], target: &mut Option<VReg>) -> &'a [VReg] {
        match self {
            Inst::CallFn(_, n, _, vs) => &vs[..call_counts(*n).0],
            Inst::VX(op, _, a, b) => {
                (own[0], own[1]) = (*a, *b);
                &own[..if op.arity() == 2 { 2 } else { 1 }]
            }
            Inst::SelCmp(_, c, a, b) => {
                let mut n = 0;
                let mut put = |v: VReg| {
                    own[n] = v;
                    n += 1;
                };
                ops.cmp(*c).uses(&mut put);
                put(*a);
                put(*b);
                &own[..n]
            }
            Inst::FpEnv(set, v) => if *set { from_ref(v) } else { &[] },
            Inst::Cpuid(s) => &ops.vregs(*s)[4..],
            _ => {
                let c = ops.as_call(self).expect("a listed instruction that is no call");
                *target = c.target();
                c.args
            }
        }
    }

    /// What a `DEF_LISTED` instruction writes.
    #[inline(never)]
    fn listed_defs<'a>(&'a self, ops: &'a OpPool) -> &'a [VReg] {
        match self {
            Inst::CallFn(_, n, _, vs) => {
                let (a, r) = call_counts(*n);
                &vs[a..a + r]
            }
            Inst::FpEnv(set, v) => if *set { &[] } else { from_ref(v) },
            Inst::Cpuid(s) => &ops.vregs(*s)[..4],
            Inst::Xgetbv(d, _) => from_ref(d),
            _ => ops.as_call(self).expect("a listed instruction that is no call").rets,
        }
    }

    /// `listed_defs` as `defs` counts them.
    #[inline(never)]
    fn listed_writes<'a>(&'a self, ops: &'a OpPool, own: &'a mut [VReg; 2]) -> &'a [VReg] {
        match self {
            Inst::FpEnv(_, v) => from_ref(v),
            Inst::Cpuid(s) => ops.vregs(*s),
            Inst::Xgetbv(d, a) => {
                *own = [*d, *a];
                own
            }
            _ => self.listed_defs(ops),
        }
    }

    /// Renames every vreg operand and result. Copies of the instruction keep theirs: a changed
    /// pool entry is a new one.
    #[inline]
    pub fn vregs_mut(&mut self, ops: &mut OpPool, f: impl FnMut(&mut VReg)) {
        self.rename(Some(ops), f);
    }

    /// The vregs held in the instruction itself, not those in the operand pools.
    #[inline]
    pub fn own_vregs_mut(&mut self, f: impl FnMut(&mut VReg)) {
        self.rename(None, f);
    }

    /// The result, then the operands; without `ops` those in the instruction only.
    #[inline]
    fn rename(&mut self, ops: Option<&mut OpPool>, mut f: impl FnMut(&mut VReg)) {
        let mut p = PLACES[tag(self)];
        if p & LISTED == 0 {
            if p & DEF == 0 { p >>= USES; }
            while p != 0 {
                // SAFETY: as in `word`; `self` is borrowed mutably and this is the only vreg out.
                f(unsafe { &mut *(self as *mut Inst).cast::<VReg>().add((p & 0xff) as usize) });
                p >>= 8;
            }
            return;
        }
        match self {
            Inst::VX(_, d, a, b) => [d, a, b].into_iter().for_each(f),
            Inst::Xgetbv(d, a) => [d, a].into_iter().for_each(f),
            Inst::FpEnv(_, v) => f(v),
            Inst::SelCmp(d, c, a, b) => {
                f(d);
                if let Some(ops) = ops { ops.map_cmp(c, &mut f); }
                f(a);
                f(b);
            }
            Inst::CallFn(_, n, _, vs) => {
                let (a, r) = call_counts(*n);
                vs[..a + r].iter_mut().for_each(f);
            }
            Inst::CallInd(_, n, t, vs) => {
                let (a, r) = call_counts(*n);
                f(t);
                vs[..a + r].iter_mut().for_each(f);
            }
            Inst::CallExt(id) => if let Some(ops) = ops { ops.map_call(id, &mut f); },
            Inst::Cpuid(s) => if let Some(ops) = ops { ops.map_span(s, &mut f); },
            _ => unreachable!("an instruction that lists nothing"),
        }
    }
}
