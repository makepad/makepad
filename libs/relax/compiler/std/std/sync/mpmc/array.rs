//! Port of real std's mpmc array (MIT/Apache-2.0).
//! Bounded channel based on a preallocated array.
//!
//! This flavor has a fixed, positive capacity.
//!
//! The implementation is based on Dmitry Vyukov's bounded MPMC queue.
//!
//! Source:
//!   - <http://www.1024cores.net/home/lock-free-algorithms/queues/bounded-mpmc-queue>
//!   - <https://docs.google.com/document/d/1yIAYmbvL3JxOKOjuCyon7JhW4cSv1wy5hC0ApeGMV9s/pub>
//!
//! One body for every message type: the channel keeps its slots' layout, and only `send` and
//! `read` know the type.

use alloc::alloc::{alloc, dealloc, handle_alloc_error, Layout};

use super::context::Context;
use super::error::*;
use super::select::{Operation, Selected};
use super::utils::{Backoff, CachePadded};
use super::waker::SyncWaker;
use core::cell::UnsafeCell;
use core::mem::{self, MaybeUninit};
use core::ptr;
use crate::sync::atomic::{self, AtomicUsize, Ordering};
use crate::time::Instant;

/// A slot in a channel. The stamp comes first: it is read without knowing `T`.
#[repr(C)]
struct Slot<T> {
    /// The current stamp.
    stamp: AtomicUsize,

    /// The message in this slot. Either read out in `read` or dropped through
    /// `discard_all_messages`.
    msg: UnsafeCell<MaybeUninit<T>>,
}

/// Drops the message in the `Slot<T>` at `slot`.
unsafe fn drop_msg<T>(slot: *mut u8) {
    // SAFETY: the caller passes a slot whose message is written and will not be read.
    unsafe { (*(*(slot as *mut Slot<T>)).msg.get()).assume_init_drop() }
}

/// The token type for the array flavor.
struct ArrayToken {
    /// Slot to read from or write to, or null when the channel is disconnected.
    slot: *mut u8,

    /// Stamp to store into the slot after reading or writing.
    stamp: usize,
}

impl Default for ArrayToken {
    #[inline]
    fn default() -> Self {
        ArrayToken { slot: ptr::null_mut(), stamp: 0 }
    }
}

/// Bounded channel based on a preallocated array.
pub(crate) struct Channel {
    /// The head of the channel.
    ///
    /// This value is a "stamp" consisting of an index into the buffer, a mark bit, and a lap, but
    /// packed into a single `usize`. The lower bits represent the index, while the upper bits
    /// represent the lap. The mark bit in the head is always zero.
    ///
    /// Messages are popped from the head of the channel.
    head: CachePadded<AtomicUsize>,

    /// The tail of the channel.
    ///
    /// This value is a "stamp" consisting of an index into the buffer, a mark bit, and a lap, but
    /// packed into a single `usize`. The lower bits represent the index, while the upper bits
    /// represent the lap. The mark bit indicates that the channel is disconnected.
    ///
    /// Messages are pushed into the tail of the channel.
    tail: CachePadded<AtomicUsize>,

    /// The buffer holding `cap` slots, each headed by its stamp.
    buffer: *mut u8,

    /// The buffer's allocation.
    layout: Layout,

    /// The size of a slot.
    slot_size: usize,

    /// Drops the message in a slot, for messages that need it.
    drop_msg: Option<unsafe fn(*mut u8)>,

    /// The channel capacity.
    cap: usize,

    /// A stamp with the value of `{ lap: 1, mark: 0, index: 0 }`.
    one_lap: usize,

    /// If this bit is set in the tail, that means the channel is disconnected.
    mark_bit: usize,

    /// Senders waiting while the channel is full.
    senders: SyncWaker,

    /// Receivers waiting while the channel is empty and not disconnected.
    receivers: SyncWaker,
}

impl Channel {
    /// Creates a bounded channel of capacity `cap` for messages of type `T`.
    pub(crate) fn with_capacity<T>(cap: usize) -> Self {
        let drop_msg = if mem::needs_drop::<T>() { Some(drop_msg::<T> as unsafe fn(*mut u8)) } else { None };
        Self::with_slots(cap, Layout::new::<Slot<T>>(), drop_msg)
    }

    fn with_slots(cap: usize, slot: Layout, drop_msg: Option<unsafe fn(*mut u8)>) -> Self {
        assert!(cap > 0, "capacity must be positive");

        // Compute constants `mark_bit` and `one_lap`.
        let mark_bit = (cap + 1).next_power_of_two();
        let one_lap = mark_bit * 2;

        // Head is initialized to `{ lap: 0, mark: 0, index: 0 }`.
        let head = 0;
        // Tail is initialized to `{ lap: 0, mark: 0, index: 0 }`.
        let tail = 0;

        // Allocate a buffer of `cap` slots initialized
        // with stamps.
        let layout = slot.size().checked_mul(cap).and_then(|size| Layout::from_size_align(size, slot.align()).ok());
        let layout = layout.expect("capacity overflow");
        // SAFETY: a slot has a stamp and `cap` is positive, so the size is not zero.
        let buffer = unsafe { alloc(layout) };
        if buffer.is_null() { handle_alloc_error(layout); }
        for i in 0..cap {
            // Set the stamp to `{ lap: 0, mark: 0, index: i }`.
            // SAFETY: slot `i` is in the buffer, and its stamp is at its start.
            unsafe { (buffer.add(i * slot.size()) as *mut AtomicUsize).write(AtomicUsize::new(i)) };
        }

        Channel {
            buffer,
            layout,
            slot_size: slot.size(),
            drop_msg,
            cap,
            one_lap,
            mark_bit,
            head: CachePadded::new(AtomicUsize::new(head)),
            tail: CachePadded::new(AtomicUsize::new(tail)),
            senders: SyncWaker::new(),
            receivers: SyncWaker::new(),
        }
    }

    /// The slot at `index`, whose first field is its stamp.
    #[inline]
    fn slot(&self, index: usize) -> *mut u8 {
        debug_assert!(index < self.cap);
        // SAFETY: heads and tails only hold indices below `cap`.
        unsafe { self.buffer.add(index * self.slot_size) }
    }

    /// Attempts to reserve a slot for sending a message.
    #[relax(hot)]
    fn start_send(&self, token: &mut ArrayToken) -> bool {
        let backoff = Backoff::new();
        let mut tail = self.tail.load(Ordering::Relaxed);

        loop {
            // Check if the channel is disconnected.
            if tail & self.mark_bit != 0 {
                token.slot = ptr::null_mut();
                token.stamp = 0;
                return true;
            }

            // Deconstruct the tail.
            let index = tail & (self.mark_bit - 1);
            let lap = tail & !(self.one_lap - 1);

            // Inspect the corresponding slot.
            let slot = self.slot(index);
            // SAFETY: a slot starts with its stamp and lives as long as the channel.
            let stamp = unsafe { &*(slot as *const AtomicUsize) }.load(Ordering::Acquire);

            // If the tail and the stamp match, we may attempt to push.
            if tail == stamp {
                let new_tail = if index + 1 < self.cap {
                    // Same lap, incremented index.
                    // Set to `{ lap: lap, mark: 0, index: index + 1 }`.
                    tail + 1
                } else {
                    // One lap forward, index wraps around to zero.
                    // Set to `{ lap: lap.wrapping_add(1), mark: 0, index: 0 }`.
                    lap.wrapping_add(self.one_lap)
                };

                // Try moving the tail.
                match self.tail.compare_exchange_weak(
                    tail,
                    new_tail,
                    Ordering::SeqCst,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        // Prepare the token for the follow-up call to `write`.
                        token.slot = slot;
                        token.stamp = tail + 1;
                        return true;
                    }
                    Err(_) => {
                        backoff.spin_light();
                        tail = self.tail.load(Ordering::Relaxed);
                    }
                }
            } else if stamp.wrapping_add(self.one_lap) == tail + 1 {
                atomic::fence(Ordering::SeqCst);
                let head = self.head.load(Ordering::Relaxed);

                // If the head lags one lap behind the tail as well...
                if head.wrapping_add(self.one_lap) == tail {
                    // ...then the channel is full.
                    return false;
                }

                backoff.spin_light();
                tail = self.tail.load(Ordering::Relaxed);
            } else {
                // Snooze because we need to wait for the stamp to get updated.
                backoff.spin_heavy();
                tail = self.tail.load(Ordering::Relaxed);
            }
        }
    }

    /// Writes a message into the slot `token` holds; a disconnected channel gives it back.
    ///
    /// # Safety: `T` is the channel's message type, and `start_send` set the token.
    unsafe fn write<T>(&self, token: &ArrayToken, msg: T) -> Result<(), T> {
        // If there is no slot, the channel is disconnected.
        if token.slot.is_null() {
            return Err(msg);
        }

        // Write the message into the slot and update the stamp.
        // SAFETY: start_send reserved the slot for this thread, and it is a `T` slot.
        unsafe {
            let slot = &*(token.slot as *const Slot<T>);
            slot.msg.get().write(MaybeUninit::new(msg));
            slot.stamp.store(token.stamp, Ordering::Release);
        }

        // Wake a sleeping receiver.
        self.receivers.notify();
        Ok(())
    }

    /// Attempts to reserve a slot for receiving a message.
    #[relax(hot)]
    fn start_recv(&self, token: &mut ArrayToken) -> bool {
        let backoff = Backoff::new();
        let mut head = self.head.load(Ordering::Relaxed);

        loop {
            // Deconstruct the head.
            let index = head & (self.mark_bit - 1);
            let lap = head & !(self.one_lap - 1);

            // Inspect the corresponding slot.
            let slot = self.slot(index);
            // SAFETY: a slot starts with its stamp and lives as long as the channel.
            let stamp = unsafe { &*(slot as *const AtomicUsize) }.load(Ordering::Acquire);

            // If the stamp is ahead of the head by 1, we may attempt to pop.
            if head + 1 == stamp {
                let new = if index + 1 < self.cap {
                    // Same lap, incremented index.
                    // Set to `{ lap: lap, mark: 0, index: index + 1 }`.
                    head + 1
                } else {
                    // One lap forward, index wraps around to zero.
                    // Set to `{ lap: lap.wrapping_add(1), mark: 0, index: 0 }`.
                    lap.wrapping_add(self.one_lap)
                };

                // Try moving the head.
                match self.head.compare_exchange_weak(
                    head,
                    new,
                    Ordering::SeqCst,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        // Prepare the token for the follow-up call to `read`.
                        token.slot = slot;
                        token.stamp = head.wrapping_add(self.one_lap);
                        return true;
                    }
                    Err(_) => {
                        backoff.spin_light();
                        head = self.head.load(Ordering::Relaxed);
                    }
                }
            } else if stamp == head {
                atomic::fence(Ordering::SeqCst);
                let tail = self.tail.load(Ordering::Relaxed);

                // If the tail equals the head, that means the channel is empty.
                if (tail & !self.mark_bit) == head {
                    // If the channel is disconnected...
                    if tail & self.mark_bit != 0 {
                        // ...then receive an error.
                        token.slot = ptr::null_mut();
                        token.stamp = 0;
                        return true;
                    } else {
                        // Otherwise, the receive operation is not ready.
                        return false;
                    }
                }

                backoff.spin_light();
                head = self.head.load(Ordering::Relaxed);
            } else {
                // Snooze because we need to wait for the stamp to get updated.
                backoff.spin_heavy();
                head = self.head.load(Ordering::Relaxed);
            }
        }
    }

    /// Reads the message of the slot `token` holds.
    ///
    /// # Safety: `T` is the channel's message type, and `start_recv` reserved the slot.
    unsafe fn read<T>(&self, token: &ArrayToken) -> T {
        // Read the message from the slot and update the stamp.
        // SAFETY: the slot is this thread's until the stamp moves on, and holds a message.
        let msg = unsafe {
            let slot = &*(token.slot as *const Slot<T>);
            let msg = slot.msg.get().read().assume_init();
            slot.stamp.store(token.stamp, Ordering::Release);
            msg
        };

        // Wake a sleeping sender.
        self.senders.notify();
        msg
    }

    /// Attempts to send a message into the channel.
    ///
    /// # Safety: `T` is the channel's message type.
    #[relax(hot)]
    pub(crate) unsafe fn try_send<T>(&self, msg: T) -> Result<(), TrySendError<T>> {
        let token = &mut ArrayToken::default();
        if self.start_send(token) {
            // SAFETY: start_send set the token.
            unsafe { self.write(token, msg) }.map_err(TrySendError::Disconnected)
        } else {
            Err(TrySendError::Full(msg))
        }
    }

    /// Sends a message into the channel; a disconnected one gives it back.
    ///
    /// # Safety: `T` is the channel's message type.
    #[relax(hot)]
    pub(crate) unsafe fn send<T>(&self, msg: T) -> Result<(), T> {
        let token = &mut ArrayToken::default();
        self.wait_send(token);
        // SAFETY: wait_send set the token.
        unsafe { self.write(token, msg) }
    }

    /// Blocks until a slot is reserved for sending a message, or the channel is disconnected.
    fn wait_send(&self, token: &mut ArrayToken) {
        loop {
            // Try sending a message.
            if self.start_send(token) {
                return;
            }

            Context::with(|cx| {
                // Prepare for blocking until a receiver wakes us up.
                let oper = Operation::hook(token);
                self.senders.register(oper, cx);

                // Has the channel become ready just now?
                if !self.is_full() || self.is_disconnected() {
                    let _ = cx.try_select(Selected::Aborted);
                }

                // Block the current thread.
                // SAFETY: the context belongs to the current thread.
                let sel = unsafe { cx.wait_until(None) };

                match sel {
                    Selected::Waiting => unreachable!(),
                    Selected::Aborted | Selected::Disconnected => {
                        self.senders.unregister(oper).unwrap();
                    }
                    Selected::Operation(_) => {}
                }
            });
        }
    }

    /// Attempts to receive a message without blocking.
    ///
    /// # Safety: `T` is the channel's message type.
    #[relax(hot)]
    pub(crate) unsafe fn try_recv<T>(&self) -> Result<T, TryRecvError> {
        let token = &mut ArrayToken::default();
        if !self.start_recv(token) {
            return Err(TryRecvError::Empty);
        }
        if token.slot.is_null() {
            return Err(TryRecvError::Disconnected);
        }
        // SAFETY: start_recv reserved the slot.
        Ok(unsafe { self.read(token) })
    }

    /// Receives a message from the channel.
    ///
    /// # Safety: `T` is the channel's message type.
    #[relax(hot)]
    pub(crate) unsafe fn recv<T>(&self, deadline: Option<Instant>) -> Result<T, RecvTimeoutError> {
        let token = &mut ArrayToken::default();
        self.wait_recv(token, deadline)?;
        // SAFETY: wait_recv reserved the slot.
        Ok(unsafe { self.read(token) })
    }

    /// Blocks until a slot is reserved for receiving a message.
    fn wait_recv(&self, token: &mut ArrayToken, deadline: Option<Instant>) -> Result<(), RecvTimeoutError> {
        loop {
            // Try receiving a message.
            if self.start_recv(token) {
                return if token.slot.is_null() { Err(RecvTimeoutError::Disconnected) } else { Ok(()) };
            }

            if let Some(d) = deadline {
                if Instant::now() >= d {
                    return Err(RecvTimeoutError::Timeout);
                }
            }

            Context::with(|cx| {
                // Prepare for blocking until a sender wakes us up.
                let oper = Operation::hook(token);
                self.receivers.register(oper, cx);

                // Has the channel become ready just now?
                if !self.is_empty() || self.is_disconnected() {
                    let _ = cx.try_select(Selected::Aborted);
                }

                // Block the current thread.
                // SAFETY: the context belongs to the current thread.
                let sel = unsafe { cx.wait_until(deadline) };

                match sel {
                    Selected::Waiting => unreachable!(),
                    Selected::Aborted | Selected::Disconnected => {
                        self.receivers.unregister(oper).unwrap();
                        // If the channel was disconnected, we still have to check for remaining
                        // messages.
                    }
                    Selected::Operation(_) => {}
                }
            });
        }
    }

    /// Returns the current number of messages inside the channel.
    pub(crate) fn len(&self) -> usize {
        loop {
            // Load the tail, then load the head.
            let tail = self.tail.load(Ordering::SeqCst);
            let head = self.head.load(Ordering::SeqCst);

            // If the tail didn't change, we've got consistent values to work with.
            if self.tail.load(Ordering::SeqCst) == tail {
                let hix = head & (self.mark_bit - 1);
                let tix = tail & (self.mark_bit - 1);

                return if hix < tix {
                    tix - hix
                } else if hix > tix {
                    self.cap - hix + tix
                } else if (tail & !self.mark_bit) == head {
                    0
                } else {
                    self.cap
                };
            }
        }
    }

    /// Returns the capacity of the channel.
    #[allow(clippy::unnecessary_wraps)] // This is intentional.
    pub(crate) fn capacity(&self) -> Option<usize> {
        Some(self.cap)
    }

    /// Disconnects senders and wakes up all blocked receivers.
    ///
    /// Returns `true` if this call disconnected the channel.
    pub(crate) fn disconnect_senders(&self) -> bool {
        let tail = self.tail.fetch_or(self.mark_bit, Ordering::SeqCst);

        if tail & self.mark_bit == 0 {
            self.receivers.disconnect();
            true
        } else {
            false
        }
    }

    /// Disconnects receivers and wakes up all blocked senders.
    ///
    /// Returns `true` if this call disconnected the channel.
    ///
    /// # Safety
    /// May only be called once upon dropping the last receiver. The
    /// destruction of all other receivers must have been observed with acquire
    /// ordering or stronger.
    pub(crate) unsafe fn disconnect_receivers(&self) -> bool {
        let tail = self.tail.fetch_or(self.mark_bit, Ordering::SeqCst);
        let disconnected = if tail & self.mark_bit == 0 {
            self.senders.disconnect();
            true
        } else {
            false
        };

        unsafe { self.discard_all_messages(tail) };
        disconnected
    }

    /// Discards all messages.
    ///
    /// `tail` should be the current (and therefore last) value of `tail`.
    ///
    /// # Panicking
    /// If a destructor panics, the remaining messages are leaked, matching the
    /// behavior of the unbounded channel.
    ///
    /// # Safety
    /// This method must only be called when dropping the last receiver. The
    /// destruction of all other receivers must have been observed with acquire
    /// ordering or stronger.
    unsafe fn discard_all_messages(&self, tail: usize) {
        debug_assert!(self.is_disconnected());

        // Only receivers modify `head`, so since we are the last one,
        // this value will not change and will not be observed (since
        // no new messages can be sent after disconnection).
        let mut head = self.head.load(Ordering::Relaxed);
        let tail = tail & !self.mark_bit;

        let backoff = Backoff::new();
        loop {
            // Deconstruct the head.
            let index = head & (self.mark_bit - 1);
            let lap = head & !(self.one_lap - 1);

            // Inspect the corresponding slot.
            let slot = self.slot(index);
            // SAFETY: a slot starts with its stamp and lives as long as the channel.
            let stamp = unsafe { &*(slot as *const AtomicUsize) }.load(Ordering::Acquire);

            // If the stamp is ahead of the head by 1, we may drop the message.
            if head + 1 == stamp {
                head = if index + 1 < self.cap {
                    // Same lap, incremented index.
                    // Set to `{ lap: lap, mark: 0, index: index + 1 }`.
                    head + 1
                } else {
                    // One lap forward, index wraps around to zero.
                    // Set to `{ lap: lap.wrapping_add(1), mark: 0, index: 0 }`.
                    lap.wrapping_add(self.one_lap)
                };

                if let Some(drop_msg) = self.drop_msg {
                    // SAFETY: the stamp says the slot holds a message, and no receiver is left.
                    unsafe { drop_msg(slot) };
                }
            // If the tail equals the head, that means the channel is empty.
            } else if tail == head {
                return;
            // Otherwise, a sender is about to write into the slot, so we need
            // to wait for it to update the stamp.
            } else {
                backoff.spin_heavy();
            }
        }
    }

    /// Returns `true` if the channel is disconnected.
    pub(crate) fn is_disconnected(&self) -> bool {
        self.tail.load(Ordering::SeqCst) & self.mark_bit != 0
    }

    /// Returns `true` if the channel is empty.
    pub(crate) fn is_empty(&self) -> bool {
        let head = self.head.load(Ordering::SeqCst);
        let tail = self.tail.load(Ordering::SeqCst);

        // Is the tail equal to the head?
        //
        // Note: If the head changes just before we load the tail, that means there was a moment
        // when the channel was not empty, so it is safe to just return `false`.
        (tail & !self.mark_bit) == head
    }

    /// Returns `true` if the channel is full.
    pub(crate) fn is_full(&self) -> bool {
        let tail = self.tail.load(Ordering::SeqCst);
        let head = self.head.load(Ordering::SeqCst);

        // Is the head lagging one lap behind tail?
        //
        // Note: If the tail changes just before we load the head, that means there was a moment
        // when the channel was not full, so it is safe to just return `false`.
        head.wrapping_add(self.one_lap) == tail & !self.mark_bit
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        // SAFETY: the buffer came from `alloc` with this layout; its messages went with the last
        // receiver.
        unsafe { dealloc(self.buffer, self.layout) };
    }
}
