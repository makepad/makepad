use crate::display_list::DisplayList;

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
}
