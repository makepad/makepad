//! Background launches. An app that allows them ([`AppMain::background_launch`]) and that the
//! OS started for background work alone (a notification's action button on macOS, COM
//! activation on Windows) gets `Event::Startup`, and with it its UI, only once
//! [`Cx::request_ui`] asks; [`Cx::quit_background_launch`] ends such a launch without UI.
//! Every other launch starts as before.
//! iOS: such a launch is one for a silent push, and its UI also starts once the app comes to the
//! foreground.
//!
//! [`AppMain::background_launch`]: crate::AppMain::background_launch

use crate::cx::Cx;
use crate::thread::SignalToUI;
use std::sync::atomic::{AtomicBool, Ordering};

static ALLOWED: AtomicBool = AtomicBool::new(false);
static UI_REQUESTED: AtomicBool = AtomicBool::new(false);
static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);

/// `app_main!` records [`AppMain::background_launch`](crate::AppMain::background_launch) here
/// before anything opens.
#[doc(hidden)]
pub fn set_background_launch(allowed: bool) {
    ALLOWED.store(allowed, Ordering::Release);
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn background_launch_allowed() -> bool {
    ALLOWED.load(Ordering::Acquire)
}

impl Cx {
    /// The app wants its UI (callable from any thread, also before the app's `Cx` exists): a
    /// background launch gets `Event::Startup` now. Nothing for a launch whose UI started.
    pub fn request_ui() {
        UI_REQUESTED.store(true, Ordering::Release);
        SignalToUI::set_internal_signal();
    }

    /// The work of a background launch is done (callable from any thread): the app quits
    /// without having shown any UI. Nothing once its UI started.
    pub fn quit_background_launch() {
        QUIT_REQUESTED.store(true, Ordering::Release);
        SignalToUI::set_internal_signal();
    }

    /// The HAL's `Startup` came (`hal.startup_held`): the app hears `Event::Startup` now, unless
    /// it allows background launches and the OS has not said which launch this is yet, or it is
    /// a background one the app has asked no UI of. Asked again on every wake until then.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn hal_try_start_ui(&mut self) {
        if !self.hal.startup_held {
            return;
        }
        if background_launch_allowed() {
            match makepad_hal::hal_launch() {
                makepad_hal::launch::PENDING => return,
                makepad_hal::launch::BACKGROUND if !UI_REQUESTED.load(Ordering::Acquire) => {
                    if QUIT_REQUESTED.swap(false, Ordering::AcqRel) {
                        crate::log!("the app quits: its background launch ended without UI (Cx::quit_background_launch)");
                        self.quit();
                    }
                    return;
                }
                _ => {}
            }
        }
        self.hal.startup_held = false;
        self.hal_start_ui();
    }
}
