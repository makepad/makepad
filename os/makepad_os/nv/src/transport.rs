//! The hardware seam: everything the driver needs from the machine (configuration space, BAR0
//! and BAR1, coherent DMA, interrupts, time), behind one trait. MakepadOS implements it over
//! `KernelPalTable` v4 (`jit_host/src/nv_bridge.rs`); the host tests implement it over the
//! Mock-Blackwell device (`SimNvTransport`).

use crate::NvError;
use makepad_os_core::abi::PciDeviceDesc;

/// One coherent DMA buffer as the machine handed it out.
#[derive(Debug)]
pub struct DmaAlloc {
    /// Host-accessible address (write-back, or write-combining on request).
    pub va: *mut u8,
    /// The address the device uses.
    pub dma: u64,
    /// Bytes, a whole number of pages.
    pub len: usize,
}

pub trait NvTransport: Send + Sync {
    fn pci_desc(&self) -> PciDeviceDesc;
    fn pci_cfg_read32(&self, offset: u16) -> Result<u32, NvError>;
    fn pci_cfg_write32(&self, offset: u16, val: u32) -> Result<(), NvError>;
    fn bar0_read32(&self, offset: u32) -> u32;
    fn bar0_write32(&self, offset: u32, val: u32);
    fn bar1_read(&self, offset: u64, dst: &mut [u8]) -> Result<(), NvError>;
    fn bar1_write(&self, offset: u64, src: &[u8]) -> Result<(), NvError>;
    fn dma_alloc(&self, bytes: usize, flags: u32) -> Result<DmaAlloc, NvError>;
    fn dma_free(&self, alloc: DmaAlloc);
    /// Routes interrupt entry `entry` and gives its handle (the same one again when asked again).
    fn enable_irq(&self, entry: u16) -> Result<u32, NvError>;
    /// The interrupt count of `handle` once it is no longer `last_seq`; `GspTimeout("irq")`
    /// after `timeout_ms`.
    fn wait_irq(&self, handle: u32, last_seq: u32, timeout_ms: u32) -> Result<u32, NvError>;
    fn monotonic_ns(&self) -> u64;
    fn delay_us(&self, us: u64);
    /// The interrupt count of `handle` now, without waiting: the snapshot a later `wait_irq`
    /// starts from. Right for every count, `0` and `u32::MAX` included (a count of 0 is the
    /// one a zero-length wait reports as a timeout).
    fn irq_seq(&self, handle: u32) -> Result<u32, NvError> {
        match self.wait_irq(handle, 0, 0) {
            Ok(seq) => Ok(seq),
            Err(NvError::GspTimeout(_)) => Ok(0),
            Err(e) => Err(e),
        }
    }
}

/// Bytes to `dst` from `src` as volatile stores, 8 bytes at a time wherever `dst` is 8-byte
/// aligned (whole 64-bit stores: one PCIe write each on a BAR, full words on coherent DMA),
/// single bytes before and after. `src` needs no alignment.
///
/// # Safety
/// `dst..dst + src.len()` must be valid for writes.
pub unsafe fn volatile_write_bytes(dst: *mut u8, src: &[u8]) {
    let len = src.len();
    let head = ((8 - (dst as usize & 7)) & 7).min(len);
    let mut i = 0;
    while i < head {
        dst.add(i).write_volatile(src[i]);
        i += 1;
    }
    while i + 8 <= len {
        let w = u64::from_ne_bytes(src[i..i + 8].try_into().unwrap());
        (dst.add(i) as *mut u64).write_volatile(w);
        i += 8;
    }
    while i < len {
        dst.add(i).write_volatile(src[i]);
        i += 1;
    }
}

/// Bytes from `src` into `dst` as volatile loads, 8 bytes at a time wherever `src` is 8-byte
/// aligned. `dst` needs no alignment.
///
/// # Safety
/// `src..src + dst.len()` must be valid for reads.
pub unsafe fn volatile_read_bytes(src: *const u8, dst: &mut [u8]) {
    let len = dst.len();
    let head = ((8 - (src as usize & 7)) & 7).min(len);
    let mut i = 0;
    while i < head {
        dst[i] = src.add(i).read_volatile();
        i += 1;
    }
    while i + 8 <= len {
        let w = (src.add(i) as *const u64).read_volatile();
        dst[i..i + 8].copy_from_slice(&w.to_ne_bytes());
        i += 8;
    }
    while i < len {
        dst[i] = src.add(i).read_volatile();
        i += 1;
    }
}

/// `len` bytes of `value` at `dst` as volatile stores, 8 at a time where `dst` is aligned.
///
/// # Safety
/// `dst..dst + len` must be valid for writes.
pub unsafe fn volatile_fill_bytes(dst: *mut u8, len: usize, value: u8) {
    let head = ((8 - (dst as usize & 7)) & 7).min(len);
    let word = u64::from_ne_bytes([value; 8]);
    let mut i = 0;
    while i < head {
        dst.add(i).write_volatile(value);
        i += 1;
    }
    while i + 8 <= len {
        (dst.add(i) as *mut u64).write_volatile(word);
        i += 8;
    }
    while i < len {
        dst.add(i).write_volatile(value);
        i += 1;
    }
}

/// A `DmaAlloc` that goes back to its transport when dropped: no error path can leak one.
/// Access is by offset, bounds-checked; the device shares the memory, so reads and writes are
/// volatile copies.
pub struct DmaBuf<'a, T: NvTransport> {
    tx: &'a T,
    alloc: Option<DmaAlloc>,
}

impl<'a, T: NvTransport> DmaBuf<'a, T> {
    pub fn new(tx: &'a T, bytes: usize, flags: u32) -> Result<Self, NvError> {
        let alloc = tx.dma_alloc(bytes, flags)?;
        if alloc.len < bytes || alloc.va.is_null() {
            let short = alloc.len < bytes;
            tx.dma_free(alloc);
            return Err(if short { NvError::DmaOutOfMemory } else { NvError::InvalidArg("a null DMA address") });
        }
        Ok(Self { tx, alloc: Some(alloc) })
    }

    fn a(&self) -> &DmaAlloc {
        self.alloc.as_ref().expect("a live DMA buffer")
    }

    pub fn dma(&self) -> u64 {
        self.a().dma
    }

    pub fn len(&self) -> usize {
        self.a().len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn span(&self, off: usize, len: usize) -> Result<*mut u8, NvError> {
        let a = self.a();
        match off.checked_add(len) {
            Some(end) if end <= a.len => Ok(unsafe { a.va.add(off) }),
            _ => Err(NvError::InvalidArg("DMA access past the buffer")),
        }
    }

    pub fn write(&self, off: usize, src: &[u8]) -> Result<(), NvError> {
        let p = self.span(off, src.len())?;
        unsafe { volatile_write_bytes(p, src) };
        Ok(())
    }

    pub fn read(&self, off: usize, dst: &mut [u8]) -> Result<(), NvError> {
        let p = self.span(off, dst.len())?;
        unsafe { volatile_read_bytes(p, dst) };
        Ok(())
    }

    pub fn fill(&self, off: usize, len: usize, value: u8) -> Result<(), NvError> {
        let p = self.span(off, len)?;
        unsafe { volatile_fill_bytes(p, len, value) };
        Ok(())
    }

    pub fn write_u32(&self, off: usize, v: u32) -> Result<(), NvError> {
        if off % 4 != 0 {
            return Err(NvError::InvalidArg("unaligned DMA word"));
        }
        let p = self.span(off, 4)?;
        unsafe { (p as *mut u32).write_volatile(v) };
        Ok(())
    }

    pub fn read_u32(&self, off: usize) -> Result<u32, NvError> {
        if off % 4 != 0 {
            return Err(NvError::InvalidArg("unaligned DMA word"));
        }
        let p = self.span(off, 4)?;
        Ok(unsafe { (p as *const u32).read_volatile() })
    }

    pub fn write_u64(&self, off: usize, v: u64) -> Result<(), NvError> {
        if off % 8 != 0 {
            return Err(NvError::InvalidArg("unaligned DMA word"));
        }
        let p = self.span(off, 8)?;
        unsafe { (p as *mut u64).write_volatile(v) };
        Ok(())
    }

    pub fn read_u64(&self, off: usize) -> Result<u64, NvError> {
        if off % 8 != 0 {
            return Err(NvError::InvalidArg("unaligned DMA word"));
        }
        let p = self.span(off, 8)?;
        Ok(unsafe { (p as *const u64).read_volatile() })
    }
}

impl<T: NvTransport> Drop for DmaBuf<'_, T> {
    fn drop(&mut self) {
        if let Some(a) = self.alloc.take() {
            self.tx.dma_free(a);
        }
    }
}

#[cfg(any(test, feature = "mock-hw"))]
pub use sim::SimNvTransport;

#[cfg(any(test, feature = "mock-hw"))]
mod sim {
    //! The driver against the Mock-Blackwell device in this process: host memory stands in
    //! for coherent DMA (bus addresses from 0x1_0000_0000 up), a vector for VRAM, and an
    //! interrupt is a count per entry. Everything the device does happens inside the register
    //! write that asks for it, so time only moves when the driver waits (a virtual clock).

    use super::*;
    use crate::mock_hw::{MockBlackwell, MockConfig, MockIrq, MockMem};
    use std::alloc::{alloc_zeroed, dealloc, Layout};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::Mutex;

    const SIM_DMA_BASE: u64 = 0x1_0000_0000;
    const PAGE: usize = 4096;

    struct Region {
        ptr: *mut u8,
        len: usize,
    }

    pub struct SimMem {
        regions: BTreeMap<u64, Region>,
        next: u64,
        pub vram: Vec<u8>,
    }

    // The regions are this process's own heap blocks; only the transport's lock reaches them.
    unsafe impl Send for SimMem {}

    impl SimMem {
        fn find(&self, addr: u64, len: usize) -> Option<*mut u8> {
            let (&base, r) = self.regions.range(..=addr).next_back()?;
            let off = (addr - base) as usize;
            (off.checked_add(len)? <= r.len).then(|| unsafe { r.ptr.add(off) })
        }
    }

    impl MockMem for SimMem {
        fn sys_read(&self, addr: u64, dst: &mut [u8]) -> bool {
            match self.find(addr, dst.len()) {
                Some(p) => {
                    for (i, b) in dst.iter_mut().enumerate() {
                        *b = unsafe { p.add(i).read_volatile() };
                    }
                    true
                }
                None => false,
            }
        }
        fn sys_write(&self, addr: u64, src: &[u8]) -> bool {
            match self.find(addr, src.len()) {
                Some(p) => {
                    for (i, &b) in src.iter().enumerate() {
                        unsafe { p.add(i).write_volatile(b) };
                    }
                    true
                }
                None => false,
            }
        }
        fn vram_read(&self, off: u64, dst: &mut [u8]) -> bool {
            let off = off as usize;
            match self.vram.get(off..off + dst.len()) {
                Some(s) => {
                    dst.copy_from_slice(s);
                    true
                }
                None => false,
            }
        }
        fn vram_write(&self, off: u64, src: &[u8]) -> bool {
            let off = off as usize;
            let len = self.vram.len();
            if off + src.len() > len {
                return false;
            }
            // The device writes VRAM through `&self` like it writes system memory.
            let p = self.vram.as_ptr() as *mut u8;
            for (i, &b) in src.iter().enumerate() {
                unsafe { p.add(off + i).write_volatile(b) };
            }
            true
        }
    }

    struct SimIrq<'a>(&'a [AtomicU32; 8]);

    impl MockIrq for SimIrq<'_> {
        fn msi(&self, _addr: u64, data: u32) {
            if let Some(c) = self.0.get(data as usize) {
                c.fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    pub struct SimNvTransport {
        hw: Mutex<(MockBlackwell, SimMem)>,
        irqs: [AtomicU32; 8],
        clock_ns: AtomicU64,
        dma_live: AtomicU32,
    }

    impl Default for SimNvTransport {
        fn default() -> Self {
            Self::new(MockConfig::default())
        }
    }

    impl SimNvTransport {
        pub fn new(config: MockConfig) -> Self {
            let vram = vec![0u8; config.vram_size as usize];
            Self {
                hw: Mutex::new((MockBlackwell::new(config), SimMem { regions: BTreeMap::new(), next: SIM_DMA_BASE, vram })),
                irqs: Default::default(),
                clock_ns: AtomicU64::new(1_000_000),
                dma_live: AtomicU32::new(0),
            }
        }

        /// DMA buffers handed out and not given back.
        pub fn live_dma_allocs(&self) -> u32 {
            self.dma_live.load(Ordering::Acquire)
        }

        /// The device and its memory, for a test to look at or to tamper with.
        pub fn with_hw<R>(&self, f: impl FnOnce(&mut MockBlackwell, &mut SimMem) -> R) -> R {
            let mut g = self.hw.lock().unwrap();
            let (hw, mem) = &mut *g;
            f(hw, mem)
        }

        /// Reads system memory the way the device does (by bus address).
        pub fn sys_read(&self, addr: u64, dst: &mut [u8]) -> bool {
            self.with_hw(|_, mem| mem.sys_read(addr, dst))
        }

        /// Sets interrupt handle `handle`'s count, as if that many interrupts had arrived (a
        /// warm reboot finds the counts the last boot left).
        #[cfg(test)]
        pub fn set_irq_seq(&self, handle: u32, seq: u32) {
            self.irqs[handle as usize].store(seq, Ordering::Release);
        }
    }

    impl NvTransport for SimNvTransport {
        fn pci_desc(&self) -> PciDeviceDesc {
            self.with_hw(|hw, _| hw.describe())
        }
        fn pci_cfg_read32(&self, offset: u16) -> Result<u32, NvError> {
            Ok(self.with_hw(|hw, _| hw.cfg_read32(offset)))
        }
        fn pci_cfg_write32(&self, offset: u16, val: u32) -> Result<(), NvError> {
            self.with_hw(|hw, _| hw.cfg_write32(offset, val));
            Ok(())
        }
        fn bar0_read32(&self, offset: u32) -> u32 {
            let irqs = SimIrq(&self.irqs);
            self.with_hw(|hw, mem| hw.bar0_read32(offset, mem, &irqs))
        }
        fn bar0_write32(&self, offset: u32, val: u32) {
            let irqs = SimIrq(&self.irqs);
            self.with_hw(|hw, mem| hw.bar0_write32(offset, val, mem, &irqs))
        }
        fn bar1_read(&self, offset: u64, dst: &mut [u8]) -> Result<(), NvError> {
            self.with_hw(|hw, mem| hw.mem_enabled() && mem.vram_read(offset, dst)).then_some(()).ok_or(NvError::InvalidArg("BAR1 read"))
        }
        fn bar1_write(&self, offset: u64, src: &[u8]) -> Result<(), NvError> {
            self.with_hw(|hw, mem| hw.mem_enabled() && mem.vram_write(offset, src)).then_some(()).ok_or(NvError::InvalidArg("BAR1 write"))
        }
        fn dma_alloc(&self, bytes: usize, _flags: u32) -> Result<DmaAlloc, NvError> {
            let len = bytes.max(1).next_multiple_of(PAGE);
            let layout = Layout::from_size_align(len, PAGE).map_err(|_| NvError::DmaOutOfMemory)?;
            let ptr = unsafe { alloc_zeroed(layout) };
            if ptr.is_null() {
                return Err(NvError::DmaOutOfMemory);
            }
            let dma = self.with_hw(|_, mem| {
                let dma = mem.next;
                mem.next += len as u64 + PAGE as u64; // a hole between buffers
                mem.regions.insert(dma, Region { ptr, len });
                dma
            });
            self.dma_live.fetch_add(1, Ordering::AcqRel);
            Ok(DmaAlloc { va: ptr, dma, len })
        }
        fn dma_free(&self, alloc: DmaAlloc) {
            let region = self.with_hw(|_, mem| mem.regions.remove(&alloc.dma));
            let r = region.expect("freeing a DMA buffer the transport never gave out");
            assert_eq!((r.ptr, r.len), (alloc.va, alloc.len), "a DMA buffer came back changed");
            unsafe { dealloc(r.ptr, Layout::from_size_align(r.len, PAGE).unwrap()) };
            self.dma_live.fetch_sub(1, Ordering::AcqRel);
        }
        fn enable_irq(&self, entry: u16) -> Result<u32, NvError> {
            // What the kernel does for a real device: program the MSI-X entry, enable MSI-X.
            self.with_hw(|hw, _| hw.sim_route_msix(entry, u32::from(entry))).then_some(u32::from(entry)).ok_or(NvError::Pci(-22))
        }
        fn wait_irq(&self, handle: u32, last_seq: u32, timeout_ms: u32) -> Result<u32, NvError> {
            let c = self.irqs.get(handle as usize).ok_or(NvError::InvalidArg("irq handle"))?;
            let seq = c.load(Ordering::Acquire);
            if seq != last_seq {
                return Ok(seq);
            }
            // Nothing runs behind the driver's back here: the wait just lets time pass.
            self.clock_ns.fetch_add(u64::from(timeout_ms.max(1)) * 1_000_000, Ordering::AcqRel);
            Err(NvError::GspTimeout("irq"))
        }
        fn monotonic_ns(&self) -> u64 {
            self.clock_ns.load(Ordering::Acquire)
        }
        fn delay_us(&self, us: u64) {
            self.clock_ns.fetch_add(us * 1000, Ordering::AcqRel);
        }
        fn irq_seq(&self, handle: u32) -> Result<u32, NvError> {
            Ok(self.irqs.get(handle as usize).ok_or(NvError::InvalidArg("irq handle"))?.load(Ordering::Acquire))
        }
    }

    impl Drop for SimNvTransport {
        fn drop(&mut self) {
            let regions = std::mem::take(&mut self.hw.get_mut().unwrap().1.regions);
            for (_, r) in regions {
                unsafe { dealloc(r.ptr, Layout::from_size_align(r.len, PAGE).unwrap()) };
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tap {
    //! A transport in front of the Mock-Blackwell that writes down what the driver does (BAR0
    //! writes, DMA allocations and frees, in order) and can swallow the GSP's doorbell once the
    //! core was started: a test's way to make the first RPC after the boot go unanswered.

    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum TapEvent {
        Bar0Write(u32, u32),
        DmaAlloc(u64),
        DmaFree(u64),
    }

    pub struct TapTransport<'a> {
        pub inner: &'a SimNvTransport,
        pub events: Mutex<Vec<TapEvent>>,
        /// Doorbells after the first `STARTCPU` never reach the device.
        pub drop_doorbells_after_start: bool,
        started: AtomicBool,
    }

    impl<'a> TapTransport<'a> {
        pub fn new(inner: &'a SimNvTransport, drop_doorbells_after_start: bool) -> Self {
            TapTransport { inner, events: Mutex::new(Vec::new()), drop_doorbells_after_start, started: AtomicBool::new(false) }
        }
        pub fn take_events(&self) -> Vec<TapEvent> {
            std::mem::take(&mut *self.events.lock().unwrap())
        }
        fn note(&self, e: TapEvent) {
            self.events.lock().unwrap().push(e);
        }
    }

    impl NvTransport for TapTransport<'_> {
        fn pci_desc(&self) -> PciDeviceDesc {
            self.inner.pci_desc()
        }
        fn pci_cfg_read32(&self, offset: u16) -> Result<u32, NvError> {
            self.inner.pci_cfg_read32(offset)
        }
        fn pci_cfg_write32(&self, offset: u16, val: u32) -> Result<(), NvError> {
            self.inner.pci_cfg_write32(offset, val)
        }
        fn bar0_read32(&self, offset: u32) -> u32 {
            self.inner.bar0_read32(offset)
        }
        fn bar0_write32(&self, offset: u32, val: u32) {
            use crate::regs::{NV_PGSP_QUEUE_HEAD0, NV_PGSP_RISCV_CPUCTL, NV_PGSP_RISCV_CPUCTL_STARTCPU};
            self.note(TapEvent::Bar0Write(offset, val));
            if offset == NV_PGSP_RISCV_CPUCTL && val & NV_PGSP_RISCV_CPUCTL_STARTCPU != 0 {
                self.started.store(true, Ordering::Release);
            }
            if offset == NV_PGSP_QUEUE_HEAD0 && self.drop_doorbells_after_start && self.started.load(Ordering::Acquire) {
                return;
            }
            self.inner.bar0_write32(offset, val)
        }
        fn bar1_read(&self, offset: u64, dst: &mut [u8]) -> Result<(), NvError> {
            self.inner.bar1_read(offset, dst)
        }
        fn bar1_write(&self, offset: u64, src: &[u8]) -> Result<(), NvError> {
            self.inner.bar1_write(offset, src)
        }
        fn dma_alloc(&self, bytes: usize, flags: u32) -> Result<DmaAlloc, NvError> {
            let a = self.inner.dma_alloc(bytes, flags)?;
            self.note(TapEvent::DmaAlloc(a.dma));
            Ok(a)
        }
        fn dma_free(&self, alloc: DmaAlloc) {
            self.note(TapEvent::DmaFree(alloc.dma));
            self.inner.dma_free(alloc)
        }
        fn enable_irq(&self, entry: u16) -> Result<u32, NvError> {
            self.inner.enable_irq(entry)
        }
        fn wait_irq(&self, handle: u32, last_seq: u32, timeout_ms: u32) -> Result<u32, NvError> {
            self.inner.wait_irq(handle, last_seq, timeout_ms)
        }
        fn monotonic_ns(&self) -> u64 {
            self.inner.monotonic_ns()
        }
        fn delay_us(&self, us: u64) {
            self.inner.delay_us(us)
        }
        fn irq_seq(&self, handle: u32) -> Result<u32, NvError> {
            self.inner.irq_seq(handle)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dmabuf_aligned_u64_volatile_read_write_fill_all_alignments() {
        let tx = SimNvTransport::default();
        let buf = DmaBuf::new(&tx, 4096, 0).unwrap();
        const CANARY: u8 = 0xC5;
        for off in 0..16usize {
            for len in 0..35usize {
                let src: Vec<u8> = (0..len).map(|i| (i as u8).wrapping_mul(37) ^ off as u8 ^ 0x5A).collect();
                buf.fill(0, 64, CANARY).unwrap();
                buf.write(off, &src).unwrap();
                let mut whole = [0u8; 64];
                buf.read(0, &mut whole).unwrap();
                assert!(whole[..off].iter().all(|&b| b == CANARY), "write off {off} len {len}: a byte before it changed");
                assert_eq!(&whole[off..off + len], &src[..], "write off {off} len {len}: the bytes");
                assert!(whole[off + len..].iter().all(|&b| b == CANARY), "write off {off} len {len}: a byte after it changed");
                // Read back at the same unaligned place, into an unaligned host slice too.
                let mut host = vec![0u8; len + 1];
                buf.read(off, &mut host[1..]).unwrap();
                assert_eq!(&host[1..], &src[..], "read off {off} len {len}");
                buf.fill(off, len, 0x3C).unwrap();
                buf.read(0, &mut whole).unwrap();
                assert!(whole[..off].iter().all(|&b| b == CANARY) && whole[off + len..].iter().all(|&b| b == CANARY), "fill off {off} len {len}: a canary changed");
                assert!(whole[off..off + len].iter().all(|&b| b == 0x3C), "fill off {off} len {len}: the bytes");
            }
        }
        assert!(buf.write(4091, &[0; 7]).is_err() && buf.fill(4096, 1, 0).is_err(), "past the buffer is refused");
    }
}
