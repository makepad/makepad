//! Wi-Fi of the resident image: finds an RTL8822BU adapter, starts it with the user's own files
//! from `/firmware/rtw88/` and keeps a station on it (`usb.rtl8822bu`). `host_net` carries the
//! frames, and an app sees and steers it through the `__mkp_wifi_*` host symbols, none of which
//! waits for the radio.

#[path = "wifi_host/manager.rs"]
mod manager;
#[path = "wifi_host/port.rs"]
pub mod port;
#[path = "wifi_host/profiles.rs"]
mod profiles;
#[path = "wifi_host/station.rs"]
mod station;
#[path = "wifi_host/status.rs"]
mod status;
#[cfg(test)]
#[path = "wifi_host/tests.rs"]
mod tests;

pub use manager::UsbHost;
use makepad_os_dwc3_gadget::port::{self as gadget, FrontDeviceInfo, Protection};
use profiles::Passphrase;
use station::Request;

const EAGAIN: i32 = 11;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
const ENOSPC: i32 = 28;

/// Checks a connection request. An empty passphrase asks for the saved one or an open network.
fn connect_request(ssid: &[u8], passphrase: &[u8], save: bool) -> Result<Request, i32> {
    if !(1..=32).contains(&ssid.len()) { return Err(-EINVAL); }
    let passphrase = match passphrase {
        [] => None,
        text => Some(Passphrase::new(text).ok_or(-EINVAL)?),
    };
    Ok(Request::Connect { ssid: ssid.to_vec(), passphrase, save })
}

/// Copies `text` and returns its length.
///
/// # Safety
/// `out` is valid for `cap` bytes.
unsafe fn answer(text: &str, out: *mut u8, cap: usize) -> isize {
    if out.is_null() { return -EINVAL as isize; }
    if text.len() > cap { return -ENOSPC as isize; }
    // SAFETY: the caller's contract, and the length was checked.
    unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), out, text.len()) };
    text.len() as isize
}

/// Marks the Wi-Fi adapters `protected` names in the device port's list of front devices.
fn mark_front_list(list: &mut [u8], protected: impl Fn(&FrontDeviceInfo) -> bool) {
    for record in list.as_chunks_mut::<{ FrontDeviceInfo::BYTES }>().0 {
        let Some(mut info) = FrontDeviceInfo::parse(record) else { continue };
        if info.protected == Protection::None && protected(&info) {
            info.protected = Protection::Wifi;
            *record = info.bytes();
        }
    }
}

/// Why the device port may not have `dev_id` of a marked list: 0, or a negative errno.
fn attach_refusal(list: &[u8], dev_id: u32) -> i64 {
    let mut devices = list.as_chunks::<{ FrontDeviceInfo::BYTES }>().0.iter().filter_map(FrontDeviceInfo::parse);
    match devices.find(|d| d.dev_id == dev_id) {
        None => gadget::ENODEV,
        Some(d) if d.protected != Protection::None => gadget::EBUSY,
        Some(_) => 0,
    }
}

/// One operation of the device port, `call`, with the system's Wi-Fi adapter out of its reach.
fn guard(wifi: impl Fn(&FrontDeviceInfo) -> bool, op: u32, arg: u32, data: &mut [u8], call: impl Fn(u32, u32, &mut [u8]) -> i64) -> i64 {
    match op {
        // Protection is the system's to give and take.
        gadget::OP_PROTECT_DEV => gadget::EPERM,
        gadget::OP_FRONT_LIST => {
            let n = call(op, arg, data);
            if let Some(list) = usize::try_from(n).ok().and_then(|n| data.get_mut(..n)) {
                mark_front_list(list, wifi);
            }
            n
        }
        gadget::OP_PASSTHROUGH_ATTACH => {
            let mut list = vec![0; gadget::CALL_MAX];
            let n = call(gadget::OP_FRONT_LIST, 0, &mut list);
            let Ok(n) = usize::try_from(n) else { return n };
            let list = &mut list[..n];
            mark_front_list(list, wifi);
            match attach_refusal(list, arg) {
                0 => call(op, arg, data),
                refused => refused,
            }
        }
        _ => call(op, arg, data),
    }
}

#[cfg(not(test))]
pub use resident::{guard_front_devices, is_wifi_protected, start};

#[cfg(not(test))]
mod resident {
    use super::manager::{Host, Manager, System, UsbHost};
    use super::{answer, connect_request, port, station::Request, EINVAL, ENODEV};
    use crate::host_net::uplinks;
    use crate::{std_shim as shim, KernelPalTable};
    use makepad_os_core::abi::{CORE_PREF_ANY, SCHED_CLASS_INTERACTIVE};
    use makepad_os_core::drv::Clock;
    use std::sync::OnceLock;
    use std::time::Duration;

    const EPERM: i32 = 1;

    static HOST: OnceLock<Host> = OnceLock::new();

    struct PalSystem(&'static KernelPalTable);

    impl System for PalSystem {
        fn read(&self, path: &str) -> Option<Vec<u8>> {
            let mut out = vec![0; 4096];
            loop {
                let n = usize::try_from((self.0.store_get)(path.as_ptr(), path.len(), out.as_mut_ptr(), out.len())).ok()?;
                if n <= out.len() {
                    out.truncate(n);
                    return Some(out);
                }
                out.resize(n, 0);
            }
        }
        fn write(&self, path: &str, bytes: &[u8]) -> Result<(), i32> {
            match (self.0.store_put)(path.as_ptr(), path.len(), bytes.as_ptr(), bytes.len()) {
                0 => Ok(()),
                rc => Err(rc),
            }
        }
        fn sleep(&self, ms: u64) {
            std::thread::park_timeout(Duration::from_millis(ms));
        }
    }

    pub struct PalClock(&'static KernelPalTable);

    impl Clock for PalClock {
        fn now_ns(&self) -> u64 {
            (self.0.monotonic_ns)()
        }
        fn wait(&self, ns: u64) {
            std::thread::sleep(Duration::from_nanos(ns));
        }
    }

    /// Registers the host symbols and starts the one thread that owns the radio.
    pub fn start(pal: &'static KernelPalTable, usb: impl UsbHost + Send + 'static) {
        let _ = HOST.set(Host::new());
        let Some(host) = HOST.get() else { return };
        for (name, addr) in [
            ("__mkp_wifi_status", __mkp_wifi_status as *const () as usize),
            ("__mkp_wifi_scan", __mkp_wifi_scan as *const () as usize),
            ("__mkp_wifi_connect", __mkp_wifi_connect as *const () as usize),
            ("__mkp_wifi_disconnect", __mkp_wifi_disconnect as *const () as usize),
            ("__mkp_wifi_forget", __mkp_wifi_forget as *const () as usize),
        ] {
            if !shim::register_host_symbol(name, addr) { eprintln!("[wifi] no place left to register {name}"); }
        }
        let random = move |out: &mut [u8; 32]| {
            // Zero is no nonce: the supplicant refuses it and tries again on the next frame.
            if (pal.getrandom)(out.as_mut_ptr(), out.len()) != out.len() { out.fill(0); }
        };
        let spawned = std::thread::Builder::new().name("wifi".into()).spawn(move || {
            // The chip's receive FIFO holds 24 KiB: a late read loses frames.
            (pal.thread_set_sched)(SCHED_CLASS_INTERACTIVE, CORE_PREF_ANY);
            let Some(manager) = Manager::new(host, port::port(), usb, PalSystem(pal), move || PalClock(pal), Box::new(random)) else { return };
            manager.run();
        });
        if let Err(e) = spawned { println!("[wifi] cannot start: {e}"); }
    }

    /// Whether the system's Wi-Fi needs this device: the adapter it runs on, or any it could
    /// run on while it has none.
    pub fn is_wifi_protected(dev_id: u32, vendor: u16, product: u16) -> bool {
        HOST.get().map_or_else(|| usb_wifi_rtl8822bu::supports(vendor, product), |host| host.needs(dev_id, vendor, product))
    }

    /// One operation of the device port, `call`, with that adapter out of its reach.
    pub fn guard_front_devices(op: u32, arg: u32, data: &mut [u8], call: impl Fn(u32, u32, &mut [u8]) -> i64) -> i64 {
        super::guard(|d| is_wifi_protected(d.dev_id, d.vendor, d.product), op, arg, data, call)
    }

    /// A lease's program, or a run of the app that a newer one replaced.
    fn barred() -> bool { crate::retired_apps::is_retired() || shim::set_domain_fs_cap::bound() }

    fn post(request: Request) -> i32 {
        HOST.get().map_or(-ENODEV, |host| host.post(request))
    }

    /// # Safety
    /// `data` is valid for `len` bytes.
    unsafe fn bytes<'a>(data: *const u8, len: usize) -> Option<&'a [u8]> {
        match (len, data.is_null()) {
            (0, _) => Some(&[]),
            (_, true) => None,
            // SAFETY: the caller's contract.
            _ => Some(unsafe { std::slice::from_raw_parts(data, len) }),
        }
    }

    /// Writes the state of Wi-Fi as one JSON object in UTF-8 (`Status::json`) and returns its
    /// length, or a negative errno: `ENOSPC` when it is longer than `cap`, `EPERM` for a lease.
    ///
    /// # Safety
    /// `out` is valid for `cap` bytes.
    #[no_mangle]
    pub unsafe extern "C" fn __mkp_wifi_status(out: *mut u8, cap: usize) -> isize {
        let _kept = relax_compiler::zone_alloc::kept();
        if barred() { return -EPERM as isize; }
        let Some(host) = HOST.get() else { return -ENODEV as isize };
        let links = uplinks();
        // SAFETY: the caller's contract.
        unsafe { answer(&host.status().json(links.ethernet, links.wifi), out, cap) }
    }

    /// Asks for a scan. 0, or a negative errno: `ENODEV` without a working radio, `EAGAIN` with
    /// too many requests waiting, `EPERM` for a lease. The status shows the outcome.
    #[no_mangle]
    pub extern "C" fn __mkp_wifi_scan() -> i32 {
        let _kept = relax_compiler::zone_alloc::kept();
        if barred() { -EPERM } else { post(Request::Scan) }
    }

    /// Asks for a connection. `ssid` has 1 to 32 bytes, a passphrase 8 to 63; none at all uses
    /// the saved one, or is for an open network. A nonzero `save` keeps the network once it
    /// connected. Errors as [`__mkp_wifi_scan`], and `EINVAL` for other lengths.
    ///
    /// # Safety
    /// `ssid` and `pass` are valid for their lengths.
    #[no_mangle]
    pub unsafe extern "C" fn __mkp_wifi_connect(ssid: *const u8, ssid_len: usize, pass: *const u8, pass_len: usize, save: u8) -> i32 {
        let _kept = relax_compiler::zone_alloc::kept();
        if barred() { return -EPERM; }
        // SAFETY: the caller's contract.
        let (Some(ssid), Some(pass)) = (unsafe { (bytes(ssid, ssid_len), bytes(pass, pass_len)) }) else { return -EINVAL };
        match connect_request(ssid, pass, save != 0) {
            Ok(request) => post(request),
            Err(e) => e,
        }
    }

    /// Ends the connection. No saved network connects by itself until the next request.
    #[no_mangle]
    pub extern "C" fn __mkp_wifi_disconnect() -> i32 {
        let _kept = relax_compiler::zone_alloc::kept();
        if barred() { -EPERM } else { post(Request::Disconnect) }
    }

    /// Drops a saved network, and its connection. Works without an adapter too.
    ///
    /// # Safety
    /// `ssid` is valid for `ssid_len` bytes.
    #[no_mangle]
    pub unsafe extern "C" fn __mkp_wifi_forget(ssid: *const u8, ssid_len: usize) -> i32 {
        let _kept = relax_compiler::zone_alloc::kept();
        if barred() { return -EPERM; }
        // SAFETY: the caller's contract.
        let Some(ssid) = (unsafe { bytes(ssid, ssid_len) }).filter(|s| (1..=32).contains(&s.len())) else { return -EINVAL };
        post(Request::Forget(ssid.to_vec()))
    }
}
