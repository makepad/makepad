//! What a range of the x86 address space is reserved for, and whether the image may change it.
#![forbid(unsafe_code)]

use makepad_os_core::abi::{VA_MMAP_BASE, VA_STACK_BASE};
use makepad_os_core::hal::PageFlags;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmaKind {
    /// A page that is touched and not there gets a zeroed frame, mapped with the VMA's `prot`.
    AnonRw,
    /// Code: a touched page gets a zeroed frame mapped twice, at its address as the VMA's
    /// `prot` says (`READ | EXEC`, `READ` alone, or neither: held, see `vma_protect_wx`) and
    /// read+write at `+ WX_ALIAS_DELTA`. With `rw_alias`, a touch of the write alias pages in
    /// too. With `HUGE_2M` in `prot`, a 2 MiB frame is used where the range and memory allow.
    JitCode { rw_alias: bool },
    /// The kernel heap's arenas: paged in like `AnonRw`, but the kernel's own.
    KernelHeap,
    /// The stack of a thread, also of one that runs the image's code: the kernel made it, runs
    /// on it and frees it.
    KernelStack,
    /// Never paged in: a touch is a fault for whoever owns the range.
    Guard,
    /// Was in use, is unmapped, and its addresses are never handed out again.
    Retired,
    /// Host RW-NX view of guest VM physical RAM; owned solely by the hypervisor (`vm_destroy`),
    /// refused by `vma_unmap`, `vma_protect`, and `vma_decommit_range` to prevent UAF.
    GuestRam { vm_id: u32 },
}

impl VmaKind {
    /// Not the image's to unmap, protect, decommit or map over.
    fn kernel_owned(self) -> bool {
        matches!(self, Self::KernelHeap | Self::KernelStack | Self::GuestRam { .. })
    }
}

/// One reservation of virtual address space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vma {
    pub base: u64,
    pub len: u64,
    pub kind: VmaKind,
    pub prot: PageFlags,
}

/// Whether `[va, end)` touches what is the kernel's: a stack, the heap, guest RAM, or an address
/// in between that the kernel has yet to hand out. The one check of every operation the image
/// names a range for. Those can hold the kernel's locks, page tables' journals and the very
/// stack that runs this. `vmas` are the reservations from the first that ends after `va`.
pub fn touches_kernel(vmas: &[Vma], va: u64, end: u64) -> bool {
    (va < VA_MMAP_BASE && end > VA_STACK_BASE) || vmas.iter().take_while(|v| v.base < end).any(|v| v.kind.kernel_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: u64 = 4096;

    #[test]
    fn a_range_that_touches_anything_of_the_kernels_is_refused() {
        let vma = |page: u64, pages: u64, kind| Vma { base: VA_MMAP_BASE + page * PAGE, len: pages * PAGE, kind, prot: PageFlags(0) };
        let touches = |vmas: &[Vma], page: u64, pages: u64| {
            let (va, end) = (VA_MMAP_BASE + page * PAGE, VA_MMAP_BASE + (page + pages) * PAGE);
            let first = vmas.partition_point(|v| v.base + v.len <= va);
            touches_kernel(&vmas[first..], va, end)
        };
        for kind in [VmaKind::KernelHeap, VmaKind::KernelStack, VmaKind::GuestRam { vm_id: 1 }] {
            let vmas = [vma(0, 4, VmaKind::AnonRw), vma(4, 2, kind), vma(8, 4, VmaKind::JitCode { rw_alias: true })];
            for (page, pages) in [(4, 1), (5, 1), (3, 2), (5, 4), (0, 12)] {
                assert!(touches(&vmas, page, pages), "{kind:?} at {page}+{pages}");
            }
            for (page, pages) in [(0, 4), (6, 2), (6, 6), (20, 1)] {
                assert!(!touches(&vmas, page, pages), "{kind:?} at {page}+{pages}");
            }
        }
        let own = [vma(0, 1, VmaKind::Guard), vma(1, 1, VmaKind::Retired), vma(2, 1, VmaKind::AnonRw)];
        assert!(!touches(&own, 0, 3));
    }

    #[test]
    fn the_stack_and_heap_windows_are_the_kernels_even_where_nothing_is_reserved() {
        assert!(touches_kernel(&[], VA_STACK_BASE, VA_STACK_BASE + PAGE));
        assert!(touches_kernel(&[], VA_STACK_BASE - PAGE, VA_STACK_BASE + PAGE), "from below into it");
        assert!(touches_kernel(&[], VA_MMAP_BASE - PAGE, VA_MMAP_BASE + PAGE), "across its end");
        assert!(!touches_kernel(&[], VA_STACK_BASE - PAGE, VA_STACK_BASE));
        assert!(!touches_kernel(&[], VA_MMAP_BASE, VA_MMAP_BASE + PAGE));
    }
}
