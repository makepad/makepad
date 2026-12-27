//! The application side of the shell: `NSApp` on the main thread, its loop, the ops sessions
//! send, the menu, cursors, pointer lock, dialogs and the per-window display links. Moved from
//! os/apple/macos/macos_app.rs (`MacosApp`) and the platform-op handlers of macos.rs.

use super::classes::Classes;
use super::ime::ImeKeyboard;
use super::keys;
use super::window::{self, focus_allowed, Win};
use super::{lock, Op, Shared};
use crate::backend::exec::OsCmd;
use crate::buffers::pack_drag_items;
use crate::types::*;
use makepad_apple_sys::*;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::os::raw::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRunLoopPerformBlock(rl: *mut c_void, mode: ObjcId, block: *const c_void);
}

#[link(name = "PDFKit", kind = "framework")]
extern "C" {}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CAFrameRateRange {
    minimum: f32,
    maximum: f32,
    preferred: f32,
}

unsafe impl Encode for CAFrameRateRange {
    fn encode() -> Encoding {
        unsafe { Encoding::from_str("{CAFrameRateRange=fff}") }
    }
}

/// The head of CoreVideo's `CVTimeStamp`, as far as it is read here.
#[repr(C)]
struct CVTimeStamp {
    _version: u32,
    _video_time_scale: i32,
    _video_time: i64,
    host_time: u64,
}

type CVDisplayLinkOutputCallback = extern "C" fn(*mut c_void, *const CVTimeStamp, *const CVTimeStamp, u64, *mut u64, *mut c_void) -> i32;

// SAFETY: CoreVideo's prototypes (CVDisplayLink.h, CVHostTime.h). A link is used only between its
// create in `request_frame` and its one release in `window_gone`, on the main thread but for the
// output callback.
#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    fn CVDisplayLinkCreateWithCGDisplay(display: u32, link: *mut *mut c_void) -> i32;
    fn CVDisplayLinkSetOutputCallback(link: *mut c_void, callback: CVDisplayLinkOutputCallback, context: *mut c_void) -> i32;
    fn CVDisplayLinkSetCurrentCGDisplay(link: *mut c_void, display: u32) -> i32;
    fn CVDisplayLinkStart(link: *mut c_void) -> i32;
    fn CVDisplayLinkStop(link: *mut c_void) -> i32;
    fn CVDisplayLinkIsRunning(link: *mut c_void) -> u8;
    fn CVDisplayLinkRelease(link: *mut c_void);
    fn CVGetHostClockFrequency() -> f64;
    #[cfg(test)]
    fn CVGetCurrentHostTime() -> u64;
}

/// How long a requested frame may wait for the display link before it is delivered anyway (a
/// window that is occluded or in the Dock gets no vsync).
const FALLBACK_SECS: f64 = 0.1;
/// Display link callbacks without a frame asked for before the link pauses (an idle app costs
/// nothing; an animating one keeps every vsync).
const LINK_IDLE: u8 = 4;

/// The system appearance as the main thread last read it: 0 unknown, 1 light, 2 dark.
static APPEARANCE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Whether the system is in dark mode, as of the last look the main thread took (at start and
/// whenever the system announced a change); `None` before the window system is up. Readable
/// from any thread, so an app that is not on the main thread needs no AppKit call for it.
pub fn host_dark() -> Option<bool> {
    match APPEARANCE.load(Ordering::Acquire) {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

/// Publishes the attached displays for `makepad_hal::hal_screens`.
pub(super) fn publish_screens() {
    let list: Vec<crate::ScreenInfo> = window::screens()
        .into_iter()
        .map(|s| crate::ScreenInfo {
            bounds: [s.bounds.x, s.bounds.y, s.bounds.w, s.bounds.h],
            work_area: [s.work_area.x, s.work_area.y, s.work_area.w, s.work_area.h],
            is_primary: s.is_primary,
        })
        .collect();
    *lock(&Shared::global().screens) = list;
}

/// Reads `NSApp.effectiveAppearance`, matching Aqua / DarkAqua (which also resolves the
/// accessibility contrast variants).
pub(super) fn read_appearance() {
    extern "C" {
        static NSAppearanceNameAqua: ObjcId;
        static NSAppearanceNameDarkAqua: ObjcId;
    }
    unsafe {
        let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
        let appearance: ObjcId = msg_send![ns_app, effectiveAppearance];
        let names = [NSAppearanceNameAqua, NSAppearanceNameDarkAqua];
        let choices: ObjcId = msg_send![class!(NSArray), arrayWithObjects: names.as_ptr() count: names.len()];
        let best: ObjcId = msg_send![appearance, bestMatchFromAppearancesWithNames: choices];
        if !best.is_null() {
            let dark: BOOL = msg_send![best, isEqualToString: NSAppearanceNameDarkAqua];
            APPEARANCE.store(if dark != NO { 2 } else { 1 }, Ordering::Release);
        }
    }
}

static EXIT_REQUESTED: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// A termination AppKit asked for that the sessions still hold. The process's, not a run's: AppKit
/// waits for the answer past a run that ends in place, so the next run is asked in its stead
/// ([`ask_if_quit_held`]).
static TERMINATE_PENDING: AtomicBool = AtomicBool::new(false);

/// How the OS launched this process (`launch::*`): `PENDING` until AppKit finished launching.
static LAUNCH: AtomicU32 = AtomicU32::new(launch::PENDING);

/// What only the main thread touches.
pub struct App {
    classes: OnceCell<Classes>,
    /// every window ever made, in order; closed ones stay allocated (the view and delegate keep
    /// pointers to them past `windowWillClose:`) and are flagged retired
    windows: RefCell<Vec<&'static Win>>,
    ime: RefCell<ImeKeyboard>,
    /// the key each held key (by `keyCode`) reported when pressed: its release reports the same
    /// one when the layout's character for it moved meanwhile (Command let go first on a layout
    /// that switches under Command), so no key stays down
    held_keys: RefCell<HashMap<u16, makepad_key_code::KeyCode>>,
    last_key_mod: Cell<u32>,
    /// the main menu consumed the key event being dispatched (`menuAction:` ran)
    menu_command_fired: Cell<bool>,
    menu_sid: Cell<u32>,
    pulse: Cell<ObjcId>,
    menu_delegate: Cell<ObjcId>,
    /// The Dock icon's menu (`menu_kind::DOCK` items; the system adds the windows), nil: none.
    dock_menu: Cell<ObjcId>,
    pasteboard: Cell<ObjcId>,
    marked_attributes: Cell<ObjcId>,
    cursor: Cell<u32>,
    cursors: RefCell<HashMap<u32, ObjcId>>,
    /// Whether the shown cursor was set directly, bypassing cursor rects, because a mouse button
    /// was held (cursor rects do not apply then).
    cursor_set_directly: Cell<bool>,
    // pointer lock (FPS mouse capture): the hardware cursor is frozen and hidden, positions are
    // synthesized from NSEvent deltas
    locked: Cell<bool>,
    lock_applied: Cell<bool>,
    pin_mode: Cell<bool>,
    virtual_mouse: Cell<Option<[f64; 2]>>,
    lock_pin: Cell<Option<[f64; 2]>>,
    pin_restore: Cell<Option<[f64; 2]>>,
    start: Cell<f64>,
    focus_hack_ran: Cell<bool>,
    /// A background launch took the Dock icon away: the first window brings it back.
    restore_dock: Cell<bool>,
}

/// SAFETY: the app is only ever touched on the main thread.
struct MainOnly(App);
unsafe impl Sync for MainOnly {}
unsafe impl Send for MainOnly {}

static APP: std::sync::OnceLock<MainOnly> = std::sync::OnceLock::new();

pub fn app() -> &'static App {
    &APP.get_or_init(|| {
        MainOnly(App {
            classes: OnceCell::new(),
            windows: RefCell::new(Vec::new()),
            ime: RefCell::new(ImeKeyboard::default()),
            held_keys: RefCell::new(HashMap::new()),
            last_key_mod: Cell::new(0),
            menu_command_fired: Cell::new(false),
            menu_sid: Cell::new(0),
            pulse: Cell::new(nil),
            menu_delegate: Cell::new(nil),
            dock_menu: Cell::new(nil),
            pasteboard: Cell::new(nil),
            marked_attributes: Cell::new(nil),
            cursor: Cell::new(cursor::DEFAULT),
            cursors: RefCell::new(HashMap::new()),
            cursor_set_directly: Cell::new(false),
            locked: Cell::new(false),
            lock_applied: Cell::new(false),
            pin_mode: Cell::new(false),
            virtual_mouse: Cell::new(None),
            lock_pin: Cell::new(None),
            pin_restore: Cell::new(None),
            start: Cell::new(0.0),
            focus_hack_ran: Cell::new(false),
            restore_dock: Cell::new(false),
        })
    })
    .0
}

/// Seconds on the media clock (monotonic, the clock display links use).
pub fn time_now() -> f64 {
    unsafe { CACurrentMediaTime() }
}

pub fn note_exit_requested() {
    if let Ok(mut t) = EXIT_REQUESTED.lock() {
        *t = Some(std::time::Instant::now());
    }
}

// ------------------------------------------------------------------ the loop

/// Runs the process's main thread as the window system until [`stop_main_loop`]: waits until a
/// backend asks for windows, then runs `NSApp`'s event loop. Returns when told to stop (or at
/// once when the host stopped it before any window was wanted).
pub fn run_main_loop() {
    let shared = Shared::global();
    // Until a backend wants windows the main thread still runs its run loop: system frameworks
    // finish their work there (AVFoundation's player items only become ready through the main
    // queue), so offscreen sessions (hidden runs) get video, location etc. as windowed ones do.
    // `wake_idle_main` ends each wait when the run state changes.
    unsafe {
        let mut context = CFRunLoopSourceContext {
            version: 0, info: std::ptr::null_mut(), retain: None, release: None, copy_description: None,
            equal: None, hash: None, schedule: None, cancel: None, perform: Some(idle_wake_perform),
        };
        let source = CFRunLoopSourceCreate(std::ptr::null(), 0, &mut context);
        CFRunLoopAddSource(CFRunLoopGetMain(), source, kCFRunLoopDefaultMode);
        IDLE_WAKE.store(source as usize, Ordering::Release);
    }
    super::main_lag::start();
    loop {
        {
            let run = lock(&shared.run);
            if run.wanted {
                // the window system's loop serves the run loop from here on
                IDLE_WAKE.store(0, Ordering::Release);
                break;
            }
            if run.stop {
                drop(run);
                super::main_lag::finish();
                return;
            }
        }
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 1.0e10, 1); }
    }
    unsafe {
        init();
        // the loop ends when `stop` is set: a posted event ends the wait for the next event
        while !stopping() {
            let pool: ObjcId = msg_send![class!(NSAutoreleasePool), new];
            drain_ops();
            if stopping() {
                let () = msg_send![pool, release];
                break;
            }
            let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            let until: ObjcId = msg_send![class!(NSDate), distantFuture];
            let event: ObjcId = msg_send![
                ns_app,
                nextEventMatchingMask: NSEventMask::NSAnyEventMask as u64 | NSEventMask::NSEventMaskPressure as u64
                untilDate: until
                inMode: NSDefaultRunLoopMode
                dequeue: YES
            ];
            if event != nil {
                process_ns_event(event);
            }
            // SAFETY: the main thread's run loop
            if LAUNCH.load(Ordering::Acquire) == launch::PENDING {
                launch_done_unannounced();
            }
            let () = msg_send![pool, release];
        }
        drain_ops();
        windows_gone_before_exit();
    }
    super::main_lag::finish();
}

/// The main thread's wake source while it waits for a backend to want windows.
static IDLE_WAKE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

extern "C" fn idle_wake_perform(_: *mut c_void) {}

/// Ends the main thread's wait in [`run_main_loop`] for a backend to want windows, so it looks
/// at the run state again (any thread; nothing to do once the window system runs).
pub(crate) fn wake_idle_main() {
    let source = IDLE_WAKE.load(Ordering::Acquire);
    if source != 0 {
        unsafe {
            CFRunLoopSourceSignal(source as CFRunLoopSourceRef);
            CFRunLoopWakeUp(CFRunLoopGetMain());
        }
    }
}

/// Ends [`run_main_loop`] (any thread), as [`stop_main_loop_with`] with 0.
pub fn stop_main_loop() {
    stop_main_loop_with(0)
}

/// Ends [`run_main_loop`] (any thread); `code` is what the process ends with. A termination AppKit
/// asked for and the sessions hold (NSTerminateLater) is answered here: pending ops applied,
/// windows gone, the HAL's driver threads stopped, then YES (AppKit exits 0, as on NOW). A `code`
/// other than 0 ends the process with it instead of the YES, and so does a call while a thread
/// unwinds (the app thread's end in `run_app`), with 101, the code a returned main loop gives a
/// panicked app. Without a held termination the main loop returns and its caller exits. Cost: O(1)
/// here, one main-thread block for a held termination.
pub fn stop_main_loop_with(code: i32) {
    let panicked = code == 0 && std::thread::panicking();
    let code = if panicked { 101 } else { code };
    let shared = Shared::global();
    // under the run lock, as `hold_terminate`: a stop either finds the hold or comes before it
    let held = {
        let mut run = lock(&shared.run);
        run.stop = true;
        shared.run_cv.notify_all();
        TERMINATE_PENDING.swap(false, Ordering::AcqRel)
    };
    if held {
        run_on_main(move || unsafe {
            drain_ops();
            windows_gone_before_exit();
            crate::Hal::global().before_exit();
            if code != 0 {
                makepad_core_util::process_end::end(code);
            }
            let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            let () = msg_send![ns_app, replyToApplicationShouldTerminate: YES];
        });
    }
    wake_idle_main();
    // an event ends the main loop's wait for the next event, which then sees the stop
    let ready = lock(&shared.run).ready;
    if ready {
        if !held {
            // A modal panel or an open menu runs its own nested loop, which never looks at the
            // stop: end it from a block that runs in that loop's modes.
            run_on_main(|| unsafe { end_nested_loops() });
        }
        wake_event_loop();
    }
}

/// Main thread, any run-loop mode: ends a modal session (`file_dialog`'s `runModal` then returns
/// `NSModalResponseAbort`, not OK, so it reports no path) and a menu-bar menu being tracked.
unsafe fn end_nested_loops() {
    let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
    // abortModal outside a modal session raises, so only when one runs
    let modal: ObjcId = msg_send![ns_app, modalWindow];
    if modal != nil {
        let () = msg_send![ns_app, abortModal];
    }
    let main_menu: ObjcId = msg_send![ns_app, mainMenu];
    if main_menu != nil {
        let () = msg_send![main_menu, cancelTracking];
    }
}

/// Whether a termination is held. O(1).
pub(super) fn terminate_held() -> bool {
    TERMINATE_PENDING.load(Ordering::Acquire)
}

/// A run that began while AppKit waits on a held termination (the run that held it ended in
/// place before answering): its new top-level session `sid` is asked to quit as the old run's
/// were, so its `Quit` or `QuitCancel` answers AppKit. O(1); nothing when no quit is held.
pub fn ask_if_quit_held(sid: u32) {
    if TERMINATE_PENDING.load(Ordering::Acquire) {
        Shared::global().push(sid, |q| q.lifecycle(lifecycle::QUIT_REQUESTED));
    }
}

/// `applicationShouldTerminate:` with sessions asked: holds the termination (true: answer LATER)
/// unless the main loop is already stopping (false: answer NOW, no stop would answer a hold).
/// O(1), under the run lock.
pub(super) fn hold_terminate() -> bool {
    let run = lock(&Shared::global().run);
    if run.stop {
        return false;
    }
    TERMINATE_PENDING.store(true, Ordering::Release);
    true
}

/// Answers a held AppKit termination NO so the app keeps running; otherwise does nothing.
/// O(1): a held termination queues one main-thread block for the reply.
pub fn cancel_terminate() {
    if TERMINATE_PENDING.swap(false, Ordering::AcqRel) {
        run_on_main(|| unsafe {
            let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            let () = msg_send![ns_app, replyToApplicationShouldTerminate: NO];
        });
    }
}

/// Asks AppKit to quit this app (`terminate:`), the call AppKit's quit Apple event handler
/// makes for a logout and that Cmd+Q and the Dock's Quit make: `applicationShouldTerminate:`
/// asks the sessions and holds the quit as for a logout. (A quit Apple event the app sends
/// itself is refused, errAEEventNotHandled, and one from another process needs the person's
/// consent.) For automation (`makepad-remote ... quit native=1`), so an app's held quit is
/// driven on its real path. False, and nothing asked, while no backend wants AppKit windows
/// (an offscreen run, `MAKEPAD_HIDE_WINDOWS` on the default backend): AppKit's app is not set up
/// there, and `terminate:` without its delegate ends the process on the spot.
/// Cost: one main-thread block.
pub fn ask_terminate() -> bool {
    if !lock(&Shared::global().run).wanted {
        return false;
    }
    run_on_main(|| unsafe {
        let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
        let () = msg_send![ns_app, terminate: nil];
    });
    true
}

fn stopping() -> bool {
    let run = lock(&Shared::global().run);
    run.stop && run.keep_alive == 0
}

/// [`crate::hal_launch`]: a session that holds no UI back (no `open_flags::BACKGROUND_LAUNCH`)
/// and a run without AppKit's app (offscreen) launch normally.
pub fn launch() -> u32 {
    let shared = Shared::global();
    if shared.flags() & open_flags::BACKGROUND_LAUNCH == 0 || !lock(&shared.run).wanted {
        return launch::NORMAL;
    }
    LAUNCH.load(Ordering::Acquire)
}

/// `applicationDidFinishLaunching:`. A launch by a notification's action button (not by the
/// notification itself, which asks to see the app) is a background launch.
pub(super) fn launch_finished(notification: ObjcId) {
    // SAFETY: AppKit hands its delegate the launch notification, on the main thread
    decide_launch(unsafe { launched_by_notification_action(notification) });
}

/// # Safety
/// On the main thread, with `notification` the `NSNotification` of `applicationDidFinishLaunching:`.
unsafe fn launched_by_notification_action(notification: ObjcId) -> bool {
    // SAFETY: AppKit's exported `NSString *const` (NSApplication.h), alive for the process; each
    // object below is checked for nil, and the response's class before `actionIdentifier`
    extern "C" {
        static NSApplicationLaunchUserNotificationKey: ObjcId;
    }
    let Some(response_class) = Class::get("UNNotificationResponse") else {
        return false;
    };
    let info: ObjcId = msg_send![notification, userInfo];
    if info == nil {
        return false;
    }
    let response: ObjcId = msg_send![info, objectForKey: NSApplicationLaunchUserNotificationKey];
    if response == nil {
        return false;
    }
    let is_response: BOOL = msg_send![response, isKindOfClass: response_class];
    if is_response == NO {
        return false;
    }
    let action: ObjcId = msg_send![response, actionIdentifier];
    action != nil && nsstring_to_string(action) != "com.apple.UNNotificationDefaultActionIdentifier"
}

/// AppKit finished launching without `applicationDidFinishLaunching:` reaching the delegate:
/// a normal launch, so a session holding its UI back never waits for a call that is not coming.
/// # Safety
/// On the main thread.
unsafe fn launch_done_unannounced() {
    let current: ObjcId = msg_send![class!(NSRunningApplication), currentApplication];
    let finished: BOOL = msg_send![current, isFinishedLaunching];
    if finished != NO {
        decide_launch(false);
    }
}

/// The launch is known (once): a background one, for a session that may hold its UI back,
/// runs without Dock icon and menu bar until its first window. The sessions hear of it.
fn decide_launch(background: bool) {
    let background = background && Shared::global().flags() & open_flags::BACKGROUND_LAUNCH != 0;
    let kind = if background { launch::BACKGROUND } else { launch::NORMAL };
    if LAUNCH.compare_exchange(launch::PENDING, kind, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return;
    }
    if background {
        // SAFETY: on the main thread (the launch delegate, the run loop), which `app()` and the
        // shared NSApplication need
        unsafe {
            let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            let policy: i64 = msg_send![ns_app, activationPolicy];
            if policy == NSApplicationActivationPolicy::NSApplicationActivationPolicyRegular as i64 {
                let () = msg_send![ns_app, setActivationPolicy: NSApplicationActivationPolicy::NSApplicationActivationPolicyAccessory as i64];
                app().restore_dock.set(true);
            }
        }
    }
    crate::Hal::global().wake();
}

/// The person opened the app again (Finder, Spotlight) during a background launch: it is a
/// normal launch from now on, and the sessions hear of it. False when it was none.
pub(super) fn reopen_background_launch() -> bool {
    if LAUNCH.compare_exchange(launch::BACKGROUND, launch::NORMAL, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return false;
    }
    crate::Hal::global().wake();
    true
}

/// The app makes a window: a background launch has its UI now, and its Dock icon back.
fn launch_ui_started() {
    let _ = LAUNCH.compare_exchange(launch::BACKGROUND, launch::NORMAL, Ordering::AcqRel, Ordering::Acquire);
    if app().restore_dock.take() {
        // SAFETY: `command` runs on the main thread; the shared NSApplication
        unsafe {
            let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            let () = msg_send![ns_app, setActivationPolicy: NSApplicationActivationPolicy::NSApplicationActivationPolicyRegular as i64];
        }
    }
}

/// Posts an application-defined event, which ends the wait for the next event.
pub(super) fn wake_event_loop() {
    unsafe {
        let pool: ObjcId = msg_send![class!(NSAutoreleasePool), new];
        let event: ObjcId = msg_send![
            class!(NSEvent),
            otherEventWithType: NSEventType::NSApplicationDefined
            location: NSPoint { x: 0., y: 0. }
            modifierFlags: 0u64
            timestamp: 0f64
            windowNumber: 0isize
            context: nil
            subtype: 0i16
            data1: 0isize
            data2: 0isize
        ];
        let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
        let () = msg_send![ns_app, postEvent: event atStart: false];
        let () = msg_send![pool, release];
    }
}

/// Runs `f` on the main thread in every run-loop mode, also inside OS nested loops (live
/// resize, menu tracking, modal panels), and also while another such block is itself in a
/// nested loop: a main dispatch queue would hold a serial lock there.
pub(super) fn run_on_main(f: impl Fn() + Send + 'static) {
    unsafe {
        let block = objc_block!(move || {
            f();
        });
        let main = CFRunLoopGetMain();
        CFRunLoopPerformBlock(main, NSRunLoopCommonModes, &block as *const _ as *const c_void);
        CFRunLoopWakeUp(main);
    }
}

/// Ops are waiting: a run-loop block applies them (in every mode, so also inside OS nested
/// loops), and an event ends the main loop's wait for the next event, which then applies them
/// itself (whichever comes first finds them; the other finds none).
pub(super) fn schedule_drain() {
    run_on_main(drain_ops);
    wake_event_loop();
}

/// Applies the ops sessions sent, in order.
fn drain_ops() {
    let ops = Shared::global().take_ops();
    for op in ops {
        let pool: ObjcId = unsafe { msg_send![class!(NSAutoreleasePool), new] };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| apply(op)));
        if result.is_err() {
            eprintln!("makepad-hal: PANIC contained applying a window-system op; the shell goes on");
        }
        let () = unsafe { msg_send![pool, release] };
    }
}

unsafe fn init() {
    let pool: ObjcId = msg_send![class!(NSAutoreleasePool), new];
    let a = app();
    a.start.set(time_now());
    let classes = Classes::new();
    objc_set_exception_preprocessor(log_objc_exception);
    let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
    let delegate: ObjcId = msg_send![classes.app_delegate, new];
    // AppKit would also hand the command line's arguments to `application:openURLs:`; they
    // arrive through the app itself, so only the OS's own open requests come through
    let defaults: ObjcId = msg_send![class!(NSUserDefaults), standardUserDefaults];
    let no_open: ObjcId = msg_send![class!(NSDictionary), dictionaryWithObject: str_to_nsstring("NO") forKey: str_to_nsstring("NSTreatUnknownArgumentsAsOpen")];
    let () = msg_send![defaults, registerDefaults: no_open];
    let () = msg_send![ns_app, setDelegate: delegate];
    // a bundle whose Info.plist says LSUIElement is an agent app (a menu-bar app), as is an app that
    // says so itself (`AppMain::menu_bar_app`, for a host a launcher bundle starts): no Dock icon and
    // no menu bar from the first moment; `ShowInDock` turns the Dock icon on while it has a window
    let policy = if bundle_flag("LSUIElement") || super::MENU_BAR_APP.load(Ordering::Acquire) { NSApplicationActivationPolicy::NSApplicationActivationPolicyAccessory } else { NSApplicationActivationPolicy::NSApplicationActivationPolicyRegular };
    let () = msg_send![ns_app, setActivationPolicy: policy as i64];
    a.pulse.set(msg_send![classes.pulse, new]);
    a.menu_delegate.set(msg_send![classes.menu_delegate, new]);
    a.pasteboard.set(msg_send![class!(NSPasteboard), generalPasteboard]);
    let _ = a.classes.set(classes);
    let () = msg_send![ns_app, finishLaunching];
    // SAFETY: `init` runs on the main thread
    if LAUNCH.load(Ordering::Acquire) == launch::PENDING {
        launch_done_unannounced();
    }
    // a minimal app menu (About, Quit with Cmd+Q) named after the bundle; an app's own menu
    // (`MenuSet`) replaces it
    install_app_menu();
    begin_unseen_activity(policy == NSApplicationActivationPolicy::NSApplicationActivationPolicyAccessory);
    // the system appearance, now and whenever it changes
    read_appearance();
    let center: ObjcId = msg_send![class!(NSDistributedNotificationCenter), defaultCenter];
    let () = msg_send![center, addObserver: a.pulse.get() selector: sel!(appearanceChanged:) name: str_to_nsstring("AppleInterfaceThemeChangedNotification") object: nil];
    // the displays, now and whenever the arrangement changes
    publish_screens();
    let notes: ObjcId = msg_send![class!(NSNotificationCenter), defaultCenter];
    let () = msg_send![notes, addObserver: a.pulse.get() selector: sel!(screensChanged:) name: str_to_nsstring("NSApplicationDidChangeScreenParametersNotification") object: nil];
    let screen: ObjcId = msg_send![class!(NSScreen), mainScreen];
    let scale: f64 = if screen != nil { msg_send![screen, backingScaleFactor] } else { 1.0 };
    let () = msg_send![pool, release];
    Shared::global().publish_ready(scale as f32);
}

/// Holds an activity token so an app that works unseen is not App-Napped (its timers coalesced,
/// its threads and I/O throttled): a no-focus (agent, test) instance during a long rest, which
/// also keeps the Mac from idle sleep, and a menu-bar app (`accessory`: devhub's master, the AI
/// Hub), whose work goes on with no window shown and which lets the Mac sleep as before.
unsafe fn begin_unseen_activity(accessory: bool) {
    let kind = if !focus_allowed() {
        UNSEEN_NO_FOCUS
    } else if accessory {
        UNSEEN_MENU_BAR
    } else {
        return;
    };
    UNSEEN_KIND.store(kind, Ordering::Release);
    start_unseen_activity();
}

/// The activity [`begin_unseen_activity`] holds (an `NSActivity` token, retained; 0: none), and
/// which kind it is (0: none asked): held outside the main thread's state, so it ends from the
/// thread that execs the process ([`end_unseen_activity`]).
static UNSEEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static UNSEEN_KIND: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
const UNSEEN_NO_FOCUS: u8 = 1;
const UNSEEN_MENU_BAR: u8 = 2;

unsafe fn start_unseen_activity() {
    let (options, reason) = match UNSEEN_KIND.load(Ordering::Acquire) {
        UNSEEN_NO_FOCUS => (ACTIVITY_USER_INITIATED, "makepad no-focus instance"),
        UNSEEN_MENU_BAR => (ACTIVITY_USER_INITIATED_ALLOWING_IDLE_SYSTEM_SLEEP, "makepad menu-bar app at work"),
        _ => return,
    };
    if UNSEEN.load(Ordering::Acquire) != 0 {
        return;
    }
    let info: ObjcId = msg_send![class!(NSProcessInfo), processInfo];
    let token: ObjcId = msg_send![info, beginActivityWithOptions: options reason: str_to_nsstring(reason)];
    let () = msg_send![token, retain];
    if UNSEEN.compare_exchange(0, token as usize, Ordering::AcqRel, Ordering::Acquire).is_err() {
        let () = msg_send![info, endActivity: token];
        let () = msg_send![token, release];
    }
}

/// Ends the activity [`begin_unseen_activity`] holds, from any thread: before the process execs
/// itself in place. The power assertion behind it is the pid's, which an exec keeps, so powerd
/// never sees it end, and the next image begins its own: each self-update of devhub's master left
/// one more (28 in a day, 11-13).
pub fn end_unseen_activity() {
    let token = UNSEEN.swap(0, Ordering::AcqRel) as ObjcId;
    if token != nil {
        unsafe {
            let info: ObjcId = msg_send![class!(NSProcessInfo), processInfo];
            let () = msg_send![info, endActivity: token];
            let () = msg_send![token, release];
        }
    }
}

/// Begins the activity again after [`end_unseen_activity`] when the exec did not happen.
pub fn resume_unseen_activity() {
    unsafe { start_unseen_activity() }
}

/// Foundation `NSActivityIdleSystemSleepDisabled` (`1ULL << 20`), and
/// `NSActivityUserInitiatedAllowingIdleSystemSleep` with and without it (`NSActivityUserInitiated`).
const ACTIVITY_IDLE_SYSTEM_SLEEP_DISABLED: u64 = 1 << 20;
const ACTIVITY_USER_INITIATED_ALLOWING_IDLE_SYSTEM_SLEEP: u64 = 0x00FFFFFF;
const ACTIVITY_USER_INITIATED: u64 = ACTIVITY_USER_INITIATED_ALLOWING_IDLE_SYSTEM_SLEEP | ACTIVITY_IDLE_SYSTEM_SLEEP_DISABLED;

extern "C" {
    /// libobjc: the hook called with an exception object before it is thrown. The only place that
    /// still sees the reason when the unwind later meets a Rust frame and aborts.
    #[link_name = "objc_setExceptionPreprocessor"]
    fn objc_set_exception_preprocessor(f: extern "C" fn(ObjcId) -> ObjcId) -> Option<extern "C" fn(ObjcId) -> ObjcId>;
}

unsafe fn objc_text(obj: ObjcId) -> String {
    if obj.is_null() {
        return String::new();
    }
    let utf8: *const std::os::raw::c_char = msg_send![obj, UTF8String];
    if utf8.is_null() {
        return String::new();
    }
    std::ffi::CStr::from_ptr(utf8).to_string_lossy().into_owned()
}

extern "C" fn log_objc_exception(exception: ObjcId) -> ObjcId {
    unsafe {
        let name: ObjcId = msg_send![exception, name];
        let reason: ObjcId = msg_send![exception, reason];
        eprintln!("makepad-hal: ObjC exception {}: {}", objc_text(name), objc_text(reason));
        let symbols: ObjcId = msg_send![exception, callStackSymbols];
        if !symbols.is_null() {
            let count: u64 = msg_send![symbols, count];
            for i in 0..count.min(16) {
                let line: ObjcId = msg_send![symbols, objectAtIndex: i];
                eprintln!("    {}", objc_text(line));
            }
        }
    }
    exception
}

/// The process is about to end: every visible window is ordered out and the window server told
/// NOW (`CATransaction flush`), so a closed window disappears while exit work runs.
/// MAKEPAD_EXIT_TRACE=1 prints the ms from the close/quit request to this point.
pub fn windows_gone_before_exit() {
    unsafe {
        let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
        let windows: ObjcId = msg_send![ns_app, windows];
        let count: usize = msg_send![windows, count];
        let mut ordered_out = 0;
        for i in 0..count {
            let window: ObjcId = msg_send![windows, objectAtIndex: i];
            let visible: BOOL = msg_send![window, isVisible];
            if visible == YES {
                let () = msg_send![window, orderOut: nil];
                ordered_out += 1;
            }
        }
        let () = msg_send![class!(CATransaction), flush];
        if relax_api::env::var_os("MAKEPAD_EXIT_TRACE").is_some() {
            let since = EXIT_REQUESTED.lock().ok().and_then(|t| *t).map(|t: std::time::Instant| t.elapsed().as_secs_f64() * 1e3);
            eprintln!("makepad-exit: windows gone ({} ordered out, {} already closed) {} ms after the close/quit request", ordered_out, count - ordered_out, since.map_or("?".to_string(), |ms| format!("{:.1}", ms)));
        }
    }
}

// ------------------------------------------------------------------ NSEvents

/// The window an NSEvent belongs to. Foreign windows land in this event loop too (the screen
/// capture overlay among them) and their delegates carry no window pointer: `None`.
unsafe fn window_of_ns_event(event: ObjcId) -> Option<&'static Win> {
    let window: ObjcId = msg_send![event, window];
    if window == nil {
        return None;
    }
    let delegate: ObjcId = msg_send![window, delegate];
    if delegate == nil {
        return None;
    }
    (*delegate).class().instance_variable("macos_window_ptr")?;
    let ptr: *mut c_void = *(*delegate).get_ivar("macos_window_ptr");
    Some(&*(ptr as *const Win))
}

unsafe fn process_ns_event(event: ObjcId) {
    let a = app();
    let kind: NSEventType = msg_send![event, type];
    // sendEvent routes native input itself. The post-dispatch Makepad forwarding below must
    // not duplicate a web view's keys, paste, scroll or magnify in the surrounding UI.
    // Decide before dispatch: Tab may change first responder while this event is delivered.
    let native_input = match kind {
        NSEventType::NSKeyDown | NSEventType::NSKeyUp | NSEventType::NSFlagsChanged => {
            key_window(event).is_some_and(|win| super::super::media::web_state::window_owns_focus(win.window))
        }
        NSEventType::NSScrollWheel | NSEventType::NSEventTypeMagnify => {
            window_of_ns_event(event).is_some_and(|win| {
                let point: NSPoint = msg_send![event, locationInWindow];
                let local: NSPoint = msg_send![win.view, convertPoint: point fromView: nil];
                super::super::media::layers::hit_test(win.view, local, nil).is_some_and(|hit| hit != nil && hit != win.view)
            })
        }
        _ => false,
    };
    // the receiving view records how its input context handled this event: marked text in
    // another view (or an inactive IME) must not consume it
    if !native_input && matches!(kind, NSEventType::NSKeyDown) {
        a.ime.borrow_mut().begin_key_down();
    }
    // cleared so we can tell after `sendEvent:` whether the main menu took this event as a key
    // equivalent
    a.menu_command_fired.set(false);
    let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
    let () = msg_send![ns_app, sendEvent: event];
    if kind as u64 == 21 || native_input {
        return;
    }
    match kind {
        NSEventType::NSKeyUp => {
            let native_key: u16 = msg_send![event, keyCode];
            let held = a.held_keys.borrow_mut().remove(&native_key);
            if !a.ime.borrow_mut().key_up(native_key) {
                return;
            }
            if let (Some(key), Some(win)) = (held.or_else(|| keys::get_event_keycode(event)), key_window(event)) {
                win.key(key.to_index(), false, keys::event_mods(event), false);
            }
        }
        NSEventType::NSKeyDown => {
            let native_key: u16 = msg_send![event, keyCode];
            let repeat: bool = msg_send![event, isARepeat];
            let forward = a.ime.borrow_mut().end_key_down(native_key, repeat);
            if a.menu_command_fired.get() || !forward {
                // an IME-owned press (Escape release included) must not dismiss a containing modal
                return;
            }
            let (Some(key), Some(win)) = (keys::get_event_keycode(event), key_window(event)) else { return };
            a.held_keys.borrow_mut().insert(native_key, key);
            let mods = keys::event_mods(event);
            if (mods & (input::MOD_LOGO | input::MOD_CONTROL)) != 0 && key == makepad_key_code::KeyCode::KeyV {
                // the paste chord: the pasteboard's text arrives as an event, ahead of the key
                let string: ObjcId = msg_send![a.pasteboard.get(), stringForType: NSStringPboardType];
                if string != nil {
                    win.paste(&nsstring_to_string(string));
                }
            }
            win.key(key.to_index(), repeat, mods, true);
        }
        NSEventType::NSFlagsChanged => {
            let mods = keys::event_mods(event);
            let last = a.last_key_mod.replace(mods);
            let Some(win) = key_window(event) else { return };
            for (bit, key) in [
                (input::MOD_SHIFT, makepad_key_code::KeyCode::Shift),
                (input::MOD_ALT, makepad_key_code::KeyCode::Alt),
                (input::MOD_LOGO, makepad_key_code::KeyCode::Logo),
                (input::MOD_CONTROL, makepad_key_code::KeyCode::Control),
            ] {
                if (last & bit) != (mods & bit) {
                    win.key(key.to_index(), false, mods, mods & bit != 0);
                }
            }
        }
        NSEventType::NSScrollWheel => {
            let Some(win) = window_of_ns_event(event) else { return };
            let point: NSPoint = msg_send![event, locationInWindow];
            win.set_pointer(win.view_point(point));
            let (delta, precise, phase) = keys::event_scroll(event);
            win.scroll(delta, keys::event_mods(event), precise, phase);
        }
        NSEventType::NSEventTypeMagnify => {
            let Some(win) = window_of_ns_event(event) else { return };
            let point: NSPoint = msg_send![event, locationInWindow];
            win.set_pointer(win.view_point(point));
            // `magnification` is the change since the previous magnify event; a cancelled
            // gesture ends like a lifted one: the zoom stays where it got
            let magnification: f64 = msg_send![event, magnification];
            let phase_bits: u64 = msg_send![event, phase];
            let phase = if phase_bits & ((1 << 0) | (1 << 5)) != 0 {
                input::pinch::BEGIN
            } else if phase_bits & ((1 << 3) | (1 << 4)) != 0 {
                input::pinch::END
            } else {
                input::pinch::UPDATE
            };
            win.pinch(1.0 + magnification, phase, keys::event_mods(event));
        }
        _ => (),
    }
}

/// The window key events go to: the event's own, else the key window, else the first live one.
unsafe fn key_window(event: ObjcId) -> Option<&'static Win> {
    if let Some(win) = window_of_ns_event(event) {
        return Some(win);
    }
    let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
    let key: ObjcId = msg_send![ns_app, keyWindow];
    let windows = app().windows.borrow();
    windows.iter().copied().find(|w| !w.retired.get() && w.window == key).or_else(|| windows.iter().copied().find(|w| !w.retired.get()))
}

// ------------------------------------------------------------------ App methods

impl App {
    pub fn classes(&self) -> &Classes {
        self.classes.get().expect("shell classes")
    }

    pub fn add_window(&self, win: &'static Win) {
        self.windows.borrow_mut().push(win);
    }

    /// A window is gone (closing or closed): its display link and fallback timer go with it.
    pub fn window_gone(&self, win: &Win) {
        unsafe {
            let link = win.link.replace(nil);
            if link != nil {
                let () = msg_send![link, invalidate];
                let () = msg_send![link, release];
            }
            // SAFETY: swapped out before its one release; a tick still on its way finds no window
            // with this link, and its context (`cv_tick`) lives as long as the leaked `Win`
            let cv_link = win.cv_link.replace(std::ptr::null_mut());
            if !cv_link.is_null() {
                CVDisplayLinkStop(cv_link);
                CVDisplayLinkRelease(cv_link);
            }
            let timer = win.fallback.replace(nil);
            if timer != nil {
                let () = msg_send![timer, invalidate];
            }
        }
        win.want_frame.set(false);
    }

    pub(super) fn window_view(&self, sid: u32, id: Id) -> Option<ObjcId> {
        self.find(sid, id).map(|w| w.view)
    }

    pub(super) fn a11y_view(&self, key: u64) -> Option<ObjcId> {
        self.windows.borrow().iter().find(|w| !w.retired.get()
            && crate::a11y::window_key(w.sid.get(), w.id.get().index) == key).map(|w| w.view)
    }

    fn find(&self, sid: u32, id: Id) -> Option<&'static Win> {
        self.windows.borrow().iter().copied().find(|w| !w.retired.get()
            && ((w.sid.get() == sid && w.id.get() == id) || (w.owner_sid == sid && w.owner_id == id)))
    }

    pub fn first_window(&self) -> Option<&'static Win> {
        self.first_live()
    }

    fn first_live(&self) -> Option<&'static Win> {
        self.windows.borrow().iter().copied().find(|w| !w.retired.get())
    }

    /// `applicationShouldTerminate:`: each session with a window or a tray is asked to quit; true when
    /// there is anyone to ask (the termination is held until the app quits or cancels it).
    pub fn ask_sessions_to_quit(&self) -> bool {
        let mut sids: Vec<u32> = self.windows.borrow().iter().filter(|w| !w.retired.get()).map(|w| w.sid.get()).collect();
        // a tray app without a window is asked too
        sids.extend(super::tray::sessions());
        sids.sort();
        sids.dedup();
        for sid in &sids {
            Shared::global().push(*sid, |q| q.lifecycle(lifecycle::QUIT_REQUESTED));
        }
        !sids.is_empty()
    }

    /// Files and URLs the OS asks the app to open go to the newest session.
    pub fn send_app_open(&self, items: &[(u32, String)]) {
        let Some(sid) = self.windows.borrow().iter().rev().find(|w| !w.retired.get()).map(|w| w.sid.get()).or(Some(self.menu_sid.get()).filter(|s| *s != 0)) else { return };
        let list: Vec<(u32, &str)> = items.iter().map(|(k, s)| (*k, s.as_str())).collect();
        let payload = pack_drag_items(&list);
        Shared::global().push(sid, |q| q.app_open(items.len() as u32, &payload));
    }

    pub fn menu_command(&self, cmd: u64) {
        self.menu_command_fired.set(true);
        let sid = self.menu_sid.get();
        if sid != 0 {
            Shared::global().push(sid, |q| q.menu_cmd(cmd));
        }
    }

    /// The first pointer motion of a window brings the app to the front, as a launch from a
    /// terminal or by an agent otherwise stays behind: activation goes through the Dock, which
    /// macOS lets take the focus from another app. A no-focus process never does.
    /// A restarted run whose old window was not key: no pointer motion takes the focus.
    pub fn focus_hack_done(&self) {
        self.focus_hack_ran.set(true);
    }

    pub fn startup_focus_hack(&self) {
        // a launch the person asked to see is raised without the focus: their click takes it,
        // not a pointer passing over the raised window (keys typed elsewhere then went to it)
        if self.focus_hack_ran.replace(true) || !focus_allowed() || shown_for_person() {
            return;
        }
        activate_through_dock();
    }

    pub fn marked_text_attributes(&self) -> ObjcId {
        if self.marked_attributes.get() == nil {
            unsafe {
                let names = [str_to_nsstring("NSMarkedClauseSegment"), str_to_nsstring("NSGlyphInfo")];
                let array: ObjcId = msg_send![class!(NSArray), arrayWithObjects: names.as_ptr() count: names.len()];
                let () = msg_send![array, retain];
                self.marked_attributes.set(array);
            }
        }
        self.marked_attributes.get()
    }

    pub fn ime_composition_changed(&self, view: usize) {
        self.ime.borrow_mut().composition_changed(view);
    }
    pub fn ime_command(&self, view: usize, cancel: bool) {
        self.ime.borrow_mut().command(view, cancel);
    }
    pub fn ime_begin_input_context(&self, view: usize, marked: bool) {
        self.ime.borrow_mut().begin_input_context(view, marked);
    }
    pub fn ime_end_input_context(&self, view: usize, handled: bool, marked: bool) {
        self.ime.borrow_mut().end_input_context(view, handled, marked);
    }

    // ---- cursor

    /// The NSCursor of the current cursor (cached and retained: AppKit must never be handed one
    /// we do not own), and which cursor it is.
    pub fn current_cursor_object(&self) -> (u32, ObjcId) {
        let which = self.cursor.get();
        let mut cursors = self.cursors.borrow_mut();
        let id = *cursors.entry(which).or_insert_with(|| {
            let id = load_cursor(which);
            if !id.is_null() {
                unsafe {
                    let _: ObjcId = msg_send![id, retain];
                }
            }
            id
        });
        (which, id)
    }

    fn set_cursor(&self, which: u32) {
        if self.cursor.replace(which) != which {
            for win in self.windows.borrow().iter().filter(|w| !w.retired.get()) {
                unsafe {
                    let _: () = msg_send![win.window, invalidateCursorRectsForView: win.view];
                }
            }
            // Cursor rects don't apply while a mouse button is held, so a visible cursor requested
            // then, and the first one requested after the release, is set directly.
            unsafe {
                let buttons: u64 = msg_send![class!(NSEvent), pressedMouseButtons];
                if buttons != 0 || self.cursor_set_directly.get() {
                    let (current, native) = self.current_cursor_object();
                    if current != cursor::HIDDEN && !native.is_null() {
                        let _: () = msg_send![native, set];
                        self.cursor_set_directly.set(buttons != 0);
                    }
                }
            }
        }
    }

    // ---- pointer lock

    /// Applies or suspends the lock's PHYSICAL effects, in the proven order. Enable: hide, warp to
    /// the window's centre (while still associated: warping a disassociated cursor stalls event
    /// delivery), disassociate. Disable: re-associate, unhide.
    fn apply_pointer_lock_effects(&self, on: bool, win: Option<&Win>) {
        // only an ACTIVE app may take the user's pointer: a bridge-driven, unfocused instance
        // must never hide and pin the cursor the user is using elsewhere
        if on {
            let active: bool = unsafe {
                let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
                msg_send![ns_app, isActive]
            };
            if !active {
                self.lock_applied.set(false);
                return;
            }
        }
        if self.lock_applied.get() == on {
            return;
        }
        self.lock_applied.set(on);
        // after every CGWarpMouseCursorPosition macOS suppresses local hardware mouse events for
        // 0.25 s by default: moving locked mouse had rolling windows where clicks reached no app
        unsafe {
            let _ = CGSetLocalEventsSuppressionInterval(0.0);
        }
        self.virtual_mouse.set(None);
        unsafe {
            if on {
                let () = msg_send![class!(NSCursor), hide];
                let target = win.or_else(|| self.first_live());
                if let Some(win) = target {
                    let frame: NSRect = msg_send![win.window, frame];
                    // pin mid-way into the window's portion on the PRIMARY screen: never the seam
                    // or an edge pixel (a cursor frozen on the screen edge has its clicks eaten)
                    let screens: ObjcId = msg_send![class!(NSScreen), screens];
                    let primary: ObjcId = msg_send![screens, firstObject];
                    let visible: NSRect = if primary != nil { msg_send![primary, visibleFrame] } else { frame };
                    let lo_x = frame.origin.x.max(visible.origin.x);
                    let hi_x = (frame.origin.x + frame.size.width).min(visible.origin.x + visible.size.width);
                    let lo_y = frame.origin.y.max(visible.origin.y);
                    let hi_y = (frame.origin.y + frame.size.height).min(visible.origin.y + visible.size.height);
                    let gx = if lo_x < hi_x { (lo_x + hi_x) * 0.5 } else { frame.origin.x + frame.size.width * 0.5 };
                    let gy = if lo_y < hi_y { (lo_y + hi_y) * 0.5 } else { frame.origin.y + frame.size.height * 0.5 };
                    let sframe: NSRect = msg_send![primary, frame];
                    let _ = CGWarpMouseCursorPosition(NSPoint { x: gx, y: sframe.size.height - gy });
                    self.lock_pin.set(Some([gx, gy]));
                }
                CGAssociateMouseAndMouseCursorPosition(0);
            } else {
                CGAssociateMouseAndMouseCursorPosition(1);
                let () = msg_send![class!(NSCursor), unhide];
            }
        }
    }

    pub fn pointer_locked(&self) -> bool {
        self.locked.get()
    }

    /// Focus gained: macOS re-associates the cursor on deactivation, so a locked pointer
    /// re-applies its physical lock.
    pub fn focus_gained(&self) {
        if self.locked.get() {
            self.apply_pointer_lock_effects(true, None);
        }
    }

    /// Focus left the window: the lock is suspended, then released altogether. A lock held past
    /// focus loss left the user with no mouse; the game re-locks on its next click.
    pub fn focus_lost(&self, _win: &Win) {
        if self.locked.get() {
            self.apply_pointer_lock_effects(false, None);
        }
        if self.locked.get() || self.lock_applied.get() {
            self.locked.set(false);
            self.lock_applied.set(false);
            self.lock_pin.set(None);
            self.pin_restore.set(None);
            self.pin_mode.set(false);
            self.apply_pointer_lock_effects(false, None);
        }
    }

    /// The pointer-lock transform every mouse move takes. Under a scrub pin the delta integrates
    /// into an unbounded virtual position (the drag owner needs continuous positions); under a
    /// game lock the position stays pinned and the motion rides the delta.
    pub fn locked_mouse_transform(&self, raw: [f64; 2], delta: [f64; 2], seed: [f64; 2]) -> ([f64; 2], [f64; 2]) {
        if !self.locked.get() {
            return (raw, [0.0, 0.0]);
        }
        if self.pin_mode.get() {
            let mut v = self.virtual_mouse.get().unwrap_or(seed);
            v[0] += delta[0];
            v[1] += delta[1];
            self.virtual_mouse.set(Some(v));
            (v, delta)
        } else {
            (self.virtual_mouse.get().unwrap_or_else(|| {
                self.virtual_mouse.set(Some(seed));
                seed
            }), delta)
        }
    }

    /// Widget-scoped pointer pin (value scrubbing): the lock machinery, but the cursor pins AT ITS
    /// CURRENT POSITION and is restored there on release.
    fn set_pointer_pin(&self, on: bool) {
        unsafe {
            if on {
                if self.locked.get() || self.lock_applied.get() {
                    return; // an FPS-style lock already holds the pointer
                }
                let _ = CGSetLocalEventsSuppressionInterval(0.0);
                self.virtual_mouse.set(None);
                self.locked.set(true);
                self.lock_applied.set(true);
                self.pin_mode.set(true);
                let loc: NSPoint = msg_send![class!(NSEvent), mouseLocation];
                self.lock_pin.set(Some([loc.x, loc.y]));
                self.pin_restore.set(Some([loc.x, loc.y]));
                let () = msg_send![class!(NSCursor), hide];
                CGAssociateMouseAndMouseCursorPosition(0);
            } else {
                if !self.locked.get() && !self.lock_applied.get() {
                    self.pin_restore.set(None);
                    return;
                }
                self.locked.set(false);
                self.lock_applied.set(false);
                self.pin_mode.set(false);
                self.lock_pin.set(None);
                CGAssociateMouseAndMouseCursorPosition(1);
                if let Some(restore) = self.pin_restore.take() {
                    let screens: ObjcId = msg_send![class!(NSScreen), screens];
                    let primary: ObjcId = msg_send![screens, firstObject];
                    let sframe: NSRect = msg_send![primary, frame];
                    let _ = CGWarpMouseCursorPosition(NSPoint { x: restore[0], y: sframe.size.height - restore[1] });
                }
                let () = msg_send![class!(NSCursor), unhide];
            }
        }
    }

    /// The physical button-up ends a scrub pin at the platform layer.
    pub fn end_pin_on_release(&self) {
        if self.pin_mode.get() {
            self.set_pointer_pin(false);
        }
    }

    /// Per frame while locked: force the hardware cursor back onto the pin and re-assert the
    /// disassociation. Never while the app is inactive.
    fn repin_pointer(&self) {
        if !self.locked.get() || !self.lock_applied.get() {
            return;
        }
        let active: bool = unsafe {
            let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            msg_send![ns_app, isActive]
        };
        let Some(pin) = self.lock_pin.get() else { return };
        if !active {
            return;
        }
        unsafe {
            let loc: NSPoint = msg_send![class!(NSEvent), mouseLocation];
            let drift = (loc.x - pin[0]).abs() + (loc.y - pin[1]).abs();
            if drift > 2.0 {
                let screens: ObjcId = msg_send![class!(NSScreen), screens];
                let primary: ObjcId = msg_send![screens, firstObject];
                let sframe: NSRect = msg_send![primary, frame];
                let _ = CGWarpMouseCursorPosition(NSPoint { x: pin[0], y: sframe.size.height - pin[1] });
                CGAssociateMouseAndMouseCursorPosition(0);
            }
        }
    }
}

fn load_cursor(which: u32) -> ObjcId {
    match which {
        cursor::ARROW | cursor::DEFAULT | cursor::HIDDEN => load_native_cursor("arrowCursor"),
        cursor::HAND => load_native_cursor("pointingHandCursor"),
        cursor::TEXT => load_native_cursor("IBeamCursor"),
        cursor::NOT_ALLOWED => load_native_cursor("operationNotAllowedCursor"),
        cursor::CROSSHAIR => load_native_cursor("crosshairCursor"),
        cursor::GRAB => load_native_cursor("openHandCursor"),
        cursor::GRABBING => load_native_cursor("closedHandCursor"),
        cursor::E_RESIZE => load_native_cursor("resizeRightCursor"),
        cursor::N_RESIZE => load_native_cursor("resizeUpCursor"),
        cursor::W_RESIZE => load_native_cursor("resizeLeftCursor"),
        cursor::S_RESIZE => load_native_cursor("resizeDownCursor"),
        cursor::NE_RESIZE => load_frame_resize_cursor(1 | 8, "_windowResizeNorthEastCursor"),
        cursor::NW_RESIZE => load_frame_resize_cursor(1 | 2, "_windowResizeNorthWestCursor"),
        cursor::SE_RESIZE => load_frame_resize_cursor(4 | 8, "_windowResizeSouthEastCursor"),
        cursor::SW_RESIZE => load_frame_resize_cursor(4 | 2, "_windowResizeSouthWestCursor"),
        cursor::EW_RESIZE | cursor::COL_RESIZE => load_native_cursor("resizeLeftRightCursor"),
        cursor::NS_RESIZE | cursor::ROW_RESIZE => load_native_cursor("resizeUpDownCursor"),
        cursor::HELP => load_undocumented_cursor("_helpCursor"),
        cursor::NESW_RESIZE => load_frame_resize_cursor(1 | 8, "_windowResizeNorthEastSouthWestCursor"),
        cursor::NWSE_RESIZE => load_frame_resize_cursor(4 | 8, "_windowResizeNorthWestSouthEastCursor"),
        // the wrong semantics for `Wait`, but what Safari and Chrome use
        cursor::WAIT => load_undocumented_cursor("busyButClickableCursor"),
        cursor::MOVE => load_webkit_cursor("move"),
        // the cursors macOS has no counterpart for
        _ => load_native_cursor("arrowCursor"),
    }
}

fn load_native_cursor(cursor_name: &str) -> ObjcId {
    let sel = Sel::register(cursor_name);
    unsafe { msg_send![class!(NSCursor), performSelector: sel] }
}

fn load_undocumented_cursor(cursor_name: &str) -> ObjcId {
    unsafe {
        let class = class!(NSCursor);
        let sel = Sel::register(cursor_name);
        let available: BOOL = msg_send![class, respondsToSelector: sel];
        if available == YES {
            let id: ObjcId = msg_send![class, performSelector: sel];
            if !id.is_null() {
                return id;
            }
        }
        load_native_cursor("arrowCursor")
    }
}

fn load_frame_resize_cursor(position: usize, legacy_name: &str) -> ObjcId {
    unsafe {
        let class = class!(NSCursor);
        let available: BOOL = msg_send![class, respondsToSelector: sel!(frameResizeCursorFromPosition:inDirections:)];
        if available == YES {
            // public since macOS 15: NSCursorFrameResizeDirectionsAll = 3
            let id: ObjcId = msg_send![class, frameResizeCursorFromPosition: position inDirections: 3usize];
            if !id.is_null() {
                return id;
            }
        }
    }
    load_undocumented_cursor(legacy_name)
}

fn load_webkit_cursor(cursor_name_str: &str) -> ObjcId {
    unsafe {
        static CURSOR_ROOT: &str = "/System/Library/Frameworks/ApplicationServices.framework/Versions/A/Frameworks/HIServices.framework/Versions/A/Resources/cursors";
        let cursor_root = str_to_nsstring(CURSOR_ROOT);
        let cursor_name = str_to_nsstring(cursor_name_str);
        let cursor_path: ObjcId = msg_send![cursor_root, stringByAppendingPathComponent: cursor_name];
        let pdf_path: ObjcId = msg_send![cursor_path, stringByAppendingPathComponent: str_to_nsstring("cursor.pdf")];
        let info_path: ObjcId = msg_send![cursor_path, stringByAppendingPathComponent: str_to_nsstring("info.plist")];
        let ns_image: ObjcId = msg_send![class!(NSImage), alloc];
        let ns_image: ObjcId = msg_send![ns_image, initByReferencingFile: pdf_path];
        let info: ObjcId = msg_send![class!(NSDictionary), dictionaryWithContentsOfFile: info_path];
        if ns_image == nil || info == nil {
            return load_native_cursor("arrowCursor");
        }
        let x: ObjcId = msg_send![info, valueForKey: str_to_nsstring("hotx")];
        let y: ObjcId = msg_send![info, valueForKey: str_to_nsstring("hoty")];
        let point = NSPoint { x: msg_send![x, doubleValue], y: msg_send![y, doubleValue] };
        let cursor: ObjcId = msg_send![class!(NSCursor), alloc];
        msg_send![cursor, initWithImage: ns_image hotSpot: point]
    }
}

// ------------------------------------------------------------------ ops

fn apply(op: Op) {
    match op {
        Op::Host(f) => f(),
        Op::Lend { host, session, alias } => {
            if let Some(win) = app().windows.borrow().iter().find(|w| w.owner_sid == crate::session::HOST && w.owner_id == host && !w.retired.get()) {
                win.lend(session, alias);
            }
        }
        Op::Reveal => {
            for win in app().windows.borrow().iter().filter(|w| !w.retired.get()) {
                unsafe {
                    let () = msg_send![win.window, setAlphaValue: 1.0f64];
                    let () = msg_send![win.window, setIgnoresMouseEvents: NO];
                }
            }
        }
        Op::CloseSession(sid) => {
            let windows: Vec<&'static Win> = app().windows.borrow().iter().copied().filter(|w| w.sid.get() == sid).collect();
            for win in windows {
                win.close_silently();
            }
            if app().menu_sid.get() == sid {
                app().menu_sid.set(0);
            }
            super::tray::session_closed(sid);
        }
        Op::Cmd(sid, cmd, taken) => command(sid, cmd, taken),
    }
}

fn command(sid: u32, cmd: OsCmd, taken: u64) {
    let a = app();
    let window_of = |id: Id| a.find(sid, id);
    match cmd {
        OsCmd::WindowCreate { id, kind, parent, geom } => {
            launch_ui_started();
            let parent = if parent.is_none() { None } else { window_of(parent) };
            let win = Win::create(sid, id, kind, parent, geom);
            // the window exists: the app hears of its geometry, and may ask for frames
            win.send_geom();
        }
        OsCmd::WindowClose { id } => {
            if let Some(win) = window_of(id) {
                // (session 0 is the host: `makepad run` closes the window it lent the app when its
                // run ends, and says why)
                if !win.popup && !win.dropdown && !win.notice {
                    eprintln!("makepad-hal: window {} closes: session {sid}{} closed it", id.index, if sid == 0 { " (the host)" } else { "" });
                }
                win.close_sent.set(true);
                unsafe {
                    let () = msg_send![win.window, close];
                }
            }
        }
        OsCmd::WindowGeom { id, geom } => {
            if let Some(win) = window_of(id) {
                win.set_geom(geom);
                win.send_geom();
            }
        }
        OsCmd::WindowState { id, state } => {
            if let Some(win) = window_of(id) {
                win.set_state(state);
            }
        }
        OsCmd::WindowTitle { id, title } => {
            if let Some(win) = window_of(id) {
                win.set_title(&title);
            }
        }
        OsCmd::WindowVisuals { id, visuals, params } => {
            if let Some(win) = window_of(id) {
                win.set_visuals(visuals, params[0]);
            }
        }
        OsCmd::WindowTopmost { id, on } => {
            if let Some(win) = window_of(id) {
                win.set_topmost(on);
            }
        }
        OsCmd::WindowButtons { id, show } => {
            if let Some(win) = window_of(id) {
                win.set_buttons_visible(show);
            }
        }
        OsCmd::WindowButtonsCenter { id, y_center } => {
            if let Some(win) = window_of(id) {
                win.center_window_buttons(y_center as f64);
            }
        }
        OsCmd::WindowDpiOverride { id, dpi_override } => {
            if let Some(win) = window_of(id) {
                win.set_dpi_override(dpi_override);
            }
        }
        OsCmd::Cursor { cursor, .. } => a.set_cursor(cursor),
        OsCmd::PointerLock { id, mode } => {
            let win = window_of(id);
            match mode {
                pointer_lock::LOCK => {
                    a.locked.set(true);
                    a.apply_pointer_lock_effects(true, win);
                }
                pointer_lock::UNLOCK => {
                    a.locked.set(false);
                    a.apply_pointer_lock_effects(false, win);
                }
                pointer_lock::PIN => a.set_pointer_pin(true),
                pointer_lock::UNPIN => a.set_pointer_pin(false),
                pointer_lock::REPIN => a.repin_pointer(),
                _ => {}
            }
        }
        OsCmd::ShowInDock { on } => unsafe {
            let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            let policy = if on { NSApplicationActivationPolicy::NSApplicationActivationPolicyRegular } else { NSApplicationActivationPolicy::NSApplicationActivationPolicyAccessory };
            let () = msg_send![ns_app, setActivationPolicy: policy as i64];
        },
        OsCmd::AppBadge { label } => unsafe {
            let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            let tile: ObjcId = msg_send![ns_app, dockTile];
            let () = msg_send![tile, setBadgeLabel: label.as_deref().map_or(nil, str_to_nsstring)];
            let () = msg_send![tile, display];
        },
        OsCmd::RequestAttention => unsafe {
            const NS_INFORMATIONAL_REQUEST: i64 = 10;
            let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            let _: i64 = msg_send![ns_app, requestUserAttention: NS_INFORMATIONAL_REQUEST];
        },
        // `setAppearance:` lays each window's titlebar out again before it returns
        OsCmd::NativeAppearance { value } => unsafe {
            let appearance: ObjcId = match value {
                native_appearance::LIGHT => msg_send![class!(NSAppearance), appearanceNamed: NSAppearanceNameAqua],
                native_appearance::DARK => msg_send![class!(NSAppearance), appearanceNamed: NSAppearanceNameDarkAqua],
                _ => nil,
            };
            let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            let () = msg_send![ns_app, setAppearance: appearance];
        },
        OsCmd::ActivateApp => unsafe {
            // a process launched to stay out of the user's way stays out
            if !focus_allowed() {
                return;
            }
            a.focus_hack_done();
            activate_app();
            // its windows on screen, a minimised one back; a hidden one stays hidden (a tray app's
            // closed window, its dismissed dropdown)
            let windows: Vec<&'static Win> = a.windows.borrow().iter().copied().filter(|w| !w.retired.get()).collect();
            for win in windows {
                let miniaturized: BOOL = msg_send![win.window, isMiniaturized];
                let visible: BOOL = msg_send![win.window, isVisible];
                if miniaturized != NO {
                    let () = msg_send![win.window, deminiaturize: nil];
                } else if visible != NO {
                    let () = msg_send![win.window, orderFrontRegardless];
                }
            }
        },
        // ActivateApp's rules, for one window (`Win::activate`)
        OsCmd::ActivateWindow { id, .. } => {
            if !focus_allowed() {
                return;
            }
            if let Some(win) = window_of(id) {
                a.focus_hack_done();
                win.activate();
            }
        }
        OsCmd::ImeShow { id, area, config } => {
            use input::ime_config::{SECURE, SYNCED};
            if let Some(win) = window_of(id) {
                win.set_ime(true, config & (SYNCED | SECURE) == SYNCED, area.map(|v| v as f64));
            }
        }
        OsCmd::ImeHide { id } => {
            if let Some(win) = window_of(id) {
                win.set_ime(false, false, [0.0; 4]);
            }
        }
        OsCmd::ImeSync { id, selection, composition, text } => {
            if let Some(win) = window_of(id) {
                win.sync_ime(&text, selection, composition, taken);
            }
        }
        OsCmd::AppIcon { w, h, rgba } => set_application_icon(w, h, &rgba),
        OsCmd::SelectionSet { .. } | OsCmd::ShareText { .. } | OsCmd::ClipboardActions { .. } | OsCmd::ChromelessWhenMax { .. } | OsCmd::MobileUi { .. } | OsCmd::BackUnhandled | OsCmd::SelectionHandles { .. } => {}
        OsCmd::ClipRead { req, .. } => {
            let content = super::clipboard::read().pack();
            Shared::global().push(sid, |q| {
                q.payload_size(content.len() as u32);
                q.clipboard(req, true, &content);
            });
        }
        OsCmd::ClipSet { data } => unsafe {
            let pasteboard = a.pasteboard.get();
            let mut types = vec![NSStringPboardType];
            let html = str_to_nsstring("public.html");
            let markdown = str_to_nsstring("net.daringfireball.markdown");
            if !data.html.is_empty() { types.push(html); }
            if !data.markdown.is_empty() { types.push(markdown); }
            let array: ObjcId = msg_send![class!(NSArray), arrayWithObjects: types.as_ptr() count: types.len()];
            let () = msg_send![pasteboard, declareTypes: array owner: nil];
            let () = msg_send![pasteboard, setString: str_to_nsstring(&data.text) forType: NSStringPboardType];
            if !data.html.is_empty() {
                let () = msg_send![pasteboard, setString: str_to_nsstring(&data.html) forType: html];
            }
            if !data.markdown.is_empty() {
                let () = msg_send![pasteboard, setString: str_to_nsstring(&data.markdown) forType: markdown];
            }
        },
        OsCmd::DragStart { id, items, image } => {
            if let Some(win) = window_of(id) {
                if !win.start_external_drag(&items, image.as_ref()) {
                    eprintln!("[hal] could not start external file drag");
                    // a native session ends with its source callback; a rejected start needs the
                    // same completion signal so application gesture guards recover at once
                    win.drag_drop([-100000.0, -100000.0], false, &[]);
                }
            }
        }
        OsCmd::MenuSet { items } => {
            a.menu_sid.set(sid);
            update_menu(&items);
        }
        OsCmd::TraySet { tray, w, h, flags, alpha, tooltip, items } => super::tray::set(sid, tray, w, h, flags, &alpha, &tooltip, &items),
        OsCmd::WindowAtCorner { id, corner, w, h, margin } => {
            if let Some(win) = window_of(id) {
                win.show_at_corner(corner, w, h, margin);
            }
        }
        OsCmd::WindowAtTray { id, tray, w, h } => {
            if let Some(win) = window_of(id) {
                super::tray::window_at(sid, win, tray, w, h);
            }
        }
        OsCmd::TrayRemove { tray } => super::tray::remove(sid, tray),
        OsCmd::NotifyPost { id, title, body } => super::notify::post(sid, id, &title, &body),
        OsCmd::NotifyRemove { id } => super::notify::remove(sid, id),
        // (no headset here)
        OsCmd::XrFrameEyes { .. } | OsCmd::XrPoseLead { .. } | OsCmd::XrRefreshRate { .. } | OsCmd::XrHaptic { .. } => {}
        OsCmd::FileDialog { req, kind, title, location, filename, filters } => file_dialog(sid, req, kind, &title, &location, &filename, &filters),
        OsCmd::PrintPdf { req, title, pdf } => print_pdf(sid, req, &title, &pdf),
        OsCmd::DragReply { id, to, answer, fullscreen } => {
            if let Some(win) = window_of(id) {
                match to {
                    input::reply::QUERY => win.caption_answer(answer, fullscreen),
                    _ => win.drag_answer.set(answer),
                }
            }
        }
        OsCmd::FrameRequest { id } => {
            if let Some(win) = window_of(id) {
                request_frame(win);
            }
        }
        // AppKit draws the system cursor (`Cursor`): no cursor plane
        OsCmd::CursorImage { .. } | OsCmd::CursorMove { .. } => {}
    }
}

/// The Dock icon of an unbundled app (RGBA8 rows, straight alpha as PNGs decode). A bundle that
/// names its own icon (CFBundleIconFile / CFBundleIconName) keeps it: the runtime icon is ignored
/// there. The platform layer sends at most 256 px a side; a bigger icon from another HAL client
/// is shown at the same 128 points, its bitmap kept at the size it came in.
fn set_application_icon(w: u32, h: u32, rgba: &[u8]) {
    let Some(rgba) = rgba_len(w, h).and_then(|len| rgba.get(..len)) else {
        return;
    };
    if bundle_has_icon() {
        eprintln!("makepad-hal: the bundle's own icon stays (runtime app icon ignored)");
        return;
    }
    // Sized in points for a 2x screen, at most 128 (the Dock's largest), its aspect kept: an
    // image of 1024 points has AppKit draw a 2048 px backing store (16 MB) of it.
    let pt_per_px = 0.5 * (256.0 / w.max(h) as f64).min(1.0);
    let size = NSSize { width: w as f64 * pt_per_px, height: h as f64 * pt_per_px };
    unsafe {
        let Some(ns_image) = nsimage_with_bitmap(w, h, size, |bitmap| premultiply(rgba, bitmap)) else {
            return;
        };
        let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
        let () = msg_send![ns_app, setApplicationIconImage: ns_image];
        let () = msg_send![ns_image, release];
    }
}

/// The byte count of `w` x `h` RGBA8 rows: None for an empty image or one that overflows.
fn rgba_len(w: u32, h: u32) -> Option<usize> {
    (w as usize).checked_mul(h as usize)?.checked_mul(4).filter(|&len| len > 0)
}

/// Straight-alpha RGBA8 into the premultiplied bitmap AppKit takes (`out`), rounded.
fn premultiply(rgba: &[u8], out: &mut [u8]) {
    for (o, p) in out.chunks_exact_mut(4).zip(rgba.chunks_exact(4)) {
        let a = p[3] as u32;
        let pm = |c: u8| ((c as u32 * a + 127) / 255) as u8;
        o.copy_from_slice(&[pm(p[0]), pm(p[1]), pm(p[2]), p[3]]);
    }
}

/// An NSImage (+1 retained) of `w` x `h` RGBA8 rows, copied as they are into AppKit's
/// premultiplied bitmap, shown at `size` points.
pub(super) unsafe fn nsimage_from_rgba(w: u32, h: u32, rgba: &[u8], size: NSSize) -> Option<ObjcId> {
    let rgba = rgba.get(..rgba_len(w, h)?)?;
    nsimage_with_bitmap(w, h, size, |bitmap| bitmap.copy_from_slice(rgba))
}

/// An NSImage (+1 retained) of a `w` x `h` premultiplied RGBA8 bitmap that `fill` writes (its
/// rows, `w * 4` bytes each), shown at `size` points. None when AppKit gives no bitmap.
unsafe fn nsimage_with_bitmap(w: u32, h: u32, size: NSSize, fill: impl FnOnce(&mut [u8])) -> Option<ObjcId> {
    let len = rgba_len(w, h)?;
    let bitmap_rep: ObjcId = msg_send![class!(NSBitmapImageRep), alloc];
    let bitmap_rep: ObjcId = msg_send![bitmap_rep,
        initWithBitmapDataPlanes: std::ptr::null_mut::<*mut u8>()
        pixelsWide: w as i64
        pixelsHigh: h as i64
        bitsPerSample: 8i64
        samplesPerPixel: 4i64
        hasAlpha: YES
        isPlanar: NO
        colorSpaceName: str_to_nsstring("NSDeviceRGBColorSpace")
        bytesPerRow: w as i64 * 4
        bitsPerPixel: 32i64
    ];
    if bitmap_rep == nil {
        return None;
    }
    let bitmap_data: *mut u8 = msg_send![bitmap_rep, bitmapData];
    if bitmap_data.is_null() {
        let () = msg_send![bitmap_rep, release];
        return None;
    }
    // the rep allocated `bytesPerRow` x `pixelsHigh` bytes for the null planes above
    fill(std::slice::from_raw_parts_mut(bitmap_data, len));
    let ns_image: ObjcId = msg_send![class!(NSImage), alloc];
    let ns_image: ObjcId = msg_send![ns_image, initWithSize: size];
    let () = msg_send![ns_image, addRepresentation: bitmap_rep];
    let () = msg_send![bitmap_rep, release];
    Some(ns_image)
}

// ------------------------------------------------------------------ frame pacing

/// The app has work for the window: a frame is announced at the next vsync. The display link is
/// unpaused for it and runs on while frames are asked for; it pauses after `LINK_IDLE` vsyncs
/// with nothing asked, so an idle app costs nothing.
fn request_frame(win: &'static Win) {
    unsafe {
        win.want_frame.set(true);
        let mut link = win.link.get();
        if link == nil {
            // NSView.displayLink(target:selector:), macOS 14
            let responds: bool = msg_send![win.view, respondsToSelector: sel!(displayLinkWithTarget: selector:)];
            if responds {
                link = msg_send![win.view, displayLinkWithTarget: app().pulse.get() selector: sel!(receivedDisplayLink:)];
                if link != nil {
                    // an unconstrained link lets the system pick the rate and it throttles a
                    // "static" window to 30 Hz: pin the range to the panel's maximum
                    let responds: bool = msg_send![link, respondsToSelector: sel!(setPreferredFrameRateRange:)];
                    if responds {
                        let screen: ObjcId = msg_send![win.window, screen];
                        let maximum: isize = if screen != nil { msg_send![screen, maximumFramesPerSecond] } else { 60 };
                        let fps = maximum.max(1) as f32;
                        let () = msg_send![link, setPreferredFrameRateRange: CAFrameRateRange { minimum: fps, maximum: fps, preferred: fps }];
                    }
                    // our own reference, released after `invalidate`: the view's is gone once
                    // AppKit closes the window
                    let () = msg_send![link, retain];
                    let runloop: ObjcId = msg_send![class!(NSRunLoop), mainRunLoop];
                    let () = msg_send![link, addToRunLoop: runloop forMode: NSRunLoopCommonModes];
                    win.link.set(link);
                }
            }
        }
        if link != nil {
            let () = msg_send![link, setPaused: NO];
        } else {
            // a view without a display link of its own (before macOS 14) takes CoreVideo's, on
            // the window's display
            // SAFETY: the context is this window's `cv_tick`, which lives as long as the leaked
            // `Win`; `cv_link_output` reads it only as that `AtomicBool`
            let mut cv_link = win.cv_link.get();
            if cv_link.is_null() && CVDisplayLinkCreateWithCGDisplay(window_display(win), &mut cv_link) == 0 {
                CVDisplayLinkSetOutputCallback(cv_link, cv_link_output, &win.cv_tick as *const AtomicBool as *mut c_void);
                win.cv_link.set(cv_link);
            }
            if !cv_link.is_null() && CVDisplayLinkIsRunning(cv_link) == 0 {
                CVDisplayLinkStart(cv_link);
            }
        }
        // a window that gets no vsync (occluded, in the Dock) is announced anyway; one kept off
        // the display (`MAKEPAD_HIDE_WINDOWS`) never gets one, so it is announced at a display's rate
        if win.fallback.get() == nil {
            let vsync = link != nil || !win.cv_link.get().is_null();
            let timer: ObjcId = msg_send![
                class!(NSTimer),
                timerWithTimeInterval: if vsync && !window::windows_hidden() { FALLBACK_SECS } else { 1.0 / 60.0 }
                target: app().pulse.get()
                selector: sel!(receivedFallback:)
                userInfo: nil
                repeats: NO
            ];
            let runloop: ObjcId = msg_send![class!(NSRunLoop), mainRunLoop];
            let () = msg_send![runloop, addTimer: timer forMode: NSRunLoopCommonModes];
            win.fallback.set(timer);
        }
    }
}

/// A CoreVideo host time in seconds on the media clock (`time_now`).
fn cv_media_time(host_time: u64) -> f64 {
    // SAFETY: takes nothing
    host_time as f64 / unsafe { CVGetHostClockFrequency() }
}

/// The output callback of a window's `cv_link`, on a CoreVideo thread: the main thread hears of
/// the vsync and the time its frame is shown at. `tick` is the window's `cv_tick`; while the
/// main thread has not taken a tick, no second one is sent after it.
extern "C" fn cv_link_output(link: *mut c_void, _: *const CVTimeStamp, out: *const CVTimeStamp, _: u64, _: *mut u64, tick: *mut c_void) -> i32 {
    // SAFETY: the context a link is made with is a field of its `Win`, which is never freed, and
    // CoreVideo's `out` stamp is valid for the length of the call
    let tick: &'static AtomicBool = unsafe { &*(tick as *const AtomicBool) };
    if tick.swap(true, Ordering::AcqRel) {
        return 0;
    }
    let target = cv_media_time(unsafe { (*out).host_time });
    let link = link as usize;
    run_on_main(move || {
        tick.store(false, Ordering::Release);
        super::classes::shielded("display-link", std::panic::AssertUnwindSafe(|| {
            let win = app().windows.borrow().iter().copied().find(|w| w.cv_link.get() as usize == link);
            if let Some(win) = win {
                link_fired(win, target);
            }
        }));
    });
    0
}

/// The CoreGraphics id of the display the window is on; the main display's for a window on none.
///
/// # Safety
/// On the main thread, with `win.window` not yet released (`window_gone` has not run).
unsafe fn window_display(win: &Win) -> u32 {
    let screen: ObjcId = msg_send![win.window, screen];
    if screen != nil {
        let description: ObjcId = msg_send![screen, deviceDescription];
        let number: ObjcId = msg_send![description, objectForKey: str_to_nsstring("NSScreenNumber")];
        if number != nil {
            return msg_send![number, unsignedIntValue];
        }
    }
    CGMainDisplayID()
}

/// Announces the frame the window asked for.
fn deliver_frame(win: &Win, next_ns: u64) {
    if !win.want_frame.replace(false) {
        return;
    }
    unsafe {
        let timer = win.fallback.replace(nil);
        if timer != nil {
            let () = msg_send![timer, invalidate];
        }
    }
    // the link keeps running while frames follow each other: pausing it after every frame and
    // unpausing it at the next request lost vsyncs (a viewer showing ~115 pictures a second
    // drew ~70 frames); it pauses once it found nothing to do `LINK_IDLE` times in a row
    win.link_idle.set(0);
    if !win.retired.get() {
        Shared::global().push(win.sid.get(), |q| q.frame_ready(win.id.get(), next_ns));
    }
}

pub fn display_link_fired(link: ObjcId) {
    let win = app().windows.borrow().iter().copied().find(|w| w.link.get() == link);
    let Some(win) = win else { return };
    // SAFETY: the window's own CADisplayLink, firing on the main thread
    let target: f64 = unsafe { msg_send![link, targetTimestamp] };
    link_fired(win, target);
}

/// A vsync of the window's display link, whichever kind it has; `target` is when the frame drawn
/// now is shown, on the media clock.
fn link_fired(win: &Win, target: f64) {
    if !win.want_frame.get() {
        let idle = win.link_idle.get().saturating_add(1);
        win.link_idle.set(idle);
        if idle >= LINK_IDLE {
            // SAFETY: both links are live until `window_gone` swaps them out (main thread)
            unsafe {
                let link = win.link.get();
                if link != nil {
                    let () = msg_send![link, setPaused: YES];
                }
                let cv_link = win.cv_link.get();
                if !cv_link.is_null() {
                    CVDisplayLinkStop(cv_link);
                }
            }
        }
        return;
    }
    // SAFETY: takes nothing
    let media = unsafe { CACurrentMediaTime() };
    let next_ns = crate::clock_ns() + ((target - media).clamp(0.0, 0.1) * 1e9) as u64;
    deliver_frame(win, next_ns);
}

pub fn fallback_fired(timer: ObjcId) {
    let win = app().windows.borrow().iter().copied().find(|w| w.fallback.get() == timer);
    let Some(win) = win else { return };
    win.fallback.set(nil);
    deliver_frame(win, crate::clock_ns());
}

/// A window went into or out of the Dock: its link is stale until the next request.
pub fn display_links_changed() {
    let windows: Vec<&'static Win> = app().windows.borrow().iter().copied().filter(|w| !w.retired.get() && w.want_frame.get()).collect();
    for win in windows {
        request_frame(win);
    }
}

/// The window is on another display: its CoreVideo link follows it there.
pub fn window_changed_screen(win: &Win) {
    let cv_link = win.cv_link.get();
    if !cv_link.is_null() {
        // SAFETY: the window's live link and window, from its delegate on the main thread
        unsafe { CVDisplayLinkSetCurrentCGDisplay(cv_link, window_display(win)) };
    }
}

// ------------------------------------------------------------------ live resize

/// AppKit's live-resize tracking loop of a window began / ended. The sessions run on while the
/// main thread tracks; they only hear of it.
pub fn resize_loop(win: &Win, start: bool) {
    super::test_resize::note_loop(win.window, start);
    if !win.retired.get() {
        Shared::global().push(win.sid.get(), |q| q.resize_loop(win.id.get(), start));
    }
}

// ------------------------------------------------------------------ menu

/// A boolean key of the running bundle's Info.plist (false when unbundled or absent).
fn bundle_flag(key: &str) -> bool {
    unsafe {
        let bundle: ObjcId = msg_send![class!(NSBundle), mainBundle];
        if bundle == nil {
            return false;
        }
        let value: ObjcId = msg_send![bundle, objectForInfoDictionaryKey: str_to_nsstring(key)];
        if value == nil {
            return false;
        }
        let on: BOOL = msg_send![value, boolValue];
        on != NO
    }
}

/// Whether the running bundle's Info.plist names an icon of its own (an unbundled binary's
/// embedded plist names none).
fn bundle_has_icon() -> bool {
    unsafe {
        let bundle: ObjcId = msg_send![class!(NSBundle), mainBundle];
        if bundle == nil {
            return false;
        }
        ["CFBundleIconFile", "CFBundleIconName"].iter().any(|key| {
            let value: ObjcId = msg_send![bundle, objectForInfoDictionaryKey: str_to_nsstring(key)];
            value != nil
        })
    }
}

/// The activation policy now: "regular" (Dock icon, menu bar), "accessory" (neither), "prohibited".
pub(super) fn activation_policy_name() -> &'static str {
    unsafe {
        let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
        let policy: i64 = msg_send![ns_app, activationPolicy];
        match policy {
            0 => "regular",
            1 => "accessory",
            _ => "prohibited",
        }
    }
}

fn install_app_menu() {
    // the running app's CFBundleName is what macOS shows as the application menu title; none
    // for a binary that is not bundled at all
    let name = unsafe {
        let bundle: ObjcId = msg_send![class!(NSBundle), mainBundle];
        let key = str_to_nsstring("CFBundleName");
        let value: ObjcId = if bundle == nil { nil } else { msg_send![bundle, objectForInfoDictionaryKey: key] };
        if value == nil {
            "Application".to_string()
        } else {
            nsstring_to_string(value)
        }
    };
    let sub = MenuItem { parent: 0, kind: menu_kind::SUB, ..Default::default() };
    let about = MenuItem { parent: 1, kind: menu_kind::ITEM | menu_kind::ABOUT, cmd: 0, key: makepad_key_code::KeyCode::Escape.to_index(), str: 0 };
    let line = MenuItem { parent: 1, kind: menu_kind::LINE, ..Default::default() };
    let quit = MenuItem { parent: 1, kind: menu_kind::ITEM | menu_kind::QUIT, cmd: 0, key: makepad_key_code::KeyCode::KeyQ.to_index(), str: 0 };
    update_menu(&[(sub, name.clone()), (about, format!("About {name}")), (line, String::new()), (quit, format!("Quit {name}"))]);
}

/// Builds the main menu from the flat list: node `i` (1-based) is `items[i - 1]`, `parent` 0 is
/// the root. A `QUIT` item goes to `terminate:` (which routes through `applicationShouldTerminate:`
/// outside any in-flight handler), an `ABOUT` item to the application's standard About panel; the
/// others to the menu target that re-emits their command.
fn update_menu(items: &[(MenuItem, String)]) {
    unsafe {
        let a = app();
        let main_menu: ObjcId = msg_send![class!(NSMenu), new];
        let () = msg_send![main_menu, setTitle: str_to_nsstring("MainMenu")];
        let () = msg_send![main_menu, setAutoenablesItems: NO];
        let () = msg_send![main_menu, setDelegate: a.menu_delegate.get()];
        // menus[0] is the root, menus[i] the submenu of node i
        let mut menus: Vec<ObjcId> = vec![main_menu];
        let dock_menu: ObjcId = msg_send![class!(NSMenu), new];
        let () = msg_send![dock_menu, setAutoenablesItems: NO];
        let mut docked = 0;
        for (item, name) in items {
            let parent = menus.get(item.parent as usize).copied().unwrap_or(main_menu);
            match item.kind & 0xff {
                menu_kind::SUB => {
                    let sub_menu: ObjcId = msg_send![class!(NSMenu), new];
                    let () = msg_send![sub_menu, setTitle: str_to_nsstring(name)];
                    let () = msg_send![sub_menu, setAutoenablesItems: NO];
                    let () = msg_send![sub_menu, setDelegate: a.menu_delegate.get()];
                    let sub_item: ObjcId = msg_send![parent, addItemWithTitle: str_to_nsstring(name) action: nil keyEquivalent: str_to_nsstring("")];
                    let () = msg_send![parent, setSubmenu: sub_menu forItem: sub_item];
                    menus.push(sub_menu);
                }
                menu_kind::ITEM => {
                    menus.push(nil);
                    let quit = item.kind & menu_kind::QUIT != 0;
                    let about = item.kind & menu_kind::ABOUT != 0;
                    let action = if quit {
                        sel!(terminate:)
                    } else if about {
                        sel!(orderFrontStandardAboutPanel:)
                    } else {
                        sel!(menuAction:)
                    };
                    let shift = item.kind & menu_kind::SHIFT != 0;
                    let key = makepad_key_code::KeyCode::from_index(item.key);
                    let sub_item: ObjcId = msg_send![
                        parent,
                        addItemWithTitle: str_to_nsstring(name)
                        action: action
                        keyEquivalent: str_to_nsstring(keys::keycode_to_menu_key(key, shift))
                    ];
                    let enabled = item.kind & menu_kind::DISABLED == 0;
                    let () = msg_send![sub_item, setEnabled: if enabled { YES } else { NO }];
                    if !quit && !about {
                        let target: ObjcId = msg_send![a.classes().menu_target, new];
                        let () = msg_send![sub_item, setTarget: target];
                        (*target).set_ivar("command_u64", item.cmd as usize);
                        if item.kind & menu_kind::DOCK != 0 {
                            // the same command from the Dock icon's menu (no key equivalent there)
                            let dock_item: ObjcId = msg_send![dock_menu, addItemWithTitle: str_to_nsstring(name) action: sel!(menuAction:) keyEquivalent: str_to_nsstring("")];
                            let () = msg_send![dock_item, setTarget: target];
                            let () = msg_send![dock_item, setEnabled: if enabled { YES } else { NO }];
                            docked += 1;
                        }
                    }
                }
                _ => {
                    menus.push(nil);
                    let separator: ObjcId = msg_send![class!(NSMenuItem), separatorItem];
                    let () = msg_send![parent, addItem: separator];
                }
            }
        }
        a.dock_menu.set(if docked > 0 { dock_menu } else { nil });
        let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
        let () = msg_send![ns_app, setMainMenu: main_menu];
    }
}

/// The Dock icon's menu (`applicationDockMenu:`): the app's `menu_kind::DOCK` items, nil for none.
pub fn dock_menu() -> ObjcId {
    app().dock_menu.get()
}

// ------------------------------------------------------------------ dialogs

const NS_MODAL_RESPONSE_OK: i64 = 1;

// PDFKit's PDFPrintScalingMode (NSInteger): None = 0, ToFit = 1, DownToFit = 2.
const PDF_PRINT_PAGE_SCALE_DOWN_TO_FIT: isize = 2;

/// Owned until AppKit calls the sheet's completion delegate. All references are created and
/// released on the main thread; neither the submitted byte buffer nor an autorelease pool
/// needs to outlive the command that starts the sheet.
struct PendingPrint {
    sid: u32,
    req: u32,
    data: ObjcId,
    document: ObjcId,
    operation: ObjcId,
    delegate: ObjcId,
}

impl Drop for PendingPrint {
    fn drop(&mut self) {
        unsafe {
            let () = msg_send![self.operation, release];
            let () = msg_send![self.document, release];
            let () = msg_send![self.data, release];
            let () = msg_send![self.delegate, release];
        }
    }
}

/// Called once by the print delegate with the context allocated by `print_pdf`.
///
/// # Safety
/// `context` must be the live `PendingPrint` handed to AppKit, consumed once on the main thread.
pub(super) unsafe fn print_operation_did_run(success: BOOL, context: *mut c_void) {
    let pending = Box::from_raw(context as *mut PendingPrint);
    let status = if success != NO { print_status::PRINTED } else { print_status::CANCELLED };
    Shared::global().push(pending.sid, |q| q.print_result(pending.req, status, &[]));
    // Dropping the context releases the operation, PDF, data and delegate even if posting panics.
}

/// Starts a document-modal print sheet and returns; completion is an event, never a wait on
/// the UI thread or an application-modal print loop.
fn print_pdf(sid: u32, req: u32, title: &str, pdf: &[u8]) {
    let failed = |message: &str| Shared::global().push(sid, |q| q.print_result(req, print_status::FAILED, message.as_bytes()));
    let mut pending = Box::new(PendingPrint { sid, req, data: nil, document: nil, operation: nil, delegate: nil });
    unsafe {
        let data: ObjcId = msg_send![class!(NSData), alloc];
        pending.data = msg_send![data, initWithBytes: pdf.as_ptr() as *const c_void length: pdf.len()];
        if pending.data == nil {
            failed("could not create PDF data");
            return;
        }
        let document: ObjcId = msg_send![class!(PDFDocument), alloc];
        pending.document = msg_send![document, initWithData: pending.data];
        if pending.document == nil {
            failed("not a PDF");
            return;
        }

        let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
        let mut window: ObjcId = msg_send![ns_app, keyWindow];
        if window == nil {
            window = msg_send![ns_app, mainWindow];
        }
        if window == nil {
            let windows: ObjcId = msg_send![ns_app, windows];
            window = msg_send![windows, firstObject];
        }
        if window == nil {
            failed("no window");
            return;
        }

        let print_info: ObjcId = msg_send![class!(NSPrintInfo), sharedPrintInfo];
        let operation: ObjcId = msg_send![pending.document,
            printOperationForPrintInfo: print_info
            scalingMode: PDF_PRINT_PAGE_SCALE_DOWN_TO_FIT
            autoRotate: YES
        ];
        if operation == nil {
            failed("could not create print operation");
            return;
        }
        pending.operation = msg_send![operation, retain];
        let () = msg_send![operation, setJobTitle: str_to_nsstring(title)];
        let () = msg_send![operation, setShowsPrintPanel: YES];
        let () = msg_send![operation, setShowsProgressPanel: YES];
        pending.delegate = msg_send![app().classes().print_delegate, new];
        if pending.delegate == nil {
            failed("could not create print delegate");
            return;
        }
        let delegate = pending.delegate;
        let context = Box::into_raw(pending) as *mut c_void;
        let () = msg_send![operation,
            runOperationModalForWindow: window
            delegate: delegate
            didRunSelector: sel!(printOperationDidRun:success:contextInfo:)
            contextInfo: context
        ];
    }
}

/// Every extension the dialog's filters name, flattened. A filter of `*` means "no restriction at
/// all" and wins over every other filter. `filters` are (description, "ext,ext") pairs.
fn filter_extensions(filters: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for pair in filters.chunks(2) {
        let Some(list) = pair.get(1) else { continue };
        for extension in list.split(',') {
            let cleaned = extension.trim().trim_start_matches('*').trim_start_matches('.');
            if cleaned.is_empty() || extension.trim() == "*" {
                return Vec::new();
            }
            if !out.iter().any(|e: &String| e.eq_ignore_ascii_case(cleaned)) {
                out.push(cleaned.to_string());
            }
        }
    }
    out
}

unsafe fn set_allowed_types(panel: ObjcId, extensions: &[String]) {
    if extensions.is_empty() {
        return;
    }
    let array: ObjcId = msg_send![class!(NSMutableArray), array];
    for extension in extensions {
        let () = msg_send![array, addObject: str_to_nsstring(extension)];
    }
    let () = msg_send![panel, setAllowedFileTypes: array];
}

unsafe fn set_start_location(panel: ObjcId, location: &str) {
    if location.is_empty() {
        return;
    }
    let is_directory = std::path::Path::new(location).is_dir();
    let url: ObjcId = msg_send![class!(NSURL), fileURLWithPath: str_to_nsstring(location) isDirectory: if is_directory { YES } else { NO }];
    if url != nil {
        let () = msg_send![panel, setDirectoryURL: url];
    }
}

unsafe fn url_to_path(url: ObjcId) -> Option<String> {
    if url == nil {
        return None;
    }
    let path: ObjcId = msg_send![url, path];
    if path == nil {
        return None;
    }
    let path = nsstring_to_string(path);
    (!path.is_empty()).then_some(path)
}

/// Runs the panel to completion (its modal loop runs inside this op; further ops and the
/// sessions keep going) and sends the paths back as `DialogResult`.
fn file_dialog(sid: u32, req: u32, kind: u32, title: &str, location: &str, filename: &str, filters: &[String]) {
    let multiple = kind & dialog_kind::MULTIPLE != 0;
    let extensions = filter_extensions(filters);
    let mut paths: Vec<String> = Vec::new();
    unsafe {
        match kind & 0xff {
            dialog_kind::SELECT_FILE => {
                let panel: ObjcId = msg_send![class!(NSOpenPanel), openPanel];
                if panel != nil {
                    let () = msg_send![panel, setCanChooseFiles: YES];
                    let () = msg_send![panel, setCanChooseDirectories: NO];
                    let () = msg_send![panel, setAllowsMultipleSelection: if multiple { YES } else { NO }];
                    let () = msg_send![panel, setCanCreateDirectories: NO];
                    if !title.is_empty() {
                        let () = msg_send![panel, setMessage: str_to_nsstring(title)];
                    }
                    set_start_location(panel, location);
                    set_allowed_types(panel, &extensions);
                    let response: i64 = msg_send![panel, runModal];
                    if response == NS_MODAL_RESPONSE_OK {
                        let urls: ObjcId = msg_send![panel, URLs];
                        let count: usize = if urls == nil { 0 } else { msg_send![urls, count] };
                        for index in 0..count {
                            let url: ObjcId = msg_send![urls, objectAtIndex: index];
                            paths.extend(url_to_path(url));
                        }
                    }
                }
            }
            dialog_kind::SAVE_FILE => {
                let panel: ObjcId = msg_send![class!(NSSavePanel), savePanel];
                if panel != nil {
                    let () = msg_send![panel, setCanCreateDirectories: YES];
                    if !title.is_empty() {
                        let () = msg_send![panel, setMessage: str_to_nsstring(title)];
                    }
                    if !filename.is_empty() {
                        let () = msg_send![panel, setNameFieldStringValue: str_to_nsstring(filename)];
                    }
                    set_start_location(panel, location);
                    set_allowed_types(panel, &extensions);
                    let response: i64 = msg_send![panel, runModal];
                    if response == NS_MODAL_RESPONSE_OK {
                        let url: ObjcId = msg_send![panel, URL];
                        paths.extend(url_to_path(url));
                    }
                }
            }
            _ => {
                // files AND folders: one panel serves both "import this clip" and "import this
                // library"; "save into this folder" may also create one
                let can_create = kind & 0xff == dialog_kind::SAVE_FOLDER;
                let panel: ObjcId = msg_send![class!(NSOpenPanel), openPanel];
                if panel != nil {
                    let () = msg_send![panel, setCanChooseFiles: YES];
                    let () = msg_send![panel, setCanChooseDirectories: YES];
                    let () = msg_send![panel, setAllowsMultipleSelection: NO];
                    let () = msg_send![panel, setCanCreateDirectories: if can_create { YES } else { NO }];
                    if !title.is_empty() {
                        let () = msg_send![panel, setMessage: str_to_nsstring(title)];
                    }
                    if !location.is_empty() {
                        let url: ObjcId = msg_send![class!(NSURL), fileURLWithPath: str_to_nsstring(location) isDirectory: YES];
                        if url != nil {
                            let () = msg_send![panel, setDirectoryURL: url];
                        }
                    }
                    let response: i64 = msg_send![panel, runModal];
                    if response == NS_MODAL_RESPONSE_OK {
                        let url: ObjcId = msg_send![panel, URL];
                        paths.extend(url_to_path(url));
                    }
                }
            }
        }
    }
    let mut bytes = Vec::new();
    for p in &paths {
        bytes.extend_from_slice(&(p.len() as u32).to_le_bytes());
        bytes.extend_from_slice(p.as_bytes());
    }
    Shared::global().push(sid, |q| q.dialog_result(req, paths.len() as u32, &bytes));
}

/// A launch a person asked to see (`devhub show` sets `MAKEPAD_SHOW=1`): launched by a background
/// process, its activation must go through the Dock, or its windows open behind the person's.
pub(super) fn shown_for_person() -> bool {
    static SHOWN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SHOWN.get_or_init(|| std::env::var_os("MAKEPAD_SHOW").is_some_and(|v| v == "1"))
}

/// Activates the app: a launch the person asked to see through the Dock
/// ([`activate_through_dock`]), any other as AppKit's own activation.
pub(super) fn activate_app() {
    if shown_for_person() {
        activate_through_dock();
    } else {
        // SAFETY: called from `command` on the main thread; the shared NSApplication
        unsafe {
            let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            let () = msg_send![ns_app, activateIgnoringOtherApps: YES];
        }
    }
}

/// Brings this app to the front from wherever it was launched (a background process, a terminal,
/// an agent): through the Dock, which macOS lets take the focus from another app, as a plain
/// `activateIgnoringOtherApps` from a process the person did not start is refused. Nothing when
/// it is the active app already.
fn activate_through_dock() {
    unsafe {
        let ns_app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
        let active: bool = msg_send![ns_app, isActive];
        if active {
            return;
        }
        let dock_array: ObjcId = msg_send![class!(NSRunningApplication), runningApplicationsWithBundleIdentifier: str_to_nsstring("com.apple.dock")];
        let dock_count: u64 = msg_send![dock_array, count];
        if dock_count == 0 {
            return;
        }
        let dock: ObjcId = msg_send![dock_array, objectAtIndex: 0];
        let _: BOOL = msg_send![dock, activateWithOptions: NSApplicationActivationOptions::NSApplicationActivateIgnoringOtherApps];
        let me: ObjcId = msg_send![class!(NSRunningApplication), currentApplication];
        let () = msg_send![me, activateWithOptions: NSApplicationActivationOptions::NSApplicationActivateIgnoringOtherApps];
    }
}

#[cfg(test)]
mod tests {
    use super::{cv_media_time, premultiply, rgba_len};

    /// A CoreVideo link stamps its vsync in host time, and the frame it announces is timed
    /// against the media clock: both count the same seconds.
    #[test]
    fn a_core_video_host_time_is_on_the_media_clock() {
        // SAFETY: both take nothing
        let (host, media) = unsafe { (super::CVGetCurrentHostTime(), super::CACurrentMediaTime()) };
        assert!((cv_media_time(host) - media).abs() < 0.05, "host {} s, media {media} s", cv_media_time(host));
    }

    /// AppKit takes a premultiplied bitmap: the straight-alpha Dock icon (as PNGs decode and the
    /// platform's box filter writes it) is premultiplied on its way in, and a size whose byte
    /// count is empty or overflows is refused before anything is read.
    #[test]
    fn the_dock_icon_is_premultiplied_and_its_size_checked() {
        let mut out = [0u8; 12];
        premultiply(&[255, 0, 0, 128, 200, 100, 50, 255, 200, 100, 50, 0], &mut out);
        assert_eq!(out, [128, 0, 0, 128, 200, 100, 50, 255, 0, 0, 0, 0], "half red, opaque, transparent");
        assert_eq!(rgba_len(256, 128), Some(256 * 128 * 4));
        assert_eq!(rgba_len(0, 5), None, "an empty icon");
        assert_eq!(rgba_len(u32::MAX, u32::MAX), None, "a byte count that overflows");
    }
}
