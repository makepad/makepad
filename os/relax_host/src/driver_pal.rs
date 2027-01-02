//! The functions a source driver reaches: capability-scoped MMIO BAR handles, bounded coherent
//! DMA handles, safe USB device capabilities (`UsbDeviceCap`), PCI identity/config space, a
//! clock, the console, and an entry's report. They are registered with the C library layer by
//! name, so a safe-Rust driver crate compiled on the device calls them through
//! `makepados_driver_api` without using any `unsafe` code of its own.
//!
//! Every call is checked against the capabilities AND handle ownership of the driver running on
//! the calling thread (`DriverScope`): a driver whose manifest does not ask for `pci` gets no
//! PCI device, one without `mmio` gets no MMIO BAR, one without `dma` gets no DMA memory, and
//! one without `usb` gets no USB transfers. A refused call answers -1 and is counted and logged.

use fs_common::{BlockReader, FsError};
use makepad_os_core::abi::KernelPalTable;
use makepad_os_core::driver::DriverCap;
use makepad_os_core::drv::{UsbDeviceCap, UsbError};
use makepad_os_core::pci::PciDeviceDesc;
use makepad_os_core::usb::SetupPacket;
use makepad_os_std_shim as shim;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

static PAL: AtomicPtr<KernelPalTable> = AtomicPtr::new(std::ptr::null_mut());
/// The value the last entry reported (`mkd_report`).
static LAST_REPORT: AtomicU64 = AtomicU64::new(0);
static REPORTS: AtomicU64 = AtomicU64::new(0);
/// Calls a driver made without the capability they need.
pub static REFUSED_CALLS: AtomicU64 = AtomicU64::new(0);

/// A host-managed mapped MMIO BAR handle owned by one driver.
struct MappedBar {
    owner: String,
    va: u64,
    len: u32,
}

/// A host-managed coherent DMA buffer handle owned by one driver.
struct MappedDma {
    owner: String,
    va: u64,
    len: usize,
}

/// A host-managed safe USB device capability bound to one driver.
struct BoundUsbDevice {
    owner: String,
    dev: Box<dyn UsbDeviceCap + Send>,
}

/// A host-managed block device handle exposed read-only to FS drivers via `mkd_blk_read`.
struct BoundBlockDevice {
    detached: AtomicBool,
    dev: Mutex<Option<Box<dyn BlockReader + Send>>>,
}

static BAR_HANDLES: Mutex<Vec<Option<MappedBar>>> = Mutex::new(Vec::new());
static DMA_HANDLES: Mutex<Vec<Option<MappedDma>>> = Mutex::new(Vec::new());
static USB_HANDLES: Mutex<Vec<Option<BoundUsbDevice>>> = Mutex::new(Vec::new());
static BLOCK_HANDLES: Mutex<Vec<Option<Arc<BoundBlockDevice>>>> = Mutex::new(Vec::new());

thread_local! {
    /// The driver running on this thread: its name and capabilities.
    static CURRENT: RefCell<Option<(String, Vec<DriverCap>)>> = const { RefCell::new(None) };
}

fn pal() -> Option<&'static KernelPalTable> {
    let p = PAL.load(Ordering::Acquire);
    (!p.is_null()).then(|| unsafe { &*p })
}

fn current_driver_name() -> Option<String> {
    CURRENT.with(|c| c.borrow().as_ref().map(|(n, _)| n.clone()))
}

/// The driver `name` with capabilities `caps` runs on this thread while the scope lives.
pub struct DriverScope;

impl DriverScope {
    pub fn enter(name: &str, caps: &[DriverCap]) -> DriverScope {
        CURRENT.with(|c| *c.borrow_mut() = Some((name.to_string(), caps.to_vec())));
        DriverScope
    }
}

impl Drop for DriverScope {
    fn drop(&mut self) {
        CURRENT.with(|c| *c.borrow_mut() = None);
    }
}

/// Whether the running driver may use `cap`; a refusal is counted and logged.
fn allowed(cap: DriverCap, what: &str) -> bool {
    let (ok, name) = CURRENT.with(|c| match &*c.borrow() {
        Some((name, caps)) => (caps.contains(&cap), name.clone()),
        None => (false, "<no driver>".to_string()),
    });
    if !ok {
        REFUSED_CALLS.fetch_add(1, Ordering::Relaxed);
        println!("[driver-pal] refused {what} to {name}: its manifest does not ask for {cap:?}");
    }
    ok
}

/// Registers a safe `UsbDeviceCap` handle owned by `owner` and returns its opaque handle id.
pub fn bind_usb_device(owner: &str, dev: Box<dyn UsbDeviceCap + Send>) -> u32 {
    let mut table = USB_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((idx, slot)) = table.iter_mut().enumerate().find(|(_, s)| s.is_none()) {
        *slot = Some(BoundUsbDevice { owner: owner.to_string(), dev });
        return idx as u32;
    }
    let idx = table.len() as u32;
    table.push(Some(BoundUsbDevice { owner: owner.to_string(), dev }));
    idx
}

/// Give a driver a handle to an unclaimed device from the kernel's inventory.
pub fn bind_pal_usb_device(owner: &str, dev_id: u32) -> Result<u32, i32> {
    let dev = crate::usb_bridge::PalUsbCap::open(dev_id)?;
    Ok(bind_usb_device(owner, Box::new(dev)))
}

/// Unregisters a previously bound USB device capability handle.
pub fn unbind_usb_device(handle: u32) {
    let mut table = USB_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = table.get_mut(handle as usize) {
        *slot = None;
    }
}

/// Registers a read-only block device handle for JIT filesystem drivers (`mkd_blk_read`).
#[allow(dead_code)]
pub fn bind_block_device(dev: Box<dyn BlockReader + Send>) -> u32 {
    let entry = Arc::new(BoundBlockDevice {
        detached: AtomicBool::new(false),
        dev: Mutex::new(Some(dev)),
    });
    let mut table = BLOCK_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((idx, slot)) = table.iter_mut().enumerate().find(|(_, s)| s.is_none()) {
        *slot = Some(entry);
        return idx as u32;
    }
    let idx = table.len() as u32;
    table.push(Some(entry));
    idx
}

/// Detaches a bound block device handle immediately (sudden USB hot-unplug or clean unmount):
/// flips `detached = true` and drops the underlying device so all subsequent `mkd_blk_read`
/// calls fail fast with `-ENODEV` (`-19`).
#[allow(dead_code)]
pub fn unbind_block_device(handle: u32) {
    let entry = {
        let mut table = BLOCK_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
        table.get_mut(handle as usize).and_then(|s| s.take())
    };
    if let Some(bound) = entry {
        bound.detached.store(true, Ordering::SeqCst);
        let mut guard = bound.dev.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }
}

/// Releases every BAR, DMA, and USB capability handle owned by `owner` (called on driver unload).
pub fn release_driver_resources(owner: &str) {
    if let Ok(mut bars) = BAR_HANDLES.lock() {
        for slot in bars.iter_mut() {
            if slot.as_ref().is_some_and(|b| b.owner == owner) {
                *slot = None;
            }
        }
    }
    if let Ok(mut dmas) = DMA_HANDLES.lock() {
        for slot in dmas.iter_mut() {
            if slot.as_ref().is_some_and(|d| d.owner == owner) {
                if let Some(d) = slot.take() {
                    if let Some(p) = pal() {
                        let _ = (p.dma_free)(d.va);
                    }
                }
            }
        }
    }
    if let Ok(mut usbs) = USB_HANDLES.lock() {
        for slot in usbs.iter_mut() {
            if slot.as_ref().is_some_and(|u| u.owner == owner) {
                *slot = None;
            }
        }
    }
}

fn usb_err_code(err: UsbError) -> i32 {
    match err {
        UsbError::InvalidArg | UsbError::PermissionDenied => -1,
        UsbError::Overflow => -2,
        UsbError::Stall => -3,
        UsbError::Timeout => -4,
        UsbError::Disconnected => -5,
        UsbError::Io => -6,
    }
}

extern "C" fn mkd_log(ptr: *const u8, len: usize) {
    let text = if ptr.is_null() { &[][..] } else { unsafe { std::slice::from_raw_parts(ptr, len.min(4096)) } };
    let name = CURRENT.with(|c| c.borrow().as_ref().map_or_else(|| "?".to_string(), |(n, _)| n.clone()));
    println!("[driver {name}] {}", String::from_utf8_lossy(text));
}

extern "C" fn mkd_monotonic_ns() -> u64 {
    pal().map_or(0, |p| (p.monotonic_ns)())
}

extern "C" fn mkd_pci_count() -> u32 {
    if !allowed(DriverCap::Pci, "pci_count") {
        return 0;
    }
    pal().map_or(0, |p| (p.pci_device_count)())
}

/// Function `index`'s vendor (bits 0..16), device (16..32), class (32..40) and subclass
/// (40..48); u64::MAX when there is none or the driver may not ask.
extern "C" fn mkd_pci_ident(index: u32) -> u64 {
    if !allowed(DriverCap::Pci, "pci_ident") {
        return u64::MAX;
    }
    let Some(p) = pal() else { return u64::MAX };
    let mut d = PciDeviceDesc::default();
    if (p.pci_device_info)(index, &mut d) != 0 {
        return u64::MAX;
    }
    u64::from(d.vendor_id) | u64::from(d.device_id) << 16 | u64::from(d.class) << 32 | u64::from(d.subclass) << 40
}

extern "C" fn mkd_pci_config_read32(index: u32, offset: u16, out: *mut u32) -> i32 {
    if !allowed(DriverCap::Pci, "pci_config_read32") || out.is_null() {
        return -1;
    }
    pal().map_or(-1, |p| (p.pci_config_read32)(index, offset, out))
}

extern "C" fn mkd_pci_map_bar(index: u32, bar: u8, out_va: *mut u64, out_size: *mut u64) -> i32 {
    if !allowed(DriverCap::Mmio, "pci_map_bar") || out_va.is_null() || out_size.is_null() {
        return -1;
    }
    pal().map_or(-1, |p| (p.pci_map_bar)(index, bar, 0, out_va, out_size))
}

extern "C" fn mkd_dma_alloc(bytes: usize, out_va: *mut u64, out_dma: *mut u64) -> i32 {
    if !allowed(DriverCap::Dma, "dma_alloc") || out_va.is_null() || out_dma.is_null() {
        return -1;
    }
    pal().map_or(-1, |p| (p.dma_alloc)(bytes, 0, out_va, out_dma))
}

extern "C" fn mkd_dma_free(va: u64) -> i32 {
    if !allowed(DriverCap::Dma, "dma_free") {
        return -1;
    }
    pal().map_or(-1, |p| (p.dma_free)(va))
}

// --- Safe capability-scoped BAR handles (no raw pointers exposed to drivers) ---------------------

extern "C" fn mkd_bar_open(index: u32, bar: u8, out_len: *mut u32) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    if !allowed(DriverCap::Mmio, "bar_open") || out_len.is_null() {
        return -1;
    }
    let Some(owner) = current_driver_name() else { return -1 };
    let Some(p) = pal() else { return -1 };
    let (mut va, mut size) = (0u64, 0u64);
    if (p.pci_map_bar)(index, bar, 0, &mut va, &mut size) != 0 || va == 0 {
        return -1;
    }
    let len = u32::try_from(size).unwrap_or(u32::MAX);
    unsafe { *out_len = len };
    let mut table = BAR_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((idx, slot)) = table.iter_mut().enumerate().find(|(_, s)| s.is_none()) {
        *slot = Some(MappedBar { owner, va, len });
        return idx as i32;
    }
    let Ok(idx) = i32::try_from(table.len()) else { return -1 };
    table.push(Some(MappedBar { owner, va, len }));
    idx
}

extern "C" fn mkd_bar_read(handle: u32, off: u32, width: u32, out_val: *mut u64) -> i32 {
    if !allowed(DriverCap::Mmio, "bar_read") || out_val.is_null() {
        return -1;
    }
    let Some(owner) = current_driver_name() else { return -1 };
    if !matches!(width, 1 | 2 | 4 | 8) {
        return -1;
    }
    let table = BAR_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(bar)) = table.get(handle as usize) else { return -1 };
    if bar.owner != owner {
        REFUSED_CALLS.fetch_add(1, Ordering::Relaxed);
        return -1;
    }
    let Some(end) = off.checked_add(width) else { return -1 };
    if end > bar.len || off % width != 0 {
        return -1;
    }
    let Some(va) = bar.va.checked_add(u64::from(off)) else { return -1 };
    if va % u64::from(width) != 0 {
        return -1;
    }
    let val = match width {
        1 => u64::from(unsafe { (va as *const u8).read_volatile() }),
        2 => u64::from(unsafe { (va as *const u16).read_volatile() }),
        4 => u64::from(unsafe { (va as *const u32).read_volatile() }),
        8 => {
            let lo = unsafe { (va as *const u32).read_volatile() };
            let hi = unsafe { ((va + 4) as *const u32).read_volatile() };
            u64::from(lo) | (u64::from(hi) << 32)
        }
        _ => return -1,
    };
    unsafe { *out_val = val };
    0
}

extern "C" fn mkd_bar_write(handle: u32, off: u32, width: u32, val: u64) -> i32 {
    if !allowed(DriverCap::Mmio, "bar_write") {
        return -1;
    }
    let Some(owner) = current_driver_name() else { return -1 };
    if !matches!(width, 1 | 2 | 4 | 8) {
        return -1;
    }
    let table = BAR_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(bar)) = table.get(handle as usize) else { return -1 };
    if bar.owner != owner {
        REFUSED_CALLS.fetch_add(1, Ordering::Relaxed);
        return -1;
    }
    let Some(end) = off.checked_add(width) else { return -1 };
    if end > bar.len || off % width != 0 {
        return -1;
    }
    let Some(va) = bar.va.checked_add(u64::from(off)) else { return -1 };
    if va % u64::from(width) != 0 {
        return -1;
    }
    match width {
        1 => unsafe { (va as *mut u8).write_volatile(val as u8) },
        2 => unsafe { (va as *mut u16).write_volatile(val as u16) },
        4 => unsafe { (va as *mut u32).write_volatile(val as u32) },
        8 => unsafe {
            (va as *mut u32).write_volatile(val as u32);
            ((va + 4) as *mut u32).write_volatile((val >> 32) as u32);
        },
        _ => return -1,
    }
    0
}

extern "C" fn mkd_bar_close(handle: u32) -> i32 {
    if !allowed(DriverCap::Mmio, "bar_close") {
        return -1;
    }
    let Some(owner) = current_driver_name() else { return -1 };
    let mut table = BAR_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(slot) = table.get_mut(handle as usize) else { return -1 };
    if !slot.as_ref().is_some_and(|b| b.owner == owner) {
        return -1;
    }
    *slot = None;
    0
}

// --- Safe capability-scoped DMA handles (no raw pointers exposed to drivers) ---------------------

extern "C" fn mkd_dma_buf_alloc(bytes: usize, out_bus: *mut u64) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    if !allowed(DriverCap::Dma, "dma_buf_alloc") || out_bus.is_null() || bytes == 0 {
        return -1;
    }
    let Some(owner) = current_driver_name() else { return -1 };
    let Some(p) = pal() else { return -1 };
    let (mut va, mut dma) = (0u64, 0u64);
    if (p.dma_alloc)(bytes, 0, &mut va, &mut dma) != 0 || va == 0 {
        return -1;
    }
    unsafe { *out_bus = dma };
    let mut table = DMA_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((idx, slot)) = table.iter_mut().enumerate().find(|(_, s)| s.is_none()) {
        *slot = Some(MappedDma { owner, va, len: bytes });
        return idx as i32;
    }
    let Ok(idx) = i32::try_from(table.len()) else {
        let _ = (p.dma_free)(va);
        return -1;
    };
    table.push(Some(MappedDma { owner, va, len: bytes }));
    idx
}

extern "C" fn mkd_dma_buf_read(handle: u32, off: usize, dst: *mut u8, len: usize) -> i32 {
    if !allowed(DriverCap::Dma, "dma_buf_read") {
        return -1;
    }
    if len == 0 {
        return 0;
    }
    if dst.is_null() {
        return -1;
    }
    let Some(owner) = current_driver_name() else { return -1 };
    let table = DMA_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(buf)) = table.get(handle as usize) else { return -1 };
    if buf.owner != owner {
        REFUSED_CALLS.fetch_add(1, Ordering::Relaxed);
        return -1;
    }
    let Some(end) = off.checked_add(len) else { return -1 };
    if end > buf.len {
        return -1;
    }
    let Some(src) = buf.va.checked_add(off as u64) else { return -1 };
    unsafe { core::ptr::copy_nonoverlapping(src as *const u8, dst, len) };
    0
}

extern "C" fn mkd_dma_buf_write(handle: u32, off: usize, src: *const u8, len: usize) -> i32 {
    if !allowed(DriverCap::Dma, "dma_buf_write") {
        return -1;
    }
    if len == 0 {
        return 0;
    }
    if src.is_null() {
        return -1;
    }
    let Some(owner) = current_driver_name() else { return -1 };
    let table = DMA_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(buf)) = table.get(handle as usize) else { return -1 };
    if buf.owner != owner {
        REFUSED_CALLS.fetch_add(1, Ordering::Relaxed);
        return -1;
    }
    let Some(end) = off.checked_add(len) else { return -1 };
    if end > buf.len {
        return -1;
    }
    let Some(dst) = buf.va.checked_add(off as u64) else { return -1 };
    unsafe { core::ptr::copy_nonoverlapping(src, dst as *mut u8, len) };
    0
}

extern "C" fn mkd_dma_buf_free(handle: u32) -> i32 {
    if !allowed(DriverCap::Dma, "dma_buf_free") {
        return -1;
    }
    let Some(owner) = current_driver_name() else { return -1 };
    let mut table = DMA_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(slot) = table.get_mut(handle as usize) else { return -1 };
    if !slot.as_ref().is_some_and(|d| d.owner == owner) {
        return -1;
    }
    let Some(buf) = slot.take() else { return -1 };
    pal().map_or(-1, |p| (p.dma_free)(buf.va))
}

// --- Safe capability-scoped USB device handles (`UsbDeviceCap`) ----------------------------------

extern "C" fn mkd_usb_device_desc(handle: u32, out: *mut u8, len: usize) -> i32 {
    if !allowed(DriverCap::Usb, "usb_device_desc") || out.is_null() || len < 12 {
        return -1;
    }
    let Some(owner) = current_driver_name() else { return -1 };
    let table = USB_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(bound)) = table.get(handle as usize) else { return -1 };
    if bound.owner != owner {
        REFUSED_CALLS.fetch_add(1, Ordering::Relaxed);
        return -1;
    }
    let d = bound.dev.device_desc();
    let speed = bound.dev.speed() as u8;
    let mut raw = [0u8; 12];
    raw[0..2].copy_from_slice(&d.usb_bcd.to_le_bytes());
    raw[2..4].copy_from_slice(&d.vendor.to_le_bytes());
    raw[4..6].copy_from_slice(&d.product.to_le_bytes());
    raw[6] = d.class;
    raw[7] = d.max_packet0;
    raw[8] = d.configs;
    raw[9] = speed;
    unsafe { core::ptr::copy_nonoverlapping(raw.as_ptr(), out, 12) };
    12
}

extern "C" fn mkd_usb_config_desc(handle: u32, out: *mut u8, cap: usize) -> i32 {
    if !allowed(DriverCap::Usb, "usb_config_desc") {
        return -1;
    }
    let Some(owner) = current_driver_name() else { return -1 };
    let table = USB_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(bound)) = table.get(handle as usize) else { return -1 };
    if bound.owner != owner {
        REFUSED_CALLS.fetch_add(1, Ordering::Relaxed);
        return -1;
    }
    let cfg = bound.dev.config_desc();
    if cfg.len() > cap || (cap > 0 && out.is_null()) {
        return -2;
    }
    if !cfg.is_empty() {
        unsafe { core::ptr::copy_nonoverlapping(cfg.as_ptr(), out, cfg.len()) };
    }
    i32::try_from(cfg.len()).unwrap_or(-2)
}

extern "C" fn mkd_usb_control(handle: u32, setup_u64: u64, data: *mut u8, len: usize, timeout_ms: u32) -> i32 {
    if !allowed(DriverCap::Usb, "usb_control") {
        return -1;
    }
    if len > 0 && data.is_null() {
        return -1;
    }
    let Some(owner) = current_driver_name() else { return -1 };
    let mut table = USB_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(bound)) = table.get_mut(handle as usize) else { return -1 };
    if bound.owner != owner {
        REFUSED_CALLS.fetch_add(1, Ordering::Relaxed);
        return -1;
    }
    let slice = if len == 0 { &mut [][..] } else { unsafe { std::slice::from_raw_parts_mut(data, len) } };
    match bound.dev.control_transfer(SetupPacket::from_u64(setup_u64), slice, timeout_ms) {
        Ok(n) => i32::try_from(n).unwrap_or(-2),
        Err(e) => usb_err_code(e),
    }
}

extern "C" fn mkd_usb_bulk_in(handle: u32, ep: u8, buf: *mut u8, len: usize, timeout_ms: u32) -> i32 {
    if !allowed(DriverCap::Usb, "usb_bulk_in") {
        return -1;
    }
    if len > 0 && buf.is_null() {
        return -1;
    }
    let Some(owner) = current_driver_name() else { return -1 };
    let mut table = USB_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(bound)) = table.get_mut(handle as usize) else { return -1 };
    if bound.owner != owner {
        REFUSED_CALLS.fetch_add(1, Ordering::Relaxed);
        return -1;
    }
    let slice = if len == 0 { &mut [][..] } else { unsafe { std::slice::from_raw_parts_mut(buf, len) } };
    match bound.dev.bulk_in(ep, slice, timeout_ms) {
        Ok(n) => i32::try_from(n).unwrap_or(-2),
        Err(e) => usb_err_code(e),
    }
}

extern "C" fn mkd_usb_bulk_out(handle: u32, ep: u8, data: *const u8, len: usize, timeout_ms: u32) -> i32 {
    if !allowed(DriverCap::Usb, "usb_bulk_out") {
        return -1;
    }
    if len > 0 && data.is_null() {
        return -1;
    }
    let Some(owner) = current_driver_name() else { return -1 };
    let mut table = USB_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(bound)) = table.get_mut(handle as usize) else { return -1 };
    if bound.owner != owner {
        REFUSED_CALLS.fetch_add(1, Ordering::Relaxed);
        return -1;
    }
    let slice = if len == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(data, len) } };
    match bound.dev.bulk_out(ep, slice, timeout_ms) {
        Ok(n) => i32::try_from(n).unwrap_or(-2),
        Err(e) => usb_err_code(e),
    }
}

extern "C" fn mkd_usb_interrupt_in(handle: u32, ep: u8, buf: *mut u8, len: usize, timeout_ms: u32) -> i32 {
    if !allowed(DriverCap::Usb, "usb_interrupt_in") {
        return -1;
    }
    if len > 0 && buf.is_null() {
        return -1;
    }
    let Some(owner) = current_driver_name() else { return -1 };
    let mut table = USB_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(bound)) = table.get_mut(handle as usize) else { return -1 };
    if bound.owner != owner {
        REFUSED_CALLS.fetch_add(1, Ordering::Relaxed);
        return -1;
    }
    let slice = if len == 0 { &mut [][..] } else { unsafe { std::slice::from_raw_parts_mut(buf, len) } };
    match bound.dev.interrupt_in(ep, slice, timeout_ms) {
        Ok(n) => i32::try_from(n).unwrap_or(-2),
        Err(e) => usb_err_code(e),
    }
}

extern "C" fn mkd_usb_reset_endpoint(handle: u32, ep: u8) -> i32 {
    if !allowed(DriverCap::Usb, "usb_reset_endpoint") {
        return -1;
    }
    let Some(owner) = current_driver_name() else { return -1 };
    let mut table = USB_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(bound)) = table.get_mut(handle as usize) else { return -1 };
    if bound.owner != owner {
        REFUSED_CALLS.fetch_add(1, Ordering::Relaxed);
        return -1;
    }
    match bound.dev.reset_endpoint(ep) {
        Ok(()) => 0,
        Err(e) => usb_err_code(e),
    }
}

extern "C" fn mkd_blk_read(handle: u32, start_lba: u64, dst: *mut u8, len: usize) -> i32 {
    if !allowed(DriverCap::Storage, "blk_read") {
        return -1;
    }
    if len == 0 {
        return 0;
    }
    if dst.is_null() {
        return -22; // -EINVAL
    }
    let bound = {
        let table = BLOCK_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
        table.get(handle as usize).and_then(|s| s.clone())
    };
    let Some(bound) = bound else {
        return -19; // -ENODEV
    };
    if bound.detached.load(Ordering::SeqCst) {
        return -19; // -ENODEV
    }
    let mut guard = bound.dev.lock().unwrap_or_else(|e| e.into_inner());
    let Some(dev) = guard.as_mut() else {
        return -19; // -ENODEV
    };
    let ss = dev.sector_size() as usize;
    if ss == 0 || len % ss != 0 {
        return -22; // -EINVAL
    }
    let n_sectors = (len / ss) as u64;
    if start_lba.checked_add(n_sectors).is_none_or(|end| end > dev.sector_count()) {
        return -22; // -EINVAL
    }
    let slice = unsafe { std::slice::from_raw_parts_mut(dst, len) };
    match dev.read_sectors(start_lba, slice) {
        Ok(()) => 0,
        Err(FsError::DeviceGone) => -19,
        Err(FsError::InvalidArg) => -22,
        Err(_) => -5, // -EIO
    }
}

extern "C" fn mkd_fs_register_kind(fs_kind_tag: u32) -> i32 {
    let _kept = relax_compiler::zone_alloc::kept();
    if !allowed(DriverCap::Storage, "fs_register_kind") {
        return -1;
    }
    let Some(owner) = current_driver_name() else {
        return -1;
    };
    crate::fs_bridge::on_driver_register_kind(fs_kind_tag, &owner)
}

extern "C" fn mkd_fs_unregister_kind(fs_kind_tag: u32) -> i32 {
    if !allowed(DriverCap::Storage, "fs_unregister_kind") {
        return -1;
    }
    crate::fs_bridge::on_driver_unregister_kind(fs_kind_tag)
}

extern "C" fn mkd_report(value: u64) -> u64 {
    LAST_REPORT.store(value, Ordering::SeqCst);
    REPORTS.fetch_add(1, Ordering::SeqCst);
    value
}

/// The reports so far and the last value reported.
pub fn last_report() -> (u64, u64) {
    (REPORTS.load(Ordering::SeqCst), LAST_REPORT.load(Ordering::SeqCst))
}

fn host_symbols() -> [(&'static str, usize); 27] {
    [
        ("mkd_log", mkd_log as *const () as usize),
        ("mkd_monotonic_ns", mkd_monotonic_ns as *const () as usize),
        ("mkd_pci_count", mkd_pci_count as *const () as usize),
        ("mkd_pci_ident", mkd_pci_ident as *const () as usize),
        ("mkd_pci_config_read32", mkd_pci_config_read32 as *const () as usize),
        ("mkd_pci_map_bar", mkd_pci_map_bar as *const () as usize),
        ("mkd_dma_alloc", mkd_dma_alloc as *const () as usize),
        ("mkd_dma_free", mkd_dma_free as *const () as usize),
        ("mkd_bar_open", mkd_bar_open as *const () as usize),
        ("mkd_bar_read", mkd_bar_read as *const () as usize),
        ("mkd_bar_write", mkd_bar_write as *const () as usize),
        ("mkd_bar_close", mkd_bar_close as *const () as usize),
        ("mkd_dma_buf_alloc", mkd_dma_buf_alloc as *const () as usize),
        ("mkd_dma_buf_read", mkd_dma_buf_read as *const () as usize),
        ("mkd_dma_buf_write", mkd_dma_buf_write as *const () as usize),
        ("mkd_dma_buf_free", mkd_dma_buf_free as *const () as usize),
        ("mkd_usb_device_desc", mkd_usb_device_desc as *const () as usize),
        ("mkd_usb_config_desc", mkd_usb_config_desc as *const () as usize),
        ("mkd_usb_control", mkd_usb_control as *const () as usize),
        ("mkd_usb_bulk_in", mkd_usb_bulk_in as *const () as usize),
        ("mkd_usb_bulk_out", mkd_usb_bulk_out as *const () as usize),
        ("mkd_usb_interrupt_in", mkd_usb_interrupt_in as *const () as usize),
        ("mkd_usb_reset_endpoint", mkd_usb_reset_endpoint as *const () as usize),
        ("mkd_blk_read", mkd_blk_read as *const () as usize),
        ("mkd_fs_register_kind", mkd_fs_register_kind as *const () as usize),
        ("mkd_fs_unregister_kind", mkd_fs_unregister_kind as *const () as usize),
        ("mkd_report", mkd_report as *const () as usize),
    ]
}

/// Makes the driver functions reachable: the table they call and their names for the
/// compiler's foreign-function lookup. Before the first driver is compiled.
pub fn init(table: &'static KernelPalTable) -> Result<(), String> {
    PAL.store(table as *const KernelPalTable as *mut KernelPalTable, Ordering::Release);
    for (name, addr) in host_symbols() {
        if !shim::register_host_symbol(name, addr) {
            return Err(format!("no place left to register the driver function {name}"));
        }
    }
    Ok(())
}
