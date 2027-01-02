//! A finished body to keep: [`PackedFunc`], a [`Func`]'s arrays back to back in one allocation.
//!
//! The arrays hold plain `Copy` data and never change once written. What few bodies have (side
//! facts, operands an instruction has no room for) stays in its own boxed record. To optimise or
//! inline a body again, `Func::load_from_packed` copies it into the arrays a `Func` already has.

use super::slab::Block;
use super::*;
use std::alloc::{alloc, dealloc, handle_alloc_error, Layout};
use std::ptr::NonNull;

/// What precedes the arrays: their lengths, and the classes returned.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
struct Shape {
    insts: u32,
    blocks: u32,
    params: u32,
    slots: u32,
    /// block counts (`InstSlab::count`): one per block, or none
    counts: u32,
    vregs: u32,
    /// bytes of the position stream (`PosTokens`)
    pos: u32,
    rets: SmallCls,
}

/// Where each array starts, in bytes from the `Shape`; the instructions follow it at `INSTS`.
struct Places {
    blocks: usize,
    params: usize,
    slots: usize,
    counts: usize,
    vregs: usize,
    pos: usize,
    size: usize,
}

const INSTS: usize = size_of::<Shape>();
/// One cache line: a small body is read with few of them.
const ALIGN: usize = 64;

/// A [`Func`] nobody changes any more.
#[repr(C)]
pub struct PackedFunc {
    /// The `Shape` and the arrays; None: they are all empty.
    data: Option<NonNull<Shape>>,
    pub used_features: IrFeatureMask,
    pub name: Option<std::sync::Arc<str>>,
    pub digest: Option<std::sync::Arc<BodyDigest>>,
    cold: Option<Box<Cold>>,
    pub file: u32,
    sret: u32,
    flags: u16,
}

/// What few bodies have.
struct Cold {
    aux: Option<Box<FuncAux>>,
    ops: OpPool,
}

const _: () = {
    use std::mem::{align_of, needs_drop};
    #[cfg(target_pointer_width = "64")]
    assert!(size_of::<PackedFunc>() == 64);
    // each array ends where the next may start: its element size is a multiple of its alignment,
    // and no alignment is larger than the one before, the first no larger than the allocation's
    assert!(INSTS % align_of::<Inst>() == 0 && align_of::<Shape>() <= ALIGN && align_of::<Inst>() <= ALIGN);
    assert!(align_of::<Inst>() >= align_of::<Block>() && align_of::<Block>() >= align_of::<Param>());
    assert!(align_of::<Param>() >= align_of::<Slot>() && align_of::<Slot>() >= align_of::<f32>());
    assert!(align_of::<f32>() >= align_of::<VRegInfo>() && align_of::<VRegInfo>() == 1);
    assert!(!needs_drop::<Shape>() && !needs_drop::<Inst>() && !needs_drop::<Block>());
    assert!(!needs_drop::<Param>() && !needs_drop::<Slot>() && !needs_drop::<VRegInfo>());
    // what `unsafe impl Send + Sync` below rests on
    const fn shared<T: Send + Sync>() {}
    shared::<(Shape, Inst, Block, Param, Slot, VRegInfo)>();
    shared::<(IrFeatureMask, Option<std::sync::Arc<str>>, Option<std::sync::Arc<BodyDigest>>, Option<Box<Cold>>)>();
    shared::<PackedFunc>();
};

// SAFETY: `data` is the only field that is not `Send + Sync` by itself. This value alone owns the
// allocation, nothing writes to it after `pack` returns, and it holds only the `Send + Sync` types
// asserted above.
unsafe impl Send for PackedFunc {}
// SAFETY: as for `Send`; shared references only read.
unsafe impl Sync for PackedFunc {}

impl Shape {
    /// None: more bytes than there can be.
    fn places(&self) -> Option<Places> {
        let after = |at: usize, n: u32, each: usize| (n as usize).checked_mul(each)?.checked_add(at);
        let blocks = after(INSTS, self.insts, size_of::<Inst>())?;
        let params = after(blocks, self.blocks, size_of::<Block>())?;
        let slots = after(params, self.params, size_of::<Param>())?;
        let counts = after(slots, self.slots, size_of::<Slot>())?;
        let vregs = after(counts, self.counts, size_of::<f32>())?;
        let pos = after(vregs, self.vregs, size_of::<VRegInfo>())?;
        Some(Places { blocks, params, slots, counts, vregs, pos, size: after(pos, self.pos, 1)? })
    }

    /// The one computation of the allocation's layout, for `alloc` and `dealloc` both.
    fn layout(&self) -> Option<(Layout, Places)> {
        let p = self.places()?;
        Some((Layout::from_size_align(p.size, ALIGN).ok()?, p))
    }
}

impl Drop for PackedFunc {
    fn drop(&mut self) {
        let Some(data) = self.data else { return };
        // SAFETY: `pack` wrote the `Shape` before it stored the pointer, and nothing changed it
        // since, so it is initialized, aligned and gives the layout the memory was allocated with.
        // The elements need no drop (asserted above), and no borrow outlives `self`.
        unsafe {
            let (layout, _) = data.read().layout().unwrap();
            dealloc(data.as_ptr().cast(), layout);
        }
    }
}

// ---- positions

const RUN_NONE: u64 = 0;
const RUN_NEAR: u64 = 1;
const RUN_ANY: u64 = 2;

fn put_varint(out: &mut impl FnMut(u8), mut x: u64) {
    while x >= 0x80 {
        out(x as u8 | 0x80);
        x >>= 7;
    }
    out(x as u8);
}

/// Writes positions as runs of equal ones, each `length << 2 | kind` and then: nothing for position
/// 0; the zigzag distance to the last position other than 0, when they share the high half
/// (the file or inline context); else the whole position.
fn encode_pos(pos: impl Iterator<Item = u64>, out: &mut impl FnMut(u8)) {
    let mut last = 0u64;
    let mut run = |p: u64, n: u64| {
        let near = p >> 32 == last >> 32 && last != 0;
        let kind = if p == 0 { RUN_NONE } else if near { RUN_NEAR } else { RUN_ANY };
        put_varint(out, n << 2 | kind);
        match kind {
            RUN_NONE => return,
            RUN_NEAR => {
                let d = p as u32 as i64 - last as u32 as i64;
                put_varint(out, (d << 1 ^ d >> 63) as u64);
            }
            _ => put_varint(out, p),
        }
        last = p;
    };
    let mut open: Option<(u64, u64)> = None;
    for p in pos {
        match &mut open {
            Some((q, n)) if *q == p => *n += 1,
            _ => {
                if let Some((q, n)) = open.replace((p, 1)) {
                    run(q, n);
                }
            }
        }
    }
    if let Some((q, n)) = open {
        run(q, n);
    }
}

/// The positions of a body in order: each block's instructions, then its terminator.
#[derive(Clone)]
pub struct PosTokens<'a> {
    bytes: std::slice::Iter<'a, u8>,
    /// the last position other than 0
    last: u64,
    /// the open run: `left` times `at`
    at: u64,
    left: u64,
}

impl PosTokens<'_> {
    fn varint(&mut self) -> Option<u64> {
        let (mut x, mut shift) = (0, 0);
        loop {
            let b = *self.bytes.next()?;
            x |= u64::from(b & 0x7f) << shift;
            if b < 0x80 {
                return Some(x);
            }
            shift += 7;
        }
    }
    fn open_run(&mut self) -> Option<()> {
        let head = self.varint()?;
        self.left = head >> 2;
        self.at = match head & 3 {
            RUN_NONE => return Some(self.at = 0),
            RUN_NEAR => {
                let z = self.varint()?;
                let d = (z >> 1) as i64 ^ -((z & 1) as i64);
                self.last >> 32 << 32 | (self.last as u32 as i64 + d) as u32 as u64
            }
            _ => self.varint()?,
        };
        self.last = self.at;
        Some(())
    }
}

impl Iterator for PosTokens<'_> {
    type Item = u64;
    #[inline]
    fn next(&mut self) -> Option<u64> {
        if self.left == 0 {
            self.open_run()?;
        }
        self.left -= 1;
        Some(self.at)
    }
    fn nth(&mut self, mut n: usize) -> Option<u64> {
        while n as u64 >= self.left {
            n -= self.left as usize;
            self.open_run()?;
        }
        self.left -= n as u64 + 1;
        Some(self.at)
    }
}

// ---- making one

/// Writes the `n` elements of `items` to the array at `at` bytes from `base`. Panics when there
/// are not `n`.
///
/// # Safety
/// `base + at` is aligned for `T`, and the `n` elements from there lie in one allocation that
/// nothing else reads or writes now.
unsafe fn fill<T: Copy>(base: NonNull<Shape>, at: usize, n: u32, items: impl Iterator<Item = T>) {
    let mut to = 0;
    // SAFETY: `at` is in the allocation, or one past its end when `n` is 0.
    let array = unsafe { base.as_ptr().cast::<u8>().add(at) }.cast::<T>();
    for x in items {
        assert!(to < n as usize);
        // SAFETY: `to < n`, and the caller vouches for `n` aligned elements to write.
        unsafe { array.add(to).write(x) };
        to += 1;
    }
    assert!(to == n as usize);
}

fn count(n: usize) -> u32 {
    u32::try_from(n).expect("a body of under 2^32 elements")
}

impl PackedFunc {
    /// Allocates for `shape` and writes it; None when there is nothing to keep. From here on a drop
    /// frees the memory, also when what fills the arrays panics: it needs the `Shape` alone.
    fn reserve(&mut self, shape: Shape) -> Option<(NonNull<Shape>, Places)> {
        debug_assert!(self.data.is_none());
        let (layout, at) = shape.layout().expect("a body that fits the address space");
        if at.size == INSTS && shape.rets == SmallCls::EMPTY {
            return None;
        }
        // SAFETY: the layout holds at least a `Shape`, so its size is not 0.
        let Some(data) = NonNull::new(unsafe { alloc(layout) }.cast::<Shape>()) else { handle_alloc_error(layout) };
        // SAFETY: `data` is new memory of `layout`: large enough and aligned for a `Shape`.
        unsafe { data.write(shape) };
        self.data = Some(data);
        Some((data, at))
    }
}

impl Func {
    /// This body to keep. One allocation when `aux` is None and no operand is outside its
    /// instruction, none when it is empty too.
    pub fn freeze(&self) -> PackedFunc {
        let cold = (self.aux.is_some() || !self.ops.is_empty()).then(|| Box::new(Cold { aux: self.aux.clone(), ops: self.ops.clone() }));
        self.pack(cold)
    }

    /// `freeze` of a body not needed any more: its side facts move.
    pub fn into_packed(mut self) -> PackedFunc {
        let (aux, mut ops) = (self.aux.take(), std::mem::take(&mut self.ops));
        ops.shrink_to_fit();
        let cold = (aux.is_some() || !ops.is_empty()).then(|| Box::new(Cold { aux, ops }));
        self.pack(cold)
    }

    fn pack(&self, cold: Option<Box<Cold>>) -> PackedFunc {
        let pos = || self.blocks.iter().flat_map(|b| b.pos().iter().chain(std::iter::once(b.term_pos())));
        let mut pos_bytes = 0;
        encode_pos(pos(), &mut |_| pos_bytes += 1);
        let shape = Shape {
            insts: count(self.blocks.n_insts()), blocks: count(self.blocks.len()), params: count(self.params.len()),
            slots: count(self.slots.len()), counts: count(self.blocks.known_counts().len()), vregs: count(self.vregs.len()),
            pos: count(pos_bytes), rets: self.rets,
        };
        let mut packed = PackedFunc {
            data: None, used_features: self.used_features, name: self.name.clone(), digest: self.digest.clone(), cold,
            file: self.file, sret: self.sret, flags: self.flags,
        };
        let Some((data, at)) = packed.reserve(shape) else { return packed };
        // SAFETY: the memory is new and only `packed` has its address. `at` and the lengths come
        // from the one `Shape` the layout was made for, so every array is in bounds and apart from
        // the others; `data` is aligned to `ALIGN` and the arrays follow each other in descending
        // alignment (asserted above), so every one is aligned. `fill` writes all of each or panics.
        unsafe {
            fill(data, INSTS, shape.insts, self.blocks.all_insts().copied());
            fill(data, at.blocks, shape.blocks, self.blocks.tight_blocks());
            fill(data, at.params, shape.params, self.params.iter().copied());
            fill(data, at.slots, shape.slots, self.slots.iter().copied());
            fill(data, at.counts, shape.counts, self.blocks.known_counts().iter().copied());
            fill(data, at.vregs, shape.vregs, self.vregs.iter().copied());
            // zeroed first: the encoder writes through a slice
            data.as_ptr().cast::<u8>().add(at.pos).write_bytes(0, shape.pos as usize);
            let bytes = std::slice::from_raw_parts_mut(data.as_ptr().cast::<u8>().add(at.pos), shape.pos as usize);
            let mut to = bytes.iter_mut();
            encode_pos(pos(), &mut |b| *to.next().unwrap() = b);
            assert!(to.next().is_none());
        }
        packed
    }

    /// Makes this the body `p` was made of, in the arrays it has: no allocation once they are large
    /// enough, side facts and overflowing operands aside.
    pub fn load_from_packed(&mut self, p: &PackedFunc) {
        fn copy<T: Copy>(to: &mut Vec<T>, from: &[T]) {
            to.clear();
            to.extend_from_slice(from);
        }
        let v = p.view();
        let Func { used_features, name, blocks, ops, vregs, slots, params, rets, digest, aux, file, sret, flags } = self;
        blocks.load(v.blocks, v.insts, v.counts, v.positions());
        copy(vregs, v.vregs);
        copy(slots, v.slots);
        copy(params, v.params);
        *ops = p.cold.as_ref().map_or_else(OpPool::default, |c| c.ops.clone());
        *aux = p.cold.as_ref().and_then(|c| c.aux.clone());
        *rets = v.rets;
        name.clone_from(&p.name);
        digest.clone_from(&p.digest);
        (*used_features, *file, *sret, *flags) = (p.used_features, p.file, p.sret, p.flags);
    }
}

// ---- reading

/// The arrays of a [`PackedFunc`].
#[derive(Clone, Copy)]
pub struct RirView<'a> {
    insts: &'a [Inst],
    blocks: &'a [Block],
    pub params: &'a [Param],
    pub slots: &'a [Slot],
    counts: &'a [f32],
    pub vregs: &'a [VRegInfo],
    pos: &'a [u8],
    rets: SmallCls,
}

impl<'a> RirView<'a> {
    /// The block headers: terminators and masks.
    #[inline]
    pub fn blocks(self) -> &'a [Block] {
        self.blocks
    }
    /// The instructions of block `bi`.
    #[inline]
    pub fn insts(self, bi: usize) -> &'a [Inst] {
        &self.insts[self.blocks[bi].range()]
    }
    /// Every instruction, block after block.
    #[inline]
    pub fn all_insts(self) -> &'a [Inst] {
        self.insts
    }
    #[inline]
    pub fn term(self, bi: usize) -> Term {
        self.blocks[bi].term
    }
    /// `InstSlab::count`
    #[inline]
    pub fn count(self, bi: usize) -> f32 {
        assert!(bi < self.blocks.len());
        self.counts.get(bi).copied().unwrap_or(-1.0)
    }
    /// Every source position in order: each block's instructions, then its terminator.
    #[inline]
    pub fn positions(self) -> PosTokens<'a> {
        PosTokens { bytes: self.pos.iter(), last: 0, at: 0, left: 0 }
    }
    /// The source position of instruction `ii` of block `bi`; walks the stream up to it.
    pub fn pos(self, bi: usize, ii: usize) -> u64 {
        let r = self.blocks[bi].range();
        assert!(ii < r.len());
        self.positions().nth(r.start + bi + ii).unwrap()
    }
    /// The source position of block `bi`'s terminator, likewise.
    pub fn term_pos(self, bi: usize) -> u64 {
        self.positions().nth(self.blocks[bi].range().end + bi).unwrap()
    }
}

impl PackedFunc {
    #[inline]
    pub fn view(&self) -> RirView<'_> {
        let Some(data) = self.data else {
            return RirView { insts: &[], blocks: &[], params: &[], slots: &[], counts: &[], vregs: &[], pos: &[], rets: SmallCls::EMPTY };
        };
        // SAFETY: `pack` wrote the `Shape` and every array it names before it returned `self`, at
        // these same places: initialized, aligned, in bounds of the one allocation. Nothing writes
        // to them while `self` lives, and the slices borrow `self`, whose drop frees them.
        unsafe {
            let shape = data.read();
            let at = shape.places().unwrap();
            let base = data.as_ptr().cast::<u8>().cast_const();
            macro_rules! array {
                ($at:expr, $n:expr) => { std::slice::from_raw_parts(base.add($at).cast(), $n as usize) };
            }
            RirView {
                insts: array!(INSTS, shape.insts), blocks: array!(at.blocks, shape.blocks), params: array!(at.params, shape.params),
                slots: array!(at.slots, shape.slots), counts: array!(at.counts, shape.counts), vregs: array!(at.vregs, shape.vregs),
                pos: array!(at.pos, shape.pos), rets: shape.rets,
            }
        }
    }
    /// `Func::aux`
    #[inline]
    pub fn aux(&self) -> &FuncAux {
        const NONE: &FuncAux = &FuncAux::NONE;
        self.cold.as_ref().and_then(|c| c.aux.as_deref()).unwrap_or(NONE)
    }
    /// The operands of the instructions that hold an index. `None`: every
    /// instruction, calls among them, has its operands in itself.
    #[inline]
    pub fn ops(&self) -> Option<&OpPool> {
        self.cold.as_ref().map(|c| &c.ops)
    }
    /// `Func::rets`
    pub fn rets(&self) -> &[Cls] {
        let data = self.data.as_ref().map(|d| {
            // SAFETY: as in `view`; the borrow is of `self`.
            unsafe { &d.as_ref().rets }
        });
        data.map_or(Some(&[][..]), |r| r.get()).unwrap_or(&self.aux().extra_rets)
    }
    /// `Func::sret`
    #[inline]
    pub fn sret(&self) -> Option<VReg> {
        (self.sret != u32::MAX).then_some(VReg(self.sret))
    }
    /// The `FN_*` bits.
    #[inline]
    pub fn flags(&self) -> u16 {
        self.flags
    }
    /// A `Func` of its own.
    pub fn thaw(&self) -> Func {
        let mut f = Func::new(String::new(), 0);
        f.load_from_packed(self);
        f
    }
    /// The address of the arrays, null without any.
    pub fn buffer(&self) -> *const u8 {
        self.data.map_or(std::ptr::null(), |d| d.as_ptr().cast_const().cast())
    }
    /// The bytes of the arrays, and of the operands and side facts kept apart (what the digest,
    /// the name and `lowering` share left out).
    pub fn heap_bytes(&self) -> u64 {
        // SAFETY: as in `view`.
        let arrays = self.data.map_or(0, |d| unsafe { d.read() }.places().unwrap().size as u64);
        arrays + self.cold.as_ref().map_or(0, |c| size_of::<Cold>() as u64 + c.ops.heap_bytes() + c.aux.as_ref().map_or(0, |a| a.bytes()))
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use relax_base::memstat::Counting as Loader;
    use std::alloc::GlobalAlloc;
    use std::cell::Cell;
    use std::sync::Arc;

    /// Counts this thread's allocations. `sum` returns to where it was only when each block is
    /// freed with the size and alignment it was allocated with. The heap underneath is the loader's,
    /// routed by phase.
    struct Counting;

    #[derive(Clone, Copy, Default, Debug, PartialEq)]
    struct Heap {
        allocs: usize,
        deallocs: usize,
        bytes: usize,
        sum: usize,
    }

    std::thread_local! {
        static HEAP: Cell<Heap> = const { Cell::new(Heap { allocs: 0, deallocs: 0, bytes: 0, sum: 0 }) };
    }

    fn sum(l: Layout) -> usize {
        (l.size() << 8 | l.align().trailing_zeros() as usize).wrapping_mul(0x9e37_79b9_7f4a_7c15)
    }

    // SAFETY: every call goes to `Loader` unchanged; the counters are plain cells that allocate nothing.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            let _ = HEAP.try_with(|h| {
                let x = h.get();
                h.set(Heap { allocs: x.allocs + 1, bytes: x.bytes.wrapping_add(l.size()), sum: x.sum.wrapping_add(sum(l)), ..x });
            });
            // SAFETY: the caller's contract.
            unsafe { Loader.alloc(l) }
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            let _ = HEAP.try_with(|h| {
                let x = h.get();
                h.set(Heap { deallocs: x.deallocs + 1, bytes: x.bytes.wrapping_sub(l.size()), sum: x.sum.wrapping_sub(sum(l)), ..x });
            });
            // SAFETY: the caller's contract.
            unsafe { Loader.dealloc(p, l) }
        }
        /// (counted as the new block and the old one's free)
        unsafe fn realloc(&self, p: *mut u8, l: Layout, size: usize) -> *mut u8 {
            let _ = HEAP.try_with(|h| {
                let x = h.get();
                // SAFETY: the caller's contract.
                let new = unsafe { Layout::from_size_align_unchecked(size, l.align()) };
                h.set(Heap { allocs: x.allocs + 1, deallocs: x.deallocs + 1, bytes: x.bytes.wrapping_add(size).wrapping_sub(l.size()), sum: x.sum.wrapping_add(sum(new)).wrapping_sub(sum(l)) });
            });
            // SAFETY: the caller's contract.
            unsafe { Loader.realloc(p, l, size) }
        }
    }

    #[global_allocator]
    static COUNTING: Counting = Counting;

    /// What `f` returns, and what it did to the heap (`bytes` and `sum`: still held).
    fn heap<T>(f: impl FnOnce() -> T) -> (T, Heap) {
        let a = HEAP.with(Cell::get);
        let r = f();
        let b = HEAP.with(Cell::get);
        (r, Heap { allocs: b.allocs - a.allocs, deallocs: b.deallocs - a.deallocs, bytes: b.bytes.wrapping_sub(a.bytes), sum: b.sum.wrapping_sub(a.sum) })
    }

    /// A position whose inline context was lost.
    const LOST: u64 = POS_CTX_LOST << POS_CTX_SHIFT | 3 << 32 | 9;

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ z >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
            (z ^ z >> 31) % n
        }
        fn one_in(&mut self, n: u64) -> bool {
            self.below(n) == 0
        }
    }

    /// A body no pass would take (its vregs and blocks need not exist), with every kind of content.
    fn random(r: &mut Rng) -> Func {
        const CLASSES: [Cls; 6] = [Cls::I, Cls::F32, Cls::F64, Cls::V128, Cls::V256, Cls::V512];
        let mut f = Func::new(if r.one_in(3) { String::new() } else { format!("f{}", r.below(1000)) }, r.below(9) as u32);
        let v = |r: &mut Rng| VReg(r.below(1 << 20) as u32);
        let nv = [0, 1, 9, 70][r.below(4) as usize] + r.below(3);
        for _ in 0..nv {
            let v = f.vreg(CLASSES[r.below(6) as usize]);
            if r.one_in(4) { f.mark(v, [NONNULL, NOALIAS, OWNED][r.below(3) as usize]); }
            if r.one_in(30) { f.add_range(v, 4, 1, 100); }
        }
        for k in 0..nv.min(r.below(6)) { f.params.push(VReg(k as u32).into()); }
        for k in 0..f.params.len() {
            if r.one_in(3) { f.params[k].set_int(Some((8, r.one_in(2)))); }
            if r.one_in(4) { f.set_deref(VReg(k as u32), [0, 24, 70000][r.below(3) as usize]); }
        }
        for _ in 0..r.below(5) {
            let s = f.slot(r.below(300) as u32, 64);
            f.slots[s as usize].set_born(r.one_in(2));
        }
        f.set_rets((0..[0, 1, 2, 7, 8, 12][r.below(6) as usize]).map(|_| CLASSES[r.below(6) as usize]).collect::<Vec<_>>());
        f.set_sret((nv > 0 && r.one_in(4)).then_some(VReg(0)));
        f.set_naked(r.one_in(5));
        f.set_baseline(r.one_in(2));
        f.used_features = r.below(u64::MAX);
        if r.one_in(3) { f.digest = Some(Arc::new(BodyDigest { raw: r.below(u64::MAX) as u128, slots: vec![1, 2], syms: vec![] })); }
        if r.one_in(6) { f.aux_mut().inl.push((r.below(99), 7)); }
        let outside = r.one_in(3);
        let (near, any) = (r.below(1 << 31) << 32, r.one_in(3));
        for _ in 0..r.below(9) {
            let mut at = near | r.below(1 << 32);
            let mut b = BlockBuf::new(Term::Unreachable, at, if r.one_in(4) { r.below(1000) as f32 / 8.0 } else { -1.0 });
            let most = [1, 4, 40][r.below(3) as usize];
            for _ in 0..r.below(most) {
                b.push(match r.below(if outside { 9 } else { 6 }) {
                    0 => Inst::Iconst(v(r), at as i64),
                    1 => Inst::Mov(v(r), v(r)),
                    2 => Inst::Load(Mem::Int(4, false), v(r), v(r), at as i32),
                    3 => Inst::Store(Mem::F64, v(r), -8, v(r)),
                    4 => Inst::ICmpI(Cond::Lt, true, v(r), v(r), 0),
                    5 => f.ops.call(Callee::Fn(at as u32), [v(r)], [v(r)]),
                    6 => f.ops.call(Callee::Fn(3), [v(r); 7], [v(r), v(r)]),
                    7 => Inst::VShuffle(v(r), v(r), v(r), f.ops.new_shuffle([at as u8; 16])),
                    _ => f.ops.cpuid([v(r); 4], v(r), v(r)),
                }, at);
                match r.below(8) {
                    0 => at = 0,
                    1 | 2 => at = near | r.below(1 << 32),
                    3 if any => at = [LOST, u64::MAX, u32::MAX as u64, 5, r.below(u64::MAX)][r.below(5) as usize],
                    _ => {}
                }
            }
            b.term = match r.below(4) {
                0 => Term::Jump(r.below(9) as u32),
                1 => Term::Branch(v(r), 1, 2),
                2 if outside => f.ops.ret([v(r); 6]),
                _ => Term::Ret0,
            };
            b.term_pos = at;
            f.blocks.push(b);
        }
        // room in the arrays, dead instructions and blocks out of order
        if r.one_in(2) && !f.blocks.is_empty() {
            let b = r.below(f.blocks.len() as u64) as usize;
            f.blocks.at_mut(b).extend((0..9).map(|k| Inst::Iconst(VReg(k), 1)), near);
            f.blocks.at_mut(b).truncate(3);
            f.blocks.swap(0, b);
        }
        f
    }

    /// Every field of `f` as `p` gives it, and every array aligned.
    fn check(f: &Func, p: &PackedFunc) {
        fn aligned<T>(s: &[T]) -> bool {
            s.as_ptr() as usize % align_of::<T>() == 0
        }
        let v = p.view();
        assert!(p.buffer() as usize % ALIGN == 0);
        assert!(aligned(v.insts) && aligned(v.blocks) && aligned(v.params) && aligned(v.slots) && aligned(v.counts) && aligned(v.vregs));
        assert_eq!((v.blocks().len(), v.all_insts().len()), (f.blocks.len(), f.blocks.n_insts()));
        let mut positions = v.positions();
        for (bi, b) in f.blocks.iter().enumerate() {
            assert!(b.insts == v.insts(bi) && b.term == v.term(bi) && b.count().to_bits() == v.count(bi).to_bits());
            let (h, was) = (&v.blocks()[bi], &f.blocks[bi]);
            assert_eq!((h.op_mask(), h.flags, h.n_insts()), (was.op_mask(), was.flags, was.n_insts()));
            assert!(b.pos().iter().chain([b.term_pos()]).all(|x| positions.next() == Some(x)));
            if let Some(last) = b.insts.len().checked_sub(1) { assert_eq!(v.pos(bi, last), b.pos().at(last)); }
            assert_eq!(v.term_pos(bi), b.term_pos());
        }
        assert_eq!(positions.next(), None);
        assert!(v.vregs.iter().map(|x| x.bits()).eq(f.vregs.iter().map(|x| x.bits())));
        assert!(v.params.iter().map(|x| x.key()).eq(f.params.iter().map(|x| x.key())));
        assert_eq!((v.slots, p.rets(), p.sret(), p.flags(), p.file), (&f.slots[..], f.rets(), f.sret(), f.flags, f.file));
        assert_eq!((&p.name, &p.digest, p.used_features), (&f.name, &f.digest, f.used_features));
        assert!((0..f.blocks.len()).all(|bi| p.ops().unwrap_or(&OpPool::default()).same_insts(v.insts(bi), f.blocks.insts(bi))));
        assert_eq!(p.aux().inl, f.aux().inl);
    }

    fn same(a: &Func, b: &Func) {
        assert!(a.same_body_mapped(&mut |s| s, b, &mut |s| s));
        assert_eq!((&a.name, &a.digest, a.aux.is_some(), a.rets), (&b.name, &b.digest, b.aux.is_some(), b.rets));
        assert!(a.blocks.iter().zip(&b.blocks).all(|(x, y)| x.op_mask() == y.op_mask()));
        assert!(a.blocks.headers().iter().zip(b.blocks.headers()).all(|(x, y)| x.flags == y.flags));
        b.blocks.verify().unwrap();
    }

    /// Why: every read goes through the views and every reuse through one `Func`, so a wrong
    /// offset, a stale array or a lost position shows as a difference from the body packed.
    #[test]
    fn random_bodies_read_and_load_back_as_they_were() {
        let mut reused = Func::new(String::new(), 1);
        for seed in 0..10_000 {
            let f = random(&mut Rng(seed));
            let ((), h) = heap(|| {
                let p = f.freeze();
                check(&f, &p);
                reused.load_from_packed(&p);
                same(&f, &reused);
                same(&f, &p.thaw());
                same(&f, &f.clone().into_packed().thaw());
                reused = Func::new(String::new(), 0);
            });
            assert_eq!((h.allocs, h.bytes, h.sum), (h.deallocs, 0, 0), "seed {seed}");
        }
        let mut kept = Func::new(String::new(), 0);
        for seed in 0..10_000 {
            let f = random(&mut Rng(seed));
            kept.load_from_packed(&f.freeze());
            same(&f, &kept);
        }
    }

    #[test]
    fn an_empty_body_takes_no_memory() {
        let f = Func::new(String::new(), 3);
        let (p, h) = heap(|| f.freeze());
        check(&f, &p);
        assert!(p.buffer().is_null() && p.heap_bytes() == 0);
        let ((), d) = heap(|| drop(p));
        assert_eq!((h, d), Default::default());
        // a return class alone is something to keep
        let mut f = f;
        f.push_ret(Cls::F64);
        let (p, h) = heap(|| f.freeze());
        check(&f, &p);
        assert_eq!((h.allocs, h.bytes), (1, INSTS));
    }

    /// Each array's length apart: every one starts aligned, ends where the next starts, and the
    /// memory goes back with the layout it came with.
    #[test]
    fn arrays_of_any_length_are_aligned_and_freed_as_allocated() {
        const LENGTHS: [usize; 10] = [0, 1, 2, 3, 5, 7, 17, 63, 64, 65];
        for (a, &n) in LENGTHS.iter().enumerate() {
            for (b, &m) in LENGTHS.iter().enumerate() {
                let mut f = Func::new(String::new(), 0);
                (0..n).for_each(|_| { f.vreg(Cls::F32); });
                f.params = (0..m as u32).map(|k| VReg(k).into()).collect();
                (0..LENGTHS[(a + b) % 10]).for_each(|k| { f.slot(k as u32, 8); });
                for k in 0..LENGTHS[(a + 2 * b) % 10] {
                    f.blocks.push_empty(Term::Jump(k as u32), k as u64, if m % 2 == 0 { -1.0 } else { 2.0 });
                }
                if !f.blocks.is_empty() { f.blocks.at_mut(0).extend((0..m).map(|k| Inst::Iconst(VReg(0), k as i64)), 9); }
                let (p, h) = heap(|| f.freeze());
                check(&f, &p);
                let some = p.data.is_some();
                assert_eq!((h.allocs, h.deallocs, h.bytes as u64), (some as usize, 0, p.heap_bytes()));
                if some {
                    let v = p.view();
                    let size = size_of_val(v.insts) + size_of_val(v.blocks) + size_of_val(v.params) + size_of_val(v.slots)
                        + size_of_val(v.counts) + v.vregs.len() + v.pos.len();
                    assert_eq!(h.bytes, INSTS + size, "no room between the arrays");
                }
                let ((), d) = heap(|| drop(p));
                assert_eq!((d.deallocs, h.bytes.wrapping_add(d.bytes), h.sum.wrapping_add(d.sum)), (h.allocs, 0, 0));
            }
        }
    }

    #[test]
    fn long_runs_and_special_positions_survive() {
        const FILE: u64 = 7 << 32;
        let runs = [(FILE, 300), (0, 256), (FILE | 5, 1), (FILE | 0xffff_ffff, 255), (u32::MAX as u64, 2), (LOST, 1000),
            (u64::MAX, 63), (FILE, 64), (0, 1), (1, 70_000), (FILE | 0x8000_0000, 3), (FILE, 1)];
        let want: Vec<u64> = runs.iter().flat_map(|&(p, n)| std::iter::repeat_n(p, n)).collect();
        let mut bytes = Vec::new();
        encode_pos(want.iter().copied(), &mut |b| bytes.push(b));
        assert!(bytes.len() < 100, "{}", bytes.len());
        let all = PosTokens { bytes: bytes.iter(), last: 0, at: 0, left: 0 };
        assert!(all.clone().eq(want.iter().copied()));
        for k in (0..want.len()).step_by(97) { assert_eq!(all.clone().nth(k), Some(want[k])); }
        assert_eq!(all.clone().nth(want.len()), None);
        let mut f = Func::new(String::new(), 0);
        for chunk in want.chunks(5000) {
            f.block();
            let b = f.blocks.len() - 1;
            f.blocks.at_mut(b).extend(chunk.iter().map(|_| Inst::Iconst(VReg(0), 0)), 0);
            f.blocks.at_mut(b).set_all_pos(chunk.iter().copied());
            f.blocks.set_term_pos(b, chunk[0]);
        }
        let p = f.freeze();
        check(&f, &p);
        same(&f, &p.thaw());
    }

    #[test]
    fn loading_again_allocates_nothing() {
        let mut r = Rng(1);
        let mut bodies: Vec<Func> = Vec::new();
        while bodies.len() < 100 {
            let mut f = random(&mut r);
            if !f.ops.is_empty() { continue; }
            f.aux = None;
            f.rets = SmallCls::EMPTY;
            bodies.push(f);
        }
        let (packed, h) = heap(|| bodies.iter().map(Func::freeze).collect::<Vec<_>>());
        assert_eq!(h.allocs, 1 + packed.iter().filter(|p| p.data.is_some()).count(), "the vector and one each");
        let mut to = Func::new(String::new(), 0);
        packed.iter().for_each(|p| to.load_from_packed(p));
        let ((), h) = heap(|| packed.iter().for_each(|p| to.load_from_packed(p)));
        assert_eq!(h, Heap::default());
    }

    /// Neither a source of elements that panics on the way nor a body dropped as the stack unwinds
    /// leaves anything behind; one of the wrong length is refused.
    #[test]
    fn a_panic_while_packing_frees_the_memory() {
        let unwinds = |f: &dyn Fn()| std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err();
        let shape = Shape { insts: 3, blocks: 0, params: 0, slots: 0, counts: 0, vregs: 5, pos: 2, rets: SmallCls::EMPTY };
        let pack = |n: i64, stop: i64| {
            let mut p = Func::new(String::new(), 0).freeze();
            let (data, _) = p.reserve(shape).unwrap();
            let source = (0..n).map(|k| {
                // (prints nothing, so allocates nothing for a message)
                if k == stop { std::panic::resume_unwind(Box::new(())); }
                Inst::Iconst(VReg(0), k)
            });
            // SAFETY: the memory `reserve` made for three instructions at `INSTS`.
            unsafe { fill(data, INSTS, 3, source) };
        };
        let f = random(&mut Rng(77));
        let (all, h) = heap(|| unwinds(&|| pack(3, 1)) && unwinds(&|| {
            let _p = f.freeze();
            std::panic::resume_unwind(Box::new(()));
        }));
        assert!(all && h.allocs >= 3);
        assert_eq!((h.allocs, h.bytes, h.sum), (h.deallocs, 0, 0));
        pack(3, 9);
        assert!(unwinds(&|| pack(2, 9)) && unwinds(&|| pack(4, 9)));
    }

    #[test]
    fn a_shape_too_large_has_no_layout() {
        let all = Shape { insts: u32::MAX, blocks: u32::MAX, params: u32::MAX, slots: u32::MAX, counts: u32::MAX, vregs: u32::MAX, pos: u32::MAX, rets: SmallCls::EMPTY };
        // 24 + 32 + 8 + 8 + 4 + 1 + 1 bytes each
        let bytes = u32::MAX as u64 * 78 + INSTS as u64;
        assert_eq!(all.layout().map(|l| l.0.size() as u64), (bytes <= isize::MAX as u64).then_some(bytes));
    }
}
