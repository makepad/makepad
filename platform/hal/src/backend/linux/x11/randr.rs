//! Optional RandR 1.3: each monitor's rectangle and refresh rate, so a window's frames keep the
//! pace of the monitor it's on. Without libXrandr, frames stay at 60 Hz.
use super::sys as x;
use crate::backend::linux::media::module_loader::ModuleLoader;
use std::ffi::{c_char, c_int, c_uint, c_ulong};

#[repr(C)]
struct ModeInfo {
    id: c_ulong,
    width: c_uint,
    height: c_uint,
    dot_clock: c_ulong,
    h_sync_start: c_uint,
    h_sync_end: c_uint,
    h_total: c_uint,
    h_skew: c_uint,
    v_sync_start: c_uint,
    v_sync_end: c_uint,
    v_total: c_uint,
    name: *mut c_char,
    name_length: c_uint,
    mode_flags: c_ulong,
}
#[repr(C)]
struct ScreenResources {
    timestamp: x::Time,
    config_timestamp: x::Time,
    ncrtc: c_int,
    crtcs: *mut c_ulong,
    noutput: c_int,
    outputs: *mut c_ulong,
    nmode: c_int,
    modes: *mut ModeInfo,
}
/// The prefix of XRRCrtcInfo; libXrandr owns and frees the rest.
#[repr(C)]
struct CrtcInfo {
    timestamp: x::Time,
    x: c_int,
    y: c_int,
    width: c_uint,
    height: c_uint,
    mode: c_ulong,
}

/// A lit monitor: its rectangle on the root window in pixels, and its refresh rate in Hz.
pub(super) struct Crtc {
    pub rect: [f64; 4],
    pub refresh: f32,
}

pub(super) struct Randr {
    event_base: c_int,
    resources: unsafe extern "C" fn(*mut x::Display, x::Window) -> *mut ScreenResources,
    free_resources: unsafe extern "C" fn(*mut ScreenResources),
    crtc_info: unsafe extern "C" fn(*mut x::Display, *mut ScreenResources, c_ulong) -> *mut CrtcInfo,
    free_crtc_info: unsafe extern "C" fn(*mut CrtcInfo),
    // its event converters live in the display, so it stays loaded until the display closes
    _lib: ModuleLoader,
}

impl Randr {
    /// Loads libXrandr and asks the server to tell us when a monitor changes.
    pub fn new(display: *mut x::Display, root: x::Window) -> Option<Self> {
        let lib = ModuleLoader::load("libXrandr.so.2").ok()?;
        let query: unsafe extern "C" fn(*mut x::Display, *mut c_int, *mut c_int) -> c_int =
            lib.get_symbol("XRRQueryExtension").ok()?;
        let version: unsafe extern "C" fn(*mut x::Display, *mut c_int, *mut c_int) -> c_int =
            lib.get_symbol("XRRQueryVersion").ok()?;
        let select: unsafe extern "C" fn(*mut x::Display, x::Window, c_int) =
            lib.get_symbol("XRRSelectInput").ok()?;
        let resources = lib.get_symbol("XRRGetScreenResourcesCurrent").ok()?;
        let free_resources = lib.get_symbol("XRRFreeScreenResources").ok()?;
        let crtc_info = lib.get_symbol("XRRGetCrtcInfo").ok()?;
        let free_crtc_info = lib.get_symbol("XRRFreeCrtcInfo").ok()?;
        let (mut event_base, mut error_base, mut major, mut minor) = (0, 0, 0, 0);
        unsafe {
            if query(display, &mut event_base, &mut error_base) == 0
                || version(display, &mut major, &mut minor) == 0
                || (major, minor) < (1, 3)
            {
                // the query hooked libXrandr into the display, so it has to stay loaded
                std::mem::forget(lib);
                return None;
            }
            // screen and CRTC changes, since a new refresh rate alone doesn't resize the root
            select(display, root, 1 | 2);
        }
        Some(Self { event_base, resources, free_resources, crtc_info, free_crtc_info, _lib: lib })
    }
    /// RRScreenChangeNotify and RRNotify, the events `new` asked for.
    pub fn notifies(&self, kind: c_int) -> bool {
        kind == self.event_base || kind == self.event_base + 1
    }
    pub fn crtcs(&self, display: *mut x::Display, root: x::Window) -> Vec<Crtc> {
        let mut crtcs = Vec::new();
        unsafe {
            let resources = (self.resources)(display, root);
            let Some(r) = resources.as_ref() else {
                return crtcs;
            };
            for &id in slice(r.crtcs, r.ncrtc) {
                let info = (self.crtc_info)(display, resources, id);
                let Some(c) = info.as_ref() else {
                    continue;
                };
                // a disabled CRTC's mode is None (0), which names no mode
                if let Some(mode) = slice(r.modes, r.nmode).iter().find(|m| m.id == c.mode) {
                    // the field rate, as xrandr prints it
                    let mut lines = mode.v_total as f64;
                    if mode.mode_flags & 0x20 != 0 {
                        lines *= 2.0; // RR_DoubleScan
                    }
                    if mode.mode_flags & 0x10 != 0 {
                        lines /= 2.0; // RR_Interlace
                    }
                    let refresh = (mode.dot_clock as f64 / (mode.h_total as f64 * lines)) as f32;
                    if refresh.is_finite() && refresh > 0.0 {
                        let rect = [c.x as f64, c.y as f64, c.width as f64, c.height as f64];
                        crtcs.push(Crtc { rect, refresh });
                    }
                }
                (self.free_crtc_info)(info);
            }
            (self.free_resources)(resources);
        }
        crtcs
    }
}

unsafe fn slice<'a, T>(data: *const T, len: c_int) -> &'a [T] {
    if data.is_null() || len <= 0 {
        &[]
    } else {
        std::slice::from_raw_parts(data, len as usize)
    }
}
