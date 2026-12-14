use crate::cx::Cx;
#[cfg(not(target_arch = "wasm32"))]
use crate::event::Event;
#[cfg(not(any(target_arch = "wasm32", target_os = "android", target_os = "ios", target_os = "tvos")))]
use crate::{thread::SignalToUI, window::WindowId};

#[derive(Default)]
pub(crate) struct AppActivity {
    is_active: bool,
    /// Desktop windows of ours with keyboard focus; at most a couple.
    #[cfg(not(any(target_arch = "wasm32", target_os = "android", target_os = "ios", target_os = "tvos")))]
    focused_windows: Vec<WindowId>,
    /// Desktop: the last focused window lost focus and the next wake decides.
    #[cfg(not(any(target_arch = "wasm32", target_os = "android", target_os = "ios", target_os = "tvos")))]
    is_inactive_pending: bool,
}

impl Cx {
    /// Whether the user is using this app right now. It's false in a background launch, and
    /// always false where nothing reports it, like on the web.
    pub fn is_app_active(&self) -> bool {
        self.app_activity.is_active
    }

    /// The OS changed whether the app is active.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn set_app_active(&mut self, is_active: bool) {
        if self.app_activity.is_active != is_active {
            self.app_activity.is_active = is_active;
            self.call_event_handler(&Event::AppActiveChanged(is_active));
        }
    }

    /// Desktop: one of our windows gained or lost focus, or closed.
    #[cfg(not(any(target_arch = "wasm32", target_os = "android", target_os = "ios", target_os = "tvos")))]
    pub(crate) fn on_window_focus_changed(&mut self, window_id: WindowId, has_focus: bool) {
        self.app_activity.focused_windows.retain(|id| *id != window_id);
        if has_focus {
            self.app_activity.focused_windows.push(window_id);
            self.app_activity.is_inactive_pending = false;
            self.set_app_active(true);
        } else if self.app_activity.focused_windows.is_empty() && self.app_activity.is_active {
            // Focus may be moving to another of our windows, so we decide on the next wake.
            self.app_activity.is_inactive_pending = true;
            SignalToUI::set_internal_signal();
        }
    }

    /// Desktop: runs on each internal signal.
    #[cfg(not(any(target_arch = "wasm32", target_os = "android", target_os = "ios", target_os = "tvos")))]
    pub(crate) fn flush_app_active_change(&mut self) {
        if std::mem::take(&mut self.app_activity.is_inactive_pending) && self.app_activity.focused_windows.is_empty() {
            self.set_app_active(false);
        }
    }
}
