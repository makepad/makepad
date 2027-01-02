//! The scheduler's threads and what they wait in. A record carries its own links, so a thread
//! blocks, times out and wakes without an allocation. The table grows only through storage its
//! caller allocated beforehand, outside the scheduler's lock.
#![forbid(unsafe_code)]

use alloc::{boxed::Box, vec::Vec};
use core::ops::{Index, IndexMut};

/// A record's place in one futex queue and in the timers. Thread ids start at 1: 0 is no thread.
#[derive(Clone, Copy, Default)]
pub struct WaitLinks {
    prev: u64,
    next: u64,
    end: u64,
    child: u64,
    sibling: u64,
    /// The previous sibling, or the parent of a first child.
    above: u64,
}

pub trait Linked {
    fn links(&self) -> &WaitLinks;
    fn links_mut(&mut self) -> &mut WaitLinks;
}

/// The records by thread id, in id order. A record never moves while it is in here.
pub struct ThreadTable<R> {
    rows: Vec<(u64, Box<R>)>,
}

impl<R> ThreadTable<R> {
    pub const fn new() -> Self { Self { rows: Vec::new() } }

    /// An empty table with room for `threads`. `None` when out of memory.
    pub fn with_room(threads: usize) -> Option<Self> {
        let mut rows = Vec::new();
        rows.try_reserve_exact(threads).ok()?;
        Some(Self { rows })
    }

    pub fn len(&self) -> usize { self.rows.len() }
    pub fn room(&self) -> usize { self.rows.capacity() }

    /// Moves into `other`'s storage when that has more room. Returns the storage left over.
    pub fn move_into(&mut self, mut other: Self) -> Self {
        if other.room() > self.room() {
            other.rows.append(&mut self.rows);
            core::mem::swap(self, &mut other);
        }
        other
    }

    fn find(&self, id: u64) -> Result<usize, usize> { self.rows.binary_search_by_key(&id, |row| row.0) }

    /// The caller made room.
    pub fn insert(&mut self, id: u64, record: Box<R>) {
        debug_assert!(id != 0 && self.len() < self.room());
        if let Err(at) = self.find(id) { self.rows.insert(at, (id, record)); }
    }

    pub fn remove(&mut self, id: u64) -> Option<Box<R>> { self.find(id).ok().map(|at| self.rows.remove(at).1) }
    pub fn get(&self, id: u64) -> Option<&R> { self.find(id).ok().map(|at| &*self.rows[at].1) }
    pub fn get_mut(&mut self, id: u64) -> Option<&mut R> { self.find(id).ok().map(|at| &mut *self.rows[at].1) }

    /// The threads with an id above `id`.
    pub fn after(&self, id: u64) -> impl Iterator<Item = (u64, &R)> {
        let from = self.rows.partition_point(|row| row.0 <= id);
        self.rows[from..].iter().map(|(id, record)| (*id, &**record))
    }

    pub fn iter(&self) -> impl Iterator<Item = (u64, &R)> { self.after(0) }
}

impl<R> Index<u64> for ThreadTable<R> {
    type Output = R;
    fn index(&self, id: u64) -> &R { self.get(id).expect("a queued thread has a record") }
}

impl<R> IndexMut<u64> for ThreadTable<R> {
    fn index_mut(&mut self, id: u64) -> &mut R { self.get_mut(id).expect("a queued thread has a record") }
}

/// The threads that wait on the futexes of one hash bucket, first come first.
#[derive(Clone, Copy)]
pub struct WaitQueue {
    first: u64,
    last: u64,
}

impl WaitQueue {
    pub const fn new() -> Self { Self { first: 0, last: 0 } }

    pub fn first(&self) -> Option<u64> { (self.first != 0).then_some(self.first) }

    /// The thread queued behind `id`.
    pub fn next<R: Linked>(threads: &ThreadTable<R>, id: u64) -> Option<u64> {
        let next = threads[id].links().next;
        (next != 0).then_some(next)
    }

    pub fn push<R: Linked>(&mut self, threads: &mut ThreadTable<R>, id: u64) {
        let links = threads[id].links_mut();
        (links.prev, links.next) = (self.last, 0);
        if self.last == 0 { self.first = id } else { threads[self.last].links_mut().next = id }
        self.last = id;
    }

    /// `id` is in this queue.
    pub fn remove<R: Linked>(&mut self, threads: &mut ThreadTable<R>, id: u64) {
        let WaitLinks { prev, next, .. } = *threads[id].links();
        if prev == 0 { self.first = next } else { threads[prev].links_mut().next = next }
        if next == 0 { self.last = prev } else { threads[next].links_mut().prev = prev }
    }
}

/// The timed waits: a pairing heap, earliest first, then by thread id.
#[derive(Clone, Copy)]
pub struct Timers {
    root: u64,
}

impl Timers {
    pub const fn new() -> Self { Self { root: 0 } }

    /// The earliest wait: when it ends and whose it is.
    pub fn first<R: Linked>(&self, threads: &ThreadTable<R>) -> Option<(u64, u64)> {
        (self.root != 0).then(|| (threads[self.root].links().end, self.root))
    }

    /// `id` has no timer yet.
    pub fn insert<R: Linked>(&mut self, threads: &mut ThreadTable<R>, end: u64, id: u64) {
        let links = threads[id].links_mut();
        (links.end, links.child, links.sibling, links.above) = (end, 0, 0, 0);
        self.root = meld(threads, self.root, id);
    }

    /// `id` has a timer.
    pub fn remove<R: Linked>(&mut self, threads: &mut ThreadTable<R>, id: u64) {
        let WaitLinks { child, sibling, above, .. } = *threads[id].links();
        let below = meld_siblings(threads, child);
        if id == self.root {
            self.root = below;
            return;
        }
        let up = threads[above].links_mut();
        if up.child == id { up.child = sibling } else { up.sibling = sibling }
        if sibling != 0 { threads[sibling].links_mut().above = above; }
        self.root = meld(threads, self.root, below);
    }
}

/// Joins two heaps: the later root becomes the earlier one's first child. Neither has siblings.
fn meld<R: Linked>(threads: &mut ThreadTable<R>, a: u64, b: u64) -> u64 {
    if a == 0 || b == 0 { return a | b; }
    let due = |id: u64| (threads[id].links().end, id);
    let (top, sub) = if due(a) < due(b) { (a, b) } else { (b, a) };
    let first = core::mem::replace(&mut threads[top].links_mut().child, sub);
    let links = threads[sub].links_mut();
    (links.sibling, links.above) = (first, top);
    if first != 0 { threads[first].links_mut().above = sub; }
    top
}

/// Joins a removed root's children in pairs, then the pairs last to first. That order is what
/// keeps the amortized cost of a removal logarithmic.
fn meld_siblings<R: Linked>(threads: &mut ThreadTable<R>, first: u64) -> u64 {
    /// Takes `id` off its siblings. Returns the one behind it.
    fn cut<R: Linked>(threads: &mut ThreadTable<R>, id: u64) -> u64 {
        if id == 0 { return 0; }
        let links = threads[id].links_mut();
        links.above = 0;
        core::mem::take(&mut links.sibling)
    }
    let (mut left, mut pairs) = (first, 0);
    while left != 0 {
        let a = left;
        let b = cut(threads, a);
        left = cut(threads, b);
        let pair = meld(threads, a, b);
        threads[pair].links_mut().sibling = pairs;
        pairs = pair;
    }
    let mut root = 0;
    while pairs != 0 {
        let pair = pairs;
        pairs = cut(threads, pair);
        root = meld(threads, root, pair);
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[derive(Default)]
    struct Record(WaitLinks);

    impl Linked for Record {
        fn links(&self) -> &WaitLinks { &self.0 }
        fn links_mut(&mut self) -> &mut WaitLinks { &mut self.0 }
    }

    fn table(threads: u64) -> ThreadTable<Record> {
        let mut t = ThreadTable::new();
        t.move_into(ThreadTable::with_room(threads as usize).unwrap());
        for id in (1..=threads).rev() { t.insert(id, Box::default()); }
        t
    }

    // Neither can own memory, and `Copy` keeps it that way: a wait allocates nothing.
    const _: () = {
        const fn owns_nothing<T: Copy>() {}
        owns_nothing::<WaitQueue>();
        owns_nothing::<Timers>();
        owns_nothing::<WaitLinks>();
    };

    #[test]
    fn records_stay_put_while_the_table_takes_storage_made_elsewhere() {
        let mut t = table(8);
        let (room, at) = (t.room(), std::ptr::from_ref(&t[5]));
        let spare = t.move_into(ThreadTable::with_room(4).unwrap());
        assert_eq!((t.room(), spare.room()), (room, 4), "smaller storage is handed back");
        let old = t.move_into(ThreadTable::with_room(64).unwrap());
        assert_eq!((old.len(), old.room(), t.len()), (0, room, 8));
        assert!(t.room() >= 64 && std::ptr::eq(at, &t[5]));
        let room = t.room();
        for id in 9..=64 { t.insert(id, Box::default()); }
        assert_eq!(t.room(), room, "an insert with room does not allocate");
        assert!(t.remove(5).is_some() && t.remove(5).is_none() && t.get(5).is_none());
        assert!(t.after(3).map(|(id, _)| id).take(3).eq([4, 6, 7]));
        assert_eq!(t.iter().count(), 63);
    }

    #[test]
    fn waiters_leave_a_queue_from_anywhere_and_the_rest_keep_their_order() {
        let mut t = table(8);
        let mut q = WaitQueue::new();
        let order = |q: &WaitQueue, t: &ThreadTable<Record>| -> Vec<u64> {
            std::iter::successors(q.first(), |&id| WaitQueue::next(t, id)).collect()
        };
        for id in [3, 1, 8, 2, 5] { q.push(&mut t, id); }
        for (gone, left) in [(8, &[3, 1, 2, 5][..]), (3, &[1, 2, 5]), (5, &[1, 2])] {
            q.remove(&mut t, gone);
            assert_eq!(order(&q, &t), left);
        }
        q.push(&mut t, 3);
        assert_eq!(order(&q, &t), [1, 2, 3]);
        for id in [1, 2, 3] { q.remove(&mut t, id); }
        assert!(q.first().is_none());
        q.push(&mut t, 7);
        assert_eq!(order(&q, &t), [7]);
    }

    #[test]
    fn timers_agree_with_an_ordered_set() {
        const THREADS: u64 = 200;
        let mut t = table(THREADS);
        let mut timers = Timers::new();
        let mut model = BTreeSet::new();
        let mut ends = [None; THREADS as usize + 1];
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for step in 0..20_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            // Every fourth step serves the earliest wait, the others start or cancel one.
            let id = match model.first() {
                Some(&(_, id)) if step % 4 == 0 => id,
                _ => seed % THREADS + 1,
            };
            match ends[id as usize].take() {
                Some(end) => {
                    timers.remove(&mut t, id);
                    assert!(model.remove(&(end, id)));
                }
                None => {
                    // Few distinct ends, so that ids break ties.
                    let end = seed >> 32 & 63;
                    ends[id as usize] = Some(end);
                    timers.insert(&mut t, end, id);
                    model.insert((end, id));
                }
            }
            assert_eq!(timers.first(&t), model.first().copied());
        }
        while let Some((end, id)) = model.pop_first() {
            assert_eq!(timers.first(&t), Some((end, id)));
            timers.remove(&mut t, id);
        }
        assert_eq!(timers.first(&t), None);
    }
}
