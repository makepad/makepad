//! The omnibox's 3D pill and the ⋮ menu's 3D entry, following the active tab: hidden until the
//! page asks for WebGL or WebGPU, then "3D off" (press to allow the site and reload) or "3D on"
//! (press to turn it off for the site; its live contexts end at once).
#![forbid(unsafe_code)]

use crate::gpu_permissions::Tab3d;
use makepad_widgets::*;

pub fn sync(cx: &mut Cx, ui: &WidgetRef, state: Option<&Tab3d>) {
    let chip = ui.button(cx, ids!(gpu_3d_chip));
    let item = ui.button(cx, ids!(menu_toggle_3d));
    let shown = state.and_then(|state| state.pill().map(|pill| (pill, state.menu_text())));
    if let Some((pill, menu)) = &shown {
        if chip.text() != *pill { chip.set_text(cx, pill); }
        if item.text() != *menu { item.set_text(cx, menu); }
    }
    let toggles = shown.is_some() && state.is_some_and(Tab3d::can_toggle);
    if chip.visible() != shown.is_some() || item.visible() != toggles {
        chip.set_visible(cx, shown.is_some());
        item.set_visible(cx, toggles);
        ui.view(cx, ids!(omnibox_frame)).redraw(cx);
    }
}

/// The pill or the menu entry was pressed.
pub fn toggled(cx: &mut Cx, ui: &WidgetRef, actions: &Actions) -> bool {
    ui.button(cx, ids!(gpu_3d_chip)).clicked(actions) || ui.button(cx, ids!(menu_toggle_3d)).clicked(actions)
}
