use {
    crate::{
        action::ActionsBuf,
        area::Area,
        audio::AudioDevicesEvent,
        //makepad_math::*,
        cx::Cx,
        draw_list::DrawListId,
        //midi::{Midi1InputData, MidiInputInfo},
        event::{
            app_open::*, domain::*, drag_drop::*, finger::*, game_input::*, keyboard::*, location::*, network::*,
            video_playback::*, window::*, xr::*,
        },
        //makepad_live_compiler::LiveEditEvent,
        makepad_live_id::LiveId,
        makepad_math::Vec2Index,
        makepad_script::*,
        midi::MidiPortsEvent,
        permission::PermissionResult,
        print::PrintResultEvent,
        storage::StorageResponsesEvent,
        video::VideoInputsEvent,
        window::WindowId,
    },
    std::{
        cell::Cell,
        collections::{HashMap, HashSet},
        rc::Rc,
    },
};

/// [`Event::ResourcesChanged`]: the changed files, absolute and lexically normalized (no `.` or
/// `..`, not canonicalized: a live session's files may lie in a virtual folder with no real
/// parent). Ask with [`Self::touches`] / [`Self::touches_under`], which normalize the same way.
#[derive(Clone, Debug, Default)]
pub struct ResourcesChangedEvent {
    pub paths: Vec<String>,
}

impl ResourcesChangedEvent {
    /// Whether `path` is one of the changed files.
    pub fn touches(&self, path: &std::path::Path) -> bool {
        let p = lexical_path(path);
        self.paths.iter().any(|c| lexical_path(std::path::Path::new(c)) == p)
    }

    /// Whether a changed file lies in `dir` or under it (or is `dir`: a listed folder that gained
    /// or lost a file).
    pub fn touches_under(&self, dir: &std::path::Path) -> bool {
        let d = lexical_path(dir);
        self.paths.iter().any(|c| lexical_path(std::path::Path::new(c)).starts_with(&d))
    }
}

/// `path` made absolute against the current folder and its `.` and `..` resolved by its text.
fn lexical_path(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let abs = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().map(|d| d.join(path)).unwrap_or_else(|_| path.to_path_buf()) };
    let mut out = std::path::PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => { out.pop(); }
            c => out.push(c),
        }
    }
    out
}

/// Events that can be sent between the Makepad framework and the application.
#[derive(Debug)]
pub enum Event {
    /// The application has just been created.
    ///
    /// * This event is always sent exactly once (before any other event)
    ///   at the very beginning of the application lifecycle.
    /// * This is a good point for one-time initialization of application state, resources, tasks, etc.
    ///
    /// | Platform | Lifecycle Function/Callback |
    /// |----------|-----------------------------|
    /// | Android  | [`onCreate`]                |
    /// | others   | coming soon...              |
    ///
    /// [`onCreate`]: https://developer.android.com/reference/android/app/Activity#onCreate(android.os.Bundle)
    Startup,
    /// A semantic request addressed to one widget uid.
    A11yAction(makepad_a11y::ActionRequest),
    /// The application is being shut down is about to close and be destroyed.
    ///
    /// * This event may not be sent at all, so you should not rely on it.
    ///   * For example, some mobile platforms do not always send this event when closing the app.
    ///   * Desktop platforms do typically send this event when the user closes the application.
    /// * If it is sent, it will be sent only once at the end of the application lifecycle.
    ///
    /// | Platform | Lifecycle Function/Callback |
    /// |----------|-----------------------------|
    /// | Android  | [`onDestroy`]               |
    /// | others   | coming soon...              |
    ///
    /// [`onDestroy`]: https://developer.android.com/reference/android/app/Activity#onDestroy()
    Shutdown,

    /// The application has been asked to quit.
    ///
    /// This is sent before [`Event::Shutdown`] for graceful quit requests such
    /// as application-menu Quit and polite process termination signals.
    /// Handlers may set `handled` to `true` to defer or cancel the quit, for
    /// example while showing a confirmation dialog.
    QuitRequested(QuitRequestedEvent),

    /// The application has been started in the foreground and is now visible to the user,
    /// but is not yet actively receiving user input.
    ///
    /// * This event can be sent multiple times over the course of the application's lifecycle.
    ///   * For example, it will be sent right after `Startup` has been sent
    ///     at the beginning of the application.
    ///   * It can also be sent after `Stop` if the user starts the application again
    ///     by navigating back to the application.
    ///   * It will be sent when the application was re-opened and shown again
    ///     after being previously hidden in the background.
    ///
    /// | Platform | Lifecycle Function/Callback |
    /// |----------|-----------------------------|
    /// | Android  | [`onStart`]                 |
    /// | others   | coming soon...              |
    ///
    /// [`onStart`]: https://developer.android.com/reference/android/app/Activity#onStart(
    #[doc(alias("start, restart, show"))]
    Foreground,
    /// The application has been hidden in the background and is no longer visible to the user.
    ///
    /// * This event may be sent multiple times over the course of the application's lifecycle.
    ///   * For example, it can be sent after `Pause` has been sent, i.e., when the user
    ///     navigates away from the application, causing it to be no longer visible.
    /// * This is a good point to stop updating the UI/animations and other visual elements.
    ///
    /// | Platform | Lifecycle Function/Callback |
    /// |----------|-----------------------------|
    /// | Android  | [`onStop`]                  |
    /// | others   | coming soon...              |
    ///
    /// [`onStop`]: https://developer.android.com/reference/android/app/Activity#onStop()
    #[doc(alias("stop, hide"))]
    Background,

    /// The application is now in the foreground and being actively used,
    /// i.e., it is receiving input from the user.
    ///
    /// * This event may be sent multiple times over the course of the application's lifecycle.
    ///   * For example, it will be sent after `Start` once the application is fully in the foreground.
    ///     It can also be sent after `Pause`, once the user navigates back to the application.
    ///
    /// | Platform | Lifecycle Function/Callback |
    /// |----------|-----------------------------|
    /// | Android  | [`onResume`]                |
    /// | others   | coming soon...              |
    ///
    /// [`onResume`]: https://developer.android.com/reference/android/app/Activity#onResume()
    Resume,
    /// The application has been temporarily paused and is still visible in the foregound,
    /// but is not actively receiving input from the user.
    ///
    /// * This event may be sent multiple times over the course of the application's lifecycle.
    /// * This is a good point to save temporary application states in case the application
    ///   is about to be stopped or destroyed.
    ///
    /// | Platform | Lifecycle Function/Callback |
    /// |----------|-----------------------------|
    /// | Android  | [`onPause`]                 |
    /// | others   | coming soon...              |
    ///
    /// [`onPause`]: https://developer.android.com/reference/android/app/Activity#onPause()
    Pause,
    /// The app became the one the person works in (`true`) or stopped being it (`false`), as
    /// [`Cx::is_app_active`](crate::cx::Cx::is_app_active) now reads: on a desktop when one of
    /// its windows has the focus (focus moving between its own windows is no change), on
    /// Android and iOS while it is resumed with its window focused.
    AppActiveChanged(bool),

    Draw(DrawEvent),
    LiveEdit,
    /// Request from `Cx::request_script_reapply()` to re-apply the widget
    /// tree via `Apply::ScriptReapply` *without* re-running `script_mod!`.
    ///
    /// This is useful when something like a Splash-level script object
    /// has been modified at runtime (e.g., `script_eval!`) and the application
    /// wants every widget in the widget tree to pick up that new modified object value.
    ///
    /// Unlike `Event::LiveEdit`, this preserves any heap object values that have
    /// already been modified at runtime. It also walks the tree with
    /// `Apply::ScriptReapply` (rather than `Apply::Reload`) so that field
    /// types whose canonical mutation path is an imperative setter
    /// (e.g. `Label::set_text`) can early-return and keep their runtime
    /// value instead of being clobbered by the stale DSL literal.
    ScriptReapply,
    /// Files the app read at run time changed under a live session (a save of a file that is no
    /// compiled input: a level, a kit, a shader or data file it loads): a hint, raised after the
    /// save's code patch was taken in. The app compares what it holds with the files and takes in
    /// what differs; native builds never raise it.
    ResourcesChanged(ResourcesChangedEvent),
    /// A window has gained focus and is now the active window receiving user input.
    WindowGotFocus(WindowId),
    /// A window has lost focus and is no longer the active window receiving user input.
    WindowLostFocus(WindowId),
    GameInputConnected(GameInputConnectedEvent),
    NextFrame(NextFrameEvent),
    ArFrame(crate::ArFrameEvent),
    ArState(crate::ArStateEvent),
    XrUpdate(XrUpdateEvent),
    XrLocal(XrLocalEvent),

    WindowDragQuery(WindowDragQueryEvent),
    WindowCloseRequested(WindowCloseRequestedEvent),
    WindowClosed(WindowClosedEvent),
    PopupDismissed(PopupDismissedEvent),
    WindowGeomChange(WindowGeomChangeEvent),
    VirtualKeyboard(VirtualKeyboardEvent),
    ClearAtlasses,
    /// The GPU device was lost and has been replaced (a WebGL context the
    /// browser took away and gave back; the HAL's DeviceReset after the
    /// driver's VK_ERROR_DEVICE_LOST or a device removal). Every GPU object
    /// was recreated from what the CPU side keeps: vec textures, geometries,
    /// instance data and shaders are uploaded again and every pass is
    /// repainted. Contents only the GPU held are gone (a render target drawn
    /// once and not redrawn, data whose CPU copy was dropped after upload,
    /// results of GPU work read back later, shared images a host lent its
    /// child): handle this to redo that work. Delivered once per reset, after
    /// the uploads were queued and before the repaint.
    GpuReset,
    /// The GPU device was lost. Fail in-flight work now; replacement may not
    /// succeed immediately. GpuReset announces when new work can be submitted.
    GpuLost,
    /// A draw shader that [`Cx::draw_shader_ready`](crate::cx::Cx::draw_shader_ready)
    /// said cannot draw yet may have an answer now: a pipeline was made, or failed
    /// for good, since. Ask again. Sent only after such a "not yet", at most once per
    /// batch of the GPU's answers, so a caller that waits on a pipeline waits for this
    /// event instead of asking every frame.
    DrawShadersReady,
    /// Clear all hover/pressed visual state, e.g. after an overlay that
    /// swallowed the hover-outs (a context menu) has closed.
    ClearHover,

    /// The raw event that occurs when the user presses a mouse button down.
    ///
    /// Do not match upon or handle this event directly; instead, use the family of
    /// `hit`` functions ([`Event::hits()`]) and handle the returned [`Hit::FingerDown`].
    MouseDown(MouseDownEvent),
    /// The raw event that occurs when the user moves the mouse.
    ///
    /// Do not match upon or handle this event directly; instead, use the family of
    /// `hit` functions ([`Event::hits()`]) and handle the returned [`Hit`].
    MouseMove(MouseMoveEvent),
    /// A studio/debug-only ray cast request that probes widget hit geometry
    /// without changing regular input/hover state.
    TweakRay(TweakRayEvent),
    /// The raw event that occurs when the user releases a previously-pressed mouse button.
    ///
    /// Do not match upon or handle this event directly; instead, use the family of
    /// `hit` functions ([`Event::hits()`]) and handle the returned [`Hit::FingerUp`].
    MouseUp(MouseUpEvent),
    /// The raw event that occurs when the user moves the mouse outside of the window.
    ///
    /// Do not match upon or handle this event directly; instead, use the family of
    /// `hit` functions ([`Event::hits()`]) and handle the returned [`Hit::FingerOverOut`].
    MouseLeave(MouseLeaveEvent),
    /// The raw event that occurs when the user touches the screen.
    ///
    /// Do not match upon or handle this event directly; instead, use the family of
    /// `hit` functions ([`Event::hits()`]) and handle the returned [`Hit`].
    TouchUpdate(TouchUpdateEvent),
    /// A press taken away before it lifted (see [`FingerCancelEvent`]):
    /// dispatched by the owner of a claimed gesture to its children, or by
    /// a host that cancels a finger (for a touch, right after the `TouchUpdate`
    /// that shows it as `TouchState::Cancel`). Handle it through `hits()`, which
    /// turns it into the capture's terminal `Hit::FingerUp` with
    /// `cancelled: true`.
    FingerCancel(FingerCancelEvent),
    /// The raw event that occurs when the user finishes a long press touch/click.
    ///
    /// Do not match upon or handle this event directly; instead, use the family of
    /// `hit` functions ([`Event::hits()`]) and handle the returned [`Hit::FingerLongPress`].
    LongPress(LongPressEvent),
    /// The raw event that occurs when the user scrolls, e.g.,
    /// by using the mouse wheel or a touch flick.
    ///
    /// Do not match upon or handle this event directly; instead use the family of
    /// `hit` functions ([`Event::hits()`]) and handle the returned [`Hit::FingerScroll`].
    Scroll(ScrollEvent), // this is the MouseWheel / touch scroll event sent by the OS
    /// The raw event of a trackpad pinch (macOS magnify, Wayland pointer gestures).
    ///
    /// Do not match upon or handle this event directly; instead use the family of
    /// `hit` functions ([`Event::hits()`]) and handle the returned [`Hit::FingerPinch`].
    Pinch(PinchEvent),

    Timer(TimerEvent),

    /// An app-facing channel has something for the UI thread: a `ToUISender`
    /// sent, a task-pool job finished, a texture readback completed. This is a
    /// broadcast to every widget with no payload, so each handler polls its
    /// own queue. Makepad's own machinery never raises it.
    Signal,
    Trigger(TriggerEvent),
    MacosMenuCommand(LiveId),
    KeyFocus(KeyFocusEvent),
    KeyFocusLost(KeyFocusEvent),
    KeyDown(KeyEvent),
    KeyUp(KeyEvent),
    PhysicalKeyboard(PhysicalKeyboardEvent),
    TextInput(TextInputEvent),
    /// A reply to `Cx::read_clipboard`, routed by its request id.
    Clipboard(crate::clipboard_read::ClipboardEvent),
    /// Acceptance/error from a queued direct-display control request.
    #[cfg(target_os = "linux")]
    LinuxDisplayResult(crate::linux_display::LinuxDisplayResultEvent),
    /// The direct displays' inventory changed (`Cx::linux_display_snapshot`): a monitor came
    /// or went, its modes were read, or a mode, arrangement or pacing took.
    #[cfg(target_os = "linux")]
    LinuxDisplays,
    TextRangeReplace(TextRangeReplaceEvent),
    TextCopy(TextClipboardEvent),
    TextCut(TextClipboardEvent),
    ImeAction(ImeActionEvent),
    SelectionHandleDrag(SelectionHandleDragEvent),

    Drag(DragEvent),
    Drop(DropEvent),
    DragEnd,

    /// The app is asked to open files or URLs: its launch arguments, a
    /// second launch of a single-instance app, or an OS open request.
    /// See [`AppOpenEvent`].
    AppOpen(AppOpenEvent),

    /// Application-defined event sent via the studio/debug control protocol.
    /// Respond with `Cx::send_studio_message(AppToStudio::Custom(..))`.
    Custom(String),
    /// A replacement window host attached. Services can register again and publish their context.
    HostAttached,

    Actions(ActionsBuf),
    AudioDevices(AudioDevicesEvent),
    MidiPorts(MidiPortsEvent),
    VideoInputs(VideoInputsEvent),
    NativeLayer(crate::native_layer::NativeLayerEvent),
    NetworkResponses(NetworkResponsesEvent),
    /// Results of asynchronous operations submitted through [`Cx::storage`].
    Storage(StorageResponsesEvent),
    /// The system print UI completed a request from `Cx::print_pdf`.
    PrintResult(PrintResultEvent),

    VideoPlaybackPrepared(VideoPlaybackPreparedEvent),
    VideoTextureUpdated(VideoTextureUpdatedEvent),
    VideoPlaybackCompleted(VideoPlaybackCompletedEvent),
    VideoPlaybackPaused(VideoPlaybackPausedEvent),
    VideoPlaybackResourcesReleased(VideoPlaybackResourcesReleasedEvent),
    VideoDecodingError(VideoDecodingErrorEvent),
    TextureHandleReady(TextureHandleReadyEvent),
    VideoYuvTexturesReady(VideoYuvTexturesReady),
    VideoSeekableRanges(VideoSeekableRangesEvent),
    VideoBufferedRanges(VideoBufferedRangesEvent),
    VideoTracksChanged(VideoTracksChangedEvent),

    /// The "go back" navigational button or gesture was performed.
    ///
    /// Tip: use the [`Event::back_pressed()`] method to handle this event
    /// instead of matching on it directly.
    ///
    /// Once a widget has handled this event, it should set the `handled` flag to `true`
    /// to ensure that a single "go back" action is not handled multiple times.
    BackPressed {
        handled: Cell<bool>,
    },
    /// The system back gesture while the user is still making it (Android's predictive back, API 34+).
    /// If they complete it, an `Event::BackPressed` follows; otherwise it ends with a `Cancel`.
    BackGesture(BackGestureEvent),

    /// Permission check or request result
    PermissionResult(PermissionResult),

    /// A position fix from the platform location service
    /// (see [`Cx::start_location_updates`]).
    LocationUpdate(LocationUpdateEvent),
    /// Location updates cannot be delivered (permission denied / no service).
    LocationError(LocationErrorEvent),

    /// A collect run's scan (`MAKEPAD_RUN=collect-web`, see
    /// [`crate::collect`]): sent once. Every widget forwards it to its
    /// children and emits what it needs on the web through it; widgets that
    /// create children from data spawn their variants and forward into them.
    Scan(crate::collect::ScanEvent),

    /// A child domain's window is there or changed (see [`ChildWindowEvent`]). HAL client only.
    ChildWindow(ChildWindowEvent),
    ChildWindowClosed(ChildWindowClosedEvent),
    /// A domain this app started changed state. HAL client only.
    DomainState(DomainStateEvent),
    DomainList(DomainListEvent),
    ChildFrame(ChildFrameEvent),
    ChildWindowAction(ChildWindowActionEvent),
    ChildMessage { child: u32, message: String },
    /// The GPU is short of memory (see [`GpuPressureEvent`]); the session that owns the
    /// desktop frees what other GPU users hold for the UI. HAL client only.
    GpuPressure(GpuPressureEvent),
    /// An item of one of the app's tray menus was chosen (see [`crate::tray`]).
    TrayMenu(crate::tray::TrayMenuEvent),
    /// A primary click on one of the app's tray icons (Windows; macOS opens the menu).
    TrayClick(crate::tray::TrayClickEvent),
    /// The person clicked one of the app's notifications (see [`crate::notification`]).
    NotificationClick(crate::notification::NotificationClickEvent),
    /// Bytes from the page that hosts this web app, on one of its channels (see
    /// [`WebHostBytesEvent`]). Web only: a peer-shipped app's `hostBridge`.
    WebHostBytes(WebHostBytesEvent),
    /// The mouse pointer lock (`Cx::lock_mouse_pointer`) started or ended; `true` while locked.
    /// A platform that can end the lock on its own (the web browser on Esc or focus loss) emits
    /// it, and a refused request arrives as `false`. Other platforms never emit it.
    MousePointerLockChanged(bool),

    #[cfg(target_arch = "wasm32")]
    ToWasmMsg(ToWasmMsgEvent),
}

/// Bytes the page that hosts a web app sent it (its `hostBridge`, a MessagePort), on
/// `channel`. Which channels exist and what they carry is between the app and that page;
/// the app answers with `Cx::send_web_host_bytes`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebHostBytesEvent {
    pub channel: u32,
    pub bytes: Vec<u8>,
}

/// The device's free memory fell under the UI's reserve, or a GPU allocation failed for
/// lack of room (`failed`). `wanted_mb` is how much would bring the free memory back to
/// the reserve (plus the failed allocation); 0 means the shortage is over. `free_mb` and
/// `budget_mb` are the device's numbers when it was raised; `reserve_mb` is what the UI
/// keeps free. All in MiB.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuPressureEvent {
    pub wanted_mb: u32,
    pub free_mb: u32,
    pub budget_mb: u32,
    pub reserve_mb: u32,
    pub failed: bool,
}

impl Event {
    pub fn name(&self) -> &'static str {
        Self::name_from_u32(self.to_u32())
    }

    pub fn name_from_u32(v: u32) -> &'static str {
        match v {
            94 => "A11yAction",
            1 => "Startup",
            2 => "Shutdown",
            67 => "QuitRequested",

            3 => "Foreground",
            4 => "Background",

            5 => "Resume",
            6 => "Pause",
            106 => "AppActiveChanged",

            7 => "Draw",
            8 => "LiveEdit",
            9 => "WindowGotFocus",
            10 => "WindowLostFocus",
            11 => "GameInputConnected",
            12 => "NextFrame",
            13 => "XrUpdate",

            14 => "WindowDragQuery",
            15 => "WindowCloseRequested",
            16 => "WindowClosed",
            17 => "WindowGeomChange",
            18 => "VirtualKeyboard",
            19 => "ClearAtlasses",
            78 => "GpuReset",
            95 => "GpuLost",
            97 => "DrawShadersReady",
            72 => "ClearHover",

            20 => "MouseDown",
            21 => "MouseMove",
            59 => "TweakRay",
            22 => "MouseUp",
            23 => "TouchUpdate",
            75 => "FingerCancel",
            24 => "LongPress",
            25 => "Scroll",
            74 => "Pinch",

            26 => "Timer",

            27 => "Signal",
            28 => "Trigger",
            29 => "MacosMenuCommand",
            30 => "KeyFocus",
            31 => "KeyFocusLost",
            32 => "KeyDown",
            33 => "KeyUp",
            68 => "PhysicalKeyboard",
            34 => "TextInput",
            85 => "Clipboard",
            86 => "LinuxDisplayResult",
            104 => "LinuxDisplays",
            105 => "MousePointerLockChanged",
            35 => "TextRangeReplace",
            36 => "TextCopy",
            37 => "TextCut",

            38 => "Drag",
            39 => "Drop",
            40 => "DragEnd",
            76 => "AppOpen",

            41 => "AudioDevices",
            42 => "MidiPorts",
            43 => "VideoInputs",
            44 => "NetworkResponses",
            73 => "Storage",
            96 => "PrintResult",

            45 => "VideoPlaybackPrepared",
            46 => "VideoTextureUpdated",
            47 => "VideoPlaybackCompleted",
            107 => "VideoPlaybackPaused",
            48 => "VideoDecodingError",
            49 => "VideoPlaybackResourcesReleased",
            50 => "TextureHandleReady",
            63 => "VideoSeekableRanges",
            64 => "VideoBufferedRanges",
            65 => "VideoYuvTexturesReady",
            71 => "VideoTracksChanged",
            51 => "MouseLeave",
            52 => "Actions",
            53 => "BackPressed",
            87 => "BackGesture",
            54 => "PermissionResult",

            #[cfg(target_arch = "wasm32")]
            55 => "ToWasmMsg",

            57 => "XrLocal",
            58 => "ImeAction",
            60 => "Custom",
            101 => "HostAttached",
            102 => "ResourcesChanged",
            61 => "PopupDismissed",
            62 => "SelectionHandleDrag",
            66 => "ScriptReapply",
            69 => "LocationUpdate",
            70 => "LocationError",
            77 => "Scan",
            80 => "ChildWindow",
            81 => "ChildWindowClosed",
            82 => "DomainState",
            83 => "DomainList",
            84 => "ChildFrame",
            88 => "ChildWindowAction",
            89 => "ChildMessage",
            90 => "GpuPressure",
            91 => "TrayMenu",
            92 => "TrayClick",
            98 => "NotificationClick",
            103 => "WebHostBytes",
            99 => "ArFrame",
            100 => "ArState",
            93 => "NativeLayer",
            _ => panic!(),
        }
    }

    pub fn to_u32(&self) -> u32 {
        match self {
            Self::A11yAction(_) => 94,
            Self::Startup => 1,
            Self::Shutdown => 2,
            Self::QuitRequested(_) => 67,

            Self::Foreground => 3,
            Self::Background => 4,

            Self::Resume => 5,
            Self::Pause => 6,
            Self::AppActiveChanged(_) => 106,

            Self::Draw(_) => 7,
            Self::LiveEdit => 8,
            Self::WindowGotFocus(_) => 9,
            Self::WindowLostFocus(_) => 10,
            Self::GameInputConnected(_) => 11,
            Self::NextFrame(_) => 12,
            Self::XrUpdate(_) => 13,

            Self::WindowDragQuery(_) => 14,
            Self::WindowCloseRequested(_) => 15,
            Self::WindowClosed(_) => 16,
            Self::WindowGeomChange(_) => 17,
            Self::VirtualKeyboard(_) => 18,
            Self::ClearAtlasses => 19,
            Self::GpuReset => 78,
            Self::GpuLost => 95,
            Self::DrawShadersReady => 97,
            Self::ClearHover => 72,
            Self::PopupDismissed(_) => 61,

            Self::MouseDown(_) => 20,
            Self::MouseMove(_) => 21,
            Self::TweakRay(_) => 59,
            Self::MouseUp(_) => 22,
            Self::TouchUpdate(_) => 23,
            Self::FingerCancel(_) => 75,
            Self::LongPress(_) => 24,
            Self::Scroll(_) => 25,
            Self::Pinch(_) => 74,

            Self::Timer(_) => 26,

            Self::Signal => 27,
            Self::Trigger(_) => 28,
            Self::MacosMenuCommand(_) => 29,
            Self::KeyFocus(_) => 30,
            Self::KeyFocusLost(_) => 31,
            Self::KeyDown(_) => 32,
            Self::KeyUp(_) => 33,
            Self::PhysicalKeyboard(_) => 68,
            Self::TextInput(_) => 34,
            Self::Clipboard(_) => 85,
            #[cfg(target_os = "linux")]
            Self::LinuxDisplayResult(_) => 86,
            #[cfg(target_os = "linux")]
            Self::LinuxDisplays => 104,
            Self::MousePointerLockChanged(_) => 105,
            Self::TextRangeReplace(_) => 35,
            Self::TextCopy(_) => 36,
            Self::TextCut(_) => 37,
            Self::ImeAction(_) => 58,
            Self::SelectionHandleDrag(_) => 62,

            Self::Drag(_) => 38,
            Self::Drop(_) => 39,
            Self::DragEnd => 40,
            Self::AppOpen(_) => 76,

            Self::AudioDevices(_) => 41,
            Self::MidiPorts(_) => 42,
            Self::VideoInputs(_) => 43,
            Self::NetworkResponses(_) => 44,
            Self::Storage(_) => 73,
            Self::PrintResult(_) => 96,

            Self::VideoPlaybackPrepared(_) => 45,
            Self::VideoTextureUpdated(_) => 46,
            Self::VideoPlaybackCompleted(_) => 47,
            Self::VideoPlaybackPaused(_) => 107,
            Self::VideoDecodingError(_) => 48,
            Self::VideoPlaybackResourcesReleased(_) => 49,
            Self::TextureHandleReady(_) => 50,
            Self::VideoSeekableRanges(_) => 63,
            Self::VideoBufferedRanges(_) => 64,
            Self::VideoYuvTexturesReady(_) => 65,
            Self::VideoTracksChanged(_) => 71,
            Self::MouseLeave(_) => 51,
            Self::Actions(_) => 52,
            Self::BackPressed { .. } => 53,
            Self::BackGesture(_) => 87,
            Self::PermissionResult(_) => 54,
            Self::LocationUpdate(_) => 69,
            Self::LocationError(_) => 70,
            Self::Scan(_) => 77,
            Self::ChildWindow(_) => 80,
            Self::ChildWindowClosed(_) => 81,
            Self::DomainState(_) => 82,
            Self::DomainList(_) => 83,
            Self::ChildFrame(_) => 84,
            Self::ChildWindowAction(_) => 88,
            Self::ChildMessage { .. } => 89,
            Self::GpuPressure(_) => 90,
            Self::TrayMenu(_) => 91,
            Self::TrayClick(_) => 92,
            Self::NotificationClick(_) => 98,
            Self::WebHostBytes(_) => 103,
            Self::ArFrame(_) => 99,
            Self::ArState(_) => 100,
            Self::NativeLayer(_) => 93,

            #[cfg(target_arch = "wasm32")]
            Self::ToWasmMsg(_) => 55,

            Self::XrLocal(_) => 57,
            Self::Custom(_) => 60,
            Self::HostAttached => 101,
            Self::ResourcesChanged(_) => 102,
            Self::ScriptReapply => 66,
        }
    }

    /// A convenience function to check if the event is a [`BackPressed`] event
    /// that has not yet been handled, and then mark it as handled.
    ///
    /// Returns `true` if the event was a [`BackPressed`] event that wasn't already handled.
    pub fn back_pressed(&self) -> bool {
        if let Self::BackPressed { handled } = self {
            if !handled.get() {
                handled.set(true);
                return true;
            }
        }
        false
    }

    /// Whether a scroll view already moved by this [`Scroll`](Self::Scroll)
    /// event's delta along `axis`. Always `false` for any other event.
    ///
    /// A scroll event reaches the widgets nearest the pointer first and the
    /// scroll views around them after, so a scroll view that checks this
    /// before applying a delta leaves alone a wheel an inner one has used.
    pub fn scroll_handled(&self, axis: Vec2Index) -> bool {
        match self {
            Self::Scroll(e) => match axis {
                Vec2Index::X => e.handled_x.get(),
                Vec2Index::Y => e.handled_y.get(),
            },
            _ => false,
        }
    }

    /// Marks this [`Scroll`](Self::Scroll) event's delta along `axis` as used,
    /// so the scroll views around the caller leave it alone.
    ///
    /// Call it only after moving by the delta. A scroll view pinned at the
    /// edge the delta points past leaves the delta for the views around it,
    /// the way a `ScrollBar` at its limit does. Does nothing for any other
    /// event.
    pub fn set_scroll_handled(&self, axis: Vec2Index) {
        if let Self::Scroll(e) = self {
            match axis {
                Vec2Index::X => e.handled_x.set(true),
                Vec2Index::Y => e.handled_y.set(true),
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuitReason {
    /// The app requested a quit programmatically.
    App,
    /// The user chose a native/application menu Quit command.
    Menu,
    /// The process received a polite termination signal, such as Ctrl+C or SIGTERM.
    Signal,
}

#[derive(Debug)]
pub struct QuitRequestedEvent {
    pub reason: QuitReason,
    pub handled: Cell<bool>,
}

impl QuitRequestedEvent {
    pub fn new(reason: QuitReason) -> Self {
        Self {
            reason,
            handled: Cell::new(false),
        }
    }

    pub fn handle(&self) {
        self.handled.set(true);
    }
}

#[derive(Clone, Debug)]
pub struct BackGestureEvent {
    pub state: BackGestureState,
    /// Where the finger is, or `None` if this gesture doesn't come from a touch (e.g. a held back button).
    pub abs: Option<crate::makepad_math::Vec2d>,
    /// How far along the system thinks the gesture is, from 0 to 1.
    pub progress: f64,
    /// Which screen edge the gesture started from.
    pub edge: BackGestureEdge,
    /// Seconds, on the same clock as this platform's touch times.
    pub time: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackGestureState {
    Start,
    Move,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackGestureEdge {
    Left,
    Right,
    None,
}

#[derive(Debug)]
pub enum Hit {
    KeyFocus(KeyFocusEvent),
    KeyFocusLost(KeyFocusEvent),
    KeyDown(KeyEvent),
    KeyUp(KeyEvent),
    Trigger(TriggerHitEvent),
    TextInput(TextInputEvent),
    TextRangeReplace(TextRangeReplaceEvent),
    TextCopy(TextClipboardEvent),
    TextCut(TextClipboardEvent),
    ImeAction(ImeActionEvent),

    FingerScroll(FingerScrollEvent),
    FingerPinch(FingerPinchEvent),
    FingerDown(FingerDownEvent),
    FingerMove(FingerMoveEvent),
    FingerHoverIn(FingerHoverEvent),
    FingerHoverOver(FingerHoverEvent),
    FingerHoverOut(FingerHoverEvent),
    FingerUp(FingerUpEvent),
    FingerLongPress(FingerLongPressEvent),
    SelectionHandleDrag(SelectionHandleDragEvent),

    Nothing,
}

#[derive(Clone)]
pub enum DragHit {
    Drag(DragHitEvent),
    Drop(DropHitEvent),
    DragEnd,
    NoHit,
}

impl Event {
    pub fn requires_visibility(&self) -> bool {
        match self {
            Self::MouseDown(_)
            | Self::MouseMove(_)
            | Self::TweakRay(_)
            | Self::TouchUpdate(_)
            | Self::Scroll(_)
            | Self::Pinch(_)
            | Self::BackPressed { .. }
            | Self::BackGesture(_) => true,
            Self::KeyDown(key) | Self::KeyUp(key) if key.key_code == KeyCode::Escape => true,
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct TriggerEvent {
    pub triggers: HashMap<Area, Vec<Trigger>>,
}

/*
#[derive(Clone, Debug)]
pub struct MidiInputListEvent {
    pub inputs: Vec<MidiInputInfo>,
}*/

#[derive(Clone, Debug, Default)]
pub struct DrawEvent {
    pub draw_lists: Vec<DrawListId>,
    pub draw_lists_and_children: Vec<DrawListId>,
    pub redraw_all: bool,
    pub xr_state: Option<Rc<XrState>>,
    pub time: f64,
}

impl DrawEvent {
    pub fn will_redraw(&self) -> bool {
        self.redraw_all || self.draw_lists.len() != 0 || self.draw_lists_and_children.len() != 0
    }

    /// The list records in this drawing: it, or a list drawn inside it, was asked to redraw
    /// before the frame began or during its draw before the list's turn (`Cx::redraw_list`).
    pub fn draw_list_will_redraw(&self, cx: &Cx, draw_list_id: DrawListId) -> bool {
        if self.redraw_all {
            return true;
        }
        if cx.draw_lists.checked_index(draw_list_id).is_some_and(|list| list.record_when_reached) {
            return true;
        }
        let asked = cx.in_draw_redraws.iter().map(|r| &r.list);
        let asked_with_children = cx.in_draw_redraws.iter().filter(|r| r.children).map(|r| &r.list);
        // A retained ancestor must record to visit the requested list, including a subtree request.
        for check_draw_list_id in self.draw_lists.iter().chain(&self.draw_lists_and_children).chain(asked) {
            let mut next = Some(*check_draw_list_id);
            while let Some(vw) = next {
                if vw == draw_list_id {
                    return true;
                }
                if let Some(n) = cx.draw_lists.checked_index(vw) {
                    next = n.codeflow_parent_id;
                } else {
                    // a drawlist in our redraw lists was reused
                    break;
                }
            }
        }
        // figure out if areas are in some way a parent of view_id, then redraw
        for check_draw_list_id in self.draw_lists_and_children.iter().chain(asked_with_children) {
            let mut next = Some(draw_list_id);
            while let Some(vw) = next {
                if vw == *check_draw_list_id {
                    return true;
                }
                if let Some(n) = cx.draw_lists.checked_index(vw) {
                    next = n.codeflow_parent_id;
                } else {
                    // a drawlist in our redraw lists was reused
                    break;
                }
            }
        }
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Script, ScriptHook)]
pub enum Ease {
    #[pick]
    Linear,
    #[live]
    None,
    #[live(1.0)]
    Constant(f64),
    #[live]
    InQuad,
    #[live]
    OutQuad,
    #[live]
    InOutQuad,
    #[live]
    InCubic,
    #[live]
    OutCubic,
    #[live]
    InOutCubic,
    #[live]
    InQuart,
    #[live]
    OutQuart,
    #[live]
    InOutQuart,
    #[live]
    InQuint,
    #[live]
    OutQuint,
    #[live]
    InOutQuint,
    #[live]
    InSine,
    #[live]
    OutSine,
    #[live]
    InOutSine,
    #[live]
    InExp,
    #[live]
    OutExp,
    #[live]
    InOutExp,
    #[live]
    InCirc,
    #[live]
    OutCirc,
    #[live]
    InOutCirc,
    #[live]
    InElastic,
    #[live]
    OutElastic,
    #[live]
    InOutElastic,
    #[live]
    InBack,
    #[live]
    OutBack,
    #[live]
    InOutBack,
    #[live]
    InBounce,
    #[live]
    OutBounce,
    #[live]
    InOutBounce,
    #[live {d1: 0.82, d2: 0.97, max: 100}]
    ExpDecay { d1: f64, d2: f64, max: usize },

    #[live {begin: 0.0, end: 1.0}]
    Pow { begin: f64, end: f64 },
    #[live {cp0: 0.0, cp1: 0.0, cp2: 1.0, cp3: 1.0}]
    Bezier {
        cp0: f64,
        cp1: f64,
        cp2: f64,
        cp3: f64,
    },
}

impl Ease {
    /// The ease curve at `t`. It runs through `makepad_tween::Easing` like the Animator's `Ease`,
    /// so there's one copy of the math.
    pub fn map(&self, t: f64) -> f64 {
        use makepad_tween::Easing as E;
        let easing = match *self {
            Self::Linear => E::Linear,
            Self::None => E::Instant,
            Self::Constant(c) => E::Constant(c),
            Self::InQuad => E::InQuad,
            Self::OutQuad => E::OutQuad,
            Self::InOutQuad => E::InOutQuad,
            Self::InCubic => E::InCubic,
            Self::OutCubic => E::OutCubic,
            Self::InOutCubic => E::InOutCubic,
            Self::InQuart => E::InQuart,
            Self::OutQuart => E::OutQuart,
            Self::InOutQuart => E::InOutQuart,
            Self::InQuint => E::InQuint,
            Self::OutQuint => E::OutQuint,
            Self::InOutQuint => E::InOutQuint,
            Self::InSine => E::InSine,
            Self::OutSine => E::OutSine,
            Self::InOutSine => E::InOutSine,
            Self::InExp => E::InExp,
            Self::OutExp => E::OutExp,
            Self::InOutExp => E::InOutExp,
            Self::InCirc => E::InCirc,
            Self::OutCirc => E::OutCirc,
            Self::InOutCirc => E::InOutCirc,
            Self::InElastic => E::InElastic,
            Self::OutElastic => E::OutElastic,
            Self::InOutElastic => E::InOutElastic,
            Self::InBack => E::InBack,
            Self::OutBack => E::OutBack,
            Self::InOutBack => E::InOutBack,
            Self::InBounce => E::InBounce,
            Self::OutBounce => E::OutBounce,
            Self::InOutBounce => E::InOutBounce,
            Self::ExpDecay { d1, d2, max } => E::exp_decay(d1, d2, max),
            Self::Pow { begin, end } => E::pow(begin, end),
            Self::Bezier { cp0, cp1, cp2, cp3 } => E::Bezier {
                x1: cp0,
                y1: cp1,
                x2: cp2,
                y2: cp3,
            },
        };
        easing.map(t)
    }
}

#[cfg(test)]
mod ease_tests {
    use super::*;

    #[test]
    fn keyboard_curves_match_the_precise_bezier() {
        // UIKit's ease-in-out, ease-in and ease-out, which `hal_intake` sends as the keyboard's ease
        for [x1, y1, x2, y2] in [[0.42, 0.0, 0.58, 1.0], [0.42, 0.0, 1.0, 1.0], [0.0, 0.0, 0.58, 1.0]] {
            let ease = Ease::Bezier { cp0: x1, cp1: y1, cp2: x2, cp3: y2 };
            let precise = makepad_tween::Easing::css(x1, y1, x2, y2);
            let mut prev = 0.0;
            for i in 0..=100_000 {
                let t = i as f64 / 100_000.0;
                let mix = ease.map(t);
                assert!((mix - precise.map(t)).abs() < 1e-6, "{ease:?} is off at t = {t}");
                assert!(mix >= prev, "{ease:?} steps backwards at t = {t}");
                prev = mix;
            }
        }
    }
}

#[derive(Clone, Debug)]
pub enum VirtualKeyboardEvent {
    WillShow {
        time: f64,
        /// Keyboard bottom occlusion in Makepad layout points.
        height: f64,
        duration: f64,
        ease: Ease,
    },
    WillHide {
        time: f64,
        /// Keyboard bottom occlusion in Makepad layout points.
        height: f64,
        duration: f64,
        ease: Ease,
    },
    DidShow {
        time: f64,
        /// Keyboard bottom occlusion in Makepad layout points.
        height: f64,
    },
    DidHide {
        time: f64,
    },
}

#[derive(Clone, Default, Debug)]
pub struct NextFrameEvent {
    pub frame: u64,
    pub time: f64,
    pub set: HashSet<NextFrame>,
}

#[derive(Clone, Debug)]
pub struct TimerEvent {
    pub time: Option<f64>,
    pub timer_id: u64,
}

#[derive(Clone, Debug, Default, Eq, Hash, Copy, PartialEq)]
pub struct Trigger {
    pub id: LiveId,
    pub from: Area,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TriggerHitEvent(pub Vec<Trigger>);

#[derive(Clone, Debug)]
pub struct WebSocketErrorEvent {
    pub socket_id: LiveId,
    pub error: String,
}

#[derive(Clone, Debug)]
pub struct WebSocketMessageEvent {
    pub socket_id: LiveId,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Copy, Hash)]
pub struct NextFrame(pub u64);

impl NextFrame {
    pub fn is_event(&self, event: &Event) -> Option<NextFrameEvent> {
        // Ids start at 1, so the default id never fires.
        if self.0 == 0 {
            return None;
        }
        if let Event::NextFrame(ne) = event {
            if ne.set.contains(&self) {
                return Some(ne.clone());
            }
        }
        None
    }
}

#[derive(Copy, Clone, Debug, Default)]
pub struct Timer(pub u64);

impl Timer {
    pub fn is_event(&self, event: &Event) -> Option<TimerEvent> {
        if let Event::Timer(te) = event {
            if te.timer_id == self.0 {
                return Some(te.clone());
            }
        }
        None
    }

    pub fn is_timer(&self, event: &TimerEvent) -> Option<TimerEvent> {
        if event.timer_id == self.0 {
            return Some(event.clone());
        }
        None
    }

    pub fn empty() -> Timer {
        Timer(0)
    }

    pub fn is_empty(&self) -> bool {
        self.0 == 0
    }
}

#[cfg(target_arch = "wasm32")]
use crate::makepad_wasm_bridge::ToWasmMsg;

#[cfg(target_arch = "wasm32")]
use crate::makepad_wasm_bridge::ToWasmMsgRef;

// ---------------------------------------------------------------------------
// Selection handle drag (mobile)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionHandleKind {
    Start,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionHandlePhase {
    Begin,
    Move,
    End,
}

#[derive(Clone, Debug)]
pub struct SelectionHandleDragEvent {
    pub handle: SelectionHandleKind,
    pub phase: SelectionHandlePhase,
    pub abs: crate::makepad_math::Vec2d,
    pub time: f64,
}

#[cfg(target_arch = "wasm32")]
#[derive(Clone, Debug)]
pub struct ToWasmMsgEvent {
    pub id: LiveId,
    pub msg: ToWasmMsg,
    pub offset: usize,
}

#[cfg(target_arch = "wasm32")]
impl ToWasmMsgEvent {
    pub fn as_ref(&self) -> ToWasmMsgRef<'_> {
        self.msg.as_ref_at(self.offset)
    }
}

#[cfg(test)]
mod event_id_tests {
    /// Every `to_u32` arm has its own id, and `name_from_u32` names that id after the same
    /// variant: event names, recordings, the flight recorder and inspect events key on it.
    #[test]
    fn every_event_id_is_unique_and_named_after_its_variant() {
        let src = include_str!("event.rs");
        let body = src.split("pub fn to_u32(&self) -> u32 {").nth(1).unwrap().split("\n    }\n").next().unwrap();
        let mut seen = std::collections::HashMap::new();
        let mut gated = false;
        for line in body.lines().map(str::trim) {
            // an arm under a #[cfg(..)] is unique like any other; its name only exists on that target
            if line.starts_with("#[cfg") { gated = true; continue; }
            if !line.starts_with("Self::") { continue; }
            let (pattern, id) = line.split_once("=>").unwrap();
            let name: String = pattern["Self::".len()..].chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            let id: u32 = id.trim().trim_end_matches(',').parse().unwrap();
            if let Some(other) = seen.insert(id, name.clone()) { panic!("event id {id} is used by both {other} and {name}"); }
            if !std::mem::take(&mut gated) { assert_eq!(super::Event::name_from_u32(id), name, "event id {id}"); }
        }
        assert!(seen.len() > 90, "parsed only {} to_u32 arms", seen.len());
    }
}
