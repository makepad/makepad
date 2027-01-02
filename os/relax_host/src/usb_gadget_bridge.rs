//! The rear USB port as a device, for programs the resident image compiles.
//!
//! One C function carries every operation of `makepad_os_dwc3_gadget::port`. It travels in
//! the PAL's existing USB transfer slot under its own kind, so the table keeps its layout
//! and a kernel without the port answers an error. The Wi-Fi adapter the system uses is no
//! device it forwards (`wifi_host::guard_front_devices`).

use makepad_os_core::abi::{KernelPalTable, UsbXferReq, USB_DEV_GADGET, USB_XFER_GADGET};
use makepad_os_dwc3_gadget::port::CALL_MAX;
use makepad_os_relax_host::wifi_host::guard_front_devices;
use makepad_os_std_shim as shim;
use std::sync::OnceLock;

const EPERM: i32 = -1;
const EFAULT: i32 = -14;
const ENODEV: i32 = -19;
const EINVAL: i32 = -22;

type Xfer = extern "C" fn(u32, *mut UsbXferReq) -> i32;
static XFER: OnceLock<Xfer> = OnceLock::new();

/// After `usb_bridge::init`, whose raw transfer entry this narrows.
pub(super) fn init(pal: &'static KernelPalTable) {
    let _ = XFER.set(pal.usb_device_xfer);
    for (name, addr) in [
        ("mkp_usb_gadget_call", mkp_usb_gadget_call as *const () as usize),
        ("mkp_usb_device_xfer", device_xfer as *const () as usize),
    ] {
        if !shim::register_host_symbol(name, addr) {
            eprintln!("[usb-dev] no place left to register {name}");
        }
    }
}

/// The port belongs to the resident app. A devhub lease's program must not become a
/// keyboard on whatever computer is plugged in.
fn leased() -> bool {
    shim::set_domain_fs_cap::bound()
}

/// Answers a count, or a negative errno.
extern "C" fn mkp_usb_gadget_call(op: u32, arg: u32, data: *mut u8, len: usize) -> i64 {
    if leased() {
        return EPERM.into();
    }
    if len > CALL_MAX {
        return EINVAL.into();
    }
    let data = if len == 0 {
        &mut []
    } else if data.is_null() {
        return EFAULT.into();
    } else {
        // SAFETY: the caller lends `len` bytes for the length of the call.
        unsafe { std::slice::from_raw_parts_mut(data, len) }
    };
    guard_front_devices(op, arg, data, call)
}

fn call(op: u32, arg: u32, data: &mut [u8]) -> i64 {
    let Some(xfer) = XFER.get() else { return ENODEV.into() };
    let mut setup = [0; 8];
    setup[..4].copy_from_slice(&op.to_le_bytes());
    setup[4..].copy_from_slice(&arg.to_le_bytes());
    let mut req = UsbXferReq { kind: USB_XFER_GADGET, setup, data: data.as_mut_ptr() as u64, len: data.len() as u32, ..Default::default() };
    match xfer(USB_DEV_GADGET, &mut req) {
        0 => req.actual.into(),
        error => error.into(),
    }
}

/// `mkp_usb_device_xfer` for devices on the host ports only: the gadget has its own entry.
extern "C" fn device_xfer(dev_id: u32, req: *mut UsbXferReq) -> i32 {
    if req.is_null() || !req.is_aligned() {
        return EFAULT;
    }
    let Some(xfer) = XFER.get() else { return ENODEV };
    // SAFETY: the caller passes its own request record. The copy is what the kernel gets, so
    // the kind checked here is the kind it acts on.
    let mut own = unsafe { req.read() };
    if own.kind == USB_XFER_GADGET {
        return EPERM;
    }
    let result = xfer(dev_id, &mut own);
    // SAFETY: as above.
    unsafe { req.write(own) };
    result
}
