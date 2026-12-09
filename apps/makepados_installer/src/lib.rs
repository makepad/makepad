//! MakepadOS Installer: the native installer for every MakepadOS target,
//! chosen at the top of the window. Apple Silicon Macs: the installer and
//! USB-C companion, whose disk, staging and USB logic is
//! `makepad-os-apple-installer`. Rigol DHO800/DHO900: signed `.mkp-dho900`
//! packages, verified in-process and installed through `dho900-img`.
//! x86-64 / NVIDIA PCs: the UEFI disk-image path. This crate is the UI and
//! its workers.
pub use makepad_widgets;

pub mod apfs_bar;
pub mod app_view;
pub mod panels;
pub mod qr_view;
pub mod rigol_panels;
pub mod rigol_view;
pub mod rigol_worker;
pub mod target;
pub mod usb_worker;
pub mod worker;

/// Registers the app's widgets and panel templates, in dependency order.
pub fn script_mod(vm: &mut makepad_widgets::ScriptVm) {
    apfs_bar::script_mod(vm);
    qr_view::script_mod(vm);
    rigol_panels::script_mod(vm);
    panels::script_mod(vm);
}
