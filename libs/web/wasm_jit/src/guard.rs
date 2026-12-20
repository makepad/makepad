//! Private linear memory. Explicit bounds checks deliver Wasm traps. The
//! inaccessible pages on either side are a second line of defence, so no
//! process-wide fault handler or unwinding through native frames is needed.
use makepad_web_wasm::{GuardedMemory, WasmStore, PAGE_SIZE};
use std::ffi::c_void;
use std::ptr::NonNull;

const PROT_NONE: i32 = 0;
const PROT_READ_WRITE: i32 = 3;
const MAP_PRIVATE: i32 = 2;
#[cfg(target_os = "linux")]
const MAP_ANON: i32 = 0x20;
#[cfg(target_os = "macos")]
const MAP_ANON: i32 = 0x1000;

extern "C" {
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
    fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
}

struct Mapping {
    base: NonNull<u8>,
    mapped: usize,
    len: usize,
}

// SAFETY: private anonymous mappings have no thread affinity. Only exclusive
// access to the owner permits a write, protection change or unmap.
unsafe impl Send for Mapping {}
// SAFETY: shared access yields only immutable slices of initialized bytes.
unsafe impl Sync for Mapping {}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the owner holds exactly the original reservation, including both guards.
        unsafe { munmap(self.base.as_ptr().cast(), self.mapped); }
    }
}

impl Mapping {
    fn new(len: usize, capacity: usize) -> Option<Self> {
        if len % PAGE_SIZE != 0 || capacity < len { return None; }
        let mapped = capacity.checked_add(2 * PAGE_SIZE)?;
        if mapped > isize::MAX as usize { return None; }
        // SAFETY: let the OS choose a disjoint, page-aligned anonymous reservation.
        let addr = unsafe { mmap(std::ptr::null_mut(), mapped, PROT_NONE, MAP_ANON | MAP_PRIVATE, -1, 0) };
        if addr as isize == -1 { return None; }
        let Some(base) = NonNull::new(addr.cast()) else {
            // SAFETY: an address-zero mapping still belongs to us.
            unsafe { munmap(addr, mapped); }
            return None;
        };
        let mut memory = Self { base, mapped, len: 0 };
        memory.extend(len).then_some(memory)
    }
    fn data(&self) -> *mut u8 { self.base.as_ptr().wrapping_add(PAGE_SIZE) }
    fn extend(&mut self, len: usize) -> bool {
        if len == self.len { return true; }
        if len < self.len || len % PAGE_SIZE != 0 || len > self.mapped - 2 * PAGE_SIZE { return false; }
        let first = self.data().wrapping_add(self.len);
        // SAFETY: this is an unused suffix of our reservation, excluding both
        // guard pages. The OS supplies zeroes on first access to anonymous pages.
        if unsafe { mprotect(first.cast(), len - self.len, PROT_READ_WRITE) } != 0 { return false; }
        self.len = len;
        true
    }
}

impl GuardedMemory for Mapping {
    fn bytes(&self) -> &[u8] {
        // SAFETY: only the initialized interior is exposed, for the borrow of the owner.
        unsafe { std::slice::from_raw_parts(self.data(), self.len) }
    }
    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: exclusive access to this owner includes the entire writable interior.
        unsafe { std::slice::from_raw_parts_mut(self.data(), self.len) }
    }
    fn grow(&mut self, len: usize) -> bool {
        if self.extend(len) { return true; }
        if len < self.len { return false; }
        // Reserve virtual address space geometrically without committing extra pages.
        let larger = len.checked_next_power_of_two().filter(|&n| n > len);
        let Some(mut new) = larger.and_then(|n| Mapping::new(len, n)).or_else(|| Mapping::new(len, len)) else {
            return false;
        };
        new.bytes_mut()[..self.len].copy_from_slice(self.bytes());
        *self = new;
        true
    }
}

pub(super) fn allocate(len: usize) -> Option<Box<dyn GuardedMemory>> {
    Some(Box::new(Mapping::new(len, len)?))
}

/// Only memory zero can have a raw native address. Shared memories never
/// publish one. Install a guard before native execution has any side effects.
pub(super) fn prepare(store: &mut WasmStore, owner: usize) -> bool {
    let Some(&addr) = store.instances[owner].memories.first() else { return true; };
    let Some(memory) = store.memories.get_mut(addr) else { return false; };
    memory.shared().is_some() || memory.ensure_guarded(allocate)
}
