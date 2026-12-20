//! A guest's side of the PCI bus, for tests: RAM, register windows and time, as the in-tree
//! drivers want them. The event loop turns whenever the guest touches a register or waits.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::guest_mem::GuestMemory;
use crate::irqchip::ApicMessage;
use crate::pci::PciHost;
use crate::virtio_blk::VecBlockBackend;
use crate::vsock_bridge::Notify;
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use makepad_os_core::hal::HalError;

const RAM: usize = 16 << 20;

pub struct GuestBus {
    pub pci: RefCell<PciHost>,
    pub mem: RefCell<GuestMemory>,
    next: Cell<u64>,
    end: u64,
    notify: Arc<Notify>,
    start: Instant,
}

impl GuestBus {
    pub fn new(notify: Arc<Notify>) -> Self {
        let mut mem = GuestMemory::new();
        mem.add_slot(0, Box::new(vec![0; RAM])).unwrap();
        Self::over(PciHost::default(), mem, 0x1000..RAM as u64, notify)
    }

    /// The devices and RAM of a machine, of which the guest's drivers may use `free`.
    pub fn over(pci: PciHost, mem: GuestMemory, free: Range<u64>, notify: Arc<Notify>) -> Self {
        Self { pci: RefCell::new(pci), mem: RefCell::new(mem), next: Cell::new(free.start), end: free.end, notify, start: Instant::now() }
    }

    /// The same RAM and allocations, as a restored machine finds them, without devices.
    pub fn fork(&self) -> Self {
        let mut bytes = vec![0; RAM];
        self.mem.borrow().read_bytes(0, &mut bytes).unwrap();
        let mut mem = GuestMemory::new();
        mem.add_slot(0, Box::new(bytes)).unwrap();
        Self::over(PciHost::default(), mem, self.next.get()..self.end, self.notify.clone())
    }

    pub fn config_write(&self, device: u64, reg: u64, size: u8, value: u64) {
        self.pci.borrow_mut().ecam_write(device << 15 | reg, size, value);
    }

    pub fn config_read(&self, device: u64, reg: u64) -> u32 {
        self.pci.borrow().ecam_read(device << 15 | reg, 4) as u32
    }

    /// Memory decoding and bus mastering on.
    pub fn enable(&self, device: u64) {
        self.config_write(device, 4, 2, 6);
    }

    /// Turns MSI-X on, with vector `0x40 + n` in entry `n` of the table at `table`.
    pub fn enable_msix(&self, device: u64, table: u64, vectors: u64) {
        let mut pci = self.pci.borrow_mut();
        for n in 0..vectors {
            pci.mmio_write(table + 16 * n, 8, 0xFEE0_0000);
            pci.mmio_write(table + 16 * n + 8, 8, 0x40 + n);
        }
        pci.ecam_write(device << 15 | 0x42, 2, 0x8000);
    }

    pub fn turn(&self) {
        self.pci.borrow_mut().poll();
    }

    /// The vectors that fired since the last call.
    pub fn interrupts(&self) -> Vec<u8> {
        self.pci.borrow_mut().take_msix().into_iter().map(|m: ApicMessage| m.vector).collect()
    }

    pub fn window(&self, base: u32) -> Window<'_> {
        Window { bus: self, base: base.into() }
    }

    pub fn alloc(&self, bytes: usize) -> u64 {
        let at = self.next.get();
        self.next.set((at + bytes as u64).next_multiple_of(4096));
        assert!(self.next.get() <= self.end);
        at
    }

    pub fn read(&self, gpa: u64, len: usize) -> Vec<u8> {
        let mut bytes = vec![0; len];
        self.mem.borrow().read_bytes(gpa, &mut bytes).unwrap();
        bytes
    }

    pub fn write(&self, gpa: u64, bytes: &[u8]) {
        self.mem.borrow_mut().write_bytes(gpa, bytes).unwrap();
    }
}

pub struct Window<'a> {
    bus: &'a GuestBus,
    base: u64,
}

impl Window<'_> {
    fn get(&self, off: u32, size: u8) -> u64 {
        self.bus.turn();
        self.bus.pci.borrow_mut().mmio_read(self.base + u64::from(off), size)
    }

    fn put(&self, off: u32, size: u8, value: u64) {
        self.bus.pci.borrow_mut().mmio_write(self.base + u64::from(off), size, value);
        self.bus.turn();
    }
}

impl Mmio for Window<'_> {
    fn r8(&self, off: u32) -> u8 {
        self.get(off, 1) as u8
    }
    fn r16(&self, off: u32) -> u16 {
        self.get(off, 2) as u16
    }
    fn r32(&self, off: u32) -> u32 {
        self.get(off, 4) as u32
    }
    fn w8(&self, off: u32, v: u8) {
        self.put(off, 1, v.into());
    }
    fn w16(&self, off: u32, v: u16) {
        self.put(off, 2, v.into());
    }
    fn w32(&self, off: u32, v: u32) {
        self.put(off, 4, v.into());
    }
}

impl Clock for GuestBus {
    fn now_ns(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    /// Returns early when a device has something to do.
    fn wait(&self, ns: u64) {
        self.notify.wait(Duration::from_nanos(ns.min(1_000_000)));
        self.turn();
    }
}

pub struct GuestBuffer {
    mem: RefCell<GuestMemory>,
    at: u64,
    len: usize,
}

impl DmaMem for GuestBuffer {
    fn bus(&self) -> u64 {
        self.at
    }
    fn len(&self) -> usize {
        self.len
    }
    fn read(&self, off: usize, dst: &mut [u8]) {
        self.mem.borrow().read_bytes(self.at + off as u64, dst).unwrap();
    }
    fn write(&self, off: usize, src: &[u8]) {
        self.mem.borrow_mut().write_bytes(self.at + off as u64, src).unwrap();
    }
    fn r32(&self, off: usize) -> u32 {
        self.mem.borrow().read_u32(self.at + off as u64).unwrap()
    }
    fn w32(&self, off: usize, v: u32) {
        self.mem.borrow_mut().write_u32(self.at + off as u64, v).unwrap();
    }
    fn r64(&self, off: usize) -> u64 {
        self.mem.borrow().read_u64(self.at + off as u64).unwrap()
    }
    fn w64(&self, off: usize, v: u64) {
        self.mem.borrow_mut().write_u64(self.at + off as u64, v).unwrap();
    }
}

/// Allocates for a driver. Nothing is ever freed.
pub struct Dma<'a>(pub &'a GuestBus);

impl DmaAlloc for Dma<'_> {
    type Buf = GuestBuffer;
    fn alloc(&mut self, bytes: usize, _below_4g: bool) -> Result<GuestBuffer, HalError> {
        let mem = RefCell::new(self.0.mem.borrow_mut().shared_view());
        Ok(GuestBuffer { mem, at: self.0.alloc(bytes), len: bytes })
    }
    fn free(&mut self, _: GuestBuffer) {}
}

/// A disk the test can look at while a controller owns it.
pub type SharedDisk = Arc<Mutex<VecBlockBackend>>;

pub fn shared_disk(bytes: Vec<u8>) -> SharedDisk {
    Arc::new(Mutex::new(VecBlockBackend::new(bytes)))
}
