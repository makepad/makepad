//! The Display dropdown's "Built-in screen  [On | Off]" row, on a board whose display service
//! offers the setting. The service keeps it (`rk3399_display::port`): the row shows what the
//! service says and changes it there, as the scope's own settings do.
use super::super::ui::HAlign;
use super::*;
use rk3399_display::multi_head::PanelPower;
use rk3399_display::port::{DisplayPort, DisplayState};

const ROW_H: f64 = 28.0;
const SEP_H: f64 = 9.0;

/// The board's display service; none on other machines.
fn port() -> Option<DisplayPort> {
    #[cfg(makepad_os)]
    {
        extern "C" {
            fn dlsym(handle: *mut std::ffi::c_void, name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
        }
        let name = std::ffi::CString::new(rk3399_display::port::SYMBOL).ok()?;
        // SAFETY: dlsym takes any handle on MakepadOS and a C string.
        let entry = unsafe { dlsym(std::ptr::null_mut(), name.as_ptr()) };
        if entry.is_null() { return None; }
        // SAFETY: this name is registered only for a function of this type (relax_host's dho900_bridge).
        DisplayPort::new(unsafe { std::mem::transmute::<*mut std::ffi::c_void, rk3399_display::port::DisplayCall>(entry) })
    }
    #[cfg(not(makepad_os))]
    { None }
}

/// What the row says beside its buttons: why the screen is lit although it is set to be off.
fn note(state: DisplayState) -> &'static str {
    match (state.panel, state.panel_dark) {
        (PanelPower::Off, true) => "Tap it to switch it on",
        (PanelPower::Off, false) => "On until HDMI shows a picture",
        (PanelPower::On, _) => "",
    }
}

impl ShellPanel {
    pub(super) fn built_in_height(&self) -> f64 {
        if port().is_some_and(|p| p.state().is_some()) { ROW_H + SEP_H } else { 0.0 }
    }

    pub(super) fn draw_built_in(&mut self, cx: &mut Cx2d, rest: Rect) -> Rect {
        let Some(state) = port().and_then(|p| p.state()) else { return rest };
        let tok = self.tokens;
        let dim = darker(tok.popups.text, 1.4);
        let (row, rest) = cut_top(rest, ROW_H);
        let caption_w = 104.0;
        let button_w = 44.0;
        self.d.label(cx, rect(row.pos.x, row.pos.y, caption_w, row.size.y), false, tok.font.body_small, dim, HAlign::Left, "Built-in screen");
        let button = |i: f64| rect(row.pos.x + caption_w + i * button_w, row.pos.y + 2.0, button_w, row.size.y - 4.0);
        let on = state.panel == PanelPower::On;
        self.small_button(cx, button(0.0), (!on).then_some(Hit::BuiltInScreen(true)), on, None, "On");
        self.small_button(cx, button(1.0), on.then_some(Hit::BuiltInScreen(false)), !on, None, "Off");
        let x = row.pos.x + caption_w + 2.0 * button_w + 10.0;
        self.d.label_elided(cx, rect(x, row.pos.y, (row.pos.x + row.size.x - x).max(0.0), row.size.y), false, tok.font.caption, dim, HAlign::Left, note(state));
        let (sep, rest) = cut_top(rest, SEP_H);
        self.d.separator(cx, sep, tok.popups.text, 0.12);
        rest
    }

    pub(super) fn built_in_pressed(&mut self, on: bool) {
        if let Some(port) = port() { port.set_panel(if on { PanelPower::On } else { PanelPower::Off }); }
    }
}
