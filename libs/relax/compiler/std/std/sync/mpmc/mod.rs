//! Port of real std's mpmc flavor dispatch (MIT/Apache-2.0).
//!
//! The channels and their counters are compiled once: `Sender<T>` and `Receiver<T>` are the only
//! generic types, and pass `T` on to the functions that move a message.
mod array;
mod list;
mod zero;
mod counter;
mod context;
mod select;
mod waker;
mod utils;
mod error {
    pub use super::super::mpsc::{TrySendError, TryRecvError, RecvTimeoutError};
}
use error::*;
use core::marker::PhantomData;
use crate::time::Instant;

enum SenderFlavor {
    Array(counter::Sender<array::Channel>),
    List(counter::Sender<list::Channel>),
    Zero(counter::Sender<zero::Channel>),
}
impl SenderFlavor {
    fn acquire(&self) -> SenderFlavor {
        match self {
            SenderFlavor::Array(c) => SenderFlavor::Array(c.acquire()),
            SenderFlavor::List(c) => SenderFlavor::List(c.acquire()),
            SenderFlavor::Zero(c) => SenderFlavor::Zero(c.acquire()),
        }
    }
    /// # Safety: the sender is not used again.
    unsafe fn release(&self) {
        unsafe { match self {
            SenderFlavor::Array(c) => c.release(|c| c.disconnect_senders()),
            SenderFlavor::List(c) => c.release(|c| c.disconnect_senders()),
            SenderFlavor::Zero(c) => c.release(|c| c.disconnect()),
        } }
    }
}

enum ReceiverFlavor {
    Array(counter::Receiver<array::Channel>),
    List(counter::Receiver<list::Channel>),
    Zero(counter::Receiver<zero::Channel>),
}
impl ReceiverFlavor {
    /// # Safety: the receiver is not used again.
    unsafe fn release(&self) {
        unsafe { match self {
            ReceiverFlavor::Array(c) => c.release(|c| c.disconnect_receivers()),
            ReceiverFlavor::List(c) => c.release(|c| c.disconnect_receivers()),
            ReceiverFlavor::Zero(c) => c.release(|c| c.disconnect()),
        } }
    }
}

/// The flavor's channel was made for messages of type `T`.
pub(crate) struct Sender<T> {
    flavor: SenderFlavor,
    // Invariant in `T`, as a pointer to a channel of `T` is.
    marker: PhantomData<fn(T) -> T>,
}
unsafe impl<T: Send> Send for Sender<T> {}
unsafe impl<T: Send> Sync for Sender<T> {}

/// The flavor's channel was made for messages of type `T`.
pub(crate) struct Receiver<T> {
    flavor: ReceiverFlavor,
    marker: PhantomData<fn(T) -> T>,
}
unsafe impl<T: Send> Send for Receiver<T> {}
unsafe impl<T: Send> Sync for Receiver<T> {}

/// # Safety: the channel of the flavors was made for messages of type `T`.
unsafe fn typed<T>(s: SenderFlavor, r: ReceiverFlavor) -> (Sender<T>, Receiver<T>) {
    (Sender { flavor: s, marker: PhantomData }, Receiver { flavor: r, marker: PhantomData })
}
pub(crate) fn channel<T>() -> (Sender<T>, Receiver<T>) {
    let (s, r) = counter::new(list::Channel::new::<T>());
    // SAFETY: made for `T` just above.
    unsafe { typed(SenderFlavor::List(s), ReceiverFlavor::List(r)) }
}
pub(crate) fn sync_channel<T>(cap: usize) -> (Sender<T>, Receiver<T>) {
    // SAFETY: both channels are made for `T`; a zero one keeps nothing of it.
    if cap == 0 {
        let (s, r) = counter::new(zero::Channel::new());
        unsafe { typed(SenderFlavor::Zero(s), ReceiverFlavor::Zero(r)) }
    } else {
        let (s, r) = counter::new(array::Channel::with_capacity::<T>(cap));
        unsafe { typed(SenderFlavor::Array(s), ReceiverFlavor::Array(r)) }
    }
}
impl<T> Sender<T> {
    #[relax(hot)]
    pub(crate) fn send(&self, msg: T) -> Result<(), super::mpsc::SendError<T>> {
        // SAFETY: the channel is of `T`.
        let result = unsafe { match &self.flavor {
            SenderFlavor::Array(c) => c.send(msg),
            SenderFlavor::List(c) => c.send(msg),
            SenderFlavor::Zero(c) => c.send(msg),
        } };
        result.map_err(super::mpsc::SendError)
    }
    #[relax(hot)]
    pub(crate) fn try_send(&self, msg: T) -> Result<(), TrySendError<T>> {
        // SAFETY: the channel is of `T`.
        unsafe { match &self.flavor {
            SenderFlavor::Array(c) => c.try_send(msg),
            SenderFlavor::List(c) => c.send(msg).map_err(TrySendError::Disconnected),
            SenderFlavor::Zero(c) => c.try_send(msg),
        } }
    }
}
impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        // SAFETY: this is the sender's end.
        unsafe { self.flavor.release() }
    }
}
impl<T> Receiver<T> {
    #[relax(hot)]
    pub(crate) fn recv(&self, deadline: Option<Instant>) -> Result<T, RecvTimeoutError> {
        // SAFETY: the channel is of `T`.
        unsafe { match &self.flavor {
            ReceiverFlavor::Array(c) => c.recv(deadline),
            ReceiverFlavor::List(c) => c.recv(deadline),
            ReceiverFlavor::Zero(c) => c.recv(deadline),
        } }
    }
    #[relax(hot)]
    pub(crate) fn try_recv(&self, ) -> Result<T, TryRecvError> {
        // SAFETY: the channel is of `T`.
        unsafe { match &self.flavor {
            ReceiverFlavor::Array(c) => c.try_recv(),
            ReceiverFlavor::List(c) => c.try_recv(),
            ReceiverFlavor::Zero(c) => c.try_recv(),
        } }
    }
}
impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        // SAFETY: this is the receiver's end.
        unsafe { self.flavor.release() }
    }
}
impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        Sender { flavor: self.flavor.acquire(), marker: PhantomData }
    }
}
