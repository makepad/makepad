// SPDX-License-Identifier: MIT OR Apache-2.0
//! Who may take the last frames. Running out has to cost the one who asks for memory, not the
//! machine: a guest is refused first, then the resident image, and what then is left keeps the
//! kernel's own paths working while the image deals with the refusal.
#![cfg_attr(not(test), forbid(unsafe_code))]

/// On whose behalf a frame is taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameClass {
    /// The kernel itself. Refused only when nothing is left.
    Kernel,
    /// The resident image and its apps.
    Image,
    /// RAM of a virtual machine.
    Guest,
}

/// Frames that stay free for the classes above the one that asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reserve {
    kernel: usize,
    image: usize,
}

impl Reserve {
    /// Of 4 KiB frames: 1/256 of RAM for the kernel (1 to 64 MiB), and in front of it 1/32 that
    /// no guest gets (4 to 512 MiB).
    pub fn of(total: usize) -> Self {
        Self { kernel: (total / 256).clamp(256, 16 << 10), image: (total / 32).clamp(1 << 10, 128 << 10) }
    }

    /// Whether `class` may take `frames` of the `free` ones.
    pub fn admits(self, class: FrameClass, free: usize, frames: usize) -> bool {
        let keep = match class {
            FrameClass::Kernel => 0,
            FrameClass::Image => self.kernel,
            FrameClass::Guest => self.kernel + self.image,
        };
        free.checked_sub(frames).is_some_and(|left| left >= keep)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::abi::{PhysMemKind, PhysMemRegion};
    use makepad_os_core::buddy::{BuddyAllocator, BuddyNode, PhysNodeAccess};
    use std::cell::RefCell;
    use std::collections::HashMap;

    /// The free lists' nodes, without the memory they would lie in.
    #[derive(Default)]
    struct Nodes(RefCell<HashMap<usize, BuddyNode>>);

    impl PhysNodeAccess for Nodes {
        unsafe fn read_node(&self, pfn: usize, _: usize) -> BuddyNode { self.0.borrow()[&pfn] }
        unsafe fn write_node(&self, pfn: usize, _: usize, node: BuddyNode) { self.0.borrow_mut().insert(pfn, node); }
        unsafe fn zero_frames(&self, _: usize, _: usize, _: usize) {}
    }

    #[test]
    fn guests_are_refused_first_then_the_image_and_the_kernel_uses_the_reserve() {
        const FRAMES: usize = 8192;
        let nodes = Nodes::default();
        let mut buddy = BuddyAllocator::<'_, 4096, 12>::new(vec![0; FRAMES].leak(), 0);
        let total = buddy.seed_usable_regions(&nodes, &[PhysMemRegion::new(0, FRAMES as u64 * 4096, PhysMemKind::Usable)], &[]);
        let reserve = Reserve::of(total);
        let mut drain = |class| {
            let mut taken = 0;
            while reserve.admits(class, buddy.free_frames(), 1) && buddy.alloc_order(&nodes, 0).is_some() { taken += 1; }
            (taken, buddy.free_frames())
        };
        assert_eq!(drain(FrameClass::Guest), (total - 1280, 1280));
        assert_eq!(drain(FrameClass::Image), (1024, 256));
        assert_eq!(drain(FrameClass::Guest), (0, 256));
        assert_eq!(drain(FrameClass::Image), (0, 256));
        assert_eq!(drain(FrameClass::Kernel), (256, 0));
    }

    #[test]
    fn a_block_may_not_reach_into_the_reserve() {
        let r = Reserve::of(1 << 20);
        assert_eq!(r, Reserve { kernel: 4096, image: 32768 });
        assert!(r.admits(FrameClass::Image, 4096 + 512, 512) && !r.admits(FrameClass::Image, 4096 + 511, 512));
        assert!(r.admits(FrameClass::Kernel, 512, 512) && !r.admits(FrameClass::Kernel, 511, 512));
    }
}
