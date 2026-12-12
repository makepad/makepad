use {
    crate::{cx::Cx, thread::SignalToUI},
    std::sync::atomic::{AtomicBool, AtomicU8, Ordering::SeqCst},
};

const UNDECIDED: u8 = 0;
#[cfg(not(target_arch = "wasm32"))]
const NORMAL: u8 = 1;
const BACKGROUND: u8 = 2;

// Whether this process waits in the background for a UI request; one per process.
static LAUNCH_STATE: AtomicU8 = AtomicU8::new(UNDECIDED);
static IS_UI_REQUESTED: AtomicBool = AtomicBool::new(false);
static IS_QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);

#[cfg(not(target_arch = "wasm32"))]
enum BackgroundLaunchStep {
    StartUi,
    Quit,
}

impl Cx {
    /// Brings up this app's UI if the process doesn't have one yet (a background launch).
    /// Safe from any thread, also before a `Cx` exists; does nothing where the OS shows the UI.
    pub fn request_ui() {
        IS_UI_REQUESTED.store(true, SeqCst);
        if LAUNCH_STATE.load(SeqCst) == BACKGROUND {
            SignalToUI::set_internal_signal();
        }
    }

    /// Ends a background launch that never started its UI, as a normal quit would.
    /// Safe from any thread; does nothing once a UI exists, and on iOS and Android.
    pub fn quit_background_launch() {
        IS_QUIT_REQUESTED.store(true, SeqCst);
        if LAUNCH_STATE.load(SeqCst) == BACKGROUND {
            SignalToUI::set_internal_signal();
        }
    }

    /// Starts the UI once the session has started and the launch wants one, or quits a
    /// background launch that was asked to. Runs at the HAL's `Startup` and on every wake.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn hal_launch_step(&mut self) {
        if !self.hal.startup_pending {
            return;
        }
        let launch = makepad_hal::hal_launch();
        if launch == makepad_hal::launch::PENDING {
            return;
        }
        if LAUNCH_STATE.load(SeqCst) == UNDECIDED {
            begin(launch == makepad_hal::launch::BACKGROUND);
        }
        // The OS asks for the UI too, when the user opens the app again.
        if launch == makepad_hal::launch::NORMAL {
            Cx::request_ui();
        }
        match take_step() {
            Some(BackgroundLaunchStep::Quit) => return self.quit(),
            None if is_waiting_for_ui() => return,
            _ => {}
        }
        self.hal.startup_pending = false;
        self.hal_start_ui();
    }
}

/// Records the launch decision, which a UI request made before it turns into a normal launch.
#[cfg(not(target_arch = "wasm32"))]
fn begin(is_background: bool) {
    if !is_background || IS_UI_REQUESTED.load(SeqCst) {
        LAUNCH_STATE.store(NORMAL, SeqCst);
        return;
    }
    LAUNCH_STATE.store(BACKGROUND, SeqCst);
    // A request that raced the store above gets picked up on the next wake.
    if IS_UI_REQUESTED.load(SeqCst) || IS_QUIT_REQUESTED.load(SeqCst) {
        SignalToUI::set_internal_signal();
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn is_waiting_for_ui() -> bool {
    LAUNCH_STATE.load(SeqCst) == BACKGROUND
}

/// What a waiting background launch does next; a UI request wins over a quit.
#[cfg(not(target_arch = "wasm32"))]
fn take_step() -> Option<BackgroundLaunchStep> {
    if !is_waiting_for_ui() {
        return None;
    }
    if IS_UI_REQUESTED.load(SeqCst) {
        LAUNCH_STATE.store(NORMAL, SeqCst);
        return Some(BackgroundLaunchStep::StartUi);
    }
    IS_QUIT_REQUESTED.swap(false, SeqCst).then_some(BackgroundLaunchStep::Quit)
}
