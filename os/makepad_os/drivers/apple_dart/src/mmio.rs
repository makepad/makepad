//! Register access for an Apple Silicon register block: the [`MmioBus`] seam (MakepadOS core's
//! `drv::Mmio`), [`PhysMmio`], the volatile binding the kernel uses, a polling helper, and the
//! mock register file, clock and DMA memory of the host tests.

pub use makepad_os_core::drv::Mmio as MmioBus;
use makepad_os_core::drv::Clock;
use makepad_os_core::hal::HalError;

/// A mapped device register block: `base` is the virtual address the kernel mapped it at
/// (device-nGnRnE attributes), `len` its size in bytes.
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

impl MmioBus for PhysMmio {
    fn r8(&self, off: u32) -> u8 {
        // SAFETY: in range of the mapping (checked); the constructor's contract covers the rest.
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
    /// Apple's mailbox and NVMMU registers latch on a single 64-bit access.
    fn r64(&self, off: u32) -> u64 {
        // SAFETY: as above.
        unsafe { core::ptr::read_volatile(self.addr(off, 8) as *const u64) }
    }
    fn w64(&self, off: u32, v: u64) {
        // SAFETY: as above.
        unsafe { core::ptr::write_volatile(self.addr(off, 8) as *mut u64, v) }
    }
}

/// Polls `cond` every `step_ns` until it holds, or fails with `HalError::Io` once `timeout_ns`
/// passed by `clock`.
pub fn poll(clock: &impl Clock, timeout_ns: u64, step_ns: u64, mut cond: impl FnMut() -> bool) -> Result<(), HalError> {
    let start = clock.now_ns();
    loop {
        if cond() {
            return Ok(());
        }
        if clock.now_ns().wrapping_sub(start) >= timeout_ns {
            return if cond() { Ok(()) } else { Err(HalError::Io) };
        }
        clock.wait(step_ns);
    }
}

/// Host-test doubles: a register file with a write log and behaviour hooks, a virtual clock,
/// and DMA memory addressable by bus address (so a test can walk structures as the device does).
#[cfg(test)]
pub mod mock {
    use alloc::boxed::Box;
    use alloc::collections::BTreeMap;
    use alloc::rc::Rc;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::cell::{Cell, RefCell};
    use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
    use makepad_os_core::hal::HalError;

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

    /// Cloneable mock register block; all clones see the same registers.
    #[derive(Clone, Default)]
    pub struct MockMmio(Rc<RefCell<Inner>>);

    impl MockMmio {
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
        pub fn clear_writes(&self) {
            self.0.borrow_mut().regs.writes.clear()
        }
    }

    impl Mmio for MockMmio {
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

    /// Virtual time: `wait` advances it, so timeouts run instantly.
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

    /// One DMA buffer: a zeroed byte array at a bus address.
    #[derive(Clone)]
    pub struct MockBuf {
        pub bus: u64,
        pub mem: Rc<RefCell<Vec<u8>>>,
    }

    impl DmaMem for MockBuf {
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
            let mut b = [0u8; 4];
            self.read(off, &mut b);
            u32::from_le_bytes(b)
        }
        fn w32(&self, off: usize, v: u32) {
            self.write(off, &v.to_le_bytes())
        }
        fn r64(&self, off: usize) -> u64 {
            let mut b = [0u8; 8];
            self.read(off, &mut b);
            u64::from_le_bytes(b)
        }
        fn w64(&self, off: usize, v: u64) {
            self.write(off, &v.to_le_bytes())
        }
    }

    /// A DMA pool handing out 16 KiB-aligned buffers; it keeps every live buffer so a test can
    /// read device memory by bus address, as the device would.
    #[derive(Clone)]
    pub struct MockDma {
        next: Rc<Cell<u64>>,
        pub live: Rc<RefCell<BTreeMap<u64, MockBuf>>>,
    }

    impl MockDma {
        pub fn new(base: u64) -> Self {
            Self { next: Rc::new(Cell::new(base)), live: Rc::default() }
        }
        fn find(&self, bus: u64, len: usize) -> (MockBuf, usize) {
            let live = self.live.borrow();
            let (start, buf) = live.range(..=bus).next_back().expect("bus address inside a live DMA buffer");
            let off = (bus - start) as usize;
            assert!(off + len <= buf.len(), "bus range {bus:#x}+{len} runs past its buffer");
            (buf.clone(), off)
        }
        pub fn read(&self, bus: u64, dst: &mut [u8]) {
            let (buf, off) = self.find(bus, dst.len());
            buf.read(off, dst)
        }
        pub fn write(&self, bus: u64, src: &[u8]) {
            let (buf, off) = self.find(bus, src.len());
            buf.write(off, src)
        }
        pub fn r64(&self, bus: u64) -> u64 {
            let mut b = [0u8; 8];
            self.read(bus, &mut b);
            u64::from_le_bytes(b)
        }
        pub fn live_count(&self) -> usize {
            self.live.borrow().len()
        }
    }

    impl DmaAlloc for MockDma {
        type Buf = MockBuf;
        fn alloc(&mut self, bytes: usize, _below_4g: bool) -> Result<MockBuf, HalError> {
            let len = bytes.max(1).next_multiple_of(0x4000);
            let bus = self.next.get();
            self.next.set(bus + len as u64);
            let buf = MockBuf { bus, mem: Rc::new(RefCell::new(vec![0; len])) };
            self.live.borrow_mut().insert(bus, buf.clone());
            Ok(buf)
        }
        fn free(&mut self, buf: MockBuf) {
            self.live.borrow_mut().remove(&buf.bus);
        }
    }
}
