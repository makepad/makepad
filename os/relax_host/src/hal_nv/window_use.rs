//! A child's window is drawn by its session and sampled by its parent's, each on a channel of
//! its own: neither waits for the other on the CPU, so each frame asks whether it may go.

use std::sync::{Arc, Weak};

/// Who uses a child's window now: a frame of its own being handed to the GPU, and the other
/// sessions whose frames sample it until a fence of theirs.
#[derive(Debug, Default)]
pub(crate) struct WindowUse {
    drawing: bool,
    /// Reader, and the fence its frames read until (None: one is being handed over).
    reads: Vec<(u64, Option<u64>)>,
    /// Host copies run on the independent copy engine, even with shared graphics queues.
    captures: Weak<()>,
}

impl WindowUse {
    /// A frame of its own is being handed to its GPU: nothing samples it until `drawn`.
    pub(crate) fn draw(&mut self) {
        self.drawing = true;
    }

    pub(crate) fn drawn(&mut self) {
        self.drawing = false;
    }

    pub(crate) fn drawing(&self) -> bool {
        self.drawing
    }

    /// A queued read keeps this slot pinned through its last copy fence. The
    /// worker owns the pin, so a host timeout cannot release a live transfer.
    pub(crate) fn capture(&mut self) -> Option<Arc<()>> {
        if self.drawing { return None }
        let pin = self.captures.upgrade().unwrap_or_default();
        self.captures = Arc::downgrade(&pin);
        Some(pin)
    }

    pub(crate) fn capturing(&self) -> bool {
        self.captures.strong_count() != 0
    }

    /// `reader`'s frames sample it until `fence` of `reader`'s (None: while one is handed over).
    /// A reader's fences only grow, so its newest read stands for all of its earlier ones.
    pub(crate) fn read(&mut self, reader: u64, fence: Option<u64>) {
        match self.reads.iter_mut().find(|(owner, _)| *owner == reader) {
            Some(read) => read.1 = fence,
            None => self.reads.push((reader, fence)),
        }
    }

    /// No frame of another session reads it any more, so the next frame may draw into it.
    /// `poll` gives a reader's completed fence and whether its channel stopped; None: the reader
    /// is gone. A gone or stopped reader reads nothing.
    pub(crate) fn reads_done(&mut self, mut poll: impl FnMut(u64) -> Option<(u64, bool)>) -> bool {
        self.reads.retain(|&(owner, fence)| match poll(owner) {
            Some((done, false)) => fence.is_none_or(|fence| done < fence),
            _ => false,
        });
        self.reads.is_empty()
    }
}
