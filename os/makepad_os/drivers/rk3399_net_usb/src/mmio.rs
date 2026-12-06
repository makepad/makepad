//! Volatile MMIO for the board, the Rockchip "hiword mask" write helper, and the register and
//! DMA-memory models of the host tests.

use makepad_os_core::drv::Mmio;

/// A mapped device register block: `base` is the virtual address the kernel mapped it at
/// (`mmio_map_phys`, device memory attributes), `len` its size in bytes.
pub struct PhysMmio {
    base: usize,
    len: usize,
}

impl PhysMmio {
    /// # Safety
    /// `base..base + len` must be a live device mapping for as long as this value exists, and
    /// nothing else may own that register block.
    pub const unsafe fn new(base: usize, len: usize) -> Self {
        Self { base, len }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn addr(&self, off: u32, size: usize) -> usize {
        let off = off as usize;
        assert!(off + size <= self.len && off % size == 0, "MMIO access out of range or unaligned");
        self.base + off
    }
}

impl Mmio for PhysMmio {
    fn r8(&self, off: u32) -> u8 {
        // SAFETY: in range of the mapping (checked), the constructor's contract covers the rest.
        unsafe { core::ptr::read_volatile(self.addr(off, 1) as *const u8) }
    }
    fn r16(&self, off: u32) -> u16 {
        // SAFETY: as above.
        unsafe { core::ptr::read_volatile(self.addr(off, 2) as *const u16) }
    }
    fn r32(&self, off: u32) -> u32 {
        // SAFETY: as above.
        unsafe { core::ptr::read_volatile(self.addr(off, 4) as *const u32) }
    }
    fn w8(&self, off: u32, v: u8) {
        // SAFETY: as above.
        unsafe { core::ptr::write_volatile(self.addr(off, 1) as *mut u8, v) }
    }
    fn w16(&self, off: u32, v: u16) {
        // SAFETY: as above.
        unsafe { core::ptr::write_volatile(self.addr(off, 2) as *mut u16, v) }
    }
    fn w32(&self, off: u32, v: u32) {
        // SAFETY: as above.
        unsafe { core::ptr::write_volatile(self.addr(off, 4) as *mut u32, v) }
    }
}

/// Rockchip GRF/CRU/client registers update only the bits whose mask bit (upper half) is set.
#[inline]
pub const fn hiword(mask: u32, val: u32) -> u32 {
    (mask << 16) | (val & mask)
}

/// Applies a hiword write to a 16-bit register image, as the hardware does.
#[inline]
pub const fn apply_hiword(old: u32, write: u32) -> u32 {
    let mask = write >> 16;
    (old & !mask & 0xffff) | (write & mask)
}

/// Polls `cond` every `step_ns` until it holds or `timeout_ns` passed (by `clock`).
pub fn poll(clock: &impl makepad_os_core::drv::Clock, timeout_ns: u64, step_ns: u64, mut cond: impl FnMut() -> bool) -> bool {
    let start = clock.now_ns();
    loop {
        if cond() {
            return true;
        }
        if clock.now_ns().wrapping_sub(start) >= timeout_ns {
            return cond();
        }
        clock.wait(step_ns);
    }
}

#[cfg(test)]
pub(crate) mod testclock {
    use core::cell::Cell;
    use makepad_os_core::drv::Clock;

    /// Virtual time: `wait` advances it, so timeouts run instantly in tests.
    #[derive(Default)]
    pub struct FakeClock {
        pub now: Cell<u64>,
    }

    impl Clock for FakeClock {
        fn now_ns(&self) -> u64 {
            self.now.get()
        }
        fn wait(&self, ns: u64) {
            self.now.set(self.now.get() + ns.max(1));
        }
    }
}

/// A register simulator for the host tests: a register file with a write log, plus optional
/// hooks that model a block's behaviour (status bits, read-to-clear, FIFOs).
#[cfg(test)]
pub(crate) mod sim {
    use alloc::boxed::Box;
    use alloc::collections::BTreeMap;
    use alloc::rc::Rc;
    use alloc::vec::Vec;
    use core::cell::RefCell;
    use makepad_os_core::drv::Mmio;

    pub use super::testclock::FakeClock;

    pub type ReadHook = Box<dyn FnMut(&mut Regs, u32) -> Option<u32>>;
    pub type WriteHook = Box<dyn FnMut(&mut Regs, u32, u32) -> bool>;

    #[derive(Default)]
    pub struct Regs {
        pub map: BTreeMap<u32, u32>,
        pub writes: Vec<(u32, u32)>,
    }

    impl Regs {
        pub fn get(&self, off: u32) -> u32 {
            self.map.get(&off).copied().unwrap_or(0)
        }
        pub fn set(&mut self, off: u32, v: u32) {
            self.map.insert(off, v);
        }
    }

    #[derive(Default)]
    struct Inner {
        regs: Regs,
        on_read: Option<ReadHook>,
        on_write: Option<WriteHook>,
    }

    /// Cloneable handle; all clones see the same registers.
    #[derive(Clone, Default)]
    pub struct RegSim(Rc<RefCell<Inner>>);

    impl RegSim {
        pub fn new() -> Self {
            Self::default()
        }
        /// `hook(regs, off)` returns `Some(value)` to answer a read itself.
        pub fn on_read(&self, hook: impl FnMut(&mut Regs, u32) -> Option<u32> + 'static) {
            self.0.borrow_mut().on_read = Some(Box::new(hook));
        }
        /// `hook(regs, off, v)` returns `true` if it stored the write itself.
        pub fn on_write(&self, hook: impl FnMut(&mut Regs, u32, u32) -> bool + 'static) {
            self.0.borrow_mut().on_write = Some(Box::new(hook));
        }
        pub fn get(&self, off: u32) -> u32 {
            self.0.borrow().regs.get(off)
        }
        pub fn set(&self, off: u32, v: u32) {
            self.0.borrow_mut().regs.set(off, v)
        }
        pub fn writes(&self) -> Vec<(u32, u32)> {
            self.0.borrow().regs.writes.clone()
        }
    }

    impl Mmio for RegSim {
        fn r8(&self, off: u32) -> u8 {
            self.r32(off) as u8
        }
        fn r16(&self, off: u32) -> u16 {
            self.r32(off) as u16
        }
        fn r32(&self, off: u32) -> u32 {
            let mut g = self.0.borrow_mut();
            let Inner { regs, on_read, .. } = &mut *g;
            if let Some(h) = on_read {
                if let Some(v) = h(regs, off) {
                    return v;
                }
            }
            regs.get(off)
        }
        fn w8(&self, off: u32, v: u8) {
            self.w32(off, u32::from(v))
        }
        fn w16(&self, off: u32, v: u16) {
            self.w32(off, u32::from(v))
        }
        fn w32(&self, off: u32, v: u32) {
            let mut g = self.0.borrow_mut();
            let Inner { regs, on_write, .. } = &mut *g;
            regs.writes.push((off, v));
            let stored = match on_write {
                Some(h) => h(regs, off, v),
                None => false,
            };
            if !stored {
                regs.set(off, v);
            }
        }
    }
}

/// Device-visible memory for the host tests: a zeroed byte array at a fake bus address.
#[cfg(test)]
pub(crate) mod memdma {
    use alloc::rc::Rc;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::cell::RefCell;
    use makepad_os_core::drv::DmaMem;

    #[derive(Clone)]
    pub struct MemDma {
        pub bus: u64,
        pub mem: Rc<RefCell<Vec<u8>>>,
    }

    impl MemDma {
        pub fn new(bus: u64, len: usize) -> Self {
            Self { bus, mem: Rc::new(RefCell::new(vec![0; len])) }
        }
    }

    impl DmaMem for MemDma {
        fn bus(&self) -> u64 {
            self.bus
        }
        fn len(&self) -> usize {
            self.mem.borrow().len()
        }
        fn read(&self, off: usize, dst: &mut [u8]) {
            dst.copy_from_slice(&self.mem.borrow()[off..off + dst.len()]);
        }
        fn write(&self, off: usize, src: &[u8]) {
            self.mem.borrow_mut()[off..off + src.len()].copy_from_slice(src);
        }
        fn r32(&self, off: usize) -> u32 {
            let m = self.mem.borrow();
            u32::from_le_bytes([m[off], m[off + 1], m[off + 2], m[off + 3]])
        }
        fn w32(&self, off: usize, v: u32) {
            self.write(off, &v.to_le_bytes())
        }
        fn r64(&self, off: usize) -> u64 {
            u64::from(self.r32(off)) | u64::from(self.r32(off + 4)) << 32
        }
        fn w64(&self, off: usize, v: u64) {
            self.write(off, &v.to_le_bytes())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hiword_masks_and_applies() {
        assert_eq!(hiword(0x80, 0x80), 0x0080_0080);
        assert_eq!(apply_hiword(0xffff, hiword(0x0f, 0x05)), 0xfff5, "only masked bits change");
    }

    #[test]
    fn sim_hooks_answer_reads_and_writes() {
        let s = sim::RegSim::new();
        s.on_read(|r, off| (off == 4).then(|| r.get(0) + 1));
        s.on_write(|r, off, v| {
            if off == 8 {
                r.set(8, r.get(8) & !v); // write-1-to-clear
                true
            } else {
                false
            }
        });
        s.w32(0, 41);
        s.set(8, 0b111);
        s.w32(8, 0b010);
        assert_eq!((s.r32(4), s.get(8), s.writes().len()), (42, 0b101, 2));
    }
}
