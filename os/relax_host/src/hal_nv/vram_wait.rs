//! A resize makes a window's new surfaces before the old ones are freed, so near its quota a
//! session may be refused VRAM that its own frees are about to give back. A refused
//! allocation is asked again at every free. Until then what it is for waits when a free is
//! already on its way, and counts as failed when none is: a frame that waited for it could
//! hold back the very free it needs.

/// A session's frees on their way to the GPU, and the allocations it was refused.
#[derive(Debug)]
pub(crate) struct VramWait<R> {
    frees: u32,
    refused: Vec<R>,
}

impl<R> Default for VramWait<R> {
    fn default() -> Self {
        VramWait { frees: 0, refused: Vec::new() }
    }
}

impl<R> VramWait<R> {
    /// A free was asked for; `freed` answers it.
    pub(crate) fn freeing(&mut self) {
        self.frees += 1;
    }

    /// An allocation found no VRAM: kept for the next free. True when one is on its way.
    pub(crate) fn refused(&mut self, request: R) -> bool {
        self.refused.push(request);
        self.frees != 0
    }

    /// A free came back: the allocations to ask again.
    pub(crate) fn freed(&mut self) -> Vec<R> {
        self.frees = self.frees.saturating_sub(1);
        std::mem::take(&mut self.refused)
    }
}
