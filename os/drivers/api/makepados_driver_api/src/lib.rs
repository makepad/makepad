//! Safe capability API offered to source drivers compiled by MakepadOS (`relax_host`'s
//! `driver_pal`). The driver manager compiles this trusted host-bridge crate from the store
//! alongside safe-Rust (`#![forbid(unsafe_code)]`) boot, hotplug, and USB drivers; a driver
//! names `makepados_driver_api` in its manifest's `deps`.
//!
//! Every call is checked in the host PAL against the calling driver's manifest capabilities
//! and handle ownership: safe drivers never touch raw pointers or `unsafe` code.

extern "C" {
    fn mkd_log(ptr: *const u8, len: usize);
    fn mkd_monotonic_ns() -> u64;
    fn mkd_pci_count() -> u32;
    fn mkd_pci_ident(index: u32) -> u64;
    fn mkd_pci_config_read32(index: u32, offset: u16, out: *mut u32) -> i32;
    fn mkd_pci_map_bar(index: u32, bar: u8, out_va: *mut u64, out_size: *mut u64) -> i32;
    fn mkd_dma_alloc(bytes: usize, out_va: *mut u64, out_dma: *mut u64) -> i32;
    fn mkd_dma_free(va: u64) -> i32;
    fn mkd_bar_open(index: u32, bar: u8, out_len: *mut u32) -> i32;
    fn mkd_bar_read(handle: u32, off: u32, width: u32, out_val: *mut u64) -> i32;
    fn mkd_bar_write(handle: u32, off: u32, width: u32, val: u64) -> i32;
    fn mkd_bar_close(handle: u32) -> i32;
    fn mkd_dma_buf_alloc(bytes: usize, out_bus: *mut u64) -> i32;
    fn mkd_dma_buf_read(handle: u32, off: usize, dst: *mut u8, len: usize) -> i32;
    fn mkd_dma_buf_write(handle: u32, off: usize, src: *const u8, len: usize) -> i32;
    fn mkd_dma_buf_free(handle: u32) -> i32;
    fn mkd_usb_device_desc(handle: u32, out: *mut u8, len: usize) -> i32;
    fn mkd_usb_config_desc(handle: u32, out: *mut u8, cap: usize) -> i32;
    fn mkd_usb_control(handle: u32, setup_u64: u64, data: *mut u8, len: usize, timeout_ms: u32) -> i32;
    fn mkd_usb_bulk_in(handle: u32, ep: u8, buf: *mut u8, len: usize, timeout_ms: u32) -> i32;
    fn mkd_usb_bulk_out(handle: u32, ep: u8, data: *const u8, len: usize, timeout_ms: u32) -> i32;
    fn mkd_usb_interrupt_in(handle: u32, ep: u8, buf: *mut u8, len: usize, timeout_ms: u32) -> i32;
    fn mkd_usb_reset_endpoint(handle: u32, ep: u8) -> i32;
    fn mkd_report(value: u64) -> u64;
}

/// A PCI function as the kernel found it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciIdent {
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
}

/// Writes a line to the console, prefixed with the driver's name.
pub fn log(text: &str) {
    unsafe { mkd_log(text.as_ptr(), text.len()) }
}

/// Nanoseconds since boot.
pub fn monotonic_ns() -> u64 {
    unsafe { mkd_monotonic_ns() }
}

/// The PCI functions the kernel found (0 without PCI, or without the `pci` capability).
pub fn pci_count() -> u32 {
    unsafe { mkd_pci_count() }
}

/// The identity of PCI function `index`.
pub fn pci_ident(index: u32) -> Option<PciIdent> {
    let v = unsafe { mkd_pci_ident(index) };
    if v == u64::MAX {
        return None;
    }
    Some(PciIdent { vendor: v as u16, device: (v >> 16) as u16, class: (v >> 32) as u8, subclass: (v >> 40) as u8 })
}

/// One aligned dword of function `index`'s configuration space.
pub fn pci_config_read32(index: u32, offset: u16) -> Option<u32> {
    let mut v = 0u32;
    (unsafe { mkd_pci_config_read32(index, offset, &mut v) } == 0).then_some(v)
}

/// BAR `bar` of function `index` mapped uncached: its address and length (privileged compat).
pub fn pci_map_bar(index: u32, bar: u8) -> Option<(u64, u64)> {
    let (mut va, mut size) = (0u64, 0u64);
    (unsafe { mkd_pci_map_bar(index, bar, &mut va, &mut size) } == 0).then_some((va, size))
}

// --- Safe bounded MMIO BAR capability (no raw pointers) ------------------------------------------

/// A capability-scoped, bounds- and alignment-checked MMIO BAR handle owned by this driver.
pub struct MmioBar {
    handle: u32,
    base_off: u32,
    len: u32,
}

/// A borrowed narrowed sub-window over an [`MmioBar`].
#[derive(Clone, Copy)]
pub struct MmioBarView<'a> {
    bar: &'a MmioBar,
    base_off: u32,
    len: u32,
}

impl MmioBar {
    /// Opens PCI function `index`'s BAR `bar` as a bounded capability handle.
    pub fn open(index: u32, bar: u8) -> Option<Self> {
        let mut len = 0u32;
        let h = unsafe { mkd_bar_open(index, bar, &mut len) };
        (h >= 0).then_some(Self { handle: h as u32, base_off: 0, len })
    }

    pub fn len(&self) -> u32 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn sub_window(&self, off: u32, len: u32) -> Option<MmioBarView<'_>> {
        let end = off.checked_add(len)?;
        if end > self.len {
            return None;
        }
        let abs = self.base_off.checked_add(off)?;
        abs.checked_add(len)?;
        Some(MmioBarView { bar: self, base_off: abs, len })
    }

    fn read_checked(&self, off: u32, width: u32) -> Option<u64> {
        let end = off.checked_add(width)?;
        if end > self.len || off % width != 0 {
            return None;
        }
        let abs = self.base_off.checked_add(off)?;
        if abs % width != 0 {
            return None;
        }
        let mut val = 0u64;
        (unsafe { mkd_bar_read(self.handle, abs, width, &mut val) } == 0).then_some(val)
    }

    fn write_checked(&self, off: u32, width: u32, val: u64) -> bool {
        let Some(end) = off.checked_add(width) else { return false };
        if end > self.len || off % width != 0 {
            return false;
        }
        let Some(abs) = self.base_off.checked_add(off) else { return false };
        if abs % width != 0 {
            return false;
        }
        unsafe { mkd_bar_write(self.handle, abs, width, val) == 0 }
    }

    pub fn r8(&self, off: u32) -> Option<u8> { self.read_checked(off, 1).map(|v| v as u8) }
    pub fn r16(&self, off: u32) -> Option<u16> { self.read_checked(off, 2).map(|v| v as u16) }
    pub fn r32(&self, off: u32) -> Option<u32> { self.read_checked(off, 4).map(|v| v as u32) }
    pub fn r64(&self, off: u32) -> Option<u64> { self.read_checked(off, 8) }
    pub fn w8(&self, off: u32, v: u8) -> bool { self.write_checked(off, 1, u64::from(v)) }
    pub fn w16(&self, off: u32, v: u16) -> bool { self.write_checked(off, 2, u64::from(v)) }
    pub fn w32(&self, off: u32, v: u32) -> bool { self.write_checked(off, 4, u64::from(v)) }
    pub fn w64(&self, off: u32, v: u64) -> bool { self.write_checked(off, 8, v) }
}

impl Drop for MmioBar {
    fn drop(&mut self) {
        unsafe {
            let _ = mkd_bar_close(self.handle);
        }
    }
}

impl MmioBarView<'_> {
    pub fn len(&self) -> u32 { self.len }
    pub fn is_empty(&self) -> bool { self.len == 0 }
    pub fn r8(&self, off: u32) -> Option<u8> {
        let abs = self.checked(off, 1)?;
        self.bar.r8(abs)
    }
    pub fn r16(&self, off: u32) -> Option<u16> {
        let abs = self.checked(off, 2)?;
        self.bar.r16(abs)
    }
    pub fn r32(&self, off: u32) -> Option<u32> {
        let abs = self.checked(off, 4)?;
        self.bar.r32(abs)
    }
    pub fn r64(&self, off: u32) -> Option<u64> {
        let abs = self.checked(off, 8)?;
        self.bar.r64(abs)
    }
    pub fn w8(&self, off: u32, v: u8) -> bool { self.checked(off, 1).is_some_and(|a| self.bar.w8(a, v)) }
    pub fn w16(&self, off: u32, v: u16) -> bool { self.checked(off, 2).is_some_and(|a| self.bar.w16(a, v)) }
    pub fn w32(&self, off: u32, v: u32) -> bool { self.checked(off, 4).is_some_and(|a| self.bar.w32(a, v)) }
    pub fn w64(&self, off: u32, v: u64) -> bool { self.checked(off, 8).is_some_and(|a| self.bar.w64(a, v)) }

    fn checked(&self, off: u32, width: u32) -> Option<u32> {
        let end = off.checked_add(width)?;
        if end > self.len || off % width != 0 {
            return None;
        }
        let abs = self.base_off.checked_add(off)?;
        (abs % width == 0).then_some(abs)
    }
}

// --- Safe bounded DMA capability (no raw pointers) -----------------------------------------------

/// Zeroed, physically contiguous DMA buffer accessed strictly via bounds-checked host copies
/// (no raw pointers exposed to safe-Rust drivers).
pub struct SafeDmaBuffer {
    handle: u32,
    bus: u64,
    len: usize,
}

impl SafeDmaBuffer {
    pub fn alloc(len: usize) -> Option<Self> {
        if len == 0 {
            return None;
        }
        let mut bus = 0u64;
        let h = unsafe { mkd_dma_buf_alloc(len, &mut bus) };
        (h >= 0).then_some(Self { handle: h as u32, bus, len })
    }

    pub fn len(&self) -> usize { self.len }
    pub fn is_empty(&self) -> bool { self.len == 0 }

    pub fn bus_addr(&self, off: usize, len: usize) -> Option<u64> {
        let end = off.checked_add(len)?;
        if end > self.len {
            return None;
        }
        let addr = self.bus.checked_add(u64::try_from(off).ok()?)?;
        addr.checked_add(u64::try_from(len).ok()?)?;
        Some(addr)
    }

    pub fn read_checked(&self, off: usize, dst: &mut [u8]) -> bool {
        off.checked_add(dst.len()).is_some_and(|end| end <= self.len)
            && unsafe { mkd_dma_buf_read(self.handle, off, dst.as_mut_ptr(), dst.len()) == 0 }
    }

    pub fn write_checked(&self, off: usize, src: &[u8]) -> bool {
        off.checked_add(src.len()).is_some_and(|end| end <= self.len)
            && unsafe { mkd_dma_buf_write(self.handle, off, src.as_ptr(), src.len()) == 0 }
    }

    pub fn r32_checked(&self, off: usize) -> Option<u32> {
        if off % 4 != 0 {
            return None;
        }
        let mut b = [0u8; 4];
        self.read_checked(off, &mut b).then(|| u32::from_le_bytes(b))
    }

    pub fn w32_checked(&self, off: usize, v: u32) -> bool {
        off % 4 == 0 && self.write_checked(off, &v.to_le_bytes())
    }

    pub fn r64_checked(&self, off: usize) -> Option<u64> {
        if off % 8 != 0 {
            return None;
        }
        let mut b = [0u8; 8];
        self.read_checked(off, &mut b).then(|| u64::from_le_bytes(b))
    }

    pub fn w64_checked(&self, off: usize, v: u64) -> bool {
        off % 8 == 0 && self.write_checked(off, &v.to_le_bytes())
    }
}

impl Drop for SafeDmaBuffer {
    fn drop(&mut self) {
        unsafe {
            let _ = mkd_dma_buf_free(self.handle);
        }
    }
}

/// Zeroed, physically contiguous memory a device may read and write (legacy raw-pointer compat).
pub struct DmaBuffer {
    va: u64,
    dma: u64,
    len: usize,
}

impl DmaBuffer {
    pub fn alloc(len: usize) -> Option<DmaBuffer> {
        let (mut va, mut dma) = (0u64, 0u64);
        (unsafe { mkd_dma_alloc(len, &mut va, &mut dma) } == 0 && va != 0).then_some(DmaBuffer { va, dma, len })
    }

    /// Its kernel address: what a privileged legacy driver reads and writes through raw pointers.
    pub fn as_mut_ptr(&self) -> *mut u8 {
        self.va as *mut u8
    }

    /// Its bus address: what a device is given.
    pub fn bus_addr(&self) -> u64 {
        self.dma
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for DmaBuffer {
    fn drop(&mut self) {
        unsafe {
            mkd_dma_free(self.va);
        }
    }
}

// --- Safe USB device capability handle (for hotplugged safe-Rust USB drivers) --------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsbDeviceDesc {
    pub usb_bcd: u16,
    pub vendor: u16,
    pub product: u16,
    pub class: u8,
    pub max_packet0: u8,
    pub configs: u8,
    pub speed: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbError {
    InvalidOrDenied,
    Overflow,
    Stall,
    Timeout,
    Disconnected,
    Io,
}

fn decode_usb_result(rc: i32) -> Result<usize, UsbError> {
    if rc >= 0 {
        return Ok(rc as usize);
    }
    Err(match rc {
        -2 => UsbError::Overflow,
        -3 => UsbError::Stall,
        -4 => UsbError::Timeout,
        -5 => UsbError::Disconnected,
        -6 => UsbError::Io,
        _ => UsbError::InvalidOrDenied,
    })
}

/// Safe handle to a hotplugged USB device bound to this driver by `driver_mgr`.
pub struct UsbDevice {
    handle: u32,
    desc: UsbDeviceDesc,
    config: Vec<u8>,
}

impl UsbDevice {
    /// Opens USB capability handle `handle` (owned by this driver).
    pub fn open(handle: u32) -> Option<Self> {
        let mut raw = [0u8; 12];
        if unsafe { mkd_usb_device_desc(handle, raw.as_mut_ptr(), raw.len()) } != 12 {
            return None;
        }
        let desc = UsbDeviceDesc {
            usb_bcd: u16::from_le_bytes([raw[0], raw[1]]),
            vendor: u16::from_le_bytes([raw[2], raw[3]]),
            product: u16::from_le_bytes([raw[4], raw[5]]),
            class: raw[6],
            max_packet0: raw[7],
            configs: raw[8],
            speed: raw[9],
        };
        let mut config = vec![0u8; 4096];
        let n = unsafe { mkd_usb_config_desc(handle, config.as_mut_ptr(), config.len()) };
        if n < 0 {
            return None;
        }
        config.truncate(n as usize);
        Some(Self { handle, desc, config })
    }

    pub fn device_desc(&self) -> UsbDeviceDesc { self.desc }
    pub fn config_desc(&self) -> &[u8] { &self.config }

    pub fn control_transfer(&mut self, setup_u64: u64, data: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError> {
        decode_usb_result(unsafe { mkd_usb_control(self.handle, setup_u64, data.as_mut_ptr(), data.len(), timeout_ms) })
    }

    pub fn bulk_in(&mut self, ep: u8, buf: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError> {
        decode_usb_result(unsafe { mkd_usb_bulk_in(self.handle, ep, buf.as_mut_ptr(), buf.len(), timeout_ms) })
    }

    pub fn bulk_out(&mut self, ep: u8, data: &[u8], timeout_ms: u32) -> Result<usize, UsbError> {
        decode_usb_result(unsafe { mkd_usb_bulk_out(self.handle, ep, data.as_ptr(), data.len(), timeout_ms) })
    }

    pub fn interrupt_in(&mut self, ep: u8, buf: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError> {
        decode_usb_result(unsafe { mkd_usb_interrupt_in(self.handle, ep, buf.as_mut_ptr(), buf.len(), timeout_ms) })
    }

    pub fn reset_endpoint(&mut self, ep: u8) -> Result<(), UsbError> {
        decode_usb_result(unsafe { mkd_usb_reset_endpoint(self.handle, ep) }).map(|_| ())
    }
}

/// Reports an entry's result (a probe's, a remove's) to the driver manager and returns it:
/// an entry ends with this.
pub fn report(value: u64) -> u64 {
    unsafe { mkd_report(value) }
}
