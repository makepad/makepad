//! The blocks of a [`Func`]: one array of instructions, a 32-byte [`Block`] per block naming its
//! range of it, and the source positions apart from both (no optimisation reads them).
//!
//! Every edit goes through [`InstSlab`] and [`BlockMut`]: they keep the positions beside their
//! instructions and [`Block::op_mask`] a superset of the opcodes present. A block owns
//! `[start, start + cap)`; no two such ranges meet. A block that outgrows its range moves to the
//! end of the array, and what it leaves is `dead` until a compaction.

use super::*;
use std::ops::{Bound, Deref, DerefMut, Index, IndexMut, RangeBounds};

/// The bits of [`Block::op_mask`]: which kinds of instruction a block may hold. A clear bit is
/// proof of absence; a set one is not proof of presence (removals leave it).
pub mod op {
    pub const CALL: u16 = 1 << 0;
    pub const SLOT_ADDR: u16 = 1 << 1;
    /// a read through a pointer, of any width or class (atomics and `COPY` have their own bits)
    pub const LOAD: u16 = 1 << 2;
    /// a write through a pointer, likewise
    pub const STORE: u16 = 1 << 3;
    pub const COPY: u16 = 1 << 4;
    /// an integer compare with the constant 0
    pub const CMP_ZERO: u16 = 1 << 5;
    /// any scalar compare
    pub const CMP: u16 = 1 << 6;
    pub const SEL: u16 = 1 << 7;
    pub const MOV: u16 = 1 << 8;
    /// scalar float constants, arithmetic, compares and accesses
    pub const FLOAT: u16 = 1 << 9;
    pub const VEC: u16 = 1 << 10;
    pub const ATOMIC: u16 = 1 << 11;
    /// a zero-extending load of 1, 2 or 4 bytes
    pub const NARROW_LOAD: u16 = 1 << 12;
    /// a plain integer store of 1, 2 or 4 bytes
    pub const NARROW_STORE: u16 = 1 << 13;
    /// what a target's legalisers may expand (`crate::legal`)
    pub const LEGAL: u16 = 1 << 14;
    pub const DIV_REM: u16 = 1 << 15;
}

/// The [`op`] bits of one instruction.
#[inline]
pub fn op_mask_of(i: &Inst) -> u16 {
    use op::*;
    match i {
        any_call!() => CALL,
        Inst::SlotAddr(..) => SLOT_ADDR,
        Inst::Mov(..) => MOV,
        Inst::Load(m, ..) | Inst::LoadX(m, ..) => LOAD | match m {
            Mem::F32 | Mem::F64 => FLOAT,
            Mem::Int(1 | 2 | 4, false) => NARROW_LOAD,
            Mem::Int(..) => 0,
        },
        Inst::Store(m, ..) => STORE | match m {
            Mem::F32 | Mem::F64 => FLOAT,
            Mem::Int(1 | 2 | 4, _) => NARROW_STORE,
            Mem::Int(..) => 0,
        },
        Inst::StoreX(m, ..) => STORE | if matches!(m, Mem::F32 | Mem::F64) { FLOAT } else { 0 },
        Inst::Copy(..) => COPY,
        Inst::ICmpI(_, _, _, _, 0) => CMP | CMP_ZERO,
        Inst::ICmp(..) | Inst::ICmpI(..) => CMP,
        Inst::FCmp(..) => CMP | FLOAT,
        Inst::Sel(..) | Inst::SelCmp(..) => SEL,
        Inst::IBin(IOp::Div | IOp::Rem, ..) | Inst::IBinI(IOp::Div | IOp::Rem, ..) => DIV_REM,
        Inst::Fconst(..) | Inst::FBin(..) | Inst::FUnary(..) => FLOAT,
        Inst::FMulAdd(..) => FLOAT | LEGAL,
        Inst::AtomicLoad(..) | Inst::AtomicStore(..) | Inst::AtomicRmw(..) | Inst::AtomicCas(..) | Inst::Fence(..) => ATOMIC,
        Inst::VLoad(..) | Inst::VLoadX(..) | Inst::VGather(..) | Inst::VTbl(..) => VEC | LOAD,
        Inst::VStore(..) | Inst::VStoreX(..) => VEC | STORE,
        Inst::VMaskLoad(..) => VEC | LOAD | LEGAL,
        Inst::VMaskStore(..) => VEC | STORE | LEGAL,
        Inst::VFma(..) | Inst::VX(..) | Inst::VX3(..) | Inst::VShuffle(..) => VEC | LEGAL,
        Inst::VSel(..) | Inst::VSplat(..) | Inst::VConst(..) | Inst::VExtract(..) | Inst::VInsert(..) | Inst::VAny(..) => VEC,
        Inst::Coverage(_) | Inst::Iconst(..) | Inst::IBin(..) | Inst::IBinI(..) | Inst::INeg(..) | Inst::INot(..)
        | Inst::IBit(..) | Inst::Conv(..) | Inst::Addr(..) | Inst::FnAddr(..) | Inst::StorageDead(..) | Inst::FpEnv(..)
        | Inst::Cpuid(..) | Inst::Xgetbv(..) | Inst::TlsAddr(..) | Inst::TlsStatic(..) => 0,
    }
}

#[inline]
fn mask_of(insts: &[Inst]) -> u16 {
    insts.iter().fold(0, |m, i| m | op_mask_of(i))
}

/// One block: its terminator, and where its instructions are in the slab.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Block {
    pub term: Term,
    start: u32,
    len: u32,
    cap: u32,
    op_mask: u16,
    pub flags: u16,
}

const _: () = {
    use std::mem::{align_of, needs_drop, size_of};
    assert!(size_of::<Block>() == 32 && align_of::<Block>() <= 8 && !needs_drop::<Block>());
    const fn shared<T: Send + Sync>() {}
    shared::<InstSlab>();
};

impl Block {
    #[inline]
    pub(super) fn range(&self) -> std::ops::Range<usize> {
        self.start as usize..self.start as usize + self.len as usize
    }
    #[inline]
    fn end_cap(&self) -> usize {
        self.start as usize + self.cap as usize
    }
    /// The number of instructions.
    #[inline]
    pub fn n_insts(&self) -> usize {
        self.len as usize
    }
    /// The [`op`] kinds this block may hold.
    #[inline]
    pub fn op_mask(&self) -> u16 {
        self.op_mask
    }
    /// Whether an instruction of one of the kinds `bits` may be here.
    #[inline]
    pub fn may_have(&self, bits: u16) -> bool {
        self.op_mask & bits != 0
    }
}

/// The source position of every instruction (parallel to `InstSlab::insts`) and terminator
/// (parallel to `InstSlab::blocks`). Position 0 is none.
#[derive(Clone, Debug)]
enum PosBuf {
    /// Every position is 0 (kept as [`NO_POS`]) or has the high half `hi`: the bodies as lowered,
    /// but for macros of other files. `hi` is [`NO_POS`] until the first position that is not 0.
    Narrow { hi: u32, inst: Vec<u32>, term: Vec<u32> },
    /// Any positions: made from the first one a `Narrow` cannot hold.
    Wide { inst: Vec<u64>, term: Vec<u64> },
}

const NO_POS: u32 = u32::MAX;

impl Default for PosBuf {
    fn default() -> PosBuf {
        PosBuf::Narrow { hi: NO_POS, inst: Vec::new(), term: Vec::new() }
    }
}

#[inline]
fn narrow(p: u64) -> u32 {
    if p == 0 { NO_POS } else { p as u32 }
}

#[inline]
fn wide(hi: u32, lo: u32) -> u64 {
    if lo == NO_POS { 0 } else { (hi as u64) << 32 | lo as u64 }
}

/// `$body` over both forms, with the arrays and `enc` (a position as this form keeps it).
macro_rules! each_pos {
    ($pos:expr, |$inst:ident, $term:ident, $enc:ident| $body:expr) => {
        match $pos {
            PosBuf::Narrow { inst: $inst, term: $term, .. } => { #[allow(unused_variables)] let $enc = narrow; $body }
            PosBuf::Wide { inst: $inst, term: $term } => { #[allow(unused_variables)] let $enc = |p: u64| p; $body }
        }
    };
}

impl PosBuf {
    /// Makes room for the value `p` in the representation.
    #[inline]
    fn admit(&mut self, p: u64) {
        if let PosBuf::Narrow { hi, inst, term } = self {
            let (h, lo) = ((p >> 32) as u32, p as u32);
            if p == 0 || h == *hi && h != NO_POS && lo != NO_POS {
                return;
            }
            if *hi == NO_POS && h != NO_POS && lo != NO_POS {
                *hi = h;
                return;
            }
            let widen = |v: &[u32], cap: usize| {
                let mut w = Vec::with_capacity(cap);
                w.extend(v.iter().map(|&lo| wide(*hi, lo)));
                w
            };
            *self = PosBuf::Wide { inst: widen(inst, inst.capacity()), term: widen(term, term.capacity()) };
        }
    }
    #[inline]
    fn insts(&self, r: std::ops::Range<usize>) -> PosRef<'_> {
        match self {
            PosBuf::Narrow { hi, inst, .. } => PosRef(Repr::Narrow(*hi, &inst[r])),
            PosBuf::Wide { inst, .. } => PosRef(Repr::Wide(&inst[r])),
        }
    }
    #[inline]
    fn term(&self, bi: usize) -> u64 {
        match self {
            PosBuf::Narrow { hi, term, .. } => wide(*hi, term[bi]),
            PosBuf::Wide { term, .. } => term[bi],
        }
    }
    #[inline]
    fn set_term(&mut self, bi: usize, p: u64) {
        self.admit(p);
        each_pos!(self, |_i, term, enc| term[bi] = enc(p));
    }
    #[inline]
    fn set_inst(&mut self, k: usize, p: u64) {
        self.admit(p);
        each_pos!(self, |inst, _t, enc| inst[k] = enc(p));
    }
    #[inline]
    fn push_inst(&mut self, p: u64) {
        self.admit(p);
        each_pos!(self, |inst, _t, enc| inst.push(enc(p)));
    }
    #[inline]
    fn push_term(&mut self, p: u64) {
        self.admit(p);
        each_pos!(self, |_i, term, enc| term.push(enc(p)));
    }
    fn heap_bytes(&self) -> u64 {
        each_pos!(self, |inst, term, _e| pool::vec_bytes(inst) + pool::vec_bytes(term))
    }
}

/// The positions of a run of instructions.
#[derive(Clone, Copy)]
pub struct PosRef<'a>(Repr<'a>);

#[derive(Clone, Copy)]
enum Repr<'a> {
    Narrow(u32, &'a [u32]),
    Wide(&'a [u64]),
}

impl<'a> PosRef<'a> {
    #[inline]
    pub fn len(self) -> usize {
        match self.0 {
            Repr::Narrow(_, v) => v.len(),
            Repr::Wide(v) => v.len(),
        }
    }
    #[inline]
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
    #[inline]
    pub fn at(self, k: usize) -> u64 {
        match self.0 {
            Repr::Narrow(hi, v) => wide(hi, v[k]),
            Repr::Wide(v) => v[k],
        }
    }
    #[inline]
    pub fn get(self, k: usize) -> Option<u64> {
        (k < self.len()).then(|| self.at(k))
    }
    #[inline]
    pub fn first(self) -> Option<u64> {
        self.get(0)
    }
    #[inline]
    pub fn last(self) -> Option<u64> {
        self.get(self.len().wrapping_sub(1))
    }
    #[inline]
    pub fn iter(self) -> PosIter<'a> {
        PosIter { pos: self, at: 0..self.len() }
    }
    pub fn to_vec(self) -> Vec<u64> {
        self.iter().collect()
    }
}

impl PartialEq for PosRef<'_> {
    fn eq(&self, o: &PosRef<'_>) -> bool {
        self.iter().eq(o.iter())
    }
}

impl<const N: usize> PartialEq<[u64; N]> for PosRef<'_> {
    fn eq(&self, o: &[u64; N]) -> bool {
        self.iter().eq(*o)
    }
}

impl<'a> IntoIterator for PosRef<'a> {
    type Item = u64;
    type IntoIter = PosIter<'a>;
    #[inline]
    fn into_iter(self) -> PosIter<'a> {
        self.iter()
    }
}

/// The positions in order.
#[derive(Clone)]
pub struct PosIter<'a> {
    pos: PosRef<'a>,
    at: std::ops::Range<usize>,
}

impl Iterator for PosIter<'_> {
    type Item = u64;
    #[inline]
    fn next(&mut self) -> Option<u64> {
        self.at.next().map(|k| self.pos.at(k))
    }
    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.at.size_hint()
    }
}

impl DoubleEndedIterator for PosIter<'_> {
    #[inline]
    fn next_back(&mut self) -> Option<u64> {
        self.at.next_back().map(|k| self.pos.at(k))
    }
}

impl ExactSizeIterator for PosIter<'_> {}

impl std::fmt::Debug for PosRef<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// A block apart from any slab: one taken out, or one to put in.
#[derive(Clone, Debug)]
pub struct BlockBuf {
    pub insts: Vec<Inst>,
    /// source position per instruction: (file << 32) | byte offset
    pub pos: Vec<u64>,
    pub term: Term,
    pub term_pos: u64,
    /// `InstSlab::count`
    pub count: f32,
}

impl BlockBuf {
    pub fn new(term: Term, term_pos: u64, count: f32) -> BlockBuf {
        BlockBuf { insts: Vec::new(), pos: Vec::new(), term, term_pos, count }
    }
    /// A block of new instructions, all from the source position `at`.
    pub fn at(insts: Vec<Inst>, term: Term, at: u64) -> BlockBuf {
        BlockBuf { pos: vec![at; insts.len()], insts, term, term_pos: at, count: -1.0 }
    }
    pub fn push(&mut self, i: Inst, p: u64) {
        self.insts.push(i);
        self.pos.push(p);
    }
}

/// One block to read.
#[derive(Clone, Copy)]
pub struct BlockRef<'a> {
    pub insts: &'a [Inst],
    pub term: Term,
    slab: &'a InstSlab,
    bi: u32,
}

impl<'a> BlockRef<'a> {
    /// The source position of each instruction.
    #[inline]
    pub fn pos(self) -> PosRef<'a> {
        self.slab.pos(self.bi as usize)
    }
    #[inline]
    pub fn term_pos(self) -> u64 {
        self.slab.term_pos(self.bi as usize)
    }
    /// `InstSlab::count`
    #[inline]
    pub fn count(self) -> f32 {
        self.slab.count(self.bi as usize)
    }
    /// `Block::op_mask`
    #[inline]
    pub fn op_mask(self) -> u16 {
        self.slab.blocks[self.bi as usize].op_mask
    }
    #[inline]
    pub fn may_have(self, bits: u16) -> bool {
        self.op_mask() & bits != 0
    }
    pub fn to_buf(self) -> BlockBuf {
        BlockBuf { insts: self.insts.to_vec(), pos: self.pos().to_vec(), term: self.term, term_pos: self.term_pos(), count: self.count() }
    }
}

/// The blocks of a body and their instructions.
#[derive(Clone, Default)]
pub struct InstSlab {
    blocks: Vec<Block>,
    insts: Vec<Inst>,
    pos: PosBuf,
    /// `InstSlab::count` of each block; empty: unknown for all
    counts: Vec<f32>,
    /// instructions in no block's range
    dead: u32,
}

/// What fills reserved room: never read as an instruction of a block.
const FILL: Inst = Inst::StorageDead(u32::MAX);

impl Index<usize> for InstSlab {
    type Output = Block;
    #[inline]
    fn index(&self, bi: usize) -> &Block {
        &self.blocks[bi]
    }
}

impl IndexMut<usize> for InstSlab {
    #[inline]
    fn index_mut(&mut self, bi: usize) -> &mut Block {
        &mut self.blocks[bi]
    }
}

impl InstSlab {
    #[inline]
    pub fn len(&self) -> usize {
        self.blocks.len()
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    // ---- reading

    /// The block headers: terminators and masks, without touching an instruction.
    #[inline]
    pub fn headers(&self) -> &[Block] {
        &self.blocks
    }
    #[inline]
    pub fn at(&self, bi: usize) -> BlockRef<'_> {
        let b = &self.blocks[bi];
        BlockRef { insts: &self.insts[b.range()], term: b.term, slab: self, bi: bi as u32 }
    }
    #[inline]
    pub fn get(&self, bi: usize) -> Option<BlockRef<'_>> {
        (bi < self.len()).then(|| self.at(bi))
    }
    #[inline]
    pub fn first(&self) -> Option<BlockRef<'_>> {
        self.get(0)
    }
    #[inline]
    pub fn last(&self) -> Option<BlockRef<'_>> {
        self.get(self.len().wrapping_sub(1))
    }
    #[inline]
    pub fn iter(&self) -> Iter<'_> {
        Iter { slab: self, at: self.blocks.iter().enumerate() }
    }
    /// Every instruction, block after block.
    #[inline]
    pub fn all_insts(&self) -> impl DoubleEndedIterator<Item = &Inst> + Clone + '_ {
        self.iter().flat_map(|b| b.insts)
    }
    /// Every instruction of the blocks that may hold one of the kinds `bits`.
    #[inline]
    pub fn insts_with(&self, bits: u16) -> impl DoubleEndedIterator<Item = &Inst> + Clone + '_ {
        self.blocks.iter().filter(move |b| b.may_have(bits)).flat_map(|b| &self.insts[b.range()])
    }
    /// Every block's `op_mask` in one.
    #[inline]
    pub fn op_mask(&self) -> u16 {
        self.blocks.iter().fold(0, |m, b| m | b.op_mask)
    }
    /// The number of instructions in all blocks.
    #[inline]
    pub fn n_insts(&self) -> usize {
        self.blocks.iter().map(|b| b.len as usize).sum()
    }
    #[inline]
    pub fn insts(&self, bi: usize) -> &[Inst] {
        &self.insts[self.blocks[bi].range()]
    }
    #[inline]
    pub fn pos(&self, bi: usize) -> PosRef<'_> {
        self.pos.insts(self.blocks[bi].range())
    }
    #[inline]
    pub fn term_pos(&self, bi: usize) -> u64 {
        self.pos.term(bi)
    }
    #[inline]
    pub fn set_term_pos(&mut self, bi: usize, p: u64) {
        self.pos.set_term(bi, p);
    }
    /// Forgets every position.
    pub fn clear_pos(&mut self) {
        let (ni, nt) = (self.insts.len(), self.blocks.len());
        self.pos = PosBuf::Narrow { hi: NO_POS, inst: vec![NO_POS; ni], term: vec![NO_POS; nt] };
    }
    /// How often the block ran in the slot's counted build (PGO: the counted tier's exact count of
    /// the O3 input block this one came from; copies keep it), negative = unknown. A frequency for
    /// layout and register allocation only: never a correctness fact.
    #[inline]
    pub fn count(&self, bi: usize) -> f32 {
        debug_assert!(bi < self.len());
        self.counts.get(bi).copied().unwrap_or(-1.0)
    }
    pub fn set_count(&mut self, bi: usize, c: f32) {
        if self.counts.is_empty() {
            if c.to_bits() == (-1.0f32).to_bits() {
                return;
            }
            self.counts = vec![-1.0; self.len()];
        }
        self.counts[bi] = c;
    }

    // ---- whole blocks

    /// Adds a block; its index is the old `len()`.
    pub fn push(&mut self, b: BlockBuf) {
        let bi = self.push_empty(b.term, b.term_pos, b.count);
        self.at_mut(bi).replace(&b.insts, &b.pos);
    }
    /// Adds a block without instructions and returns its index.
    pub fn push_empty(&mut self, term: Term, term_pos: u64, count: f32) -> usize {
        let bi = self.len();
        self.blocks.push(Block { term, start: self.insts.len() as u32, len: 0, cap: 0, op_mask: 0, flags: 0 });
        self.pos.push_term(term_pos);
        if !self.counts.is_empty() {
            self.counts.push(-1.0);
        }
        self.set_count(bi, count);
        bi
    }
    /// Moves the instructions of `from` to the end of `to`.
    pub fn append(&mut self, to: usize, from: usize) {
        assert_ne!(to, from);
        let (a, b) = (self.blocks[to], self.blocks[from]);
        if a.len == 0 || a.len == a.cap && a.end_cap() == b.start as usize {
            // an empty block swaps ranges, and one that ends where `from` starts takes that range
            let (start, cap, rest) = if a.len == 0 { (b.start, b.cap, (a.start, a.cap)) } else { (a.start, a.cap + b.cap, (0, 0)) };
            let op_mask = if a.len == 0 { b.op_mask } else { a.op_mask | b.op_mask };
            self.blocks[to] = Block { start, len: a.len + b.len, cap, op_mask, ..a };
            self.blocks[from] = Block { start: rest.0, len: 0, cap: rest.1, op_mask: 0, ..b };
            return;
        }
        self.append_copy(to, from);
        self.at_mut(from).clear();
    }
    /// Adds copies of the instructions of `from` to the end of `to`.
    pub fn append_copy(&mut self, to: usize, from: usize) {
        let n = self.blocks[from].len as usize;
        let mut b = self.at_mut(to);
        let at = b.len as usize;
        b.open(at, n);
        // (`open` may have moved every block; `from` may be `to`)
        let src = self.blocks[from].start as usize..self.blocks[from].start as usize + n;
        let dst = self.blocks[to].start as usize + at;
        self.insts.copy_within(src.clone(), dst);
        each_pos!(&mut self.pos, |inst, _t, _e| inst.copy_within(src, dst));
        self.blocks[to].op_mask |= self.blocks[from].op_mask;
    }
    /// Cuts block `bi` before its instruction `at`: the rest becomes a new last block, whose index
    /// is returned, with `bi`'s terminator, position and count. Moves no instruction.
    pub fn split_block(&mut self, bi: usize, at: usize) -> usize {
        let b = &mut self.blocks[bi];
        assert!(at <= b.len as usize);
        let at = at as u32;
        let tail = Block { start: b.start + at, len: b.len - at, cap: b.cap - at, ..*b };
        (b.len, b.cap) = (at, at);
        let new = self.push_empty(tail.term, self.term_pos(bi), self.count(bi));
        self.blocks[new] = tail;
        new
    }
    pub fn swap(&mut self, a: usize, b: usize) {
        self.blocks.swap(a, b);
        each_pos!(&mut self.pos, |_i, term, _e| term.swap(a, b));
        if !self.counts.is_empty() {
            self.counts.swap(a, b);
        }
    }
    pub fn truncate(&mut self, n: usize) {
        self.dead += self.blocks.iter().skip(n).map(|b| b.cap).sum::<u32>();
        self.blocks.truncate(n);
        each_pos!(&mut self.pos, |_i, term, _e| term.truncate(n));
        self.counts.truncate(n);
    }
    pub fn clear(&mut self) {
        *self = InstSlab::default();
    }
    /// The blocks `order` names, in that order; the others are dropped. Moves no instruction.
    /// The caller renames the terminators' targets. Panics, with the slab as it was, when `order`
    /// names a block twice: the two would share a range.
    #[track_caller]
    pub fn reorder(&mut self, order: impl IntoIterator<Item = usize>) {
        let order: Vec<usize> = order.into_iter().collect();
        let mut seen = vec![false; self.blocks.len()];
        for &b in &order {
            assert!(b < seen.len(), "reorder: block {b} out of range ({})", seen.len());
            assert!(!std::mem::replace(&mut seen[b], true), "reorder: block {b} kept twice");
        }
        self.blocks = order.iter().map(|&b| self.blocks[b]).collect();
        let live: usize = self.blocks.iter().map(|b| b.cap as usize).sum();
        self.dead = (self.insts.len() - live) as u32;
        each_pos!(&mut self.pos, |_i, term, _e| *term = order.iter().map(|&b| term[b]).collect());
        if !self.counts.is_empty() {
            self.counts = order.iter().map(|&b| self.counts[b]).collect();
        }
        #[cfg(debug_assertions)]
        if let Err(e) = self.verify() {
            panic!("reorder: {e}");
        }
    }

    // ---- editing

    #[inline]
    pub fn at_mut(&mut self, bi: usize) -> BlockMut<'_> {
        assert!(bi < self.blocks.len());
        BlockMut { slab: self, bi }
    }
    /// `BlockMut::inst_mut`
    #[inline]
    #[track_caller]
    pub fn inst_mut(&mut self, bi: usize, k: usize) -> InstMut<'_> {
        let b = &mut self.blocks[bi];
        InstMut { inst: &mut self.insts[b.range()][k], op_mask: &mut b.op_mask }
    }
    /// `BlockMut::insts_mut`
    #[inline]
    pub fn insts_mut(&mut self, bi: usize) -> InstsMut<'_> {
        let b = &mut self.blocks[bi];
        InstsMut { insts: &mut self.insts[b.range()], op_mask: &mut b.op_mask }
    }
    /// The instructions `r` of block `bi`, to edit in place (`op_mask` takes the changes in when
    /// the borrow ends, in a walk of `r` alone).
    #[inline]
    #[track_caller]
    pub fn insts_range_mut(&mut self, bi: usize, r: impl std::slice::SliceIndex<[Inst], Output = [Inst]>) -> InstsMut<'_> {
        let b = &mut self.blocks[bi];
        InstsMut { insts: &mut self.insts[b.range()][r], op_mask: &mut b.op_mask }
    }
    /// Calls `f` on every block in turn.
    pub fn for_each_mut(&mut self, mut f: impl FnMut(usize, BlockMut<'_>)) {
        for bi in 0..self.len() {
            f(bi, self.at_mut(bi));
        }
    }
    /// Calls `f` on every instruction, block after block.
    pub fn for_each_inst_mut(&mut self, mut f: impl FnMut(&mut Inst)) {
        for b in &mut self.blocks {
            for i in &mut self.insts[b.start as usize..b.start as usize + b.len as usize] {
                f(i);
                b.op_mask |= op_mask_of(i);
            }
        }
    }

    /// Lays the blocks out one after the other without room between them, and makes every
    /// `op_mask` exact.
    pub fn compact(&mut self) {
        let n = self.n_insts();
        let tight = self.insts.len() == n && self.insts.capacity() == n && {
            let mut at = 0;
            self.blocks.iter().all(|b| {
                at += b.len;
                b.start + b.len == at
            })
        };
        if !tight {
            self.lay_out(false);
        }
        self.blocks.shrink_to_fit();
        each_pos!(&mut self.pos, |inst, term, _e| {
            inst.shrink_to_fit();
            term.shrink_to_fit();
        });
        self.counts.shrink_to_fit();
        for b in &mut self.blocks {
            b.op_mask = mask_of(&self.insts[b.range()]);
        }
    }
    /// Rebuilds the arrays in block order; `room`: each block keeps its spare capacity (so that a
    /// block which grew keeps growing at constant cost).
    fn lay_out(&mut self, room: bool) {
        let n = self.blocks.iter().map(|b| if room { b.cap } else { b.len } as usize).sum();
        let mut insts = Vec::with_capacity(n);
        let blocks = &self.blocks;
        each_pos!(&mut self.pos, |inst, _t, _e| {
            let mut to = Vec::with_capacity(n);
            for b in blocks {
                to.extend_from_slice(&inst[if room { b.start as usize..b.end_cap() } else { b.range() }]);
            }
            *inst = to;
        });
        for b in &mut self.blocks {
            let r = if room { b.start as usize..b.end_cap() } else { b.range() };
            b.cap = r.len() as u32;
            b.start = insts.len() as u32;
            insts.extend_from_slice(&self.insts[r]);
        }
        self.insts = insts;
        self.dead = 0;
    }

    /// Room for `more` instructions at the end of block `bi`'s, in its own range.
    #[inline]
    fn reserve(&mut self, bi: usize, more: usize) {
        let b = &self.blocks[bi];
        if more > (b.cap - b.len) as usize {
            self.grow(bi, more);
        }
    }
    fn grow(&mut self, bi: usize, more: usize) {
        let Block { start, len, cap, .. } = self.blocks[bi];
        let last = self.blocks[bi].end_cap() == self.insts.len();
        // the last range is extended in place; another moves to the end (a block that had
        // instructions gets room for as many again: moves cost constant time per instruction
        // pushed)
        let start = if last { start as usize } else { self.insts.len() };
        let spare = if last { 0 } else { len as usize };
        // (checked before any change)
        let end = (len as usize).checked_add(more).and_then(|need| need.checked_add(spare)).and_then(|cap| start.checked_add(cap));
        let end = end.filter(|&end| end <= u32::MAX as usize).expect("a function of over 4 G instructions");
        if !last {
            let src = self.blocks[bi].range();
            self.insts.extend_from_within(src.clone());
            each_pos!(&mut self.pos, |inst, _t, _e| inst.extend_from_within(src));
            self.dead += cap;
        }
        self.insts.resize(end, FILL);
        each_pos!(&mut self.pos, |inst, _t, enc| inst.resize(end, enc(0)));
        let b = &mut self.blocks[bi];
        (b.start, b.cap) = (start as u32, (end - start) as u32);
        if self.dead as usize > self.insts.len() / 2 {
            self.lay_out(true);
        }
    }

    // ---- the packed form (`PackedFunc`)

    /// The headers as they are with the blocks laid out one after the other without room.
    pub(super) fn tight_blocks(&self) -> impl Iterator<Item = Block> + '_ {
        let mut end = 0;
        self.blocks.iter().map(move |b| {
            let start = end;
            end += b.len;
            Block { start, cap: b.len, ..*b }
        })
    }
    /// `count` of each block; empty: unknown for all.
    pub(super) fn known_counts(&self) -> &[f32] {
        &self.counts
    }
    /// Becomes `blocks` (`tight_blocks`) over `insts`, in the arrays there are. `pos`: each
    /// block's positions, then its terminator's.
    pub(super) fn load(&mut self, blocks: &[Block], insts: &[Inst], counts: &[f32], mut pos: impl Iterator<Item = u64>) {
        let InstSlab { blocks: b, insts: i, pos: p, counts: c, dead } = self;
        b.clear();
        b.extend_from_slice(blocks);
        i.clear();
        i.extend_from_slice(insts);
        c.clear();
        c.extend_from_slice(counts);
        *dead = 0;
        if let PosBuf::Narrow { hi, .. } = p {
            *hi = NO_POS;
        }
        each_pos!(&mut *p, |inst, term, _e| {
            inst.clear();
            inst.reserve(insts.len());
            term.clear();
            term.reserve(blocks.len());
        });
        for b in blocks {
            for _ in 0..b.len {
                p.push_inst(pos.next().unwrap());
            }
            p.push_term(pos.next().unwrap());
        }
    }

    // ---- checks

    /// The bytes of the arrays.
    /// The instructions' bytes and their array's, then the same of their positions.
    pub fn part_bytes(&self) -> [u64; 4] {
        let n = self.n_insts() as u64;
        let (each, held) = each_pos!(&self.pos, |inst, _t, _e| (size_of_val(&inst[..]) / inst.len().max(1), pool::vec_bytes(inst)));
        [n * size_of::<Inst>() as u64, pool::vec_bytes(&self.insts), n * each as u64, held]
    }
    /// The arrays' addresses.
    pub fn buffers(&self) -> [*const u8; 5] {
        let (inst, term) = each_pos!(&self.pos, |inst, term, _e| (inst.as_ptr().cast(), term.as_ptr().cast()));
        [self.blocks.as_ptr().cast(), self.insts.as_ptr().cast(), self.counts.as_ptr().cast(), inst, term]
    }
    /// What the arrays hold, unused room included.
    pub fn heap_bytes(&self) -> u64 {
        pool::vec_bytes(&self.blocks) + pool::vec_bytes(&self.insts) + pool::vec_bytes(&self.counts) + self.pos.heap_bytes()
    }
    /// The invariants of the module's description.
    pub fn verify(&self) -> Result<(), String> {
        let n = self.insts.len();
        let (pi, pt) = each_pos!(&self.pos, |inst, term, _e| (inst.len(), term.len()));
        if pi != n || pt != self.len() || !self.counts.is_empty() && self.counts.len() != self.len() {
            return Err(format!("{n} instructions with {pi} positions, {} blocks with {pt} positions and {} counts", self.len(), self.counts.len()));
        }
        let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(self.len());
        for (bi, b) in self.blocks.iter().enumerate() {
            if b.len > b.cap || b.end_cap() > n {
                return Err(format!("b{bi} has {} of {} instructions from {} of an array of {n}", b.len, b.cap, b.start));
            }
            if b.cap != 0 {
                ranges.push((b.start as usize, b.end_cap()));
            }
            if let Some(i) = self.insts[b.range()].iter().find(|i| op_mask_of(i) & !b.op_mask != 0) {
                return Err(format!("b{bi} has the op mask {:#x} and {i:?} of {:#x}", b.op_mask, op_mask_of(i)));
            }
        }
        ranges.sort_unstable();
        if let Some(w) = ranges.windows(2).find(|w| w[0].1 > w[1].0) {
            return Err(format!("two blocks share instructions: {:?} and {:?}", w[0], w[1]));
        }
        let dead = n - ranges.iter().map(|r| r.1 - r.0).sum::<usize>();
        if dead != self.dead as usize {
            return Err(format!("{dead} instructions in no block, {} counted", self.dead));
        }
        Ok(())
    }
}

impl Extend<BlockBuf> for InstSlab {
    fn extend<T: IntoIterator<Item = BlockBuf>>(&mut self, blocks: T) {
        for b in blocks {
            self.push(b);
        }
    }
}

impl FromIterator<BlockBuf> for InstSlab {
    fn from_iter<T: IntoIterator<Item = BlockBuf>>(blocks: T) -> InstSlab {
        let mut s = InstSlab::default();
        s.extend(blocks);
        s
    }
}

impl From<Vec<BlockBuf>> for InstSlab {
    fn from(blocks: Vec<BlockBuf>) -> InstSlab {
        blocks.into_iter().collect()
    }
}

/// The blocks in order.
#[derive(Clone)]
pub struct Iter<'a> {
    slab: &'a InstSlab,
    at: std::iter::Enumerate<std::slice::Iter<'a, Block>>,
}

impl<'a> Iter<'a> {
    #[inline]
    fn block(slab: &'a InstSlab, (bi, b): (usize, &'a Block)) -> BlockRef<'a> {
        BlockRef { insts: &slab.insts[b.range()], term: b.term, slab, bi: bi as u32 }
    }
}

impl<'a> Iterator for Iter<'a> {
    type Item = BlockRef<'a>;
    #[inline]
    fn next(&mut self) -> Option<BlockRef<'a>> {
        self.at.next().map(|b| Self::block(self.slab, b))
    }
    #[inline]
    fn nth(&mut self, n: usize) -> Option<BlockRef<'a>> {
        self.at.nth(n).map(|b| Self::block(self.slab, b))
    }
    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.at.size_hint()
    }
}

impl DoubleEndedIterator for Iter<'_> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.at.next_back().map(|b| Self::block(self.slab, b))
    }
}

impl ExactSizeIterator for Iter<'_> {}

impl<'a> IntoIterator for &'a InstSlab {
    type Item = BlockRef<'a>;
    type IntoIter = Iter<'a>;
    #[inline]
    fn into_iter(self) -> Iter<'a> {
        self.iter()
    }
}

/// One block to edit. Its [`Block`] fields (`term`) read and write through it.
pub struct BlockMut<'a> {
    slab: &'a mut InstSlab,
    bi: usize,
}

impl Deref for BlockMut<'_> {
    type Target = Block;
    #[inline]
    fn deref(&self) -> &Block {
        &self.slab.blocks[self.bi]
    }
}

impl DerefMut for BlockMut<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Block {
        &mut self.slab.blocks[self.bi]
    }
}

impl BlockMut<'_> {
    /// The block, to read.
    #[inline]
    pub fn as_ref(&self) -> BlockRef<'_> {
        self.slab.at(self.bi)
    }
    #[inline]
    pub fn insts(&self) -> &[Inst] {
        self.slab.insts(self.bi)
    }
    #[inline]
    pub fn pos(&self) -> PosRef<'_> {
        self.slab.pos(self.bi)
    }
    #[inline]
    pub fn term_pos(&self) -> u64 {
        self.slab.term_pos(self.bi)
    }
    #[inline]
    pub fn set_term_pos(&mut self, p: u64) {
        self.slab.set_term_pos(self.bi, p);
    }
    #[inline]
    pub fn count(&self) -> f32 {
        self.slab.count(self.bi)
    }
    pub fn set_count(&mut self, c: f32) {
        self.slab.set_count(self.bi, c);
    }

    /// Instruction `k`, to edit in place.
    #[inline]
    #[track_caller]
    pub fn inst_mut(&mut self, k: usize) -> InstMut<'_> {
        self.slab.inst_mut(self.bi, k)
    }
    /// All the instructions, to edit in place (`op_mask` takes the changes in when the borrow
    /// ends, in a walk of the block: for one instruction `inst_mut` is cheaper).
    #[inline]
    pub fn insts_mut(&mut self) -> InstsMut<'_> {
        self.slab.insts_mut(self.bi)
    }
    /// Calls `f` on every instruction.
    #[inline]
    pub fn for_each_inst_mut(&mut self, mut f: impl FnMut(&mut Inst)) {
        let b = &mut self.slab.blocks[self.bi];
        for i in &mut self.slab.insts[b.start as usize..b.start as usize + b.len as usize] {
            f(i);
            b.op_mask |= op_mask_of(i);
        }
    }
    /// Renames the vregs of every instruction and of the terminator. The kinds, and so `op_mask`,
    /// stay.
    #[inline]
    pub fn rename_all(&mut self, ops: &mut OpPool, mut f: impl FnMut(&mut VReg)) {
        let b = &mut self.slab.blocks[self.bi];
        for i in &mut self.slab.insts[b.range()] {
            i.vregs_mut(ops, &mut f);
        }
        b.term.vregs_mut(ops, f);
    }
    /// Replaces instruction `k`, which keeps its position.
    #[inline]
    #[track_caller]
    pub fn set(&mut self, k: usize, i: Inst) {
        let b = &mut self.slab.blocks[self.bi];
        self.slab.insts[b.range()][k] = i;
        b.op_mask |= op_mask_of(&i);
    }
    #[track_caller]
    pub fn set_pos(&mut self, k: usize, p: u64) {
        assert!(k < self.len as usize);
        self.slab.pos.set_inst(self.slab.blocks[self.bi].start as usize + k, p);
    }
    /// Gives every instruction its position, in order.
    #[track_caller]
    pub fn set_all_pos(&mut self, pos: impl IntoIterator<Item = u64>) {
        let mut n = 0;
        for p in pos {
            self.set_pos(n, p);
            n += 1;
        }
        assert_eq!(n, self.len as usize, "a position per instruction");
    }

    #[inline]
    pub fn push(&mut self, i: Inst, p: u64) {
        let (bi, slab) = (self.bi, &mut *self.slab);
        let b = &mut slab.blocks[bi];
        if b.len == b.cap && b.end_cap() == slab.insts.len() && b.end_cap() < u32::MAX as usize {
            b.cap += 1;
            b.len += 1;
            b.op_mask |= op_mask_of(&i);
            slab.insts.push(i);
            slab.pos.push_inst(p);
            return;
        }
        slab.reserve(bi, 1);
        let b = &mut slab.blocks[bi];
        let at = b.range().end;
        b.len += 1;
        b.op_mask |= op_mask_of(&i);
        slab.insts[at] = i;
        slab.pos.set_inst(at, p);
    }
    /// Pushes every instruction, each with the position `p`.
    pub fn extend(&mut self, insts: impl IntoIterator<Item = Inst>, p: u64) {
        let insts = insts.into_iter();
        let n = insts.size_hint().0;
        if n > 1 {
            self.slab.reserve(self.bi, n);
        }
        for i in insts {
            self.push(i, p);
        }
    }
    /// Pushes `insts`, with a position each.
    #[track_caller]
    pub fn extend_with(&mut self, insts: &[Inst], pos: &[u64]) {
        let n = self.len as usize;
        self.splice_with(n..n, insts, pos);
    }
    pub fn pop(&mut self) -> Option<Inst> {
        let last = self.insts().last().copied()?;
        self.len -= 1;
        Some(last)
    }
    #[track_caller]
    pub fn insert(&mut self, k: usize, i: Inst, p: u64) {
        self.splice(k..k, [i], p);
    }
    /// Puts each instruction right after the one with its index, at that one's position. The
    /// indices descend; of several after one instruction the last comes first. One pass over the
    /// instructions, however many there are.
    #[track_caller]
    pub fn insert_after(&mut self, new: impl ExactSizeIterator<Item = (usize, Inst)>) {
        let mut from = self.len as usize;
        self.open(from, new.len());
        let len = self.len;
        let mut to = len as usize;
        let base = self.start as usize;
        // (the block ends before the gap until that is closed: `new` may panic or fall short)
        self.len = from as u32;
        for (k, i) in new {
            assert!(k < from && from < to);
            let n = from - (k + 1);
            self.shift(base + k + 1..base + from, base + to - n);
            (from, to) = (k + 1, to - n - 1);
            self.len = from as u32;
            self.op_mask |= op_mask_of(&i);
            self.slab.insts[base + to] = i;
            each_pos!(&mut self.slab.pos, |inst, _t, _e| inst[base + to] = inst[base + k]);
        }
        assert_eq!(from, to, "insert_after iterator fell short");
        self.len = len;
    }
    #[track_caller]
    pub fn remove(&mut self, k: usize) -> Inst {
        let i = self.insts()[k];
        self.close(k, 1);
        i
    }
    #[track_caller]
    pub fn swap(&mut self, a: usize, b: usize) {
        let r = self.range();
        self.slab.insts[r.clone()].swap(a, b);
        each_pos!(&mut self.slab.pos, |inst, _t, _e| inst[r].swap(a, b));
    }
    /// Moves instruction `from` to where it has the index `to`.
    #[track_caller]
    pub fn move_inst(&mut self, from: usize, to: usize) {
        let r = self.range();
        if from <= to {
            self.slab.insts[r.clone()][from..=to].rotate_left(1);
            each_pos!(&mut self.slab.pos, |inst, _t, _e| inst[r][from..=to].rotate_left(1));
        } else {
            self.slab.insts[r.clone()][to..=from].rotate_right(1);
            each_pos!(&mut self.slab.pos, |inst, _t, _e| inst[r][to..=from].rotate_right(1));
        }
    }
    pub fn truncate(&mut self, n: usize) {
        if n < self.len as usize {
            self.len = n as u32;
        }
    }
    pub fn clear(&mut self) {
        self.len = 0;
        self.op_mask = 0;
    }
    /// Removes the instructions of `r`.
    #[track_caller]
    pub fn remove_range(&mut self, r: impl RangeBounds<usize>) {
        let (from, to) = self.bounds(r);
        self.close(from, to - from);
    }
    /// Replaces the instructions of `r` by `new`, each with the position `p`.
    #[track_caller]
    pub fn splice<I: IntoIterator<Item = Inst, IntoIter: ExactSizeIterator>>(&mut self, r: impl RangeBounds<usize>, new: I, p: u64) {
        let new = new.into_iter();
        let n = new.len();
        let at = self.resize_range(r, n);
        self.slab.pos.admit(p);
        each_pos!(&mut self.slab.pos, |inst, _t, enc| inst[at..at + n].fill(enc(p)));
        let b = &mut self.slab.blocks[self.bi];
        // (the block ends before the new ones until all are written: `new` may panic or fall short)
        let len = std::mem::replace(&mut b.len, at as u32 - b.start);
        let mut written = 0;
        for (to, i) in self.slab.insts[at..at + n].iter_mut().zip(new) {
            b.op_mask |= op_mask_of(&i);
            *to = i;
            written += 1;
        }
        assert_eq!(written, n, "splice iterator fell short");
        b.len = len;
    }
    /// Replaces the instructions of `r` by `new`, with a position each.
    #[track_caller]
    pub fn splice_with(&mut self, r: impl RangeBounds<usize>, new: &[Inst], pos: &[u64]) {
        assert_eq!(new.len(), pos.len(), "a position per instruction");
        let at = self.resize_range(r, new.len());
        self.slab.insts[at..at + new.len()].copy_from_slice(new);
        self.op_mask |= mask_of(new);
        for &p in pos {
            self.slab.pos.admit(p);
        }
        each_pos!(&mut self.slab.pos, |inst, _t, enc| for (to, &p) in inst[at..].iter_mut().zip(pos) { *to = enc(p); });
    }
    /// The instructions and positions, which leaves the block empty with its terminator.
    pub fn take(&mut self) -> (Vec<Inst>, Vec<u64>) {
        let taken = (self.insts().to_vec(), self.pos().to_vec());
        self.clear();
        taken
    }
    /// Replaces all the instructions, each new one with the position `p`.
    #[track_caller]
    pub fn set_insts<I: IntoIterator<Item = Inst, IntoIter: ExactSizeIterator>>(&mut self, insts: I, p: u64) {
        self.clear();
        self.splice(.., insts, p);
    }
    /// Replaces all the instructions, with a position each.
    #[track_caller]
    pub fn replace(&mut self, insts: &[Inst], pos: &[u64]) {
        self.clear();
        self.splice_with(.., insts, pos);
    }
    /// Makes the block what `BlockRef::to_buf` saved.
    pub fn restore(&mut self, b: &BlockBuf) {
        self.replace(&b.insts, &b.pos);
        self.term = b.term;
        self.set_term_pos(b.term_pos);
        self.set_count(b.count);
    }
    /// Keeps the instructions `keep` (given each with its index) wants.
    pub fn retain(&mut self, mut keep: impl FnMut(usize, &Inst) -> bool) {
        let r = self.range();
        let mut to = r.start;
        for k in r.clone() {
            if keep(k - r.start, &self.slab.insts[k]) {
                if to != k {
                    self.slab.insts[to] = self.slab.insts[k];
                    each_pos!(&mut self.slab.pos, |inst, _t, _e| inst[to] = inst[k]);
                }
                to += 1;
            }
        }
        self.len = (to - r.start) as u32;
    }
    /// Makes `op_mask` exact.
    pub fn refresh_op_mask(&mut self) {
        self.op_mask = mask_of(self.insts());
    }

    #[track_caller]
    fn bounds(&self, r: impl RangeBounds<usize>) -> (usize, usize) {
        let len = self.len as usize;
        let from = match r.start_bound() { Bound::Included(&k) => k, Bound::Excluded(&k) => k.checked_add(1).expect("range bound overflow"), Bound::Unbounded => 0 };
        let to = match r.end_bound() { Bound::Included(&k) => k.checked_add(1).expect("range bound overflow"), Bound::Excluded(&k) => k, Bound::Unbounded => len };
        assert!(from <= to && to <= len, "{from}..{to} of {len} instructions");
        (from, to)
    }
    /// Makes `r` `n` long, for the caller to write; the slab index of its first instruction.
    #[track_caller]
    fn resize_range(&mut self, r: impl RangeBounds<usize>, n: usize) -> usize {
        let (from, to) = self.bounds(r);
        let old = to - from;
        if n > old {
            self.open(to, n - old);
        } else {
            self.close(from + n, old - n);
        }
        self.start as usize + from
    }
    /// Moves the instructions from `at` on up by `n`; the caller writes the gap.
    fn open(&mut self, at: usize, n: usize) {
        self.slab.reserve(self.bi, n);
        let r = self.range();
        self.shift(r.start + at..r.end, r.start + at + n);
        self.len += n as u32;
    }
    /// Removes the `n` instructions from `at` on.
    fn close(&mut self, at: usize, n: usize) {
        let r = self.range();
        self.shift(r.start + at + n..r.end, r.start + at);
        self.len -= n as u32;
    }
    fn shift(&mut self, from: std::ops::Range<usize>, to: usize) {
        if !from.is_empty() && from.start != to {
            self.slab.insts.copy_within(from.clone(), to);
            each_pos!(&mut self.slab.pos, |inst, _t, _e| inst.copy_within(from, to));
        }
    }
}

/// An instruction being edited (`BlockMut::inst_mut`).
pub struct InstMut<'a> {
    inst: &'a mut Inst,
    op_mask: &'a mut u16,
}

impl Deref for InstMut<'_> {
    type Target = Inst;
    #[inline]
    fn deref(&self) -> &Inst {
        self.inst
    }
}

impl DerefMut for InstMut<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Inst {
        self.inst
    }
}

impl Drop for InstMut<'_> {
    #[inline]
    fn drop(&mut self) {
        *self.op_mask |= op_mask_of(self.inst);
    }
}

/// The instructions of a block being edited (`BlockMut::insts_mut`).
pub struct InstsMut<'a> {
    insts: &'a mut [Inst],
    op_mask: &'a mut u16,
}

impl Deref for InstsMut<'_> {
    type Target = [Inst];
    #[inline]
    fn deref(&self) -> &[Inst] {
        self.insts
    }
}

impl DerefMut for InstsMut<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [Inst] {
        self.insts
    }
}

impl Drop for InstsMut<'_> {
    #[inline]
    fn drop(&mut self) {
        *self.op_mask |= mask_of(self.insts);
    }
}

#[cfg(test)]
#[path = "slab_tests.rs"]
mod tests;
