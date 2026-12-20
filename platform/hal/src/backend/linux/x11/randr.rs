//! The refresh rate of each CRTC, from RandR 1.3 where the server and libXrandr have it. Without
//! them there are no CRTCs to ask, and every window keeps the 60 Hz it starts with.
use super::sys as x;
use crate::backend::linux::media::module_loader::ModuleLoader;
use std::ffi::{c_char, c_int, c_uint, c_ulong};

/// `XRRModeInfo`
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
/// `XRRScreenResources`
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
/// The head of `XRRCrtcInfo`, as far as it is read here.
#[repr(C)]
struct CrtcInfo {
    timestamp: x::Time,
    x: c_int,
    y: c_int,
    width: c_uint,
    height: c_uint,
    mode: c_ulong,
}

/// `RR_Interlace`: the mode's lines come in two fields, each a refresh of its own.
const INTERLACE: c_ulong = 0x10;
/// `RR_DoubleScan`: every line of the mode is scanned out twice.
const DOUBLE_SCAN: c_ulong = 0x20;
/// `RRScreenChangeNotifyMask | RRCrtcChangeNotifyMask`
const CHANGES: c_int = 1 | 2;

/// A CRTC that shows a mode: its rectangle on the root window, in pixels, and its refresh rate.
pub(super) struct Crtc {
    pub rect: [f64; 4],
    pub refresh: f32,
}

/// The refreshes a second of a mode's timings; `None` for timings that give no rate (a virtual
/// output's zero dot clock).
fn mode_refresh(dot_clock: c_ulong, h_total: c_uint, v_total: c_uint, flags: c_ulong) -> Option<f32> {
    let mut lines = v_total as f64;
    if flags & DOUBLE_SCAN != 0 {
        lines *= 2.0;
    }
    if flags & INTERLACE != 0 {
        lines /= 2.0;
    }
    let refresh = (dot_clock as f64 / (h_total as f64 * lines)) as f32;
    (refresh.is_finite() && refresh > 0.0).then_some(refresh)
}

/// The refresh rate of the CRTC that shows most of `rect` (root pixels); `None` where no CRTC
/// shows any of it.
pub(super) fn refresh_at(crtcs: &[Crtc], rect: [f64; 4]) -> Option<f32> {
    let [x, y, w, h] = rect;
    crtcs
        .iter()
        .map(|c| {
            let [cx, cy, cw, ch] = c.rect;
            let width = (x + w).min(cx + cw) - x.max(cx);
            let height = (y + h).min(cy + ch) - y.max(cy);
            (width.max(0.0) * height.max(0.0), c.refresh)
        })
        .filter(|(area, _)| *area > 0.0)
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, refresh)| refresh)
}

pub(super) struct Randr {
    event_base: c_int,
    resources: unsafe extern "C" fn(*mut x::Display, x::Window) -> *mut ScreenResources,
    free_resources: unsafe extern "C" fn(*mut ScreenResources),
    crtc_info: unsafe extern "C" fn(*mut x::Display, *mut ScreenResources, c_ulong) -> *mut CrtcInfo,
    free_crtc_info: unsafe extern "C" fn(*mut CrtcInfo),
    /// Loaded for as long as the display is open: the display's close hook for the extension
    /// is code of this library.
    _lib: ModuleLoader,
}

impl Randr {
    /// Asks for the root window's screen and CRTC changes as events (`notifies`).
    ///
    /// # Safety
    /// `display` is an open Xlib display and `root` its root window.
    pub unsafe fn new(display: *mut x::Display, root: x::Window) -> Option<Self> {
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
        // SAFETY: each symbol is given its prototype from Xrandr.h, and `lib` stays loaded with
        // them; `display` and `root` are open (the caller's contract), the outputs live locals.
        unsafe {
            if query(display, &mut event_base, &mut error_base) == 0
                || version(display, &mut major, &mut minor) == 0
                || (major, minor) < (1, 3)
            {
                // the display may have the library's close hook by now, so it stays loaded
                std::mem::forget(lib);
                return None;
            }
            select(display, root, CHANGES);
        }
        Some(Self { event_base, resources, free_resources, crtc_info, free_crtc_info, _lib: lib })
    }
    /// Whether an event of this type says that a CRTC's mode or place may have changed
    /// (`RRScreenChangeNotify`, `RRNotify`).
    pub fn notifies(&self, kind: c_int) -> bool {
        kind == self.event_base || kind == self.event_base + 1
    }
    /// # Safety
    /// `display` is the open Xlib display this was made on, and `root` its root window.
    pub unsafe fn crtcs(&self, display: *mut x::Display, root: x::Window) -> Vec<Crtc> {
        let mut crtcs = Vec::new();
        // SAFETY: the library allocates `resources` and each `info` and they are freed once, after
        // their last read; their arrays hold the counts beside them (`slice` takes a null or empty
        // one as empty); `CrtcInfo` and `ScreenResources` match Xrandr.h's layouts as far as read.
        unsafe {
            let resources = (self.resources)(display, root);
            let Some(r) = resources.as_ref() else {
                return crtcs;
            };
            let modes = slice(r.modes, r.nmode);
            for &id in slice(r.crtcs, r.ncrtc) {
                let info = (self.crtc_info)(display, resources, id);
                let Some(c) = info.as_ref() else {
                    continue;
                };
                // (a CRTC that is off has no mode)
                let refresh = modes
                    .iter()
                    .find(|m| m.id == c.mode)
                    .and_then(|m| mode_refresh(m.dot_clock, m.h_total, m.v_total, m.mode_flags));
                if let Some(refresh) = refresh {
                    crtcs.push(Crtc { rect: [c.x as f64, c.y as f64, c.width as f64, c.height as f64], refresh });
                }
                (self.free_crtc_info)(info);
            }
            (self.free_resources)(resources);
        }
        crtcs
    }
}

/// # Safety
/// `data` points at `len` values that outlive the slice, unless it is null or `len` is not positive.
unsafe fn slice<'a, T>(data: *const T, len: c_int) -> &'a [T] {
    if data.is_null() || len <= 0 {
        &[]
    } else {
        std::slice::from_raw_parts(data, len as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mode_refreshes_at_its_dot_clock_over_its_scanned_lines() {
        // 1920x1080 at 60 Hz, and the same timings interlaced: 60 fields at half the dot clock
        assert_eq!(mode_refresh(148_500_000, 2200, 1125, 0), Some(60.0));
        assert_eq!(mode_refresh(74_250_000, 2200, 1125, INTERLACE), Some(60.0));
        // 320x200 at 70 Hz, each of its lines scanned twice
        assert_eq!(mode_refresh(12_588_000, 400, 224, DOUBLE_SCAN).map(f32::round), Some(70.0));
        assert_eq!(mode_refresh(0, 2200, 1125, 0), None);
        assert_eq!(mode_refresh(148_500_000, 0, 0, 0), None);
    }

    #[test]
    fn a_window_takes_the_rate_of_the_crtc_that_shows_most_of_it() {
        let crtcs = [
            Crtc { rect: [0.0, 0.0, 1920.0, 1080.0], refresh: 60.0 },
            Crtc { rect: [1920.0, 0.0, 2560.0, 1440.0], refresh: 144.0 },
        ];
        assert_eq!(refresh_at(&crtcs, [100.0, 100.0, 800.0, 600.0]), Some(60.0));
        assert_eq!(refresh_at(&crtcs, [1500.0, 100.0, 1000.0, 600.0]), Some(144.0));
        assert_eq!(refresh_at(&crtcs, [1300.0, 100.0, 1000.0, 600.0]), Some(60.0));
        assert_eq!(refresh_at(&crtcs, [0.0, 2000.0, 800.0, 600.0]), None);
        assert_eq!(refresh_at(&[], [0.0, 0.0, 800.0, 600.0]), None);
    }
}
