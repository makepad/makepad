// The loops that write a collection's tail in place count what they wrote when making the next
// element panics: the owner then holds, and drops once, exactly the elements before it.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;

/// Every element logs its drop; a clone panics once the budget is spent.
struct Item(u32, Rc<Log>);

#[derive(Default)]
struct Log {
    drops: RefCell<Vec<u32>>,
    clones: Cell<u32>,
    budget: Cell<u32>,
}

impl Log {
    fn new(budget: u32) -> Rc<Log> {
        Rc::new(Log { budget: Cell::new(budget), ..Log::default() })
    }
    fn drops(&self) -> Vec<u32> {
        std::mem::take(&mut *self.drops.borrow_mut())
    }
}

impl Clone for Item {
    fn clone(&self) -> Item {
        let n = self.1.clones.get();
        if n == self.1.budget.get() {
            std::panic::resume_unwind(Box::new("clone"));
        }
        self.1.clones.set(n + 1);
        Item(self.0 + 100 * (n + 1), self.1.clone())
    }
}

impl Drop for Item {
    fn drop(&mut self) {
        self.1.drops.borrow_mut().push(self.0);
    }
}

fn ids<'a>(items: impl IntoIterator<Item = &'a Item>) -> Vec<u32> {
    items.into_iter().map(|x| x.0).collect()
}

fn unwinds(f: impl FnOnce()) {
    assert!(catch_unwind(AssertUnwindSafe(f)).is_err());
}

/// Makes 10, 11, .. and panics instead of making element `stop`.
fn maker(log: &Rc<Log>, stop: u32) -> impl FnMut() -> Item {
    let (log, mut n) = (log.clone(), 0);
    move || {
        if n == stop {
            std::panic::resume_unwind(Box::new("make"));
        }
        n += 1;
        Item(9 + n, log.clone())
    }
}

#[test]
fn vec_resize_with_keeps_the_prefix_of_a_panicking_maker() {
    for stop in 0..5 {
        let log = Log::new(0);
        let mut v = vec![Item(1, log.clone()), Item(2, log.clone())];
        unwinds(|| v.resize_with(7, maker(&log, stop)));
        let want: Vec<u32> = [1, 2].into_iter().chain(10..10 + stop).collect();
        assert_eq!(ids(&v), want);
        assert_eq!(log.drops(), []);
        drop(v);
        assert_eq!(log.drops(), want);
    }
    let log = Log::new(0);
    let mut v = Vec::new();
    v.resize_with(4, maker(&log, 99));
    assert_eq!((ids(&v), v.len()), (vec![10, 11, 12, 13], 4));
    v.resize_with(4, || unreachable!());
    v.resize_with(1, || unreachable!());
    assert_eq!(log.drops(), [11, 12, 13]);
    // no storage to write: the count alone
    let (mut units, mut calls) = (Vec::new(), 0);
    units.resize_with(1000, || calls += 1);
    assert_eq!((units.len(), calls), (1000, 1000));
    let mut empty: Vec<Option<Box<u64>>> = Vec::with_capacity(4096);
    empty.resize_with(4096, || None);
    assert!(empty.len() == 4096 && empty.iter().all(|x| x.is_none()));
}

#[test]
fn deque_resize_wraps_and_keeps_the_prefix_of_a_panicking_maker() {
    for stop in 0..6 {
        let log = Log::new(0);
        let mut d = VecDeque::with_capacity(8);
        for i in 0..7 { d.push_back(Item(i, log.clone())); }
        d.drain(..5);
        log.drops();
        // the free slots start at the last one and go on at the first
        unwinds(|| d.resize_with(8, maker(&log, stop)));
        let want: Vec<u32> = [5, 6].into_iter().chain(10..10 + stop).collect();
        assert_eq!(ids(&d), want);
        drop(d);
        assert_eq!(log.drops(), want);
    }
    let log = Log::new(2);
    let mut d = VecDeque::from([Item(1, log.clone())]);
    d.resize(4, Item(7, log.clone()));
    // the value itself goes in last
    assert_eq!((ids(&d), log.clones.get()), (vec![1, 107, 207, 7], 2));
    unwinds(|| d.resize(9, Item(8, log.clone())));
    assert_eq!((ids(&d), log.drops()), (vec![1, 107, 207, 7], vec![8]));
    d.resize(2, Item(9, log.clone()));
    assert_eq!((ids(&d), d.len()), (vec![1, 107], 2));
    let mut units = VecDeque::new();
    units.resize(5, ());
    units.resize_with(9, || ());
    assert_eq!(units.len(), 9);
}

#[test]
fn cloned_tails_keep_what_a_panicking_clone_left() {
    for budget in 0..3 {
        let log = Log::new(budget);
        let source = [Item(1, log.clone()), Item(2, log.clone()), Item(3, log.clone())];
        let mut v = vec![Item(50, log.clone())];
        unwinds(|| v.extend_from_slice(&source));
        let mut want: Vec<u32> = (1..=budget).map(|n| n + 100 * n).collect();
        want.insert(0, 50);
        assert_eq!((ids(&v), log.drops()), (want, vec![]));

        let log = Log::new(budget);
        let mut v: Vec<Item> = (1..=4).map(|i| Item(i, log.clone())).collect();
        unwinds(|| v.extend_from_within(1..));
        let want: Vec<u32> = (1..=4).chain((1..=budget).map(|n| n + 1 + 100 * n)).collect();
        assert_eq!((ids(&v), log.drops()), (want, vec![]));
    }
    let log = Log::new(3);
    let mut v: Vec<Item> = (1..=2).map(|i| Item(i, log.clone())).collect();
    v.extend_from_within(..);
    assert_eq!(ids(&v), [1, 2, 101, 202]);
}

#[test]
fn slice_fills_drop_what_they_replace() {
    let log = Log::new(9);
    let mut v: Vec<Item> = (1..=3).map(|i| Item(i, log.clone())).collect();
    v[..].fill(Item(7, log.clone()));
    assert_eq!((ids(&v), log.drops()), (vec![107, 207, 7], vec![1, 2, 3]));
    v[1..].fill_with(maker(&log, 9));
    assert_eq!((ids(&v), log.drops()), (vec![107, 10, 11], vec![207, 7]));
    unwinds(|| v.fill_with(maker(&log, 1)));
    assert_eq!((ids(&v), log.drops()), (vec![10, 10, 11], vec![107]));
    let mut words = [3u64; 9];
    words[2..7].fill(!5);
    assert_eq!(words, [3, 3, !5, !5, !5, !5, !5, 3, 3]);
    words[..0].fill(1);
    assert_eq!(words[0], 3);
}
