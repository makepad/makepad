//! OS capture. Calls into the app use C-layout views borrowed for the duration
//! of the callback. Neither Rust closures nor their vtables cross the host ABI.
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(target_os = "macos"))]
mod stub;
#[cfg(target_os = "macos")]
use macos as backend;
#[cfg(not(target_os = "macos"))]
use stub as backend;

pub const DISPLAY: u32 = 0;
pub const WINDOW: u32 = 1;
pub const REGION: u32 = 2;
pub const SYSTEM_PICKER: u32 = 3;

pub const FRAME: u32 = 0;
pub const AUDIO: u32 = 1;
pub const ENDED: u32 = 2;
/// Borrowed array of channel pointers. The length is the number of frames.
pub const PLANAR_AUDIO: u32 = 3;

#[cfg_attr(not(target_arch = "wasm32"), relax_api::relax_api(plain))]
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Options {
    pub kind: u32,
    pub source_id: u64,
    pub rect: [f64; 4],
    pub max_fps: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub show_cursor: bool,
    pub capture_audio: bool,
    pub exclude_self: bool,
}

#[cfg_attr(not(target_arch = "wasm32"), relax_api::relax_api(plain))]
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Bytes {
    pub ptr: *const u8,
    pub len: usize,
}

impl From<&[u8]> for Bytes {
    fn from(bytes: &[u8]) -> Self {
        Self {
            ptr: bytes.as_ptr(),
            len: bytes.len(),
        }
    }
}

#[cfg_attr(not(target_arch = "wasm32"), relax_api::relax_api(plain))]
#[repr(C)]
pub struct SourceInfo {
    pub kind: u32,
    pub id: u64,
    pub display_id: u64,
    pub bounds: [f64; 4],
    pub pixel_size: [u32; 2],
    pub scale: f64,
    pub primary: bool,
    pub pid: u32,
    pub on_screen: bool,
    pub is_self: bool,
    pub name: Bytes,
    pub app: Bytes,
    pub thumbnail_size: [u32; 2],
    pub rgba: Bytes,
}

/// All views are valid until the callback returns. An empty list may have a null pointer.
pub type SourcesFn = extern "C" fn(u64, *const SourceInfo, usize, bool, Bytes);
/// FRAME: borrowed CVPixelBuffer and dimensions. AUDIO: borrowed interleaved
/// f32 samples, sample count, rate and channels. ENDED: borrowed UTF-8 bytes.
pub type UpdateFn = extern "C" fn(usize, u32, *const u8, usize, u32, u32, u64);
pub type DiscardFn = extern "C" fn(usize);

#[cfg(not(target_arch = "wasm32"))]
relax_api::option_layouts! {
    ([f64; 4], [u32; 2]),
}

pub const OK: u32 = 0;
pub const UNSUPPORTED: u32 = 1;
pub const PICKER_UNAVAILABLE: u32 = 2;
pub const INVALID_SIZE: u32 = 3;
pub const CLOSED: u32 = 4;
pub const WRONG_DISPLAY: u32 = 5;
pub const PERMISSION: u32 = 6;
pub const UNAVAILABLE: u32 = 7;

pub fn error_text(code: u32) -> &'static str {
    match code {
        UNSUPPORTED => "desktop capture not yet implemented on this platform",
        PICKER_UNAVAILABLE => "the system picker is unavailable on this platform",
        INVALID_SIZE => "capture dimensions must admit an even image of at least 16 by 16 pixels",
        CLOSED => "desktop capture has ended",
        WRONG_DISPLAY => "the crop must be on the display being captured",
        PERMISSION => "screen recording permission is required",
        UNAVAILABLE => "ScreenCaptureKit is unavailable",
        _ => "desktop capture failed",
    }
}

/// Input and output rectangles use display-local logical coordinates.
pub fn clamp_capture_region(bounds: [f64; 4], scale: f64, rect: [f64; 4]) -> Option<([f64; 4], [u32; 2])> {
    let [_, _, w, h] = bounds;
    let [x, y, rw, rh] = rect;
    if ![w, h, scale, x, y, rw, rh].iter().all(|n| n.is_finite())
        || w <= 0.
        || h <= 0.
        || scale <= 0.
        || rw <= 0.
        || rh <= 0.
    {
        return None;
    }
    let left = x.max(0.);
    let top = y.max(0.);
    let width = (x + rw).min(w) - left;
    let height = (y + rh).min(h) - top;
    let pixels = [
        (width * scale).round() as u32 & !1,
        (height * scale).round() as u32 & !1,
    ];
    (pixels[0] >= 16 && pixels[1] >= 16).then_some(([left, top, width, height], pixels))
}

#[cfg_attr(not(target_arch = "wasm32"), relax_api::relax_api)]
pub fn list_sources(request: u64, thumbnails: bool, done: SourcesFn) {
    backend::list_sources(request, thumbnails, done);
}

/// The backend takes the context on every return path and discards it once
/// the last admitted callback has returned.
#[cfg_attr(not(target_arch = "wasm32"), relax_api::relax_api)]
pub fn start_capture(
    session: u32,
    id: u64,
    opts: &Options,
    ctx: usize,
    update: UpdateFn,
    discard: DiscardFn,
) -> u32 {
    backend::start_capture(session, id, *opts, ctx, update, discard)
}

#[cfg_attr(not(target_arch = "wasm32"), relax_api::relax_api)]
pub fn update_region(id: u64, display: u64, rect: &[f64; 4]) -> u32 {
    backend::update_region(id, display, *rect)
}

#[cfg_attr(not(target_arch = "wasm32"), relax_api::relax_api)]
pub fn stop_capture(id: u64) {
    backend::stop_capture(id);
}

#[cfg(target_os = "macos")]
pub(crate) use macos::{end_run, session_closed};
