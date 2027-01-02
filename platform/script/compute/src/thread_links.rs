//! Kernel code linked into one thread's own wasm function table.
//!
//! Threads of a wasm program share its memory, not its function table: a
//! slot names a function on the thread that linked it only. Each thread
//! keeps a [`ThreadLinks`] of its own and links a kernel the first time it
//! runs it there.
//!
//! A slot goes back to the thread's free list only once its kernel is gone:
//! a caller holds the kernel while it calls the slot, and the `Weak` kept
//! here pins the owner's address, so neither a slot nor a key is ever taken
//! for another kernel's.
use std::collections::HashMap;
use std::sync::{Arc, Weak};

struct Link<K> {
    owner: Weak<K>,
    /// 0: this thread's engine refused the code (it is not asked again).
    slot: u32,
}

pub(crate) struct ThreadLinks<K> {
    links: HashMap<*const K, Link<K>>,
}

impl<K> Default for ThreadLinks<K> {
    fn default() -> Self {
        Self { links: HashMap::new() }
    }
}

impl<K> ThreadLinks<K> {
    /// The slot of `owner`'s code on this thread (0: refused), linked by
    /// `link` on first ask. The slots of owners dropped since are given to
    /// `unlink` first, so new code reuses them.
    pub(crate) fn slot(&mut self, owner: &Arc<K>, link: impl FnOnce() -> u32, mut unlink: impl FnMut(u32)) -> u32 {
        let key = Arc::as_ptr(owner);
        if let Some(found) = self.links.get(&key) {
            return found.slot;
        }
        self.links.retain(|_, l| {
            let live = l.owner.strong_count() > 0;
            if !live && l.slot != 0 {
                unlink(l.slot);
            }
            live
        });
        let slot = link();
        self.links.insert(key, Link { owner: Arc::downgrade(owner), slot });
        slot
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A thread's function table as web_worker.js keeps it: emptied slots
    /// are reused, last first; slot 0 is never handed out.
    #[derive(Default)]
    struct Table {
        slots: Vec<Option<u32>>,
        free: Vec<u32>,
    }

    impl Table {
        fn link(&mut self, code: u32) -> u32 {
            let slot = self.free.pop().unwrap_or_else(|| {
                self.slots.push(None);
                self.slots.len() as u32
            });
            self.slots[slot as usize - 1] = Some(code);
            slot
        }
        fn unlink(&mut self, slot: u32) {
            assert!(self.slots[slot as usize - 1].take().is_some(), "slot {slot} emptied twice");
            self.free.push(slot);
        }
        fn call(&self, slot: u32) -> u32 {
            self.slots[slot as usize - 1].expect("an empty slot was called")
        }
    }

    fn run(links: &mut ThreadLinks<u32>, table: &RefCell<Table>, k: &Arc<u32>) -> u32 {
        let slot = links.slot(k, || table.borrow_mut().link(**k), |s| table.borrow_mut().unlink(s));
        table.borrow().call(slot)
    }

    #[test]
    fn a_slot_is_reused_only_after_its_kernel_is_gone() {
        let (mut links, table) = (ThreadLinks::default(), RefCell::new(Table::default()));
        let kept = Arc::new(1_000_000);
        // Kernels come and go beside one that stays, as while a book is edited.
        for id in 0..500 {
            let (a, b) = (Arc::new(2 * id), Arc::new(2 * id + 1));
            for k in [&kept, &a, &b, &a, &kept] {
                assert_eq!(run(&mut links, &table, k), **k, "a kernel ran another's code");
            }
        }
        let t = table.borrow();
        assert_eq!((t.slots.len(), links.links.len()), (3, 3), "the kept kernel and one pair at a time");
    }

    #[test]
    fn a_strong_reference_on_another_thread_keeps_the_slot() {
        let (mut links, table) = (ThreadLinks::default(), RefCell::new(Table::default()));
        let k = Arc::new(1);
        let elsewhere = k.clone();
        assert_eq!(run(&mut links, &table, &k), 1);
        drop(k);
        assert_eq!(run(&mut links, &table, &Arc::new(2)), 2);
        assert_eq!(run(&mut links, &table, &elsewhere), 1, "still linked");
        assert_eq!(table.borrow().slots.len(), 2);
    }

    #[test]
    fn a_refused_kernel_is_asked_once_and_empties_nothing() {
        let mut links = ThreadLinks::default();
        let mut asked = 0;
        let refused = Arc::new(1);
        for _ in 0..3 {
            assert_eq!(links.slot(&refused, || { asked += 1; 0 }, |_| panic!("nothing to unlink")), 0);
        }
        assert_eq!(asked, 1);
        drop(refused);
        assert_eq!(links.slot(&Arc::new(2), || 7, |_| panic!("nothing to unlink")), 7);
    }

    #[test]
    fn each_thread_links_for_itself() {
        let k = Arc::new(9);
        let threads: Vec<_> = (0..3).map(|_| {
            let k = k.clone();
            std::thread::spawn(move || {
                let (mut links, table) = (ThreadLinks::default(), RefCell::new(Table::default()));
                assert_eq!((run(&mut links, &table, &k), run(&mut links, &table, &k)), (9, 9));
                let n = table.borrow().slots.len();
                n
            })
        }).collect();
        for t in threads {
            assert_eq!(t.join().unwrap(), 1, "one link a thread");
        }
    }
}
