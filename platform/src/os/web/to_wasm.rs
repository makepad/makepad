use {
    crate::{
        area::Area,
        cx::{OsType, WebParams, XrCapabilities},
        //midi::{MidiData},
        event::{
            KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseDownEvent, MouseMoveEvent,
            MouseUpEvent, SafeAreaInsets, ScrollEvent, TextInputEvent, TouchPoint, TouchState,
            TouchUpdateEvent, WindowGeom,
        },
        makepad_live_id::*,
        makepad_math::{dvec2, Vec2d},
        makepad_wasm_bridge::*,
        window::CxWindowPool,
    },
    std::cell::Cell,
};

#[derive(ToWasm)]
pub struct WGpuInfo {
    pub min_uniform_vectors: u32,
    pub float_color_targets: bool,
    pub max_texture_size: u32,
    pub uniform_buffer_offset_alignment: u32,
    pub max_uniform_block_size: u32,
    pub vendor: String,
    pub renderer: String,
}

#[derive(ToWasm)]
pub struct WBrowserInfo {
    pub protocol: String,
    pub hostname: String,
    pub host: String,
    pub pathname: String,
    pub search: String,
    pub hash: String,
    pub has_thread_support: bool,
    pub is_phone: bool,
    /// A touch-first browser: the in-app soft keyboard is the only one (`WebParams`).
    pub use_renderstack_keyboard: bool,
}

impl Into<OsType> for WBrowserInfo {
    fn into(self) -> OsType {
        OsType::Web(WebParams {
            protocol: self.protocol,
            hostname: self.hostname,
            host: self.host,
            pathname: self.pathname,
            search: self.search,
            hash: self.hash,
            is_phone: self.is_phone,
            use_renderstack_keyboard: self.use_renderstack_keyboard,
        })
    }
}

#[derive(ToWasm)]
pub struct WWindowInfo {
    pub is_fullscreen: bool,
    pub can_fullscreen: bool,
    pub xr_is_presenting: bool,
    pub vr_supported: bool,
    pub ar_supported: bool,
    pub dpi_factor: f64,
    pub inner_width: f64,
    pub inner_height: f64,
    /// The page's `env(safe-area-inset-*)` in CSS pixels (a notch, a home indicator).
    pub safe_top: f64,
    pub safe_right: f64,
    pub safe_bottom: f64,
    pub safe_left: f64,
}

impl Into<WindowGeom> for WWindowInfo {
    fn into(self) -> WindowGeom {
        WindowGeom {
            is_fullscreen: self.is_fullscreen,
            is_topmost: false,
            inner_size: Vec2d {
                x: self.inner_width,
                y: self.inner_height,
            },
            dpi_factor: self.dpi_factor,
            outer_size: Vec2d { x: 0., y: 0. },
            position: Vec2d { x: 0., y: 0. },
            xr_is_presenting: self.xr_is_presenting,
            can_fullscreen: self.can_fullscreen,
            safe_area_insets: SafeAreaInsets {
                top: self.safe_top,
                right: self.safe_right,
                bottom: self.safe_bottom,
                left: self.safe_left,
            },
            ..Default::default()
        }
    }
}

#[derive(ToWasm)]
pub struct WXrCapabilities {
    pub vr_supported: bool,
    pub ar_supported: bool,
}

impl Into<XrCapabilities> for WXrCapabilities {
    fn into(self) -> XrCapabilities {
        XrCapabilities {
            vr_supported: self.vr_supported,
            ar_supported: self.ar_supported,
        }
    }
}

#[derive(ToWasm)]
pub struct ToWasmInit {
    pub a11y_enabled: bool,
    pub gpu_info: WGpuInfo,
    pub cpu_cores: u32,
    pub wasm_memory_max_pages: u32,
    pub xr_capabilities: WXrCapabilities,
    pub browser_info: WBrowserInfo,
    pub window_info: WWindowInfo,
}

#[derive(ToWasm)]
pub struct ToWasmA11yState {
    pub enabled: bool,
}

#[derive(ToWasm)]
pub struct ToWasmA11yAction {
    pub window: u32,
    pub bytes: WasmDataU8,
}

/// Bytes the page that hosts this app sent it on `channel` (its `hostBridge`):
/// `Event::WebHostBytes`.
#[derive(ToWasm)]
pub struct ToWasmHostBytes {
    pub channel: u32,
    pub bytes: WasmDataU8,
}

/// A resource file the page ships in hand (a peer-shipped app's fonts and icons),
/// under its dependency path (`makepad_widgets/resources/IBMPlexSans-Text.ttf`):
/// `Cx::provide_dependency`, so loading it never fetches.
#[derive(ToWasm)]
pub struct ToWasmProvideDependency {
    pub path: String,
    pub bytes: WasmDataU8,
}

/// `offline_only`: a resource the page did not provide fails at once instead of
/// being fetched (a peer sandbox with `connect-src 'none'`).
#[derive(ToWasm)]
pub struct ToWasmPeerResourceMode {
    pub offline_only: bool,
}

#[derive(ToWasm)]
pub struct ToWasmResizeWindow {
    pub window_info: WWindowInfo,
}

#[derive(ToWasm)]
pub struct ToWasmAnimationFrame {
    pub time: f64,
    /// Whether this frame was asked for during the last one, so it comes a display frame after it.
    pub in_a_row: bool,
}

#[derive(ToWasm)]
pub struct ToWasmTimerFired {
    pub timer_id: usize,
}

#[derive(ToWasm)]
pub struct ToWasmLocationUpdate {
    pub lon: f64,
    pub lat: f64,
    pub accuracy_m: f64,
    pub altitude_m: Option<f64>,
    pub speed_mps: Option<f64>,
    pub heading_deg: Option<f64>,
    pub time: f64,
}

#[derive(ToWasm)]
pub struct ToWasmLocationError {
    /// GeolocationPositionError code: 1 = permission denied,
    /// 2 = position unavailable, 3 = timeout, 0 = no geolocation API.
    pub code: u32,
    pub message: String,
}

#[derive(ToWasm)]
pub struct ToWasmSignal {
    pub flags: u32,
}

#[derive(ToWasm)]
pub struct ToWasmAppLifecycle {
    pub state: u32,
}

#[derive(ToWasm)]
pub struct ToWasmPaintDirty {}

#[derive(ToWasm)]
pub struct ToWasmRedrawAll {}

/// The browser restored a lost WebGL context: every object of the old one
/// (programs, buffers, VAOs, textures, framebuffers) is gone and the page's
/// tables of them are empty. The app rebuilds them from their CPU-side
/// descriptions (`Cx::webgl_forget_gpu_resources`) and repaints.
#[derive(ToWasm)]
pub struct ToWasmGpuReset {}

/// `count` WebGL programs are done since the last report: linked (and,
/// with first draws spread, drawn for the first time) or failed. Pairs
/// with the compiles queued through `FromWasmCompileWebGLShader` so
/// `Cx::draw_shaders_pending` can say whether draws are still being
/// dropped. `waited`: how many of them had waited for their first draw
/// (`ToWasmWebGLShadersLinked`).
#[derive(ToWasm)]
pub struct ToWasmWebGLShadersDone {
    pub count: usize,
    pub waited: usize,
}

/// `count` WebGL programs linked and now wait for their first draw (first
/// draws spread, `Cx::spread_first_draws`).
#[derive(ToWasm)]
pub struct ToWasmWebGLShadersLinked {
    pub count: usize,
}

#[derive(ToWasm)]
pub struct ToWasmLiveFileChange {
    pub file_name: String,
    pub content: String,
}

#[derive(ToWasm)]
pub struct ToWasmLocationChange {
    pub pathname: String,
    pub search: String,
    pub hash: String,
}

#[derive(ToWasm)]
pub struct WVirtualFile {
    pub name: String,
    pub mime: String,
    pub bytes: WasmDataU8,
}

#[derive(ToWasm)]
pub struct ToWasmFileDrag {
    pub x: f64,
    pub y: f64,
    pub modifiers: u32,
    pub file_count: u32,
    pub left: bool,
}

#[derive(ToWasm)]
pub struct ToWasmFileDrop {
    pub x: f64,
    pub y: f64,
    pub modifiers: u32,
    pub files: Vec<WVirtualFile>,
}

#[derive(ToWasm)]
pub struct ToWasmFileDropError {
    pub error: String,
}

#[derive(ToWasm)]
pub struct ToWasmFileDialogResult {
    pub id_lo: u32,
    pub id_hi: u32,
    pub cancelled: bool,
    pub error: String,
    pub files: Vec<WVirtualFile>,
}

// Touch API

#[derive(ToWasm, Clone, Debug)]
pub struct WTouchPoint {
    pub time: f64,
    pub state: u32, // 0 stable, 1 start, 2 move, 3 end, 4 cancel
    pub x: f64,
    pub y: f64,
    pub radius_x: f64,
    pub radius_y: f64,
    pub rotation_angle: f64,
    pub force: f64,
    pub uid: u32,
}

impl From<WTouchPoint> for TouchPoint {
    fn from(v: WTouchPoint) -> Self {
        Self {
            abs: dvec2(v.x, v.y),
            state: match v.state {
                0 => TouchState::Stable,
                1 => TouchState::Start,
                2 => TouchState::Move,
                4 => TouchState::Cancel,
                _ => TouchState::Stop,
            },
            time: v.time,
            uid: v.uid as u64,
            force: v.force,
            radius: dvec2(v.radius_x, v.radius_y),
            rotation_angle: v.rotation_angle,
            sweep_lock: Cell::new(Area::Empty),
            handled: Cell::new(Area::Empty),
        }
    }
}

#[derive(ToWasm, Debug)]
pub struct ToWasmTouchUpdate {
    pub modifiers: u32,
    pub time: f64,
    pub touches: Vec<WTouchPoint>,
}

impl From<ToWasmTouchUpdate> for TouchUpdateEvent {
    fn from(v: ToWasmTouchUpdate) -> Self {
        Self {
            time: v.time,
            window_id: CxWindowPool::id_zero(),
            modifiers: unpack_key_modifier(v.modifiers),
            touches: v.touches.iter().map(|v| v.clone().into()).collect(),
        }
    }
}

fn unpack_key_modifier(modifiers: u32) -> KeyModifiers {
    KeyModifiers {
        shift: (modifiers & 1) != 0,
        control: (modifiers & 2) != 0,
        alt: (modifiers & 4) != 0,
        logo: (modifiers & 8) != 0,
    }
}

// Mouse API

#[derive(ToWasm)]
pub struct WMouse {
    pub x: f64,
    pub y: f64,
    pub modifiers: u32,
    pub button: u32,
    pub time: f64,
}

/// Convert a raw Web mouse button code to a Makepad `MouseButton`.
fn wmouse_to_mouse_button(button: u32) -> MouseButton {
    match button {
        0 => MouseButton::PRIMARY,
        1 => MouseButton::MIDDLE,
        2 => MouseButton::SECONDARY,
        n => MouseButton::from_raw_button(n as usize),
    }
}

#[derive(ToWasm)]
pub struct ToWasmMouseDown {
    pub mouse: WMouse,
}

impl From<ToWasmMouseDown> for MouseDownEvent {
    fn from(v: ToWasmMouseDown) -> Self {
        Self {
            abs: dvec2(v.mouse.x, v.mouse.y),
            button: wmouse_to_mouse_button(v.mouse.button),
            window_id: CxWindowPool::id_zero(),
            modifiers: unpack_key_modifier(v.mouse.modifiers),
            handled: Cell::new(Area::Empty),
            time: v.mouse.time,
        }
    }
}

#[derive(ToWasm)]
pub struct ToWasmMouseMove {
    pub was_out: bool,
    pub mouse: WMouse,
}

impl From<ToWasmMouseMove> for MouseMoveEvent {
    fn from(v: ToWasmMouseMove) -> Self {
        Self {
            lock_delta: Default::default(),
            abs: dvec2(v.mouse.x, v.mouse.y),
            window_id: CxWindowPool::id_zero(),
            modifiers: unpack_key_modifier(v.mouse.modifiers),
            handled: Cell::new(Area::Empty),
            time: v.mouse.time,
        }
    }
}

#[derive(ToWasm)]
pub struct ToWasmMouseUp {
    pub mouse: WMouse,
}

impl From<ToWasmMouseUp> for MouseUpEvent {
    fn from(v: ToWasmMouseUp) -> Self {
        Self {
            abs: dvec2(v.mouse.x, v.mouse.y),
            button: wmouse_to_mouse_button(v.mouse.button),
            window_id: CxWindowPool::id_zero(),
            modifiers: unpack_key_modifier(v.mouse.modifiers),
            time: v.mouse.time,
        }
    }
}

// scroll

#[derive(ToWasm)]
pub struct ToWasmScroll {
    pub x: f64,
    pub y: f64,
    pub modifiers: u32,
    pub is_touch: bool,
    pub scroll_x: f64,
    pub scroll_y: f64,
    pub time: f64,
}

impl From<ToWasmScroll> for ScrollEvent {
    fn from(v: ToWasmScroll) -> Self {
        Self {
            window_id: CxWindowPool::id_zero(),
            scroll: dvec2(v.scroll_x, v.scroll_y),
            abs: dvec2(v.x, v.y),
            modifiers: unpack_key_modifier(v.modifiers),
            handled_x: Cell::new(false),
            handled_y: Cell::new(false),
            is_mouse: true,
            time: v.time,
            phase: crate::event::ScrollPhase::None,
        }
    }
}

// Keyboard API

fn web_to_key_code(key_code: u32) -> KeyCode {
    match key_code {
        27 => KeyCode::Escape,
        192 => KeyCode::Backtick,
        48 => KeyCode::Key0,
        49 => KeyCode::Key1,
        50 => KeyCode::Key2,
        51 => KeyCode::Key3,
        52 => KeyCode::Key4,
        53 => KeyCode::Key5,
        54 => KeyCode::Key6,
        55 => KeyCode::Key7,
        56 => KeyCode::Key8,
        57 => KeyCode::Key9,
        173 => KeyCode::Minus,
        189 => KeyCode::Minus,
        61 => KeyCode::Equals,
        187 => KeyCode::Equals,

        8 => KeyCode::Backspace,
        9 => KeyCode::Tab,

        81 => KeyCode::KeyQ,
        87 => KeyCode::KeyW,
        69 => KeyCode::KeyE,
        82 => KeyCode::KeyR,
        84 => KeyCode::KeyT,
        89 => KeyCode::KeyY,
        85 => KeyCode::KeyU,
        73 => KeyCode::KeyI,
        79 => KeyCode::KeyO,
        80 => KeyCode::KeyP,
        219 => KeyCode::LBracket,
        221 => KeyCode::RBracket,
        13 => KeyCode::ReturnKey,

        65 => KeyCode::KeyA,
        83 => KeyCode::KeyS,
        68 => KeyCode::KeyD,
        70 => KeyCode::KeyF,
        71 => KeyCode::KeyG,
        72 => KeyCode::KeyH,
        74 => KeyCode::KeyJ,
        75 => KeyCode::KeyK,
        76 => KeyCode::KeyL,

        59 => KeyCode::Semicolon,
        186 => KeyCode::Semicolon,
        222 => KeyCode::Quote,
        220 => KeyCode::Backslash,

        90 => KeyCode::KeyZ,
        88 => KeyCode::KeyX,
        67 => KeyCode::KeyC,
        86 => KeyCode::KeyV,
        66 => KeyCode::KeyB,
        78 => KeyCode::KeyN,
        77 => KeyCode::KeyM,
        188 => KeyCode::Comma,
        190 => KeyCode::Period,
        191 => KeyCode::Slash,

        17 => KeyCode::Control,
        18 => KeyCode::Alt,
        16 => KeyCode::Shift,
        224 => KeyCode::Logo,
        91 => KeyCode::Logo,

        //RightControl,
        //RightShift,
        //RightAlt,
        93 => KeyCode::Logo,

        32 => KeyCode::Space,
        20 => KeyCode::Capslock,
        112 => KeyCode::F1,
        113 => KeyCode::F2,
        114 => KeyCode::F3,
        115 => KeyCode::F4,
        116 => KeyCode::F5,
        117 => KeyCode::F6,
        118 => KeyCode::F7,
        119 => KeyCode::F8,
        120 => KeyCode::F9,
        121 => KeyCode::F10,
        122 => KeyCode::F11,
        123 => KeyCode::F12,

        44 => KeyCode::PrintScreen,
        124 => KeyCode::PrintScreen,
        //Scrolllock,
        //Pause,
        45 => KeyCode::Insert,
        46 => KeyCode::Delete,
        36 => KeyCode::Home,
        35 => KeyCode::End,
        33 => KeyCode::PageUp,
        34 => KeyCode::PageDown,

        96 => KeyCode::Numpad0,
        97 => KeyCode::Numpad1,
        98 => KeyCode::Numpad2,
        99 => KeyCode::Numpad3,
        100 => KeyCode::Numpad4,
        101 => KeyCode::Numpad5,
        102 => KeyCode::Numpad6,
        103 => KeyCode::Numpad7,
        104 => KeyCode::Numpad8,
        105 => KeyCode::Numpad9,

        //NumpadEquals,
        109 => KeyCode::NumpadSubtract,
        107 => KeyCode::NumpadAdd,
        110 => KeyCode::NumpadDecimal,
        106 => KeyCode::NumpadMultiply,
        111 => KeyCode::NumpadDivide,
        12 => KeyCode::Numlock,
        //NumpadEnter,
        38 => KeyCode::ArrowUp,
        40 => KeyCode::ArrowDown,
        37 => KeyCode::ArrowLeft,
        39 => KeyCode::ArrowRight,
        _ => KeyCode::Unknown,
    }
}

#[derive(ToWasm, Clone)]
pub struct WKey {
    pub char_code: u32,
    pub key_code: u32,
    pub modifiers: u32,
    pub time: f64,
    pub is_repeat: bool,
}

impl Into<KeyEvent> for WKey {
    fn into(self) -> KeyEvent {
        KeyEvent {
            key_code: web_to_key_code(self.key_code),
            is_repeat: self.is_repeat,
            modifiers: unpack_key_modifier(self.modifiers),
            time: self.time,
        }
    }
}

#[derive(ToWasm)]
pub struct ToWasmKeyDown {
    pub key: WKey,
}

#[derive(ToWasm)]
pub struct ToWasmKeyUp {
    pub key: WKey,
}

#[derive(ToWasm)]
pub struct ToWasmTextInput {
    pub was_paste: bool,
    pub replace_last: bool,
    pub input: String,
}

impl Into<TextInputEvent> for ToWasmTextInput {
    fn into(self) -> TextInputEvent {
        TextInputEvent {
            was_paste: self.was_paste,
            replace_last: self.replace_last,
            input: self.input,
            ..Default::default()
        }
    }
}

/// A hardware key reached the canvas while the in-app soft keyboard is the input path
/// (`connected`), so the soft one steps aside.
#[derive(ToWasm)]
pub struct ToWasmPhysicalKeyboard {
    pub connected: bool,
}

#[derive(ToWasm)]
pub struct ToWasmTextCopy {}

#[derive(ToWasm)]
pub struct ToWasmTextCut {}

/// What a paste event's clipboard holds (empty: a flavour it lacks), sent ahead
/// of the paste's text: the page reads the clipboard only there.
#[derive(ToWasm)]
pub struct ToWasmPasteFlavours {
    pub text: String,
    pub html: String,
    pub markdown: String,
}

/// Finished frames' GPU times (timer queries, read a few frames late):
/// the frame's start (ms, the page clock) and its GPU time (ms).
#[derive(ToWasm)]
pub struct ToWasmGpuFrameTimes {
    pub starts: Vec<f64>,
    pub times: Vec<f64>,
}

/// The page asks for the GPU inventory (`makepad_gpu_inventory()`).
#[derive(ToWasm)]
pub struct ToWasmGpuInventory {
    pub request_id: u32,
}

/// A link request's answer: the table slot of each export, or an error.
#[derive(ToWasm)]
pub struct ToWasmModuleLinked {
    pub request_id: u32,
    pub slots: Vec<u32>,
    pub error: String,
}

#[derive(ToWasm)]
pub struct ToWasmStorageResult {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub op: u32,
    pub found: bool,
    pub value: WasmDataU8,
    pub keys: Vec<String>,
    pub has_next: bool,
    pub next: String,
    pub length_lo: u32,
    pub length_hi: u32,
    pub usage_lo: u32,
    pub usage_hi: u32,
    pub quota_lo: u32,
    pub quota_hi: u32,
    pub error_kind: u32,
    pub error: String,
}

#[derive(ToWasm)]
pub struct ToWasmRenderTextureCapture {
    pub texture_id: usize,
    pub ticket_lo: u32,
    pub ticket_hi: u32,
    pub width: usize,
    pub height: usize,
    pub offset: usize,
    pub complete: bool,
    pub data: WasmDataU8,
    pub error: String,
}

// Keyboard API

#[derive(ToWasm)]
pub struct ToWasmWindowGotFocus {}

#[derive(ToWasm)]
pub struct ToWasmWindowLostFocus {}

#[derive(ToWasm)]
pub struct ToWasmHTTPResponse {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub metadata_id_hi: u32,
    pub metadata_id_lo: u32,
    pub status: u32,
    pub headers: String,
    pub body: WasmDataU8,
}

#[derive(ToWasm)]
pub struct ToWasmHttpRequestError {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub metadata_id_hi: u32,
    pub metadata_id_lo: u32,
    pub error: String,
}

#[derive(ToWasm)]
pub struct ToWasmHttpResponseProgress {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub metadata_id_hi: u32,
    pub metadata_id_lo: u32,
    pub loaded: u32,
    pub total: u32,
}

#[derive(ToWasm)]
pub struct ToWasmHttpUploadProgress {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub loaded: u32,
    pub total: u32,
}

#[derive(ToWasm)]
pub struct ToWasmPermissionResult {
    pub permission: String,
    pub request_id: u32,
    pub status: u32, // 0=NotDetermined, 1=Granted, 2=DeniedCanRetry, 3=DeniedPermanent
}
/*
#[derive(ToWasm)]
pub struct ToWasmWebSocketClose {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
}

#[derive(ToWasm)]
pub struct ToWasmWebSocketOpen {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
}

#[derive(ToWasm)]
pub struct ToWasmWebSocketError {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub error: String
}

#[derive(ToWasm)]
pub struct ToWasmWebSocketString {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub data: String
}

#[derive(ToWasm)]
pub struct ToWasmWebSocketBinary {
    pub request_id_lo: u32,
    pub request_id_hi: u32,
    pub data: WasmDataU8
}
*/
#[derive(ToWasm)]
pub struct ToWasmMidiInputData {
    pub uid: String,
    pub data: u32,
}

#[derive(ToWasm)]
pub struct WMidiPortInfo {
    pub name: String,
    pub uid: String,
    pub is_output: bool,
}

#[derive(ToWasm)]
pub struct ToWasmMidiPortList {
    pub ports: Vec<WMidiPortInfo>,
}

#[derive(ToWasm)]
pub struct WAudioDevice {
    pub web_device_id: String,
    pub label: String,
    pub is_output: bool,
}

#[derive(ToWasm)]
pub struct ToWasmAudioDeviceList {
    pub devices: Vec<WAudioDevice>,
}

// Video Playback API

#[derive(ToWasm)]
pub struct ToWasmVideoPlaybackPrepared {
    pub video_id_lo: u32,
    pub video_id_hi: u32,
    pub video_width: u32,
    pub video_height: u32,
    pub duration_lo: u32,
    pub duration_hi: u32,
}

#[derive(ToWasm)]
pub struct ToWasmVideoTextureUpdated {
    pub video_id_lo: u32,
    pub video_id_hi: u32,
    pub current_position_lo: u32,
    pub current_position_hi: u32,
}

#[derive(ToWasm)]
pub struct ToWasmVideoPlaybackCompleted {
    pub video_id_lo: u32,
    pub video_id_hi: u32,
}

#[derive(ToWasm)]
pub struct ToWasmGpuCompletion {
    pub serial_lo: u32,
    pub serial_hi: u32,
    pub success: bool,
}

#[derive(ToWasm)]
pub struct ToWasmVideoPlaybackResourcesReleased {
    pub video_id_lo: u32,
    pub video_id_hi: u32,
}

/// A retained instance buffer's segment update could not be applied on the
/// GPU side (the buffer was lost or too small); the app re-uploads it whole
/// from its CPU segments.
#[derive(ToWasm)]
pub struct ToWasmRetainedUploadFailed {
    pub buffer_id: usize,
}

#[derive(ToWasm)]
pub struct ToWasmInstanceUploadFailed {
    pub slab_slot: u32,
    pub backing_generation: u32,
    /// 0 = backing, 1 = region, 2 = texture mirror.
    pub scope: u32,
    pub region: Option<super::from_wasm::WInstanceRegion>,
}
