//! The browser's keyboard shortcuts. The command key is Cmd or Ctrl on every platform:
//! new tab (T, N), close tab (W), location bar (L), reload (R), back and forward ([ ]),
//! tab N (1-8, 9 the last), zoom (+ / - / 0), find (F), bookmark (D), print to PDF (P), Settings (,),
//! and the console (F12, or with Alt+J), inspect elements (Cmd/Ctrl+Alt+I). Ctrl+Tab and Ctrl+Shift+Tab, Cmd/Ctrl+Shift+[ ] cycle tabs.
//! None of them reaches the page.
#![forbid(unsafe_code)]

use crate::zoom::ZoomStep;
use makepad_widgets::*;

/// Cmd on macOS, Ctrl elsewhere; either works everywhere.
pub fn command_key(modifiers: &KeyModifiers) -> bool {
    modifiers.logo || modifiers.control
}

/// The zoom a key asks for, with the command key held.
pub fn zoom_key(key: KeyCode) -> Option<ZoomStep> {
    match key {
        KeyCode::Equals | KeyCode::NumpadAdd | KeyCode::NumpadEquals => Some(ZoomStep::In),
        KeyCode::Minus | KeyCode::NumpadSubtract => Some(ZoomStep::Out),
        KeyCode::Key0 | KeyCode::Numpad0 => Some(ZoomStep::Reset),
        _ => None,
    }
}

/// Cmd/Ctrl+, opens or closes Settings (with Shift or Alt it stays the page's).
fn settings_shortcut(ke: &KeyEvent) -> bool {
    ke.key_code == KeyCode::Comma && command_key(&ke.modifiers) && !ke.modifiers.alt && !ke.modifiers.shift
}

fn profile_shortcut(ke: &KeyEvent) -> Option<&'static str> {
    if !command_key(&ke.modifiers) || ke.modifiers.alt { return None }
    match (ke.key_code, ke.modifiers.shift) {
        (KeyCode::KeyY, false) => Some(crate::history_store::HISTORY),
        (KeyCode::KeyJ, true) => Some(crate::history_store::DOWNLOADS),
        _ => None,
    }
}

pub fn devtools_shortcut(ke: &KeyEvent) -> bool {
    (ke.key_code == KeyCode::KeyC && command_key(&ke.modifiers) && ke.modifiers.shift && !ke.modifiers.alt)
        || ke.key_code == KeyCode::F12 || (command_key(&ke.modifiers) && ke.modifiers.alt && matches!(ke.key_code, KeyCode::KeyI | KeyCode::KeyJ))
}

/// The shortcuts the browser chrome owns (never forwarded to the page).
pub fn is_app_shortcut(key_event: &KeyEvent) -> bool {
    if profile_shortcut(key_event).is_some() || devtools_shortcut(key_event) || settings_shortcut(key_event)
        || (key_event.modifiers.control && key_event.key_code == KeyCode::Tab) {
        return true;
    }
    command_key(&key_event.modifiers)
        && (zoom_key(key_event.key_code).is_some()
            || matches!(
                key_event.key_code,
                KeyCode::KeyT | KeyCode::KeyW | KeyCode::KeyL | KeyCode::KeyR | KeyCode::KeyN | KeyCode::KeyF | KeyCode::KeyD
                    | KeyCode::KeyP
                    | KeyCode::LBracket | KeyCode::RBracket
                    | KeyCode::Key1 | KeyCode::Key2 | KeyCode::Key3 | KeyCode::Key4 | KeyCode::Key5
                    | KeyCode::Key6 | KeyCode::Key7 | KeyCode::Key8 | KeyCode::Key9
            ))
}

impl crate::App {
    pub(crate) fn handle_shortcut(&mut self, cx: &mut Cx, ke: &KeyEvent) -> bool {
        if self.devtools_open && self.devtools_tab == crate::devtools::DevToolsTab::Console
            && self.ui.widget(cx, ids!(console_pane)).borrow_mut::<crate::console::ConsolePane>()
                .is_some_and(|mut pane| pane.history_key(cx,ke)) { return true }
        if let Some(url) = profile_shortcut(ke) {
            self.new_tab(cx, Some(url.into()));
            return true;
        }
        if settings_shortcut(ke) {
            let open = !self.settings_open(cx);
            self.set_settings_open(cx, open);
            return true;
        }
        if devtools_shortcut(ke) {
            if self.with_webview(cx, |_, w| w.native.is_some()) == Some(true) {
                use crate::devtools::DevToolsTab;
                match ke.key_code {
                    KeyCode::KeyC => self.toggle_picker(cx),
                    KeyCode::KeyI => self.set_devtools(cx, Some(DevToolsTab::Elements)),
                    KeyCode::KeyJ => self.toggle_console(cx),
                    _ => self.toggle_devtools(cx),
                }
            }
            return true;
        }
        // Ctrl+Tab / Ctrl+Shift+Tab cycle tabs (Chrome), as do Cmd/Ctrl+Shift+] / [.
        if ke.modifiers.control && ke.key_code == KeyCode::Tab {
            let delta = if ke.modifiers.shift { -1 } else { 1 };
            self.with_webview(cx, |cx, wv| wv.activate_offset(cx, delta));
            self.refresh_chrome(cx);
            return true;
        }
        if !command_key(&ke.modifiers) {
            return false;
        }
        if ke.modifiers.shift && matches!(ke.key_code, KeyCode::LBracket | KeyCode::RBracket) {
            let delta = if ke.key_code == KeyCode::LBracket { -1 } else { 1 };
            self.with_webview(cx, |cx, wv| wv.activate_offset(cx, delta));
            self.refresh_chrome(cx);
            return true;
        }
        if let Some(step) = zoom_key(ke.key_code) {
            self.with_webview(cx, |cx, wv| wv.zoom_step(cx, step));
            self.refresh_chrome(cx);
            return true;
        }
        match ke.key_code {
            KeyCode::KeyT | KeyCode::KeyN => self.new_tab(cx, None),
            KeyCode::KeyW => self.close_active_tab(cx),
            KeyCode::KeyL => self.focus_omnibox(cx),
            KeyCode::KeyF if self.devtools_open && self.devtools_tab == crate::devtools::DevToolsTab::Elements =>
                self.ui.text_input(cx, ids!(elements_find)).set_key_focus(cx),
            KeyCode::KeyF => self.open_find(cx),
            KeyCode::KeyD => self.toggle_bookmark(cx),
            KeyCode::KeyP => self.print_page(cx),
            KeyCode::KeyR => {
                self.with_webview(cx, |cx, wv| wv.reload(cx));
                self.refresh_chrome(cx);
            }
            KeyCode::LBracket => {
                self.with_webview(cx, |cx, wv| wv.go_back(cx));
                self.refresh_chrome(cx);
            }
            KeyCode::RBracket => {
                self.with_webview(cx, |cx, wv| wv.go_forward(cx));
                self.refresh_chrome(cx);
            }
            KeyCode::Key1 | KeyCode::Key2 | KeyCode::Key3 | KeyCode::Key4
            | KeyCode::Key5 | KeyCode::Key6 | KeyCode::Key7 | KeyCode::Key8 => {
                let index = match ke.key_code {
                    KeyCode::Key1 => 0, KeyCode::Key2 => 1, KeyCode::Key3 => 2, KeyCode::Key4 => 3,
                    KeyCode::Key5 => 4, KeyCode::Key6 => 5, KeyCode::Key7 => 6, _ => 7,
                };
                self.with_webview(cx, |cx, wv| wv.activate_index(cx, index));
                self.refresh_chrome(cx);
            }
            KeyCode::Key9 => {
                self.with_webview(cx, |cx, wv| {
                    let last = wv.tab_count().saturating_sub(1);
                    wv.activate_index(cx, last);
                });
                self.refresh_chrome(cx);
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_cmd_shift_c_and_elements_find() {
        for logo in [true, false] {
            let modifiers = KeyModifiers {logo, control: !logo, shift: true, ..Default::default()};
            let mut key = KeyEvent {modifiers, key_code: KeyCode::KeyC, ..Default::default()};
            assert!(devtools_shortcut(&key) && is_app_shortcut(&key));
            key.modifiers.shift = false;
            assert!(!devtools_shortcut(&key));
            key.key_code = KeyCode::KeyF;
            assert!(is_app_shortcut(&key));
        }
    }

    #[test]
    fn shortcuts_take_cmd_or_ctrl() {
        let key = |key_code, logo, control| KeyEvent {
            key_code, modifiers: KeyModifiers { logo, control, ..KeyModifiers::default() }, ..KeyEvent::default()
        };
        for code in [KeyCode::KeyT, KeyCode::KeyP, KeyCode::KeyF, KeyCode::Equals, KeyCode::Minus, KeyCode::Key0, KeyCode::KeyD] {
            assert!(is_app_shortcut(&key(code, true, false)) && is_app_shortcut(&key(code, false, true)), "{code:?} with Cmd or Ctrl");
            assert!(!is_app_shortcut(&key(code, false, false)), "{code:?} alone is the page's");
        }
        for (logo, control) in [(true, false), (false, true)] {
            assert!(is_app_shortcut(&key(KeyCode::KeyY, logo, control)));
            let mut j = key(KeyCode::KeyJ, logo, control);
            assert!(!is_app_shortcut(&j));
            j.modifiers.shift = true;
            assert_eq!(profile_shortcut(&j), Some(crate::history_store::DOWNLOADS));
        }
        assert_eq!((zoom_key(KeyCode::Equals), zoom_key(KeyCode::Minus), zoom_key(KeyCode::Key0)),
            (Some(ZoomStep::In), Some(ZoomStep::Out), Some(ZoomStep::Reset)));
        assert!(is_app_shortcut(&key(KeyCode::F12, false, false)), "F12 opens the console");
    }
}
