//! The scope's display settings as every app of this image sees them (`rk3399_display::port`):
//! what HDMI shows and whether the built-in screen is on. The kernel holds them; `dho900-hdmi`
//! carries the changes and keeps the accepted ones for the next start.
use super::*;
use crate::hal_mali::HdmiShared;
use rk3399_display::multi_head::{HdmiAsk, PanelPower};
use rk3399_display::port::{DisplayLink, DisplaySettings, OP_SET_OUTPUT, OP_SET_PANEL};

static SETTINGS: DisplaySettings = DisplaySettings::new();

/// The exchange's sink: the settings' changes and `hal_mali`'s mode requests.
pub(super) fn link() -> DisplayLink<'static, HdmiShared, fn(HdmiAsk)> {
    DisplayLink { settings: &SETTINGS, sink: &HDMI_LINK, save }
}

/// A `port::DisplayCall`. An app with no say over the scope may look, not change.
pub(super) extern "C" fn mkp_dho900_display(op: u32, arg: u32) -> i64 {
    let changes = matches!(op, OP_SET_OUTPUT | OP_SET_PANEL);
    if changes && barred() { return -EPERM as i64; }
    let answer = SETTINGS.call(op, arg);
    if changes && answer == 0 { wake_link(); }
    answer
}

/// Switches the built-in screen on: someone touched it while it was dark.
pub fn light_panel() {
    if SETTINGS.state().is_some_and(|s| s.panel == PanelPower::On) { return; }
    SETTINGS.call(OP_SET_PANEL, 0);
    wake_link();
}

fn wake_link() {
    let Some(&(pal, _)) = HDMI_DISPLAY.get() else { return };
    HDMI_LINK.wake.fetch_add(1, Ordering::Release);
    (pal.futex_wake)(HDMI_LINK.wake.as_ptr(), 1);
}

/// Keeps an accepted change where the kernel reads it at the next start.
fn save(ask: HdmiAsk) {
    let (path, value) = match ask {
        HdmiAsk::Output(mode) => ("/cache/dho900_hdmi_mode", mode.as_str()),
        HdmiAsk::Panel(power) => ("/cache/dho900_panel", power.as_str()),
        HdmiAsk::Hello | HdmiAsk::Mode(_) => return,
    };
    match std::fs::write(path, value) {
        Ok(()) => println!("[dho900-hdmi] {path}: {value}"),
        Err(e) => println!("[dho900-hdmi] {value} holds until the next start; {path}: {e}"),
    }
}
