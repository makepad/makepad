//! Modern VirtIO GPU PCI endpoint (os/docs/hw/vmm/virtio-gpu-pci.md).
//! The two split queues share the MMIO transport's checked descriptor walker.
//! A pending GPU command retains only its validated response segments. The
//! guest can neither redirect a late completion nor impose ordering across rings.

use std::cell::Cell;
use std::sync::atomic::{fence, Ordering};
use crate::guest_mem::{RamLayout, HIGH_RAM_START, IOAPIC_BASE, VIRTIO_MMIO_BASE, VIRTIO_MMIO_SLOTS, VIRTIO_MMIO_STRIDE};
use crate::irqchip::ApicMessage;
use crate::pci::{update, Msix, BUS_MASTER, FUNCTION_MASK, MEMORY, MSIX_ENABLE};
use crate::virtio_gpu::{ScanoutSink, VirtioGpu, BLOB_ALIGNMENT, FEATURES, MAX_REQUEST, SHM_SIZE};
use crate::virtio_mmio::{status, ChainReader, ChainWriter, QueueError, Segment, Virtqueue, QUEUE_MAX_SIZE, VIRTIO_F_VERSION_1};
use crate::{GuestMemory, VmmError};

const BAR_SIZES: [u64; 3] = [0x4000, 0x2000, SHM_SIZE];
const REG_BASE: u64 = 0xc000_0000;
const MSIX_BASE: u64 = REG_BASE + BAR_SIZES[0];
const NO_VECTOR: u16 = 0xffff;
const VECTORS: usize = 3;
const OFFERED: u64 = FEATURES | VIRTIO_F_VERSION_1;
const ISR: u64 = 0x1000;
const DEVICE: u64 = 0x2000;
const NOTIFY: u64 = 0x3000;
const MULTIPLIER: u64 = 4;
pub const VIRTIO_GPU_EVENT_DISPLAY: u32 = 1;

fn vector(value: u16) -> u16 {
    if usize::from(value) < VECTORS { value } else { NO_VECTOR }
}

/// No event-index, packed, indirect or in-order feature. Linux can use
/// scatter/gather directly and used heads can retire in any order.
struct Queue {
    ring: Virtqueue,
    vector: u16,
    pending: Vec<Option<Vec<Segment>>>,
    posted: u16,
}

impl Default for Queue {
    fn default() -> Self {
        let mut ring = Virtqueue::default();
        ring.size = QUEUE_MAX_SIZE;
        Self { ring, vector: NO_VECTOR, pending: Vec::new(), posted: 0 }
    }
}

impl Queue {
    fn enable(&mut self, mem: &GuestMemory) -> Result<(), QueueError> {
        let q = &mut self.ring;
        crate::validate_ring(q, mem)?;
        self.pending.resize(usize::from(q.size), None);
        q.ready = true;
        Ok(())
    }

    fn submit(&mut self, mem: &mut GuestMemory, gpu: &mut VirtioGpu, index: u16, features: u64) -> Result<(), QueueError> {
        // Limit this kick to one ring even if a hostile producer keeps posting.
        for _ in 0..self.ring.size {
            if !self.ring.has_available(mem)? {
                break;
            }
            fence(Ordering::Acquire);
            let Some(chain) = self.ring.pop(mem)? else { break };
            let slot = self.pending.get_mut(usize::from(chain.head)).ok_or(QueueError::BadChain)?;
            if slot.is_some() {
                return Err(QueueError::BadChain);
            }
            crate::validate_chain(&chain, mem)?;
            let mut reader = ChainReader::new(&chain.readable);
            // Preserve a length violation for the GPU parser without copying
            // an unbounded tail. It still needs the header to echo fences.
            let mut data = vec![0; reader.remaining().min(MAX_REQUEST as u64 + 1) as usize];
            reader.read(mem, &mut data)?;
            *slot = Some(chain.writable);
            gpu.request(mem, index, chain.head, features, &data);
        }
        Ok(())
    }

    fn complete(&mut self, mem: &mut GuestMemory, head: u16, response: &[u8]) -> Result<(), QueueError> {
        let segments = self.pending.get_mut(usize::from(head)).and_then(Option::take).ok_or(QueueError::BadChain)?;
        let mut writer = ChainWriter::new(&segments);
        writer.write(mem, response)?;
        // Publish both the response and its used entry before the index. This
        // includes the cursor fast path with no writable descriptors.
        let entry = self.ring.used + 4 + 8 * u64::from(self.posted % self.ring.size);
        mem.write_u32(entry, u32::from(head))?;
        mem.write_u32(entry + 4, writer.written())?;
        fence(Ordering::Release);
        self.posted = self.posted.wrapping_add(1);
        mem.write_u16(self.ring.used + 2, self.posted)?;
        Ok(())
    }
}

/// Configuration state cleared by a VirtIO reset. PCI BARs and the MSI-X
/// table belong to the function and survive such a reset.
#[derive(Default)]
struct Common {
    device_sel: u32,
    driver_sel: u32,
    features: u64,
    status: u32,
    queue_sel: u16,
    queues: [Queue; 2],
    generation: u8,
    events: u32,
    isr: Cell<u8>,
}

impl Common {
    fn acceptable(&self) -> bool {
        let f = self.features;
        f & !OFFERED == 0 && f & VIRTIO_F_VERSION_1 != 0
            && (f & (1 << 4) == 0 || f & 1 != 0)
            && (f & (1 << 5) == 0 || f & (1 << 3) != 0)
    }
}

pub struct VirtioGpuPci {
    pub gpu: VirtioGpu,
    mem: GuestMemory,
    command: u16,
    line: u8,
    bars: [u64; 3],
    high_start: u64,
    limit: u64,
    blob_alignment: u32,
    // PCI_CFG window: BAR, offset and length.
    window: [u32; 3],
    msix: Msix<VECTORS>,
    config_vector: u16,
    common: Common,
}

impl VirtioGpuPci {
    /// Valid high PCI addresses, including room for the first complete BAR4.
    /// A guest may discover this window before the GPU exists.
    pub(crate) fn high_window(layout: RamLayout, phys_addr_bits: u32) -> Result<std::ops::Range<u64>, VmmError> {
        HIGH_RAM_START.checked_add(layout.high_len)
            .and_then(|end| makepad_os_core::hv::shared_frame_aperture(end, phys_addr_bits))
            .ok_or(VmmError::Layout("no room for GPU aperture"))
    }

    /// Preassign both register BARs in the PCI hole and the aperture beyond
    /// high RAM. The machine owns the layout and the fixed DMA address map.
    pub fn new(gpu: VirtioGpu, mem: &mut GuestMemory, layout: RamLayout, phys_addr_bits: u32) -> Result<Self, VmmError> {
        let window = Self::high_window(layout, phys_addr_bits)?;
        Self::with_window(gpu, mem, window, BLOB_ALIGNMENT)
    }

    pub(crate) fn with_window(mut gpu: VirtioGpu, mem: &mut GuestMemory, window: std::ops::Range<u64>,
        blob_alignment: u32) -> Result<Self, VmmError> {
        if !gpu.is_pristine() {
            return Err(VmmError::Config("PCI attachment requires an unused GPU"));
        }
        let (high_start, limit) = (window.start, window.end);
        gpu.set_shm_base(high_start);
        Ok(Self {
            gpu, mem: mem.shared_view(), command: 0, line: 0,
            bars: [REG_BASE, MSIX_BASE, high_start], high_start, limit, blob_alignment, window: [0; 3],
            msix: Msix::default(),
            config_vector: NO_VECTOR, common: Common::default(),
        })
    }

    /// Aligned dword. PCI mechanism #1 and ECAM both use this view.
    pub fn config_dword(&self, reg: u32) -> u32 {
        match reg & !3 {
            0 => 0x1050_1af4,
            4 => {
                let pending = !self.msix.is_enabled() && self.common.isr.get() != 0;
                u32::from(self.command) | 0x0010_0000 | (u32::from(pending) << 19)
            }
            8 => 0x0380_0001,
            r @ 0x10..=0x24 => {
                let i = ((r - 0x10) / 8) as usize;
                if r & 4 != 0 { (self.bars[i] >> 32) as u32 }
                else { self.bars[i] as u32 | if i == 2 { 12 } else { 4 } }
            }
            0x2c => 0x1100_1af4,
            0x34 => 0x40,
            0x3c => u32::from(self.line), // MSI-X only, no INTx pin
            0x40 => 0x4c11 | (u32::from(self.msix.control | (VECTORS as u16 - 1)) << 16),
            0x44 => 2,
            0x48 => 0x1002,
            // VirtIO headers: cfg_type, cap_len, cap_next, cap_vndr.
            0x4c => 0x0110_5c09,
            0x58 => 0x38,
            0x5c => 0x0214_7009,
            0x64 => NOTIFY as u32,
            0x68 => 8,
            0x6c => MULTIPLIER as u32,
            0x70 => 0x0310_8009,
            0x78 => ISR as u32,
            0x7c => 1,
            0x80 => 0x0410_9009,
            0x88 => DEVICE as u32,
            0x8c => 20,
            0x90 => 0x0514_a409,
            r @ 0x94..=0x9c => self.window[((r - 0x94) / 4) as usize],
            0xa0 => self.window_access().map_or(0, |(off, size)| self.reg_read(off, size) as u32),
            0xa4 => 0x0818_0009,
            0xa8 => 4 | (1 << 8), // BAR4, VIRTIO_GPU_SHM_ID_HOST_VISIBLE
            0xb0 => SHM_SIZE as u32,
            0xb8 => (SHM_SIZE >> 32) as u32,
            _ => 0,
        }
    }

    pub fn config_write(&mut self, reg: u32, size: u8, value: u32) {
        if !matches!(size, 1 | 2 | 4) || reg % u32::from(size) != 0 {
            return;
        }
        let r = reg & !3;
        if r == 0xa0 {
            if let Some((off, width)) = self.window_access() {
                if reg == r && size >= width {
                    self.reg_write(off, width, value.into());
                }
            }
            return;
        }
        let shift = 8 * (reg & 3);
        let mask = (u32::MAX >> (32 - 8 * size)) << shift;
        let value = self.config_dword(r) & !mask | (value << shift) & mask;
        match r {
            4 => self.command = value as u16 & (MEMORY | BUS_MASTER | 0x400),
            0x10..=0x24 => {
                let i = ((r - 0x10) / 8) as usize;
                if i == 2 && self.gpu.has_mappings() {
                    return;
                }
                update(&mut self.bars[i], r & 4 != 0, 4, u64::from(value));
                self.bars[i] &= !(BAR_SIZES[i] - 1);
                if i == 2 {
                    let base = self.bars[2];
                    let valid = base >= self.high_start && base <= self.limit - SHM_SIZE;
                    self.gpu.set_shm_base(if valid { base } else { u64::MAX });
                }
            }
            0x3c => self.line = value as u8,
            0x40 => self.msix.control = (value >> 16) as u16 & (MSIX_ENABLE | FUNCTION_MASK),
            0x94 => self.window[0] = value & 0xff,
            0x98 => self.window[1] = value,
            0x9c => self.window[2] = value,
            _ => {}
        }
    }

    fn window_access(&self) -> Option<(u64, u8)> {
        let [bar, offset, width] = self.window;
        if bar != 0 || !matches!(width, 1 | 2 | 4) || offset % width != 0 {
            return None;
        }
        let off = u64::from(offset);
        [(0, 0x38), (ISR, 1), (DEVICE, 20), (NOTIFY, 8)].iter()
            .any(|&(base, len)| base <= off && off + u64::from(width) <= base + len)
            .then_some((off, width as u8))
    }

    fn decode(&self, gpa: u64, size: u8) -> Option<(usize, u64)> {
        if self.command & MEMORY == 0 || !matches!(size, 1 | 2 | 4 | 8) {
            return None;
        }
        for (i, (&base, &len)) in self.bars.iter().zip(&BAR_SIZES).enumerate() {
            let Some(off) = gpa.checked_sub(base) else { continue };
            if off > len - u64::from(size) {
                continue;
            }
            let valid = if i == 2 {
                self.high_start <= base && base <= self.limit - len
            } else {
                // Register windows are confined to holes outside all guest RAM.
                let after_slots = VIRTIO_MMIO_BASE + VIRTIO_MMIO_STRIDE * VIRTIO_MMIO_SLOTS;
                (REG_BASE <= base && base <= VIRTIO_MMIO_BASE - len) ||
                    (after_slots <= base && base <= IOAPIC_BASE - len) ||
                    (self.high_start <= base && base <= self.limit - len && base & !(SHM_SIZE - 1) != self.bars[2])
            };
            if valid && (i == 2 || off % u64::from(size) == 0) {
                return Some((i, off));
            }
        }
        None
    }

    pub fn mmio_read(&self, gpa: u64, size: u8) -> u64 {
        let value = match self.decode(gpa, size) {
            Some((0, off)) => self.reg_read(off, size),
            Some((1, off @ 0x1000..)) => self.msix.read_pending(off - 0x1000, size),
            Some((1, off)) => self.msix.read_table(off, size),
            Some((2, off)) => self.gpu.shm_read(off, size),
            _ => u64::MAX,
        };
        if size == 0 || size >= 8 { value } else { value & ((1u64 << (8 * size)) - 1) }
    }

    pub fn mmio_write(&mut self, gpa: u64, size: u8, value: u64) {
        match self.decode(gpa, size) {
            Some((0, off)) => self.reg_write(off, size, value),
            Some((1, off)) => self.msix.write_table(off, size, value),
            Some((2, off)) => self.gpu.shm_write(off, size, value),
            _ => {}
        }
    }

    fn interrupt(&mut self, vector: u16, isr_bit: u8) {
        if self.msix.is_enabled() {
            self.msix.raise(vector);
        } else {
            self.common.isr.set(self.common.isr.get() | isr_bit);
        }
    }

    /// The bus drains unmasked messages after every access, including PCI
    /// command and function-mask writes. Masked vectors remain in the PBA.
    pub fn take_msix(&mut self) -> [Option<ApicMessage>; VECTORS] {
        self.msix.take(self.command & BUS_MASTER != 0)
    }

    pub fn set_scanout_sink(&mut self, sink: Option<std::sync::Arc<dyn ScanoutSink>>) {
        self.gpu.set_scanout_sink(sink);
    }

    pub fn set_display_mode(&mut self, width: u32, height: u32, refresh_hz: u32) -> bool {
        if !self.gpu.set_display_mode(width, height, refresh_hz) { return false }
        self.display_changed();
        true
    }

    pub fn display_changed(&mut self) {
        self.common.events |= VIRTIO_GPU_EVENT_DISPLAY;
        self.common.generation = self.common.generation.wrapping_add(1);
        self.interrupt(self.config_vector, 2);
    }

    fn reg_read(&self, off: u64, size: u8) -> u64 {
        let c = &self.common;
        let bank = |features: u64, sel| match sel {
            0 => features & 0xffff_ffff,
            1 => features >> 32,
            _ => 0,
        };
        match (off, size) {
            (0, 4) => c.device_sel.into(),
            (4, 4) => bank(OFFERED, c.device_sel),
            (8, 4) => c.driver_sel.into(),
            (12, 4) => bank(c.features, c.driver_sel),
            (0x10, 2) => self.config_vector.into(),
            (0x12, 2) => c.queues.len() as u64,
            (0x14, 1) => c.status.into(),
            (0x15, 1) => c.generation.into(),
            (0x16, 2) => c.queue_sel.into(),
            (0x18..=0x37, _) => {
                let Some(q) = c.queues.get(usize::from(c.queue_sel)) else { return 0 };
                match (off, size) {
                    (0x18, 2) => q.ring.size.into(),
                    (0x1a, 2) => q.vector.into(),
                    (0x1c, 2) => q.ring.ready.into(),
                    (0x1e, 2) => c.queue_sel.into(),
                    (0x20..=0x34, 4 | 8) => {
                        let addr = [q.ring.desc, q.ring.avail, q.ring.used][((off - 0x20) / 8) as usize];
                        if size == 8 { addr } else { bank(addr, (off as u32 >> 2) & 1) }
                    }
                    _ => 0,
                }
            }
            (ISR, 1) => c.isr.replace(0).into(),
            (0x2000..=0x2013, 1 | 2 | 4) => {
                let alignment = if c.features & (1 << 5) != 0 { self.blob_alignment } else { 0 };
                let word = [c.events, 0, 1, 1, alignment][((off - DEVICE) / 4) as usize];
                u64::from(word >> (8 * (off & 3))) & (u64::MAX >> (64 - 8 * size))
            }
            _ => 0,
        }
    }

    fn set_status(&mut self, value: u32) {
        if value == 0 {
            self.gpu.reset();
            self.msix.pending = 0;
            self.config_vector = NO_VECTOR;
            self.common = Common::default();
            return;
        }
        let c = &mut self.common;
        c.status |= value & (status::ACKNOWLEDGE | status::DRIVER | status::FAILED);
        let init = status::ACKNOWLEDGE | status::DRIVER;
        if value & status::FEATURES_OK != 0 && c.status & init == init && c.acceptable() {
            c.status |= status::FEATURES_OK;
        }
        if value & status::DRIVER_OK != 0 && c.status & status::FEATURES_OK != 0 {
            c.status |= status::DRIVER_OK;
        }
    }

    fn reg_write(&mut self, off: u64, size: u8, value: u64) {
        let c = &mut self.common;
        match (off, size) {
            (0, 4) => c.device_sel = value as u32,
            (8, 4) => c.driver_sel = value as u32,
            (12, 4) if c.status & status::FEATURES_OK == 0 && c.driver_sel < 2 => {
                update(&mut c.features, c.driver_sel == 1, size, value);
            }
            (0x10, 2) => self.config_vector = vector(value as u16),
            (0x14, 1) => self.set_status(u32::from(value as u8)),
            (0x16, 2) => c.queue_sel = value as u16,
            (0x18..=0x37, _) => {
                let Some(q) = c.queues.get_mut(usize::from(c.queue_sel)) else { return };
                match (off, size) {
                    (0x1a, 2) => q.vector = vector(value as u16),
                    _ if q.ring.ready => {}
                    (0x18, 2) => {
                        let n = value as u16;
                        if n.is_power_of_two() && n <= QUEUE_MAX_SIZE {
                            q.ring.size = n;
                        } else {
                            self.needs_reset();
                        }
                    }
                    (0x1c, 2) if value as u16 == 1 => {
                        if q.enable(&self.mem).is_err() {
                            self.needs_reset();
                        }
                    }
                    (0x20..=0x34, 4 | 8) => {
                        let addr = match (off - 0x20) / 8 {
                            0 => &mut q.ring.desc,
                            1 => &mut q.ring.avail,
                            _ => &mut q.ring.used,
                        };
                        update(addr, off & 4 != 0, size, value);
                    }
                    _ => {}
                }
            }
            (0x2004, 4) => c.events &= !(value as u32),
            (0x3000 | 0x3004, 2) if off == NOTIFY + MULTIPLIER * u64::from(value as u16) => {
                if self.live() && self.kick(value as u16).is_err() {
                    self.needs_reset();
                }
            }
            _ => {}
        }
    }

    fn live(&self) -> bool {
        self.command & BUS_MASTER != 0 &&
            self.common.status & (status::NEEDS_RESET | status::FAILED | status::DRIVER_OK) == status::DRIVER_OK
    }

    fn needs_reset(&mut self) {
        self.common.status |= status::NEEDS_RESET;
        self.interrupt(self.config_vector, 2);
    }

    fn kick(&mut self, index: u16) -> Result<(), QueueError> {
        let queue = self.common.queues.get_mut(usize::from(index)).ok_or(QueueError::BadChain)?;
        if queue.ring.ready {
            queue.submit(&mut self.mem, &mut self.gpu, index, self.common.features)?;
        }
        self.complete()
    }

    fn complete(&mut self) -> Result<(), QueueError> {
        for (index, head, response) in self.gpu.service(&mut self.mem) {
            let q = self.common.queues.get_mut(usize::from(index)).ok_or(QueueError::BadChain)?;
            q.complete(&mut self.mem, head, &response)?;
            if self.mem.read_u16(q.ring.avail)? & 1 == 0 {
                let vector = q.vector;
                self.interrupt(vector, 1);
            }
        }
        Ok(())
    }

    /// Event-loop service for deferred fences and monitored Venus rings.
    pub fn poll(&mut self) {
        if self.live() && self.complete().is_err() {
            self.needs_reset();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::pci::{PciHost, PCI_CONFIG_ADDRESS, PCI_CONFIG_DATA};
    use crate::snapshot::{SaveState, SnapError};
    use crate::virtio_mmio::test_driver::{TestQueue, QSIZE};
    use crate::vsock_bridge::Notify;
    use std::sync::Arc;

    const LAYOUT: RamLayout = RamLayout { low_end: 0x500000, high_len: 0 };
    const REQUEST: u64 = 0x10000;
    const RESPONSE: u64 = 0x9000;

    pub(crate) struct Driver {
        pub pci: VirtioGpuPci,
        mem: GuestMemory,
        queues: [TestQueue; 2],
        pub wake: Arc<Notify>,
    }

    impl Driver {
        pub fn new(gpu: VirtioGpu) -> Self {
            let mut mem = GuestMemory::with_layout(&LAYOUT);
            let pci = VirtioGpuPci::new(gpu, &mut mem, LAYOUT, 48).unwrap();
            Self::from_pci(pci, mem, Arc::default())
        }

        pub(crate) fn from_pci(mut pci: VirtioGpuPci, mem: GuestMemory, wake: Arc<Notify>) -> Self {
            pci.config_write(4, 2, 6);
            for status in [0, 1, 3] {
                pci.mmio_write(REG_BASE + 0x14, 1, status);
            }
            for bank in 0..2 {
                pci.mmio_write(REG_BASE, 4, bank);
                let features = pci.mmio_read(REG_BASE + 4, 4);
                pci.mmio_write(REG_BASE + 8, 4, bank);
                pci.mmio_write(REG_BASE + 12, 4, features);
            }
            pci.mmio_write(REG_BASE + 0x14, 1, 11);
            assert_eq!(pci.mmio_read(REG_BASE + 0x14, 1), 11);
            let queues = [TestQueue::new(0x1000), TestQueue::new(0x5000)];
            for (index, q) in queues.iter().enumerate() {
                pci.mmio_write(REG_BASE + 0x16, 2, index as u64);
                pci.mmio_write(REG_BASE + 0x18, 2, u64::from(QSIZE));
                for (offset, gpa) in [(0x20, q.desc), (0x28, q.avail), (0x30, q.used)] {
                    pci.mmio_write(REG_BASE + offset, 4, gpa as u32 as u64);
                    pci.mmio_write(REG_BASE + offset + 4, 4, gpa >> 32);
                    assert_eq!(pci.mmio_read(REG_BASE + offset, 8), gpa);
                }
                pci.mmio_write(REG_BASE + 0x1c, 2, 1);
            }
            pci.mmio_write(REG_BASE + 0x14, 1, 15);
            assert_eq!(pci.mmio_read(REG_BASE + 0x14, 1), 15);
            Self { pci, mem, queues, wake }
        }

        pub fn venus(venus: crate::venus::VenusBackend) -> Self {
            let wake = Arc::new(Notify::default());
            let signal = wake.clone();
            let backend = venus.with_wake(Arc::new(move || signal.notify()));
            let gpu = VirtioGpu::new(Box::new(backend), Box::new(crate::virtio_gpu::EmulatedShm));
            Self { wake, ..Self::new(gpu) }
        }

        pub fn command(&mut self, data: &[u8]) -> Vec<u8> {
            use std::time::{Duration, Instant};
            self.mem.write_bytes(REQUEST, data).unwrap();
            let split = data.len().min(13);
            let q = &mut self.queues[0];
            let head = q.push(&mut self.mem, &[
                (REQUEST, split as u32, false), (REQUEST + split as u64, (data.len() - split) as u32, false),
                (RESPONSE, 17, true), (RESPONSE + 17, 2048 - 17, true),
            ]);
            self.pci.mmio_write(REG_BASE + NOTIFY, 2, 0);
            let start = Instant::now();
            let (used, written) = loop {
                if let Some(result) = q.pop_used(&self.mem) {
                    break result;
                }
                assert_eq!(self.pci.mmio_read(REG_BASE + 0x14, 1), 15);
                let remaining = Duration::from_millis(900).checked_sub(start.elapsed()).expect("controlq did not retire");
                assert!(self.wake.wait(remaining), "the device was not woken");
                self.pci.poll();
            };
            assert_eq!(used, head);
            let mut response = vec![0; written as usize];
            self.mem.read_bytes(RESPONSE, &mut response).unwrap();
            response
        }

        /// Up to six requests behind one doorbell write.
        pub fn kick(&mut self, requests: &[Vec<u8>]) -> Vec<u16> {
            let heads = requests.iter().zip(1u64..).map(|(data, i)| {
                self.mem.write_bytes(REQUEST + i * 0x1000, data).unwrap();
                self.queues[0].push(&mut self.mem, &[
                    (REQUEST + i * 0x1000, data.len() as u32, false), (RESPONSE + 0x1000 + i * 64, 64, true),
                ])
            }).collect();
            self.pci.mmio_write(REG_BASE + NOTIFY, 2, 0);
            heads
        }

        /// Which requests of the last kick have completed since, and how.
        pub fn completed(&mut self, heads: &[u16]) -> Vec<(usize, u32)> {
            self.pci.poll();
            std::iter::from_fn(|| self.queues[0].pop_used(&self.mem)).map(|(head, _)| {
                let i = heads.iter().position(|&h| h == head).unwrap();
                (i, self.mem.read_u32(RESPONSE + 0x1040 + i as u64 * 64).unwrap())
            }).collect()
        }

        /// The completions of the whole kick, in their order.
        pub fn wait(&mut self, heads: &[u16]) -> Vec<(usize, u32)> {
            use std::time::{Duration, Instant};
            let start = Instant::now();
            let mut done = self.completed(heads);
            while done.len() < heads.len() {
                let remaining = Duration::from_secs(5).checked_sub(start.elapsed()).expect("controlq did not retire");
                assert!(self.wake.wait(remaining), "the device was not woken");
                done.extend(self.completed(heads));
            }
            done
        }

        pub fn shm_write(&mut self, offset: u64, bytes: &[u8]) {
            let base = self.pci.bars[2] + offset;
            for (i, chunk) in bytes.chunks(4).enumerate() {
                let addr = base + 4 * i as u64;
                if let Ok(word) = <[u8; 4]>::try_from(chunk) {
                    self.pci.mmio_write(addr, 4, u64::from(u32::from_le_bytes(word)));
                } else {
                    for (j, &byte) in chunk.iter().enumerate() {
                        self.pci.mmio_write(addr + j as u64, 1, byte.into());
                    }
                }
            }
        }

        pub fn shm_read(&mut self, offset: u64, len: usize) -> Vec<u8> {
            let base = self.pci.bars[2] + offset;
            let mut bytes = vec![0; len];
            for (i, chunk) in bytes.chunks_mut(4).enumerate() {
                let addr = base + 4 * i as u64;
                if chunk.len() == 4 {
                    chunk.copy_from_slice(&(self.pci.mmio_read(addr, 4) as u32).to_le_bytes());
                } else {
                    for (j, byte) in chunk.iter_mut().enumerate() {
                        *byte = self.pci.mmio_read(addr + j as u64, 1) as u8;
                    }
                }
            }
            bytes
        }
    }

    #[test]
    fn pci_function_caps_sizing_and_fallback() {
        let mut host = PciHost::new();
        let base = 1 << 15;
        assert_eq!(host.ecam_read(base, 4), 0xffff_ffff);
        let mut mem = GuestMemory::with_layout(&LAYOUT);
        let pci = VirtioGpuPci::new(VirtioGpu::default(), &mut mem, LAYOUT, 48).unwrap();
        host.gpu = Some(Box::new(pci));
        assert_eq!(host.save(&mut vec![]), Err(SnapError::Busy));
        host.pio_write(PCI_CONFIG_ADDRESS, 4, 0x8000_0800);
        assert_eq!(host.pio_read(PCI_CONFIG_DATA, 4), 0x1050_1af4);
        assert_eq!(host.ecam_read(base + 8, 4), 0x0380_0001);
        assert_eq!(host.ecam_read(base + 6, 2), 0x10);
        let mut next = host.ecam_read(base + 0x34, 1);
        for id in [0, 1, 2, 3, 4, 5, 8] {
            let at = base + next;
            assert_eq!(host.ecam_read(at, 1), if id == 0 { 0x11 } else { 9 });
            if id == 0 {
                assert_eq!(host.ecam_read(at + 2, 2), 2);
                assert_eq!(host.ecam_read(at + 4, 4), 2);
                assert_eq!(host.ecam_read(at + 8, 4), 0x1002);
            } else {
                assert_eq!(host.ecam_read(at + 3, 1), id);
            }
            if id == 8 {
                assert_eq!(host.ecam_read(at + 2, 1), 24);
                assert_eq!(host.ecam_read(at + 4, 2), 0x104);
                assert_eq!(host.ecam_read(at + 12, 4) | host.ecam_read(at + 20, 4) << 32, SHM_SIZE);
            }
            next = host.ecam_read(at + 1, 1);
        }
        assert_eq!(next, 0);
        for (i, size) in BAR_SIZES.iter().copied().enumerate() {
            let reg = base + 0x10 + 8 * i as u64;
            let low = host.ecam_read(reg, 4);
            let high = host.ecam_read(reg + 4, 4);
            host.ecam_write(reg, 4, 0xffff_ffff);
            host.ecam_write(reg + 4, 4, 0xffff_ffff);
            let mask = host.ecam_read(reg, 4) | host.ecam_read(reg + 4, 4) << 32;
            assert_eq!(mask & 15, if i == 2 { 12 } else { 4 });
            assert_eq!(!(mask & !15) + 1, size);
            host.ecam_write(reg, 4, low);
            host.ecam_write(reg + 4, 4, high);
        }
        // PCI_CFG can access advertised aligned register windows only.
        host.ecam_write(base + 0x9c, 4, 4);
        host.ecam_write(base + 0xa0, 4, 1);
        host.ecam_write(base + 0x98, 4, 4);
        assert_eq!(host.ecam_read(base + 0xa0, 4), 1);
        host.ecam_write(base + 0x98, 4, 3);
        assert_eq!(host.ecam_read(base + 0xa0, 4), 0);
        host.ecam_write(base + 0x98, 4, 4);
        host.ecam_write(base + 0x94, 1, 4);
        assert_eq!(host.ecam_read(base + 0xa0, 4), 0);
    }

    #[test]
    fn feature_dependencies_and_reset() {
        let mut d = Driver::new(VirtioGpu::default());
        let p = &mut d.pci;
        p.config_write(0x14, 4, 4);
        assert_eq!(p.mmio_read(REG_BASE + 0x12, 2), 0xffff);
        assert_eq!(p.mmio_read((4 << 32) + REG_BASE + 0x12, 2), 2);
        p.config_write(0x14, 4, 0);
        p.mmio_write(REG_BASE, 4, 1);
        assert_eq!(p.mmio_read(REG_BASE + 4, 4) & (1 << 3), 0, "F_IN_ORDER");
        p.mmio_write(REG_BASE + 12, 4, 0);
        assert_eq!(p.mmio_read(REG_BASE + 12, 4), 1, "feature set frozen");
        assert_eq!(p.mmio_read(REG_BASE + DEVICE + 16, 4), 4096);
        for (lo, hi) in [(0, 0), (0x10, 1), (0x20, 1), (0x3b, 9)] {
            p.mmio_write(REG_BASE + 0x14, 1, 0);
            assert_eq!(p.mmio_read(REG_BASE + 0x14, 1), 0);
            assert_eq!(p.mmio_read(REG_BASE + 0x1c, 2), 0);
            p.mmio_write(REG_BASE + 0x14, 1, 3);
            p.mmio_write(REG_BASE + 12, 4, lo);
            p.mmio_write(REG_BASE + 8, 4, 1);
            p.mmio_write(REG_BASE + 12, 4, hi);
            p.mmio_write(REG_BASE + 0x14, 1, 15);
            assert_eq!(p.mmio_read(REG_BASE + 0x14, 1), 3);
        }
    }

    #[test]
    fn resize_signals_once_and_display_info_matches_the_preferred_timing() {
        let mut d = Driver::new(VirtioGpu::default());
        d.pci.config_write(0x42, 2, MSIX_ENABLE.into());
        d.pci.mmio_write(REG_BASE + 0x10, 2, 2);
        d.pci.mmio_write(MSIX_BASE + 32, 8, 0xfee0_0000);
        d.pci.mmio_write(MSIX_BASE + 40, 8, 0x52);
        assert!(d.pci.set_display_mode(2560, 1440, 120));
        assert_eq!(d.pci.mmio_read(REG_BASE + 0x15, 1), 1);
        assert_eq!(d.pci.mmio_read(REG_BASE + DEVICE, 4), u64::from(VIRTIO_GPU_EVENT_DISPLAY));
        assert_eq!(d.pci.take_msix()[2].unwrap().vector, 0x52);
        assert!(!d.pci.set_display_mode(2560, 1440, 120));
        assert_eq!(d.pci.take_msix(), [None; 3]);
        assert_eq!(d.pci.mmio_read(REG_BASE + 0x15, 1), 1);

        let mut request = [0; 32];
        request[..4].copy_from_slice(&0x0100u32.to_le_bytes());
        let display = d.command(&request[..24]);
        assert_eq!(&display[..4], &0x1101u32.to_le_bytes());
        assert_eq!(&display[32..36], &2560u32.to_le_bytes());
        assert_eq!(&display[36..40], &1440u32.to_le_bytes());
        request[..4].copy_from_slice(&0x010au32.to_le_bytes());
        let reply = d.command(&request);
        assert_eq!(&reply[..4], &0x1104u32.to_le_bytes());
        assert_eq!(&reply[24..28], &128u32.to_le_bytes());
        let edid = &reply[32..160];
        assert_eq!(&edid[..8], &makepad_os_core::edid::EDID_HEADER);
        assert_eq!(&edid[18..20], &[1, 4]);
        assert_eq!(edid.iter().copied().fold(0u8, u8::wrapping_add), 0);
        let mode = makepad_os_core::edid::parse_edid_slice(edid).unwrap().preferred_mode;
        assert_eq!((mode.hactive, mode.vactive, mode.refresh_mhz()), (2560, 1440, 120000));
        d.pci.mmio_write(REG_BASE + DEVICE + 4, 4, 2);
        assert_eq!(d.pci.mmio_read(REG_BASE + DEVICE, 4), 1);
        d.pci.mmio_write(REG_BASE + DEVICE + 4, 4, 1);
        assert_eq!(d.pci.mmio_read(REG_BASE + DEVICE, 4), 0);
        assert!(d.pci.set_display_mode(2560, 1440, 60));
        assert_eq!(d.pci.mmio_read(REG_BASE + 0x15, 1), 2);
        assert_eq!(d.pci.take_msix()[2].unwrap().vector, 0x52);
        d.pci.mmio_write(REG_BASE + 0x14, 1, 0);
        assert_eq!(d.pci.mmio_read(REG_BASE + DEVICE, 4), 0);
        assert_eq!(d.pci.gpu.display_mode().width, 2560);
    }

    #[test]
    fn bus_master_gates_dma_and_used_length_tracks_clipped_writes() {
        let mut d = Driver::new(VirtioGpu::default());
        d.pci.config_write(4, 2, 2);
        d.mem.write_u32(REQUEST, 0x100).unwrap();
        d.mem.fill(RESPONSE, 12, 0xee).unwrap();
        let head = d.queues[0].push(&mut d.mem, &[(REQUEST, 24, false), (RESPONSE, 7, true)]);
        d.pci.mmio_write(REG_BASE + NOTIFY, 2, 0);
        assert_eq!(d.queues[0].pop_used(&d.mem), None);
        assert_eq!(d.mem.read_u32(RESPONSE).unwrap(), 0xeeee_eeee);
        d.pci.config_write(4, 2, 6);
        d.pci.mmio_write(REG_BASE + NOTIFY, 2, 0);
        assert_eq!(d.queues[0].pop_used(&d.mem), Some((head, 7)));
        assert_eq!(d.mem.read_u32(RESPONSE).unwrap(), 0x1101);
        assert_eq!(d.mem.read_u8(RESPONSE + 7).unwrap(), 0xee);
    }

    #[test]
    fn split_chain_cursor_msix_and_pending_replay() {
        let mut d = Driver::new(VirtioGpu::default());
        d.pci.config_write(0x42, 2, MSIX_ENABLE.into());
        d.pci.mmio_write(REG_BASE + 0x16, 2, 0);
        d.pci.mmio_write(REG_BASE + 0x1a, 2, 1);
        d.pci.mmio_write(MSIX_BASE + 16, 8, 0xfee0_1000);
        d.pci.mmio_write(MSIX_BASE + 24, 4, 0x51);
        assert_eq!(d.pci.mmio_read(MSIX_BASE + 28, 4), 1);
        let mut display = [0; 24];
        display[1] = 1;
        let reply = d.command(&display);
        assert_eq!(reply.len(), 408);
        assert_eq!(&reply[..4], &0x1101u32.to_le_bytes());
        assert_eq!(d.pci.take_msix(), [None; 3]);
        assert_eq!(d.pci.mmio_read(MSIX_BASE + 0x1000, 8), 2);
        d.pci.config_write(0x42, 2, 0xc000);
        d.pci.mmio_write(MSIX_BASE + 28, 4, 0);
        assert_eq!(d.pci.take_msix(), [None; 3]);
        d.pci.config_write(0x42, 2, 0x8000);
        let message = d.pci.take_msix()[1].unwrap();
        assert_eq!((message.vector, message.dest), (0x51, 1));
        assert_eq!(d.pci.mmio_read(MSIX_BASE + 0x1000, 8), 0);
        assert_eq!(d.pci.take_msix(), [None; 3]);

        d.mem.fill(REQUEST, 56, 0).unwrap();
        d.mem.write_u32(REQUEST, 0x301).unwrap();
        let head = d.queues[1].push(&mut d.mem, &[(REQUEST, 56, false)]);
        d.pci.mmio_write(REG_BASE + NOTIFY + MULTIPLIER, 2, 1);
        assert_eq!(d.queues[1].pop_used(&d.mem), Some((head, 0)));
        assert_eq!(d.pci.take_msix(), [None; 3], "unmapped cursor vector");
        d.pci.config_write(0x42, 2, 0);
        d.pci.display_changed();
        assert_eq!(d.pci.mmio_read(REG_BASE + DEVICE, 4), 1);
        assert_eq!(d.pci.mmio_read(REG_BASE + ISR, 1), 2);
        assert_eq!(d.pci.mmio_read(REG_BASE + ISR, 1), 0);
        d.pci.mmio_write(REG_BASE + DEVICE + 4, 4, 1);
        assert_eq!(d.pci.mmio_read(REG_BASE + DEVICE, 4), 0);
    }

    #[test]
    fn malformed_dma_stops_both_queues_but_bad_commands_do_not() {
        let mut d = Driver::new(VirtioGpu::default());
        assert_eq!(&d.command(&[0; 16])[..4], &0x1205u32.to_le_bytes());
        assert_eq!(d.pci.mmio_read(REG_BASE + 0x14, 1), 15);
        for case in 0..6 {
            let mut d = Driver::new(VirtioGpu::default());
            let q = &mut d.queues[0];
            q.push(&mut d.mem, &[(REQUEST, 24, false), (RESPONSE, 24, true)]);
            match case {
                0 => d.mem.write_u16(q.avail + 2, QSIZE + 1).unwrap(),
                1 => d.mem.write_u16(q.desc + 14, QSIZE).unwrap(),
                2 => d.mem.write_u16(q.desc + 14, 0).unwrap(),
                3 => d.mem.write_u64(q.desc + 16, u64::MAX - 8).unwrap(),
                4 => d.mem.write_u16(q.desc + 12, 4).unwrap(),
                _ => {
                    d.mem.write_u16(q.desc + 12, 3).unwrap();
                    d.mem.write_u16(q.desc + 28, 0).unwrap();
                }
            }
            d.pci.mmio_write(REG_BASE + NOTIFY, 2, 0);
            assert_eq!(d.pci.mmio_read(REG_BASE + 0x14, 1), 0x4f);
            assert_eq!(d.pci.mmio_read(REG_BASE + ISR, 1), 2);
            assert_eq!(q.pop_used(&d.mem), None);
            d.pci.mmio_write(REG_BASE + 0x14, 1, 15);
            let cursor = &mut d.queues[1];
            cursor.push(&mut d.mem, &[(REQUEST, 56, false)]);
            d.pci.mmio_write(REG_BASE + NOTIFY + MULTIPLIER, 2, 1);
            assert_eq!(cursor.pop_used(&d.mem), None);
            d.pci.mmio_write(REG_BASE + 0x14, 1, 0);
            assert_eq!(d.pci.mmio_read(REG_BASE + 0x14, 1), 0);
        }
    }
}
