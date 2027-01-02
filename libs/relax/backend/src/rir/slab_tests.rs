//! `InstSlab` against a model of one vector per block, and its edges one by one.

use super::*;

/// An instruction no other `k` makes; the kinds cover several `op_mask` bits.
fn inst(k: u32) -> Inst {
    let v = VReg(k);
    match k % 9 {
        0 => Inst::Iconst(v, k as i64),
        1 => Inst::Mov(v, v),
        2 => Inst::SlotAddr(v, k),
        3 => Inst::Load(Mem::Int(1, false), v, v, 0),
        4 => Inst::Store(Mem::Int(8, false), v, 0, v),
        5 => Inst::ICmpI(Cond::Eq, false, v, v, 0),
        6 => Inst::Copy(v, v, k),
        7 => Inst::FBin(FOp::Add, true, v, v, v),
        _ => Inst::CallFn(0, 0, k, [v; 4]),
    }
}

fn insts(r: std::ops::Range<u32>) -> Vec<Inst> {
    r.map(inst).collect()
}

const FILE: u64 = 7 << 32;

/// A slab with one block per entry of `lens`: instructions numbered through, positions `FILE + k`.
fn slab(lens: &[u32]) -> InstSlab {
    let mut s = InstSlab::default();
    let mut k = 0;
    for &n in lens {
        let mut b = BlockBuf::new(Term::Jump(k), FILE + k as u64, -1.0);
        for _ in 0..n {
            b.push(inst(k), FILE + k as u64);
            k += 1;
        }
        s.push(b);
    }
    s.verify().unwrap();
    s
}

fn numbers(s: &InstSlab, bi: usize) -> Vec<u32> {
    let n: Vec<u32> = s.insts(bi).iter().map(|i| {
        let d = std::cell::Cell::new(None);
        i.for_uses_defs(&OpPool::default(), |v| d.set(Some(v.0)), |v| d.set(Some(v.0)));
        d.get().unwrap_or_else(|| match i { Inst::CallFn(_, _, k, _) => *k, _ => unreachable!() })
    }).collect();
    assert_eq!(s.pos(bi).iter().map(|p| if p == 0 { u64::MAX } else { p - FILE }).collect::<Vec<_>>(), n.iter().map(|&k| k as u64).collect::<Vec<_>>(), "positions of b{bi}");
    n
}

#[test]
fn an_empty_slab_and_empty_blocks() {
    let mut s = InstSlab::default();
    s.compact();
    s.verify().unwrap();
    assert!(s.is_empty() && s.first().is_none() && s.last().is_none() && s.iter().next().is_none());
    assert_eq!((s.heap_bytes(), s.op_mask(), s.n_insts()), (0, 0, 0));
    for _ in 0..3 {
        s.push_empty(Term::Unreachable, 0, -1.0);
    }
    let new = s.split_block(1, 0);
    assert_eq!((new, s.len()), (3, 4));
    s.append(0, 1);
    s.append_copy(0, 2);
    s.at_mut(0).retain(|_, _| unreachable!());
    s.at_mut(0).remove_range(..);
    s.at_mut(0).splice(0..0, [], 1);
    assert_eq!(s.at_mut(0).pop(), None);
    assert_eq!(s.at_mut(0).take(), (vec![], vec![]));
    s.compact();
    s.verify().unwrap();
    assert_eq!(s.n_insts(), 0);
    s.truncate(0);
    s.verify().unwrap();
}

#[test]
fn insert_remove_and_splice_at_every_place() {
    for at in 0..=5usize {
        for tail in [false, true] {
            let mut s = slab(if tail { &[2, 5] } else { &[2, 5, 3] });
            let old = numbers(&s, 1);
            s.at_mut(1).insert(at, inst(99), FILE + 99);
            let mut want = old.clone();
            want.insert(at, 99);
            assert_eq!(numbers(&s, 1), want);
            s.verify().unwrap();
            assert_eq!(s.at_mut(1).remove(at), inst(99));
            assert_eq!(numbers(&s, 1), old);
            for to in at..=5 {
                for n in 0..4u32 {
                    let mut g = s.clone();
                    let new: Vec<u32> = (100..100 + n).collect();
                    let pos: Vec<u64> = new.iter().map(|&k| FILE + k as u64).collect();
                    g.at_mut(1).splice_with(at..to, &insts(100..100 + n), &pos);
                    let mut want = old.clone();
                    want.splice(at..to, new);
                    assert_eq!(numbers(&g, 1), want, "{at}..{to} by {n}");
                    assert_eq!((numbers(&g, 0), g.len()), (vec![0, 1], s.len()));
                    g.verify().unwrap();
                }
            }
        }
    }
}

#[test]
fn retain_move_and_insert_after() {
    for keep in [|_| true, |_| false, |k: usize| k % 2 == 0] {
        let mut s = slab(&[1, 7, 1]);
        s.at_mut(1).retain(|k, _| keep(k));
        assert_eq!(numbers(&s, 1), (0..7).filter(|&k| keep(k)).map(|k| k as u32 + 1).collect::<Vec<_>>());
        s.verify().unwrap();
    }
    for from in 0..5 {
        for to in 0..5 {
            let mut s = slab(&[5, 1]);
            s.at_mut(0).move_inst(from, to);
            let mut want: Vec<u32> = (0..5).collect();
            let i = want.remove(from);
            want.insert(to, i);
            assert_eq!(numbers(&s, 0), want);
        }
    }
    let mut s = slab(&[4, 1]);
    s.at_mut(0).insert_after([(3, inst(50)), (1, inst(51)), (1, inst(52)), (0, inst(53))].into_iter());
    let want = [inst(0), inst(53), inst(1), inst(52), inst(51), inst(2), inst(3), inst(50)];
    assert_eq!(s.insts(0), want);
    assert_eq!(s.pos(0), [0, 0, 1, 1, 1, 2, 3, 3].map(|p| p + FILE));
    s.verify().unwrap();
}

#[test]
fn splitting_moves_nothing() {
    for at in 0..=4 {
        let mut s = slab(&[1, 4, 2]);
        s.set_count(1, 5.0);
        let place = s.insts(1).as_ptr();
        let new = s.split_block(1, at);
        assert_eq!(new, 3);
        assert_eq!((numbers(&s, 1), numbers(&s, 3)), ((1..1 + at as u32).collect(), (1 + at as u32..5).collect()));
        assert_eq!((s.insts(1).as_ptr(), s.insts(3).as_ptr()), (place, place.wrapping_add(at)));
        assert_eq!((s[3].term, s.term_pos(3), s.count(3)), (Term::Jump(1), FILE + 1, 5.0));
        s.verify().unwrap();
        // the halves grow apart, then join again
        s.at_mut(1).push(inst(60), FILE + 60);
        s.at_mut(3).push(inst(61), FILE + 61);
        s.append(1, 3);
        let mut want: Vec<u32> = (1..1 + at as u32).collect();
        want.push(60);
        want.extend(1 + at as u32..5);
        want.push(61);
        assert_eq!(numbers(&s, 1), want);
        s.verify().unwrap();
    }
    let mut s = slab(&[10_000]);
    let place = s.insts(0).as_ptr();
    for _ in 0..10_000 {
        let last = s.len() - 1;
        s.split_block(last, 1);
    }
    assert_eq!((s.len(), s.n_insts(), s.insts(0).as_ptr()), (10_001, 10_000, place));
    assert!((0..10_000).all(|b| s.insts(b) == [inst(b as u32)]));
    s.verify().unwrap();
    // adjacent blocks join without a copy either
    for b in (1..=10_000).rev() {
        s.append(b - 1, b);
    }
    assert_eq!((s.insts(0).as_ptr(), numbers(&s, 0)), (place, (0..10_000).collect()));
    s.verify().unwrap();
}

#[test]
fn growth_away_from_the_end_moves_and_compacts() {
    let mut s = slab(&[4, 4]);
    s.at_mut(0).push(inst(20), FILE + 20);
    assert_eq!((s.dead, s.blocks[0].start), (4, 8));
    s.verify().unwrap();
    // two blocks that grow in turns: linear space, and compactions drop the rest
    let mut s = slab(&[1, 1, 0]);
    for k in 2..4000 {
        s.at_mut(k as usize % 3).push(inst(k), FILE + k as u64);
        assert!(s.dead as usize <= s.insts.len() / 2);
        assert!(s.insts.len() <= 8 * s.n_insts());
    }
    s.verify().unwrap();
    let before: Vec<_> = (0..3).map(|b| numbers(&s, b)).collect();
    s.compact();
    s.verify().unwrap();
    assert_eq!((s.dead, s.insts.len(), s.insts.capacity(), s.blocks.capacity()), (0, 4000, 4000, 3));
    each_pos!(&mut s.pos, |inst, _t, _e| inst.reserve_exact(100));
    s.compact();
    assert_eq!(each_pos!(&s.pos, |inst, term, _e| (inst.capacity(), term.capacity())), (4000, 3), "no slack beside a compact array either");
    assert_eq!((0..3).map(|b| numbers(&s, b)).collect::<Vec<_>>(), before);
    let place = s.insts.as_ptr();
    s.compact();
    assert_eq!(s.insts.as_ptr(), place, "a compact slab stays where it is");
}

#[test]
fn op_masks() {
    let mut s = slab(&[9]);
    let all = s[0].op_mask();
    assert_eq!(all, (0..9).fold(0, |m, k| m | op_mask_of(&inst(k))));
    s.at_mut(0).truncate(1);
    assert_eq!(s[0].op_mask(), all, "a removal keeps the mask");
    s.at_mut(0).refresh_op_mask();
    assert_eq!(s[0].op_mask(), 0);
    *s.inst_mut(0, 0) = inst(8);
    assert!(s[0].may_have(op::CALL));
    s.insts_mut(0)[0] = inst(6);
    assert!(s[0].may_have(op::COPY));
    let mut t = slab(&[1, 3]);
    t.blocks[1].op_mask = 0;
    t.insts_range_mut(1, 1..=1)[0] = inst(7);
    assert_eq!((t[0].op_mask(), t[1].op_mask()), (0, op_mask_of(&inst(7))), "only the range is read");
    s.for_each_inst_mut(|i| *i = inst(5));
    assert!(s[0].may_have(op::CMP_ZERO) && s[0].may_have(op::CMP) && !s[0].may_have(op::LOAD));
    s.compact();
    assert_eq!(s[0].op_mask(), op::CMP | op::CMP_ZERO);
    assert_eq!(s.insts_with(op::CMP).count(), 1);
    assert_eq!(s.insts_with(op::CALL | op::MOV).count(), 0);
    // `verify` finds a mask that misses an instruction
    s.blocks[0].op_mask = 0;
    assert!(s.verify().unwrap_err().contains("op mask"));
}

#[test]
fn verify_finds_broken_ranges() {
    let broken: [fn(&mut InstSlab); 6] = [
        |s| s.blocks[1].start -= 1,
        |s| s.blocks[1].cap += 1,
        |s| s.blocks[0].len += 1,
        |s| s.dead += 1,
        |s| s.pos.push_inst(1),
        |s| s.pos.push_term(1),
    ];
    for f in broken {
        let mut s = slab(&[2, 3]);
        f(&mut s);
        assert!(s.verify().is_err());
    }
}

/// Every kind of position comes back as it went in, whatever came first, and only positions of a
/// second high half (or without room beside the "none" mark) make the wide form.
#[test]
fn positions_round_trip() {
    let lost = POS_CTX_LOST << POS_CTX_SHIFT;
    let odd = [0, 1, FILE, FILE + 5, FILE | 0xffff_fffe, FILE | 0xffff_ffff, u32::MAX as u64, 1 << 32, lost, lost | FILE | 3, u64::MAX, u64::MAX - 1, (u32::MAX as u64) << 32];
    let is_wide = |s: &InstSlab| matches!(s.pos, PosBuf::Wide { .. });
    for a in odd {
        for b in odd {
            for c in odd {
                let mut s = InstSlab::default();
                s.push_empty(Term::Unreachable, a, -1.0);
                s.at_mut(0).push(inst(0), b);
                s.at_mut(0).push(inst(1), c);
                assert_eq!((s.term_pos(0), s.pos(0)), (a, s.pos(0)));
                assert_eq!(s.pos(0), [b, c]);
                s.at_mut(0).set_pos(0, a);
                s.set_term_pos(0, c);
                assert_eq!(s.pos(0), [a, c]);
                assert_eq!(s.term_pos(0), c);
                let mut his: Vec<u64> = [a, b, c].iter().filter(|&&p| p != 0).map(|p| p >> 32).collect();
                his.dedup();
                let fits = his.len() <= 1 && [a, b, c].iter().all(|&p| p as u32 != NO_POS && (p >> 32) as u32 != NO_POS);
                assert_eq!(is_wide(&s), !fits, "{a:#x} {b:#x} {c:#x}");
                s.verify().unwrap();
                s.clear_pos();
                assert_eq!((s.pos(0).to_vec(), s.term_pos(0), is_wide(&s)), (vec![0, 0], 0, false));
            }
        }
    }
    let mut s = slab(&[2, 2]);
    s.at_mut(1).splice(1..1, insts(4..6), lost);
    assert!(is_wide(&s));
    assert_eq!((s.pos(0).to_vec(), s.pos(1).to_vec()), (vec![FILE, FILE + 1], vec![FILE + 2, lost, lost, FILE + 3]));
    assert_eq!((s.pos(1).first(), s.pos(1).last(), s.pos(1).get(4)), (Some(FILE + 2), Some(FILE + 3), None));
}

#[test]
fn counts_are_kept_only_when_known() {
    let mut s = slab(&[1, 1]);
    s.set_count(1, -1.0);
    assert!(s.counts.is_empty());
    s.set_count(1, 0.0);
    s.push_empty(Term::Ret0, 0, 3.0);
    s.push_empty(Term::Ret0, 0, -1.0);
    s.swap(0, 2);
    assert_eq!((0..4).map(|b| s.count(b)).collect::<Vec<_>>(), [3.0, 0.0, -1.0, -1.0]);
    s.reorder([3, 0]);
    assert_eq!((s.len(), s.count(0), s.count(1)), (2, -1.0, 3.0));
    s.verify().unwrap();
}

#[test]
#[should_panic(expected = "block 0 kept twice")]
fn reorder_keeps_no_block_twice() {
    // the dropped block's room covers a second block 0
    let mut s = slab(&[2, 10]);
    s.reorder([0, 0]);
}

/// Claims `claim` items and gives those of `items`.
struct Claims<I>(I, usize);

impl<I: Iterator> Iterator for Claims<I> {
    type Item = I::Item;
    fn next(&mut self) -> Option<I::Item> {
        self.0.next()
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.1, Some(self.1))
    }
}

impl<I: Iterator> ExactSizeIterator for Claims<I> {}

/// A refused edit panics and leaves a sound slab: no reserved room and no removed instruction
/// shows up in a block.
#[test]
fn a_refused_edit_leaves_a_sound_slab() {
    let edits: [(&str, fn(&mut InstSlab), &[u32]); 8] = [
        ("reorder: block 3 out of range", |s| s.reorder([0, 3]), &[0, 1, 2]),
        ("reorder: block 1 kept twice", |s| s.reorder([1, 0, 1]), &[0, 1, 2]),
        ("range bound overflow", |s| s.at_mut(0).remove_range(0..=usize::MAX), &[0, 1, 2]),
        ("over 4 G instructions", |s| s.at_mut(0).splice(0..0, Claims([].into_iter(), usize::MAX), 0), &[0, 1, 2]),
        ("over 4 G instructions", |s| s.at_mut(2).splice(0..0, Claims([].into_iter(), u32::MAX as usize), 0), &[0, 1, 2]),
        ("splice iterator fell short", |s| s.at_mut(0).splice(1..2, Claims([inst(8)].into_iter(), 3), FILE), &[0]),
        ("insert_after iterator fell short", |s| s.at_mut(0).insert_after(Claims([(1, inst(8))].into_iter(), 3)), &[0, 1]),
        ("k < from", |s| s.at_mut(0).insert_after([(0, inst(8)), (1, inst(8))].into_iter()), &[0]),
    ];
    for (why, edit, left) in edits {
        for spare in [false, true] {
            let mut s = slab(&[3, 2, 1]);
            if spare {
                // room that holds removed instructions of kinds no mask names any more
                let (i, p) = s.at_mut(0).take();
                s.at_mut(0).extend_with(&insts(0..9), &[FILE; 9]);
                s.at_mut(0).replace(&i, &p);
            }
            let e = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| edit(&mut s))).unwrap_err();
            let e = e.downcast_ref::<String>().cloned().unwrap_or_else(|| e.downcast_ref::<&str>().unwrap().to_string());
            assert!(e.contains(why), "{e}, not {why}");
            s.verify().unwrap_or_else(|e| panic!("{why}: {e}"));
            assert_eq!((numbers(&s, 0), numbers(&s, 1), numbers(&s, 2)), (left.to_vec(), vec![3, 4], vec![5]), "{why}");
        }
    }
}

#[test]
#[cfg(target_pointer_width = "64")]
fn truncate_past_32_bits_keeps_all() {
    let mut s = slab(&[3]);
    s.at_mut(0).truncate(1usize << 32);
    assert_eq!(numbers(&s, 0), [0, 1, 2]);
}

/// What `InstSlab` stands for.
#[derive(Clone, Default)]
struct Model(Vec<BlockBuf>);

impl Model {
    fn check(&self, s: &InstSlab, what: &str) {
        s.verify().unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(s.len(), self.0.len(), "{what}");
        for (bi, (b, m)) in s.iter().zip(&self.0).enumerate() {
            let same = b.insts == m.insts && b.pos().iter().eq(m.pos.iter().copied()) && b.term == m.term && b.term_pos() == m.term_pos && b.count().to_bits() == m.count.to_bits();
            assert!(same, "{what}: b{bi} is {:?}, not {m:?}", b.to_buf());
        }
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = (self.0 ^ self.0 >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ z >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ z >> 31
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn range(&mut self, len: usize) -> (usize, usize) {
        let (a, b) = (self.below(len + 1), self.below(len + 1));
        (a.min(b), a.max(b))
    }
    fn inst(&mut self) -> Inst {
        inst(self.below(1000) as u32)
    }
    /// Mostly one file's; `wide`: now and then any.
    fn pos(&mut self, wide: bool) -> u64 {
        match self.below(if wide { 40 } else { 38 }) {
            0..4 => 0,
            38 => self.next(),
            39 => [u64::MAX, FILE | 0xffff_ffff, POS_CTX_LOST << POS_CTX_SHIFT][self.below(3)],
            _ => FILE + self.below(500) as u64,
        }
    }
    fn count(&mut self) -> f32 {
        if self.below(3) == 0 { self.below(5) as f32 } else { -1.0 }
    }
}

fn step(r: &mut Rng, wide: bool, s: &mut InstSlab, m: &mut Model) -> &'static str {
    if m.0.is_empty() || m.0.len() < 12 && r.below(12) == 0 {
        let mut b = BlockBuf::new(Term::Jump(r.below(9) as u32), r.pos(wide), r.count());
        for _ in 0..r.below(6) {
            b.push(r.inst(), r.pos(wide));
        }
        s.push(b.clone());
        m.0.push(b);
        return "push block";
    }
    let n_blocks = m.0.len();
    let bi = r.below(n_blocks);
    let len = m.0[bi].insts.len();
    let b = &mut m.0[bi];
    match r.below(27) {
        0..5 => {
            let (i, p) = (r.inst(), r.pos(wide));
            s.at_mut(bi).push(i, p);
            b.push(i, p);
            "push"
        }
        5 | 6 => {
            let (k, i, p) = (r.below(len + 1), r.inst(), r.pos(wide));
            s.at_mut(bi).insert(k, i, p);
            b.insts.insert(k, i);
            b.pos.insert(k, p);
            "insert"
        }
        7 if len > 0 => {
            let k = r.below(len);
            assert_eq!(s.at_mut(bi).remove(k), b.insts.remove(k));
            b.pos.remove(k);
            "remove"
        }
        8 if len > 0 => {
            let (k, i) = (r.below(len), r.inst());
            match r.below(3) {
                0 => s.at_mut(bi).set(k, i),
                1 => *s.inst_mut(bi, k) = i,
                _ => s.insts_mut(bi)[k] = i,
            }
            b.insts[k] = i;
            "set"
        }
        9 => {
            let bits = r.next();
            s.at_mut(bi).retain(|k, _| bits >> (k % 64) & 1 != 0);
            let mut k = 0..;
            b.insts.retain(|_| bits >> (k.next().unwrap() % 64) & 1 != 0);
            let mut k = 0..;
            b.pos.retain(|_| bits >> (k.next().unwrap() % 64) & 1 != 0);
            "retain"
        }
        10 | 11 => {
            let (from, to) = r.range(len);
            let new: Vec<Inst> = (0..r.below(6)).map(|_| r.inst()).collect();
            let p = r.pos(wide);
            s.at_mut(bi).splice(from..to, new.iter().copied(), p);
            b.pos.splice(from..to, new.iter().map(|_| p));
            b.insts.splice(from..to, new);
            "splice"
        }
        12 => {
            let (from, to) = r.range(len);
            let new: Vec<Inst> = (0..r.below(6)).map(|_| r.inst()).collect();
            let pos: Vec<u64> = new.iter().map(|_| r.pos(wide)).collect();
            s.at_mut(bi).splice_with(from..to, &new, &pos);
            b.insts.splice(from..to, new);
            b.pos.splice(from..to, pos);
            "splice_with"
        }
        13 if len > 0 => {
            let (x, y) = (r.below(len), r.below(len));
            s.at_mut(bi).swap(x, y);
            b.insts.swap(x, y);
            b.pos.swap(x, y);
            "swap"
        }
        14 if len > 0 => {
            let (from, to) = (r.below(len), r.below(len));
            s.at_mut(bi).move_inst(from, to);
            let (i, p) = (b.insts.remove(from), b.pos.remove(from));
            b.insts.insert(to, i);
            b.pos.insert(to, p);
            "move_inst"
        }
        15 if n_blocks < 12 => {
            let k = r.below(len + 1);
            assert_eq!(s.split_block(bi, k), n_blocks);
            let tail = BlockBuf { insts: b.insts.split_off(k), pos: b.pos.split_off(k), ..b.clone() };
            m.0.push(tail);
            "split_block"
        }
        16 => {
            let n = r.below(len + 1);
            s.at_mut(bi).truncate(n);
            b.insts.truncate(n);
            b.pos.truncate(n);
            "truncate"
        }
        17 => {
            s.compact();
            assert_eq!((s.dead, s.insts.len()), (0, m.0.iter().map(|b| b.insts.len()).sum()));
            "compact"
        }
        18 => {
            let t = std::mem::take(s);
            *s = t.clone();
            m.check(&t, "the original of a clone");
            "clone"
        }
        19 => {
            let (t, p) = (Term::Ret1(VReg(r.below(99) as u32)), r.pos(wide));
            s[bi].term = t;
            s.set_term_pos(bi, p);
            (b.term, b.term_pos) = (t, p);
            "set term and position"
        }
        20 => {
            let c = r.count();
            s.set_count(bi, c);
            b.count = c;
            "set_count"
        }
        21 => {
            let o = r.below(n_blocks);
            if o == bi {
                s.append_copy(bi, bi);
                let (i, p) = (b.insts.clone(), b.pos.clone());
                b.insts.extend(i);
                b.pos.extend(p);
                b.insts.truncate(40);
                b.pos.truncate(40);
                s.at_mut(bi).truncate(40);
                return "append_copy to itself";
            }
            s.append(bi, o);
            let from = &mut m.0[o];
            let (i, p) = (std::mem::take(&mut from.insts), std::mem::take(&mut from.pos));
            m.0[bi].insts.extend(i);
            m.0[bi].pos.extend(p);
            "append"
        }
        22 => {
            let o = r.below(n_blocks);
            s.swap(bi, o);
            m.0.swap(bi, o);
            "swap blocks"
        }
        23 if len > 0 => {
            let mut new: Vec<(usize, Inst)> = (0..r.below(5)).map(|_| (r.below(len), r.inst())).collect();
            new.sort_by_key(|x| std::cmp::Reverse(x.0));
            s.at_mut(bi).insert_after(new.iter().copied());
            for (k, i) in new {
                b.insts.insert(k + 1, i);
                b.pos.insert(k + 1, b.pos[k]);
            }
            "insert_after"
        }
        24 if len > 0 => {
            let (k, p) = (r.below(len), r.pos(wide));
            s.at_mut(bi).set_pos(k, p);
            b.pos[k] = p;
            "set_pos"
        }
        25 if r.below(4) == 0 => {
            let mut order: Vec<usize> = (0..m.0.len()).collect();
            for k in (1..order.len()).rev() {
                order.swap(k, r.below(k + 1));
            }
            order.truncate(1 + r.below(order.len()));
            s.reorder(order.iter().copied());
            m.0 = order.iter().map(|&k| m.0[k].clone()).collect();
            "reorder"
        }
        26 => {
            let (i, p) = s.at_mut(bi).take();
            assert_eq!((&i, &p), (&b.insts, &b.pos));
            s.at_mut(bi).replace(&i, &p);
            "take and replace"
        }
        _ => {
            if r.below(8) == 0 {
                let n = 1 + r.below(m.0.len());
                s.truncate(n);
                m.0.truncate(n);
            }
            "truncate blocks"
        }
    }
}

/// Random edits leave the slab equal to the model, its invariants intact, after every one.
#[test]
fn random_edits_match_the_model() {
    let (seeds, steps) = if cfg!(miri) { (12, 100) } else { (10_000, 100) };
    for seed in 0..seeds {
        let mut r = Rng(seed);
        let (mut s, mut m) = (InstSlab::default(), Model::default());
        let wide = seed % 2 == 0;
        for n in 0..steps + r.below(100) {
            let what = step(&mut r, wide, &mut s, &mut m);
            m.check(&s, &format!("seed {seed}, step {n}, {what}"));
        }
    }
}
