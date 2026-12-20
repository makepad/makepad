//! System Settings as a library: one root widget over the window manager's
//! settings protocol, and the module the window manager seats in-process.

#![forbid(unsafe_code)]

pub use makepad_widgets;

pub mod app;
pub mod module;
pub mod panes;
pub mod wire;

pub use app::SettingsView;
pub use module::{SettingsModule, SETTINGS_MODULE};

use makepad_widgets::*;

/// Registers this crate's widgets. The host (or the standalone binary)
/// registers the common ones first.
pub fn script_mod(vm: &mut ScriptVm) {
    panes::script_mod(vm);
    panes::menubar::script_mod(vm);
    panes::printers::script_mod(vm);
    panes::desktop_dock::script_mod(vm);
    panes::wallpaper::script_mod(vm);
    panes::hardware::script_mod(vm);
    app::script_mod(vm);
}

#[cfg(test)]
mod tests;
