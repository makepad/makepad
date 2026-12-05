#[path = "confirmation.rs"]
mod confirmation;

use crate::file_dialogs::{FileDialog, VirtualFileLimits};
use crate::print::{PrintId, PrintJob};
use crate::script::HostGrants;

use crate::ar::{ArCaps, ArConfig, ArHit, ThermalState};

use {
    crate::{
        area::Area,
        cursor::MouseCursor,
        cx::{Cx, CxRef, GpuBackend, OsType, XrCapabilities},
        display_context::{NativeAppearance, ScreenOrientation, SystemBarAppearance},
        draw_list::DrawListId,
        draw_pass::{CxDrawPassParent, CxDrawPassRect, DrawPassId, PassReader},
        dvec2,
        event::keyboard::{CharOffset, ClipboardWrite},
        event::xr::XrAnchor,
        event::{
            video_playback::CameraPreviewMode, DigitId, DragItem, Event, NextFrame, QuitReason,
            QuitRequestedEvent, ScrollDirection, ScrollEvent, Timer, TouchPoint, Trigger,
            VideoSource,
        },
        gpu_info::GpuInfo,
        ime::TextInputConfig,
        macos_menu::MacosMenu,
        makepad_futures::executor::Spawner,
        makepad_live_id::*,
        makepad_math::{Rect, Vec2Index, Vec2d},
        makepad_network::HttpRequest,
        makepad_script::value::ScriptHandle,
        shared_bytes::HostBuf,
        texture::{Texture, TextureId},
        window::WindowVisuals,
        window::{CxWindow, NoticePlace, WindowId},
    },
    std::{
        any::{Any, TypeId},
        ops::Range,
        rc::Rc,
    },
};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenUrlInPlace {
    Yes,
    No,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CxThreadPriority {
    #[default]
    Normal,
    UserInteractive,
    UserInitiated,
    Utility,
    Background,
    Idle,
}

/// A redraw asked during a draw event for a list the drawing had not recorded yet.
#[derive(Clone, Copy)]
pub(crate) struct InDrawRedraw {
    pub(crate) list: DrawListId,
    /// and every list drawn inside it
    pub(crate) children: bool,
    /// who asked (frame sources)
    pub(crate) by: &'static std::panic::Location<'static>,
}

/// How the person uses the XR display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XrDisplayKind { Worn, Handheld }

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct XrFrameCpuBreakdown {
    pub total_ms: f64,
    pub wait_frame_ms: f64,
    pub begin_frame_ms: f64,
    pub locate_space_ms: f64,
    pub locate_views_ms: f64,
    pub acquire_swapchain_ms: f64,
    pub wait_swapchain_ms: f64,
    pub acquire_depth_ms: f64,
    pub update_prepare_ms: f64,
    pub update_dispatch_ms: f64,
    pub next_frame_ms: f64,
    pub draw_event_ms: f64,
    pub compile_shaders_ms: f64,
    pub repaint_ms: f64,
    pub repaint_wait_inflight_ms: f64,
    pub repaint_prepare_textures_ms: f64,
    pub repaint_record_draw_ms: f64,
    pub repaint_submit_ms: f64,
    pub repaint_texture_upload_count: u32,
    pub repaint_texture_upload_bytes: u64,
    pub repaint_packet_buffer_count: u32,
    pub repaint_packet_buffer_bytes: u64,
    pub repaint_geometry_upload_bytes: u64,
    pub repaint_descriptor_set_count: u32,
    pub repaint_draw_items: u64,
    pub repaint_draw_calls: u64,
    pub repaint_packets: u64,
    pub repaint_instances: u64,
    pub repaint_indices: u64,
    pub depth_readback_ms: f64,
    pub end_frame_ms: f64,
    pub resize_projection_ms: f64,
}

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    static XR_HAPTICS: std::cell::RefCell<Vec<crate::event::xr::XrHapticPulse>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A system haptic (`Cx::haptic_feedback`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HapticFeedback { Click, VirtualKey, Tick }

pub trait CxOsApi {
    fn init_cx_os(&mut self);

    fn start_stdin_service(&mut self) {}
    fn pre_start() -> bool {
        false
    }

    fn open_url(&mut self, url: &str, in_place: OpenUrlInPlace);

    fn browser_update_url(&mut self, _url: &str, _replace: bool) {}

    fn browser_history_go(&mut self, _delta: i32) {}

    /// Platform hook shared by native and synthetic pointer injection. Cocoa
    /// uses it to activate the clicked window before the down is dispatched.
    fn activate_window_on_pointer_down(&mut self, _window_id: WindowId) {}

    /// Re-evaluate any platform pacing override after widget capture state
    /// may have changed in a pointer callback.
    fn update_pointer_capture_pacing(&mut self) {}

    fn seconds_since_app_start(&self) -> f64;

    fn default_window_size(&self) -> Vec2d {
        dvec2(800., 600.)
    }

    fn max_texture_width() -> usize {
        4096
    }

    fn in_xr_mode(&self) -> bool {
        false
    }

    fn micro_zbias_step(&self) -> f32 {
        0.00001
    }

    fn xr_render_scale(&self) -> Option<f64> {
        None
    }

    fn xr_gpu_frame_time_ms(&self) -> Option<f64> {
        None
    }

    fn xr_frame_cpu_time_ms(&self) -> Option<f64> {
        None
    }

    fn xr_render_cpu_time_ms(&self) -> Option<f64> {
        None
    }

    fn xr_depth_readback_cpu_time_ms(&self) -> Option<f64> {
        None
    }

    fn xr_frame_cpu_breakdown(&self) -> Option<XrFrameCpuBreakdown> {
        None
    }

    fn xr_display_refresh_rate_hz(&self) -> Option<f64> {
        None
    }

    fn xr_effective_frame_rate_hz(&self) -> Option<f64> {
        None
    }

    /// The view and projection of each eye the next XR frame draws with, in tracking space:
    /// what a renderer culls and picks levels of detail by under XR.
    fn xr_eye_matrices(&self) -> Option<[(crate::makepad_math::Mat4f, crate::makepad_math::Mat4f); 2]> {
        None
    }

    /// The newest XR frame as the HAL gave it: its predicted display time (HAL clock, ns) and the
    /// frame (head, eyes, controllers, hands) in its wire form (`makepad_hal::XrFrame`,
    /// `buffers::Wire`): what a remote renderer is sent to draw that frame.
    fn xr_frame_wire(&self) -> Option<(u64, Vec<u8>)> {
        None
    }

    /*
    fn web_socket_open(&mut self, url: String, rec: WebSocketAutoReconnect) -> WebSocket;
    fn web_socket_send(&mut self, socket: WebSocket, data: Vec<u8>);*/
}

/// A set of screen edges, for [`Cx::defer_system_gestures`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScreenEdges(u8);

impl ScreenEdges {
    pub const NONE: ScreenEdges = ScreenEdges(0);
    pub const TOP: ScreenEdges = ScreenEdges(1);
    pub const LEFT: ScreenEdges = ScreenEdges(2);
    pub const BOTTOM: ScreenEdges = ScreenEdges(4);
    pub const RIGHT: ScreenEdges = ScreenEdges(8);
    pub const ALL: ScreenEdges = ScreenEdges(15);

    pub const fn with(self, other: ScreenEdges) -> ScreenEdges {
        ScreenEdges(self.0 | other.0)
    }

    pub const fn contains(self, other: ScreenEdges) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

#[derive(PartialEq)]
pub enum CxOsOp {
    // ---- child windows and domains of the HAL client (HAL.md 5c / 5d)
    /// Resizes a child's embedded window (points) and sets its dpi.
    #[cfg(not(target_arch = "wasm32"))]
    ChildGeom { child: u32, window: crate::event::LentId, size: Vec2d, dpi: f64 },
    /// An event for a child, in the child window's coordinates: `makepad_hal::buffers::pack_forward`.
    #[cfg(not(target_arch = "wasm32"))]
    ForwardEvent { child: u32, window: crate::event::LentId, packed: Vec<u8> },
    /// The child holds the keyboard, IME, cursor and clipboard; its siblings lose them.
    #[cfg(not(target_arch = "wasm32"))]
    FocusChild(u32),
    /// Asks the child to close its window.
    #[cfg(not(target_arch = "wasm32"))]
    CloseChildWindow { child: u32, window: crate::event::LentId },
    #[cfg(not(target_arch = "wasm32"))]
    StartDomain { request: u32, app: String, args: String },
    #[cfg(not(target_arch = "wasm32"))]
    StopDomain { domain: u32, kill: bool },
    #[cfg(not(target_arch = "wasm32"))]
    RelaunchDomain(u32),
    #[cfg(not(target_arch = "wasm32"))]
    ListDomains(u32),
    #[cfg(not(target_arch = "wasm32"))]
    SetOwnChrome(bool),

    OpenUrl { url: String, in_place: OpenUrlInPlace },
    BrowserUpdateUrl { url: String, replace: bool },
    BrowserHistoryGo(i32),
    CreateWindow(WindowId),
    CreatePopupWindow {
        window_id: WindowId,
        parent_window_id: WindowId,
        position: Vec2d,
        size: Vec2d,
        grab_keyboard: bool,
    },
    ResizeWindow(WindowId, Vec2d),
    RepositionWindow(WindowId, Vec2d),
    CloseWindow(WindowId),
    MinimizeWindow(WindowId),
    Deminiaturize(WindowId),
    MaximizeWindow(WindowId),
    FullscreenWindow(WindowId),
    NormalizeWindow(WindowId),
    RestoreWindow(WindowId),
    HideWindow(WindowId),
    /// Shows a hidden window again and brings it (and the app) to the front.
    ShowWindow(WindowId),
    /// The window's own close button (an app-drawn caption's): the app gets
    /// `WindowCloseRequested`, as for a native close, and the window closes if it accepts.
    RequestCloseWindow(WindowId),
    /// A dropdown window (`WindowHandle::show_at_tray`): sized to the points given, shown at
    /// the tray's icon.
    ShowWindowAtTray(WindowId, LiveId, Vec2d),
    ShowWindowNotice(WindowId, NoticePlace),
    HideWindowButtons(WindowId),
    ShowWindowButtons(WindowId),
    /// Centre the native window buttons (macOS traffic lights) on this
    /// distance below the window's top edge, in points: a caption row of
    /// another height than the system's keeps them in line. No-op elsewhere.
    CenterWindowButtons(WindowId, f64),
    /// The caption this window draws (the strip that drags it) and the window buttons in it
    /// (layout points, zero: none) and whether it is dark: the HAL's `WindowCaption`, by which
    /// `makepad run` places its JIT ring in the caption. Pushed when it changes.
    SetWindowCaption(WindowId, Rect, Rect, bool),
    SetTopmost(WindowId, bool),
    /// `true`: drop the native maximized-state border/titlebar strip a
    /// backend would otherwise keep (Windows only; other backends ignore
    /// it) so a maximized window reads as a clean fullscreen picture
    /// rather than a decorated window pinned to the work area.
    SetChromelessWhenMaximized(WindowId, bool),
    SetWindowTitle(WindowId, String),
    SetWindowVisuals(WindowId, WindowVisuals),
    /// macOS only: the dpi a window lays its UI out at instead of the native one,
    /// which keeps the traffic lights centered in a caption bar that zooms with the UI.
    SetWindowDpiOverride(WindowId, Option<f64>),
    ShowInDock(bool),
    /// Bring the app and its windows to the front, restoring a minimized
    /// one where the backend can (a relaunch of a single-instance app).
    /// Honored on macOS, Windows and X11; a `--remote` or hidden instance
    /// never takes focus.
    ActivateApp,
    /// FPS-style pointer lock: `true` hides the cursor and freezes it in
    /// place while mouse deltas keep arriving (as synthesized absolute
    /// positions, so existing MouseMove consumers work unchanged); `false`
    /// releases. Backends without support ignore it.
    LockMousePointer(bool),
    /// Widget-scoped pointer pin for value scrubbing: cursor stays at its
    /// press point (hidden) while deltas keep flowing; restored in place
    /// on release. Engage at the drag threshold, never on the press.
    PinMousePointer(bool),
    /// Per-frame lock maintenance, pushed by the captured app every frame:
    /// re-pins the hardware cursor. Exists because OS-level disassociation
    /// proves unreliable on some systems (it silently drops on app
    /// deactivation and other events) — SDL's fallback is the same
    /// warp-every-frame. No-op when unlocked or unsupported.
    RepinMousePointer,
    /// Tints the system bar (status/navigation bar) icons: `true` requests
    /// dark icons, `false` requests light icons. Honored on Android and iOS
    /// (iOS only has a status bar).
    SetSystemBarDarkIcons(bool),
    /// Locks the screen orientation, or releases the lock. Honored on
    /// Android and iOS.
    SetScreenOrientation(ScreenOrientation),
    /// Keeps the display from dimming and sleeping while `true`. Honored on
    /// Android and iOS.
    SetKeepScreenOn(bool),
    /// Makes the OS-drawn parts of the app look light or dark.
    /// See [`Cx::set_native_appearance`].
    SetNativeAppearance(NativeAppearance),
    BoostFrameRate,
    /// Asks the OS to defer its own edge gestures (the home-indicator swipe,
    /// the status-bar and control-centre pulls) on these screen edges, so
    /// the first swipe from such an edge reaches the app. Honored on iOS.
    DeferSystemGestures(ScreenEdges),

    // The `Rect` is the caret/composition line's bounding box (top-left + size,
    // line height included), so each backend can ask the OS to place the IME
    // candidate window directly above/below the line instead of over it.
    ShowTextIME(Area, Rect, TextInputConfig),
    HideTextIME,
    SyncImeState {
        text: String,
        selection: Range<CharOffset>,
        composition: Option<Range<CharOffset>>,
    },
    SetCursor(MouseCursor),
    StartTimer {
        timer_id: u64,
        interval: f64,
        repeats: bool,
    },
    StopTimer(u64),
    Quit,
    /// Keeps the app running and answers a held system quit request as cancelled.
    CancelQuit,

    StartDragging(Vec<DragItem>),
    /// Begin an operating-system drag whose destination may be another
    /// application. This is deliberately separate from `StartDragging`:
    /// several Makepad widgets use that operation for the framework's
    /// immediate, synthetic in-window drag protocol.
    StartExternalDragging {
        window_id: WindowId,
        items: Vec<crate::event::DragOutFile>,
        image: Option<crate::event::DragImage>,
    },
    UpdateMacosMenu(MacosMenu),
    SetTray(crate::tray::TrayIcon),
    RemoveTray(LiveId),
    SetAppBadge(Option<String>),
    RequestAttention,
    PostNotification(crate::notification::Notification),
    RemoveNotification(LiveId),
    ShowClipboardActions {
        has_selection: bool,
        rect: Rect,
        keyboard_shift: f64,
    },
    HideClipboardActions,
    CopyToClipboard(ClipboardWrite),
    /// `Cx::read_clipboard`'s request, in line with the copies asked before it.
    ReadClipboard(u64),
    ReadPrimarySelection(u64),
    ShareText(String),
    SetPrimarySelection(String),
    ShowSelectionHandles {
        start: Vec2d,
        end: Vec2d,
    },
    UpdateSelectionHandles {
        start: Vec2d,
        end: Vec2d,
    },
    HideSelectionHandles,
    A11yUpdate { window: WindowId, bytes: Vec<u8> },
    A11yActionDone { req: u64, result: u8, refused: Option<String> },
    A11yTypeDone { req: u64, refused: Option<String> },
    A11yLookupDone { seq: u32 },
    A11yHostLookupDone { req: u64 },

    OpenPermissionSettings(crate::permission::Permission),
    CheckPermission {
        permission: crate::permission::Permission,
        request_id: i32,
    },
    RequestPermission {
        permission: crate::permission::Permission,
        request_id: i32,
    },

    StartLocationUpdates,
    StopLocationUpdates,

    /// A system haptic (Android under the HAL).
    #[cfg(target_os = "android")]
    HapticFeedback(HapticFeedback),

    HttpRequest {
        request_id: LiveId,
        request: HttpRequest,
    },
    CancelHttpRequest {
        request_id: LiveId,
    },
    #[cfg(target_arch = "wasm32")]
    #[allow(private_interfaces)]
    StorageRequest(crate::storage::StorageRequest),
    #[cfg(target_arch = "wasm32")]
    StorageRequestError {
        request_id: crate::storage::StorageRequestId,
        op: crate::storage::StorageOp,
        error: crate::storage::StorageError,
    },

    PrepareVideoPlayback(
        LiveId,
        VideoSource,
        CameraPreviewMode,
        u32,
        TextureId,
        bool,
        bool,
    ),
    NativeLayerCreate {
        id: crate::native_layer::NativeLayerId,
        content: crate::native_layer::NativeContent,
    },
    NativeLayerOp {
        id: crate::native_layer::NativeLayerId,
        op: crate::native_layer::NativeLayerOperation,
    },
    NativeLayerDestroy {
        id: crate::native_layer::NativeLayerId,
    },
    PrepareAudioPlayback(LiveId, VideoSource, bool, bool),
    BeginVideoPlayback(LiveId),
    PauseVideoPlayback(LiveId),
    ResumeVideoPlayback(LiveId),
    MuteVideoPlayback(LiveId),
    UnmuteVideoPlayback(LiveId),
    CleanupVideoPlaybackResources(LiveId),
    SeekVideoPlayback(LiveId, u64),
    SetVideoVolume(LiveId, f64),
    SetVideoPlaybackRate(LiveId, f64),
    SelectVideoTrack(LiveId, usize),
    SelectAudioTrack(LiveId, usize),

    PrintPdf(PrintId, PrintJob),
    SaveFileDialog(FileDialog),
    SelectFileDialog(FileDialog),
    SaveFolderDialog(FileDialog),
    SelectFolderDialog(FileDialog),

    XrStartPresenting,
    XrSetRenderScale(f32),
    XrSetLocalAnchor(XrAnchor),
    XrSetLocalFloor(f32),
    XrAdvertiseAnchor(XrAnchor),
    XrDiscoverAnchor(u8),
    XrStopPresenting,
}

impl CxOsOp {
    /// The variant's name (what `Debug` prints; the payload is not shown).
    pub fn name(&self) -> &'static str {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            Self::ChildGeom { .. } => "ChildGeom",
            #[cfg(not(target_arch = "wasm32"))]
            Self::ForwardEvent { .. } => "ForwardEvent",
            #[cfg(not(target_arch = "wasm32"))]
            Self::FocusChild(..) => "FocusChild",
            #[cfg(not(target_arch = "wasm32"))]
            Self::CloseChildWindow { .. } => "CloseChildWindow",
            #[cfg(not(target_arch = "wasm32"))]
            Self::StartDomain { .. } => "StartDomain",
            #[cfg(not(target_arch = "wasm32"))]
            Self::StopDomain { .. } => "StopDomain",
            #[cfg(not(target_arch = "wasm32"))]
            Self::RelaunchDomain(..) => "RelaunchDomain",
            #[cfg(not(target_arch = "wasm32"))]
            Self::ListDomains(..) => "ListDomains",
            #[cfg(not(target_arch = "wasm32"))]
            Self::SetOwnChrome(..) => "SetOwnChrome",
            Self::OpenUrl { .. } => "OpenUrl",
            Self::BrowserUpdateUrl { .. } => "BrowserUpdateUrl",
            Self::BrowserHistoryGo(..) => "BrowserHistoryGo",
            Self::CreateWindow(..) => "CreateWindow",
            Self::CreatePopupWindow { .. } => "CreatePopupWindow",
            Self::CloseWindow(..) => "CloseWindow",
            Self::MinimizeWindow(..) => "MinimizeWindow",
            Self::Deminiaturize(..) => "Deminiaturize",
            Self::MaximizeWindow(..) => "MaximizeWindow",
            Self::FullscreenWindow(..) => "FullscreenWindow",
            Self::NormalizeWindow(..) => "NormalizeWindow",
            Self::RestoreWindow(..) => "RestoreWindow",
            Self::HideWindow(..) => "HideWindow",
            Self::ShowWindow(..) => "ShowWindow",
            Self::RequestCloseWindow(..) => "RequestCloseWindow",
            Self::ShowWindowAtTray(..) => "ShowWindowAtTray",
            Self::ShowWindowNotice(..) => "ShowWindowNotice",
            Self::HideWindowButtons(..) => "HideWindowButtons",
            Self::ShowWindowButtons(..) => "ShowWindowButtons",
            Self::CenterWindowButtons(..) => "CenterWindowButtons",
            Self::SetWindowCaption(..) => "SetWindowCaption",
            Self::SetTopmost(..) => "SetTopmost",
            Self::SetChromelessWhenMaximized(..) => "SetChromelessWhenMaximized",
            Self::SetWindowTitle(..) => "SetWindowTitle",
            Self::SetWindowVisuals(..) => "SetWindowVisuals",
            Self::SetWindowDpiOverride(..) => "SetWindowDpiOverride",
            Self::ShowInDock(..) => "ShowInDock",
            Self::ActivateApp => "ActivateApp",
            Self::LockMousePointer(..) => "LockMousePointer",
            Self::PinMousePointer(..) => "PinMousePointer",
            Self::RepinMousePointer => "RepinMousePointer",
            Self::SetSystemBarDarkIcons(..) => "SetSystemBarDarkIcons",
            Self::SetNativeAppearance(..) => "SetNativeAppearance",
            Self::BoostFrameRate => "BoostFrameRate",
            Self::DeferSystemGestures(..) => "DeferSystemGestures",
            Self::SetScreenOrientation(..) => "SetScreenOrientation",
            Self::SetKeepScreenOn(..) => "SetKeepScreenOn",

            Self::ShowTextIME(..) => "ShowTextIME",
            Self::HideTextIME => "HideTextIME",
            Self::SyncImeState { .. } => "SyncImeState",
            Self::SetCursor(..) => "SetCursor",
            Self::StartTimer { .. } => "StartTimer",
            Self::StopTimer(..) => "StopTimer",
            Self::Quit => "Quit",
            Self::CancelQuit => "CancelQuit",

            Self::StartDragging(..) => "StartDragging",
            Self::StartExternalDragging { .. } => "StartExternalDragging",
            Self::UpdateMacosMenu(..) => "UpdateMacosMenu",
            Self::SetTray(..) => "SetTray",
            Self::RemoveTray(..) => "RemoveTray",
            Self::SetAppBadge(..) => "SetAppBadge",
            Self::RequestAttention => "RequestAttention",
            Self::PostNotification(..) => "PostNotification",
            Self::RemoveNotification(..) => "RemoveNotification",
            Self::ShowClipboardActions { .. } => "ShowClipboardActions",
            Self::HideClipboardActions => "HideClipboardActions",
            Self::CopyToClipboard(..) => "CopyToClipboard",
            Self::ReadClipboard(..) => "ReadClipboard",
            Self::ReadPrimarySelection(..) => "ReadPrimarySelection",
            Self::ShareText(..) => "ShareText",
            Self::SetPrimarySelection(..) => "SetPrimarySelection",
            Self::ShowSelectionHandles { .. } => "ShowSelectionHandles",
            Self::UpdateSelectionHandles { .. } => "UpdateSelectionHandles",
            Self::HideSelectionHandles => "HideSelectionHandles",
            Self::A11yUpdate { .. } => "A11yUpdate",
            Self::A11yActionDone { .. } => "A11yActionDone",
            Self::A11yTypeDone { .. } => "A11yTypeDone",
            Self::A11yLookupDone { .. } => "A11yLookupDone",
            Self::A11yHostLookupDone { .. } => "A11yHostLookupDone",

            Self::OpenPermissionSettings(_) => "OpenPermissionSettings",
            Self::CheckPermission { .. } => "CheckPermission",
            Self::RequestPermission { .. } => "RequestPermission",
            Self::StartLocationUpdates => "StartLocationUpdates",
            Self::StopLocationUpdates => "StopLocationUpdates",
            #[cfg(target_os = "android")]
            Self::HapticFeedback(..) => "HapticFeedback",

            Self::HttpRequest { .. } => "HttpRequest",
            Self::CancelHttpRequest { .. } => "CancelHttpRequest",
            #[cfg(target_arch = "wasm32")]
            Self::StorageRequest(..) => "StorageRequest",
            #[cfg(target_arch = "wasm32")]
            Self::StorageRequestError { .. } => "StorageRequestError",

            Self::NativeLayerCreate { .. } => "NativeLayerCreate",
            Self::NativeLayerOp { .. } => "NativeLayerOp",
            Self::NativeLayerDestroy { .. } => "NativeLayerDestroy",
            Self::PrepareVideoPlayback(..) => "PrepareVideoPlayback",
            Self::PrepareAudioPlayback(..) => "PrepareAudioPlayback",
            Self::BeginVideoPlayback(..) => "BeginVideoPlayback",
            Self::PauseVideoPlayback(..) => "PauseVideoPlayback",
            Self::ResumeVideoPlayback(..) => "ResumeVideoPlayback",
            Self::MuteVideoPlayback(..) => "MuteVideoPlayback",
            Self::UnmuteVideoPlayback(..) => "UnmuteVideoPlayback",
            Self::CleanupVideoPlaybackResources(..) => "CleanupVideoPlaybackResources",
            Self::SeekVideoPlayback(..) => "SeekVideoPlayback",
            Self::SetVideoVolume(..) => "SetVideoVolume",
            Self::SetVideoPlaybackRate(..) => "SetVideoPlaybackRate",
            Self::SelectVideoTrack(..) => "SelectVideoTrack",
            Self::SelectAudioTrack(..) => "SelectAudioTrack",
            Self::PrintPdf(..) => "PrintPdf",
            Self::SaveFileDialog(..) => "SaveFileDialog",
            Self::SelectFileDialog(..) => "SelectFileDialog",
            Self::SaveFolderDialog(..) => "SaveFolderDialog",
            Self::SelectFolderDialog(..) => "SelectFolderDialog",
            Self::ResizeWindow(..) => "ResizeWindow",
            Self::RepositionWindow(..) => "RepositionWindow",

            Self::XrStartPresenting => "XrStartPresenting",
            Self::XrSetRenderScale(_) => "XrSetRenderScale",
            Self::XrStopPresenting => "XrStopPresenting",
            Self::XrAdvertiseAnchor(_) => "XrAdvertiseAnchor",
            Self::XrSetLocalAnchor(_) => "XrSetLocalAnchor",
            Self::XrSetLocalFloor(_) => "XrSetLocalFloor",
            Self::XrDiscoverAnchor(_) => "XrDiscoverAnchor",
        }
    }
}

impl std::fmt::Debug for CxOsOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl Cx {
    /// Update a named dynamic uniform on one retained draw item without
    /// invalidating its immutable instance publication.
    pub fn set_draw_item_uniform(
        &mut self,
        list: DrawListId,
        item: usize,
        name: LiveId,
        value: &[f32],
    ) -> bool {
        // A stale (list, item) after eviction or re-recording is a no-op,
        // never a UI-thread panic.
        let draw_items = &self.draw_lists[list].draw_items;
        let Some(shader) = (item < draw_items.len())
            .then(|| draw_items[item].draw_call())
            .flatten()
            .map(|call| call.draw_shader_id)
        else {
            return false;
        };
        let Some(input) = self.draw_shaders[shader.index]
            .mapping
            .dyn_uniforms
            .inputs
            .iter()
            .find(|input| input.id == name)
        else {
            return false;
        };
        let offset = input.offset;
        let len = input.slots.min(value.len());
        let draw_list = &mut self.draw_lists[list];
        let changed = draw_list.draw_items.set_dyn_uniform(
            item,
            shader,
            offset,
            &value[..len],
            &mut self.uniform_gen,
        );
        if changed {
            if let Some(pass) = draw_list.draw_pass_id {
                self.passes[pass].paint_dirty = true;
            }
        }
        changed
    }
}

impl Cx {
    pub fn in_draw_event(&self) -> bool {
        self.in_draw_event
    }

    /// Requests a deferred `Event::ScriptReapply` on the next event-loop
    /// iteration. The captured app value is re-applied with
    /// `Apply::ScriptReapply` — no `script_mod` re-run, so runtime
    /// `script_eval!` overrides on the heap are preserved. Widgets that
    /// reference shared heap objects (e.g. `mod.widgets.IMG_MSG_FIT`) pick
    /// up in-place mutations on this re-apply walk.
    ///
    /// Use this when the change you made is a runtime mutation of a shared
    /// heap object — typically a `script_eval!` override.
    pub fn request_script_reapply(&mut self) {
        self.pending_script_reapply = true;
    }

    /// Re-evaluate application Splash with a new stylesheet, preserving text and
    /// other imperative state through `Apply::ScriptReapply`.
    pub fn request_style_reload(&mut self) {
        self.pending_style_reload = true;
        self.pending_live_edit_request = true;
    }

    /// Requests a deferred `Event::LiveEdit` on the next event-loop iteration.
    /// The handler re-runs `script_mod` (re-evaluating any expressions that
    /// reference primitive heap values like `mod.widgets.SAFE_INSET_PAD_TOP`)
    /// and then re-applies the widget tree with `Apply::Rebake`, which
    /// preserves imperative runtime state since the DSL itself is unchanged.
    ///
    /// Use this only when a primitive heap value has changed and that value
    /// is consumed by `script_mod!` block expressions — those expressions are
    /// not re-evaluated by `Apply::ScriptReapply`. The re-run is still a full
    /// tree walk, so prefer `request_script_reapply` when the change can be
    /// modeled as a shared-heap-object mutation instead.
    pub fn request_live_edit(&mut self) {
        self.pending_live_edit_request = true;
    }

    /// Arm the VM's captured-error sink for the live-edit re-run that
    /// follows, so a hot-reloaded block that fails to run is reported to
    /// the caller as well as the log. Called by the `app_main!` expansion,
    /// which is why it is public.
    pub fn live_edit_capture_begin(&mut self) {
        if self.script_vm.is_none() {
            return;
        }
        self.with_vm(|vm| vm.capture_errors());
    }

    /// Take the errors the re-run raised: log them, and keep them for
    /// `take_live_edit_errors`. Public for the `app_main!` expansion.
    pub fn live_edit_capture_end(&mut self) {
        if self.script_vm.is_none() {
            return;
        }
        let errors = self.with_vm(|vm| vm.take_errors());
        for error in &errors {
            crate::error!("live edit: {}", error);
        }
        self.live_edit_errors = errors;
    }

    /// The script errors raised by the most recent live-edit re-run, if any.
    /// Taking them clears the record.
    pub fn take_live_edit_errors(&mut self) -> Vec<String> {
        std::mem::take(&mut self.live_edit_errors)
    }

    /// The `Apply` variant the currently dispatching `Event::LiveEdit` should
    /// be re-applied with — `Reload` for a file-change hot reload, `Rebake`
    /// for a `request_live_edit()` re-bake. `app_main!` reads this; app code
    /// has no reason to.
    pub fn live_edit_apply(&self) -> crate::makepad_script::Apply {
        self.live_edit_apply.clone()
    }

    /// Remap an absolute coordinate from the OS-reported logical-point space
    /// into the layout's logical-point space when a `dpi_override` is active
    /// on the given window. No-op if no override is set or `os_dpi_factor`
    /// hasn't been recorded yet.
    ///
    /// Platform-specific event handlers call this on every `abs` field of
    /// pointer/touch/scroll events so input still hits the right widget when
    /// zoom is active. Android doesn't need it because it divides
    /// raw pixels by the override-aware `dpi_factor` at the source — so this
    /// helper is dead code on those builds, hence the `allow(dead_code)`.
    #[allow(dead_code)]
    pub(crate) fn dpi_override_scale(&self, pos: &mut Vec2d, window_id: WindowId) {
        // Native window callbacks can be delivered after a window has been
        // destroyed.  In that case their Cocoa back-pointer no longer names a
        // live Cx window.  Pointer events are best-effort, so never let a stale
        // callback index the generational pool (and abort the whole app).
        if !self.windows.is_valid(window_id) || !self.windows[window_id].is_created {
            return;
        }
        *pos = self.windows[window_id].remap_dpi_override(*pos);
    }

    pub fn update_safe_inset_script_values(&mut self, insets: crate::event::SafeAreaInsets) {
        use makepad_script::trap::NoTrap;
        let Some(vm) = self.script_vm.as_mut() else {
            return;
        };
        let widgets = vm.heap_mut().module(id!(widgets));
        vm.heap_mut().set_value(
            widgets,
            id!(SAFE_INSET_PAD_TOP).into(),
            insets.top.into(),
            NoTrap,
        );
        vm.heap_mut().set_value(
            widgets,
            id!(SAFE_INSET_PAD_BOTTOM).into(),
            insets.bottom.into(),
            NoTrap,
        );
        vm.heap_mut().set_value(
            widgets,
            id!(SAFE_INSET_PAD_LEFT).into(),
            insets.left.into(),
            NoTrap,
        );
        vm.heap_mut().set_value(
            widgets,
            id!(SAFE_INSET_PAD_RIGHT).into(),
            insets.right.into(),
            NoTrap,
        );
    }

    pub fn xr_capabilities(&self) -> &XrCapabilities {
        &self.xr_capabilities
    }

    pub fn xr_tsdf(&self) -> crate::xr_tsdf::XrTsdfStore {
        crate::xr_tsdf::xr_tsdf_store()
    }

    pub fn xr_render_scale(&self) -> Option<f64> {
        <Self as CxOsApi>::xr_render_scale(self)
    }

    pub fn xr_gpu_frame_time_ms(&self) -> Option<f64> {
        <Self as CxOsApi>::xr_gpu_frame_time_ms(self)
    }

    pub fn xr_frame_cpu_time_ms(&self) -> Option<f64> {
        <Self as CxOsApi>::xr_frame_cpu_time_ms(self)
    }

    pub fn xr_render_cpu_time_ms(&self) -> Option<f64> {
        <Self as CxOsApi>::xr_render_cpu_time_ms(self)
    }

    pub fn xr_depth_readback_cpu_time_ms(&self) -> Option<f64> {
        <Self as CxOsApi>::xr_depth_readback_cpu_time_ms(self)
    }

    pub fn xr_frame_cpu_breakdown(&self) -> Option<XrFrameCpuBreakdown> {
        <Self as CxOsApi>::xr_frame_cpu_breakdown(self)
    }

    pub fn xr_display_refresh_rate_hz(&self) -> Option<f64> {
        <Self as CxOsApi>::xr_display_refresh_rate_hz(self)
    }

    pub fn xr_effective_frame_rate_hz(&self) -> Option<f64> {
        <Self as CxOsApi>::xr_effective_frame_rate_hz(self)
    }

    /// The eyes of the next XR frame (`CxOsApi::xr_eye_matrices`): `[(view, projection); 2]`.
    pub fn xr_eye_matrices(&self) -> Option<[(crate::makepad_math::Mat4f, crate::makepad_math::Mat4f); 2]> {
        <Self as CxOsApi>::xr_eye_matrices(self)
    }

    /// The newest XR frame in its wire form (`CxOsApi::xr_frame_wire`).
    pub fn xr_frame_wire(&self) -> Option<(u64, Vec<u8>)> {
        <Self as CxOsApi>::xr_frame_wire(self)
    }

    pub fn geometry_pool_slot_count(&self) -> usize {
        self.geometries.0.slot_count()
    }

    pub fn geometry_pool_live_count(&self) -> usize {
        self.geometries.0.live_count()
    }

    pub fn draw_list_pool_slot_count(&self) -> usize {
        self.draw_lists.0.slot_count()
    }

    pub fn draw_list_pool_live_count(&self) -> usize {
        self.draw_lists.0.live_count()
    }

    pub fn texture_pool_slot_count(&self) -> usize {
        self.textures.0.slot_count()
    }

    pub fn texture_pool_live_count(&self) -> usize {
        self.textures.0.live_count()
    }

    /// Apply to the calling thread and read the OS setting back. `Applied`
    /// confirms the requested class/nice value, not a scheduling guarantee.
    pub fn set_thread_priority(priority: CxThreadPriority) -> crate::thread::PriorityStatus {
        use crate::thread::PriorityStatus;
        #[cfg(target_vendor = "apple")]
        {
            unsafe extern "C" {
                fn pthread_set_qos_class_self_np(class: u32, relative: i32) -> i32;
                fn pthread_self() -> *mut std::ffi::c_void;
                fn pthread_get_qos_class_np(
                    thread: *mut std::ffi::c_void,
                    class: *mut u32,
                    relative: *mut i32,
                ) -> i32;
            }
            let (class, relative) = match priority {
                CxThreadPriority::UserInteractive => (0x21, 0),
                CxThreadPriority::UserInitiated => (0x19, 0),
                CxThreadPriority::Normal => (0x15, 0),
                CxThreadPriority::Utility => (0x11, 0),
                CxThreadPriority::Background => (0x09, 0),
                CxThreadPriority::Idle => (0x09, -15),
            };
            let mut actual_class = 0;
            let mut actual_relative = 0;
            let applied = unsafe {
                pthread_set_qos_class_self_np(class, relative) == 0
                    && pthread_get_qos_class_np(
                        pthread_self(),
                        &mut actual_class,
                        &mut actual_relative,
                    ) == 0
                    && actual_class == class
                    && actual_relative == relative
            };
            if applied {
                PriorityStatus::Applied
            } else {
                PriorityStatus::Failed
            }
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            unsafe extern "C" {
                fn setpriority(which: i32, who: u32, priority: i32) -> i32;
                fn getpriority(which: i32, who: u32) -> i32;
            }
            // Linux PRIO_PROCESS, who=0 addresses the current task/thread,
            // not the whole process. Keep SCHED_OTHER; no realtime privilege.
            // Interactive uses the process's nice (0 normally), light +1 and
            // utility +5. The ladder is relative to the nice the process was
            // started with: an unprivileged thread can raise its nice but not
            // lower it, so under `nice 10` absolute values below 10 would fail.
            // A boosted (negative) process keeps the absolute ladder.
            static BASE: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
            let base = *BASE.get_or_init(|| {
                unsafe extern "C" {
                    fn getpid() -> i32;
                }
                // the thread group leader's nice: the nice the process was started with
                unsafe { getpriority(0, getpid() as u32) }.clamp(0, 19)
            });
            let step = match priority {
                CxThreadPriority::Normal | CxThreadPriority::UserInteractive => 0,
                CxThreadPriority::UserInitiated => 1,
                CxThreadPriority::Utility => 5,
                CxThreadPriority::Background => 10,
                CxThreadPriority::Idle => 15,
            };
            let nice = (base + step).min(19);
            let applied = unsafe { setpriority(0, 0, nice) == 0 && getpriority(0, 0) == nice };
            if applied {
                PriorityStatus::Applied
            } else {
                PriorityStatus::Failed
            }
        }
        #[cfg(target_os = "windows")]
        {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn GetCurrentThread() -> *mut std::ffi::c_void;
                fn SetThreadPriority(thread: *mut std::ffi::c_void, priority: i32) -> i32;
                fn GetThreadPriority(thread: *mut std::ffi::c_void) -> i32;
            }
            let value = match priority {
                CxThreadPriority::UserInteractive => 2, // HIGHEST, not realtime
                CxThreadPriority::UserInitiated => 1,   // ABOVE_NORMAL
                CxThreadPriority::Normal => 0,
                CxThreadPriority::Utility => -1,
                CxThreadPriority::Background => -2,
                CxThreadPriority::Idle => -15,
            };
            let applied = unsafe {
                let thread = GetCurrentThread();
                SetThreadPriority(thread, value) != 0 && GetThreadPriority(thread) == value
            };
            if applied {
                PriorityStatus::Applied
            } else {
                PriorityStatus::Failed
            }
        }
        #[cfg(not(any(
            target_vendor = "apple",
            target_os = "linux",
            target_os = "android",
            target_os = "windows"
        )))]
        {
            let _ = priority;
            PriorityStatus::BestEffortUnsupported
        }
    }

    pub fn get_ref(&self) -> CxRef {
        CxRef(self.self_ref.clone().unwrap())
    }

    /// Supplies a dependency's bytes by its dependency path (as a package
    /// names it, e.g. `makepad_widgets/resources/Inter.ttf`), so loads of it
    /// are answered from memory instead of the file system or the network
    /// (an app that carries its resources in its own data, such as a
    /// self-contained web build). Takes effect for loads that start after.
    pub fn provide_dependency(&mut self, path: &str, data: Rc<Vec<u8>>) {
        self.dependencies.insert(path.to_string(), crate::cx::CxDependency { data: Some(Ok(data)) });
    }

    pub fn take_dependency(&mut self, path: &str) -> Result<Rc<Vec<u8>>, String> {
        if let Some(data) = self.dependencies.get_mut(path) {
            if let Some(data) = data.data.take() {
                return match data {
                    Ok(data) => Ok(data),
                    Err(s) => Err(s.clone()),
                };
            }
        }

        #[cfg(target_os = "android")]
        if let Some(data) = crate::os::hal::read_asset(path) {
            return Ok(Rc::new(data));
        }

        Err(format!("Dependency not loaded {}", path))
    }

    pub fn get_dependency(&self, path: &str) -> Result<Rc<Vec<u8>>, String> {
        if let Some(data) = self.dependencies.get(path) {
            if let Some(data) = &data.data {
                return match data {
                    Ok(data) => Ok(data.clone()),
                    Err(s) => Err(s.clone()),
                };
            }
        }

        #[cfg(target_os = "android")]
        if let Some(data) = crate::os::hal::read_asset(path) {
            return Ok(Rc::new(data));
        }

        Err(format!("Dependency not loaded {}", path))
    }

    /// Get loaded resource data by the handle's owning heap and value
    /// (`ScriptHandleRef::heap_key` / `as_handle`).
    #[track_caller]
    pub fn get_resource(&self, heap_key: usize, handle: ScriptHandle) -> Option<Rc<Vec<u8>>> {
        // A collect run records every resource the app reads (its assets).
        if let Some(scan) = self.collect_scan() {
            let resources = self.script_data.resources.resources.borrow();
            if let Some(res) = resources.iter().find(|res| res.has_handle(heap_key, handle)) {
                scan.need_asset(res.dependency_path.as_deref().unwrap_or(&res.abs_path));
            }
        }
        if let Some(data) = self.script_data.resources.get_data(heap_key, handle) {
            return Some(data);
        }

        // On web, resources are also available through the dependency table that
        // arrives during ToWasmInit. If a script resource hasn't been promoted to
        // Loaded yet, allow direct dependency lookup as a synchronous fallback.
        if self.os_type().is_web() {
            let resources = self.script_data.resources.resources.borrow();
            if let Some(res) = resources.iter().find(|res| res.has_handle(heap_key, handle)) {
                if let Some(dep_path) = res.dependency_path.as_deref() {
                    if let Ok(data) = self.get_dependency(dep_path) {
                        return Some(data);
                    }
                }
            }
        }

        None
    }

    /// Get the absolute path registered for a script resource handle of
    /// the given heap.
    pub fn get_resource_abs_path(&self, heap_key: usize, handle: ScriptHandle) -> Option<String> {
        let resources = self.script_data.resources.resources.borrow();
        resources
            .iter()
            .find(|res| res.has_handle(heap_key, handle))
            .map(|res| res.abs_path.clone())
    }

    /// Get resource data intended for font parsing.
    ///
    /// This maps local files and stored Android assets, then falls back to
    /// already-loaded resource bytes (required for wasm/network-backed assets).
    pub fn get_resource_font_bytes(&mut self, heap_key: usize, handle: ScriptHandle) -> Option<HostBuf> {
        let path = self.get_resource_abs_path(heap_key, handle)?;
        self.get_resource_font_bytes_by_path(&path)
    }

    /// Font identity captured in its owning script heap. A local handle alone
    /// cannot identify a resource once a draw object leaves that heap.
    pub fn get_resource_font_bytes_by_path(&self, path: &str) -> Option<HostBuf> {
        if let Ok(bytes) = HostBuf::from_file_mmap_or_read(path) {
            return Some(bytes);
        }
        #[cfg(target_os = "android")]
        if let Some(bytes) = self.get_resource_font_asset_bytes_by_path(path) {
            return Some(bytes);
        }
        let resources = self.script_data.resources.resources.borrow();
        let res = resources.iter().find(|res| res.abs_path == path)?;
        if let crate::script::res::CxScriptResourceData::Loaded(data) = &res.data {
            return Some(HostBuf::from_vec(data.as_slice().to_vec()));
        }
        res.dependency_path
            .as_deref()
            .and_then(|path| self.get_dependency(path).ok())
            .map(|data| HostBuf::from_vec(data.as_slice().to_vec()))
    }

    /// Maps an APK font by its resource or dependency path, reusing the mapping across
    /// family loads. Cache actual asset paths so package-root and resource changes can resolve anew.
    #[cfg(target_os = "android")]
    pub fn get_resource_font_asset_bytes_by_path(&self, path: &str) -> Option<HostBuf> {
        let map_asset = |path: &str| {
            let mut assets = self.hal.mapped_font_assets.borrow_mut();
            if let Some(bytes) = assets.get(path) {
                return bytes.clone();
            }
            let bytes = crate::os::hal::map_asset(path);
            assets.insert(path.to_string(), bytes.clone());
            bytes
        };
        let map_dependency = |path: &str| {
            map_asset(path).or_else(|| {
                let package_root = self.package_root.as_deref()?;
                let root_prefix = format!("{}/", package_root);
                if path.starts_with(&root_prefix) {
                    return None;
                }
                map_asset(&format!("{}{}", root_prefix, path))
            })
        };
        if let Some(bytes) = map_dependency(path) {
            return Some(bytes);
        }
        let resources = self.script_data.resources.resources.borrow();
        let res = resources.iter().find(|res| res.abs_path == path)?;
        map_dependency(res.dependency_path.as_deref()?)
    }

    /// The script resource at `path` can never be read in this process: no
    /// resource is registered under it, or its load already failed (a font
    /// left out of the build's font set, an asset missing from the package).
    /// A resource still loading, or not yet loaded, is not unavailable.
    pub fn script_resource_generation(&self) -> u64 {
        self.script_data.resources.generation.get()
    }

    pub fn script_resource_unavailable(&self, path: &str) -> bool {
        let resources = self.script_data.resources.resources.borrow();
        match resources.iter().find(|res| res.abs_path == path) {
            None => true,
            Some(res) => matches!(res.data, crate::script::res::CxScriptResourceData::Error(_)),
        }
    }

    pub fn null_texture(&self) -> Texture {
        self.null_texture.clone()
    }
    pub fn null_cube_texture(&self) -> Texture {
        self.null_cube_texture.clone()
    }
    pub fn redraw_id(&self) -> u64 {
        self.redraw_id
    }

    /// The drawing being recorded: one per draw event, however many draw
    /// contexts it makes (a second window's, an offscreen bake's), and one per
    /// draw context made outside a draw event. A recorder that keeps state
    /// between frames counts frames by it, not by `redraw_id`.
    pub fn drawing_id(&self) -> u64 {
        self.drawing_id
    }

    /// A draw context begins (`CxDraw::new`): a new `redraw_id` for the lists
    /// it records, and, outside a draw event, a drawing of its own.
    pub fn begin_draw_context(&mut self) {
        if !self.in_draw_event {
            self.drawing_id += 1;
            self.drawing_start = self.redraw_id;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.redraw_id == self.drawing_start {
            self.apply_pending_sampler_rebuild();
        }
        self.redraw_id += 1;
    }

    pub fn os_type(&self) -> &OsType {
        &self.os_type
    }

    /// Linux X11: hide the window manager's decorations (the system title
    /// bar) so the app draws its own chrome. Wayland picks client-side
    /// decorations on its own. Call from `Startup`, before the window is
    /// created; windows created afterwards follow the setting.
    pub fn set_linux_custom_window_chrome(&mut self, enable: bool) {
        if let OsType::LinuxWindow(params) = &mut self.os_type {
            params.custom_window_chrome = enable;
        }
    }

    /// The GPU API selected by the active backend.
    pub fn gpu_backend(&self) -> GpuBackend {
        #[cfg(not(target_arch = "wasm32"))]
        {
            match self.hal.info.map(|info| info.backend) {
                Some(makepad_hal::backend_id::METAL) => GpuBackend::Metal,
                Some(makepad_hal::backend_id::VULKAN) => GpuBackend::Vulkan,
                Some(makepad_hal::backend_id::GL) => GpuBackend::OpenGl,
                None if cfg!(target_vendor = "apple") => GpuBackend::Metal,
                None if cfg!(target_os = "linux") => GpuBackend::Vulkan,
                Some(makepad_hal::backend_id::D3D11) => GpuBackend::Direct3d11,
                _ => GpuBackend::Headless,
            }
        }
        #[cfg(target_arch = "wasm32")]
        { GpuBackend::WebGl }
    }

    /// Returns the app's writable data directory path.
    ///
    /// On Android, this is the directory returned by Activity's getFilesDir().
    /// On iOS, this is the Application Support directory.
    /// Returns None on unsupported platforms (e.g. wasm).
    ///
    /// Note that this path is not guaranteed to exist (it doesn't by default on iOS simulators),
    /// so you might need to create it.
    pub fn get_data_dir(&self) -> Option<String> {
        self.os_type.get_data_dir()
    }

    pub fn in_makepad_studio(&self) -> bool {
        self.in_makepad_studio
    }

    /// A host runs this app: Makepad Studio's run view, or a makepad window manager (it launched
    /// the app, adopted it, or the app's HAL shell is the WM's client). The host owns what
    /// surrounds the app: its look (the host's style sheet), its AI pane and its status line.
    /// `in_makepad_studio` alone says a studio socket carries the app's messages.
    pub fn in_host(&self) -> bool {
        self.in_makepad_studio || crate::app_main::hosted_by_window_manager()
    }

    pub fn cpu_cores(&self) -> usize {
        self.cpu_cores
    }
    pub fn gpu_info(&self) -> &GpuInfo {
        &self.gpu_info
    }

    /// The device's answer for sampled 3D textures, or None when there is no native graphics session.
    pub fn sampled_volume_support(&self) -> Option<Result<(), &'static str>> {
        #[cfg(not(target_arch = "wasm32"))]
        { self.hal.info.as_ref().map(makepad_hal::HalInfo::sampled_volume_support) }
        #[cfg(target_arch = "wasm32")]
        { None }
    }

    pub fn update_macos_menu(&mut self, menu: MacosMenu) {
        if !self.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        self.platform_ops.push_back(CxOsOp::UpdateMacosMenu(menu));
    }

    /// The XR display is offscreen (`info_flags::XR_OFFSCREEN`). Its passes paint before every
    /// other pass and render its views side by side (two eyes on a headset, one on a handheld)
    /// into their own colour and depth textures, which the app hands to its encoder.
    pub fn xr_offscreen(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        { self.hal_info_flags() & makepad_hal::info_flags::XR_OFFSCREEN != 0 }
        #[cfg(target_arch = "wasm32")]
        { false }
    }

    /// The drawing under way is the first since an XR frame came (`Event::XrUpdate`): the one
    /// that draws the XR pass for it. An app that draws its XR pass from its desktop's draw walk
    /// draws it only then, so a desktop frame (a redraw of the desktop alone, an animation,
    /// `redraw_all`) never renders the headset's view again.
    pub fn drawing_xr_frame(&self) -> bool {
        self.drawing_xr_frame
    }

    /// Repaints that painted a window since the start: with a remote headset streaming, what
    /// the desktop renders for itself (it renders nothing for the headset's frames alone).
    pub fn window_paints(&self) -> u64 {
        self.window_paints
    }

    /// An offscreen XR display renders its views side by side (two eyes on a headset, one on a
    /// handheld) at `scale` (0.5..2) of each view's pixels per axis. The app scales each view
    /// to its encoder input size. Applies only to offscreen XR passes (`xr_offscreen`).
    pub fn xr_set_supersample(&mut self, scale: f32) {
        #[cfg(not(target_arch = "wasm32"))]
        self.hal_xr_supersample(scale);
        #[cfg(target_arch = "wasm32")]
        let _ = scale;
    }

    /// Multisampling of the XR passes (each view: two eyes on a headset, one on a handheld):
    /// `samples` per pixel (2, 4 or 8 where the GPU has that count, `xr_msaa_counts`; 1 or
    /// anything else: none), resolved into the passes' colour and depth textures at the end of
    /// each view.
    pub fn xr_set_msaa(&mut self, samples: u32) {
        #[cfg(not(target_arch = "wasm32"))]
        self.hal_xr_msaa(samples);
        #[cfg(target_arch = "wasm32")]
        let _ = samples;
    }

    /// The XR passes' samples per pixel now (1: no MSAA).
    pub fn xr_msaa(&self) -> u32 {
        #[cfg(not(target_arch = "wasm32"))]
        { self.hal_xr_msaa_now() }
        #[cfg(target_arch = "wasm32")]
        { 1 }
    }

    /// The MSAA sample counts this GPU has (bit n: 2^n samples per pixel; 1: none).
    pub fn xr_msaa_counts(&self) -> u32 {
        #[cfg(not(target_arch = "wasm32"))]
        { self.hal.info.map_or(1, |i| i.msaa) }
        #[cfg(target_arch = "wasm32")]
        { 1 }
    }

    /// The next XR pass's `[(view, projection); 2]` cameras with the scene-to-room transform
    /// applied, and the pixel size of one view in the pass's target. A single view fills the
    /// target and supplies both entries in the camera pair.
    pub fn xr_pass_eyes(&self) -> Option<([(crate::makepad_math::Mat4f, crate::makepad_math::Mat4f); 2], crate::makepad_math::DVec2)> {
        #[cfg(not(target_arch = "wasm32"))]
        { self.hal_xr_pass_eyes() }
        #[cfg(target_arch = "wasm32")]
        { None }
    }

    /// World tracking, depth and mesh reconstruction available on this device.
    pub fn ar_caps(&self) -> ArCaps {
        #[cfg(not(target_arch = "wasm32"))]
        { ArCaps::from_hal(makepad_hal::hal_ar_caps()) }
        #[cfg(target_arch = "wasm32")]
        { ArCaps::default() }
    }

    /// Start the world-tracked camera with plane detection and the requested features.
    pub fn ar_start(&mut self, config: ArConfig) {
        #[cfg(not(target_arch = "wasm32"))]
        self.hal.frames.w.ar_start(u32::from(config.scene_depth) | (u32::from(config.scene_mesh) << 1));
        #[cfg(target_arch = "wasm32")]
        let _ = config;
    }

    /// Stop the world-tracked camera and release the session's pictures.
    pub fn ar_stop(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        self.hal.frames.w.ar_stop();
    }

    /// Cast through the newest sensor image at normalized coordinates from its top left.
    pub fn ar_raycast(&self, u: f32, v: f32) -> Option<ArHit> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut hit = [0.0; 6];
            makepad_hal::hal_ar_raycast(u, v, &mut hit).then(|| ArHit::from_hal(hit))
        }
        #[cfg(target_arch = "wasm32")]
        { let _ = (u, v); None }
    }

    /// The device's thermal state, when the system reports one.
    pub fn thermal_state(&self) -> Option<ThermalState> {
        #[cfg(not(target_arch = "wasm32"))]
        { ThermalState::from_hal(makepad_hal::hal_thermal_state()) }
        #[cfg(target_arch = "wasm32")]
        { None }
    }

    /// How many views the XR display has: 2 for a headset's eyes, 1 for a handheld window. The
    /// pass renders them side by side; `xr_pass_eyes` gives the pair either way (the one view
    /// twice).
    pub fn xr_views(&self) -> usize {
        #[cfg(not(target_arch = "wasm32"))]
        { self.hal_xr_views() }
        #[cfg(target_arch = "wasm32")]
        { 2 }
    }

    /// The XR display's kind: worn (a headset) or held in the hand (a window onto the room).
    pub fn xr_display_kind(&self) -> XrDisplayKind {
        #[cfg(not(target_arch = "wasm32"))]
        { self.hal_xr_display_kind() }
        #[cfg(target_arch = "wasm32")]
        { XrDisplayKind::Worn }
    }

    /// The offscreen XR pass's pixels per view pixel on each axis (1 without supersampling).
    pub fn xr_supersample(&self) -> f32 {
        #[cfg(not(target_arch = "wasm32"))]
        { self.hal_xr_supersample_now() }
        #[cfg(target_arch = "wasm32")]
        { 1.0 }
    }

    pub fn xr_display(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        { self.hal_info_flags() & makepad_hal::info_flags::XR != 0 }
        #[cfg(target_arch = "wasm32")]
        { false }
    }

    /// The display time (HAL clock, ns) of the frame that acquired the current environment
    /// depth image (its age at use: a frame's display time less this).
    pub fn xr_environment_depth_display_ns(&self) -> u64 {
        #[cfg(not(target_arch = "wasm32"))]
        { self.hal.xr.as_ref().map_or(0, |xr| xr.env_depth_ns) }
        #[cfg(target_arch = "wasm32")]
        { 0 }
    }

    /// The headset's newest environment depth image (where the room is, as its depth cameras
    /// saw it): the runtime's image itself as a `texture_2d_array` texture, one layer per eye
    /// (`header.layers`), the depth `d` (0..1) in .r (`header.near`/`far` projection; far 0 or
    /// infinite: `z = near / (1 - d)`; the first row is the bottom of the view), and its header
    /// (size, each eye's depth camera). For per-pixel tests against the room (real things in
    /// front of virtual ones).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn xr_environment_depth(&self) -> Option<(crate::texture::Texture, makepad_hal::XrDepth)> {
        self.hal.xr.as_ref()?.env_depth.clone()
    }

    /// Whether this app uses the headset's room field (`xr_tsdf`: its physics, particles or
    /// field view). Off at start: the headset's environment depth is then only the GPU image
    /// (`xr_environment_depth`, occlusion); on, it is read back and integrated into the field
    /// (a core of a headset's CPU), and a remote headset is asked for its field (the serving
    /// side forwards `xr_room_field_wanted`). Call it whenever the need changes (every frame is
    /// fine).
    pub fn xr_set_room_field(&mut self, on: bool) {
        #[cfg(not(target_arch = "wasm32"))]
        if crate::os::hal::xr::ROOM_FIELD.swap(on, std::sync::atomic::Ordering::AcqRel) != on {
            makepad_hal::hal_xr_depth_readback(on || crate::os::hal::xr::DEPTH_TAP.load(std::sync::atomic::Ordering::Acquire));
            if !on { if let Some(xr) = self.hal.xr.as_mut() { xr.depth_writer = None; } }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = on; // no headset on the web
    }

    /// Keep the newest environment depth image's texels for `xr_newest_depth_texels` (a capture
    /// that records the headset's depth with its pictures). On, the depth is read back (as for
    /// the room field, without integrating it); off, the kept image goes.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn xr_set_depth_tap(&mut self, on: bool) {
        use crate::os::hal::xr::{DEPTH_TAP, NEWEST_DEPTH, ROOM_FIELD};
        if DEPTH_TAP.swap(on, std::sync::atomic::Ordering::AcqRel) != on {
            makepad_hal::hal_xr_depth_readback(on || ROOM_FIELD.load(std::sync::atomic::Ordering::Acquire));
            if !on { *NEWEST_DEPTH.lock().unwrap_or_else(|e| e.into_inner()) = None; }
        }
    }

    /// The newest environment depth image read back while the tap is on (`xr_set_depth_tap`);
    /// readable from any thread.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn xr_newest_depth_texels() -> Option<crate::os::hal::xr::XrDepthTexels> {
        crate::os::hal::xr::NEWEST_DEPTH.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Whether this app uses the room field (`xr_set_room_field`).
    pub fn xr_room_field_wanted(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return crate::os::hal::xr::ROOM_FIELD.load(std::sync::atomic::Ordering::Acquire);
        #[cfg(target_arch = "wasm32")]
        false
    }

    /// The XR window's next frame shows with these eyes instead of its `XrFrame`'s: a picture
    /// rendered elsewhere for other eyes (a streamed one) is drawn over the whole view and the
    /// headset's compositor reprojects it from the eyes it was rendered with to the display's
    /// pose. `focus_m`: the depth (metres along the view) of what the picture shows, for the
    /// compositor's positional correction (0: rotation only). Set before the frame is drawn; it
    /// holds for that one frame.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn xr_present_eyes(&mut self, eyes: [makepad_hal::XrEye; 2], focus_m: f32) {
        self.hal_xr_present_eyes(eyes, focus_m);
    }

    /// The headset's display runs at its supported refresh rate nearest to `hz` (0: the
    /// runtime's default). The rate in effect: `xr_display_refresh_rate_hz`.
    pub fn xr_set_refresh_rate(&mut self, hz: f32) {
        #[cfg(not(target_arch = "wasm32"))]
        self.hal_xr_refresh_rate((hz.max(0.0) * 1000.0) as u32);
        #[cfg(target_arch = "wasm32")]
        let _ = hz;
    }

    /// The XR frames' poses (head, eyes, hands, controllers) are predicted `lead_ns` past their
    /// display time: for a picture rendered elsewhere from them that shows that much later (a
    /// stream's measured latency). 0 (the default): at the display time.
    pub fn xr_set_pose_lead(&mut self, lead_ns: u64) {
        #[cfg(not(target_arch = "wasm32"))]
        self.hal_xr_pose_lead(lead_ns);
        #[cfg(target_arch = "wasm32")]
        let _ = lead_ns;
    }

    /// A short buzz on a controller (`hand` 0 left, 1 right; `amplitude` 0..1): a remote
    /// headset's server sends it down the link ([`Cx::xr_take_haptics`]); a headset of this
    /// process's own plays it on its controller. Nothing without a headset.
    pub fn xr_haptic(&mut self, hand: usize, amplitude: f32, seconds: f32) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let pulse = crate::event::xr::XrHapticPulse { hand: hand.min(1) as u8, amplitude: amplitude.clamp(0.0, 1.0), seconds: seconds.clamp(0.0, 1.0) };
            XR_HAPTICS.with(|q| {
                let mut q = q.borrow_mut();
                // a backlog (no server draining it) never grows: the newest pulses win
                if q.len() >= 16 {
                    q.remove(0);
                }
                q.push(pulse);
            });
            self.hal_xr_haptic(pulse);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = (hand, amplitude, seconds);
    }

    /// The controller buzzes asked for since the last call (`xr_haptic`), for a remote
    /// headset's server to send; `into` is cleared first.
    pub fn xr_take_haptics(&mut self, into: &mut Vec<crate::event::xr::XrHapticPulse>) {
        into.clear();
        #[cfg(not(target_arch = "wasm32"))]
        XR_HAPTICS.with(|q| into.append(&mut q.borrow_mut()));
    }

    /// The headset's view is see-through: the room shows wherever the XR passes leave alpha 0
    /// (mixed reality, a passthrough under the projection on headsets that have one).
    pub fn xr_set_see_through(&mut self, on: bool) {
        #[cfg(not(target_arch = "wasm32"))]
        self.hal_xr_see_through(on);
        #[cfg(target_arch = "wasm32")]
        let _ = on;
    }

    /// Whether the app asked for a see-through view (`xr_set_see_through`; a remote headset's
    /// server tells the headset).
    pub fn xr_see_through(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        { self.hal_xr_see_through_now() }
        #[cfg(target_arch = "wasm32")]
        { false }
    }

    /// Where the XR passes' scene space sits in the room: `m` maps a scene point into the
    /// headset's tracking space, and the eye views the XR passes draw with become `view * m`,
    /// so shaders see scene (world) coordinates while the headset sees the room. A vehicle the
    /// view rides with, or a world shown at another scale, is this one matrix instead of a
    /// transform on every draw. Set per frame; identity (the default) = the scene is the room.
    /// The eyes `xr_eye_matrices` and `xr_frame_wire` report stay in tracking space.
    pub fn xr_set_scene_to_room(&mut self, m: crate::makepad_math::Mat4f) {
        #[cfg(not(target_arch = "wasm32"))]
        self.hal_xr_scene_to_room(m);
        #[cfg(target_arch = "wasm32")]
        let _ = m;
    }

    pub fn xr_start_presenting(&mut self) {
        self.platform_ops.push_back(CxOsOp::XrStartPresenting);
    }

    pub fn xr_set_render_scale(&mut self, scale: f32) {
        self.platform_ops.push_back(CxOsOp::XrSetRenderScale(scale));
    }

    pub fn xr_advertise_anchor(&mut self, anchor: XrAnchor) {
        self.platform_ops
            .push_back(CxOsOp::XrAdvertiseAnchor(anchor));
    }

    pub fn xr_set_local_anchor(&mut self, anchor: XrAnchor) {
        self.platform_ops
            .push_back(CxOsOp::XrSetLocalAnchor(anchor));
    }

    pub fn xr_set_local_floor(&mut self, floor_y: f32) {
        self.platform_ops
            .push_back(CxOsOp::XrSetLocalFloor(floor_y));
    }

    pub fn xr_discover_anchor(&mut self, id: u8) {
        self.platform_ops.push_back(CxOsOp::XrDiscoverAnchor(id));
    }

    /// Ends the app; the log names the caller (an end the person did not ask for is then the
    /// app's, 11-06).
    #[track_caller]
    pub fn quit(&mut self) {
        if !self.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        crate::log!("the app quits: Cx::quit at {}", std::panic::Location::caller());
        crate::cx::relax_quit_started();
        self.platform_ops.push_back(CxOsOp::Quit);
    }

    /// The app stays after it held a `QuitRequested` (its person cancelled the prompt it showed):
    /// a quit the system asked for (macOS: a logout, Cmd+Q, the Dock) is answered as cancelled
    /// instead of waiting for the app's `Quit`. Nothing when no quit is held.
    #[track_caller]
    pub fn cancel_quit(&mut self) {
        if !self.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        crate::log!("the app keeps running: Cx::cancel_quit at {}", std::panic::Location::caller());
        self.platform_ops.push_back(CxOsOp::CancelQuit);
    }

    #[track_caller]
    pub fn request_quit(&mut self, reason: QuitReason) -> bool {
        if !self.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return false;
        }
        #[cfg(target_os = "linux")]
        if std::env::var_os("MAKEPAD_HAL_LOG").is_some() {
            eprintln!("[hal-linux] Cx::request_quit reason={reason:?}");
        }
        let event = Event::QuitRequested(QuitRequestedEvent::new(reason));
        self.call_event_handler(&event);

        let was_handled = match &event {
            Event::QuitRequested(e) => e.handled.get(),
            _ => false,
        };
        if !was_handled {
            crate::log!("the app quits: asked ({reason:?}) at {}, and nothing kept it", std::panic::Location::caller());
            crate::cx::relax_quit_started();
            self.platform_ops.push_back(CxOsOp::Quit);
        }
        was_handled
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    pub(crate) fn handle_termination_signal(&mut self) {
        if crate::os::termination_signal::take_requested() {
            self.request_quit(QuitReason::Signal);
        }
    }

    pub fn open_url(&mut self, url: &str, in_place: OpenUrlInPlace) {
        if !self.script_data.std.has_grant(HostGrants::OPEN_URL) {
            return;
        }
        self.platform_ops.push_back(CxOsOp::OpenUrl { url: url.to_owned(), in_place });
    }

    pub fn browser_update_url(&mut self, url: &str, replace: bool) {
        if !self.script_data.std.has_grant(HostGrants::BROWSER_NAV) {
            return;
        }
        self.platform_ops.push_back(CxOsOp::BrowserUpdateUrl { url: url.to_owned(), replace });
    }

    pub fn browser_history_go(&mut self, delta: i32) {
        if delta != 0 && self.script_data.std.has_grant(HostGrants::BROWSER_NAV) {
            self.platform_ops.push_back(CxOsOp::BrowserHistoryGo(delta));
        }
    }

    // Determines whether to show your application in the dock when it runs. The default value is true.
    // You can remove the dock icon by setting this value to false.
    /// FPS mouse capture: lock hides and freezes the hardware cursor while
    /// deltas keep flowing as MouseMove events; unlock restores the cursor.
    /// Convention: lock on the game's own click, RELEASE ON ESCAPE.
    pub fn lock_mouse_pointer(&mut self, lock: bool) {
        if !self.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        self.platform_ops.push_back(CxOsOp::LockMousePointer(lock));
    }

    /// Call once per frame while holding the lock — keeps the hardware
    /// cursor pinned even when the OS quietly drops the disassociation.
    pub fn repin_mouse_pointer(&mut self) {
        if !self.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        self.platform_ops.push_back(CxOsOp::RepinMousePointer);
    }

    /// The input being handled now was injected (an inspect `ui` command, the HAL's automation),
    /// not the window system's: who sent it (the agent and its process, as the command's connection
    /// names them), for a log line of what it reached (a window's close or caption button). None:
    /// the window system's input (the person's pointer or keys, or a viewer's such as a Desk Link).
    pub fn injected_by(&self) -> Option<String> {
        self.input_origin().injected_by()
    }

    /// Dispatches `event` to the app as remote input from `by`. While the app handles it,
    /// [`Self::injected_by`] reports the sender as it does for an inspect `ui` command.
    /// Use this to test which events an app refuses. It can only make input less trusted.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn dispatch_injected(&mut self, by: &str, event: &Event) {
        let _origin = crate::remote::remote_input_scope_by(self, by);
        self.call_event_handler(event);
    }

    /// Refuses the current injected input and reports the reason to its sender.
    pub fn refuse_injected_input(&mut self, reason: &str) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(by) = self.injected_by() {
            let activity = &mut self.remote_activity;
            if !activity.logged_refusals.contains(&by) {
                crate::log!("refused input injected by {}: {}", by.replace(['\r', '\n'], " "), reason.replace(['\r', '\n'], " "));
                activity.logged_refusals.insert(by);
            }
            activity.refusal.borrow_mut().get_or_insert_with(|| reason.to_owned());
            if let Some(window) = activity.remote_window.get() {
                self.hal.frames.w.input_refused(window, reason.as_bytes());
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = reason;
    }

    /// Pin the CURRENT mouse capture for value scrubbing: the hardware
    /// cursor hides AT its position and detaches so deltas keep flowing
    /// with infinite range; the drag owner keeps receiving FingerMove
    /// through its ordinary capture, and nothing else in the window sees
    /// the pointer (no hover, no new captures). Engage only when the drag
    /// actually starts (the 3px threshold crossing), never on the initial
    /// press. Release is AUTOMATIC: the pin rides on the capture, and the
    /// hardware button-up releases both (plus focus-loss and the platform
    /// layer's own unconditional release) — the cursor restores at the
    /// press point. Call `unpin_pointer_capture` only to cancel EARLY
    /// (Escape / right-click) while the button is still held.
    pub fn pin_pointer_capture(&mut self) {
        // A drag injected through `--remote` (an automated, often hidden
        // instance) never pins: the pin hides and detaches the machine's
        // real cursor, which belongs to whoever sits at it. The injected
        // moves carry their own positions and need no pin.
        #[cfg(not(target_arch = "wasm32"))]
        if self.remote_activity.remote_input.get() {
            return;
        }
        if self.fingers.pin_mouse_capture() {
            self.platform_ops.push_back(CxOsOp::PinMousePointer(true));
        }
    }

    /// Cancel a scrub pin while the button is still held (Escape /
    /// right-click cancel): clears the capture's pin flag and restores the
    /// cursor at the press point.
    /// The repaint counter: one step per presented frame. Two reads apart
    /// in time say whether the app paints on its own.
    pub fn repaint_id(&self) -> u64 {
        self.repaint_id
    }

    pub fn unpin_pointer_capture(&mut self) {
        if self.fingers.unpin_captures() {
            self.platform_ops.push_back(CxOsOp::PinMousePointer(false));
        }
    }

    pub fn show_in_dock(&mut self, show: bool) {
        if !self.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        self.platform_ops.push_back(CxOsOp::ShowInDock(show));
    }

    /// Sets the app icon's badge label, or clears it with `None`. The last request
    /// in a frame wins. Currently supported by standalone macOS apps.
    pub fn set_app_badge(&mut self, label: Option<String>) {
        if !self.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        self.platform_ops.retain(|op| !matches!(op, CxOsOp::SetAppBadge(_)));
        self.platform_ops.push_back(CxOsOp::SetAppBadge(label));
    }

    /// Asks for attention once. On macOS the Dock icon bounces once. An active app or an app without a Dock icon shows nothing.
    pub fn request_attention(&mut self) {
        if !self.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        self.platform_ops.retain(|op| !matches!(op, CxOsOp::RequestAttention));
        self.platform_ops.push_back(CxOsOp::RequestAttention);
    }

    /// Controls how the system bars (status bar and navigation bar) icons and
    /// text are tinted, on platforms that support it (currently Android only).
    ///
    /// The default is [`SystemBarAppearance::Auto`], which picks dark or light
    /// system-bar icons automatically from the luminance of the window's
    /// background color (`clear_color`): a light background gets dark icons, a
    /// dark background gets light icons. Pass [`SystemBarAppearance::DarkIcons`]
    /// or [`SystemBarAppearance::LightIcons`] to override that automatic choice.
    ///
    /// The request is resolved and applied by the `Window` widget on its next
    /// event cycle.
    pub fn set_system_bar_appearance(&mut self, appearance: SystemBarAppearance) {
        self.display_context.system_bar_appearance = appearance;
    }

    /// Makes the UI that the OS draws for the app light or dark, regardless of the OS's own setting.
    ///
    /// Honored on iOS and macOS, by Android's copy/paste toolbar and splash screen,
    /// by KWin's and some other Linux title bars, and by the window menu on Windows.
    pub fn set_native_appearance(&mut self, appearance: NativeAppearance) {
        if !self.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        if self.display_context.native_appearance == Some(appearance) {
            return;
        }
        self.display_context.native_appearance = Some(appearance);
        self.platform_ops
            .retain(|queued| !matches!(queued, CxOsOp::SetNativeAppearance(_)));
        self.platform_ops.push_back(CxOsOp::SetNativeAppearance(appearance));
    }

    /// Ask the OS to defer its own gestures on these screen edges, so the
    /// FIRST swipe from such an edge reaches the app (an app-owned home
    /// gesture, an edge-dragged drawer); the OS then shows its indicator and
    /// takes the next one — the immersive/game behaviour. [`ScreenEdges::NONE`]
    /// gives the edges back. One call on every platform: honored on iOS
    /// (`preferredScreenEdgesDeferringSystemGestures`), nothing where the OS
    /// has no such gesture.
    pub fn defer_system_gestures(&mut self, edges: ScreenEdges) {
        if !self.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        if !matches!(self.os_type(), OsType::Ios(_)) {
            return;
        }
        self.platform_ops
            .retain(|op| !matches!(op, CxOsOp::DeferSystemGestures(_)));
        self.platform_ops.push_back(CxOsOp::DeferSystemGestures(edges));
    }
    /// Locks the screen to portrait or landscape, or with
    /// [`ScreenOrientation::Auto`] releases the lock. Honored on Android and
    /// iOS (on iOS 16+ the screen turns at once, before that at the next
    /// device rotation); nothing elsewhere. A lock the app's manifest or
    /// Info.plist does not allow is the app's own error. The latest request
    /// of a frame wins.
    pub fn set_screen_orientation(&mut self, orientation: ScreenOrientation) {
        if !self.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        if !matches!(self.os_type(), OsType::Android(_) | OsType::Ios(_)) {
            return;
        }
        self.platform_ops
            .retain(|op| !matches!(op, CxOsOp::SetScreenOrientation(_)));
        self.platform_ops
            .push_back(CxOsOp::SetScreenOrientation(orientation));
    }

    /// Keeps the display awake (no dimming, no sleep) while `on`, e.g. while
    /// a video plays. Honored on Android and iOS; nothing elsewhere. The
    /// latest request of a frame wins.
    pub fn set_keep_screen_on(&mut self, on: bool) {
        if !self.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        if !matches!(self.os_type(), OsType::Android(_) | OsType::Ios(_)) {
            return;
        }
        self.platform_ops
            .retain(|op| !matches!(op, CxOsOp::SetKeepScreenOn(_)));
        self.platform_ops.push_back(CxOsOp::SetKeepScreenOn(on));
    }

    pub fn push_unique_platform_op(&mut self, op: CxOsOp) {
        if self.platform_ops.iter().find(|o| **o == op).is_none() {
            self.platform_ops.push_back(op);
        }
    }

    /// Drains and returns the OS operations currently queued on this `Cx`.
    ///
    /// Intended for headless tests that inspect queued [`CxOsOp`]s without running a platform
    /// backend; calling this in a live app discards operations before the backend processes them.
    #[doc(hidden)]
    pub fn take_platform_ops(&mut self) -> Vec<CxOsOp> {
        self.platform_ops.drain(..).collect()
    }

    pub fn show_text_ime(&mut self, area: Area, pos: Vec2d) {
        // No line metrics from this entry point: a zero-height rect anchors the
        // IME at the bare point (same behavior as before the rect change).
        self.show_text_ime_with_config(
            area,
            Rect {
                pos,
                size: Vec2d::default(),
            },
            TextInputConfig::default(),
        );
    }

    pub fn show_text_ime_with_config(
        &mut self,
        area: Area,
        cursor_rect: Rect,
        config: TextInputConfig,
    ) {
        if !self.keyboard.text_ime_dismissed {
            self.keyboard.is_text_ime_hide_deferred = false;
            self.ime_area = area;
            self.ime_area_scope = self.ime_scope;
            let rect = area.rect(self);
            self.publish_hosted_ime(crate::ime::HostedImeState {
                visible: !config.is_read_only
                    && config.soft_keyboard.input_mode != crate::ime::InputMode::None,
                input_mode: config.soft_keyboard.input_mode,
                return_key: config.soft_keyboard.return_key_type,
                multiline: config.is_multiline,
                x: rect.pos.x,
                y: rect.pos.y,
                width: rect.size.x,
                height: rect.size.y,
            });
            self.platform_ops
                .push_back(CxOsOp::ShowTextIME(area, cursor_rect, config));
        }
    }

    pub fn sync_ime_state(
        &mut self,
        text: String,
        selection: Range<CharOffset>,
        composition: Option<Range<CharOffset>>,
    ) {
        self.platform_ops.push_back(CxOsOp::SyncImeState {
            text,
            selection,
            composition,
        });
    }

    /// Hides the soft keyboard, once no widget is being pressed by a finger.
    ///
    /// Hiding it moves everything above it, which would move a pressed widget out from under the finger.
    pub fn hide_text_ime(&mut self) {
        // A text input that just took the focus already synced its text into iOS's text view, which a hide would wipe,
        // and it shows the keyboard again anyway.
        #[cfg(target_os = "ios")]
        if self.keyboard.is_text_ime_hide_cancelled {
            return;
        }
        self.keyboard.reset_text_ime_dismissed();
        self.keyboard.is_text_ime_hide_deferred = true;
        self.flush_text_ime_hide();
    }

    /// Cancels a hide of the soft keyboard that's still waiting for a press to end,
    /// e.g., because a text input that shows it took the key focus again.
    pub fn cancel_text_ime_hide(&mut self) {
        self.keyboard.is_text_ime_hide_deferred = false;
        self.keyboard.is_text_ime_hide_cancelled = true;
    }

    /// Sends out a hide of the soft keyboard that's been waiting, unless a widget is still being pressed.
    fn flush_text_ime_hide(&mut self) {
        if self.keyboard.is_text_ime_hide_deferred && !self.fingers.is_touch_press_held() {
            self.keyboard.is_text_ime_hide_deferred = false;
            self.publish_hosted_ime(crate::ime::HostedImeState::default());
            self.platform_ops.push_back(CxOsOp::HideTextIME);
        }
    }

    /// Ends a touch update after it was dispatched.
    pub(crate) fn end_touch_update(&mut self, touches: &[TouchPoint]) {
        self.fingers.process_touch_update_end(touches);
        self.flush_text_ime_hide();
    }

    /// Whether keys go to a text field now: the widget with the key focus
    /// is the one that raised the text IME (every text input does on
    /// focus). An app's bare-key shortcuts (Space, arrows, letters) stand
    /// down while it is true.
    pub fn text_input_has_focus(&self) -> bool {
        let focus = self.key_focus();
        !focus.is_empty() && focus == self.ime_area
    }

    pub fn text_ime_was_dismissed(&mut self) {
        self.publish_hosted_ime(crate::ime::HostedImeState::default());
        self.keyboard.is_text_ime_hide_deferred = false;
        self.keyboard.set_text_ime_dismissed();
        // A focused TextInput re-pushes ShowTextIME on every draw, so a show op
        // queued by a frame drawn just before this dismissal landed can still be
        // in platform_ops. If it drains after the backend forgets its last-shown
        // config (e.g. Android's ResizeTextIME-closed clearing last_ime_config),
        // it re-opens the keyboard the user just closed. Drop the stale shows.
        self.platform_ops
            .retain(|op| !matches!(op, CxOsOp::ShowTextIME(..)));
        self.platform_ops.push_back(CxOsOp::HideTextIME);
    }

    pub fn hosted_ime_state(&self) -> crate::ime::HostedImeState {
        self.get_global_ref::<crate::ime::HostedImeState>()
            .cloned()
            .unwrap_or_default()
    }

    fn publish_hosted_ime(&mut self, state: crate::ime::HostedImeState) {
        if self.get_global_ref::<crate::ime::HostedImeState>() == Some(&state) {
            return;
        }
        // to the app's window host (its parent domain, or the WM its HAL shell is a client of),
        // else over Studio's socket
        #[cfg(not(target_arch = "wasm32"))]
        let sent = self.hal_send_parent_message(&state.to_json());
        #[cfg(target_arch = "wasm32")]
        let sent = false;
        if !sent && self.in_makepad_studio {
            Self::send_studio_message(crate::studio::AppToStudio::Custom(state.to_json()));
        }
        *self.global::<crate::ime::HostedImeState>() = state;
    }

    /// Set or clear a window's `dpi_override` at runtime.
    ///
    /// This rewrites the stored `WindowGeom` from the previous effective DPI to
    /// the new effective DPI, including every in-window metric that must remain
    /// physically fixed: inner/outer size, safe-area insets, and native chrome
    /// button bounds. The resulting synthetic `WindowGeomChange` is queued so
    /// this can be called from inside normal event/action handlers.
    pub fn set_window_dpi_override(&mut self, window_id: WindowId, dpi_override: Option<f64>) {
        if !self.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return;
        }
        let dpi_override = dpi_override.and_then(CxWindow::valid_dpi_factor);
        if matches!(self.os_type(), OsType::Macos) {
            self.platform_ops
                .retain(|queued| !matches!(queued, CxOsOp::SetWindowDpiOverride(id, _) if *id == window_id));
            self.platform_ops.push_back(CxOsOp::SetWindowDpiOverride(window_id, dpi_override));
        }
        let current_dpi = self.windows[window_id].effective_dpi_factor();
        let target_dpi = dpi_override.unwrap_or_else(|| self.windows[window_id].native_dpi_factor());
        #[cfg(target_os = "linux")]
        {
            self.windows[window_id].dpi_override = dpi_override;
            self.hal_sync_direct_scale();
        }
        let window = &mut self.windows[window_id];

        if (target_dpi - current_dpi).abs() < f64::EPSILON {
            window.dpi_override = dpi_override;
            window.window_geom.dpi_factor = target_dpi;
            return;
        }

        let old_geom = window.window_geom.clone();
        let scale = current_dpi / target_dpi;
        window.dpi_override = dpi_override;
        window.window_geom = window.scale_window_geom(old_geom.clone(), scale, target_dpi);
        let new_geom = window.window_geom.clone();

        self.pending_window_geom_changes
            .push(crate::event::WindowGeomChangeEvent {
                window_id,
                old_geom,
                new_geom,
            });
        self.redraw_all();
    }

    /// Shows the native clipboard actions menu (Copy/Paste/Cut/Select All).
    ///
    /// Displays a platform-specific floating menu with text editing actions. The menu items
    /// are enabled/disabled based on the current selection state:
    /// - Copy/Cut: Only shown when `has_selection` is true
    /// - Paste: Only shown when clipboard has content
    /// - Select All: Always shown
    ///
    /// # Parameters
    /// * `has_selection` - Whether text is currently selected (enables Copy/Cut actions)
    /// * `rect` - Selection bounding box in Makepad layout points (for menu positioning)
    /// * `keyboard_shift` - Vertical offset caused by virtual keyboard (in Makepad layout points)
    ///
    /// # Platform Support
    /// - Android: Uses ActionMode with floating toolbar
    /// - iOS: TODO - Will use UIMenuController
    /// - Other platforms: No-op
    ///
    /// # Note
    /// The actual clipboard operations (copy/cut/paste) are performed by querying
    /// the text selection from Rust directly. The `has_selection` parameter is only
    /// used to determine which menu items to show, not for the operations themselves.
    pub fn show_clipboard_actions(&mut self, has_selection: bool, rect: Rect, keyboard_shift: f64) {
        self.platform_ops.push_back(CxOsOp::ShowClipboardActions {
            has_selection,
            rect,
            keyboard_shift,
        });
    }

    /// Hides the clipboard actions menu
    pub fn hide_clipboard_actions(&mut self) {
        self.platform_ops.push_back(CxOsOp::HideClipboardActions);
    }

    /// Copies the given string to the clipboard.
    ///
    /// Due to lack of platform clipboard support, it does not work on Web or tvOS.
    /// A system haptic (Android: the HAL's Haptic command; a no-op elsewhere).
    pub fn haptic_feedback(&mut self, kind: HapticFeedback) {
        #[cfg(target_os = "android")]
        self.platform_ops.push_back(CxOsOp::HapticFeedback(kind));
        #[cfg(not(target_os = "android"))]
        let _ = kind;
    }

    /// Brings another running app, by process id, to the front (a launcher showing the app it
    /// started). macOS and Windows; false where unsupported or refused.
    #[cfg(not(target_os = "linux"))]
    pub fn activate_process(&mut self, pid: u32) -> bool {
        if !self.script_data.std.has_grant(HostGrants::DESKTOP_SHELL) {
            return false;
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        return makepad_hal::activate_process(pid);
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = pid;
            false
        }
    }

    pub fn copy_to_clipboard(&mut self, content: &str) {
        if !self.script_data.std.has_grant(HostGrants::CLIPBOARD) {
            return;
        }
        self.copy_to_clipboard_flavours(ClipboardWrite::text(content));
    }

    /// Copies text with its richer flavours (HTML, Markdown) beside it: a paste target takes the
    /// richest it understands. A platform without a flavour's clipboard type offers the rest.
    pub fn copy_to_clipboard_flavours(&mut self, write: ClipboardWrite) {
        if !self.script_data.std.has_grant(HostGrants::CLIPBOARD) {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(sender) = self.injected_by() {
            *self.injected_clipboard(sender) = write;
            return;
        }
        self.platform_ops.push_back(CxOsOp::CopyToClipboard(write));
    }

    /// Open the OS share sheet (Android `ACTION_SEND` chooser) with `content`.
    /// No-op on platforms whose backend doesn't handle `CxOsOp::ShareText`.
    pub fn share_text(&mut self, content: &str) {
        if !self.script_data.std.has_grant(HostGrants::CLIPBOARD) {
            return;
        }
        self.platform_ops
            .push_back(CxOsOp::ShareText(content.to_owned()));
    }

    /// Sets the primary selection (Linux middle-click paste).
    /// No-op on non-Linux platforms.
    pub fn set_primary_selection(&mut self, content: &str) {
        if !self.script_data.std.has_grant(HostGrants::CLIPBOARD) {
            return;
        }
        self.platform_ops
            .push_back(CxOsOp::SetPrimarySelection(content.to_owned()));
    }

    /// Show native selection handles at the given start and end positions (mobile).
    pub fn show_selection_handles(&mut self, start: Vec2d, end: Vec2d) {
        self.platform_ops
            .push_back(CxOsOp::ShowSelectionHandles { start, end });
    }

    /// Update positions of visible selection handles (mobile).
    pub fn update_selection_handles(&mut self, start: Vec2d, end: Vec2d) {
        self.platform_ops
            .push_back(CxOsOp::UpdateSelectionHandles { start, end });
    }

    /// Hide selection handles (mobile).
    pub fn hide_selection_handles(&mut self) {
        self.platform_ops.push_back(CxOsOp::HideSelectionHandles);
    }

    /// Start a drag of `items` inside the app. Items that are not files
    /// (strings, and anything with an `internal_id`) are the app's own
    /// data, so they are dragged by the platform-independent path on every
    /// backend: the pointer's moves become `Event::Drag`, its release
    /// `Event::Drop` then `Event::DragEnd`. Files alone go to the OS drag
    /// where a backend has one, since a file may leave the app.
    ///
    /// Android and iOS are the exception: a finger sends touch updates, not
    /// mouse moves and ups, so the shared path would never see the drag move
    /// or end, and the next drag would find the last one still running. Their
    /// backends drive every drag from the touch stream, cancel included.
    pub fn start_dragging(&mut self, items: Vec<DragItem>) {
        if !self.script_data.std.has_grant(HostGrants::DRAG) {
            return;
        }
        let files_only = items
            .iter()
            .all(|item| matches!(item, DragItem::FilePath { internal_id: None, .. }));
        let touch_backend = cfg!(any(target_os = "android", target_os = "ios"));
        let os_drag = cfg!(not(any(target_arch = "wasm32", target_os = "linux", test)))
            && (files_only || touch_backend);
        if !os_drag {
            self.drag_drop.start_internal_drag(items);
            return;
        }
        #[cfg(not(any(target_arch = "wasm32", target_os = "linux", test)))]
        {
            self.platform_ops.iter().for_each(|p| {
                if let CxOsOp::StartDragging { .. } = p {
                    panic!("start drag twice");
                }
            });
            self.platform_ops.push_back(CxOsOp::StartDragging(items));
        }
    }

    /// Whether a platform-independent in-app drag started by [`Self::start_dragging`] is active.
    pub fn has_internal_drag(&self) -> bool {
        self.drag_drop.has_internal_drag()
    }

    /// Starts a native drag-and-drop session that can leave the Makepad app, from the press
    /// in progress in `window_id`: files another app can take (a chat, a mail, the file
    /// manager), each an existing file by absolute path or a [`crate::event::FilePromise`] whose
    /// producer starts now, on its own thread. The source window is explicit so a multi-window
    /// application never starts the session from a stale event or the wrong native surface.
    /// Every accepted or rejected request completes with `Event::DragEnd`, so callers release
    /// their gesture state without platform-specific timeouts.
    pub fn start_external_dragging(&mut self, window_id: WindowId, drag: crate::event::DragOut) {
        if !self.script_data.std.has_grant(HostGrants::DRAG) {
            return;
        }
        self.platform_ops.iter().for_each(|op| {
            if matches!(op, CxOsOp::StartExternalDragging { .. }) {
                panic!("start external drag twice");
            }
        });
        let items = drag
            .items
            .into_iter()
            .map(|item| match item {
                crate::event::DragOutItem::File(path) => crate::event::DragOutFile::File(path),
                crate::event::DragOutItem::Promise(promise) => promise.start(),
            })
            .collect();
        self.platform_ops
            .push_back(CxOsOp::StartExternalDragging { window_id, items, image: drag.image });
    }

    pub fn set_cursor(&mut self, cursor: MouseCursor) {
        self.mouse_cursor = cursor;
        // down cursor overrides the hover cursor
        if let Some(p) = self.platform_ops.iter_mut().find(|p| match p {
            CxOsOp::SetCursor(_) => true,
            _ => false,
        }) {
            *p = CxOsOp::SetCursor(cursor)
        } else {
            self.platform_ops.push_back(CxOsOp::SetCursor(cursor))
        }
    }

    pub fn mouse_cursor(&self) -> MouseCursor {
        self.mouse_cursor
    }

    pub fn sweep_lock(&mut self, value: Area) {
        self.fingers.sweep_lock(value);
    }

    /// Takes a scoped sweep lock above existing owners, unless this area already owns one.
    pub fn acquire_sweep_lock(&mut self, value: Area) -> Option<crate::event::SweepLock> {
        self.fingers.acquire_sweep_lock(value)
    }

    /// Hand the finger currently captured by `from` over to `to` (with sweep area
    /// `to_sweep`), so a drag begun on one widget can continue on another — e.g. a
    /// long-pressed drawer app handing its touch to the home pager for placement.
    /// Returns true if a live capture on `from` was found and handed over; false if
    /// the finger was already released, so callers can avoid starting a dead drag.
    pub fn switch_finger_capture(&mut self, from: Area, to: Area, to_sweep: Area) -> bool {
        self.fingers.switch_capture_area(from, to, to_sweep)
    }

    /// Hand a finger grabbed by an interactive child up to `over`, a container
    /// that already co-captures it via `capture_overload` — so `over` (e.g. the
    /// home pager) can drive a pan/drag even when the press started on a button
    /// inside one of its children. Returns true if a child capture was dropped.
    pub fn promote_finger_capture_over(&mut self, over: Area) -> bool {
        self.fingers.promote_capture_over(over)
    }

    /// `area` takes the gesture of the finger `digit_id` (a scroller that
    /// starts scrolling): it becomes the finger's one owner and every other
    /// capture of it is cancelled. False when the gesture is not `area`'s
    /// to take (see `CxFingers::claim_gesture`) — then it must stand down.
    /// On success the owner dispatches `Event::FingerCancel` to its
    /// children so the presses it took end at once.
    pub fn claim_finger_gesture(&mut self, digit_id: crate::event::DigitId, area: Area) -> bool {
        self.fingers.claim_gesture(digit_id, area)
    }

    /// Call on `Hit::FingerDown` when your widget gives this finger's drag its own meaning
    /// (text selection, a slider), so containers won't turn the drag into their own gesture.
    pub fn claim_finger_drag(&mut self, digit_id: DigitId) {
        self.fingers.claim_drag(digit_id);
    }

    /// Drops every widget's capture of the touch with the given uid, so the rest of that touch hits nothing.
    /// Call it once those widgets saw the touch get canceled.
    pub fn release_touch_captures(&mut self, uid: u64) {
        self.fingers.release_digit(live_id_num!(touch, uid).into());
        self.flush_text_ime_hide();
    }

    pub fn sweep_unlock(&mut self, value: Area) {
        self.fingers.sweep_unlock(value);
    }

    /// The area holding the sweep lock right now, if any.
    ///
    /// A popover that takes the pointer while it is open (a drop-down, a
    /// radial menu, a drawer) reads this to tell its own grab from one an
    /// overlay above it took, so it releases only what it locked itself.
    pub fn sweep_lock_area(&self) -> Option<Area> {
        self.fingers.sweep_lock_area()
    }

    /// Returns whether scrolling is currently allowed within the given `area`.
    pub fn is_scrolling_allowed_within(&mut self, area: &Area) -> bool {
        let Some(scrollable_area) = self.fingers.blocked_scrolling_exception_area() else {
            return true;
        };
        // A drawn area keeps its rect as f32, so at a fractional dpi factor a scrollable flush
        // with its edge sticks out by a rounding error.
        let allowed_rect = scrollable_area.rect(self).add_margin(Vec2d::all(0.01));
        // The visible part, so a scrollable partly scrolled out of the allowed area still counts.
        area.clipped_rect(self).is_inside_of(allowed_rect)
    }

    /// Blocks scrolling events/hits in the app *EXCEPT* for within the given `scrollable_area`.
    ///
    /// Blocks nest: a second owner (a modal over a modal) takes over until it
    /// releases its own block, and the first owner's block then applies again.
    /// The same owner may call this every draw and keeps its single entry.
    ///
    /// ***NOTE***: this must be re-invoked every time the area changes, which is upon every draw pass.
    ///
    /// If you want to block scrolling everywhere, pass in `Area::Empty`.
    pub fn block_scrolling_except_within(&mut self, scrollable_area: Area) {
        self.fingers
            .block_scrolling_within_area(Some(scrollable_area));
    }

    /// Releases the innermost scroll block — the most recent
    /// [`Cx::block_scrolling_except_within()`] whose owner has not released
    /// it. With a single owner this restores the default, scrolling anywhere.
    /// An owner that knows its area should call
    /// [`Cx::unblock_scrolling_within_area()`] instead, so it never pops a
    /// block another owner pushed over it.
    pub fn unblock_scrolling(&mut self) {
        self.fingers.block_scrolling_within_area(None);
    }

    /// Releases the scroll block owned by `scrollable_area`; a block held by
    /// another owner is left alone.
    ///
    /// The owner-scoped counterpart of [`Cx::unblock_scrolling()`], for a
    /// panel that closes without knowing whether something else has since
    /// blocked scrolling over it.
    pub fn unblock_scrolling_within_area(&mut self, scrollable_area: Area) {
        self.fingers.unblock_scrolling_within_area(scrollable_area);
    }

    /// Sets whether the mouse can drag-scroll, which it can by default.
    /// A trackpad's click and drag counts as the mouse, while touches can always drag-scroll.
    pub fn set_mouse_drag_scrolling(&mut self, is_enabled: bool) {
        self.fingers.set_mouse_drag_scrolling(is_enabled);
    }

    /// Whether `area` owns this scroll along `axis`. Each gesture goes to the first candidate to ask (after
    /// its children): one under the pointer that can move the gesture's way, or that contains its scrolls.
    pub fn is_scroll_owner(&mut self, e: &ScrollEvent, area: Area, axis: Vec2Index, is_candidate: bool) -> bool {
        if !self.is_scroll_area_unblocked(area) {
            // An owner a popup now covers lets go, for whatever the pointer is over.
            self.fingers.scroll_latch.release_if_owner(e, area, axis);
            return false;
        }
        self.fingers.scroll_latch.is_owner(e, area, axis, is_candidate)
    }

    /// Whether `area` may scroll at all: not shut out by `block_scrolling_except_within`,
    /// or by an open popup's sweep lock (which keeps what's drawn under the popup still).
    pub fn is_scroll_area_unblocked(&mut self, area: Area) -> bool {
        self.is_scrolling_allowed_within(&area) && !self.fingers.test_sweep_lock(area)
    }

    /// Call before passing a scroll event to your children, with whether you'd take a new scroll along x and y,
    /// and `end_scroll_container` after: a child that can't move that way then leaves it to you.
    pub fn begin_scroll_container(&mut self, axes: [bool; 2]) {
        self.fingers.scroll_latch.begin_container(axes);
    }

    pub fn end_scroll_container(&mut self, axes: [bool; 2]) {
        self.fingers.scroll_latch.end_container(axes);
    }

    /// Whether a scrollable passing the scroll event to its children could take it along `axis`.
    pub fn is_inside_scroll_container(&self, axis: Vec2Index) -> bool {
        self.fingers.scroll_latch.is_inside_container(axis)
    }

    /// The scrollable that owns the scroll gesture in progress along `axis`, if any.
    pub fn scroll_owner(&self, axis: Vec2Index) -> Area {
        self.fingers.scroll_latch.owner(axis)
    }

    /// Whether `area` owns `digit_id`'s drag along `axis`, taking it unless a nested
    /// scrollable (which sees the press first) already did.
    pub fn is_scroll_drag_owner(&mut self, digit_id: DigitId, axis: Vec2Index, area: Area) -> bool {
        self.fingers.is_scroll_drag_owner(digit_id, axis, area)
    }

    /// Call on a drag scroller's press, even one it can't scroll, so a scroller around it can
    /// join the drag along an axis it didn't take (see [`CxFingers::can_join_scroll_drag`]).
    pub fn hold_scroll_drag(&mut self, digit_id: DigitId, area: Area) {
        self.fingers.hold_scroll_drag(digit_id, area);
    }

    /// The way `digit_id`'s drag may go once it has traveled the tap distance, or `None` until then.
    /// A drag that only one scroller takes is never held back, unless [`Cx::lock_drag_direction`] picked its way.
    pub fn lock_scroll_drag(&mut self, digit_id: DigitId, travel: Vec2d) -> Option<ScrollDirection> {
        self.fingers.lock_scroll_drag(digit_id, travel)
    }

    /// The way `digit_id`'s drag goes once it has traveled the tap distance, kept for the rest of its press, or `None`
    /// until then. A drag scroller asks while a widget inside it (like a button) still holds the press.
    pub fn lock_drag_direction(&mut self, digit_id: DigitId, travel: Vec2d) -> Option<ScrollDirection> {
        self.fingers.lock_drag_direction(digit_id, travel)
    }

    #[track_caller]
    pub fn start_timeout(&mut self, delay: f64) -> Timer {
        self.timer_id += 1;
        crate::frame_sources::timer_started(self.timer_id, std::panic::Location::caller());
        if let Some(now) = crate::remote::app_clock::now() {
            self.app_clock.start_timer(self.timer_id, delay, false, now);
            return Timer(self.timer_id);
        }
        self.platform_ops.push_back(CxOsOp::StartTimer {
            timer_id: self.timer_id,
            interval: delay,
            repeats: false,
        });
        Timer(self.timer_id)
    }

    #[track_caller]
    pub fn start_interval(&mut self, interval: f64) -> Timer {
        self.timer_id += 1;
        crate::frame_sources::timer_started(self.timer_id, std::panic::Location::caller());
        if let Some(now) = crate::remote::app_clock::now() {
            self.app_clock.start_timer(self.timer_id, interval, true, now);
            return Timer(self.timer_id);
        }
        self.platform_ops.push_back(CxOsOp::StartTimer {
            timer_id: self.timer_id,
            interval,
            repeats: true,
        });
        Timer(self.timer_id)
    }

    pub fn stop_timer(&mut self, timer: Timer) {
        if crate::remote::app_clock::enabled() {
            self.app_clock.stop_timer(timer.0);
            return;
        }
        if timer.0 != 0 {
            self.platform_ops.push_back(CxOsOp::StopTimer(timer.0));
        }
    }

    /// Posts a bare DesktopSourcesEvent action. Zero means the host refused enumeration.
    pub fn list_desktop_sources(&mut self, include_thumbnails: bool) -> u64 {
        if !self.script_data.std.has_grant(HostGrants::SCREEN_CAPTURE) { return 0; }
        crate::desktop_capture::list(include_thumbnails)
    }

    pub fn start_desktop_capture(
        &mut self,
        opts: crate::desktop_capture::DesktopCaptureOptions,
        sink: Box<dyn FnMut(crate::desktop_capture::DesktopCaptureUpdate) + Send + 'static>,
    ) -> Result<crate::desktop_capture::DesktopCaptureHandle, String> {
        if !self.script_data.std.has_grant(HostGrants::SCREEN_CAPTURE) {
            return Err("SCREEN_CAPTURE host grant required".into());
        }
        #[cfg(not(target_arch = "wasm32"))]
        let session = self.hal.info.map_or(0, |info| info.session);
        #[cfg(target_arch = "wasm32")]
        let session = 0;
        crate::desktop_capture::start(session, opts, sink)
    }

    pub fn update_desktop_capture_region(&mut self, handle: &crate::desktop_capture::DesktopCaptureHandle,
        display_id: u64, rect: Rect) -> Result<(), String> {
        if !self.script_data.std.has_grant(HostGrants::SCREEN_CAPTURE) {
            return Err("SCREEN_CAPTURE host grant required".into());
        }
        crate::desktop_capture::update(handle, display_id, rect)
    }

    pub fn stop_desktop_capture(&mut self, handle: crate::desktop_capture::DesktopCaptureHandle) {
        // Ownership is consumed even after grant revocation: Drop still releases the stream.
        if self.script_data.std.has_grant(HostGrants::SCREEN_CAPTURE) { drop(handle); }
    }

    /// Opens the system settings pane for this permission where available.
    pub fn open_permission_settings(&mut self, permission: crate::permission::Permission) {
        if self.script_data.std.has_grant(permission.host_grant()) {
            self.platform_ops.push_back(CxOsOp::OpenPermissionSettings(permission));
        }
    }

    pub fn request_permission(&mut self, permission: crate::permission::Permission) -> i32 {
        if !self.script_data.std.has_grant(permission.host_grant()) {
            return 0;
        }
        self.permissions_request_id += 1;
        self.platform_ops.push_back(CxOsOp::RequestPermission {
            request_id: self.permissions_request_id,
            permission,
        });
        self.permissions_request_id
    }

    pub fn check_permission(&mut self, permission: crate::permission::Permission) -> i32 {
        if !self.script_data.std.has_grant(permission.host_grant()) {
            return 0;
        }
        self.permissions_request_id += 1;
        self.platform_ops.push_back(CxOsOp::CheckPermission {
            request_id: self.permissions_request_id,
            permission,
        });
        self.permissions_request_id
    }

    /// Start streaming position fixes from the platform location service
    /// (CoreLocation on macOS/iOS, LocationManager on Android,
    /// `navigator.geolocation` on web). Fixes arrive as
    /// [`Event::LocationUpdate`]; permission prompts are handled by the
    /// platform, failures arrive as [`Event::LocationError`]. Platforms
    /// without a location service log an error and stay silent.
    pub fn start_location_updates(&mut self) {
        if !self.script_data.std.has_grant(HostGrants::DEVICE_IO) {
            return;
        }
        self.platform_ops.push_back(CxOsOp::StartLocationUpdates);
    }

    /// Stop streaming position fixes.
    pub fn stop_location_updates(&mut self) {
        if !self.script_data.std.has_grant(HostGrants::DEVICE_IO) {
            return;
        }
        self.platform_ops.push_back(CxOsOp::StopLocationUpdates);
    }

    pub fn get_dpi_factor_of(&mut self, area: &Area) -> f64 {
        if let Some(draw_list_id) = area.draw_list_id() {
            let draw_pass_id = self.draw_lists[draw_list_id].draw_pass_id.unwrap();
            return self.get_delegated_dpi_factor(draw_pass_id);
        }
        return 1.0;
    }

    pub fn get_window_id_of(&self, area: &Area) -> Option<WindowId> {
        let draw_list_id = area.draw_list_id()?;
        let draw_pass_id = self.draw_lists[draw_list_id].draw_pass_id?;
        self.get_pass_window_id(draw_pass_id)
    }

    /// Retain a window's last image, holding GPU work for its entire pass tree.
    /// Input and offscreen passes keep running. Callers should also skip recording expensive
    /// window content. Resuming requests one full redraw, including child passes.
    pub fn set_window_paused(&mut self, window: WindowId, paused: bool) {
        if !self.windows.is_valid(window) || self.windows[window].paint_paused == paused {
            return;
        }
        self.windows[window].paint_paused = paused;
        self.windows[window].paint_once = false;
        if !paused {
            if let Some(pass) = self.windows[window].main_pass_id {
                self.redraw_pass_and_child_passes(pass);
            }
            // Resuming from inside an offscreen update still owes the window its final frame.
            self.window_redrawn = true;
        }
    }

    /// Permit one pending paint of a paused window (for example a low-rate preview).
    /// This does not record content; the caller requests the relevant area's redraw too.
    pub fn repaint_window_once(&mut self, window: WindowId) {
        if self.windows.is_valid(window) {
            self.windows[window].paint_once = true;
            self.window_redrawn = true;
        }
    }

    /// Measure where the frame time goes: every pass's GPU time by what it draws for (the
    /// headset's eyes, a desktop window, offscreen) and the draws' CPU time
    /// ([`crate::pass_load`]); [`Cx::take_pass_load`] reads it.
    pub fn set_pass_load_enabled(&mut self, on: bool) {
        self.pass_load.set_enabled(on);
    }

    /// The load since the last take (all zero while off).
    pub fn take_pass_load(&mut self) -> crate::pass_load::PassLoadSample {
        self.pass_load.take()
    }

    /// What a pass draws for: the XR pass or a pass under it, a window's, or none.
    pub fn pass_class(&self, draw_pass_id: DrawPassId) -> crate::pass_load::PassClass {
        use crate::pass_load::PassClass;
        let mut id = draw_pass_id;
        for _ in 0..64 {
            match self.passes[id].parent {
                CxDrawPassParent::Xr => return PassClass::Eyes,
                CxDrawPassParent::Window(_) => return PassClass::Desktop,
                CxDrawPassParent::DrawPass(next) => id = next,
                CxDrawPassParent::None => break,
            }
        }
        PassClass::Offscreen
    }

    pub fn get_pass_window_id(&self, draw_pass_id: DrawPassId) -> Option<WindowId> {
        let mut pass_id_walk = draw_pass_id;
        for _ in 0..25 {
            match self.passes[pass_id_walk].parent {
                CxDrawPassParent::Window(window_id) => return Some(window_id),
                CxDrawPassParent::DrawPass(next_pass_id) => {
                    pass_id_walk = next_pass_id;
                }
                _ => {
                    break;
                }
            }
        }
        None
    }

    pub fn get_delegated_dpi_factor(&mut self, draw_pass_id: DrawPassId) -> f64 {
        let mut pass_id_walk = draw_pass_id;
        for _ in 0..25 {
            match self.passes[pass_id_walk].parent {
                CxDrawPassParent::Window(window_id) => {
                    if !self.windows[window_id].is_created {
                        return 1.0;
                    }
                    return self.windows[window_id].window_geom.dpi_factor;
                }
                CxDrawPassParent::DrawPass(next_pass_id) => {
                    pass_id_walk = next_pass_id;
                }
                _ => {
                    break;
                }
            }
        }
        1.0
    }

    /// A pass's rect in whole pixels. An area's rect comes from f32 instance data: 1080 px at
    /// 2.4375 reads back as 443.07693 pt = 1080.00003 px, and a ceil with no allowance made the
    /// pass (the WM's wallpaper CachedView) 1081 px wide -- drawn back into a 1080-px window it was
    /// squeezed a pixel and the last column showed the clear colour (the Pixel's white line).
    /// A hundredth of a pixel is rounding, not content.
    pub fn get_pass_rect(&self, draw_pass_id: DrawPassId, dpi: f64) -> Option<Rect> {
        let size = |size: Vec2d| Self::pass_logical_size(size, dpi);
        match self.passes[draw_pass_id].pass_rect {
            Some(CxDrawPassRect::Area(area)) => Some(Self::pass_device_rect(area.rect(self), dpi)),
            Some(CxDrawPassRect::AreaOrigin(area, origin)) => {
                let rect = area.rect(self);
                Some(Rect {
                    pos: origin,
                    size: size(rect.size),
                })
            }
            /*Some(CxDrawPassRect::ScaledArea(area, scale)) => {
                let rect = area.rect(self);
                Some(Rect {
                    pos: ((rect.pos * dpi) + 0.01).floor() / dpi,
                    size: scale * ((rect.size * dpi) - 0.01).ceil() / dpi,
                })
            }*/
            Some(CxDrawPassRect::Size(s)) => Some(Rect {
                pos: Vec2d::default(),
                size: size(s),
            }),
            None => None,
        }
    }

    /// A pass's logical size snapped to its whole pixels (`pass_pixel_size` / dpi).
    /// Where a texture pass for `rect` lies in whole device pixels: its origin floored to a pixel
    /// (a hundredth of a pixel is rounding) and its size [`Self::pass_pixel_size`]. A cached view
    /// or capture renders its content relative to this rect, so it must also be drawn back at
    /// exactly this rect: drawn at the raw rect (26 pt below the top at 1.75x is 45.5 px) the
    /// texture was resampled half a pixel off and up to a pixel squeezed -- every window and every
    /// glyph of the WM blurred at fractional scales.
    pub fn pass_device_rect(rect: Rect, dpi: f64) -> Rect {
        Rect { pos: ((rect.pos * dpi) + 0.01).floor() / dpi, size: Self::pass_logical_size(rect.size, dpi) }
    }

    pub fn pass_logical_size(size: Vec2d, dpi: f64) -> Vec2d {
        let (w, h) = Self::pass_pixel_size(size, dpi);
        dvec2(w as f64 / dpi, h as f64 / dpi)
    }

    /// The pixel size of a texture pass of logical `size` at `dpi`: the ONE rounding of a pass's
    /// size to whole pixels (`get_pass_rect`, the frame's pass size and viewport). A render
    /// target a pass draws into is sized with it too, so the pass is exactly its target: a
    /// target floored where the pass was ceiled was a pixel smaller at fractional scales (1.25,
    /// 1.41, 1.75), and the GPU refused the pass every frame (Scope's Glass look and History
    /// view drew nothing on a node). A hundredth of a pixel is rounding, not content.
    pub fn pass_pixel_size(size: Vec2d, dpi: f64) -> (usize, usize) {
        let px = |v: f64| {
            let p = (v * dpi - 0.01).ceil();
            if p.is_finite() && p > 0.0 { p as usize } else { 0 }
        };
        (px(size.x), px(size.y))
    }

    /// What one texel of a BGRA8 render target costs on this backend: the
    /// HAL and WebGL allocate 4 bytes. Caches that budget render targets charge this.
    pub fn render_target_bytes_per_texel(&self) -> usize {
        4
    }

    /// What one texel of a `DepthD32` attachment costs (4 bytes everywhere).
    pub fn depth_target_bytes_per_texel(&self) -> usize {
        4
    }

    /// Depth attachments have their own storage, independently of color targets.
    pub fn depth_target_rides_with_render_target(&self) -> bool {
        false
    }

    pub fn get_pass_name(&self, draw_pass_id: DrawPassId) -> &str {
        &self.passes[draw_pass_id].debug_name
    }

    pub fn repaint_pass(&mut self, draw_pass_id: DrawPassId) {
        let cxpass = &mut self.passes[draw_pass_id];
        cxpass.paint_dirty = true;
        cxpass.repaint_requested = true;
    }

    /// An external grab/input-frame request is work even for an idle, hidden
    /// window. Repaint its window pass without invalidating tweaked draw
    /// buffers; its child passes paint when dirty, as on any frame. A clean
    /// child's picture is current, and painting it again changes what the
    /// grab sees where a pass reads its own last picture (a probe field's
    /// relight, a temporal resolve): each grab stepped it once more.
    /// Standalone macOS first records any already-pending Draw, then submits
    /// this window before later input, without advancing NextFrame. Other
    /// backends service this work on their ordinary next-render path.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn request_remote_window_present(&mut self, window_id: WindowId) {
        // an external request waits for this window's frame: it paints also while a headset
        // streams
        self.window_redrawn = true;
        self.remote_present_owed = true;
        if let Some(pass) = self.windows[window_id].main_pass_id {
            self.passes[pass].paint_dirty = true;
        }
    }

    /// Paint `child` before `parent`, which samples its output, keeping what
    /// attached it (see [`Self::attach_child_pass`]): a chain of passes
    /// under one attached pass.
    pub fn set_pass_parent(&mut self, child: DrawPassId, parent: DrawPassId) {
        self.passes[child].parent = CxDrawPassParent::DrawPass(parent);
    }

    /// Parent `child` under `parent` for painting order on behalf of
    /// `attached_by`: the draw list being recorded, whose draw calls consume
    /// the child's output. That list is remembered with its current redraw
    /// id; when it is recorded again without calling this, the child is
    /// orphaned and no longer painted. `None` (no list open) parents without
    /// a record, like `DrawPass::set_pass_parent`.
    pub fn attach_child_pass(
        &mut self,
        child: DrawPassId,
        parent: DrawPassId,
        attached_by: Option<DrawListId>,
    ) {
        let attached_by = attached_by.map(|list_id| (list_id, self.draw_lists[list_id].redraw_id));
        let cxpass = &mut self.passes[child];
        cxpass.parent = CxDrawPassParent::DrawPass(parent);
        cxpass.attached_by = attached_by;
    }

    /// Declare that `reader` samples `producer`. Each declaration replaces the
    /// reader's previous one. With no draw list open, the read lasts for the
    /// reader's lifetime or until the producer is detached or withdrawn.
    pub fn add_pass_reader(
        &mut self,
        producer: DrawPassId,
        reader: DrawPassId,
        declared_by: Option<DrawListId>,
    ) {
        let entry = PassReader {
            pass: reader,
            generation: self.passes.0.pool[reader.0].generation,
            declared_by: declared_by.map(|list| (list, self.draw_lists[list].redraw_id)),
        };
        let readers = &mut self.passes[producer].readers;
        if let Some(previous) = readers.iter_mut().find(|r| r.pass == reader) {
            *previous = entry;
        } else {
            readers.push(entry);
        }
    }

    /// True when the draw list that attached `draw_pass_id` has been recorded
    /// again since without re-attaching it, or was freed: nothing samples the
    /// pass any more. Its own draw list is frozen at the frame that last began
    /// it, and the geometries and textures those draw calls name may since
    /// have been freed and their slots reused — painting it would draw
    /// whatever now sits in them (the gauss scene pass after the window stopped
    /// capturing was re-encoded every pan frame with the map's evicted tile
    /// geometries under other tiles' meshes: tens of millions of triangles into
    /// a texture nobody read).
    pub fn pass_attachment_is_stale(&self, draw_pass_id: DrawPassId) -> bool {
        self.pass_recording_is_stale(self.passes[draw_pass_id].attached_by)
    }

    pub(crate) fn pass_reader_is_stale(&self, reader: &PassReader) -> bool {
        !self.passes.0.is_live_generation(reader.pass.0, reader.generation)
            || self.pass_recording_is_stale(reader.declared_by)
    }

    fn pass_recording_is_stale(&self, recording: Option<(DrawListId, u64)>) -> bool {
        let Some((list_id, redraw_id)) = recording else {
            return false;
        };
        // A dropped list (its widget is gone) keeps its slot and generation
        // until reuse; that orphans the pass just the same.
        self.draw_lists.is_id_freed(list_id) || self.draw_lists[list_id].redraw_id != redraw_id
    }

    pub fn repaint_pass_and_child_passes(&mut self, draw_pass_id: DrawPassId) {
        let cxpass = &mut self.passes[draw_pass_id];
        cxpass.paint_dirty = true;
        for sub_pass_id in self.passes.id_iter() {
            if let CxDrawPassParent::DrawPass(dep_pass_id) = self.passes[sub_pass_id].parent.clone()
            {
                if dep_pass_id == draw_pass_id {
                    self.repaint_pass_and_child_passes(sub_pass_id);
                }
            }
        }
    }

    pub fn redraw_pass_and_child_passes(&mut self, draw_pass_id: DrawPassId) {
        let cxpass = &self.passes[draw_pass_id];
        if let Some(main_list_id) = cxpass.main_draw_list_id {
            self.redraw_list_and_children(main_list_id);
        }
        // lets redraw all subpasses as well
        for sub_pass_id in self.passes.id_iter() {
            if let CxDrawPassParent::DrawPass(dep_pass_id) = self.passes[sub_pass_id].parent.clone()
            {
                if dep_pass_id == draw_pass_id {
                    self.redraw_pass_and_child_passes(sub_pass_id);
                }
            }
        }
    }

    /// A redraw asked for: unless it is a remote headset's frame (`in_xr_update`), the windows
    /// paint with it.
    #[inline]
    pub(crate) fn note_window_redraw(&mut self) {
        if !self.in_xr_update {
            self.window_redrawn = true;
        }
    }

    #[track_caller]
    pub fn redraw_all(&mut self) {
        self.frame_requests += 1;
        crate::frame_sources::note(crate::frame_sources::Kind::Redraw, std::panic::Location::caller());
        self.note_window_redraw();
        self.new_draw_event.redraw_all = true;
    }

    #[track_caller]
    pub fn redraw_area(&mut self, area: Area) {
        if let Some(draw_list_id) = area.draw_list_id() {
            self.redraw_list(draw_list_id);
        }
    }

    pub fn redraw_area_in_draw(&mut self, area: Area) {
        if let Some(draw_list_id) = area.draw_list_id() {
            self.redraw_list_in_draw(draw_list_id);
        }
    }

    /// Record this list the next time a draw reaches it, however many draws pass
    /// first. Mark its detached codeflow ancestors in the same pass so the walk
    /// will visit it. This asks for no frame.
    pub fn record_list_when_reached(&mut self, draw_list_id: DrawListId) {
        if self.draw_lists.is_id_freed(draw_list_id) {
            return;
        }
        let list = &mut self.draw_lists[draw_list_id];
        list.record_when_reached = true;
        let Some(pass) = list.draw_pass_id else { return };
        let mut parent = list.codeflow_parent_id;
        let mut reached = self.attached_draw_lists(pass);
        while let Some(id) = parent {
            if self.draw_lists.is_id_freed(id) || !reached.insert(id) {
                break;
            }
            let list = &mut self.draw_lists[id];
            if list.draw_pass_id != Some(pass) {
                break;
            }
            list.record_when_reached = true;
            parent = list.codeflow_parent_id;
        }
    }

    /// Record the area's list when next reached, if the area is still valid.
    pub fn record_area_when_reached(&mut self, area: Area) {
        if area.is_valid(self) {
            if let Some(list) = area.draw_list_id() {
                self.record_list_when_reached(list);
            }
        }
    }

    #[track_caller]
    pub fn redraw_area_and_children(&mut self, area: Area) {
        if let Some(draw_list_id) = area.draw_list_id() {
            self.redraw_list_and_children(draw_list_id);
        }
    }

    /// The list records again in the next drawing. Asked while the frame draws: a list this
    /// drawing has not recorded yet records in it (its turn in the walk is still to come), one it
    /// recorded already, or is recording, in the next frame. Nothing asked in a draw is lost, and
    /// nothing records twice in one.
    #[track_caller]
    pub fn redraw_list(&mut self, draw_list_id: DrawListId) {
        if self.in_draw_event {
            self.redraw_while_drawing(draw_list_id, false, std::panic::Location::caller());
            return;
        }
        self.frame_requests += 1;
        crate::frame_sources::note(crate::frame_sources::Kind::Redraw, std::panic::Location::caller());
        self.note_window_redraw();
        self.redraw_list_in_draw(draw_list_id);
    }

    pub fn redraw_list_in_draw(&mut self, draw_list_id: DrawListId) {
        if self
            .new_draw_event
            .draw_lists
            .iter()
            .position(|v| *v == draw_list_id)
            .is_some()
        {
            return;
        }
        self.new_draw_event.draw_lists.push(draw_list_id);
    }

    /// [`Self::redraw_list`] of the list and every list drawn inside it.
    #[track_caller]
    pub fn redraw_list_and_children(&mut self, draw_list_id: DrawListId) {
        if self.in_draw_event {
            self.redraw_while_drawing(draw_list_id, true, std::panic::Location::caller());
            return;
        }
        self.frame_requests += 1;
        crate::frame_sources::note(crate::frame_sources::Kind::Redraw, std::panic::Location::caller());
        self.note_window_redraw();
        if self
            .new_draw_event
            .draw_lists_and_children
            .iter()
            .position(|v| *v == draw_list_id)
            .is_some()
        {
            return;
        }
        self.new_draw_event
            .draw_lists_and_children
            .push(draw_list_id);
    }

    fn redraw_while_drawing(&mut self, list: DrawListId, children: bool, by: &'static std::panic::Location<'static>) {
        if self.draw_lists.is_id_freed(list) {
            return;
        }
        if self.recorded_in_this_drawing(list) {
            self.redraw_next_frame(list, children, by);
        } else if !self.in_draw_redraws.iter().any(|r| r.list == list && r.children == children) {
            self.in_draw_redraws.push(InDrawRedraw { list, children, by });
        }
    }

    fn redraw_next_frame(&mut self, list: DrawListId, children: bool, by: &'static std::panic::Location<'static>) {
        self.frame_requests += 1;
        crate::frame_sources::note(crate::frame_sources::Kind::Redraw, by);
        self.note_window_redraw();
        let lists = if children { &mut self.new_draw_event.draw_lists_and_children } else { &mut self.new_draw_event.draw_lists };
        if !lists.contains(&list) {
            lists.push(list);
        }
    }

    /// The drawing under way recorded `list`, or is recording it.
    fn recorded_in_this_drawing(&self, list: DrawListId) -> bool {
        self.draw_lists.checked_index(list).is_some_and(|l| l.redraw_id > self.drawing_start)
    }

    /// The draw event ended: a list asked for in it that it never recorded (behind a list the
    /// frame kept, or gone from the walk) records in the next frame.
    pub(crate) fn carry_in_draw_redraws(&mut self) {
        // taken and put back: the list keeps its room for the next draw
        let mut asked = std::mem::take(&mut self.in_draw_redraws);
        for r in asked.drain(..) {
            if !self.draw_lists.is_id_freed(r.list) && !self.recorded_in_this_drawing(r.list) {
                self.redraw_next_frame(r.list, r.children, r.by);
            }
        }
        self.in_draw_redraws = asked;
    }

    pub fn get_ime_area_rect(&self) -> Rect {
        self.ime_area.rect(self)
    }

    /// The `ime_scope` that the focused text input last showed the IME from.
    pub fn ime_area_scope(&self) -> u64 {
        self.ime_area_scope
    }

    pub fn update_area_refs(&mut self, old_area: Area, new_area: Area) -> Area {
        if old_area == Area::Empty {
            return new_area;
        }
        if self.ime_area == old_area {
            self.ime_area = new_area;
        }
        self.fingers.update_area(old_area, new_area);
        self.drag_drop.update_area(old_area, new_area);
        self.keyboard.update_area(old_area, new_area);

        new_area
    }

    pub fn set_key_focus(&mut self, focus_area: Area) {
        self.keyboard.set_key_focus(focus_area);
    }

    /// Like [`Self::set_key_focus`], for focus the user gave, e.g., by pressing on `focus_area` or tabbing to it.
    pub fn set_key_focus_from_user(&mut self, focus_area: Area) {
        self.keyboard.set_key_focus_from_user(focus_area);
    }

    /// Gives `focus_area` the key focus back, as the user's if `is_from_user`,
    /// e.g., where it was before a popup took it.
    pub fn restore_key_focus(&mut self, focus_area: Area, is_from_user: bool) {
        self.keyboard.restore_key_focus(focus_area, is_from_user);
    }

    /// Whether `focus_area` has key focus that the user gave it, rather than code.
    pub fn has_key_focus_from_user(&self, focus_area: Area) -> bool {
        self.keyboard.has_key_focus_from_user(focus_area)
    }

    /// The window lost the keyboard: its key focus is kept (and followed through redraws) for
    /// `unpark_key_focus`, and the live focus is cleared.
    pub fn park_key_focus(&mut self, window: WindowId) {
        self.keyboard.park_key_focus(window);
    }

    pub fn unpark_key_focus(&mut self, window: WindowId) {
        self.keyboard.unpark_key_focus(window);
    }

    pub fn key_focus(&self) -> Area {
        self.keyboard.key_focus()
    }

    /// The area queued to hold key focus once the current event settles
    /// (equals [`Self::key_focus`] when no focus change is pending).
    pub fn next_key_focus(&self) -> Area {
        self.keyboard.next_key_focus()
    }

    /// Says whether the widget at `focus_area` takes its keys as typed text: a text field, a code
    /// editor, a terminal, a web page. Only the holder of the key focus can say it (any other area
    /// changes nothing). It says it from its `Hit::KeyFocus`, and again when it turns read-only or
    /// editable; every focus move clears it. Shortcuts and canvases that act on bare keys ask
    /// [`Self::key_focus_takes_text`] and leave the keys alone while it is true.
    pub fn set_key_focus_takes_text(&mut self, focus_area: Area, takes_text: bool) {
        self.keyboard.set_key_focus_takes_text(focus_area, takes_text);
    }

    /// Whether the key focus belongs to a widget that takes its keys as typed text, see
    /// [`Self::set_key_focus_takes_text`].
    pub fn key_focus_takes_text(&self) -> bool {
        self.keyboard.key_focus_takes_text()
    }

    pub fn revert_key_focus(&mut self) {
        self.keyboard.revert_key_focus();
    }

    pub fn has_key_focus(&self, focus_area: Area) -> bool {
        self.keyboard.has_key_focus(focus_area)
    }

    #[track_caller]
    pub fn new_next_frame(&mut self) -> NextFrame {
        self.frame_requests += 1;
        crate::frame_sources::note(crate::frame_sources::Kind::NextFrame, std::panic::Location::caller());
        let res = NextFrame(self.next_frame_id);
        self.next_frame_id += 1;
        self.new_next_frames.insert(res);
        res
    }

    /// How many frames were asked for so far: next frames, and redraws
    /// outside a draw. Two readings around some work tell whether it asked
    /// for one (a poll that found nothing changed asks for none).
    pub fn frame_requests(&self) -> u64 {
        self.frame_requests
    }

    /// Goes up every time a frame is requested, so a caller can tell whether code it ran asked for one.
    pub fn next_frame_id(&self) -> u64 {
        self.next_frame_id
    }

    /// The frame `next_frame` asked for has not been sent yet. Once it has,
    /// this is false whether or not the asker heard it: a container that
    /// stops passing events on (a closed modal) swallows it, and a widget
    /// running an animation on a frame chain can tell that way that its
    /// chain was cut and re-arm instead of stalling.
    pub fn next_frame_is_pending(&self, next_frame: NextFrame) -> bool {
        self.new_next_frames.contains(&next_frame)
    }

    /// Keeps the display at its fastest refresh rate for about another second. Input already does this,
    /// so it's for content that keeps moving on its own, like a fling. Only Android needs it so far.
    pub fn boost_frame_rate(&mut self) {
        #[cfg(target_os = "android")]
        if !self.platform_ops.iter().any(|queued| matches!(queued, CxOsOp::BoostFrameRate)) {
            self.platform_ops.push_back(CxOsOp::BoostFrameRate);
        }
    }

    /// Whether a screen created now gets its shaders built in the background, ready by the time it opens.
    /// The HAL compiles pipelines asynchronously, but this only reads true on Android, once the first frame has shown.
    pub fn is_building_shaders_in_background(&self) -> bool {
        cfg!(target_os = "android") && crate::first_present_seen()
    }

    /// Sets whether a frame repaints only the parts of the window that changed.
    /// It is off by default, so a frame repaints in full until an app calls this with `true`.
    /// Only the Vulkan and GLES backends do it, and the others ignore the setting.
    pub fn set_partial_repainting(&mut self, is_enabled: bool) {
        #[cfg(not(target_arch = "wasm32"))]
        self.draw_damage.set_enabled(is_enabled);
        #[cfg(target_arch = "wasm32")]
        let _ = is_enabled;
    }

    pub fn send_trigger(&mut self, area: Area, trigger: Trigger) {
        if let Some(triggers) = self.triggers.get_mut(&area) {
            triggers.push(trigger);
        } else {
            let mut new_set = Vec::new();
            new_set.push(trigger);
            self.triggers.insert(area, new_set);
        }
    }

    pub fn set_global<T: 'static + Any + Sized>(&mut self, value: T) {
        if !self.globals.iter().any(|v| v.0 == TypeId::of::<T>()) {
            self.globals.push((TypeId::of::<T>(), Box::new(value)));
        }
    }

    pub fn get_global<T: 'static + Any>(&mut self) -> &mut T {
        let item = self
            .globals
            .iter_mut()
            .find(|v| v.0 == TypeId::of::<T>())
            .unwrap();
        item.1.downcast_mut().unwrap()
    }

    /// Returns an immutable reference to a previously installed Cx-global.
    ///
    /// Unlike [`Cx::get_global`], this accessor does not require mutable access and
    /// does not panic when the requested global has not been installed.
    pub fn get_global_ref<T: 'static + Any>(&self) -> Option<&T> {
        self.globals
            .iter()
            .find(|item| item.0 == TypeId::of::<T>())
            .and_then(|item| item.1.downcast_ref())
    }

    pub fn has_global<T: 'static + Any>(&mut self) -> bool {
        self.globals
            .iter_mut()
            .find(|v| v.0 == TypeId::of::<T>())
            .is_some()
    }

    pub fn global<T: 'static + Any + Default>(&mut self) -> &mut T {
        if !self.has_global::<T>() {
            self.set_global(T::default());
        }
        self.get_global::<T>()
    }

    pub fn spawner(&self) -> &Spawner {
        &self.spawner
    }

    pub fn http_request(&mut self, request_id: LiveId, request: HttpRequest) {
        if !self.script_data.std.has_grant(HostGrants::NETWORK) {
            return;
        }
        if let Err(err) = self.net.http_start(request_id, request) {
            crate::error!("http_request failed for {}: {}", request_id.0, err);
        }
    }

    pub fn cancel_http_request(&mut self, request_id: LiveId) {
        if !self.script_data.std.has_grant(HostGrants::NETWORK) {
            return;
        }
        if let Err(err) = self.net.http_cancel(request_id) {
            crate::error!("cancel_http_request failed for {}: {}", request_id.0, err);
        }
    }
    /*
        pub fn web_socket_open(&mut self, request_id: LiveId, request: HttpRequest) {
            self.platform_ops.push_back(CxOsOp::WebSocketOpen{
                request,
                request_id,
            });
        }

        pub fn web_socket_send_binary(&mut self, request_id: LiveId, data: Vec<u8>) {
            self.platform_ops.push_back(CxOsOp::WebSocketSendBinary{
                request_id,
                data,
            });
        }
    */
    pub fn prepare_video_playback(
        &mut self,
        video_id: LiveId,
        source: VideoSource,
        camera_preview_mode: CameraPreviewMode,
        external_texture_id: u32,
        texture_id: TextureId,
        autoplay: bool,
        should_loop: bool,
    ) {
        self.prepare_video_playback_with_permission(
            video_id,
            source,
            camera_preview_mode,
            external_texture_id,
            texture_id,
            autoplay,
            should_loop,
            crate::permission::Permission::Camera,
        );
    }

    pub fn prepare_headset_camera_playback(
        &mut self,
        video_id: LiveId,
        source: VideoSource,
        camera_preview_mode: CameraPreviewMode,
        external_texture_id: u32,
        texture_id: TextureId,
        autoplay: bool,
        should_loop: bool,
    ) {
        self.prepare_video_playback_with_permission(
            video_id,
            source,
            camera_preview_mode,
            external_texture_id,
            texture_id,
            autoplay,
            should_loop,
            crate::permission::Permission::HeadsetCamera,
        );
    }

    fn prepare_video_playback_with_permission(
        &mut self,
        video_id: LiveId,
        source: VideoSource,
        camera_preview_mode: CameraPreviewMode,
        external_texture_id: u32,
        texture_id: TextureId,
        autoplay: bool,
        should_loop: bool,
        permission: crate::permission::Permission,
    ) {
        if !self.script_data.std.has_grant(video_source_grant(&source)) {
            return;
        }
        if let VideoSource::Camera(..) = &source {
            self.pending_camera_playbacks
                .push(crate::cx::PendingCameraPlayback {
                    permission,
                    video_id,
                    source,
                    camera_preview_mode,
                    external_texture_id,
                    texture_id,
                    autoplay,
                    should_loop,
                });
            let _request_id = self.request_permission(permission);
            return;
        }
        self.platform_ops.push_back(CxOsOp::PrepareVideoPlayback(
            video_id,
            source,
            camera_preview_mode,
            external_texture_id,
            texture_id,
            autoplay,
            should_loop,
        ));
    }

    pub fn handle_camera_permission_result(
        &mut self,
        result: &crate::permission::PermissionResult,
    ) {
        if !matches!(
            result.permission,
            crate::permission::Permission::Camera | crate::permission::Permission::HeadsetCamera
        ) {
            return;
        }
        let pending: Vec<_> = self.pending_camera_playbacks.drain(..).collect();
        for p in pending {
            if p.permission != result.permission {
                self.pending_camera_playbacks.push(p);
                continue;
            }
            match result.status {
                crate::permission::PermissionStatus::Granted => {
                    self.platform_ops.push_back(CxOsOp::PrepareVideoPlayback(
                        p.video_id,
                        p.source,
                        p.camera_preview_mode,
                        p.external_texture_id,
                        p.texture_id,
                        p.autoplay,
                        p.should_loop,
                    ));
                }
                _ => {
                    self.call_event_handler(&crate::event::Event::VideoDecodingError(
                        crate::event::VideoDecodingErrorEvent {
                            video_id: p.video_id,
                            error: match p.permission {
                                crate::permission::Permission::HeadsetCamera => {
                                    "Headset camera permission denied".to_string()
                                }
                                _ => "Camera permission denied".to_string(),
                            },
                        },
                    ));
                }
            }
        }
    }

    pub fn begin_video_playback(&mut self, video_id: LiveId) {
        self.drop_pending_video_transport(video_id);
        self.platform_ops
            .push_back(CxOsOp::BeginVideoPlayback(video_id));
    }

    pub fn pause_video_playback(&mut self, video_id: LiveId) {
        // Last-wins coalescing: one frame should apply a single play/pause
        // intent even though the queue is FIFO.
        self.drop_pending_video_transport(video_id);
        self.platform_ops
            .push_back(CxOsOp::PauseVideoPlayback(video_id));
    }

    pub fn resume_video_playback(&mut self, video_id: LiveId) {
        self.drop_pending_video_transport(video_id);
        self.platform_ops
            .push_back(CxOsOp::ResumeVideoPlayback(video_id));
    }

    pub fn mute_video_playback(&mut self, video_id: LiveId) {
        self.drop_pending_video_mute(video_id);
        self.platform_ops
            .push_back(CxOsOp::MuteVideoPlayback(video_id));
    }

    pub fn unmute_video_playback(&mut self, video_id: LiveId) {
        self.drop_pending_video_mute(video_id);
        self.platform_ops
            .push_back(CxOsOp::UnmuteVideoPlayback(video_id));
    }

    /// Keep only the latest play/pause/begin intent for `video_id`.
    fn drop_pending_video_transport(&mut self, video_id: LiveId) {
        self.platform_ops.retain(|op| match op {
            CxOsOp::BeginVideoPlayback(id)
            | CxOsOp::PauseVideoPlayback(id)
            | CxOsOp::ResumeVideoPlayback(id) => *id != video_id,
            _ => true,
        });
    }

    fn drop_pending_video_mute(&mut self, video_id: LiveId) {
        self.platform_ops.retain(|op| match op {
            CxOsOp::MuteVideoPlayback(id) | CxOsOp::UnmuteVideoPlayback(id) => *id != video_id,
            _ => true,
        });
    }

    pub fn cleanup_video_playback_resources(&mut self, video_id: LiveId) {
        self.platform_ops
            .push_back(CxOsOp::CleanupVideoPlaybackResources(video_id));
    }

    pub fn cancel_pending_camera_playback(&mut self, video_id: LiveId) {
        self.pending_camera_playbacks
            .retain(|pending| pending.video_id != video_id);
    }

    pub fn seek_video_playback(&mut self, video_id: LiveId, position_ms: u64) {
        self.platform_ops
            .push_back(CxOsOp::SeekVideoPlayback(video_id, position_ms));
    }

    pub fn set_video_volume(&mut self, video_id: LiveId, volume: f64) {
        self.platform_ops
            .push_back(CxOsOp::SetVideoVolume(video_id, volume));
    }

    pub fn set_video_playback_rate(&mut self, video_id: LiveId, rate: f64) {
        self.platform_ops
            .push_back(CxOsOp::SetVideoPlaybackRate(video_id, rate));
    }

    pub fn select_video_track(&mut self, video_id: LiveId, index: usize) {
        self.platform_ops
            .push_back(CxOsOp::SelectVideoTrack(video_id, index));
    }

    pub fn select_audio_track(&mut self, video_id: LiveId, index: usize) {
        self.platform_ops
            .push_back(CxOsOp::SelectAudioTrack(video_id, index));
    }

    pub fn prepare_audio_playback(
        &mut self,
        video_id: LiveId,
        source: VideoSource,
        autoplay: bool,
        should_loop: bool,
    ) {
        if !self.script_data.std.has_grant(video_source_grant(&source)) {
            return;
        }
        self.platform_ops.push_back(CxOsOp::PrepareAudioPlayback(
            video_id,
            source,
            autoplay,
            should_loop,
        ));
    }

    pub fn println_resources(&self) {
        println!("Num textures: {}", self.textures.0.pool.len());
    }

    pub fn open_system_savefile_dialog(&mut self) {
        if !self.script_data.std.has_grant(HostGrants::FILE_DIALOGS) {
            return;
        }
        self.platform_ops
            .push_back(CxOsOp::SaveFileDialog(FileDialog::new()));
    }

    pub fn open_system_openfile_dialog(&mut self) {
        self.open_select_file_dialog(FileDialog::new());
    }

    /// Open the platform file picker, configured (title, start
    /// location, type filters, multi-select, id) by `dialog`. The answer
    /// arrives later as a [`crate::file_dialogs::FileDialogAction`] in the
    /// actions pass. Native dialogs return `FileSelected` paths by default;
    /// `want_bytes(true)` and every web dialog return `FileLoaded` instead.
    /// On web this should be called directly from a user input handler:
    /// browsers may reject a picker requested after that activation expires.
    pub fn open_select_file_dialog(&mut self, dialog: FileDialog) {
        if !self.script_data.std.has_grant(HostGrants::FILE_DIALOGS) {
            return;
        }
        self.file_dialogs.begin(&dialog);
        self.platform_ops
            .push_back(CxOsOp::SelectFileDialog(dialog));
    }

    /// Set the maximum bytes accepted for one virtual file and for one
    /// multi-file selection/drop. Both limits default to 512 MiB.
    pub fn set_virtual_file_limits(&mut self, max_file_size: u64, max_total_size: u64) {
        if !self.script_data.std.has_grant(HostGrants::FILE_DIALOGS) {
            return;
        }
        let limits = VirtualFileLimits {
            max_file_size,
            max_total_size,
        };
        self.file_dialogs.set_limits(limits);
        #[cfg(target_arch = "wasm32")]
        self.os
            .from_wasm(crate::os::web::from_wasm::FromWasmSetVirtualFileLimits {
                max_file_size: max_file_size as f64,
                max_total_size: max_total_size as f64,
            });
    }

    pub fn virtual_file_limits(&self) -> VirtualFileLimits {
        self.file_dialogs.limits()
    }

    /// Open the platform's native save panel. The OS asks about
    /// overwriting before answering `SaveFileSelected`.
    pub fn open_save_file_dialog(&mut self, dialog: FileDialog) {
        if !self.script_data.std.has_grant(HostGrants::FILE_DIALOGS) {
            return;
        }
        self.platform_ops.push_back(CxOsOp::SaveFileDialog(dialog));
    }

    /// Queues a finished PDF for the system print UI without waiting for its completion.
    /// The outcome arrives as [`Event::PrintResult`], including on unsupported backends.
    pub fn print_pdf(&mut self, job: PrintJob) -> PrintId {
        let id = PrintId::next();
        if !self.script_data.std.has_grant(HostGrants::FILE_DIALOGS) {
            return id;
        }
        self.platform_ops.push_back(CxOsOp::PrintPdf(id, job));
        id
    }

    /// Whether the active backend offers a PDF print UI. Currently only macOS AppKit does;
    /// applications can offer their own PDF export when this returns false.
    pub fn can_print_pdf(&self) -> bool {
        #[cfg(all(target_os = "macos", not(target_arch = "wasm32")))]
        {
            self.hal.info.is_some_and(|info| {
                info.backend == makepad_hal::backend_id::METAL
                    && info.flags & makepad_hal::info_flags::DISPLAY_CLOCK != 0
            })
        }
        #[cfg(not(all(target_os = "macos", not(target_arch = "wasm32"))))]
        {
            false
        }
    }

    pub fn open_system_savefolder_dialog(&mut self) {
        if !self.script_data.std.has_grant(HostGrants::FILE_DIALOGS) {
            return;
        }
        self.platform_ops
            .push_back(CxOsOp::SaveFolderDialog(FileDialog::new()));
    }

    pub fn open_system_openfolder_dialog(&mut self) {
        if !self.script_data.std.has_grant(HostGrants::FILE_DIALOGS) {
            return;
        }
        self.platform_ops
            .push_back(CxOsOp::SelectFolderDialog(FileDialog::new()));
    }

    /// Open the platform's native folder picker, configured (title, start
    /// location) by `dialog`. The answer arrives later as a
    /// [`crate::file_dialogs::FileDialogAction`] in the actions pass —
    /// `FolderSelected` with the chosen path, or `FolderCancelled`.
    pub fn open_select_folder_dialog(&mut self, dialog: FileDialog) {
        if !self.script_data.std.has_grant(HostGrants::FILE_DIALOGS) {
            return;
        }
        self.platform_ops
            .push_back(CxOsOp::SelectFolderDialog(dialog));
    }

    pub fn event_id(&self) -> u64 {
        self.event_id
    }
}

fn video_source_grant(source: &VideoSource) -> HostGrants {
    match source {
        VideoSource::Network(_) => HostGrants::DEVICE_IO.union(HostGrants::NETWORK),
        VideoSource::Filesystem(_) => HostGrants::DEVICE_IO.union(HostGrants::LOCAL_RESOURCES),
        VideoSource::InMemory(_) | VideoSource::Camera(_, _) | VideoSource::PlaybackSession(_)
        | VideoSource::Session(_) => HostGrants::DEVICE_IO,
    }
}

/// Returns the canPlayType string for the given MIME type on the current platform.
/// Possible values: `""` (cannot play), `"maybe"`, `"probably"`.
pub fn can_play_type(mime: &str) -> &'static str {
    can_play_type_impl(mime)
}

#[cfg(test)]
mod stale_window_tests {
    use super::*;
    use crate::window::WindowHandle;

    #[test]
    fn immutable_global_accessor_is_optional_and_preserves_the_value() {
        let mut cx = Cx::new(Box::new(|_cx: &mut Cx, _event: &Event| {}));
        assert_eq!(cx.get_global_ref::<u64>(), None);
        cx.set_global(41_u64);
        assert_eq!(cx.get_global_ref::<u64>(), Some(&41));
    }

    /// A window the HAL reports at 930×848 points and dpi 2 whose app
    /// shrank its own dpi to 1.6: it lays out 1.25× larger, and a host
    /// pointer at (100, 100) must land at (125, 125) in its points.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_hosted_window_with_a_dpi_override_lays_out_larger_and_remaps_the_host_pointer() {
        let mut cx = Cx::new(Box::new(|_cx: &mut Cx, _event: &Event| {}));
        let window = WindowHandle::new(&mut cx);
        let window_id = window.window_id();
        cx.windows[window_id].is_created = true;
        let restore = makepad_hal::window_state::RESTORE;
        cx.hal_window_geom(window_id, dvec2(0.0, 0.0), dvec2(930.0, 848.0), 2.0, restore);
        assert_eq!(cx.windows[window_id].window_geom.inner_size, dvec2(930.0, 848.0));
        cx.windows[window_id].dpi_override = Some(1.6);
        cx.hal_window_geom(window_id, dvec2(0.0, 0.0), dvec2(930.0, 848.0), 2.0, restore);
        let again = cx.windows[window_id].window_geom.clone();
        assert!(
            (again.inner_size.x - 1162.5).abs() < 1e-9,
            "{:?}",
            again.inner_size
        );
        assert!((again.inner_size.y - 1060.0).abs() < 1e-9);
        assert_eq!(again.dpi_factor, 1.6);
        let mut pos = dvec2(100.0, 100.0);
        cx.dpi_override_scale(&mut pos, window_id);
        assert!(
            (pos.x - 125.0).abs() < 1e-9 && (pos.y - 125.0).abs() < 1e-9,
            "{pos:?}"
        );
        // The host's point (900, 800) is still inside the window: containment is in host points.
        let (hit, origin) = cx.windows.window_id_contains(dvec2(900.0, 800.0));
        assert_eq!(hit, window_id);
        assert_eq!(origin, dvec2(0.0, 0.0));
    }

    #[test]
    fn dpi_override_ignores_closed_and_out_of_range_windows() {
        let mut cx = Cx::new(Box::new(|_cx: &mut Cx, _event: &Event| {}));
        let window = WindowHandle::new(&mut cx);
        let window_id = window.window_id();
        cx.windows[window_id].is_created = true;
        cx.windows[window_id].os_dpi_factor = Some(2.0);
        cx.windows[window_id].dpi_override = Some(1.0);

        let mut live_pos = dvec2(12.0, 8.0);
        cx.dpi_override_scale(&mut live_pos, window_id);
        assert_eq!(live_pos, dvec2(24.0, 16.0));

        cx.windows[window_id].is_created = false;
        let mut closed_pos = dvec2(12.0, 8.0);
        cx.dpi_override_scale(&mut closed_pos, window_id);
        assert_eq!(closed_pos, dvec2(12.0, 8.0));

        let mut stale_pos = dvec2(12.0, 8.0);
        cx.dpi_override_scale(&mut stale_pos, WindowId(usize::MAX, u64::MAX));
        assert_eq!(stale_pos, dvec2(12.0, 8.0));
    }
}

#[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "windows", target_os = "android"))]
fn can_play_type_impl(mime: &str) -> &'static str {
    makepad_hal::can_play_type(mime)
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "windows", target_os = "android")))]
fn can_play_type_impl(_mime: &str) -> &'static str { "" }

#[macro_export]
macro_rules! register_component_factory {
    ( $ cx: expr, $ registry: ident, $ ty: ty, $ factory: ident) => {
        let module_id = LiveModuleId::from_str(&module_path!()).unwrap();
        if let Some((reg, _)) = $cx
            .live_registry
            .borrow()
            .components
            .get_or_create::<$registry>()
            .map
            .get(&LiveType::of::<$ty>())
        {
            if reg.module_id != module_id {
                panic!(
                    "Component already registered {} {}",
                    stringify!($ty),
                    reg.module_id
                );
            }
        }
        $cx.live_registry
            .borrow()
            .components
            .get_or_create::<$registry>()
            .map
            .insert(
                LiveType::of::<$ty>(),
                (
                    LiveComponentInfo {
                        name: LiveId::from_str_with_lut(stringify!($ty)).unwrap(),
                        module_id,
                    },
                    Box::new($factory()),
                ),
            );
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_badge_coalesces_to_last_label() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.take_platform_ops();
        cx.set_app_badge(Some("1".into()));
        cx.set_app_badge(Some("2".into()));
        assert_eq!(cx.take_platform_ops(), vec![CxOsOp::SetAppBadge(Some("2".into()))]);
    }

    #[test]
    fn attention_requests_coalesce_to_one() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.take_platform_ops();
        cx.request_attention();
        cx.request_attention();
        assert_eq!(cx.take_platform_ops(), vec![CxOsOp::RequestAttention]);

        cx.script_data.std.set_grants(HostGrants::ALL.without(HostGrants::DESKTOP_SHELL));
        cx.request_attention();
        assert!(cx.take_platform_ops().is_empty(), "attention requires the desktop shell grant");
    }

    /// A cached view (the WM's whole desk, `WmScene`) is drawn back at the rect its pass renders:
    /// whole device pixels at every scale, and a draw-back at that rect snaps to itself. At 1.75 the
    /// desk sits 26 pt (45.5 px) below the top; drawn there its texture was resampled half a pixel
    /// off and squeezed a pixel, and every window and glyph of the WM blurred (WMSYNC).
    #[test]
    fn a_cached_pass_is_drawn_back_on_whole_pixels_at_its_own_rect() {
        for step in 100..=300 {
            let dpi = step as f64 / 100.0;
            for (x, y, w, h) in [(0.0, 26.0, 2194.2857142857, 1208.2857142857), (976.15, 458.46, 1000.77, 699.23), (0.3, 0.7, 333.3, 77.7)] {
                let rect = Rect { pos: dvec2(x, y), size: dvec2(w, h) };
                let snapped = Cx::pass_device_rect(rect, dpi);
                for v in [snapped.pos.x, snapped.pos.y, snapped.size.x, snapped.size.y] {
                    let px = v * dpi;
                    assert!((px - px.round()).abs() < 1e-6, "{rect:?} at {dpi}: {snapped:?} is not on whole pixels");
                }
                assert_eq!(Cx::pass_device_rect(snapped, dpi), snapped, "{rect:?} at {dpi}: snapping is not idempotent");
                let (tw, th) = Cx::pass_pixel_size(rect.size, dpi);
                assert_eq!(((snapped.size.x * dpi).round() as usize, (snapped.size.y * dpi).round() as usize), (tw, th));
            }
        }
    }

    /// A texture pass and its render target come out the same pixel size for every scale and
    /// window size: the target sized with `pass_pixel_size` of the logical size the pass is set
    /// to, the pass by `get_pass_rect` (snapped to `pass_logical_size`) and then the frame's
    /// pass size (`pass_pixel_size` again). A target floored where the pass was ceiled was a
    /// pixel short at 1.25 / 1.41 / 1.75 and the GPU refused the pass (a node, an app's Glass).
    #[test]
    fn a_pass_is_exactly_its_target_at_every_scale_and_size() {
        let sizes = [1.0, 7.0, 99.5, 333.0, 640.0, 875.25, 876.0, 1179.0, 1180.0, 1235.7, 1920.0, 2559.0, 4097.3];
        let mut checked = 0;
        for step in 100..=250 {
            let dpi = step as f64 / 100.0;
            for &w in &sizes {
                for &h in &sizes {
                    for logical in [dvec2(w, h), dvec2(w, h) * (1.0 - 1e-12)] {
                        let target = Cx::pass_pixel_size(logical, dpi);
                        // the pass: snapped in points, then the frame's pass size from that
                        let pass = Cx::pass_pixel_size(Cx::pass_logical_size(logical, dpi), dpi);
                        assert_eq!(pass, target, "logical {logical:?} at dpi {dpi}");
                        checked += 1;
                    }
                }
            }
        }
        assert_eq!(checked, 151 * 13 * 13 * 2);
    }

    #[test]
    fn nested_overlay_locks_unwind_one_level_at_a_time() {
        let mut cx = Cx::new(Box::new(|_cx: &mut Cx, _event: &Event| {}));
        let list = cx.draw_lists.alloc();
        let area = |rect_id| {
            Area::Rect(crate::area::RectArea {
                draw_list_id: list.id(),
                rect_id,
                redraw_id: 0,
            })
        };
        let (dialog, popover) = (area(0), area(1));

        cx.sweep_lock(dialog);
        cx.block_scrolling_except_within(dialog);
        cx.sweep_lock(popover);
        cx.block_scrolling_except_within(popover);
        assert_eq!(cx.sweep_lock_area(), Some(popover));
        assert_eq!(cx.fingers.blocked_scrolling_exception_area(), Some(popover));

        cx.sweep_unlock(popover);
        cx.unblock_scrolling_within_area(popover);
        assert_eq!(cx.sweep_lock_area(), Some(dialog));
        assert_eq!(cx.fingers.blocked_scrolling_exception_area(), Some(dialog));

        cx.sweep_unlock(dialog);
        cx.unblock_scrolling();
        assert_eq!(cx.sweep_lock_area(), None);
        assert_eq!(cx.fingers.blocked_scrolling_exception_area(), None);
    }

}

/// How many asynchronous loads of one kind a subsystem still has in flight:
/// work started on a worker or the network whose result will change what
/// the app draws once it lands (an image decode, a glyph raster, a fetched
/// resource).
pub type AsyncLoadProbe = fn(&Cx) -> usize;

impl Cx {
    /// Let a subsystem report its asynchronous loads in flight under `kind`
    /// ("image", "glyph", ...). Registering a kind again replaces its probe.
    /// A probe must only count, cheaply: it runs when someone asks
    /// (`pending_async_loads`), never per frame.
    pub fn register_async_load_probe(&mut self, kind: &'static str, probe: AsyncLoadProbe) {
        match self.async_load_probes.iter_mut().find(|(name, _)| *name == kind) {
            Some(entry) => entry.1 = probe,
            None => self.async_load_probes.push((kind, probe)),
        }
    }

    /// Asynchronous loads still in flight, by kind, only the kinds with
    /// any: what a frame drawn now would not show yet. Script resources
    /// (files and fetches Splash asked for) are counted here as
    /// "resource"; image decodes, glyph rasters and the like by the
    /// subsystems that registered a probe. Texture uploads are not loads:
    /// a backend uploads a texture in the frame that first samples it.
    /// Frames presented with a glyph drawn blank: the web build rasterises its glyphs in the
    /// draw (natively the HAL's font service answers after it, see `os::hal::fonts`).
    #[cfg(target_arch = "wasm32")]
    pub fn blank_glyph_frames(&self) -> u64 {
        0
    }

    pub fn pending_async_loads(&self) -> Vec<(&'static str, usize)> {
        let mut pending = Vec::new();
        let resources = self
            .script_data
            .resources
            .resources
            .try_borrow()
            .map(|resources| {
                resources
                    .iter()
                    .filter(|resource| {
                        matches!(resource.data, crate::script::res::CxScriptResourceData::Loading)
                    })
                    .count()
            })
            .unwrap_or(0)
            .max(self.script_data.resources.http_resources.len());
        if resources > 0 {
            pending.push(("resource", resources));
        }
        for (kind, probe) in &self.async_load_probes {
            let count = probe(self);
            if count > 0 {
                pending.push((*kind, count));
            }
        }
        pending
    }
}

impl Cx {
    /// Drain completed tickets without waiting. Call on Event::Signal, also
    /// when no pass needs repainting. Returned HostBuf payloads belong to the
    /// caller and are no longer charged to the platform's result budget.
    pub fn try_take_texture_readbacks(&mut self) -> Vec<crate::texture::TextureReadback> {
        self.take_texture_readback_results(false)
            .into_iter()
            .map(|(_, result)| result)
            .collect()
    }

    /// Drain completed readbacks of these tickets only, leaving every other
    /// ticket for its own requester. Several consumers in one process (a
    /// thumbnail renderer and a frame exporter, say) each call this with
    /// the tickets their `Texture::read_back` calls returned; a finished
    /// ticket is returned once and then forgotten. The same results and
    /// budget accounting as [`Cx::try_take_texture_readbacks`], which
    /// takes all of them and suits a process with a single consumer.
    pub fn try_take_texture_readbacks_for(
        &mut self,
        tickets: &[crate::texture::ReadbackTicket],
    ) -> Vec<crate::texture::TextureReadback> {
        if tickets.is_empty() {
            return Vec::new();
        }
        self.take_texture_readback_results_where(false, |ticket| tickets.contains(&ticket))
            .into_iter()
            .map(|(_, result)| result)
            .collect()
    }

    pub(crate) fn take_texture_readback_results(
        &mut self,
        legacy: bool,
    ) -> Vec<(TextureId, crate::texture::TextureReadback)> {
        self.take_texture_readback_results_where(legacy, |_| true)
    }

    fn take_texture_readback_results_where(
        &mut self,
        legacy: bool,
        wanted: impl Fn(crate::texture::ReadbackTicket) -> bool,
    ) -> Vec<(TextureId, crate::texture::TextureReadback)> {
        use crate::texture::ReadbackError;
        if self.textures.1.readbacks.slots.is_empty() {
            return Vec::new();
        }
        self.validate_pending_readbacks();
        self.poll_texture_readbacks();
        let state = &mut self.textures.1.readbacks;
        let mut results = Vec::new();
        let mut index = 0;
        while index < state.slots.len() {
            let slot = &mut state.slots[index];
            if slot.legacy != legacy || !wanted(slot.result.ticket) {
                index += 1;
                continue;
            }
            if let Some(receive) = &slot.receive {
                match receive.try_recv() {
                    Ok(result) => {
                        slot.result.data = result;
                        slot.receive = None;
                    }
                    Err(crate::makepad_network::mpsc::TryRecvError::Disconnected) => {
                        slot.result.data = Err(ReadbackError::DeviceLost);
                        slot.receive = None;
                    }
                    Err(crate::makepad_network::mpsc::TryRecvError::Empty) => {}
                }
            }
            if !slot.pending && slot.receive.is_none() {
                let mut slot = state.slots.remove(index);
                if slot.admitted { state.reserved_bytes -= slot.reserved_bytes; }
                if slot.cancelled {
                    slot.result.data = Err(ReadbackError::Cancelled);
                }
                results.push((slot.texture.texture_id(), slot.result));
            } else {
                index += 1;
            }
        }
        if self.admit_waiting_readbacks() { self.poll_texture_readbacks(); }
        results
    }

    /// Cancel publication. An in-flight allocation stays pinned until its
    /// copy/lease finishes; the ticket then yields Cancelled instead of bytes.
    pub fn cancel_texture_readback(&mut self, ticket: crate::texture::ReadbackTicket) -> bool {
        let Some(slot) = self
            .textures
            .1
            .readbacks
            .slots
            .iter_mut()
            .find(|slot| slot.result.ticket == ticket)
        else {
            return false;
        };
        slot.cancelled = true;
        if slot.pending {
            slot.pending = false;
        }
        if !slot.admitted { self.poll_texture_readbacks(); }
        crate::thread::SignalToUI::set_ui_signal();
        true
    }

    pub fn texture_readback_usage(&self) -> crate::texture::TextureReadbackUsage {
        crate::texture::TextureReadbackUsage {
            requests: self.textures.1.readbacks.slots.len(),
            waiting: self.textures.1.readbacks.slots.iter().filter(|slot| slot.pending && !slot.admitted).count(),
            reserved_bytes: self.textures.1.readbacks.reserved_bytes,
        }
    }

    /// Last submitted renderer serial. Recording a Draw event does not advance
    /// this value. See `Texture` for backend units and ordering guarantees.
    pub fn frame_submission_serial(&self) -> u64 {
        self.textures
            .1
            .serials
            .submitted
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Publish an immutable block of instance data (stride `slots`) as a
    /// shared publication. The block is charged against the device envelope
    /// and refused with `PublishError::NoRoom` when it does not fit; the
    /// receipt starts `Pending` and the backend marks it ready once the
    /// backing copy landed. Draw items reference `(block, first, count)`.
    pub fn publish_instances(
        &self,
        slots: usize,
        data: std::sync::Arc<[f32]>,
        hints: crate::shared_instances::PublishHints,
    ) -> Result<crate::shared_instances::SharedInstances, crate::shared_instances::PublishError> {
        self.publications.publish(slots, data, hints)
    }

    /// The context's publication totals: charged, pending retirement, the
    /// derived envelope and the live count.
    pub fn publication_accounting(&self) -> crate::shared_instances::PublicationAccounting {
        self.publications.accounting()
    }

    /// The producer's pacing input for this frame: room under the envelope
    /// plus the backend's last copy observation (recorded by the backend
    /// through `Publications::record_observation`), against the time the
    /// caller still has in the frame.
    pub fn publish_backpressure(
        &self,
        frame_remaining_ns: u64,
    ) -> crate::shared_instances::PublishBackpressure {
        self.publications.backpressure(frame_remaining_ns)
    }

    /// Set the publication envelope from the machine's numbers
    /// (`retained_instances::retained_device_envelope`), once the backend
    /// knows them. Zero (unknown) refuses nothing.
    pub fn set_publication_envelope(&self, bytes: usize) {
        self.publications.set_envelope(bytes);
    }

    /// Whether a pass submitted with a serial in `first..=last` completed with draws left out:
    /// a pipeline they use was still being built for its target's layout (the HAL's
    /// `FramePartial`; they come with a later paint). A pass's owner sees it painted when it was
    /// built, so an offscreen render that takes its pictures checks this once the frame's passes
    /// completed (`Texture::gpu_drawn`) and draws the frame again. The latest 256 are kept.
    pub fn frames_partial(&self, first: u64, last: u64) -> bool {
        self.textures.1.partial.iter().any(|serial| (first..=last).contains(serial))
    }

    /// The time from one window frame to the next, in seconds: the display's refresh where a
    /// display paces the app, else the event loop's own frame period.
    pub fn display_frame_interval(&self) -> f64 {
        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.hal.frame_interval > 0.0 { self.hal.frame_interval } else { crate::os::hal::BEAT.as_secs_f64() }
        }
        #[cfg(target_arch = "wasm32")]
        { 1.0 / 60.0 }
    }

    /// The longest GPU time of the last eight window frames the backend reported a time for, in
    /// seconds. One frame's time varies from the next; the longest of the recent ones seldom falls
    /// short of it. What is left of [`Self::display_frame_interval`] is the GPU's time for work no
    /// window frame waits for (`DrawPass::set_background`). `None` before the first such frame
    /// and where the backend reports no times: then none of the interval is known to be free.
    pub fn window_frame_gpu_time(&self) -> Option<f64> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let ns = self.hal.window_gpu_ns.iter().copied().max().unwrap_or(0);
            (ns > 0).then(|| ns as f64 * 1e-9)
        }
        #[cfg(target_arch = "wasm32")]
        { None }
    }

    /// Last observed completed prefix, without polling the backend. Progress
    /// timers use `frame_completion_serial` to refresh this nonblocking snapshot.
    pub fn frame_completed_serial(&self) -> u64 {
        self.textures.1.serials.completed.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Poll without waiting, collect finished texture retirements, and return
    /// the greatest serial whose entire prefix has completed. Call again while
    /// pending, even when the application does not need to repaint.
    pub fn frame_completion_serial(&mut self) -> u64 {
        self.poll_texture_lifetimes();
        self.textures
            .1
            .serials
            .completed
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Allocated texture bytes, including free pool slots and pending releases.
    /// Unknown externally owned allocations are omitted. This is an on-demand
    /// O(pool size) measurement; ordinary rendering does not scan the pool.
    #[cfg(target_arch = "wasm32")]
    pub fn texture_pool_bytes(&self) -> u64 {
        self.textures.0.pool.iter().enumerate().fold(
            self.textures.1.retired.iter().fold(0u64, |sum, retired| {
                sum.saturating_add(retired.os.allocated_bytes(self).unwrap_or(retired.bytes))
            }),
            |sum, (index, slot)| {
                sum.saturating_add(
                    self.texture_allocation_bytes(TextureId::from_pool_slot(
                        index,
                        slot.generation,
                    ))
                    .unwrap_or(0),
                )
                .saturating_add(
                    slot.item
                        .previous_platform_resource
                        .as_ref()
                        .and_then(|os| os.allocated_bytes(self))
                        .unwrap_or(0),
                )
            },
        )
    }

}

#[cfg(test)]
mod grant_sink_tests {
    use super::*;
    use crate::{
        area::RectArea,
        draw_list::{CxRectArea, DrawList},
        event::{DragOut, Hit},
        native_layer::{NativeContent, NativeLayerMode, NativeLayerOperation},
        notification::Notification,
        permission::Permission,
        tray::TrayIcon,
        window::WindowHandle,
    };
    use makepad_script_std::ScriptStd;

    const DESKTOP_BITS: [HostGrants; 8] = [
        HostGrants::CLIPBOARD, HostGrants::OPEN_URL, HostGrants::BROWSER_NAV,
        HostGrants::DESKTOP_SHELL, HostGrants::DRAG, HostGrants::NATIVE_LAYERS,
        HostGrants::FILE_DIALOGS, HostGrants::DEVICE_IO,
    ];

    fn context(grants: HostGrants) -> Cx {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.script_data.std.set_grants(grants);
        cx.platform_ops.clear();
        cx
    }

    #[test]
    fn host_grants_blocks_desktop_capture_without_grant() {
        use crate::desktop_capture::{DesktopCaptureOptions, DesktopSource};
        let mut cx = context(HostGrants::ALL.without(HostGrants::SCREEN_CAPTURE));
        assert_eq!(cx.list_desktop_sources(true), 0);
        let opts = DesktopCaptureOptions { source: DesktopSource::Display(1), max_fps: 30,
            max_width: 1920, max_height: 1080, show_cursor: true, capture_audio: true, exclude_self: true };
        let result = cx.start_desktop_capture(opts, Box::new(|_| panic!("denied stream called sink")));
        assert_eq!(result.err().as_deref(), Some("SCREEN_CAPTURE host grant required"));

        // An impossible size exercises the granted native entry and its discard thunk
        // without enumerating a screen or asking the user for permission.
        cx.script_data.std.set_grants(HostGrants::SCREEN_CAPTURE);
        let owner = std::sync::Arc::new(());
        let held = owner.clone();
        let result = cx.start_desktop_capture(
            DesktopCaptureOptions { max_width: 1, ..opts },
            Box::new(move |_| { let _ = &held; panic!("invalid capture called sink"); }),
        );
        assert!(result.is_err());
        assert_ne!(result.err().as_deref(), Some("SCREEN_CAPTURE host grant required"));
        assert_eq!(std::sync::Arc::strong_count(&owner), 1, "failed start must release the app's sink");
    }

    #[test]
    fn host_grants_bit_layout_and_algebra() {
        let mut all = HostGrants::NONE;
        let mut desktop = HostGrants::NONE;
        for (index, bit) in [HostGrants::NETWORK, HostGrants::LOCAL_RESOURCES].into_iter()
            .chain(DESKTOP_BITS).enumerate()
        {
            assert_eq!(bit.bits(), 1 << index, "wrong grant at bit {index}");
            all = all.union(bit);
            if index >= 2 {
                desktop = desktop.union(bit);
            }
        }
        assert_eq!(desktop, HostGrants::DESKTOP_ALL, "desktop mask covers exactly the desktop bits");
        assert_eq!(HostGrants::SCREEN_CAPTURE.bits(), 1 << 10);
        assert!(!desktop.contains(HostGrants::SCREEN_CAPTURE));
        all = all.union(HostGrants::SCREEN_CAPTURE);
        assert_eq!(all, HostGrants::ALL, "host mask covers every bit");
        assert!(all.without(all).is_empty(), "removing all grants leaves the empty mask");
        assert_eq!(all.without(HostGrants::CLIPBOARD).bits(), 0b111_1111_1011, "only clipboard is removed");

        let cx = Cx::new(Box::new(|_, _| {}));
        let mut std = ScriptStd::with_network_runtime(cx.net.clone());
        assert_eq!(std.grants(), HostGrants::ALL, "the main host starts fully granted");
        std.restrict_grants(HostGrants::NETWORK);
        assert!(std.net.is_some(), "retaining NETWORK keeps its installed runtime");
        std.restrict_grants(HostGrants::ALL);
        assert_eq!(std.grants(), HostGrants::NETWORK, "restriction cannot add a bit");
        std.set_grants(HostGrants::NONE);
        assert!(std.net.is_none(), "revoking NETWORK drops its installed runtime");
    }

    fn check_clipboard_hits(cx: &mut Cx, allowed: bool) {
        let list = DrawList::new(cx);
        let draw_list = &mut cx.draw_lists[list.id()];
        draw_list.rect_areas.push(CxRectArea { rect: Rect::default(), draw_clip: Default::default() });
        let area = Area::Rect(RectArea { draw_list_id: list.id(), rect_id: 0, redraw_id: draw_list.redraw_id });
        cx.set_key_focus(area);
        cx.keyboard.cycle_key_focus_changed();
        assert!(area.is_valid(cx) && cx.keyboard.has_key_focus(area), "clipboard target must be live and focused");
        let copy = Event::TextCopy(Default::default()).hits(cx, area);
        let cut = Event::TextCut(Default::default()).hits(cx, area);
        if allowed {
            assert!(matches!(copy, Hit::TextCopy(_)), "a focused clipboard grantee receives copy");
            assert!(matches!(cut, Hit::TextCut(_)), "a focused clipboard grantee receives cut");
        } else {
            assert!(matches!(copy, Hit::Nothing), "copy reached a focused widget without CLIPBOARD");
            assert!(matches!(cut, Hit::Nothing), "cut reached a focused widget without CLIPBOARD");
        }
    }

    // Check each operation at its call site, including its payload and any unexpected queued op.
    fn expect_op(cx: &mut Cx, allowed: bool, op: CxOsOp) {
        let name = op.name();
        let grants = cx.script_data.std.grants();
        assert_eq!(cx.platform_ops.pop_front(), allowed.then_some(op), "{name} under {grants:?}");
    }

    #[test]
    fn notice_ops_need_the_desktop_shell_grant() {
        let mut cx = context(HostGrants::ALL.without(HostGrants::DESKTOP_SHELL));
        let mut window = WindowHandle::new(&mut cx);
        let id = window.window_id();
        window.configure_notice(&mut cx);
        assert!(!cx.windows[id].notice, "configuring requires the desktop shell grant");
        let place = NoticePlace { corner: crate::ScreenCorner::TopRight, size: dvec2(100.0, 50.0), margin: 4.0 };
        cx.script_data.std.set_grants(HostGrants::DESKTOP_SHELL);
        window.configure_notice(&mut cx);
        assert!(cx.windows[id].notice, "the desktop shell grant permits configuring");
        cx.script_data.std.set_grants(HostGrants::NONE);
        window.show_notice(&mut cx, place);
        assert!(cx.platform_ops.is_empty(), "showing a configured notice still requires the grant");
    }

    fn check_desktop_families(cx: &mut Cx, grants: HostGrants) {
        let clipboard = grants.contains(HostGrants::CLIPBOARD);
        check_clipboard_hits(cx, clipboard);
        cx.copy_to_clipboard("selection");
        expect_op(cx, clipboard, CxOsOp::CopyToClipboard(ClipboardWrite::text("selection")));
        let read = cx.read_clipboard();
        assert_eq!(read, if clipboard { 1 } else { 0 }, "clipboard read ID under {grants:?}");
        #[cfg(not(target_arch = "wasm32"))]
        expect_op(cx, clipboard, CxOsOp::ReadClipboard(read));

        let open = grants.contains(HostGrants::OPEN_URL);
        let url = "https://example.invalid/";
        cx.open_url(url, OpenUrlInPlace::Yes);
        expect_op(cx, open, CxOsOp::OpenUrl { url: url.into(), in_place: OpenUrlInPlace::Yes });
        <Cx as CxOsApi>::open_url(cx, url, OpenUrlInPlace::No);
        expect_op(cx, open, CxOsOp::OpenUrl { url: url.into(), in_place: OpenUrlInPlace::No });

        let nav = grants.contains(HostGrants::BROWSER_NAV);
        cx.browser_update_url("/one", false);
        expect_op(cx, nav, CxOsOp::BrowserUpdateUrl { url: "/one".into(), replace: false });
        <Cx as CxOsApi>::browser_update_url(cx, "/two", true);
        expect_op(cx, nav, CxOsOp::BrowserUpdateUrl { url: "/two".into(), replace: true });
        cx.browser_history_go(1);
        expect_op(cx, nav, CxOsOp::BrowserHistoryGo(1));
        <Cx as CxOsApi>::browser_history_go(cx, -1);
        expect_op(cx, nav, CxOsOp::BrowserHistoryGo(-1));
        cx.browser_history_go(0);
        assert!(cx.platform_ops.is_empty(), "zero history delta queued an op under {grants:?}");

        let shell = grants.contains(HostGrants::DESKTOP_SHELL);
        let id = LiveId(7);
        cx.update_macos_menu(MacosMenu::Line);
        expect_op(cx, shell, CxOsOp::UpdateMacosMenu(MacosMenu::Line));
        let tray = TrayIcon { id, image: Default::default(), tooltip: "tray".into(), menu: vec![], dropdown: false };
        cx.set_tray(tray.clone());
        expect_op(cx, shell, CxOsOp::SetTray(tray));
        cx.remove_tray(id);
        expect_op(cx, shell, CxOsOp::RemoveTray(id));
        let note = Notification { id, title: "title".into(), body: "body".into() };
        cx.post_notification(note.clone());
        expect_op(cx, shell, CxOsOp::PostNotification(note));
        cx.remove_notification(id);
        expect_op(cx, shell, CxOsOp::RemoveNotification(id));
        cx.show_in_dock(false);
        expect_op(cx, shell, CxOsOp::ShowInDock(false));
        cx.lock_mouse_pointer(true);
        expect_op(cx, shell, CxOsOp::LockMousePointer(true));
        cx.cancel_quit();
        expect_op(cx, shell, CxOsOp::CancelQuit);
        cx.os_type = OsType::Ios(Default::default());
        cx.defer_system_gestures(ScreenEdges::BOTTOM);
        expect_op(cx, shell, CxOsOp::DeferSystemGestures(ScreenEdges::BOTTOM));
        cx.set_screen_orientation(ScreenOrientation::Portrait);
        expect_op(cx, shell, CxOsOp::SetScreenOrientation(ScreenOrientation::Portrait));
        cx.set_keep_screen_on(true);
        expect_op(cx, shell, CxOsOp::SetKeepScreenOn(true));
        cx.os_type = OsType::Macos;
        let mut window = WindowHandle::new(cx);
        let wid = window.window_id();
        expect_op(cx, shell, CxOsOp::CreateWindow(wid));
        cx.windows[wid].is_created = true;
        window.set_title(cx, "New title".into());
        expect_op(cx, shell, CxOsOp::SetWindowTitle(wid, crate::window::badge_window_title("New title".into())));
        let visuals = WindowVisuals { transparent: true, ..WindowVisuals::default() };
        window.set_window_visuals(cx, visuals);
        expect_op(cx, shell, CxOsOp::SetWindowVisuals(wid, visuals));
        cx.set_window_dpi_override(wid, Some(2.0));
        expect_op(cx, shell, CxOsOp::SetWindowDpiOverride(wid, Some(2.0)));
        assert_eq!(cx.windows[wid].dpi_override, shell.then_some(2.0), "window DPI under {grants:?}");

        let drag = grants.contains(HostGrants::DRAG);
        cx.start_dragging(vec![DragItem::String { value: "item".into(), internal_id: None }]);
        assert_eq!(cx.drag_drop.has_internal_drag(), drag, "internal drag under {grants:?}");
        cx.start_external_dragging(wid, DragOut { items: vec![], image: None });
        expect_op(cx, drag, CxOsOp::StartExternalDragging { window_id: wid, items: vec![], image: None });

        let native = grants.contains(HostGrants::NATIVE_LAYERS);
        let content = NativeContent::Web { url: url.into() };
        let layer = cx.native_layer_new(content.clone());
        expect_op(cx, native, CxOsOp::NativeLayerCreate { id: layer.id(), content });
        let mode = if native { NativeLayerMode::Pending } else { NativeLayerMode::Unsupported };
        assert_eq!(layer.mode(cx), mode, "native-layer creation mode under {grants:?}");
        cx.native_layer(layer.id()).navigate(url, true);
        expect_op(cx, native, CxOsOp::NativeLayerOp { id: layer.id(), op: NativeLayerOperation::Navigate { url: url.into(), replace: true } });
        if native {
            cx.script_data.std.restrict_grants(grants.without(HostGrants::NATIVE_LAYERS));
            cx.native_layer(layer.id()).navigate(url, false);
            assert!(cx.platform_ops.is_empty(), "revoking NATIVE_LAYERS stops operations on a live layer");
            cx.native_layer(layer.id()).close();
            expect_op(cx, true, CxOsOp::NativeLayerDestroy { id: layer.id() });
            cx.script_data.std.set_grants(grants);
        }

        let dialogs = grants.contains(HostGrants::FILE_DIALOGS);
        cx.open_select_file_dialog(FileDialog::new());
        expect_op(cx, dialogs, CxOsOp::SelectFileDialog(FileDialog::new()));
        let device = grants.contains(HostGrants::DEVICE_IO);
        let req = cx.request_permission(Permission::Location);
        assert_eq!(req, if device { 1 } else { 0 }, "permission request ID under {grants:?}");
        expect_op(cx, device, CxOsOp::RequestPermission { request_id: req, permission: Permission::Location });
        cx.open_permission_settings(Permission::Camera);
        expect_op(cx, device, CxOsOp::OpenPermissionSettings(Permission::Camera));
        let capture = grants.contains(HostGrants::SCREEN_CAPTURE);
        let id = cx.request_permission(Permission::ScreenCapture);
        assert_eq!(id != 0, capture);
        expect_op(cx, capture, CxOsOp::RequestPermission { request_id: id, permission: Permission::ScreenCapture });
        let id = cx.check_permission(Permission::ScreenCapture);
        assert_eq!(id != 0, capture);
        expect_op(cx, capture, CxOsOp::CheckPermission { request_id: id, permission: Permission::ScreenCapture });
        cx.open_permission_settings(Permission::ScreenCapture);
        expect_op(cx, capture, CxOsOp::OpenPermissionSettings(Permission::ScreenCapture));
        cx.start_location_updates();
        expect_op(cx, device, CxOsOp::StartLocationUpdates);
        assert!(cx.platform_ops.is_empty(), "unexpected trailing ops under {grants:?}: {:?}", cx.platform_ops);
    }

    #[test]
    fn each_grant_bit_enables_only_its_own_sink_family() {
        for bit in DESKTOP_BITS.into_iter().chain([HostGrants::SCREEN_CAPTURE]) {
            for grants in [bit, HostGrants::ALL.without(bit)] {
                let mut cx = context(grants);
                check_desktop_families(&mut cx, grants);
            }
        }
    }

    fn prepare_media(cx: &mut Cx, source: &VideoSource) {
        cx.prepare_video_playback_with_permission(
            LiveId(1), source.clone(), CameraPreviewMode::Auto, 0, cx.null_texture().texture_id(),
            false, false, Permission::Camera,
        );
        cx.prepare_audio_playback(LiveId(2), source.clone(), false, false);
    }

    #[test]
    fn none_grants_refuse_every_desktop_sink() {
        let mut cx = context(HostGrants::NONE);
        check_desktop_families(&mut cx, HostGrants::NONE);
        cx.copy_to_clipboard_flavours(ClipboardWrite { html: Some("selection".into()), ..Default::default() });
        cx.set_primary_selection("selection");
        cx.share_text("share");
        cx.repin_mouse_pointer();
        cx.set_native_appearance(NativeAppearance::Dark);
        assert_ne!(cx.display_context.native_appearance, Some(NativeAppearance::Dark), "denied appearance changed host state");
        #[cfg(not(target_os = "linux"))]
        assert!(!cx.activate_process(1), "denied process activation reported success");
        cx.quit();
        assert!(!cx.request_quit(QuitReason::App), "denied quit request reported handled");

        let mut parent = WindowHandle::new(&mut cx);
        let id = parent.window_id();
        let pos = dvec2(1., 2.);
        let size = dvec2(3., 4.);
        let mut popup = WindowHandle::new_popup(&mut cx, id, pos, size);
        parent.show_at_tray(&mut cx, LiveId(1), size);
        parent.show(&mut cx);
        cx.windows[id].is_created = true;
        parent.minimize(&mut cx);
        parent.maximize(&mut cx);
        parent.fullscreen(&mut cx);
        parent.normal(&mut cx);
        parent.set_topmost(&mut cx, true);
        parent.set_chromeless_when_maximized(&mut cx, true);
        parent.resize(&mut cx, size);
        parent.reposition(&mut cx, pos);
        parent.restore(&mut cx);
        parent.request_close(&mut cx);
        parent.set_visible(&mut cx, false);
        popup.close(&mut cx);

        cx.open_system_savefile_dialog();
        cx.open_system_openfile_dialog();
        cx.open_save_file_dialog(FileDialog::new());
        cx.open_system_savefolder_dialog();
        cx.open_system_openfolder_dialog();
        cx.open_select_folder_dialog(FileDialog::new());
        let limits = cx.virtual_file_limits();
        cx.set_virtual_file_limits(1, 2);
        assert_eq!(cx.virtual_file_limits(), limits, "denied picker limits changed host state");
        let print = cx.print_pdf(PrintJob { pdf: Default::default(), title: "document".into() });
        assert_ne!(print.0, 0, "denied print still returns its request ID");

        for source in [VideoSource::InMemory(Rc::default()), VideoSource::Network("https://example.invalid/".into()),
            VideoSource::Filesystem("clip".into()), VideoSource::Camera(Default::default(), Default::default())]
        {
            prepare_media(&mut cx, &source);
        }
        assert!(cx.pending_camera_playbacks.is_empty(), "denied camera was scheduled");
        assert_eq!(cx.check_permission(Permission::Location), 0, "denied permission check consumed an ID");
        assert_eq!(cx.permissions_request_id, 0, "denied device requests advanced the counter");
        cx.stop_location_updates();
        assert!(cx.platform_ops.is_empty(), "denied sinks queued {:?}", cx.platform_ops);
        cx.script_data.std.set_grants(HostGrants::CLIPBOARD);
        assert_eq!(cx.read_clipboard(), 1, "denied clipboard reads consumed an ID");
    }

    #[test]
    fn media_playback_requires_both_device_io_and_source_grant() {
        use crate::{playback_session::MediaPlaybackSessionId, video_session::VideoFrameSessionId};
        let mut cx = context(HostGrants::NONE);
        let device = HostGrants::DEVICE_IO;
        let net = HostGrants::NETWORK;
        let local = HostGrants::LOCAL_RESOURCES;
        for grants in [device, device.union(net), device.union(local), net, local] {
            cx.script_data.std.set_grants(grants);
            for (source, needed) in [
                (VideoSource::InMemory(Rc::default()), device),
                (VideoSource::Network("https://example.invalid/clip".into()), device.union(net)),
                (VideoSource::Filesystem("clip".into()), device.union(local)),
                (VideoSource::PlaybackSession(MediaPlaybackSessionId(1)), device),
                (VideoSource::Session(VideoFrameSessionId(1)), device),
            ] {
                prepare_media(&mut cx, &source);
                if grants.contains(needed) {
                    let texture = cx.null_texture().texture_id();
                    assert_eq!(cx.platform_ops.pop_front(), Some(CxOsOp::PrepareVideoPlayback(
                        LiveId(1), source.clone(), CameraPreviewMode::Auto, 0, texture, false, false,
                    )), "video source {source:?} under {grants:?}");
                    assert_eq!(cx.platform_ops.pop_front(), Some(CxOsOp::PrepareAudioPlayback(
                        LiveId(2), source.clone(), false, false,
                    )), "audio source {source:?} under {grants:?}");
                }
                assert!(cx.platform_ops.is_empty(), "unexpected ops for {source:?} under {grants:?}: {:?}", cx.platform_ops);
            }
        }
    }
}

#[cfg(test)]
mod host_io_tests {
    use super::*;

    /// A read asked right after a copy goes out after it, so it answers with the copied text
    /// (the read used to go straight to the platform, ahead of the turn's copy).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_clipboard_read_goes_out_after_the_copy_before_it() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.copy_to_clipboard("copied");
        let request = cx.read_clipboard();
        let ops: Vec<&CxOsOp> = cx.platform_ops.iter().filter(|op| matches!(op, CxOsOp::CopyToClipboard(_) | CxOsOp::ReadClipboard(_))).collect();
        assert!(matches!(ops.as_slice(), [CxOsOp::CopyToClipboard(w), CxOsOp::ReadClipboard(r)] if w.text == "copied" && *r == request), "{:?}", ops.iter().map(|op| op.name()).collect::<Vec<_>>());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[derive(Default)]
    struct ClipboardField {
        text: String,
        paste_request: u64,
        replies: Vec<crate::clipboard_read::ClipboardEvent>,
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn clipboard_field(text: &str) -> Cx {
        let mut cx = Cx::new(Box::new(|cx, event| match event {
            Event::TextCopy(e) => e.answer(ClipboardWrite::text(cx.global::<ClipboardField>().text.clone())),
            Event::TextCut(e) => e.answer(ClipboardWrite::text(std::mem::take(&mut cx.global::<ClipboardField>().text))),
            Event::KeyDown(e) if e.modifiers.logo && e.key_code == crate::event::KeyCode::KeyV => {
                let request = cx.read_clipboard();
                cx.global::<ClipboardField>().paste_request = request;
            }
            Event::Clipboard(reply) => {
                let field = cx.global::<ClipboardField>();
                if field.paste_request == reply.request {
                    if let Some(text) = &reply.content.text {
                        field.text.push_str(text);
                    }
                }
                field.replies.push(reply.clone());
            }
            _ => {}
        }));
        cx.global::<ClipboardField>().text = text.into();
        cx
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn clipboard_key(cx: &mut Cx, key: crate::event::KeyCode) {
        cx.hal_intake(0, makepad_hal::HalEvent::KeyDown {
            window: makepad_hal::Id::default(), key: key.to_index(), repeat: false, mods: makepad_hal::input::MOD_LOGO,
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn hal_has_clipboard_write(cx: &Cx) -> bool {
        let writer = &cx.hal.frames.w;
        writer.cmds().iter().any(|cmd| matches!(cmd.decode(writer.arena()), Some(makepad_hal::HalCmd::ClipSet { .. })))
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn remote_hal_refusal_names_the_injected_window() {
        use makepad_hal::{input, HalCmd, HalEvent, Id};
        let mut cx = Cx::new(Box::new(|cx, event| {
            if matches!(event, Event::TextInput(_) | Event::KeyDown(_)) { cx.refuse_injected_input("declined"); }
        }));
        let first = Id::new(0, 2);
        let other = Id::new(1, 4);
        cx.hal_intake(0, HalEvent::KeyDown {
            window: other, key: crate::event::KeyCode::ReturnKey.to_index(), repeat: false, mods: input::MOD_INJECTED,
        });
        for flags in [0, input::MOD_INJECTED] {
            cx.hal_intake(0, HalEvent::Text { window: first, kind: input::text::TYPED, text: b"x", flags });
        }
        let writer = &cx.hal.frames.w;
        let refusals: Vec<_> = writer.cmds().iter().filter_map(|cmd| match cmd.decode(writer.arena())? {
            HalCmd::InputRefused { window, reason } => Some((window, reason)),
            _ => None,
        }).collect();
        assert_eq!(refusals, [(other, "declined".as_bytes()), (first, "declined".as_bytes())]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn hosted_hal_flagged_copy_keeps_the_selection_in_the_injected_clipboard() {
        use makepad_hal::{input, HalEvent, Id};
        let mut cx = clipboard_field("x");
        cx.hal_intake(0, HalEvent::KeyDown {
            window: Id::default(), key: crate::event::KeyCode::KeyC.to_index(), repeat: false,
            mods: input::MOD_CONTROL | input::MOD_INJECTED,
        });
        assert!(!hal_has_clipboard_write(&cx), "a flagged Ctrl+C wrote to the HAL clipboard");
        assert_eq!(cx.injected_clipboards.len(), 1);
        assert_eq!(cx.injected_clipboards.values().next().unwrap().text, "x");
        assert_eq!(cx.injected_by(), None, "the input scope must end with the key");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn hosted_clipboard_chords_keep_injected_and_local_replies_separate() {
        use crate::studio::{KeyCode, KeyEvent, KeyModifiers, StudioToApp};
        use crate::web_socket::TEST_CLIPBOARD_MESSAGES;
        let mut cx = clipboard_field("x");
        let window = crate::window::CxWindowPool::id_zero();
        let dispatch = |cx: &mut Cx, msgs: Vec<StudioToApp>| {
            for msg in msgs {
                cx.dispatch_studio_msg(msg, window, dvec2(0.0, 0.0));
            }
        };
        let open = || StudioToApp::InputOrigin { by: Some("watcher".into()) };
        let close = || StudioToApp::InputOrigin { by: None };
        TEST_CLIPBOARD_MESSAGES.with(|messages| messages.replace(Some(Vec::new())));
        dispatch(&mut cx, vec![open(), StudioToApp::TextCopy, close()]);
        TEST_CLIPBOARD_MESSAGES.with_borrow(|sent| assert!(sent.as_ref().unwrap().is_empty(),
            "the injected selection was sent to the host"));
        dispatch(&mut cx, vec![open(), StudioToApp::KeyDown(KeyEvent {
            key_code: KeyCode::KeyV, modifiers: KeyModifiers { logo: true, ..Default::default() }, ..Default::default()
        }), close()]);
        cx.call_next_frame_event(0.0);
        let replies = &cx.global::<ClipboardField>().replies;
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].content.text.as_deref(), Some("x"), "the watcher must get its own copy");
        cx.global::<ClipboardField>().text = "local".into();
        dispatch(&mut cx, vec![StudioToApp::TextCopy]);
        assert_eq!(TEST_CLIPBOARD_MESSAGES.with(|sent| sent.take()).unwrap(), ["local"]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn injected_copy_leaves_the_system_clipboard_for_a_local_paste() {
        use crate::{event::KeyCode, remote::remote_input_scope_by};
        let mut cx = clipboard_field("selection");
        {
            let _sender = remote_input_scope_by(&cx, "first");
            clipboard_key(&mut cx, KeyCode::KeyC);
        }
        assert!(!hal_has_clipboard_write(&cx), "injected copy queued a system clipboard write in the HAL");
        assert!(!cx.platform_ops.iter().any(|op| matches!(op, CxOsOp::CopyToClipboard(_))),
            "injected copy queued a platform clipboard write");

        clipboard_key(&mut cx, KeyCode::KeyV);
        let request = cx.global::<ClipboardField>().paste_request;
        assert!(cx.platform_ops.contains(&CxOsOp::ReadClipboard(request)), "local paste must read the system clipboard");
        let data = makepad_hal::clipboard::ClipboardData { text: "local".into(), ..Default::default() };
        cx.hal_intake(0, makepad_hal::HalEvent::Clipboard { req: request, supported: true, content: &data.pack() });
        assert_eq!(cx.global::<ClipboardField>().text, "selectionlocal");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn injected_paste_after_local_copy_reads_an_empty_sender_clipboard() {
        let mut cx = clipboard_field("");
        cx.copy_to_clipboard("local");
        assert!(cx.platform_ops.contains(&CxOsOp::CopyToClipboard(ClipboardWrite::text("local"))));
        {
            let _sender = crate::remote::remote_input_scope_by(&cx, "first");
            clipboard_key(&mut cx, crate::event::KeyCode::KeyV);
        }
        assert!(!cx.platform_ops.iter().any(|op| matches!(op, CxOsOp::ReadClipboard(_))),
            "injected paste queued a system clipboard read");
        assert!(cx.global::<ClipboardField>().replies.is_empty(), "paste answered before the next frame");
        cx.call_next_frame_event(0.0);
        let field = cx.global::<ClipboardField>();
        assert_eq!(field.replies.len(), 1, "empty clipboard must still answer the request");
        let reply = &field.replies[0];
        assert_ne!(field.paste_request, 0);
        assert_eq!(reply.request, field.paste_request);
        let content = &reply.content;
        assert!(content.supported && content.text.is_none() && content.html.is_none() && content.markdown.is_none()
            && content.image.is_none() && content.files.is_empty(), "new sender must receive an empty clipboard");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn injected_clipboard_reads_only_return_their_senders_copy() {
        use crate::remote::remote_input_scope_by;
        let mut cx = clipboard_field("");
        let first = {
            let _sender = remote_input_scope_by(&cx, "first");
            cx.copy_to_clipboard_flavours(ClipboardWrite {
                text: "one".into(), html: Some("<b>one</b>".into()), markdown: Some("**one**".into()),
            });
            {
                let _second = remote_input_scope_by(&cx, "second");
                cx.copy_to_clipboard("two");
            }
            cx.read_clipboard()
        };
        let second = {
            let _sender = remote_input_scope_by(&cx, "second");
            let request = cx.read_clipboard();
            cx.copy_to_clipboard("three");
            request
        };
        cx.call_next_frame_event(0.0);
        let replies = &cx.global::<ClipboardField>().replies;
        assert_eq!(replies.len(), 2, "both senders must receive their own clipboard reply");
        assert_ne!(first, second);
        assert_eq!((replies[0].request, replies[1].request), (first, second));
        let one = &replies[0].content;
        assert_eq!((one.text.as_deref(), one.html.as_deref(), one.markdown.as_deref()),
            (Some("one"), Some("<b>one</b>"), Some("**one**")));
        let two = &replies[1].content;
        assert_eq!((two.text.as_deref(), two.html.as_deref(), two.markdown.as_deref()), (Some("two"), None, None));
        assert!(!cx.platform_ops.iter().any(|op| matches!(op, CxOsOp::CopyToClipboard(_) | CxOsOp::ReadClipboard(_))),
            "a sender's clipboard request reached the system clipboard queue");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn injected_cut_returns_its_text_on_the_same_senders_clipboard_paste() {
        use crate::{event::KeyCode, remote::remote_input_scope_by};
        let mut cx = clipboard_field("cut text");
        {
            let _sender = remote_input_scope_by(&cx, "first");
            clipboard_key(&mut cx, KeyCode::KeyX);
        }
        assert!(cx.global::<ClipboardField>().text.is_empty(), "cut must remove the selected text");
        {
            let _sender = remote_input_scope_by(&cx, "first");
            clipboard_key(&mut cx, KeyCode::KeyV);
        }
        cx.call_next_frame_event(0.0);
        assert_eq!(cx.global::<ClipboardField>().text, "cut text", "paste must restore this sender's cut text");
        assert!(!hal_has_clipboard_write(&cx), "injected cut wrote to the system clipboard");
    }

    #[test]
    fn host_io_native_widget_paths_do_not_enqueue_external_operations() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.script_data.std.set_grants(HostGrants::NONE);
        let before = cx.platform_ops.len();
        cx.copy_to_clipboard("private");
        cx.set_primary_selection("private");
        cx.open_system_savefile_dialog();
        cx.open_system_openfile_dialog();
        cx.open_system_openfolder_dialog();
        cx.open_system_savefolder_dialog();
        let layer = cx.native_layer_new(crate::native_layer::NativeContent::Web {
            url: "https://example.invalid/private".to_string(),
        });
        cx.native_layer(layer.id()).navigate("https://example.invalid/private", false);
        cx.prepare_audio_playback(LiveId::unique(), VideoSource::Network("https://example.invalid/private".into()), false, false);
        cx.prepare_audio_playback(LiveId::unique(), VideoSource::Filesystem("/etc/passwd".into()), false, false);
        assert_eq!(cx.platform_ops.len(), before);
    }
}

#[cfg(test)]
mod readback_routing_tests {
    use super::*;
    use crate::draw_pass::{DrawPass, DrawPassClearColor};
    use crate::texture::{ReadbackError, ReadbackRequest, TextureFormat, TextureSize, TEXTURE_READBACK_MAX_BYTES, TEXTURE_READBACK_MAX_REQUESTS};

    /// A render target with a pass that has yet to paint it, so a
    /// readback stays pending without submitting a GPU copy.
    fn pending_target(cx: &mut Cx, (width, height): (usize, usize)) -> (Texture, DrawPass) {
        let texture = Texture::new_with_format(
            cx,
            TextureFormat::RenderBGRAu8 {
                size: TextureSize::Fixed { width, height },
                initial: true,
            },
        );
        let pass = DrawPass::new(cx);
        pass.add_color_texture(cx, &texture, DrawPassClearColor::ClearWith(crate::makepad_math::vec4(0.0, 0.0, 0.0, 1.0)));
        pass.set_size(cx, dvec2(width as f64, height as f64));
        cx.passes[pass.draw_pass_id()].dpi_factor = Some(1.0);
        cx.passes[pass.draw_pass_id()].paint_dirty = true;
        (texture, pass)
    }

    #[test]
    fn readbacks_go_to_the_requester_holding_the_ticket() {
        // Two consumers in one process: each takes only its own tickets,
        // once; the take-all API still drains whatever is left.
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let targets: Vec<_> = (0..3).map(|_| pending_target(&mut cx, (8, 8))).collect();
        let tickets: Vec<_> = targets
            .iter()
            .map(|(texture, _)| texture.read_back(&mut cx, ReadbackRequest::default()).unwrap())
            .collect();
        assert!(cx.try_take_texture_readbacks_for(&tickets).is_empty(), "still pending");
        // Cancellation finishes a ticket without a GPU: its result is final.
        for ticket in &tickets {
            assert!(cx.cancel_texture_readback(*ticket));
        }
        let first = cx.try_take_texture_readbacks_for(&tickets[..1]);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].ticket, tickets[0]);
        assert!(matches!(first[0].data, Err(ReadbackError::Cancelled)));
        assert!(cx.try_take_texture_readbacks_for(&tickets[..1]).is_empty(), "taken once");
        let second = cx.try_take_texture_readbacks_for(&tickets[1..2]);
        assert_eq!(second.iter().map(|r| r.ticket).collect::<Vec<_>>(), vec![tickets[1]]);
        assert!(cx.try_take_texture_readbacks_for(&[]).is_empty());
        let rest = cx.try_take_texture_readbacks();
        assert_eq!(rest.iter().map(|r| r.ticket).collect::<Vec<_>>(), vec![tickets[2]]);
        assert_eq!(cx.texture_readback_usage().reserved_bytes, 0);

        let small_targets: Vec<_> = (0..3).map(|_| pending_target(&mut cx, (8, 8))).collect();
        let small_tickets: Vec<_> = small_targets
            .iter()
            .map(|(texture, _)| texture.read_back(&mut cx, ReadbackRequest::default()).expect("small requests receive tickets"))
            .collect();
        let small_usage = cx.texture_readback_usage();
        assert!(small_usage.reserved_bytes > 0, "the three small requests reserve bytes immediately");
        assert_eq!(small_usage.waiting, 0, "small requests that fit do not wait for room");

        let (big_target, _big_pass) = pending_target(&mut cx, (4096, 2100));
        let big_reservation = 4096 * 2100 * 4;
        assert!(big_reservation > TEXTURE_READBACK_MAX_BYTES, "the big request exceeds the byte bound");
        let big_ticket = big_target.read_back(&mut cx, ReadbackRequest::default()).expect("an oversized request receives a waiting ticket");
        assert_eq!(cx.texture_readback_usage().waiting, 1, "the oversized request waits for existing reservations");
        assert_eq!(cx.texture_readback_usage().reserved_bytes, small_usage.reserved_bytes, "the waiting oversized request is uncharged");

        let (later_target, _later_pass) = pending_target(&mut cx, (8, 8));
        let later_ticket = later_target.read_back(&mut cx, ReadbackRequest::default()).expect("a later small request receives a waiting ticket");
        assert_eq!(cx.texture_readback_usage().waiting, 2, "the later small request waits behind the oversized request");
        assert_eq!(cx.texture_readback_usage().reserved_bytes, small_usage.reserved_bytes, "the later small request cannot overtake the oversized request");

        for ticket in &small_tickets {
            assert!(cx.cancel_texture_readback(*ticket), "each admitted small request can be cancelled");
        }
        let small_results = cx.try_take_texture_readbacks_for(&small_tickets);
        assert_eq!(small_results.len(), 3, "taking the three small requests returns all their charges");
        assert!(small_results.iter().all(|result| matches!(result.data, Err(ReadbackError::Cancelled))), "cancelled small requests finish with Cancelled");
        assert_eq!(cx.texture_readback_usage().reserved_bytes, big_reservation, "the oversized head is admitted alone when the small charges return");
        assert_eq!(cx.texture_readback_usage().waiting, 1, "the later small request still waits while the oversized request holds its charge");

        assert!(cx.cancel_texture_readback(big_ticket), "the admitted oversized request can be cancelled");
        let big_results = cx.try_take_texture_readbacks_for(&[big_ticket]);
        assert_eq!(big_results.len(), 1, "taking the oversized request returns its charge");
        assert!(matches!(big_results[0].data, Err(ReadbackError::Cancelled)), "the cancelled oversized request finishes with Cancelled");
        assert_eq!(cx.texture_readback_usage().waiting, 0, "the later small request is admitted after the oversized charge returns");
        assert_eq!(cx.texture_readback_usage().reserved_bytes, small_usage.reserved_bytes / 3, "only the later small request holds a reservation");

        assert!(cx.cancel_texture_readback(later_ticket), "the later admitted small request can be cancelled");
        let later_results = cx.try_take_texture_readbacks_for(&[later_ticket]);
        assert_eq!(later_results.len(), 1, "taking the later small request returns its charge");
        assert!(matches!(later_results[0].data, Err(ReadbackError::Cancelled)), "the cancelled later request finishes with Cancelled");
        assert_eq!(cx.texture_readback_usage().reserved_bytes, 0, "taking all results returns every admitted reservation");

        let (first_target, _first_pass) = pending_target(&mut cx, (2048, 2048));
        let (second_target, _second_pass) = pending_target(&mut cx, (2048, 1536));
        let first_ticket = first_target.read_back(&mut cx, ReadbackRequest::default()).expect("the 16 MiB request receives a ticket");
        let second_ticket = second_target.read_back(&mut cx, ReadbackRequest::default()).expect("the 12 MiB request receives a ticket");
        let near_full = cx.texture_readback_usage();
        assert_eq!(near_full.reserved_bytes, 28 * 1024 * 1024, "the first two requests reserve 28 MiB");
        assert_eq!(near_full.waiting, 0, "both requests fit and are admitted immediately");

        let (medium_target, _medium_pass) = pending_target(&mut cx, (2048, 1024));
        let medium_ticket = medium_target.read_back(&mut cx, ReadbackRequest::default()).expect("a within-bound request that cannot fit receives a ticket");
        assert_eq!(cx.texture_readback_usage().waiting, 1, "the 8 MiB request waits for room");
        assert_eq!(cx.texture_readback_usage().reserved_bytes, near_full.reserved_bytes, "the waiting within-bound request is uncharged");

        let (small_target, _small_pass) = pending_target(&mut cx, (8, 8));
        let small_reservation = 4096 * 8;
        assert!(small_reservation <= TEXTURE_READBACK_MAX_BYTES - near_full.reserved_bytes, "the later small request would fit the remaining room");
        let small_ticket = small_target.read_back(&mut cx, ReadbackRequest::default()).expect("the later small request receives a waiting ticket");
        assert_eq!(cx.texture_readback_usage().waiting, 2, "the small request waits behind the within-bound head");
        assert_eq!(cx.texture_readback_usage().reserved_bytes, near_full.reserved_bytes, "the small request cannot overtake the within-bound head");

        assert!(cx.cancel_texture_readback(first_ticket), "the 16 MiB request can be cancelled");
        let first_results = cx.try_take_texture_readbacks_for(&[first_ticket]);
        assert_eq!(first_results.len(), 1, "taking the 16 MiB request returns its reservation");
        assert!(matches!(first_results[0].data, Err(ReadbackError::Cancelled)), "the cancelled 16 MiB request finishes with Cancelled");
        assert_eq!(cx.texture_readback_usage().waiting, 0, "the medium head and then the small request are admitted when room frees");
        assert_eq!(cx.texture_readback_usage().reserved_bytes, 20 * 1024 * 1024 + small_reservation, "the 12 MiB, 8 MiB and small requests hold the remaining reservations");

        let remaining = [second_ticket, medium_ticket, small_ticket];
        for ticket in remaining {
            assert!(cx.cancel_texture_readback(ticket), "each remaining admitted request can be cancelled");
        }
        let remaining_results = cx.try_take_texture_readbacks_for(&remaining);
        assert_eq!(remaining_results.len(), remaining.len(), "all remaining admitted requests return their results");
        assert!(remaining_results.iter().all(|result| matches!(result.data, Err(ReadbackError::Cancelled))), "all remaining cancelled requests finish with Cancelled");
        assert_eq!(cx.texture_readback_usage().reserved_bytes, 0, "taking the remaining results returns every reservation");

        let limit_targets: Vec<_> = (0..TEXTURE_READBACK_MAX_REQUESTS).map(|_| pending_target(&mut cx, (8, 8))).collect();
        let mut limit_tickets: Vec<_> = limit_targets.iter()
            .map(|(texture, _)| texture.read_back(&mut cx, ReadbackRequest::default()).expect("every request below the ticket limit receives a ticket"))
            .collect();
        assert_eq!(cx.texture_readback_usage().requests, TEXTURE_READBACK_MAX_REQUESTS, "all outstanding tickets count toward the request limit");
        let (extra_target, _extra_pass) = pending_target(&mut cx, (8, 8));
        assert_eq!(extra_target.read_back(&mut cx, ReadbackRequest::default()), Err(ReadbackError::Backpressure), "the request limit returns Backpressure without a ticket");
        assert_eq!(cx.texture_readback_usage().requests, TEXTURE_READBACK_MAX_REQUESTS, "a rejected request adds no outstanding ticket");
        let taken_ticket = limit_tickets.remove(0);
        assert!(cx.cancel_texture_readback(taken_ticket), "an outstanding ticket at the limit can be cancelled");
        let taken_results = cx.try_take_texture_readbacks_for(&[taken_ticket]);
        assert_eq!(taken_results.len(), 1, "taking a cancelled ticket frees a request slot");
        assert!(matches!(taken_results[0].data, Err(ReadbackError::Cancelled)), "the ticket taken to free a slot finishes with Cancelled");
        let retry_ticket = extra_target.read_back(&mut cx, ReadbackRequest::default()).expect("a request receives a ticket after an outstanding result is taken");
        limit_tickets.push(retry_ticket);
        for ticket in &limit_tickets {
            assert!(cx.cancel_texture_readback(*ticket), "each ticket remaining after the retry can be cancelled");
        }
        let limit_results = cx.try_take_texture_readbacks_for(&limit_tickets);
        assert_eq!(limit_results.len(), limit_tickets.len(), "every ticket remaining after the retry returns a result");
        assert!(limit_results.iter().all(|result| matches!(result.data, Err(ReadbackError::Cancelled))), "all tickets remaining after the retry finish with Cancelled");
        assert_eq!(cx.texture_readback_usage().requests, 0, "taking all request-limit results leaves no outstanding tickets");
        assert_eq!(cx.texture_readback_usage().reserved_bytes, 0, "taking all request-limit results returns every reservation");
        assert_eq!(cx.texture_readback_usage().waiting, 0, "taking all request-limit results leaves no waiting tickets");
    }
}

#[cfg(test)]
mod async_load_tests {
    use super::*;

    #[test]
    fn pending_async_loads_sum_registered_probes_by_kind() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        assert!(cx.pending_async_loads().is_empty());
        cx.register_async_load_probe("image", |_| 2);
        cx.register_async_load_probe("glyph", |_| 0);
        assert_eq!(cx.pending_async_loads(), vec![("image", 2)]);
        // registering a kind again replaces its probe
        cx.register_async_load_probe("image", |_| 0);
        cx.register_async_load_probe("glyph", |_| 5);
        assert_eq!(cx.pending_async_loads(), vec![("glyph", 5)]);
    }

    #[test]
    fn frame_requests_count_next_frames_and_redraws_outside_a_draw() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let start = cx.frame_requests();
        cx.new_next_frame();
        cx.redraw_all();
        assert_eq!(cx.frame_requests(), start + 2);
        // a redraw asked inside a draw is spent by that draw: no request
        let list = crate::draw_list::DrawList::new(&mut cx);
        cx.in_draw_event = true;
        cx.redraw_list(list.id());
        cx.in_draw_event = false;
        assert_eq!(cx.frame_requests(), start + 2);
    }
}
