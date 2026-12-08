//! Display geometry, and the policy that keeps a window inside it.

use crate::makepad_math::*;

/// The smallest window extent a fit ever produces. Small enough to leave a deliberately
/// compact tool window alone, large enough that the window still has a title bar to grab.
pub const MIN_WINDOW_SIZE: Vec2d = Vec2d { x: 200.0, y: 120.0 };

/// One display attached to the system.
///
/// The rectangles are in the same coordinate space as the platform's window-position API,
/// so a backend must build them from the same system calls it positions windows with:
/// physical pixels with a top-left origin on Windows and X11, points with Cocoa's
/// bottom-left origin on macOS. On Linux's direct backend the rectangles are window
/// coordinates of the wide desktop — native pixels divided by the main window's effective
/// DPI factor (which includes any DPI override) — with a top-left origin; other Linux
/// backends return no screens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenGeom {
    /// The display's full extent.
    pub bounds: Rect,
    /// The extent left over once the system reserves its own space — the Windows taskbar,
    /// the macOS menu bar and Dock, X11 struts. Windows are placed inside this.
    pub work_area: Rect,
    /// Whether this is the system's primary display.
    pub is_primary: bool,
}

/// Every display attached right now, in the platform's window-position space:
/// what an app that puts a picture on a second screen chooses from. Under the HAL the window
/// system's last look. A HAL direct desktop reads its session's event-fed cache
/// on the Cx thread; other backends use their host screen inventory.
#[cfg(not(target_arch = "wasm32"))]
pub fn screens() -> Vec<ScreenGeom> {
    #[cfg(target_os = "linux")]
    if let Some(screens) = HAL_DIRECT_SCREENS.with(|s| s.borrow().as_ref().map(|s| {
        // The shell reports native points (pixels / the shell's DPI); a DPI override on
        // the desktop window (e.g. a saved display scale) changes the window's points.
        let scale = HAL_DIRECT_SCALE.with(|f| f.get());
        let at = |r: Rect| Rect { pos: r.pos * scale, size: r.size * scale };
        s.iter().map(|(_, g)| ScreenGeom { bounds: at(g.bounds), work_area: at(g.work_area), is_primary: g.is_primary }).collect()
    })) {
        return screens;
    }
    let rect = |r: [f64; 4]| Rect { pos: dvec2(r[0], r[1]), size: dvec2(r[2], r[3]) };
    let mut all = vec![makepad_hal::ScreenInfo::default(); 8];
    loop {
        let n = makepad_hal::hal_screens(&mut all) as usize;
        if n <= all.len() {
            all.truncate(n);
            break;
        }
        all.resize(n, makepad_hal::ScreenInfo::default());
    }
    all.into_iter()
        .map(|s| ScreenGeom { bounds: rect(s.bounds), work_area: rect(s.work_area), is_primary: s.is_primary })
        .collect()
}

/// A backend with no display list to offer answers with none; a caller
/// then keeps its window where the system put it.
#[cfg(target_arch = "wasm32")]
pub fn screens() -> Vec<ScreenGeom> {
    Vec::new()
}

/// Other platforms do not expose Linux connector names.
#[cfg(not(target_os = "linux"))]
#[allow(dead_code)] // not read inside the platform crate; a host process reads it
pub fn linux_screen_names() -> Vec<String> {
    Vec::new()
}

/// Area shared by two rectangles; zero when they do not overlap.
fn overlap_area(a: Rect, b: Rect) -> f64 {
    let w = (a.pos.x + a.size.x).min(b.pos.x + b.size.x) - a.pos.x.max(b.pos.x);
    let h = (a.pos.y + a.size.y).min(b.pos.y + b.size.y) - a.pos.y.max(b.pos.y);
    if w <= 0.0 || h <= 0.0 {
        0.0
    } else {
        w * h
    }
}

/// Squared distance between two rectangles' centres.
fn center_distance_sq(a: Rect, b: Rect) -> f64 {
    let d = a.center() - b.center();
    d.x * d.x + d.y * d.y
}

/// The parts of `a` that `b` does not cover, as up to four rectangles.
fn subtract(a: Rect, b: Rect) -> Vec<Rect> {
    if overlap_area(a, b) <= 0.0 {
        return vec![a];
    }
    let (ax0, ay0) = (a.pos.x, a.pos.y);
    let (ax1, ay1) = (a.pos.x + a.size.x, a.pos.y + a.size.y);
    let bx0 = b.pos.x.max(ax0);
    let by0 = b.pos.y.max(ay0);
    let bx1 = (b.pos.x + b.size.x).min(ax1);
    let by1 = (b.pos.y + b.size.y).min(ay1);
    let mut out = Vec::new();
    let mut push = |x0: f64, y0: f64, x1: f64, y1: f64| {
        if x1 > x0 && y1 > y0 {
            out.push(Rect {
                pos: dvec2(x0, y0),
                size: dvec2(x1 - x0, y1 - y0),
            });
        }
    };
    push(ax0, ay0, ax1, by0);
    push(ax0, by1, ax1, ay1);
    push(ax0, by0, bx0, by1);
    push(bx1, by0, ax1, by1);
    out
}

/// Whether `r` lies entirely within the union of `areas`, which may be several displays
/// covering it between them.
fn is_covered_by(areas: &[Rect], r: Rect) -> bool {
    if !is_usable(r) {
        return false;
    }
    let mut remaining = vec![r];
    for area in areas {
        let mut next = Vec::new();
        for piece in remaining.drain(..) {
            next.extend(subtract(piece, *area));
        }
        if next.is_empty() {
            return true;
        }
        remaining = next;
    }
    remaining.is_empty()
}

/// Whether a rectangle is usable as a destination: real numbers, and some area to put a
/// window in.
fn is_usable(r: Rect) -> bool {
    r.pos.x.is_finite()
        && r.pos.y.is_finite()
        && r.size.x.is_finite()
        && r.size.y.is_finite()
        && r.size.x > 0.0
        && r.size.y > 0.0
}

/// Fits a window's outer rectangle inside the work area of the display it belongs to.
///
/// Every window position an app restores has to survive a display layout that may have
/// changed completely since it was written: the display the window sat on can be gone, a
/// docked laptop can be back on a smaller built-in panel, and a state file saved while the
/// window was minimized holds coordinates no display ever had — Win32 reports position
/// `(-32000, -32000)` and a zero-sized client area for a minimized window, and an app that
/// persists that on shutdown restores a window it cannot see or grab on the next launch,
/// with no way back short of deleting the file. Fitting therefore applies to every
/// placement rather than only to values that look wrong.
///
/// A window that is already wholly on the desktop is returned untouched, including one
/// deliberately spanning two adjacent displays — the point is to rescue placements that
/// cannot be reached, not to enforce one window per display. Anything else moves onto the
/// display it overlaps most, or, when it overlaps none, the display nearest its centre; its
/// size is capped to that work area and floored at [`MIN_WINDOW_SIZE`], and its position is
/// pulled in until the whole window is visible.
///
/// An empty `screens` means the backend cannot enumerate displays — Wayland, where a client
/// is not allowed to know or choose where its windows go — and `window` is returned as-is.
pub fn fit_window_rect_to_screens(screens: &[ScreenGeom], window: Rect) -> Rect {
    let usable: Vec<Rect> = screens
        .iter()
        .map(|s| s.work_area)
        .filter(|r| is_usable(*r))
        .collect();
    let Some(&first) = usable.first() else {
        return window;
    };
    let primary = screens
        .iter()
        .find(|s| s.is_primary && is_usable(s.work_area))
        .map_or(first, |s| s.work_area);

    // Coordinates that are not real numbers cannot be compared or clamped, so they name no
    // display and get the primary's geometry to start from.
    let mut want = window;
    if !want.size.x.is_finite() || !want.size.y.is_finite() {
        want.size = primary.size * 0.5;
    }
    if !want.pos.x.is_finite() || !want.pos.y.is_finite() {
        want.pos = primary.pos;
    }

    // A window already wholly on the desktop is left exactly where it is, including one
    // deliberately spanning two adjacent displays. Fitting exists to rescue a placement that
    // cannot be reached, not to enforce one window per display.
    if is_covered_by(&usable, want) {
        return want;
    }

    let area = usable
        .iter()
        .copied()
        .max_by(|a, b| {
            let (oa, ob) = (overlap_area(*a, want), overlap_area(*b, want));
            oa.total_cmp(&ob).then_with(|| {
                // No overlap anywhere leaves every candidate tied at zero; nearest centre
                // breaks the tie, so a window off the right edge lands on the right display.
                center_distance_sq(*b, want).total_cmp(&center_distance_sq(*a, want))
            })
        })
        .unwrap_or(primary);

    let size = dvec2(
        want.size.x.clamp(MIN_WINDOW_SIZE.x.min(area.size.x), area.size.x),
        want.size.y.clamp(MIN_WINDOW_SIZE.y.min(area.size.y), area.size.y),
    );
    let pos = dvec2(
        want.pos.x.clamp(area.pos.x, area.pos.x + area.size.x - size.x),
        want.pos.y.clamp(area.pos.y, area.pos.y + area.size.y - size.y),
    );
    Rect { pos, size }
}

/// Clamps a point into the work area of the display nearest to it, leaving room for a
/// window of at least [`MIN_WINDOW_SIZE`] to be visible from there.
///
/// A window origin can break creation on its own, before there is a finished rectangle to
/// fit: a coordinate out of the platform's integer range saturates when it reaches the
/// system call, and the sizing that follows is done relative to wherever the window landed.
/// Backends pin the origin through here first and fit the finished rectangle afterwards.
///
/// An empty `screens` returns the point unchanged, for the same reason
/// [`fit_window_rect_to_screens`] does.
#[allow(dead_code)] // not every window driver clamps yet
pub fn clamp_point_to_screens(screens: &[ScreenGeom], point: Vec2d) -> Vec2d {
    fit_window_rect_to_screens(
        screens,
        Rect {
            pos: point,
            size: dvec2(0.0, 0.0),
        },
    )
    .pos
}

/// The size a window falls back to when the requested one carries no usable information.
pub const DEFAULT_WINDOW_SIZE: Vec2d = Vec2d { x: 800.0, y: 600.0 };

/// The largest extent a window may be given.
///
/// A floor alone is not enough: a state file holding a huge number reaches the backend just as
/// readily as a zero, and an extent no renderer can back is as unusable as an empty one. 16384 is
/// the point past which drivers stop being able to render the surface at all — it is the smallest
/// `GL_MAX_TEXTURE_SIZE` and maximum viewport dimension in practical use — and it is far larger
/// than any real arrangement of displays, so nothing legitimate is clipped by it.
pub const MAX_WINDOW_SIZE: Vec2d = Vec2d { x: 16384.0, y: 16384.0 };

/// Reduces a *resize* request to an extent a windowing system can act on, or `None` when the
/// request carries no usable size at all.
///
/// Creating a window and resizing one need the same guard but answer a bad request differently.
/// A create has to produce a window regardless, so [`sanitize_window_geom`] substitutes
/// [`DEFAULT_WINDOW_SIZE`]; a resize has an existing, working window to leave alone, so a request
/// that says nothing is refused outright rather than turned into a size the caller never asked
/// for. `None` means "keep the window as it is, and say why".
#[allow(dead_code)] // not every window driver sanitizes resizes yet
pub fn sanitize_resize(size: Vec2d) -> Option<Vec2d> {
    if !(size.x.is_finite() && size.y.is_finite() && size.x >= 1.0 && size.y >= 1.0) {
        return None;
    }
    Some(dvec2(
        size.x.clamp(MIN_WINDOW_SIZE.x, MAX_WINDOW_SIZE.x),
        size.y.clamp(MIN_WINDOW_SIZE.y, MAX_WINDOW_SIZE.y),
    ))
}

/// Reduces a requested window size and position to values a windowing system can act on,
/// without needing to know anything about the attached displays.
///
/// This is the guard that has to hold everywhere, including the backends
/// [`fit_window_rect_to_screens`] cannot help: Wayland enumerates no displays for a client
/// and passes the size straight to `wl_egl_window_create`, which rejects a non-positive one;
/// X11 encodes width and height as unsigned 16-bit and answers a zero with a protocol error
/// that terminates the process by default. A saved `0`, a negative, or a `NaN` — all of which
/// a JSON state file can hold, and which `as i32` quietly turns into `0` — must therefore
/// never leave this function. Position is dropped rather than corrected when it is not a real
/// number: `None` means "the system places this window", which is always a safe answer.
pub fn sanitize_window_geom(position: Option<Vec2d>, size: Vec2d) -> (Option<Vec2d>, Vec2d) {
    // A non-positive extent carries no information about how big the window should be — it is
    // what a zeroed, truncated or minimized-window state file holds — so it gets the default
    // rather than the floor, which would restore a technically-visible 200x120 sliver. A small
    // positive size is a real request and is only raised to something grabbable.
    let size = if size.x.is_finite() && size.y.is_finite() && size.x > 0.0 && size.y > 0.0 {
        // Capped as well as floored: a saved size far past what any renderer can back is not a
        // window the app can start with. On Windows, macOS and X11 the fit against the attached
        // displays would cut it down anyway, but Wayland enumerates no displays, so without this
        // the raw number reaches `wl_egl_window_create` and `eglCreateWindowSurface`.
        dvec2(
            size.x.clamp(MIN_WINDOW_SIZE.x, MAX_WINDOW_SIZE.x),
            size.y.clamp(MIN_WINDOW_SIZE.y, MAX_WINDOW_SIZE.y),
        )
    } else {
        DEFAULT_WINDOW_SIZE
    };
    let position = position.filter(|p| p.x.is_finite() && p.y.is_finite());
    (position, size)
}

#[cfg(test)]
#[path = "screen_tests.rs"]
mod tests;

#[cfg(target_os = "linux")]
thread_local! {
    // Free screen APIs are called on the session's Cx thread. Each domain has
    // its own cache, filled by DirectDisplays rather than the host's statics.
    static HAL_DIRECT_SCREENS: std::cell::RefCell<Option<Vec<(String, ScreenGeom)>>> = const { std::cell::RefCell::new(None) };
    /// Native DPI / effective DPI of the direct desktop's window.
    static HAL_DIRECT_SCALE: std::cell::Cell<f64> = const { std::cell::Cell::new(1.0) };
}

/// Set from the direct desktop window's native and effective DPI factors whenever
/// the inventory arrives or that window's DPI override changes.
#[cfg(target_os = "linux")]
pub(crate) fn set_hal_direct_scale(scale: f64) {
    if scale.is_finite() && scale > 0.0 { HAL_DIRECT_SCALE.with(|f| f.set(scale)); }
}

#[cfg(target_os = "linux")]
pub(crate) fn set_hal_direct_screens(screens: Option<Vec<(String, ScreenGeom)>>) {
    HAL_DIRECT_SCREENS.with(|s| *s.borrow_mut() = screens);
}

#[cfg(target_os = "linux")]
pub fn linux_screen_names() -> Vec<String> {
    HAL_DIRECT_SCREENS.with(|s| s.borrow().as_ref().map_or_else(Vec::new, |s| s.iter().map(|(n, _)| n.clone()).collect()))
}
