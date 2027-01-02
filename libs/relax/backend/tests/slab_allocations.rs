//! Every allocation an `InstSlab` makes is given back, and its instructions own none.
use relax_backend::rir::{BlockBuf, Inst, InstSlab, Term, VReg};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Counting;

thread_local! {
    /// allocations, frees and live bytes of this thread
    static COUNTS: Cell<(u64, u64, i64)> = const { Cell::new((0, 0, 0)) };
}

fn count(allocs: u64, frees: u64, bytes: i64) {
    let (a, f, b) = COUNTS.get();
    COUNTS.set((a + allocs, f + frees, b + bytes));
}

// SAFETY: every call goes to `System` as it came; the counters (no destructor, no lazy start)
// allocate nothing.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        count(1, 0, l.size() as i64);
        // SAFETY: the caller's contract
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        count(0, 1, -(l.size() as i64));
        // SAFETY: the caller's contract
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

fn edits(blocks: u32) {
    let mut s = InstSlab::default();
    for b in 0..blocks {
        let mut buf = BlockBuf::new(Term::Ret0, 0, if b % 3 == 0 { 1.0 } else { -1.0 });
        for k in 0..b % 17 {
            // files 1 and 2 in one body: positions move to their wide form
            buf.push(Inst::Iconst(VReg(k), 0), (1 + (b as u64 >> 6)) << 32 | k as u64);
        }
        s.push(buf);
    }
    for bi in 0..blocks as usize {
        let mut b = s.at_mut(bi);
        for k in 0..20 { b.insert(0, Inst::Mov(VReg(k), VReg(k)), 0); }
        b.retain(|k, _| k % 3 != 0);
        let (insts, pos) = b.take();
        b.replace(&insts, &pos);
        s.split_block(bi, 5);
    }
    s.verify().unwrap();
    let copy = s.clone();
    s.compact();
    s.reorder((0..blocks as usize).rev());
    s.truncate(blocks as usize / 2);
    s.verify().unwrap();
    drop(copy);
}

#[test]
fn what_a_slab_allocates_it_frees() {
    edits(200);
    let before = COUNTS.get();
    edits(200);
    let after = COUNTS.get();
    assert!(after.0 > before.0);
    assert_eq!(after.0 - before.0, after.1 - before.1, "allocations and frees");
    assert_eq!(after.2, before.2, "live bytes");

    // editing in place allocates nothing
    let mut s = InstSlab::default();
    s.push(BlockBuf::at((0..64).map(|k| Inst::Iconst(VReg(k), 0)).collect(), Term::Ret0, 0));
    let before = COUNTS.get();
    let mut b = s.at_mut(0);
    b.retain(|k, _| k % 2 == 0);
    b.insert(3, Inst::Mov(VReg(1), VReg(2)), 0);
    b.swap(0, 4);
    b.remove(1);
    assert_eq!(COUNTS.get(), before);
}
