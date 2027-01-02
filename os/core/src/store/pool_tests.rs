use super::tests::{snapshot, Cut, Disk};
use super::*;
use crate::pool_wire::{Digest32, FileId16, GenTuple};
use core::cell::RefCell;

const KEY: &[u8] = b"/cache/code/selector.bin";
const BLOCKS: u64 = 64;
const WORKSPACE: usize = workspace_len(BLOCKS);

fn root(generation: u64, id: u8) -> GenTuple {
    GenTuple { generation, index_id: FileId16([id; 16]), root_len: 1, root_sha256: Digest32([id; 32]) }
}

fn first() -> SelectorV2 {
    SelectorV2::new(root(1, 1), None).unwrap()
}

fn io(disk: &Disk) -> (usize, usize) {
    (disk.writes, disk.flushes)
}

#[test]
fn compare_exact_bytes_and_mounted_source_before_writing() {
    let mut ws = [0; WORKSPACE];
    let mut s = Store::format(Disk::new(BLOCKS as usize), &mut ws).unwrap();
    s.enable_index();
    let a = first();
    let b = a.advance(root(2, 2)).unwrap();
    let source = SourceFence::default();
    let before = io(&s.dev);
    assert_eq!(s.compare_put_selector(KEY, Some(&[]), None, &a.encode().unwrap()),
        Ok(PublishOutcome::Unchanged { observed: None }));
    assert!(matches!(s.compare_publish_selector(KEY, None, &source, &b), Err(PoolError::Wire(_))));
    assert_eq!(io(&s.dev), before);
    assert_eq!(s.compare_publish_selector(KEY, None, &source, &a), Ok(PublishOutcome::Committed { generation: 1 }));
    assert_eq!(s.source_generation(), source.sequence);

    let expected = a.encode().unwrap();
    let next = b.encode().unwrap();
    let unchanged = Ok(PublishOutcome::Unchanged { observed: Some(a) });
    let before = io(&s.dev);
    assert_eq!(s.compare_publish_selector(KEY, Some(&a), &source, &a), unchanged);
    assert_eq!(s.compare_publish_selector(KEY, None, &source, &b), unchanged);
    let mut wrong = expected;
    wrong[SELECTOR_LEN - 1] ^= 1;
    assert_eq!(s.compare_put_selector(KEY, Some(&wrong), None, &next), unchanged);
    assert_eq!(s.compare_put_selector(KEY, Some(&expected[..SELECTOR_LEN - 1]), None, &next), unchanged);
    let reused = SelectorV2::new(root(2, 1), None).unwrap();
    assert!(matches!(s.compare_publish_selector(KEY, Some(&a), &source, &reused), Err(PoolError::Wire(_))));
    assert!(matches!(s.compare_put_selector(KEY, Some(&expected), None, &wrong),
        Err(PoolError::Wire(WireError::BadChecksum { .. }))));
    assert_eq!(io(&s.dev), before);

    s.stage_put_kv(b"/overlay/edit", b"edited").unwrap();
    let before = io(&s.dev);
    assert_eq!(s.compare_publish_selector(KEY, Some(&a), &source, &b), Err(PoolError::Io));
    assert!(s.in_transaction());
    assert_eq!(io(&s.dev), before);
    s.commit().unwrap();
    s.delete_kv(b"/overlay/edit").unwrap();
    let before = io(&s.dev);
    assert_eq!(s.compare_publish_selector(KEY, Some(&a), &source, &b), unchanged);
    assert_eq!(io(&s.dev), before);
    assert_eq!(s.compare_put_selector(KEY, Some(&expected), None, &next), Ok(PublishOutcome::Committed { generation: 2 }));
    let before = io(&s.dev);
    assert_eq!(s.compare_put_selector(KEY, Some(&next), None, &expected),
        Err(PoolError::Wire(WireError::Stale { current: 2, proposed: 1 })));
    assert_eq!(io(&s.dev), before);
}

#[test]
fn damaged_selector_is_never_cold() {
    let mut ws = [0; WORKSPACE];
    let mut s = Store::format(Disk::new(BLOCKS as usize), &mut ws).unwrap();
    let mut bad = first().encode().unwrap();
    bad[SELECTOR_LEN - 1] ^= 1;
    for bytes in [&[][..], &bad, &[0; SELECTOR_LEN + 1]] {
        s.put_kv(KEY, bytes).unwrap();
        let before = io(&s.dev);
        assert!(matches!(s.compare_publish_selector(KEY, None, &SourceFence::default(), &first()), Err(PoolError::Wire(_))));
        assert_eq!(io(&s.dev), before);
    }
}

#[test]
fn competing_publishers_observe_the_winner_in_either_lock_order() {
    let mut ws = [0; WORKSPACE];
    let a = first();
    let b = a.advance(root(2, 2)).unwrap();
    let c = a.advance(root(2, 3)).unwrap();
    let source = SourceFence::default();
    for (winner, loser) in [(b, c), (c, b)] {
        let mut s = Store::format(Disk::new(BLOCKS as usize), &mut ws).unwrap();
        s.compare_publish_selector(KEY, None, &source, &a).unwrap();
        assert_eq!(s.compare_publish_selector(KEY, Some(&a), &source, &winner),
            Ok(PublishOutcome::Committed { generation: 2 }));
        let before = io(&s.dev);
        assert_eq!(s.compare_publish_selector(KEY, Some(&a), &source, &loser),
            Ok(PublishOutcome::Unchanged { observed: Some(winner) }));
        assert_eq!(io(&s.dev), before);
    }
}

enum Step<'a> {
    Stage(&'a [u8], &'a [u8]),
    Publish(Option<SelectorV2>, SelectorV2),
    Retire(&'a [u8]),
}

impl Step<'_> {
    fn apply(&self, s: &mut Store<'_, &mut Disk>, cut: bool, uncertain: bool) {
        let result = if cut { Err(HalError::Io) } else { Ok(()) };
        match self {
            Self::Stage(key, bytes) => {
                assert!(s.stat_kv(key).unwrap().is_none());
                assert_eq!(s.put_kv(key, bytes), result);
            }
            Self::Publish(expected, next) => {
                let outcome = if uncertain { Ok(PublishOutcome::Unknown) }
                    else if cut { Err(PoolError::Io) }
                    else { Ok(PublishOutcome::Committed { generation: next.current.generation }) };
                assert_eq!(s.compare_publish_selector(KEY, expected.as_ref(), &SourceFence::default(), next), outcome);
            }
            Self::Retire(key) => assert_eq!(s.delete_kv(key), result),
        }
        assert!(!s.in_transaction());
        assert_eq!(s.uncertain.is_some(), uncertain);
    }
}

/// Measure the actual operation, including every copied directory block. Replay each
/// boundary from the same mounted image and compare the entire recovered KV/extent set.
fn cut_every_io(disk: &mut Disk, step: Step<'_>) {
    let mut ws = [0; WORKSPACE];
    let base = disk.clone();
    let mut s = Store::mount(&mut *disk, &mut ws).unwrap();
    let old = (s.sb, s.free_blocks(), snapshot(&mut s));
    step.apply(&mut s, false, false);
    let new = (s.sb, s.free_blocks(), snapshot(&mut s));
    let writes = s.dev.writes - base.writes;
    let flushes = s.dev.flushes - base.flushes;
    assert_eq!(flushes, 2);
    assert!(writes >= 3);
    for (flush, count) in [(false, writes), (true, flushes)] {
        for index in 0..count {
            for cut in [Cut::Before, Cut::Torn, Cut::After] {
                if flush && cut == Cut::Torn { continue; }
                let mut fault = base.clone();
                fault.cut = cut;
                if flush { fault.cut_after_flush = Some(index); } else { fault.writes_until_cut = Some(index); }
                let mut s = Store::mount(&mut fault, &mut ws).unwrap();
                // Only the last write (the superblock) and the last flush can select new.
                let uncertain = index + 1 == count;
                step.apply(&mut s, true, uncertain);
                s.dev.power_on();
                assert_eq!((s.sb, s.free_blocks(), snapshot(&mut s)), old);
                if uncertain {
                    let before = io(s.dev);
                    assert_eq!(s.put_kv(b"/cache/other", b"x"), Err(HalError::Io));
                    assert_eq!(s.delete_kv(KEY), Err(HalError::Io));
                    assert_eq!(s.compare_publish_selector(KEY, None, &SourceFence::default(), &first()),
                        Ok(PublishOutcome::Unknown));
                    assert_eq!(io(s.dev), before);
                }
                let mut recovered = Store::mount(&mut fault, &mut ws).unwrap();
                let actual = (recovered.sb, recovered.free_blocks(), snapshot(&mut recovered));
                if !uncertain || cut == Cut::Before {
                    assert_eq!(actual, old);
                } else if cut == Cut::After {
                    assert_eq!(actual, new);
                } else {
                    assert!(actual == old || actual == new);
                }
            }
        }
    }
}

#[test]
fn every_pack_root_selector_and_retirement_write_and_flush() {
    let mut disk = Disk::new(BLOCKS as usize);
    let mut ws = [0; WORKSPACE];
    Store::format(&mut disk, &mut ws).unwrap();
    let a = first();
    let b = a.advance(root(2, 2)).unwrap();
    let c = b.advance(root(3, 3)).unwrap();
    cut_every_io(&mut disk, Step::Stage(b"/cache/pack1", &[1; B + 3]));
    cut_every_io(&mut disk, Step::Stage(b"/cache/index1", &[1]));
    cut_every_io(&mut disk, Step::Publish(None, a));
    // Push the selector below the directory head to exercise a multi-block rewrite.
    let mut s = Store::mount(&mut disk, &mut ws).unwrap();
    for i in 0..KV_TABLE.per_block {
        s.stage_put_kv(&[b"/cache/fill", &[i as u8][..]].concat(), b"").unwrap();
    }
    s.commit().unwrap();
    cut_every_io(&mut disk, Step::Stage(b"/cache/pack2", &[2; 2 * B + 1]));
    cut_every_io(&mut disk, Step::Stage(b"/cache/index2", &[2]));
    cut_every_io(&mut disk, Step::Publish(Some(a), b));
    cut_every_io(&mut disk, Step::Stage(b"/cache/pack3", &[3; B + 1]));
    cut_every_io(&mut disk, Step::Stage(b"/cache/index3", &[3]));
    cut_every_io(&mut disk, Step::Publish(Some(b), c));
    cut_every_io(&mut disk, Step::Retire(b"/cache/index1"));
    cut_every_io(&mut disk, Step::Retire(b"/cache/pack1"));
}

#[test]
fn no_space_during_staging_and_at_selector_bitmap_rolls_back() {
    let mut ws = [0; WORKSPACE];
    let mut disk = Disk::new(STORE_MIN_BLOCKS as usize);
    let mut s = Store::format(&mut disk, &mut ws).unwrap();
    let a = first();
    let b = a.advance(root(2, 2)).unwrap();
    let source = SourceFence::default();
    s.put_kv(b"/cache/pack1", b"old").unwrap();
    s.put_kv(b"/cache/index1", &[1]).unwrap();
    assert_eq!(s.compare_publish_selector(KEY, None, &source, &a), Ok(PublishOutcome::Committed { generation: 1 }));
    s.put_kv(b"/cache/pack2", b"new").unwrap();
    s.put_kv(b"/cache/index2", &[2]).unwrap();
    // One key short of full.
    let mut i = 0;
    while s.free_blocks() > s.reserve() + 1 {
        s.put_kv(&[b"/cache/fill", &[i][..]].concat(), b"x").unwrap();
        i += 1;
    }
    let old = (s.sb, snapshot(&mut s));
    s.stage_put_kv(b"/cache/pack3", b"staged").unwrap();
    assert_eq!(s.stage_put_kv(b"/cache/index3", &[3]), Err(HalError::NoSpace));
    assert!(!s.in_transaction());
    assert_eq!((s.sb, snapshot(&mut s)), old);
    s.dev.power_on();
    let mut s = Store::mount(&mut disk, &mut ws).unwrap();
    assert_eq!((s.sb, snapshot(&mut s)), old);

    // Enough for the selector and directory, no free block for the new bitmap.
    let free = s.free_blocks();
    s.stage_put_kv(KEY, &b.encode().unwrap()).unwrap();
    s.standby = None;
    for block in STORE_FIRST_DATA_BLOCK..STORE_MIN_BLOCKS {
        if !s.used(block) { s.mark(block, 1, true); }
    }
    let before = io(s.dev);
    assert_eq!(s.commit(), Err(HalError::NoSpace));
    assert_eq!(io(s.dev), before);
    assert!(s.uncertain.is_none() && !s.in_transaction());
    assert_eq!(s.free_blocks(), free);
    assert_eq!((s.sb, snapshot(&mut s)), old);

    // Full: the selector does not get the blocks a delete needs, and the delete works.
    s.put_kv(b"/cache/last", b"x").unwrap();
    let full = (s.sb, snapshot(&mut s));
    assert_eq!(s.compare_publish_selector(KEY, Some(&a), &source, &b), Err(PoolError::NoSpace));
    assert_eq!((s.sb, snapshot(&mut s)), full);
    s.delete_kv(b"/cache/last").unwrap();
    let old = (s.sb, snapshot(&mut s));
    s.dev.power_on();
    let mut s = Store::mount(&mut disk, &mut ws).unwrap();
    assert_eq!((s.sb, snapshot(&mut s)), old);
}

#[test]
fn selector_churn_recycles_blocks_only_after_last_pin() {
    std::thread_local! {
        static PINS: RefCell<PinTable> = const { RefCell::new(PinTable::new()) };
    }
    let mut ws = [0; WORKSPACE];
    let mut s = Store::format(Disk::new(STORE_MIN_BLOCKS as usize), &mut ws).unwrap();
    s.enable_index();
    s.set_block_pins(Some(|start, n| PINS.with_borrow(|p| p.first_pinned(1, start, n))));
    let source = SourceFence::default();
    let mut current = first();
    s.compare_publish_selector(KEY, None, &source, &current).unwrap();
    let free = s.free_blocks();
    let snap = s.snapshot_kv(KEY).unwrap();
    let handles = [0, 1].map(|_| PINS.with_borrow_mut(|p| p.open(snap, 1, KEY).unwrap()));
    for generation in 2..40 {
        let next = current.advance(root(generation, generation as u8)).unwrap();
        s.hint = snap.start_block;
        assert_eq!(s.compare_publish_selector(KEY, Some(&current), &source, &next),
            Ok(PublishOutcome::Committed { generation }));
        assert_eq!(s.free_blocks(), free);
        assert_eq!(s.kv_count(), 1);
        assert_ne!(s.snapshot_kv(KEY).unwrap().start_block, snap.start_block);
        if generation == 2 { assert!(PINS.with_borrow_mut(|p| p.close(handles[0]))); }
        current = next;
    }
    let mut bytes = [0; SELECTOR_LEN];
    assert_eq!(s.read_snapshot(&snap, 0, &mut bytes), Ok(SELECTOR_LEN));
    assert_eq!(bytes, first().encode().unwrap());
    assert!(PINS.with_borrow_mut(|p| p.close(handles[1])));
    s.hint = snap.start_block;
    assert_eq!(s.alloc_run(1, 1), Ok(snap.start_block));
}
