//! The hardware seam: everything the driver needs from the machine (configuration space, BAR0
//! and BAR1, coherent DMA, interrupts, time), behind one trait. MakepadOS implements it over
//! `KernelPalTable` v4 (`relax_host/src/nv_bridge.rs`); the host tests implement it over the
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

/// R570 BUSINFO, serialized independently of host struct layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PcieBusInfo {
    pub device_id: u16,
    pub vendor_id: u16,
    pub subdevice_id: u16,
    pub subvendor_id: u16,
    pub rev_id: u8,
}

impl PcieBusInfo {
    pub fn to_bytes(self) -> [u8; 10] {
        let mut bytes = [0; 10];
        for (pair, id) in bytes.chunks_exact_mut(2).zip([self.device_id, self.vendor_id, self.subdevice_id, self.subvendor_id]) {
            pair.copy_from_slice(&id.to_le_bytes());
        }
        bytes[8] = self.rev_id;
        bytes
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PcieTopology {
    pub upstream_bridge: Option<PcieBusInfo>,
    pub host_bridge: Option<PcieBusInfo>,
}

impl PcieTopology {
    /// Identify the GPU's direct parent and host bridge without changing any
    /// configuration register. A Type 1 window is never a subsystem ID.
    pub fn observe(
        gpu: &PciDeviceDesc, count: u32, describe: impl Fn(u32) -> Result<PciDeviceDesc, NvError>,
        config: impl Fn(u32, u16) -> Result<u32, NvError>,
    ) -> Result<Self, NvError> {
        use crate::gsp_boot::gb202::boot::find_pci_capability;
        use makepad_os_core::pci;
        let mut topology = PcieTopology::default();
        for index in 0..count {
            let d = describe(index)?;
            if d.addr.segment != gpu.addr.segment || d.class != 0x06 { continue; }
            let host = d.subclass == 0 && (d.addr.bus, d.addr.dev, d.addr.func) == (0, 0, 0);
            if !host && d.subclass != 4 { continue; }
            let read = |off| match config(index, off)? {
                u32::MAX => Err(NvError::InvalidArg("inaccessible bridge configuration")),
                word => Ok(word),
            };
            let header = (read(pci::PCI_HEADER_TYPE & !3)? >> 16) as u8 & pci::PCI_HEADER_KIND_MASK;
            let subsystem = if host {
                if header != 0 { continue; }
                read(0x2c)?
            } else {
                if header != pci::PCI_HEADER_KIND_BRIDGE { continue; }
                let buses = read(pci::PCI_BRIDGE_BUSES)?;
                let (sec, sub) = ((buses >> 8) as u8, (buses >> 16) as u8);
                if sec != gpu.addr.bus || sub < sec || sec == 0 { continue; }
                if topology.upstream_bridge.is_some() {
                    return Err(NvError::InvalidArg("multiple direct GB202 bridges"));
                }
                let cmd = read(pci::PCI_COMMAND)?;
                let required = u32::from(pci::PCI_CMD_MEM_SPACE | pci::PCI_CMD_BUS_MASTER);
                if cmd & required != required {
                    return Err(NvError::InvalidArg("GB202 upstream bridge DMA disabled"));
                }
                // nvidia.gb202-gsp r3, BUSINFO. A Type 1 header has a window
                // at 0x2c. Only an intact eight-byte SSVID capability supplies IDs.
                const PCI_CAP_ID_SSVID: u8 = 0x0d;
                match find_pci_capability(read, PCI_CAP_ID_SSVID)? {
                    Some(cap) if cap & 3 == 0 && cap + 7 <= 0xff => read(cap + 4)?,
                    Some(_) => return Err(NvError::InvalidArg("invalid PCI bridge SSVID capability")),
                    None => 0,
                }
            };
            let info = PcieBusInfo {
                device_id: d.device_id, vendor_id: d.vendor_id, rev_id: d.rev_id,
                subvendor_id: subsystem as u16, subdevice_id: (subsystem >> 16) as u16,
            };
            if host { topology.host_bridge = Some(info); } else { topology.upstream_bridge = Some(info); }
        }
        if gpu.addr.bus != 0 && topology.upstream_bridge.is_none() {
            return Err(NvError::InvalidArg("GB202 upstream bridge missing"));
        }
        Ok(topology)
    }
}

pub trait NvTransport: Send + Sync {
    fn pcie_topology(&self) -> PcieTopology {
        PcieTopology::default()
    }
    fn try_pcie_topology(&self) -> Result<PcieTopology, NvError> {
        Ok(self.pcie_topology())
    }
    fn pci_desc(&self) -> PciDeviceDesc;
    fn pci_cfg_read32(&self, offset: u16) -> Result<u32, NvError>;
    fn pci_cfg_write32(&self, offset: u16, val: u32) -> Result<(), NvError>;
    fn bar0_read32(&self, offset: u32) -> u32;
    fn bar0_write32(&self, offset: u32, val: u32);
    fn bar1_read(&self, offset: u64, dst: &mut [u8]) -> Result<(), NvError>;
    fn bar1_write(&self, offset: u64, src: &[u8]) -> Result<(), NvError>;
    fn dma_alloc(&self, bytes: usize, flags: u32) -> Result<DmaAlloc, NvError>;
    fn dma_free(&self, alloc: DmaAlloc);
    /// Coherent transports need no cache maintenance.
    fn dma_sync(&self, _alloc: &DmaAlloc, _off: usize, _len: usize) {}
    /// Transports with fallible cache maintenance must report failure before DMA publication.
    fn try_dma_sync(&self, alloc: &DmaAlloc, off: usize, len: usize) -> Result<(), NvError> {
        self.dma_sync(alloc, off, len);
        Ok(())
    }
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

    /// Sample before checking the semaphore. An interrupt between the check and
    /// the sleep then changes the count and the wait returns immediately.
    fn fence_snapshot(&self, irq: Option<u32>) -> Result<Option<(u32, u32)>, NvError> {
        irq.map(|handle| self.irq_seq(handle).map(|seq| (handle, seq))).transpose()
    }

    /// For synchronous callers only. A host without a completion vector uses
    /// the same short semaphore backoff as device initialization.
    fn wait_fence_event(&self, snapshot: Option<(u32, u32)>, timeout_ms: u32) -> Result<(), NvError> {
        if let Some((irq, seq)) = snapshot {
            match self.wait_irq(irq, seq, timeout_ms) {
                Ok(_) | Err(NvError::GspTimeout(_)) => {}
                Err(err) => return Err(err),
            }
        } else if timeout_ms != 0 {
            self.delay_us(100);
        }
        Ok(())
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

    pub(crate) fn cpu_address(&self) -> usize {
        self.a().va as usize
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

    pub fn sync_range(&self, off: usize, len: usize) -> Result<(), NvError> {
        self.span(off, len)?;
        self.tx.try_dma_sync(self.a(), off, len)
    }

    pub fn sync(&self) -> Result<(), NvError> {
        self.sync_range(0, self.len())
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

/// The x86 kernel coherent pool can supply one order-11 block at most.
/// Applies to physical GB202 requests that require a single bus address.
pub(crate) const MAX_CONTIGUOUS_DMA_BYTES: usize = 8 << 20;

/// Coherent backing for a GPU range. All chunks except the last have the
/// same length. Only a genuinely contiguous allocation can expose a CPU span.
pub(crate) struct DmaChunks<'a, T: NvTransport> {
    chunks: Vec<DmaBuf<'a, T>>,
    pub(crate) len: usize,
}

impl<'a, T: NvTransport> DmaChunks<'a, T> {
    pub(crate) fn staging(tx: &'a T, len: usize) -> Result<Self, NvError> {
        Self::allocate(tx, len, MAX_CONTIGUOUS_DMA_BYTES / 2)
    }

    pub(crate) fn contiguous(tx: &'a T, len: usize) -> Result<Self, NvError> {
        Self::allocate(tx, len, len)
    }

    fn allocate(tx: &'a T, len: usize, step: usize) -> Result<Self, NvError> {
        if len == 0 { return Err(NvError::InvalidArg("empty DMA buffer")); }
        let mut chunks = Vec::new();
        chunks.try_reserve_exact(len.div_ceil(step)).map_err(|_| NvError::DmaOutOfMemory)?;
        for offset in (0..len).step_by(step) {
            let bytes = (len - offset).min(step);
            let buf = DmaBuf::new(tx, bytes, 0)?;
            if buf.len() != bytes { return Err(NvError::DmaOutOfMemory); }
            chunks.push(buf);
        }
        let pages = Self { chunks, len };
        pages.zero(len)?;
        Ok(pages)
    }

    pub(crate) fn buffers(&self) -> &[DmaBuf<'a, T>] { &self.chunks }

    pub(crate) fn segments(&self) -> impl ExactSizeIterator<Item = (u64, &DmaBuf<'a, T>)> + DoubleEndedIterator {
        let step = self.chunks[0].len();
        self.chunks.iter().enumerate().map(move |(i, buf)| ((i * step) as u64, buf))
    }

    pub(crate) fn dma_at(&self, offset: usize) -> Option<u64> {
        let step = self.chunks[0].len();
        (offset < self.len).then(|| self.chunks[offset / step].dma() + (offset % step) as u64)
    }

    fn for_parts(
        &self, offset: usize, len: usize,
        mut f: impl FnMut(&DmaBuf<'a, T>, usize, std::ops::Range<usize>) -> Result<(), NvError>,
    ) -> Result<(), NvError> {
        if offset.checked_add(len).is_none_or(|end| end > self.len) {
            return Err(NvError::InvalidArg("DMA access past the buffer"));
        }
        let step = self.chunks[0].len();
        let mut done = 0;
        while done < len {
            let pos = offset + done;
            let at = pos % step;
            let end = done + (len - done).min(step - at);
            f(&self.chunks[pos / step], at, done..end)?;
            done = end;
        }
        Ok(())
    }

    pub(crate) fn write(&self, offset: usize, src: &[u8]) -> Result<(), NvError> {
        self.for_parts(offset, src.len(), |buf, at, part| {
            buf.write(at, &src[part.clone()])?;
            buf.sync_range(at, part.len())
        })
    }

    pub(crate) fn zero(&self, len: usize) -> Result<(), NvError> {
        self.for_parts(0, len, |buf, at, part| {
            buf.fill(at, part.len(), 0)?;
            buf.sync_range(at, part.len())
        })
    }

    pub(crate) fn read(&self, offset: usize, dst: &mut [u8]) -> Result<(), NvError> {
        self.for_parts(offset, dst.len(), |buf, at, part| {
            buf.sync_range(at, part.len())?;
            buf.read(at, &mut dst[part])
        })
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

        #[cfg(test)]
        pub(crate) fn vblank(&self) {
            self.with_hw(|hw, mem| hw.disp_vblank(mem, &SimIrq(&self.irqs)));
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
    //! A transport in front of the Mock-Blackwell that records PCI, IRQ, BAR and DMA
    //! changes in order and can swallow the GSP's doorbell once the
    //! core was started: a test's way to make the first RPC after the boot go unanswered.

    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum TapEvent {
        PciWrite(u16, u32),
        EnableIrq(u16),
        Bar0Write(u32, u32),
        Bar1Write(u64, usize),
        DmaAlloc(u64),
        DmaFree(u64),
    }

    pub struct TapTransport<'a> {
        pub inner: &'a SimNvTransport,
        pub events: Mutex<Vec<TapEvent>>,
        pub no_vectors: bool,
        /// Doorbells after the first `STARTCPU` never reach the device.
        pub drop_doorbells_after_start: bool,
        /// Hold channel work until a test delivers its recorded doorbell.
        pub hold_work: AtomicBool,
        started: AtomicBool,
    }

    impl<'a> TapTransport<'a> {
        pub fn new(inner: &'a SimNvTransport, drop_doorbells_after_start: bool) -> Self {
            TapTransport { inner, events: Mutex::new(Vec::new()), no_vectors: false, drop_doorbells_after_start, hold_work: AtomicBool::new(false), started: AtomicBool::new(false) }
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
            let mut pci = self.inner.pci_desc();
            if self.no_vectors {
                pci.msix_cap = 0;
                pci.msix_table_size = 0;
                pci.msi_cap = 0;
            }
            pci
        }
        fn pci_cfg_read32(&self, offset: u16) -> Result<u32, NvError> {
            self.inner.pci_cfg_read32(offset)
        }
        fn pci_cfg_write32(&self, offset: u16, val: u32) -> Result<(), NvError> {
            self.note(TapEvent::PciWrite(offset, val));
            self.inner.pci_cfg_write32(offset, val)
        }
        fn bar0_read32(&self, offset: u32) -> u32 {
            self.inner.bar0_read32(offset)
        }
        fn bar0_write32(&self, offset: u32, val: u32) {
            use crate::regs::{NV_PGSP_QUEUE_HEAD0, NV_PGSP_RISCV_CPUCTL, NV_PGSP_RISCV_CPUCTL_STARTCPU};
            self.note(TapEvent::Bar0Write(offset, val));
            if offset == crate::regs::NV_USERMODE_BASE + crate::regs::NV_USERMODE_NOTIFY_CHANNEL_PENDING
                && self.hold_work.load(Ordering::Acquire) {
                return;
            }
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
            self.note(TapEvent::Bar1Write(offset, src.len()));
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
            self.note(TapEvent::EnableIrq(entry));
            self.inner.enable_irq(entry)
        }
        fn wait_irq(&self, handle: u32, last_seq: u32, timeout_ms: u32) -> Result<u32, NvError> {
            assert!(!self.no_vectors);
            self.inner.wait_irq(handle, last_seq, timeout_ms)
        }
        fn monotonic_ns(&self) -> u64 {
            self.inner.monotonic_ns()
        }
        fn delay_us(&self, us: u64) {
            self.inner.delay_us(us)
        }
        fn irq_seq(&self, handle: u32) -> Result<u32, NvError> {
            assert!(!self.no_vectors);
            self.inner.irq_seq(handle)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topology_uses_the_direct_parent_and_type_specific_subsystem_ids() {
        use makepad_os_core::pci::{PciAddr, PCI_BRIDGE_BUSES, PCI_CAP_PTR, PCI_COMMAND};
        let gpu = PciDeviceDesc { addr: PciAddr::new(0, 3, 0, 0), ..Default::default() };
        let describe = |i| Ok(PciDeviceDesc {
            addr: PciAddr::new(0, 0, i as u8, 0), class: 6, subclass: if i == 0 { 0 } else { 4 },
            vendor_id: 0x1234, device_id: i as u16, rev_id: 5, ..Default::default()
        });
        let probe = |cmd, cap| PcieTopology::observe(&gpu, 3, describe, |i, off| Ok(match (i, off) {
            (0, 0x0c) => 0,
            (0, 0x2c) => 0xaabb_ccdd,
            (1 | 2, 0x0c) => 0x81 << 16,
            (1, PCI_BRIDGE_BUSES) => 0x30_0100,
            (2, PCI_BRIDGE_BUSES) => 0x03_0300,
            (2, PCI_COMMAND) => cmd,
            (2, PCI_CAP_PTR) => 0x40,
            (2, 0x40) => cap,
            (2, 0x44) => 0x0d,
            (2, 0x48) => u32::MAX,
            (2, 0xf8) => 0x0d,
            (2, 0xfc) => 0x5678_120d,
            _ => panic!("unexpected bridge read at {i} {off:#x}"),
        }));
        let topology = probe(0x0010_0007, 0x10).unwrap();
        let host = topology.host_bridge.unwrap();
        assert_eq!((host.device_id, host.subvendor_id, host.subdevice_id), (0, 0xccdd, 0xaabb));
        let bridge = topology.upstream_bridge.unwrap();
        assert_eq!((bridge.device_id, bridge.subvendor_id, bridge.subdevice_id), (2, 0, 0));
        let last = probe(0x0010_0007, 0xf810).unwrap().upstream_bridge.unwrap();
        assert_eq!((last.subvendor_id, last.subdevice_id), (0x120d, 0x5678));
        assert_eq!(last.to_bytes(), [2, 0, 0x34, 0x12, 0x78, 0x56, 0x0d, 0x12, 5, 0]);
        assert!(probe(0x0010_0007, 0x4010).is_err());
        assert!(probe(0x0010_0007, 0x4410).is_err());
        assert!(probe(0x0010_0007, 0xfa10).is_err());
        assert!(probe(0x0010_0007, 0xfc10).is_err());
        assert!(probe(3, 0).is_err());
        assert!(probe(0x0010_0007, u32::MAX).is_err());
    }

    #[test]
    fn staging_partial_last_chunk_and_unaligned_crossing() {
        let tx = SimNvTransport::default();
        let step = 4 << 20;
        let buf = DmaChunks::staging(&tx, step + 4096).unwrap();
        assert_eq!(buf.buffers().len(), 2);
        assert_eq!(buf.dma_at(step), Some(buf.buffers()[1].dma()));
        assert_eq!(buf.dma_at(buf.len), None);
        buf.write(step - 3, &[1, 2, 3, 4, 5]).unwrap();
        buf.zero(step + 1).unwrap();
        let mut tail = [0; 5];
        buf.read(step - 3, &mut tail).unwrap();
        assert_eq!(tail, [0, 0, 0, 0, 5]);
        assert!(buf.write(step - 1, &[7; 4098]).is_err());
        assert!(buf.zero(usize::MAX).is_err());
        assert!(buf.read(usize::MAX, &mut tail).is_err());
        buf.read(step - 3, &mut tail).unwrap();
        assert_eq!(tail, [0, 0, 0, 0, 5]);
    }

    #[test]
    fn dmabuf_aligned_u64_volatile_read_write_fill_all_alignments() {
        let tx = SimNvTransport::default();
        let buf = DmaBuf::new(&tx, 4096, 0).unwrap();
        buf.sync().unwrap();
        buf.sync_range(4095, 1).unwrap();
        buf.sync_range(4096, 0).unwrap();
        assert!(buf.sync_range(4096, 1).is_err());
        assert!(buf.sync_range(1, usize::MAX).is_err());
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
