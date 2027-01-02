use {
    crate::{
        area::Area,
        cx::{OsType, WebParams, XrCapabilities},
        display_context::DevicePosture,
        //midi::{MidiData},
        event::{
            DisplayRotation, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseDownEvent, MouseMoveEvent,
            MouseUpEvent, SafeAreaInsets, ScrollEvent, TextInputEvent, TouchPoint, TouchState,
            TouchUpdateEvent, WindowGeom,
        },
        makepad_live_id::*,
        makepad_math::{dvec2, Rect, Vec2d},
        makepad_wasm_bridge::*,
        window::CxWindowPool,
    },
    std::cell::Cell,
};

/// The page's GPU, as its driver (web.js `this.gpu`) reports it. web_gl.js writes it by field
/// name (`setup_webgl_context`); web_gpu_driver.test.mjs checks it names every field here.
#[derive(ToWasm)]
#[cfg_attr(test, derive(Clone, Debug, PartialEq))]
pub struct WGpuInfo {
    pub min_uniform_vectors: u32,
    pub float_color_targets: bool,
    pub float16_blend_targets: bool,
    pub max_texture_size: u32,
    pub max_renderbuffer_size: u32,
    pub unmasked_gpu: bool,
    pub uniform_buffer_offset_alignment: u32,
    pub max_uniform_block_size: u32,
    pub vendor: String,
    pub renderer: String,
    /// The API the page draws with: "webgl2" or "webgpu" (`WebGpuBackend::from_name`).
    pub backend: String,
    /// WebGPU `shader-f16`: WGSL may `enable f16`.
    pub shader_f16: bool,
    /// r32float/rgba32float textures take filtering samplers (WebGPU `float32-filterable`,
    /// WebGL2 `OES_texture_float_linear`).
    pub float32_filterable: bool,
    /// Float32 colour targets blend (WebGPU `float32-blendable`, WebGL2 `EXT_float_blend`).
    pub float32_blendable: bool,
    pub texture_bc7: bool,
    pub texture_astc4x4: bool,
    pub texture_etc2: bool,
    /// WebGPU `timestamp-query` (WebGL2 times frames with its own timer query extension).
    pub timestamp_query: bool,
    /// WebGPU `maxColorAttachmentBytesPerSample`; 0 where the API has no such limit.
    pub max_color_attachment_bytes: u32,
    /// Textures one shader stage samples (WebGPU `maxSampledTexturesPerShaderStage`, WebGL2
    /// `MAX_TEXTURE_IMAGE_UNITS`).
    pub max_sampled_textures_per_stage: u32,
    /// WebGPU `maxInterStageShaderVariables`; 0 where the API has no such limit.
    pub max_inter_stage_vars: u32,
    /// WebGPU `maxStorageBuffersInVertexStage`; 0 without storage buffers.
    pub max_storage_buffers_vertex: u32,
    /// WebGPU `maxTextureDimension3D`: volume textures (`GpuInfo::volume_caps`); 0 without them.
    pub max_texture_3d_size: u32,
}

/// The API the page draws with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WebGpuBackend {
    #[default]
    WebGl2,
    WebGpu,
}

impl WebGpuBackend {
    /// The backend a `WGpuInfo::backend` name means; None for one this build does not know.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "webgl2" => Some(Self::WebGl2),
            "webgpu" => Some(Self::WebGpu),
            _ => None,
        }
    }

    /// This backend's bit in [`Self::drawable`] (web.js `MAKEPAD_GPU_BACKEND_*`).
    pub const fn bit(self) -> u32 {
        match self {
            Self::WebGl2 => 1,
            Self::WebGpu => 2,
        }
    }

    /// The backends a build draws with, as [`Self::bit`]s (`wasm_gpu_backends`, read by the page
    /// before it starts a GPU). With the shader compiler, both; without it
    /// (`makepad_precompiled_shaders`), what its shader packs hold: GLSL for WebGL2, and WebGPU
    /// too when every entry also carries WGSL (`pack_has_wgsl`, `ShaderPacks::has_wgsl`).
    pub const fn drawable(precompiled_shaders: bool, pack_has_wgsl: bool) -> u32 {
        if precompiled_shaders && !pack_has_wgsl {
            Self::WebGl2.bit()
        } else {
            Self::WebGl2.bit() | Self::WebGpu.bit()
        }
    }
}

/// The page GPU's features and limits beyond `GpuInfo`, as WebGPU names them (WebGL2 reports
/// its equivalents, false or 0 where it has none).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WebGpuCaps {
    pub shader_f16: bool,
    pub float32_filterable: bool,
    pub float32_blendable: bool,
    pub texture_bc7: bool,
    pub texture_astc4x4: bool,
    pub texture_etc2: bool,
    pub timestamp_query: bool,
    pub max_color_attachment_bytes: u32,
    pub max_sampled_textures_per_stage: u32,
    pub max_inter_stage_vars: u32,
    pub max_storage_buffers_vertex: u32,
}

impl WGpuInfo {
    /// The backend the page chose; None when it names one this build does not know.
    pub fn backend(&self) -> Option<WebGpuBackend> {
        WebGpuBackend::from_name(&self.backend)
    }

    pub fn caps(&self) -> WebGpuCaps {
        WebGpuCaps {
            shader_f16: self.shader_f16,
            float32_filterable: self.float32_filterable,
            float32_blendable: self.float32_blendable,
            texture_bc7: self.texture_bc7,
            texture_astc4x4: self.texture_astc4x4,
            texture_etc2: self.texture_etc2,
            timestamp_query: self.timestamp_query,
            max_color_attachment_bytes: self.max_color_attachment_bytes,
            max_sampled_textures_per_stage: self.max_sampled_textures_per_stage,
            max_inter_stage_vars: self.max_inter_stage_vars,
            max_storage_buffers_vertex: self.max_storage_buffers_vertex,
        }
    }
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
    /// The Device Posture API's `folded` (`navigator.devicePosture`, `(device-posture: folded)`).
    pub posture_folded: bool,
    /// Whether the page has the Device Posture API.
    pub posture_api_available: bool,
    /// The Viewport Segments API's parts of the canvas (`window.viewport.segments`, CSS
    /// `env(viewport-segment-*)`), top-left first; none while one piece covers it.
    pub viewport_segments: Vec<WViewportSegment>,
    /// How far the host turned the picture clockwise on the canvas, in degrees (0, 90, 180,
    /// 270): `inner_*`, `safe_*` and `viewport_segments` are already the turned picture's;
    /// the canvas's backing size is not.
    pub display_rotation: u32,
}

/// A part of the canvas a fold splits off, in CSS pixels from the canvas's top-left.
#[derive(ToWasm)]
pub struct WViewportSegment {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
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
            device_posture: if self.posture_folded { DevicePosture::Folded } else { DevicePosture::Continuous },
            viewport_segments: self
                .viewport_segments
                .iter()
                .map(|s| Rect { pos: dvec2(s.x, s.y), size: dvec2(s.width, s.height) })
                .collect(),
            posture_api_available: self.posture_api_available,
            display_rotation: DisplayRotation::from_degrees(self.display_rotation as f64),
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
    /// Pointer movement summed over the coalesced moves; zero unless the pointer is locked.
    pub dx: f64,
    pub dy: f64,
}

/// The browser granted, refused or ended the pointer lock: `Event::MousePointerLockChanged`.
#[derive(ToWasm)]
pub struct ToWasmPointerLockChanged {
    pub locked: bool,
}

impl From<ToWasmMouseMove> for MouseMoveEvent {
    fn from(v: ToWasmMouseMove) -> Self {
        Self {
            lock_delta: dvec2(v.dx, v.dy),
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
/// An empty batch invalidates the window's timing history.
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
    pub audio_only: bool,
}

#[derive(ToWasm)]
pub struct ToWasmVideoPlaybackCompleted {
    pub video_id_lo: u32,
    pub video_id_hi: u32,
}

#[derive(ToWasm)]
pub struct ToWasmVideoPlaybackPaused {
    pub video_id_lo: u32,
    pub video_id_hi: u32,
}

#[derive(ToWasm)]
pub struct ToWasmVideoDecodingError {
    pub video_id_lo: u32,
    pub video_id_hi: u32,
    pub error: String,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn webgpu_info() -> WGpuInfo {
        WGpuInfo {
            min_uniform_vectors: 4096,
            float_color_targets: true,
            float16_blend_targets: true,
            max_texture_size: 8192,
            max_renderbuffer_size: 8192,
            unmasked_gpu: false,
            uniform_buffer_offset_alignment: 256,
            max_uniform_block_size: 65_536,
            vendor: "vendor".into(),
            renderer: "renderer".into(),
            backend: "webgpu".into(),
            shader_f16: true,
            float32_filterable: true,
            float32_blendable: false,
            texture_bc7: true,
            texture_astc4x4: false,
            texture_etc2: true,
            timestamp_query: true,
            max_color_attachment_bytes: 32,
            max_sampled_textures_per_stage: 16,
            max_inter_stage_vars: 16,
            max_storage_buffers_vertex: 8,
            max_texture_3d_size: 2048,
        }
    }

    #[test]
    fn gpu_info_round_trips_from_the_page() {
        let info = webgpu_info();
        let mut no_data = |_: &[u8]| 0;
        let mut out = ToWasmWriter::new(&mut no_data);
        info.write_to_wasm(&mut out);
        let written = out.u32s.len();
        let words = out.into_words();
        let mut inp = ToWasmMsgRef::from_words(&words, 2);
        assert_eq!(WGpuInfo::read_to_wasm(&mut inp), info);
        assert_eq!(inp.u32_offset, written);
    }

    #[test]
    fn backend_and_caps_negotiate_from_gpu_info() {
        let mut info = webgpu_info();
        assert_eq!(info.backend(), Some(WebGpuBackend::WebGpu));
        let caps = info.caps();
        assert!(caps.shader_f16 && caps.float32_filterable && !caps.float32_blendable);
        assert!(caps.texture_bc7 && !caps.texture_astc4x4 && caps.texture_etc2 && caps.timestamp_query);
        assert_eq!(
            (caps.max_color_attachment_bytes, caps.max_sampled_textures_per_stage, caps.max_inter_stage_vars, caps.max_storage_buffers_vertex),
            (32, 16, 16, 8)
        );
        info.backend = "webgl2".into();
        assert_eq!(info.backend(), Some(WebGpuBackend::WebGl2));
        assert_eq!(info.caps(), caps, "a WebGL2 page's formats count as they are reported");
        for unknown in ["", "WebGPU", "webgl"] {
            info.backend = unknown.into();
            assert_eq!(info.backend(), None);
        }
        assert_eq!(WebGpuBackend::default(), WebGpuBackend::WebGl2);
    }

    #[test]
    fn a_build_without_the_shader_compiler_draws_webgpu_only_from_a_wgsl_pack() {
        // web.js MAKEPAD_GPU_BACKEND_WEBGL2 / _WEBGPU.
        assert_eq!((WebGpuBackend::WebGl2.bit(), WebGpuBackend::WebGpu.bit()), (1, 2));
        assert_eq!(WebGpuBackend::drawable(false, false), 3);
        assert_eq!(WebGpuBackend::drawable(false, true), 3);
        // A GLSL-only pack (or none) and no compiler: WebGL2 alone.
        assert_eq!(WebGpuBackend::drawable(true, false), WebGpuBackend::WebGl2.bit());
        // Every entry with WGSL: WebGPU draws the pack too.
        assert_eq!(WebGpuBackend::drawable(true, true), 3);
    }
}
