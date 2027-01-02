//! Port of real std's mpmc zero (MIT/Apache-2.0).
//! Zero-capacity channel.
//!
//! This kind of channel is also known as *rendezvous* channel.
//!
//! One body for every message type: a packet starts with its `ready` flag, and only the thread
//! that moves the message in or out knows the type.

use super::context::Context;
use super::error::*;
use super::select::{Operation, Selected};
use super::utils::Backoff;
use super::waker::Waker;
use core::cell::UnsafeCell;
use crate::sync::{Mutex, PoisonError};
use crate::sync::atomic::{AtomicBool, Ordering};
use crate::time::Instant;

/// A slot on the waiting thread's stack for passing one message from a sender to a receiver.
#[repr(C)]
struct Packet<T> {
    /// Equals `true` once the other thread is done with the packet.
    ready: AtomicBool,

    /// The message.
    msg: UnsafeCell<Option<T>>,
}

impl<T> Packet<T> {
    fn new(msg: Option<T>) -> Packet<T> {
        Packet { ready: AtomicBool::new(false), msg: UnsafeCell::new(msg) }
    }

    /// The packet as the waiting threads' queue holds it.
    fn erased(&self) -> *mut () {
        self as *const Packet<T> as *mut ()
    }

    /// Moves `msg` into a waiting receiver's packet.
    ///
    /// # Safety: `packet` is the `Packet<T>` of a receiver this thread was paired with.
    unsafe fn fill(packet: *mut (), msg: T) {
        // SAFETY: the receiver keeps the packet, and leaves it alone, until `ready`.
        unsafe {
            let packet = &*(packet as *const Packet<T>);
            packet.msg.get().write(Some(msg));
            packet.ready.store(true, Ordering::Release);
        }
    }

    /// Takes the message out of a waiting sender's packet.
    ///
    /// # Safety: `packet` is the `Packet<T>` of a sender this thread was paired with.
    unsafe fn empty(packet: *mut ()) -> T {
        // SAFETY: the sender keeps the packet, and leaves it alone, until `ready`.
        unsafe {
            let packet = &*(packet as *const Packet<T>);
            // The message has been in the packet from the beginning, so there is no need to wait
            // for it. However, after reading the message, we need to set `ready` to `true` in
            // order to signal that the packet can be destroyed.
            let msg = (*packet.msg.get()).take().unwrap();
            packet.ready.store(true, Ordering::Release);
            msg
        }
    }
}

/// Waits until the other thread is done with `packet`.
///
/// # Safety: `packet` is this thread's own.
unsafe fn wait_ready(packet: *mut ()) {
    // SAFETY: a packet starts with its flag.
    let ready = unsafe { &*(packet as *const AtomicBool) };
    let backoff = Backoff::new();
    while !ready.load(Ordering::Acquire) {
        backoff.spin_heavy();
    }
}

/// How a blocking operation got its message across.
enum Passed {
    /// This thread is to use the packet of a thread that was waiting.
    Theirs(*mut ()),

    /// The other thread has used this thread's packet.
    Ours,
}

/// Inner representation of a zero-capacity channel.
struct Inner {
    /// Senders waiting to pair up with a receive operation.
    senders: Waker,

    /// Receivers waiting to pair up with a send operation.
    receivers: Waker,

    /// Equals `true` when the channel is disconnected.
    is_disconnected: bool,
}

/// A blocking operation whose packet, on this thread's stack, other threads can reach through a
/// queue. Its drop, also when the wait unwinds, takes the packet back.
struct Queued<'a> {
    channel: &'a Channel,
    queue: fn(&mut Inner) -> &mut Waker,
    oper: Operation,
    packet: *mut (),
    cx: &'a Context,
}

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        // After a finished wait this fails with what was selected; after an unwind it may be what
        // keeps other threads from pairing up.
        if let Err(Selected::Operation(_)) = self.cx.try_select(Selected::Aborted) {
            // The other thread took the entry off the queue: wait until it is done with the packet.
            // SAFETY: the packet is this thread's.
            unsafe { wait_ready(self.packet) };
        } else {
            let mut inner = self.channel.inner.lock().unwrap_or_else(PoisonError::into_inner);
            (self.queue)(&mut inner).unregister(self.oper);
        }
    }
}

/// Zero-capacity channel.
pub(crate) struct Channel {
    /// Inner representation of the channel.
    inner: Mutex<Inner>,
}

impl Channel {
    /// Constructs a new zero-capacity channel.
    pub(crate) fn new() -> Self {
        Channel {
            inner: Mutex::new(Inner {
                senders: Waker::new(),
                receivers: Waker::new(),
                is_disconnected: false,
            }),
        }
    }

    /// The packet of a waiting receiver, for `try_send`.
    fn try_pair_receiver(&self) -> Result<*mut (), TryRecvError> {
        let mut inner = self.inner.lock().unwrap();
        match inner.receivers.try_select() {
            Some(operation) => Ok(operation.packet),
            None if inner.is_disconnected => Err(TryRecvError::Disconnected),
            None => Err(TryRecvError::Empty),
        }
    }

    /// The packet of a waiting sender, for `try_recv`.
    fn try_pair_sender(&self) -> Result<*mut (), TryRecvError> {
        let mut inner = self.inner.lock().unwrap();
        match inner.senders.try_select() {
            Some(operation) => Ok(operation.packet),
            None if inner.is_disconnected => Err(TryRecvError::Disconnected),
            None => Err(TryRecvError::Empty),
        }
    }

    /// Attempts to send a message into the channel.
    ///
    /// # Safety: `T` is the channel's message type.
    #[relax(hot)]
    pub(crate) unsafe fn try_send<T>(&self, msg: T) -> Result<(), TrySendError<T>> {
        match self.try_pair_receiver() {
            // SAFETY: the packet is of a receiver of this channel, just paired with this thread.
            Ok(packet) => Ok(unsafe { Packet::fill(packet, msg) }),
            Err(TryRecvError::Disconnected) => Err(TrySendError::Disconnected(msg)),
            Err(TryRecvError::Empty) => Err(TrySendError::Full(msg)),
        }
    }

    /// Sends a message into the channel; a disconnected one gives it back.
    ///
    /// # Safety: `T` is the channel's message type.
    #[relax(hot)]
    pub(crate) unsafe fn send<T>(&self, msg: T) -> Result<(), T> {
        let mut packet = Packet::new(Some(msg));
        // SAFETY: the packet stays here until pass_send is done with it, and so do the messages:
        // a packet it hands over is of a receiver of this channel, paired with this thread.
        match unsafe { self.pass_send(packet.erased()) } {
            Some(Passed::Ours) => Ok(()),
            Some(Passed::Theirs(other)) => Ok(unsafe { Packet::fill(other, packet.msg.get_mut().take().unwrap()) }),
            None => Err(packet.msg.get_mut().take().unwrap()),
        }
    }

    /// Pairs this sender with a receiver, waiting for one with `packet`; `None` when the channel is
    /// disconnected.
    ///
    /// # Safety: `packet` is a `Packet` of the channel's message type, holding a message, that
    /// outlives the call.
    unsafe fn pass_send(&self, mut packet: *mut ()) -> Option<Passed> {
        let mut inner = self.inner.lock().unwrap();

        // If there's a waiting receiver, pair up with it.
        if let Some(operation) = inner.receivers.try_select() {
            return Some(Passed::Theirs(operation.packet));
        }

        if inner.is_disconnected {
            return None;
        }

        Context::with(|cx| {
            // Prepare for blocking until a receiver wakes us up.
            let oper = Operation::hook(&mut packet);
            let queued = Queued { channel: self, queue: |inner| &mut inner.senders, oper, packet, cx };
            let mut inner = inner; // an unwind unlocks before `queued` locks
            inner.senders.register_with_packet(oper, packet, cx);
            inner.receivers.notify();
            drop(inner);

            // Block the current thread.
            // SAFETY: the context belongs to the current thread.
            let sel = unsafe { cx.wait_until(None) };
            // From here on no other thread has the packet.
            drop(queued);

            match sel {
                // Without a deadline nothing aborts the wait.
                Selected::Waiting | Selected::Aborted => unreachable!(),
                Selected::Disconnected => None,
                Selected::Operation(_) => Some(Passed::Ours),
            }
        })
    }

    /// Attempts to receive a message without blocking.
    ///
    /// # Safety: `T` is the channel's message type.
    #[relax(hot)]
    pub(crate) unsafe fn try_recv<T>(&self) -> Result<T, TryRecvError> {
        let packet = self.try_pair_sender()?;
        // SAFETY: the packet is of a sender of this channel, just paired with this thread.
        Ok(unsafe { Packet::empty(packet) })
    }

    /// Receives a message from the channel.
    ///
    /// # Safety: `T` is the channel's message type.
    #[relax(hot)]
    pub(crate) unsafe fn recv<T>(&self, deadline: Option<Instant>) -> Result<T, RecvTimeoutError> {
        let mut packet = Packet::<T>::new(None);
        // SAFETY: the packet stays here until pass_recv is done with it, and a packet it hands
        // over is of a sender of this channel, paired with this thread.
        match unsafe { self.pass_recv(packet.erased(), deadline) }? {
            Passed::Ours => Ok(packet.msg.get_mut().take().unwrap()),
            Passed::Theirs(other) => Ok(unsafe { Packet::empty(other) }),
        }
    }

    /// Pairs this receiver with a sender, waiting for one with `packet`.
    ///
    /// # Safety: `packet` is an empty `Packet` of the channel's message type that outlives the
    /// call.
    unsafe fn pass_recv(&self, mut packet: *mut (), deadline: Option<Instant>) -> Result<Passed, RecvTimeoutError> {
        let mut inner = self.inner.lock().unwrap();

        // If there's a waiting sender, pair up with it.
        if let Some(operation) = inner.senders.try_select() {
            return Ok(Passed::Theirs(operation.packet));
        }

        if inner.is_disconnected {
            return Err(RecvTimeoutError::Disconnected);
        }

        Context::with(|cx| {
            // Prepare for blocking until a sender wakes us up.
            let oper = Operation::hook(&mut packet);
            let queued = Queued { channel: self, queue: |inner| &mut inner.receivers, oper, packet, cx };
            let mut inner = inner; // an unwind unlocks before `queued` locks
            inner.receivers.register_with_packet(oper, packet, cx);
            inner.senders.notify();
            drop(inner);

            // Block the current thread.
            // SAFETY: the context belongs to the current thread.
            let sel = unsafe { cx.wait_until(deadline) };
            // From here on no other thread has the packet.
            drop(queued);

            match sel {
                Selected::Waiting => unreachable!(),
                Selected::Aborted => Err(RecvTimeoutError::Timeout),
                Selected::Disconnected => Err(RecvTimeoutError::Disconnected),
                Selected::Operation(_) => Ok(Passed::Ours),
            }
        })
    }

    /// Disconnects the channel and wakes up all blocked senders and receivers.
    ///
    /// Returns `true` if this call disconnected the channel.
    pub(crate) fn disconnect(&self) -> bool {
        let mut inner = self.inner.lock().unwrap();

        if !inner.is_disconnected {
            inner.is_disconnected = true;
            inner.senders.disconnect();
            inner.receivers.disconnect();
            true
        } else {
            false
        }
    }

    /// Returns the current number of messages inside the channel.
    pub(crate) fn len(&self) -> usize {
        0
    }

    /// Returns the capacity of the channel.
    #[allow(clippy::unnecessary_wraps)] // This is intentional.
    pub(crate) fn capacity(&self) -> Option<usize> {
        Some(0)
    }

    /// Returns `true` if the channel is empty.
    pub(crate) fn is_empty(&self) -> bool {
        true
    }

    /// Returns `true` if the channel is full.
    pub(crate) fn is_full(&self) -> bool {
        true
    }

    /// Returns `true` if the channel is disconnected.
    pub(crate) fn is_disconnected(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.is_disconnected
    }
}
