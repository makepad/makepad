//! Whether the app is the one the person works in ([`Cx::is_app_active`]), and
//! [`Event::AppActiveChanged`] when that changes: on a desktop and the web while one of its
//! windows has the focus, on Android while its Activity is resumed with its window focused, on
//! iOS while UIKit has it active.

use crate::cx::Cx;
use crate::event::Event;
use crate::window::WindowId;

#[derive(Default)]
pub(crate) struct AppActivity {
    active: bool,
    /// the app's windows that have the window system's focus
    focused: Vec<WindowId>,
    /// mobile: the Activity (UIKit: the app) is resumed
    resumed: bool,
    /// the app's last focused window lost the focus: it is inactive unless another of its
    /// windows takes the focus among the events of the same wake (focus moving between its own
    /// windows is no change)
    losing: bool,
}

impl AppActivity {
    fn active_now(&self) -> bool {
        if cfg!(any(target_os = "ios", target_os = "tvos")) {
            self.resumed
        } else if cfg!(target_os = "android") {
            self.resumed && !self.focused.is_empty()
        } else {
            !self.focused.is_empty()
        }
    }
}

impl Cx {
    /// Whether the app is the one the person works in now (see [`Event::AppActiveChanged`]).
    pub fn is_app_active(&self) -> bool {
        self.app_activity.active
    }

    fn set_app_active(&mut self, active: bool) {
        if self.app_activity.active != active {
            self.app_activity.active = active;
            self.call_event_handler(&Event::AppActiveChanged(active));
        }
    }

    /// Window `window_id` gained or lost the focus (a closed window and a dismissed popup lose
    /// it). Losing the app's last focused window waits for the rest of the wake's events
    /// ([`Self::settle_app_activity`]); the web has one window and decides at once.
    pub(crate) fn app_activity_focus(&mut self, window_id: WindowId, focused: bool) {
        let activity = &mut self.app_activity;
        activity.focused.retain(|&id| id != window_id);
        if focused {
            activity.focused.push(window_id);
            activity.losing = false;
            let active = activity.active_now();
            self.set_app_active(active);
        } else if activity.active && !activity.active_now() {
            if cfg!(target_arch = "wasm32") {
                self.set_app_active(false);
            } else {
                activity.losing = true;
                crate::thread::SignalToUI::set_internal_signal();
            }
        }
    }

    /// Mobile: the Activity (UIKit: the app) resumed or paused; it is active or not at once.
    #[cfg(any(target_os = "android", target_os = "ios", target_os = "tvos"))]
    pub(crate) fn app_activity_resumed(&mut self, resumed: bool) {
        self.app_activity.resumed = resumed;
        self.app_activity.losing = false;
        let active = self.app_activity.active_now();
        self.set_app_active(active);
    }

    /// After a wake's events: the app went inactive when none of its windows took the focus
    /// back.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn settle_app_activity(&mut self) {
        if std::mem::take(&mut self.app_activity.losing) && !self.app_activity.active_now() {
            self.set_app_active(false);
        }
    }
}

#[cfg(all(test, not(any(target_os = "android", target_os = "ios", target_os = "tvos", target_arch = "wasm32"))))]
mod tests {
    use crate::cx::Cx;
    use crate::event::Event;
    use crate::window::WindowId;
    use std::{cell::RefCell, rc::Rc};

    /// A desktop app is active while one of its windows has the focus: the focus moving between
    /// its own windows within a wake is no change, and its last window losing it is, once the
    /// wake's events are in.
    #[test]
    fn the_app_is_active_while_one_of_its_windows_has_the_focus() {
        let changes = Rc::new(RefCell::new(Vec::new()));
        let heard = changes.clone();
        let mut cx = Cx::new(Box::new(move |_, event| {
            if let Event::AppActiveChanged(active) = event {
                heard.borrow_mut().push(*active);
            }
        }));
        let (a, b) = (WindowId(1, 0), WindowId(2, 0));
        assert!(!cx.is_app_active());
        cx.app_activity_focus(a, true);
        cx.app_activity_focus(b, true);
        cx.app_activity_focus(a, false);
        assert!(cx.is_app_active());
        assert_eq!(*changes.borrow(), [true]);

        // the focus moves from b to a within one wake
        cx.app_activity_focus(b, false);
        cx.app_activity_focus(a, true);
        cx.settle_app_activity();
        assert!(cx.is_app_active());
        assert_eq!(*changes.borrow(), [true]);

        cx.app_activity_focus(a, false);
        assert_eq!(*changes.borrow(), [true], "decided once the wake's events are in");
        cx.settle_app_activity();
        assert!(!cx.is_app_active());
        assert_eq!(*changes.borrow(), [true, false]);

        let event = Event::AppActiveChanged(false);
        assert_eq!((event.to_u32(), Event::name_from_u32(event.to_u32())), (106, "AppActiveChanged"));
    }
}
