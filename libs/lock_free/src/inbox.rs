//! Messages from any thread to whoever empties the box, neither side blocked by a lock.

use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

struct Node<T> {
    value: T,
    next: *mut Node<T>,
}

/// An unbounded box many threads put values into. Whoever empties it takes all of them at once,
/// oldest first; the values of one thread keep its order. Emptying swaps the whole list out, so no
/// node is ever read while another thread could free it.
///
/// A push is sequentially consistent with [`Inbox::is_empty`]: a thread that pushed and then
/// found some lock taken, and the lock's holder that released it and then looks here, cannot both
/// miss the other.
pub struct Inbox<T> {
    /// the newest value, linked to the older ones
    head: AtomicPtr<Node<T>>,
}

// SAFETY: a node belongs to its pusher until the exchange that links it and to the one `take_all`
// that swapped it out afterwards; values only move between threads.
unsafe impl<T: Send> Send for Inbox<T> {}
unsafe impl<T: Send> Sync for Inbox<T> {}

impl<T> Default for Inbox<T> {
    fn default() -> Self {
        Inbox::new()
    }
}

impl<T> Inbox<T> {
    pub const fn new() -> Inbox<T> {
        Inbox { head: AtomicPtr::new(ptr::null_mut()) }
    }

    pub fn push(&self, value: T) {
        let node = Box::into_raw(Box::new(Node { value, next: ptr::null_mut() }));
        let mut head = self.head.load(Ordering::Relaxed);
        loop {
            // SAFETY: the node is this thread's alone until the exchange below links it
            unsafe { (*node).next = head };
            match self.head.compare_exchange_weak(head, node, Ordering::SeqCst, Ordering::Relaxed) {
                Ok(_) => return,
                Err(now) => head = now,
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.head.load(Ordering::SeqCst).is_null()
    }

    /// Everything pushed so far, oldest first. Values pushed meanwhile wait for the next call.
    pub fn take_all(&self) -> Taken<T> {
        let mut newest = self.head.swap(ptr::null_mut(), Ordering::SeqCst);
        let mut oldest = ptr::null_mut();
        while !newest.is_null() {
            // SAFETY: the swap made the whole list this call's; each node is linked once
            let next = unsafe { std::mem::replace(&mut (*newest).next, oldest) };
            oldest = newest;
            newest = next;
        }
        Taken { next: oldest }
    }
}

impl<T> Drop for Inbox<T> {
    fn drop(&mut self) {
        drop(self.take_all());
    }
}

/// What [`Inbox::take_all`] took: its values in order. The rest go when it is dropped.
pub struct Taken<T> {
    next: *mut Node<T>,
}

// SAFETY: it owns its nodes alone.
unsafe impl<T: Send> Send for Taken<T> {}

impl<T> Iterator for Taken<T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        if self.next.is_null() {
            return None;
        }
        // SAFETY: a non-null node came from `Box::into_raw` and is owned here; the list moves on
        // past it before its value is out
        let node = *unsafe { Box::from_raw(self.next) };
        self.next = node.next;
        Some(node.value)
    }
}

impl<T> Drop for Taken<T> {
    fn drop(&mut self) {
        while self.next().is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn values_come_out_oldest_first_and_every_one_is_dropped_once() {
        let alive = Arc::new(());
        let inbox = Inbox::new();
        assert!(inbox.is_empty() && inbox.take_all().next().is_none());
        for n in 0..4 { inbox.push((n, alive.clone())); }
        let mut taken = inbox.take_all();
        assert!(inbox.is_empty());
        inbox.push((4, alive.clone()));
        assert_eq!(taken.next().map(|v| v.0), Some(0));
        assert_eq!(taken.next().map(|v| v.0), Some(1));
        drop(taken);
        assert_eq!(Arc::strong_count(&alive), 2, "the rest of a taken list goes with it");
        assert_eq!(inbox.take_all().map(|v| v.0).collect::<Vec<_>>(), [4]);
        inbox.push((5, alive.clone()));
        drop(inbox);
        assert_eq!(Arc::strong_count(&alive), 1);
    }

    #[test]
    fn many_threads_lose_nothing_and_keep_their_own_order() {
        const THREADS: usize = 4;
        const EACH: usize = 5_000;
        let inbox = Inbox::new();
        let mut last = [0; THREADS];
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let inbox = &inbox;
                scope.spawn(move || for n in 1..=EACH { inbox.push((thread, n)); });
            }
            while last != [EACH; THREADS] {
                for (thread, n) in inbox.take_all() {
                    assert_eq!(n, last[thread] + 1);
                    last[thread] = n;
                }
                std::hint::spin_loop();
            }
        });
        assert!(inbox.is_empty());
    }
}
