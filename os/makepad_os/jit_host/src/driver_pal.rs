//! The functions a trusted source driver reaches: the device primitives of the kernel's table
//! (PCI identity and configuration space, BARs, coherent DMA, interrupts), a clock and the
//! console, and an entry's report. They are registered with the C library layer by name, so a
//! driver crate compiled on the device calls them as `extern "C"` functions
//! (`makepados_driver_api` wraps them).
//!
//! Every call is checked against the capabilities of the driver that is running on the calling
//! thread (`DriverScope`): a driver whose manifest does not ask for `pci` gets no PCI device, one
//! without `dma` no DMA memory. A refused call answers -1 and is counted and logged.

use makepad_os_core::abi::KernelPalTable;
use makepad_os_core::driver::DriverCap;
use makepad_os_core::pci::PciDeviceDesc;
use makepad_os_std_shim as shim;
use std::cell::RefCell;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

static PAL: AtomicPtr<KernelPalTable> = AtomicPtr::new(std::ptr::null_mut());
/// The value the last entry reported (`mkd_report`).
static LAST_REPORT: AtomicU64 = AtomicU64::new(0);
static REPORTS: AtomicU64 = AtomicU64::new(0);
/// Calls a driver made without the capability they need.
pub static REFUSED_CALLS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// The driver running on this thread: its name and capabilities.
    static CURRENT: RefCell<Option<(String, Vec<DriverCap>)>> = const { RefCell::new(None) };
}

fn pal() -> Option<&'static KernelPalTable> {
    let p = PAL.load(Ordering::Acquire);
    (!p.is_null()).then(|| unsafe { &*p })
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

extern "C" fn mkd_report(value: u64) -> u64 {
    LAST_REPORT.store(value, Ordering::SeqCst);
    REPORTS.fetch_add(1, Ordering::SeqCst);
    value
}

/// The reports so far and the last value reported.
pub fn last_report() -> (u64, u64) {
    (REPORTS.load(Ordering::SeqCst), LAST_REPORT.load(Ordering::SeqCst))
}

fn host_symbols() -> [(&'static str, usize); 9] {
    [
        ("mkd_log", mkd_log as *const () as usize),
        ("mkd_monotonic_ns", mkd_monotonic_ns as *const () as usize),
        ("mkd_pci_count", mkd_pci_count as *const () as usize),
        ("mkd_pci_ident", mkd_pci_ident as *const () as usize),
        ("mkd_pci_config_read32", mkd_pci_config_read32 as *const () as usize),
        ("mkd_pci_map_bar", mkd_pci_map_bar as *const () as usize),
        ("mkd_dma_alloc", mkd_dma_alloc as *const () as usize),
        ("mkd_dma_free", mkd_dma_free as *const () as usize),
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
