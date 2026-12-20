use crate::display_list::DisplayList;
use crate::gpu_policy::Web3dApi;
use crate::rtc::PermissionScope;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CursorKind {
    #[default]
    Default,
    Pointer,
    Text,
    NotAllowed,
    Move,
    Crosshair,
}

/// Maximum gap between wheels at a stationary pointer that share an event target.
pub const WHEEL_TRANSACTION_MS: f64 = 500.0;

/// What can be summed before discovering the wheel's target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WheelCoalescing {
    /// The two axes clamp independently.
    Axes,
    /// A projection can turn a change of heading into a reversal.
    Parallel,
    /// Clamping one local axis can reverse the remainder sent to an
    /// ancestor even for identical screen deltas. Keep each step.
    Separate,
}

impl WheelCoalescing {
    pub fn can_sum(self, a: crate::Point, b: crate::Point) -> bool {
        // Products of two f32s fit exactly in f64.
        let (x, y, u, v) = (a.x as f64, a.y as f64, b.x as f64, b.y as f64);
        self != Self::Separate && x * u >= 0. && y * v >= 0. && (self == Self::Axes || x * v == y * u)
    }
}

/// Where `at + want` lands inside `min..=max`, and the part of `want` that did not fit.
pub fn advance_scroll_axis(at: f32, want: f32, min: f32, max: f32) -> (f32, f32) {
    let target = at + want;
    let to = target.clamp(min, max);
    let rest = if to == at { want } else if to == target { 0.0 } else { target - to };
    (to, rest)
}

#[derive(Clone, Debug, PartialEq)]
pub enum WebInputEvent {
    MouseMove {
        x: f32,
        y: f32,
    },
    MouseDown {
        x: f32,
        y: f32,
        button: u8,
        clicks: u8,
    },
    MouseUp {
        x: f32,
        y: f32,
        button: u8,
    },
    Wheel {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    },
    KeyDown {
        key: String,
        code: String,
        shift: bool,
        ctrl: bool,
        alt: bool,
        meta: bool,
    },
    KeyUp {
        key: String,
        code: String,
        shift: bool,
        ctrl: bool,
        alt: bool,
        meta: bool,
    },
    TextInput {
        text: String,
    },
    Resize {
        width: f32,
        height: f32,
        dpi: f32,
    },
    /// Pointer exited the web surface viewport.
    MouseLeave,
    /// The user asked to copy (the platform's copy command); the page writes the clipboard.
    Copy,
    /// The user asked to cut.
    Cut,
    /// The user pasted: the clipboard's flavours at the moment of the paste.
    Paste { text: Option<String>, html: Option<String>, png: Option<Vec<u8>> },
    /// An input method starts composing text at the caret.
    CompositionStart,
    /// The composition's text so far (it replaces the previous update's).
    CompositionUpdate { text: String },
    /// The composition is committed as `text`.
    CompositionEnd { text: String },
}

#[derive(Clone, Debug, PartialEq)]
pub enum PageCommand {
    Navigate { url: String },
    LoadHtml { base_url: String, html: String },
    Reload,
    Back,
    Forward,
    Stop,
    Input(WebInputEvent),
    EvalJs { id: u64, source: String },
    SetDarkMode(bool),
    /// Tab mute: silences the page's media elements and stops rendering its `AudioContext`s.
    SetMuted(bool),
    /// The user's answer to a `MediaPermissionPrompt` (camera and microphone, per kind).
    MediaPermissionDecision { request_id: u64, audio: PermissionScope, video: PermissionScope },
    /// Stop & revoke: ends the tab's camera and/or microphone capture and drops their grants.
    RevokeMediaCapture { camera: bool, mic: bool },
    /// The host's cameras or microphones changed (`devicechange` on granted pages only).
    MediaDevicesChanged,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PageEvent {
    TitleChanged(String),
    UrlChanged(String),
    LoadingChanged(bool),
    CursorChanged(CursorKind),
    Console { level: u8, message: String },
    EvalResult { id: u64, ok: bool, value: String },
    Frame(DisplayList),
    Crashed(String),
    /// Page script probed WebGL/WebGPU while 3D is off for its origin (once per document and API).
    Web3dBlocked { origin: String, api: Web3dApi },
    /// The page made a live WebGL/WebGPU context (once per document and API).
    Web3dActive { origin: String, api: Web3dApi },
}
