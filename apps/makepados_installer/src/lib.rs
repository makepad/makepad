//! MakepadOS Installer: the native installer and USB-C companion for
//! MakepadOS on Apple Silicon Macs. The disk, staging and USB logic is
//! `makepad-os-apple-installer`; this crate is its UI and two workers.
pub use makepad_widgets;

pub mod apfs_bar;
pub mod app_view;
pub mod panels;
pub mod qr_view;
pub mod usb_worker;
pub mod worker;

/// Registers the app's widgets and panel templates, in dependency order.
pub fn script_mod(vm: &mut makepad_widgets::ScriptVm) {
    apfs_bar::script_mod(vm);
    qr_view::script_mod(vm);
    panels::script_mod(vm);
}
