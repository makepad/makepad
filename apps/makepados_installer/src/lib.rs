//! MakepadOS Installer: the native installer for every MakepadOS target,
//! chosen at the top of the window. Apple Silicon Macs: the installer and
//! USB-C companion, whose disk, staging and USB logic is
//! `makepad-os-apple-installer`. Rigol DHO800/DHO900: signed `.mkp-dho900`
//! packages, verified in-process and installed through `dho900-img`.
//! x86-64 PCs (AMD, Intel and NVIDIA GPUs; standard UEFI): a bootable USB
//! stick built in-process (`x86_esp_image`, `usb_stick`) and an in-place dual
//! boot beside Windows or Linux (`pc_dualboot`, with partitions of its own from
//! `pc_partitions` and a headless command line, `pc_cli`). Raspberry Pi 5: SD media and
//! one-shot SSH kits built with `rpi5_img` on the same device worker.
pub use makepad_widgets;

pub mod apfs_bar;
pub mod app_view;
pub mod owner_prompt;
pub mod panels;
pub mod pc_cli;
pub mod pc_dualboot;
pub mod pc_partitions;
pub mod pc_store_seed;
pub mod pc_switch;
pub mod qr_view;
pub mod rigol_panels;
pub mod rigol_view;
pub mod rigol_worker;
mod rpi5_view;
pub mod rpi5_worker;
pub mod startup_view;
pub mod target;
pub mod uefi_boot;
pub mod usb_stick;
pub mod usb_worker;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod vm_image;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod vm_view;
pub mod worker;
pub mod x86_esp_image;

/// Registers the app's widgets and panel templates, in dependency order.
pub fn script_mod(vm: &mut makepad_widgets::ScriptVm) {
    apfs_bar::script_mod(vm);
    qr_view::script_mod(vm);
    rigol_panels::script_mod(vm);
    panels::script_mod(vm);
}
