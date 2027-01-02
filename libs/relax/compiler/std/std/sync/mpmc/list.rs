//! Port of real std's mpmc list (MIT/Apache-2.0).
//! Unbounded channel implemented as a linked list.
//!
//! One body for every message type: the channel keeps its blocks' layout, and only `send` and
//! `read` know the type.

use alloc::alloc::{alloc_zeroed, dealloc, handle_alloc_error, Layout};

use super::context::Context;
use super::error::*;
use super::select::{Operation, Selected};
use super::utils::{Backoff, CachePadded};
use super::waker::SyncWaker;
use core::cell::UnsafeCell;
use core::mem::{self, MaybeUninit};
use core::ptr;
use crate::sync::atomic::{self, AtomicPtr, AtomicUsize, Ordering};
use crate::time::Instant;

// Bits indicating the state of a slot:
// * If a message has been written into the slot, `WRITE` is set.
// * If a message has been read from the slot, `READ` is set.
// * If the block is being destroyed, `DESTROY` is set.
const WRITE: usize = 1;
const READ: usize = 2;
const DESTROY: usize = 4;

// Each block covers one "lap" of indices.
const LAP: usize = 32;
// The maximum number of messages a block can hold.
const BLOCK_CAP: usize = LAP - 1;
// How many lower bits are reserved for metadata.
const SHIFT: usize = 1;
// Has two different purposes:
// * If set in head, indicates that the block is not the last one.
// * If set in tail, indicates that the channel is disconnected.
const MARK_BIT: usize = 1;

/// A slot in a block. The state comes first: it is read without knowing `T`.
#[repr(C)]
struct Slot<T> {
    /// The state of the slot.
    state: AtomicUsize,

    /// The message.
    msg: UnsafeCell<MaybeUninit<T>>,
}

/// Waits until a message is written into the slot of `state`.
fn wait_write(state: &AtomicUsize) {
    let backoff = Backoff::new();
    while state.load(Ordering::Acquire) & WRITE == 0 {
        backoff.spin_heavy();
    }
}

/// A block in a linked list, as its messages' type sees it.
///
/// Each block in the list can hold up to `BLOCK_CAP` messages.
#[repr(C)]
struct TypedBlock<T> {
    block: Block,

    /// Slots for messages.
    slots: [Slot<T>; BLOCK_CAP],
}

/// The head of every block.
struct Block {
    /// The next block in the linked list.
    next: AtomicPtr<Block>,
}

impl Block {
    /// Waits until the next pointer is set.
    fn wait_next(&self) -> *mut Block {
        let backoff = Backoff::new();
        loop {
            let next = self.next.load(Ordering::Acquire);
            if !next.is_null() {
                return next;
            }
            backoff.spin_heavy();
        }
    }
}

/// What a channel knows of its messages' type: how to make a `TypedBlock`, find its slots and
/// drop a message.
struct BlockType {
    layout: Layout,

    /// The offset of the first slot in a block.
    slots: usize,

    /// The size of a slot.
    slot_size: usize,

    /// Drops the message in a slot, for messages that need it.
    drop_msg: Option<unsafe fn(*mut u8)>,
}

/// Drops the message in the `Slot<T>` at `slot`.
unsafe fn drop_msg<T>(slot: *mut u8) {
    // SAFETY: the caller passes a slot whose message is written and will not be read.
    unsafe { (*(*(slot as *mut Slot<T>)).msg.get()).assume_init_drop() }
}

impl BlockType {
    const fn of<T>() -> BlockType {
        BlockType {
            layout: Layout::new::<TypedBlock<T>>(),
            slots: mem::offset_of!(TypedBlock<T>, slots),
            slot_size: mem::size_of::<Slot<T>>(),
            drop_msg: if mem::needs_drop::<T>() { Some(drop_msg::<T>) } else { None },
        }
    }

    /// Creates an empty block.
    fn new_block(&self) -> *mut Block {
        // SAFETY: a block is never empty, and all zero is an empty one: a null `next`, slots with
        // no state bit set and uninitialized messages.
        let block = unsafe { alloc_zeroed(self.layout) };
        if block.is_null() { handle_alloc_error(self.layout); }
        block as *mut Block
    }

    /// # Safety: `block` came from `new_block` and nothing uses it any more.
    unsafe fn free_block(&self, block: *mut Block) {
        unsafe { dealloc(block as *mut u8, self.layout) }
    }

    /// The slot at `offset`, whose first field is its state.
    ///
    /// # Safety: `block` came from `new_block` and `offset` is below `BLOCK_CAP`.
    #[inline]
    unsafe fn slot(&self, block: *mut Block, offset: usize) -> *mut u8 {
        unsafe { (block as *mut u8).add(self.slots + offset * self.slot_size) }
    }

    /// Sets the `DESTROY` bit in slots starting from `start` and destroys the block.
    ///
    /// # Safety: every message of the block was taken by a reader, and this thread was the last
    /// one or was asked by `DESTROY` to go on.
    unsafe fn destroy(&self, block: *mut Block, start: usize) {
        // It is not necessary to set the `DESTROY` bit in the last slot because that slot has
        // begun destruction of the block.
        for i in start..BLOCK_CAP - 1 {
            // SAFETY: the block lives until its last reader is done, which is what this looks for.
            let state = unsafe { &*(self.slot(block, i) as *const AtomicUsize) };

            // Mark the `DESTROY` bit if a thread is still using the slot.
            if state.load(Ordering::Acquire) & READ == 0
                && state.fetch_or(DESTROY, Ordering::AcqRel) & READ == 0
            {
                // If a thread is still using the slot, it will continue destruction of the block.
                return;
            }
        }

        // No thread is using the block, now it is safe to destroy it.
        unsafe { self.free_block(block) };
    }
}

/// The block a sender may have to install, freed if it is not.
struct SpareBlock<'a> {
    ty: &'a BlockType,
    block: *mut Block,
}

impl Drop for SpareBlock<'_> {
    fn drop(&mut self) {
        if !self.block.is_null() {
            // SAFETY: a spare was never installed.
            unsafe { self.ty.free_block(self.block) };
        }
    }
}

/// A position in a channel.
struct Position {
    /// The index in the channel.
    index: AtomicUsize,

    /// The block in the linked list.
    block: AtomicPtr<Block>,
}

/// The token type for the list flavor.
struct ListToken {
    /// The block of slots, or null when the channel is disconnected.
    block: *mut Block,

    /// The offset into the block.
    offset: usize,
}

impl Default for ListToken {
    #[inline]
    fn default() -> Self {
        ListToken { block: ptr::null_mut(), offset: 0 }
    }
}

/// Unbounded channel implemented as a linked list.
///
/// Each message sent into the channel is assigned a sequence number, i.e. an index. Indices are
/// represented as numbers of type `usize` and wrap on overflow.
///
/// Consecutive messages are grouped into blocks in order to put less pressure on the allocator and
/// improve cache efficiency.
pub(crate) struct Channel {
    /// The head of the channel.
    head: CachePadded<Position>,

    /// The tail of the channel.
    tail: CachePadded<Position>,

    /// Receivers waiting while the channel is empty and not disconnected.
    receivers: SyncWaker,

    /// The blocks of the channel's message type.
    ty: BlockType,
}

impl Channel {
    /// Creates a new unbounded channel for messages of type `T`.
    pub(crate) fn new<T>() -> Self {
        Self::with_blocks(BlockType::of::<T>())
    }

    fn with_blocks(ty: BlockType) -> Self {
        Channel {
            head: CachePadded::new(Position {
                block: AtomicPtr::new(ptr::null_mut()),
                index: AtomicUsize::new(0),
            }),
            tail: CachePadded::new(Position {
                block: AtomicPtr::new(ptr::null_mut()),
                index: AtomicUsize::new(0),
            }),
            receivers: SyncWaker::new(),
            ty,
        }
    }

    /// Attempts to reserve a slot for sending a message.
    // Which sender installs the next block changes between runs; the other drops its spare.
    #[relax(keep_reachable)]
    #[relax(hot)]
    fn start_send(&self, token: &mut ListToken) {
        let backoff = Backoff::new();
        let mut tail = self.tail.index.load(Ordering::Acquire);
        let mut block = self.tail.block.load(Ordering::Acquire);
        let mut spare = SpareBlock { ty: &self.ty, block: ptr::null_mut() };

        loop {
            // Check if the channel is disconnected.
            if tail & MARK_BIT != 0 {
                token.block = ptr::null_mut();
                return;
            }

            // Calculate the offset of the index into the block.
            let offset = (tail >> SHIFT) % LAP;

            // If we reached the end of the block, wait until the next one is installed.
            if offset == BLOCK_CAP {
                backoff.spin_heavy();
                tail = self.tail.index.load(Ordering::Acquire);
                block = self.tail.block.load(Ordering::Acquire);
                continue;
            }

            // If we're going to have to install the next block, allocate it in advance in order to
            // make the wait for other threads as short as possible.
            if offset + 1 == BLOCK_CAP && spare.block.is_null() {
                spare.block = self.ty.new_block();
            }

            // If this is the first message to be sent into the channel, we need to allocate the
            // first block and install it.
            if block.is_null() {
                let new = self.ty.new_block();

                if self
                    .tail
                    .block
                    .compare_exchange(block, new, Ordering::Release, Ordering::Relaxed)
                    .is_ok()
                {
                    // This yield point leaves the channel in a half-initialized state where the
                    // tail.block pointer is set but the head.block is not. This is used to
                    // facilitate the test in src/tools/miri/tests/pass/issues/issue-139553.rs
                    #[cfg(miri)]
                    crate::thread::yield_now();
                    self.head.block.store(new, Ordering::Release);
                    block = new;
                } else {
                    // An earlier turn's spare is freed as this one takes its place.
                    spare = SpareBlock { ty: &self.ty, block: new };
                    tail = self.tail.index.load(Ordering::Acquire);
                    block = self.tail.block.load(Ordering::Acquire);
                    continue;
                }
            }

            let new_tail = tail + (1 << SHIFT);

            // Try advancing the tail forward.
            match self.tail.index.compare_exchange_weak(
                tail,
                new_tail,
                Ordering::SeqCst,
                Ordering::Acquire,
            ) {
                Ok(_) => unsafe {
                    // If we've reached the end of the block, install the next one.
                    if offset + 1 == BLOCK_CAP {
                        let next_block = mem::replace(&mut spare.block, ptr::null_mut());
                        self.tail.block.store(next_block, Ordering::Release);
                        self.tail.index.fetch_add(1 << SHIFT, Ordering::Release);
                        (*block).next.store(next_block, Ordering::Release);
                    }

                    token.block = block;
                    token.offset = offset;
                    return;
                },
                Err(_) => {
                    backoff.spin_light();
                    tail = self.tail.index.load(Ordering::Acquire);
                    block = self.tail.block.load(Ordering::Acquire);
                }
            }
        }
    }

    /// Attempts to reserve a slot for receiving a message.
    #[relax(hot)]
    fn start_recv(&self, token: &mut ListToken) -> bool {
        let backoff = Backoff::new();
        let mut head = self.head.index.load(Ordering::Acquire);
        let mut block = self.head.block.load(Ordering::Acquire);

        loop {
            // Calculate the offset of the index into the block.
            let offset = (head >> SHIFT) % LAP;

            // If we reached the end of the block, wait until the next one is installed.
            if offset == BLOCK_CAP {
                backoff.spin_heavy();
                head = self.head.index.load(Ordering::Acquire);
                block = self.head.block.load(Ordering::Acquire);
                continue;
            }

            let mut new_head = head + (1 << SHIFT);

            if new_head & MARK_BIT == 0 {
                atomic::fence(Ordering::SeqCst);
                let tail = self.tail.index.load(Ordering::Relaxed);

                // If the tail equals the head, that means the channel is empty.
                if head >> SHIFT == tail >> SHIFT {
                    // If the channel is disconnected...
                    if tail & MARK_BIT != 0 {
                        // ...then receive an error.
                        token.block = ptr::null_mut();
                        return true;
                    } else {
                        // Otherwise, the receive operation is not ready.
                        return false;
                    }
                }

                // If head and tail are not in the same block, set `MARK_BIT` in head.
                if (head >> SHIFT) / LAP != (tail >> SHIFT) / LAP {
                    new_head |= MARK_BIT;
                }
            }

            // The block can be null here only if the first message is being sent into the channel.
            // In that case, just wait until it gets initialized.
            if block.is_null() {
                backoff.spin_heavy();
                head = self.head.index.load(Ordering::Acquire);
                block = self.head.block.load(Ordering::Acquire);
                continue;
            }

            // Try moving the head index forward.
            match self.head.index.compare_exchange_weak(
                head,
                new_head,
                Ordering::SeqCst,
                Ordering::Acquire,
            ) {
                Ok(_) => unsafe {
                    // If we've reached the end of the block, move to the next one.
                    if offset + 1 == BLOCK_CAP {
                        let next = (*block).wait_next();
                        let mut next_index = (new_head & !MARK_BIT).wrapping_add(1 << SHIFT);
                        if !(*next).next.load(Ordering::Relaxed).is_null() {
                            next_index |= MARK_BIT;
                        }

                        self.head.block.store(next, Ordering::Release);
                        self.head.index.store(next_index, Ordering::Release);
                    }

                    token.block = block;
                    token.offset = offset;
                    return true;
                },
                Err(_) => {
                    backoff.spin_light();
                    head = self.head.index.load(Ordering::Acquire);
                    block = self.head.block.load(Ordering::Acquire);
                }
            }
        }
    }

    /// Marks the reserved slot of `state` as written and wakes a sleeping receiver.
    fn finish_send(&self, state: &AtomicUsize) {
        state.fetch_or(WRITE, Ordering::Release);
        self.receivers.notify();
    }

    /// Marks the slot of `token` as read.
    ///
    /// # Safety: the message was moved out of the slot, which `start_recv` reserved.
    unsafe fn finish_recv(&self, token: &ListToken) {
        // Destroy the block if we've reached the end, or if another thread wanted to destroy but
        // couldn't because we were busy reading from the slot.
        // SAFETY: a block lives until all its slots are read, and this one was not until now.
        unsafe {
            if token.offset + 1 == BLOCK_CAP {
                self.ty.destroy(token.block, 0);
            } else {
                let state = &*(self.ty.slot(token.block, token.offset) as *const AtomicUsize);
                if state.fetch_or(READ, Ordering::AcqRel) & DESTROY != 0 {
                    self.ty.destroy(token.block, token.offset + 1);
                }
            }
        }
    }

    /// Reads the message of the slot `token` holds.
    ///
    /// # Safety: `T` is the channel's message type, and `start_recv` reserved the slot.
    unsafe fn read<T>(&self, token: &ListToken) -> T {
        // SAFETY: the slot is this thread's until finish_recv, and holds a message once written.
        unsafe {
            let slot = (*(token.block as *mut TypedBlock<T>)).slots.get_unchecked(token.offset);
            wait_write(&slot.state);
            let msg = slot.msg.get().read().assume_init();
            self.finish_recv(token);
            msg
        }
    }

    /// Sends a message into the channel; a disconnected one gives it back.
    ///
    /// # Safety: `T` is the channel's message type.
    #[relax(hot)]
    pub(crate) unsafe fn send<T>(&self, msg: T) -> Result<(), T> {
        let token = &mut ListToken::default();
        self.start_send(token);
        if token.block.is_null() {
            return Err(msg);
        }
        // SAFETY: start_send reserved the slot for this thread, in a block of `T` slots.
        unsafe {
            let slot = (*(token.block as *mut TypedBlock<T>)).slots.get_unchecked(token.offset);
            slot.msg.get().write(MaybeUninit::new(msg));
            self.finish_send(&slot.state);
        }
        Ok(())
    }

    /// Attempts to receive a message without blocking.
    ///
    /// # Safety: `T` is the channel's message type.
    #[relax(hot)]
    pub(crate) unsafe fn try_recv<T>(&self) -> Result<T, TryRecvError> {
        let token = &mut ListToken::default();
        if !self.start_recv(token) {
            return Err(TryRecvError::Empty);
        }
        if token.block.is_null() {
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
        let token = &mut ListToken::default();
        self.wait_recv(token, deadline)?;
        // SAFETY: wait_recv reserved the slot.
        Ok(unsafe { self.read(token) })
    }

    /// Blocks until a slot is reserved for receiving a message.
    fn wait_recv(&self, token: &mut ListToken, deadline: Option<Instant>) -> Result<(), RecvTimeoutError> {
        loop {
            if self.start_recv(token) {
                return if token.block.is_null() { Err(RecvTimeoutError::Disconnected) } else { Ok(()) };
            }

            if let Some(d) = deadline {
                if Instant::now() >= d {
                    return Err(RecvTimeoutError::Timeout);
                }
            }

            // Prepare for blocking until a sender wakes us up.
            Context::with(|cx| {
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
            // Load the tail index, then load the head index.
            let mut tail = self.tail.index.load(Ordering::SeqCst);
            let mut head = self.head.index.load(Ordering::SeqCst);

            // If the tail index didn't change, we've got consistent indices to work with.
            if self.tail.index.load(Ordering::SeqCst) == tail {
                // Erase the lower bits.
                tail &= !((1 << SHIFT) - 1);
                head &= !((1 << SHIFT) - 1);

                // Fix up indices if they fall onto block ends.
                if (tail >> SHIFT) & (LAP - 1) == LAP - 1 {
                    tail = tail.wrapping_add(1 << SHIFT);
                }
                if (head >> SHIFT) & (LAP - 1) == LAP - 1 {
                    head = head.wrapping_add(1 << SHIFT);
                }

                // Rotate indices so that head falls into the first block.
                let lap = (head >> SHIFT) / LAP;
                tail = tail.wrapping_sub((lap * LAP) << SHIFT);
                head = head.wrapping_sub((lap * LAP) << SHIFT);

                // Remove the lower bits.
                tail >>= SHIFT;
                head >>= SHIFT;

                // Return the difference minus the number of blocks between tail and head.
                return tail - head - tail / LAP;
            }
        }
    }

    /// Returns the capacity of the channel.
    pub(crate) fn capacity(&self) -> Option<usize> {
        None
    }

    /// Disconnects senders and wakes up all blocked receivers.
    ///
    /// Returns `true` if this call disconnected the channel.
    pub(crate) fn disconnect_senders(&self) -> bool {
        let tail = self.tail.index.fetch_or(MARK_BIT, Ordering::SeqCst);

        if tail & MARK_BIT == 0 {
            self.receivers.disconnect();
            true
        } else {
            false
        }
    }

    /// Disconnects receivers.
    ///
    /// Returns `true` if this call disconnected the channel.
    pub(crate) fn disconnect_receivers(&self) -> bool {
        let tail = self.tail.index.fetch_or(MARK_BIT, Ordering::SeqCst);

        if tail & MARK_BIT == 0 {
            // If receivers are dropped first, discard all messages to free
            // memory eagerly.
            self.discard_all_messages();
            true
        } else {
            false
        }
    }

    /// Discards all messages.
    ///
    /// This method should only be called when all receivers are dropped.
    fn discard_all_messages(&self) {
        let backoff = Backoff::new();
        let mut tail = self.tail.index.load(Ordering::Acquire);
        loop {
            let offset = (tail >> SHIFT) % LAP;
            if offset != BLOCK_CAP {
                break;
            }

            // New updates to tail will be rejected by MARK_BIT and aborted unless it's
            // at boundary. We need to wait for the updates take affect otherwise there
            // can be memory leaks.
            backoff.spin_heavy();
            tail = self.tail.index.load(Ordering::Acquire);
        }

        let mut head = self.head.index.load(Ordering::Acquire);
        // The channel may be uninitialized, so we have to swap to avoid overwriting any sender's attempts
        // to initialize the first block before noticing that the receivers disconnected. Late allocations
        // will be deallocated by the sender in Drop.
        let mut block = self.head.block.swap(ptr::null_mut(), Ordering::AcqRel);

        // If we're going to be dropping messages we need to synchronize with initialization
        if head >> SHIFT != tail >> SHIFT {
            // The block can be null here only if a sender is in the process of initializing the
            // channel while another sender managed to send a message by inserting it into the
            // semi-initialized channel and advanced the tail.
            // In that case, just wait until it gets initialized.
            while block.is_null() {
                backoff.spin_heavy();
                block = self.head.block.swap(ptr::null_mut(), Ordering::AcqRel);
            }
        }
        // After this point `head.block` is not modified again and it will be deallocated if it's
        // non-null. The `Drop` code of the channel, which runs after this function, also attempts
        // to deallocate `head.block` if it's non-null. Therefore this function must maintain the
        // invariant that if a deallocation of head.block is attempted then it must also be set to
        // NULL. Failing to do so will lead to the Drop code attempting a double free. For this
        // reason both reads above do an atomic swap instead of a simple atomic load.

        unsafe {
            // Drop all messages between head and tail and deallocate the heap-allocated blocks.
            while head >> SHIFT != tail >> SHIFT {
                let offset = (head >> SHIFT) % LAP;

                if offset < BLOCK_CAP {
                    // Drop the message in the slot.
                    let slot = self.ty.slot(block, offset);
                    wait_write(&*(slot as *const AtomicUsize));
                    if let Some(drop_msg) = self.ty.drop_msg { drop_msg(slot); }
                } else {
                    (*block).wait_next();
                    // Deallocate the block and move to the next one.
                    let next = (*block).next.load(Ordering::Acquire);
                    self.ty.free_block(block);
                    block = next;
                }

                head = head.wrapping_add(1 << SHIFT);
            }

            // Deallocate the last remaining block.
            if !block.is_null() {
                self.ty.free_block(block);
            }
        }

        head &= !MARK_BIT;
        self.head.index.store(head, Ordering::Release);
    }

    /// Returns `true` if the channel is disconnected.
    pub(crate) fn is_disconnected(&self) -> bool {
        self.tail.index.load(Ordering::SeqCst) & MARK_BIT != 0
    }

    /// Returns `true` if the channel is empty.
    pub(crate) fn is_empty(&self) -> bool {
        let head = self.head.index.load(Ordering::SeqCst);
        let tail = self.tail.index.load(Ordering::SeqCst);
        head >> SHIFT == tail >> SHIFT
    }

    /// Returns `true` if the channel is full.
    pub(crate) fn is_full(&self) -> bool {
        false
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        let mut head = self.head.index.load(Ordering::Relaxed);
        let mut tail = self.tail.index.load(Ordering::Relaxed);
        let mut block = self.head.block.load(Ordering::Relaxed);

        // Erase the lower bits.
        head &= !((1 << SHIFT) - 1);
        tail &= !((1 << SHIFT) - 1);

        unsafe {
            // Drop all messages between head and tail and deallocate the heap-allocated blocks.
            while head != tail {
                let offset = (head >> SHIFT) % LAP;

                if offset < BLOCK_CAP {
                    // Drop the message in the slot.
                    if let Some(drop_msg) = self.ty.drop_msg { drop_msg(self.ty.slot(block, offset)); }
                } else {
                    // Deallocate the block and move to the next one.
                    let next = (*block).next.load(Ordering::Relaxed);
                    self.ty.free_block(block);
                    block = next;
                }

                head = head.wrapping_add(1 << SHIFT);
            }

            // Deallocate the last remaining block.
            if !block.is_null() {
                self.ty.free_block(block);
            }
        }
    }
}
