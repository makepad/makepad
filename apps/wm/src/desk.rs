//! The desk: shared WM state, the animated tile container and its menu
//! overlay. Split from main.rs so the desk's script_mod! block can live in
//! its own module (one script_mod! per module).
//!
//! The look is Omarchy's, read from its source: gaps 5/10, a 2px square
//! border (focused = the theme's gradient along its angle, unfocused = a
//! grey wash), and hyprland's animation curves — windows easeOutQuint over
//! 379ms, border color over 539ms, a new window popping in from 87% over
//! 410ms, a closing one popping back out over 149ms while it fades.

use makepad_widgets::app_icon::AppIconDraw;
pub(crate) mod phone;
mod spaces;
pub mod frametrace;
pub use spaces::{trace_frames as spaces_trace, UNDERLAY_SECS};
use phone::{DrawPhoneApp, DrawWindowSurface, PhoneFrame};
use crate::mobile_surface::PhoneSurface;
use crate::device_shaders::{shadow_reach, SHADOW_REACH};
use crate::window_frame::{DrawWindowInside, DrawWindowShadow, WindowEdge, WindowFrame};
use crate::stereo::{DesktopView, DrawStereoLens, DrawStereoWindow, Optics, StereoParams, StereoView};
use std::collections::{HashMap, HashSet};

use makepad_widgets::*;
use makepad_widgets::{backdrop::{glass_footprint, BackdropCompositor}, gauss_view::GaussRoundedView};

use crate::clients::ClientSlot;
use makepad_app_host::ClientId;
use crate::layout::{LRect, WmLayout};
use crate::module_view::MpModuleView;
use crate::wayland_view::MpWaylandView;
use crate::run_view::{MpRunView, MpRunViewAction};
use crate::domain_view::MpDomainView;
use crate::tile::{draw_parts, TileHost};
use crate::desktop::{DesktopStyle, DrawDesktopChrome, DrawMacCaption, MacCaption, StyleTween};
use crate::shell::ui::ShellDraw;

#[allow(unused_imports)]
use crate::layout;

// ======================================================================
// Geometry (omarchy default/hypr/looknfeel.lua)
// ======================================================================

/// Gap around each window's own box. Two neighbours therefore sit
/// `2 * GAPS_IN` apart — 10px, the same as the outer gap.
pub const GAPS_IN: f64 = 5.0;
/// Gap from the desk edge (screen / bar) to a window box.
pub const GAPS_OUT: f64 = 10.0;
/// The gap the layout tree splits with: the visible distance between two
/// tiles, both halves of GAPS_IN.
pub const TILE_GAP: f64 = GAPS_IN * 2.0;
/// Border thickness, drawn just inside the window box (hard corners).
pub const BORDER_SIZE: f64 = 2.0;
/// Two raised edges and two points of face around the client.
const CLASSIC_FRAME: f64 = 4.0;
/// The blur the shell's glass (the dock and the surfaces that share its
/// snapshot) takes from `WmState::dock_backdrop`.
const SHELL_GLASS_LEVEL: f64 = 4.5;

/// The eight resize edges of a window rect, as `(rect, x, y)`.
fn resize_edges(r: Rect) -> [(Rect, i8, i8); 8] {
    use crate::shell::ui::rect;
    [
        (rect(r.pos.x, r.pos.y + 12.0, 5.0, (r.size.y - 24.0).max(0.0)), -1, 0),
        (rect(r.pos.x + r.size.x - 5.0, r.pos.y + 12.0, 5.0, (r.size.y - 24.0).max(0.0)), 1, 0),
        (rect(r.pos.x + 12.0, r.pos.y, (r.size.x - 24.0).max(0.0), 4.0), 0, -1),
        (rect(r.pos.x + 12.0, r.pos.y + r.size.y - 5.0, (r.size.x - 24.0).max(0.0), 5.0), 0, 1),
        (rect(r.pos.x, r.pos.y, 8.0, 8.0), -1, -1),
        (rect(r.pos.x + r.size.x - 8.0, r.pos.y, 8.0, 8.0), 1, -1),
        (rect(r.pos.x, r.pos.y + r.size.y - 12.0, 12.0, 12.0), -1, 1),
        (rect(r.pos.x + r.size.x - 12.0, r.pos.y + r.size.y - 12.0, 12.0, 12.0), 1, 1),
    ]
}

fn win11_button_rect(title: Rect, hit: ChromeHit) -> Rect {
    let slot = match hit {
        ChromeHit::Close => 1.0,
        ChromeHit::Maximize => 2.0,
        ChromeHit::Minimize => 3.0,
        _ => unreachable!(),
    };
    crate::shell::ui::rect(title.pos.x + title.size.x - slot * 46.0, title.pos.y, 46.0, title.size.y)
}

fn win11_caption(dark: bool, focus: f64) -> (Vec4f, Vec4f) {
    use crate::shell::rgb;
    let focus = focus.clamp(0.0, 1.0);
    if dark {
        (lerp_color(rgb(44,44,44), rgb(32,32,32), focus), lerp_color(rgb(138,138,138), rgb(255,255,255), focus))
    } else {
        (lerp_color(rgb(249,249,249), rgb(243,243,243), focus), lerp_color(rgb(112,112,112), rgb(26,26,26), focus))
    }
}

/// The classic caption bitmaps as `(x, y, w, h)` in the points of the 16 by 14
/// button, the same the Windows 2000 sheet draws (`caption_button`). Modern
/// scalable outline icons look wrong.
fn retro_glyph(hit: ChromeHit, restore: bool) -> &'static [(f64, f64, f64, f64)] {
    match hit {
        ChromeHit::Close => &[
            (4.0,3.0,2.0,1.0),(10.0,3.0,2.0,1.0),(5.0,4.0,2.0,1.0),(9.0,4.0,2.0,1.0),
            (6.0,5.0,4.0,1.0),(7.0,6.0,2.0,1.0),(6.0,7.0,4.0,1.0),
            (5.0,8.0,2.0,1.0),(9.0,8.0,2.0,1.0),(4.0,9.0,2.0,1.0),(10.0,9.0,2.0,1.0),
        ],
        ChromeHit::Minimize => &[(4.0,9.0,6.0,2.0)],
        ChromeHit::Maximize if restore => &[
            (5.0,2.0,6.0,2.0),(5.0,4.0,1.0,1.0),(10.0,4.0,1.0,4.0),(9.0,7.0,1.0,1.0),
            (3.0,5.0,6.0,2.0),(3.0,7.0,1.0,3.0),(8.0,7.0,1.0,3.0),(3.0,10.0,6.0,1.0),
        ],
        ChromeHit::Maximize => &[(3.0,2.0,9.0,2.0),(3.0,4.0,1.0,6.0),(11.0,4.0,1.0,6.0),(3.0,10.0,9.0,1.0)],
        _ => &[],
    }
}

fn draw_retro_caption(draw: &mut ShellDraw, cx: &mut Cx2d, button: Rect,
    hit: ChromeHit, pressed: bool, restore: bool, opacity: f32) {
    use crate::shell::{alpha, rgb, ui::rect};
    let at = button.pos + if pressed {dvec2(1.0,1.0)} else {dvec2(0.0,0.0)};
    let ink = alpha(rgb(0,0,0),opacity);
    for &(x,y,w,h) in retro_glyph(hit, restore) {
        draw.solid(cx,rect(at.x+x,at.y+y,w,h),ink);
    }
}
/// The tab strip a grouped tile wears, just inside its border — hyprland's
/// `group:groupbar:height`. It comes off the CHILD's rect, not the tile's,
/// so the strip never covers the window it is labelling.
pub const GROUPBAR_H: f64 = 20.0;
/// Side padding inside one tab, before its (middle-elided) title.
const TAB_PAD: f64 = 6.0;
/// The gutter between two tabs: one column of the strip's own base color.
const TAB_GUTTER: f64 = 1.0;

// ======================================================================
// Animation (omarchy default/hypr/looknfeel.lua, speeds are ds = 100ms)
// ======================================================================

/// windowsIn 4.1 easeOutQuint, style popin 87%.
const DUR_WINDOWS_IN: f64 = 0.41;
/// windowsOut 1.49 linear, style popin 87%.
const DUR_WINDOWS_OUT: f64 = 0.149;
/// fadeIn 1.73 almostLinear.
const DUR_FADE_IN: f64 = 0.173;
/// fadeOut 1.46 almostLinear.
const DUR_FADE_OUT: f64 = 0.146;
/// popin 87%: the scale a window opens from and closes to.
const POPIN_SCALE: f64 = 0.87;
/// A cubic bezier from (0,0) to (1,1) with hyprland's two control points,
/// evaluated as y(x): x is solved for the curve parameter first, exactly
/// like a CSS timing function.
pub fn bezier(p1x: f64, p1y: f64, p2x: f64, p2y: f64, x: f64) -> f64 {
    // The ends are exact: bisection would leave a rounding crumb there and
    // an animation must land ON its target, not a hair short of it.
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let curve = |a: f64, b: f64, u: f64| {
        let v = 1.0 - u;
        3.0 * v * v * u * a + 3.0 * v * u * u * b + u * u * u
    };
    // Bisection: monotone in u for the curves we use, and 24 halvings put
    // the solution well inside a pixel of any animation we drive with it.
    let (mut lo, mut hi) = (0.0f64, 1.0f64);
    for _ in 0..24 {
        let mid = 0.5 * (lo + hi);
        if curve(p1x, p2x, mid) < x {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    curve(p1y, p2y, 0.5 * (lo + hi))
}

/// hyprland's easeOutQuint bezier (0.23, 1, 0.32, 1).
pub fn ease_out_quint(t: f64) -> f64 {
    bezier(0.23, 1.0, 0.32, 1.0, t)
}

/// hyprland's almostLinear bezier (0.5, 0.5, 0.75, 1.0).
pub fn almost_linear(t: f64) -> f64 {
    bezier(0.5, 0.5, 0.75, 1.0, t)
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn lerp_color(a: Vec4f, b: Vec4f, t: f64) -> Vec4f {
    let t = t as f32;
    Vec4f {
        x: a.x + (b.x - a.x) * t,
        y: a.y + (b.y - a.y) * t,
        z: a.z + (b.z - a.z) * t,
        w: a.w + (b.w - a.w) * t,
    }
}

/// Snap position and size independently to physical pixels. Translating a
/// window must never change its framebuffer dimensions.
fn snap_to_device(r: Rect, dpi: f64) -> Rect {
    let dpi = dpi.max(1.0);
    let r = r.device_round(dpi);
    Rect { pos: r.pos, size: dvec2(r.size.x.max(1.0 / dpi), r.size.y.max(1.0 / dpi)) }
}

/// The chrome and app use the same physical-pixel grid.
fn snap_child_rect(r: Rect, dpi: f64) -> Rect {
    snap_to_device(r, dpi)
}

fn chrome_extent(inset: f64, title: f64) -> Vec2d {
    dvec2(inset * 2.0, inset * 2.0 + title)
}

#[derive(Clone, Copy)]
struct ShadowLayer {
    sigma: f32,
    y: f32,
    alpha: f32,
}

#[derive(Clone, Copy)]
struct WindowShadow {
    radius: f32,
    key: ShadowLayer,
    ambient: ShadowLayer,
    outline: f32,
    rim: f32,
}

impl WindowShadow {
    fn for_tile(style: &StyleTween, spanned: bool, maximized: bool, focus: f64) -> Option<Self> {
        if spanned || maximized { return None; }
        let radius = match style.target {
            DesktopStyle::Macos => 10.0,
            DesktopStyle::Windows => 8.0,
            _ => return None,
        };
        let mix = |lo, hi| lerp(lo, hi, focus.clamp(0.0, 1.0)) as f32;
        if style.target == DesktopStyle::Windows {
            return Some(Self {
                radius,
                key: ShadowLayer {
                    sigma: mix(13.0, 27.0),
                    y: mix(5.0, 16.0),
                    alpha: if style.dark { mix(0.20, 0.46) } else { mix(0.10, 0.24) },
                },
                ambient: ShadowLayer {
                    sigma: mix(3.0, 8.0),
                    y: mix(1.0, 3.0),
                    alpha: if style.dark { mix(0.14, 0.28) } else { mix(0.06, 0.12) },
                },
                outline: 0.0,
                rim: if style.dark { 0.10 } else { 0.14 },
            });
        }
        Some(Self {
            radius,
            key: ShadowLayer {
                sigma: mix(11.0, 26.0),
                y: mix(6.0, 20.0),
                alpha: if style.dark { mix(0.26, 0.58) } else { mix(0.15, 0.36) },
            },
            ambient: ShadowLayer {
                sigma: mix(3.5, 7.5),
                y: mix(1.0, 3.5),
                alpha: if style.dark { mix(0.18, 0.36) } else { mix(0.08, 0.16) },
            },
            outline: if style.dark { 0.82 } else { 0.14 },
            rim: if style.dark { mix(0.10, 0.20) } else { 0.45 },
        })
    }

    /// The key light has the larger footprint. Leave `reach` sigmas (`shadow_reach`) on every
    /// side of its shifted box, both for drawing and for backdrop reuse.
    fn bounds(&self, r: Rect, reach: f64) -> Rect {
        let pad = (reach * self.key.sigma as f64).ceil();
        let shift = self.key.y as f64;
        Rect { pos: r.pos - dvec2(pad, pad - shift), size: r.size + dvec2(2.0 * pad, 2.0 * pad) }
    }
}

fn fade_color(c: Vec4f, alpha: f64) -> Vec4f {
    Vec4f {
        w: c.w * alpha as f32,
        ..c
    }
}

/// The rounded-box mask is zero inside this inset, even at the corners.
/// Keep the four strips disjoint so a translucent shadow blends only once.
fn shadow_strips(window: Rect, bounds: Rect) -> [Rect; 4] {
    use crate::shell::ui::rect;
    let inset = 12.0;
    let middle = window.size.y - 2.0 * inset;
    if window.size.x <= 2.0 * inset || middle <= 0.0 {
        return [bounds, Rect::default(), Rect::default(), Rect::default()];
    }
    let outer = bounds.pos;
    let end = outer + bounds.size;
    let start = window.pos + dvec2(inset, inset);
    let stop = window.pos + window.size - dvec2(inset, inset);
    [
        rect(outer.x, outer.y, bounds.size.x, start.y - outer.y),
        rect(outer.x, stop.y, bounds.size.x, end.y - stop.y),
        rect(outer.x, start.y, start.x - outer.x, middle),
        rect(stop.x, start.y, end.x - stop.x, middle),
    ]
}

/// A square raised frame `width` points (2 or more) thick just inside `r`: two bevelled rings a
/// point thick around its `face`, the bottom and right edges owning their corners. Strips along
/// the edges that never overlap: nothing is drawn over the window inside.
fn raised_frame(r: Rect, width: f64, face: Vec4f, bevel: f32) -> [(Rect, Vec4f); 12] {
    use crate::shell::{rgb, ui::rect};
    let edge = |c: Vec4f| Vec4f { w: face.w, ..lerp_color(face, c, bevel as f64) };
    let rings = [
        (0.0, 1.0, edge(rgb(212, 208, 200)), edge(rgb(64, 64, 64))),
        (1.0, 1.0, edge(rgb(255, 255, 255)), edge(rgb(128, 128, 128))),
        (2.0, width - 2.0, face, face),
    ];
    let mut strips = [(Rect::default(), face); 12];
    for (strips, (inset, w, light, shade)) in strips.chunks_exact_mut(4).zip(rings) {
        let (x, y) = (r.pos.x + inset, r.pos.y + inset);
        let (sx, sy) = (r.size.x - 2.0 * inset, r.size.y - 2.0 * inset);
        strips.copy_from_slice(&[
            (rect(x, y, sx - w, w), light),
            (rect(x, y + w, w, sy - 2.0 * w), light),
            (rect(x, y + sy - w, sx, w), shade),
            (rect(x + sx - w, y, w, sy - w), shade),
        ]);
    }
    strips
}

/// The starting wash's alpha while the arriving content fades in over it.
///
/// The naive complement (`glass * (1 - arrival)`) FLICKERS: the two layers
/// stack, so the wallpaper still visible through the pair is
/// `(1 - wash) * (1 - arrival)`, which at `arrival = 0.5` is 0.28 against
/// 0.12 at either end — the tile blooms BRIGHTER halfway through the
/// crossfade than it is before or after, and over a bright wallpaper that
/// reads as a flash (measured: a terminal opening went 33 → 42 → 35 mean
/// luma, a browser 33 → 37 → 17).
///
/// Coverage must stay put instead. The content lands over the wash, so the
/// pair covers `arrival + wash * (1 - arrival)`; holding that at `glass`
/// gives `wash = glass * (1 - arrival) / (1 - glass * arrival)` — the wash
/// retreats exactly as fast as the content fills in, never faster. It still
/// starts at `glass` and still reaches 0 at `arrival = 1`, so the ends are
/// unchanged; only the middle stops leaking.
fn wash_alpha(glass: f32, arrival: f32) -> f32 {
    let arrival = arrival.clamp(0.0, 1.0);
    let glass = glass.clamp(0.0, 1.0);
    let denom = 1.0 - glass * arrival;
    if denom <= 1.0e-4 {
        return 0.0;
    }
    (glass * (1.0 - arrival) / denom).clamp(0.0, 1.0)
}

/// Split a tile's interior into (tab strip, child). A grouped leaf gives
/// `GROUPBAR_H` at the top to the strip and the rest to the child; anything
/// else hands the whole interior back. Capped at a third of the tile so a
/// very short tile still shows some of its window.
fn split_groupbar(inner: Rect, grouped: bool) -> (Option<Rect>, Rect) {
    let h = if grouped {
        GROUPBAR_H.min((inner.size.y / 3.0).floor())
    } else {
        0.0
    };
    if h < 1.0 {
        return (None, inner);
    }
    (
        Some(Rect {
            pos: inner.pos,
            size: dvec2(inner.size.x, h),
        }),
        Rect {
            pos: dvec2(inner.pos.x, inner.pos.y + h),
            size: dvec2(inner.size.x, inner.size.y - h),
        },
    )
}

/// Tab `i` of `n`, laid out in equal widths across a strip `w` wide.
/// Computed from the two edges rather than from a width so rounding can
/// never open a seam: tab i ends exactly where tab i+1 starts.
fn tab_span(w: f64, i: usize, n: usize) -> (f64, f64) {
    let n = n.max(1) as f64;
    let x0 = (w * i as f64 / n).floor();
    let x1 = (w * (i + 1) as f64 / n).floor();
    (x0, x1.max(x0))
}

/// `keep` characters of `chars`, head and tail, around one ellipsis. The
/// head gets the odd character — a title reads from the left.
fn join_middle(chars: &[char], keep: usize) -> String {
    let keep = keep.min(chars.len());
    let head = keep.div_ceil(2);
    let tail = keep - head;
    let mut out: String = chars[..head].iter().collect();
    out.push('\u{2026}');
    out.extend(chars[chars.len() - tail..].iter());
    out
}

/// Has a press that started on a tab travelled far enough to stop being a
/// tab click and become a tear-out drag?
fn tab_press_escaped(start: Vec2d, abs: Vec2d) -> bool {
    (abs.x - start.x).abs() >= TAB_TEAR_THRESHOLD || (abs.y - start.y).abs() >= TAB_TEAR_THRESHOLD
}

/// Middle ellipsis: "terminal — ~/makepad/apps" keeps both the app and where
/// it is, which a right-elide would throw away. `width` measures a
/// candidate, so the choice of cut is testable without a font.
fn elide_middle(s: &str, max_w: f64, mut width: impl FnMut(&str) -> f64) -> String {
    if s.is_empty() || width(s) <= max_w {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    // Binary search the largest surviving character count that still fits.
    let (mut lo, mut hi, mut best) = (0usize, chars.len().saturating_sub(1), None);
    while lo <= hi {
        let mid = (lo + hi) / 2;
        let candidate = join_middle(&chars, mid);
        if width(&candidate) <= max_w {
            best = Some(candidate);
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    best.unwrap_or_default()
}

/// The back-to-front draw order `WmDesk::draw_walk`'s three loops compose:
/// closing tiles, then everything else `rects()` returned that is not a
/// preview, then previews on top. Pure (no `Cx`) so the composition itself
/// is unit-testable; `zorder` stores the result and `handle_event`
/// dispatches its reverse. `previews` stays a whole client list rather
/// than a predicate so a client that is both closing AND (implausibly) a
/// preview still ends up counted once, in the preview group.
/// How long a window stays unseen before its child is told.
const HIDE_AFTER_SECS: f64 = 0.4;

#[derive(Default)]
struct Visibility {
    hidden: bool,
    unseen_since: Option<f64>,
}

/// In how many seconds the soonest window still to hide is past [`HIDE_AFTER_SECS`]: None when
/// none waits for it.
fn next_hide_check<'a>(visibility: impl Iterator<Item = &'a Visibility>, now: f64) -> Option<f64> {
    visibility.filter(|v| !v.hidden).filter_map(|v| v.unseen_since).map(|since| since + HIDE_AFTER_SECS - now).filter(|left| *left > 0.0).reduce(f64::min)
}

/// `inner` lies within `outer` (a sliver of tolerance for rounding).
fn lrect_contains(outer: LRect, inner: LRect) -> bool {
    const EPS: f64 = 0.5;
    inner.x >= outer.x - EPS && inner.y >= outer.y - EPS
        && inner.x + inner.w <= outer.x + outer.w + EPS && inner.y + inner.h <= outer.y + outer.h + EPS
}

/// Is `me` fully covered by the union of `over` (the windows drawn above it)? A window
/// partly visible is not: it keeps getting frames.
fn covered_by_union(me: LRect, over: &[LRect]) -> bool {
    visible_parts(WmDesk::lrect_to_rect(me), over.iter().map(|r| WmDesk::lrect_to_rect(*r)), 0.5).is_empty()
}

/// What still shows of `me` under the rects `over`, as disjoint rects: each of `over` cuts the
/// parts it meets into the strips above, below, left and right of it. Strips no thicker than `eps`
/// are left out. Past `PARTS_MAX` parts the rect around them stands for them all: more than what
/// shows, never less.
pub(crate) fn visible_parts(me: Rect, over: impl IntoIterator<Item = Rect>, eps: f64) -> Vec<Rect> {
    const PARTS_MAX: usize = 32;
    let span = |x0: f64, y0: f64, x1: f64, y1: f64| Rect { pos: dvec2(x0, y0), size: dvec2(x1 - x0, y1 - y0) };
    let mut parts = vec![me];
    for o in over {
        let (o0, o1) = (o.pos, o.pos + o.size);
        let mut next = Vec::with_capacity(parts.len() + 3);
        for r in parts {
            let (r0, r1) = (r.pos, r.pos + r.size);
            let (x0, y0, x1, y1) = (o0.x.max(r0.x), o0.y.max(r0.y), o1.x.min(r1.x), o1.y.min(r1.y));
            if x1 <= x0 || y1 <= y0 {
                next.push(r);
                continue;
            }
            if y0 - r0.y > eps { next.push(span(r0.x, r0.y, r1.x, y0)); }
            if r1.y - y1 > eps { next.push(span(r0.x, y1, r1.x, r1.y)); }
            if x0 - r0.x > eps { next.push(span(r0.x, y0, x0, y1)); }
            if r1.x - x1 > eps { next.push(span(x1, y0, r1.x, y1)); }
        }
        if next.len() > PARTS_MAX {
            let around = next.iter().fold((dvec2(f64::MAX, f64::MAX), dvec2(f64::MIN, f64::MIN)), |(lo, hi), r| {
                let end = r.pos + r.size;
                (dvec2(lo.x.min(r.pos.x), lo.y.min(r.pos.y)), dvec2(hi.x.max(end.x), hi.y.max(end.y)))
            });
            next = vec![span(around.0.x, around.0.y, around.1.x, around.1.y)];
        }
        parts = next;
        if parts.is_empty() { break; }
    }
    parts
}

/// The whole device pixels inside `r`, if there are any.
pub(crate) fn whole_pixels(r: Rect, dpi: f64) -> Option<Rect> {
    let inward = |lo: f64, hi: f64| (((lo * dpi) - 0.01).ceil() / dpi, ((hi * dpi) + 0.01).floor() / dpi);
    let ((x0, x1), (y0, y1)) = (inward(r.pos.x, r.pos.x + r.size.x), inward(r.pos.y, r.pos.y + r.size.y));
    (x1 > x0 && y1 > y0).then(|| Rect { pos: dvec2(x0, y0), size: dvec2(x1 - x0, y1 - y0) })
}

/// The apps known to fill every pixel of all their windows. A client does not tell the desk that
/// its window is see-through, and some are (the terminal, the AI hub's flyout): what lies under any
/// other app is drawn.
fn fills_its_window(app: &str) -> bool {
    matches!(app, "browser" | "settings" | "dso")
}

fn compose_zorder(closing: &[ClientId], rest: &[ClientId], previews: &[ClientId]) -> Vec<ClientId> {
    closing
        .iter()
        .copied()
        .chain(rest.iter().copied().filter(|c| !previews.contains(c)))
        .chain(previews.iter().copied())
        .collect()
}

// ======================================================================
// Shared WM state (App owns it; WmDesk reads it through Scope)
// ======================================================================

/// The window border colors, resolved from the theme.splash source.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BorderTheme {
    /// Focused: the gradient's first stop.
    pub active: Vec4f,
    /// Focused: the second stop (equal to `active` for a solid border).
    pub active_end: Vec4f,
    /// Gradient angle in degrees, hyprland's screen-space convention:
    /// 0 = left→right, 90 = top→bottom (45 therefore runs down-right,
    /// which is what the reference desktop shows).
    pub angle: f32,
    /// Unfocused: one grey wash over the wallpaper.
    pub inactive: Vec4f,
}

impl BorderTheme {
    fn stop(s: makepad_shell_kit::theme::Stop) -> Vec4f {
        Vec4f {
            x: s.rgb.r as f32 / 255.0,
            y: s.rgb.g as f32 / 255.0,
            z: s.rgb.b as f32 / 255.0,
            w: s.alpha as f32,
        }
    }

    /// Read the border keys out of a theme.splash source.
    pub fn from_theme_source(source: &str) -> Self {
        let (active, inactive) = makepad_shell_kit::theme::scan_borders(source);
        Self {
            active: Self::stop(active.start),
            active_end: Self::stop(active.end),
            angle: active.angle as f32,
            inactive: Self::stop(inactive),
        }
    }
}

impl Default for BorderTheme {
    fn default() -> Self {
        Self::from_theme_source("")
    }
}

pub struct WmState {
    pub snap: crate::snap::SnapState,
    pub shot: crate::screenshot::Shot,
    pub phone: crate::mobile::PhoneState,
    pub style: StyleTween,
    /// The dock's auto-hide: whether it is on, and where the slide is.
    pub dock_autohide: crate::dock_autohide::DockAutohide,
    /// The macOS Control Center is up: it blurs what is under it.
    pub control_center_open: bool,
    pub dock_backdrop: Option<gauss_view::GaussBlurSnapshot>,
    /// The procedural background's focus and lighting.
    pub backdrop: crate::backdrop::Env,
    /// One layout per physical screen (a single `""` entry covering the
    /// desk off the multi-screen Linux direct desktop, which is today's WM).
    pub screens: crate::screens::ScreenSet,
    /// The physical screens as last read from the platform (App refreshes
    /// it on WindowGeomChange and the tick); `sync_screens` clips them to
    /// the desk every time the desk rect may have moved.
    pub screen_source: ScreenSource,
    /// Drag from behind: the deferred raise of a pressed background window.
    pub behind: crate::behind::Behind,
    /// Layout time-scrub: the ring of past arrangements and a scrub in progress.
    pub history: crate::history::History,
    /// The spaces' own presentation: slides, the strip, the cheat sheet.
    pub spaces: crate::spaces::Ui,
    /// VR mode (`crate::stereo`): on/off, its source screen, depths, look.
    pub vr: crate::stereo::VrState,
    /// The (rects, main) the screen set was last reconciled to.
    pub screen_key: (Vec<(String, LRect)>, Option<String>),
    /// The physical screens (names, unclipped geoms, main) the set was
    /// last reconciled to: a change of the desk clip alone is not one.
    pub screen_phys: (Vec<String>, Vec<LRect>, Option<String>),
    /// Set when `sync_screens` reconciled (possibly from the desk draw);
    /// App drains it on the next event to refresh the bar and cancel a
    /// drag whose screen index may have shifted.
    pub screens_changed: bool,
    /// Where each tile's child window (its framebuffer's origin) was last
    /// laid out, settled, in desk coordinates: what `WmEvent::Screens`
    /// translates the screens by.
    pub tile_origins: HashMap<ClientId, LRect>,
    /// The `WmEvent::Screens` each client was last sent, so it is only
    /// sent again when it changes.
    pub screens_sent: HashMap<ClientId, makepad_wm_api::WmEvent>,
    /// A desk draw ran (screens or tiles may have moved): App re-derives
    /// every client's `WmEvent::Screens` on the next event.
    pub screens_dirty: bool,
    pub clients: HashMap<ClientId, ClientSlot>,
    pub hub_port: u16,
    pub theme_name: String,
    pub term_env: String,
    /// The theme accent — menu highlights, not the window border.
    pub accent: Vec4f,
    pub borders: BorderTheme,
    /// The gap the layout splits with: tile to tile (2 * gaps_in).
    pub gap: f64,
    /// The gap from the desk edge to the outermost tiles (gaps_out).
    pub gaps_out: f64,
    /// The clients a drag is currently moving/resizing — one for a
    /// SUPER+drag, both sides of the split for a divider drag in the gap.
    /// `WmDesk` reads this to skip the tile's layout spring for exactly
    /// those clients: a drag moves 1:1 with the pointer — the spring is for
    /// LAYOUT changes (a new window, a space switch, a shortcut), not for a
    /// drag, which already delivers a new rect every frame and would
    /// otherwise retarget the spring each time, so the drawn quad chases
    /// lagging positions it never quite reaches — a size that "wobbles" by a device pixel as the two ends
    /// of that lag round independently, and a child texture sampled at a
    /// quad size that keeps missing the swapchain's true resolution
    /// (blur/shimmer). See `WmDesk::draw_walk`'s sync loop.
    pub dragging: Vec<ClientId>,
    /// An edge, divider or SUPER+right-button drag is resizing windows: their apps get
    /// each new size, one per frame, and draw into frames with room to grow (app_host
    /// `HostedApp::set_live_resize`). Set by the WM before each draw.
    pub live_resize: bool,
    /// The tile a SHIFT-drag is hovering, so the desk can paint its ring in
    /// the accent: dropping here makes the dragged window a TAB of this
    /// tile instead of swapping the two.
    pub drop_hint: Option<ClientId>,
    /// The AI pane is mid-slide: the desk's rect narrows or widens every
    /// frame, and every tile snaps to the layout like a dragged one — a
    /// tween on top of the slide would lag it (see `dragging`).
    pub pane_sliding: bool,
    /// The service client whose tray dropdown is open (`dropdown.rs`): a float drawn bare, above
    /// the windows, and in no dock.
    pub dropdown_client: Option<ClientId>,
    /// What the shell surfaces may offer to launch (apps.rs): the linked
    /// modules, and the checkout's apps where this build hosts processes.
    pub launchable: crate::apps::Launchable,
    /// Reduce Transparency / Reduce Motion (desktop.rs `Accessibility`).
    pub accessibility: crate::desktop::Accessibility,
}

/// What the platform says about the screens. `per_screen` false (not the
/// Linux direct backend, or the gallery) keeps the single `""` desk.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScreenSource {
    pub per_screen: bool,
    pub names: Vec<String>,
    pub geoms: Vec<LRect>,
    /// The connector of the screen whose `is_primary` is set.
    pub main_name: Option<String>,
    pub generation: u64,
}

impl WmState {
    /// What a maximised window leaves at the bottom for the floating dock:
    /// none while the dock auto-hides (it overlays windows when it shows).
    pub fn shelf_reserve(&self) -> f64 {
        self.dock_autohide.reserve(self.style.shelf_reserve())
    }
    /// The dock hides itself in the style that has a floating dock.
    pub fn dock_autohides(&self) -> bool {
        self.dock_autohide.enabled && self.style.target == crate::desktop::DesktopStyle::Macos
    }
    /// Several screens, each tiling on its own (not the single `""` desk).
    pub fn per_screen(&self) -> bool {
        self.screens.is_named()
    }

    /// Screen `i`'s layout.
    pub fn layout_at(&self, i: usize) -> &WmLayout {
        &self.screens.screens[i].layout
    }

    pub fn layout_at_mut(&mut self, i: usize) -> &mut WmLayout {
        &mut self.screens.screens[i].layout
    }

    /// The layout holding `client`: the active one when no screen does.
    pub fn layout_of(&self, client: ClientId) -> &WmLayout {
        let i = self.screens.screen_of(client).unwrap_or(self.screens.active);
        &self.screens.screens[i].layout
    }

    pub fn layout_of_mut(&mut self, client: ClientId) -> &mut WmLayout {
        let i = self.screens.screen_of(client).unwrap_or(self.screens.active);
        &mut self.screens.screens[i].layout
    }

    /// The shown span under `(x, y)`: its client and home screen (never
    /// in a mobile style, which draws no spans).
    pub fn span_at(&self, x: f64, y: f64) -> Option<(ClientId, usize)> {
        if self.style.target.mobile() {
            return None;
        }
        self.screens.span_at(x, y)
    }

    /// The live screen under `(x, y)` (the nearest one outside them all),
    /// the active one when there is only one or in a mobile style.
    pub fn screen_under(&self, x: f64, y: f64) -> usize {
        // A mobile style shows the active layout across the whole desk.
        if self.style.target.mobile() {
            return self.screens.active;
        }
        let live = self.screens.live_count();
        let rects: Vec<LRect> = self.screens.screens[..live].iter().map(|s| s.rect).collect();
        crate::screens::screen_at(&rects, x, y).unwrap_or(self.screens.active)
    }

    /// Bring the screen set in line with `screen_source` clipped to `desk`
    /// (the desk widget's current rect). Off the multi-screen desktop this
    /// only records the desk rect on the single `""` entry, so the WM keeps
    /// today's single-desk behaviour; otherwise it reconciles when the
    /// clipped rects or the main screen changed, or when a pending screen's
    /// removal debounce has run out (so the removal expires); the same
    /// input during the debounce is no reconcile. True (and
    /// `screens_changed` set) when the reconcile changed something. Cheap
    /// when nothing changed: one clip per screen and a Vec compare.
    pub fn sync_screens(&mut self, desk: LRect, now: f64) -> bool {
        if desk.w <= 1.0 {
            return false;
        }
        let src = &self.screen_source;
        let new = crate::screens::screen_rects_for(
            src.per_screen,
            self.screens.is_named(),
            &src.names,
            &src.geoms,
            desk,
        );
        if new.is_empty() {
            return false;
        }
        if !self.screens.is_named() && new.len() == 1 && new[0].0.is_empty() {
            self.screens.screens[0].rect = desk;
            self.screen_key = (new, None);
            return false;
        }
        let pending = self.screens.live_count() < self.screens.screens.len();
        let same_phys = src.names == self.screen_phys.0
            && src.geoms == self.screen_phys.1
            && src.main_name == self.screen_phys.2;
        let key = (new, src.main_name.clone());
        if same_phys && self.screens.is_named() {
            // Nothing moved: done, unless a pending screen's debounce just
            // ran out (it only expires inside reconcile).
            if key == self.screen_key && !(pending && self.screens.removal_due(now)) {
                return false;
            }
            // Only the desk clip moved (the AI pane sliding): new rects in
            // place, no window moved or fitted.
            if !pending && self.screens.set_clip(&key.0) {
                self.screen_key = key;
                return false;
            }
        }
        let live_before = self.live_screens();
        self.screen_phys = (src.names.clone(), src.geoms.clone(), src.main_name.clone());
        let reserved = self.style.reserved_height();
        let changed = self.screens.reconcile(
            &key.0,
            key.1.as_deref(),
            now,
            self.gap,
            reserved,
            self.gaps_out,
        );
        // A screen that just appeared has a fresh layout: give it the
        // style's presentation (desktop-style windows or tiles).
        // (A true Fullscreen from the single desk became a span of its
        // screen inside `reconcile`, see `ScreenSet::normalize_spans`.)
        let floating = self.style.target.floating();
        let shelf_reserve = self.shelf_reserve();
        for s in &mut self.screens.screens {
            s.layout.desktop.enabled = floating;
            s.layout.desktop.shelf_reserve = shelf_reserve;
        }
        self.screen_key = key;
        let live_after = self.live_screens();
        if live_after != live_before {
            let list: Vec<String> = live_after
                .iter()
                .map(|(n, r)| format!("{} {},{} {}x{}", n, r.x, r.y, r.w, r.h))
                .collect();
            log!(
                "wm: screens [{}] active={} main={}",
                list.join(", "),
                self.screens.active,
                self.screens.main
            );
        }
        // An idempotent reconcile is no change: no drag is cancelled, no
        // full redraw.
        if changed {
            self.screens_changed = true;
        }
        changed
    }

    fn live_screens(&self) -> Vec<(String, LRect)> {
        self.screens.screens[..self.screens.live_count()]
            .iter()
            .map(|s| (s.name.clone(), s.rect))
            .collect()
    }

    /// The windows the dock or taskbar lists: every live screen's shown
    /// windows (`ScreenSet::shown_clients`), so the one dock on the main
    /// screen reaches a window on any screen; in a mobile style (one
    /// layout shown) the active screen's only.
    pub fn dock_clients(&self) -> Vec<ClientId> {
        if self.style.target.mobile() {
            let l = self.layout();
            return l.clients_on(l.active);
        }
        self.screens.shown_clients().into_iter().filter(|c| Some(*c) != self.dropdown_client).collect()
    }

    /// The active screen's layout: where new windows, workspace keys and
    /// the focused window live.
    pub fn layout(&self) -> &WmLayout {
        self.screens.active_layout()
    }

    pub fn layout_mut(&mut self) -> &mut WmLayout {
        self.screens.active_layout_mut()
    }

    pub fn focused_terminal_cwd(&self) -> Option<std::path::PathBuf> {
        let focus = self.layout().focused_client()?;
        let slot = self.clients.get(&focus)?;
        if slot.app == "terminal" {
            slot.pwd.clone()
        } else {
            None
        }
    }
}

// ======================================================================
// The desk: animated tiles hosting run views
// ======================================================================

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    // The stops and the angle come from the theme through BorderTheme and
    // are set per tile in Rust (they animate with focus), so the shader's
    // own defaults stay plain literals — a theme writing `45` instead of
    // `45.0` would otherwise type the instance as an int and the shader
    // would not compile.
    /** The tile focus border: a hard square ring carrying the two-stop
     * gradient (Hyprland's axis convention), fed per tile from BorderTheme
     * and animated with focus. */
    set_type_default() do #(DrawTileBorder::script_shader(vm)) {
        ..mod.draw.DrawQuad
        /** gradient start color */
        color: #7aa2f7
        /** gradient end color */
        color_end: #7aa2f7
        /** gradient axis in degrees clockwise 0..360 step 15 */
        angle: 0.0
        /** ring thickness in pixels 1..8 step 0.5 */
        border_size: 2.0
        // A hard square ring, measured straight off the quad edges. NOT an
        // Sdf2d box + stroke: with radius 0 that box has no interior
        // distance (it saturates at 0), so the stroke floods the whole
        // tile — which only showed wherever the child did not cover it.
        pixel: fn() {
            let p = self.pos * self.rect_size
            let bs = self.border_size
            let d = min(min(p.x, p.y), min(self.rect_size.x - p.x, self.rect_size.y - p.y))
            // Inside the ring: nearly all of the tile.
            if d >= bs + 0.5 { return vec4(0.0) }
            let cov = clamp((bs - d) * /**edge sharpness 1..8 step 0.5*/ 3.0 + 0.5, 0.0, 1.0)
            // Hyprland's gradient axis: degrees clockwise in screen space,
            // 0 = left→right, 90 = top→bottom (45 runs down-right).
            let rad = self.angle * 0.017453292
            let dir = vec2(cos(rad), sin(rad))
            let half = self.rect_size * 0.5
            let extent = max(abs(dir.x) * half.x + abs(dir.y) * half.y, 0.001)
            let t = clamp(0.5 + dot(p - half, dir) / (2.0 * extent), 0.0, 1.0)
            let c = mix(self.color, self.color_end, t)
            let a = c.w * cov
            return vec4(c.rgb * a, a)
        }
    }

    // The panel a tile shows before its child has a frame: translucent,
    // so the wallpaper reads through exactly like the running window.
    set_type_default() do #(DrawTilePanel::script_shader(vm)) {
        ..mod.draw.DrawQuad
        color: mod.wm_theme.background
        alpha: 0.88
        pixel: fn() {
            return vec4(self.color.rgb * self.alpha, self.alpha)
        }
    }

    set_type_default() do #(DrawMenuBg::script_shader(vm)) {
        ..mod.draw.DrawQuad
        color: mod.wm_theme.background
        border_color: mod.wm_theme.active_border
        pixel: fn() {
            let p = self.pos * self.rect_size
            let d = min(min(p.x, p.y), min(self.rect_size.x - p.x, self.rect_size.y - p.y))
            let line = clamp((1.0 - d) * 3.0 + 0.5, 0.0, 1.0)
            let c = mix(vec4(self.color.rgb, 0.98), vec4(self.border_color.rgb, 1.0), line)
            return vec4(c.rgb * c.w, c.w)
        }
    }

    // A selected menu row: foreground at 0.08, hard corners.
    set_type_default() do #(DrawMenuRow::script_shader(vm)) {
        ..mod.draw.DrawQuad
        color: mod.wm_theme.foreground
        pixel: fn() {
            return vec4(self.color.rgb * self.color.w, self.color.w)
        }
    }

    // One tab of a grouped tile's strip: a flat premultiplied fill. The
    // color is set per tab in Rust (active = the theme's active border,
    // inactive = the grey wash at a lower alpha), so this default is just
    // a placeholder.
    set_type_default() do #(DrawGroupTab::script_shader(vm)) {
        ..mod.draw.DrawQuad
        color: mod.wm_theme.darker_background
        pixel: fn() {
            return vec4(self.color.rgb * self.color.w, self.color.w)
        }
    }

    // A hairline under the search field.
    set_type_default() do #(DrawMenuLine::script_shader(vm)) {
        ..mod.draw.DrawQuad
        color: mod.wm_theme.lighter_background
        pixel: fn() {
            return vec4(self.color.rgb * self.color.w, self.color.w)
        }
    }

    mod.widgets.WmDeskBase = #(WmDesk::register_widget(vm))
    mod.widgets.WmDesk = set_type_default() do mod.widgets.WmDeskBase {
        width: Fill
        height: Fill
        draw_shadow +: {}
        terminal_glass: WmTerminalGlass {}
        terminal_surface: WmTerminalSurface {}
        menu_text_color: mod.wm_theme.foreground
        menu_dim_color: mod.wm_theme.dark_foreground
        // The active tab is filled with the active border color, so its
        // label is written in the background color to stay readable.
        tab_fg_active: mod.wm_theme.background
        tab_fg_inactive: mod.wm_theme.foreground
        tab_strip_color: mod.wm_theme.darker_background
        chrome +: {}
        mac_caption +: {}
        draw_vr +: {}
        draw_vr_lens +: {}
        draw_vr_marker +: {}
        phone_ui +: {}
        draw_phone +: {}
        window_surface +: {}
        window_inside +: {}
        shell_draw +: {
            text.text_style: theme.font_regular
            text_bold.text_style: theme.font_bold
        }
        draw_border +: {}
        draw_panel +: {}
        draw_tab +: {}
        draw_tab_text +: {
            text_style: theme.font_code
            text_style.font_size: 8.5
            color: mod.wm_theme.foreground
        }
        draw_menu_bg +: {}
        draw_menu_row +: {}
        draw_menu_line +: {}
        draw_menu_text +: {
            text_style: theme.font_code
            text_style.font_size: 9.5
            color: mod.wm_theme.foreground
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
struct DrawTileBorder {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    color: Vec4f,
    #[live]
    color_end: Vec4f,
    #[live(45.0)]
    angle: f32,
    #[live(2.0)]
    border_size: f32,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
struct DrawTilePanel {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    color: Vec4f,
    #[live(0.55)]
    alpha: f32,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
struct DrawGroupTab {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    color: Vec4f,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
struct DrawMenuBg {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    color: Vec4f,
    #[live]
    border_color: Vec4f,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
struct DrawMenuRow {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    color: Vec4f,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
struct DrawMenuLine {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    color: Vec4f,
}

/// Per-tile animation state. The quad tweens toward the layout target on
/// hyprland's curves; the child is always configured at the target
/// (resize-sync design), so only the presented quad moves.
struct TileAnim {
    /// The moving rect: a critically damped spring (`crate::motion`) toward
    /// the layout target, so an interrupted move bends into the new one.
    pos: crate::motion::SpringRect,
    /// How far the current move started from its target: its progress is
    /// measured against it.
    span: f64,
    /// Where the current move lands.
    target: LRect,
    /// The drawn rect.
    cur: LRect,
    /// Opening: 0..1 popin from 87% + fade in.
    open_t: f64,
    /// Closing: 0..1 popin back to 87% + fade out, then the tile goes.
    close_t: Option<f64>,
    /// Border color: 0 = inactive, 1 = focused.
    focus: f64,
    focus_target: f64,
}

impl TileAnim {
    fn new(rect: LRect, focused: bool) -> Self {
        Self {
            pos: crate::motion::SpringRect::at(rect),
            span: 0.0,
            target: rect,
            cur: rect,
            open_t: 0.0,
            close_t: None,
            focus: if focused { 1.0 } else { 0.0 },
            focus_target: if focused { 1.0 } else { 0.0 },
        }
    }

    /// A tile that must appear ALREADY THERE. A group tab switch reveals a
    /// window that has been running behind the strip all along, and a space
    /// switch reveals a whole desktop that was there already: they get none
    /// of the new-window popin, full size and full opacity from the first
    /// frame. (`new` leaves the move finished already; only the open channel
    /// has to be wound forward.)
    fn settled(rect: LRect, focused: bool) -> Self {
        Self {
            open_t: 1.0,
            ..Self::new(rect, focused)
        }
    }

    fn retarget(&mut self, target: LRect) {
        if self.target == target {
            return;
        }
        self.pos.retarget(target);
        self.target = target;
        self.span = self.pos.distance();
    }

    /// Move straight to `target`, no animation — a pointer drag's own
    /// per-frame rect update. A retarget every drag frame would leave `cur`
    /// perpetually chasing a moving target, never quite arriving; this is
    /// the 1:1 drag instead of the layout motion.
    fn snap_to(&mut self, target: LRect) {
        self.pos.snap(target);
        self.target = target;
        self.cur = target;
        self.span = 0.0;
    }

    /// The rect is still moving.
    fn moving(&self) -> bool {
        !self.pos.settled()
    }

    /// 0..1: how much of the current move is done (1 when at rest).
    fn move_t(&self) -> f64 {
        if self.pos.settled() || self.span <= 0.0 {
            1.0
        } else {
            (1.0 - self.pos.distance() / self.span).clamp(0.0, 1.0)
        }
    }

    /// Advance every channel; true while anything is still moving.
    fn step(&mut self, dt: f64) -> bool {
        let mut busy = self.pos.step(dt);
        self.cur = self.pos.rect();
        if self.open_t < 1.0 && self.close_t.is_none() {
            self.open_t = (self.open_t + dt / DUR_WINDOWS_IN).min(1.0);
            busy = true;
        }
        if let Some(close_t) = self.close_t.as_mut() {
            *close_t = (*close_t + dt / DUR_WINDOWS_OUT).min(1.0);
            busy = true;
        }
        // The focus ring SNAPS. Omarchy crossfades it over 539ms
        // (looknfeel.lua:75 `border speed 5.39`), but a focus rect that
        // takes half a second to catch up reads as lag, so this one is a
        // deliberate deviation: instant, like the menu selection.
        self.focus = self.focus_target;
        busy
    }

    /// Scale + alpha of the popin, opening or closing.
    fn popin(&self) -> (f64, f64) {
        if let Some(close_t) = self.close_t {
            // Hyprland's popin close, verbatim (WindowAnimationController
            // applyPopin + renderSnapshot): the FROZEN snapshot stretched
            // into a box shrinking to 87% centered, 149ms LINEAR, while
            // fadeOut runs 146ms almostLinear — the fade dominates, the
            // pop stays subtle. The freeze is what makes it read clean.
            let scale = lerp(1.0, POPIN_SCALE, close_t);
            let fade = 1.0 - almost_linear((close_t * DUR_WINDOWS_OUT / DUR_FADE_OUT).min(1.0));
            (scale, fade)
        } else if self.open_t < 1.0 {
            let scale = lerp(POPIN_SCALE, 1.0, ease_out_quint(self.open_t));
            let fade = almost_linear((self.open_t * DUR_WINDOWS_IN / DUR_FADE_IN).min(1.0));
            (scale, fade)
        } else {
            (1.0, 1.0)
        }
    }

    fn done_closing(&self) -> bool {
        self.close_t.map(|t| t >= 1.0).unwrap_or(false)
    }
}

/// The tab strip one grouped tile wears: every member's title in group
/// order, and which of them the tile is currently showing. Rebuilt from
/// `WmLayout::groups` every frame — the desk never owns group state.
struct GroupTabs {
    members: Vec<(ClientId, String)>,
    active: usize,
}

/// How far a press on a tab has to travel before it stops being a tab
/// click and becomes a tear-out drag. Generous next to the 3px window
/// drag threshold: a click on a tab must never accidentally rip it out.
const TAB_TEAR_THRESHOLD: f64 = 10.0;

/// What the desk asks the WM to do with a group tab.
#[derive(Clone, Debug, Default)]
pub enum WmDeskAction {
    /// A press on a tab dragged off the strip: tear that member out of its
    /// group and carry on as an ordinary tiled drag from `abs`.
    TearOutTab { client: ClientId, abs: Vec2d },
    #[default]
    None,
}

/// A press that landed on a tab and has not yet moved far enough to be a
/// tear-out. Released in place, it was only a tab click.
struct PendingTabDrag {
    member: ClientId,
    start: Vec2d,
}

/// One tab as it was last drawn, kept for the next `handle_event`. The
/// strip is the desk's own chrome, so it hit-tests itself instead of
/// letting the hosted child claim the press.
struct TabHit {
    rect: Rect,
    /// The member whose window the tile is showing — the group's identity
    /// as far as the layout is concerned.
    visible: ClientId,
    /// The member this tab selects, and its index inside the group.
    member: ClientId,
    index: usize,
}

#[derive(Script, Widget)]
pub struct WmDesk {
    #[find] #[live] phone_ui: PhoneSurface,
    #[live] draw_phone: DrawPhoneApp,
    #[live] window_surface: DrawWindowSurface,
    #[live] window_inside: DrawWindowInside,
    #[rust] phone_frames: HashMap<ClientId, PhoneFrame>,
    /// The simulated phone's finger: the client a primary mouse press in
    /// the open app went to as a touch, until the button lifts.
    #[rust] phone_finger: Option<phone::PhoneFinger>,
    #[rust] desktop_frames: HashMap<ClientId, WindowFrame>,
    #[rust] pub wallpaper: WidgetRef,
    /// The layer that shows `wallpaper` where the desk says (`uncover_wallpaper`).
    #[rust] pub wallpaper_layer: WidgetRef,
    /// While this frame's windows are drawn, those that hide all that lies under their rect here,
    /// back to front: what is under them is not drawn (`find_covers`).
    #[rust] covers: Vec<(ClientId, Rect)>,
    #[rust] compositor: Option<BackdropCompositor>,
    #[rust] composing: bool,
    #[rust] terminal_clients: HashSet<ClientId>,
    /// Cached captures of whole spaces (display, slot): what a slide
    /// composites and the strip shows. Made when needed; after, a display
    /// keeps the ones it used last (`spaces::SPARE_SPACE_SHOTS`).
    #[rust] space_shots: HashMap<(usize, usize), WindowFrame>,
    /// The captures in `space_shots`, least recently used first.
    #[rust] space_recency: Vec<(usize, usize)>,
    /// The windows each capture holds, and which captures have let go of
    /// their windows' own captures (children of the space's pass) yet.
    #[rust] space_members: HashMap<(usize, usize), (Vec<ClientId>, bool)>,
    /// Clients drawn fullscreen across their screens this frame
    /// (`ScreenSet::span_rects`): no border, title bar or shadow, so the
    /// child's rect is exactly the screens' rect.
    #[rust] spanned_tiles: Vec<ClientId>,
    #[rust] blur_counts: (usize, usize),
    #[live] terminal_glass: GaussRoundedView,
    #[live] terminal_surface: GaussRoundedView,
    #[live] chrome: DrawDesktopChrome,
    #[live] mac_caption: DrawMacCaption,
    #[rust] maximized: HashSet<ClientId>,
    /// Floating windows sized over their whole screen (`desktop_layout::fills`).
    #[rust] filling: HashSet<ClientId>,
    #[live] draw_shadow: DrawWindowShadow,
    #[live] shell_draw: ShellDraw,
    #[rust] style: StyleTween,
    #[rust] titles: HashMap<ClientId, String>,
    /// A later window's tile -> its app's client (`client_windows.rs`): one process draws
    /// them all, so it stops drawing only when none of them shows.
    #[rust] window_owners: HashMap<ClientId, ClientId>,
    #[rust] window_apps: HashMap<ClientId, String>,
    #[rust] startup_sheet: Option<desktop_style::StyleSheet>,
    #[rust] app_icons: AppIconDraw,
    #[rust] title_hits: Vec<(ClientId, Rect, ChromeHit)>,
    #[rust] chrome_hover: Option<(ClientId, ChromeHit)>,
    #[rust] chrome_pressed: Option<(ClientId, ChromeHit)>,
    #[rust] minimized: HashSet<ClientId>,
    /// The displays and their areas as of the last draw.
    #[rust] shown_areas: Vec<(usize, LRect)>,
    /// A space capture was made this frame: the scene repaints whole.
    #[rust] shots_made: bool,
    /// Content and chrome captured in each rounded window surface, with its hit targets.
    #[rust] capture_sigs: HashMap<ClientId, TileCapture>,
    /// Makepad clients whose card has the desk's title bar instead of their own caption:
    /// a crashed or exited domain app (it draws nothing). Every other makepad window draws
    /// its own chrome (`own_chrome.rs`); a foreign (Wayland) window and an in-process
    /// module get the desk's.
    #[rust] desk_chrome: HashSet<ClientId>,
    /// Makepad clients that show no window buttons of their own now (a chromeless window, or one
    /// in full screen with no caption: `hosted_window_op::HOST_BUTTONS`): in full screen the
    /// WM's plain caption is theirs too.
    #[rust] host_buttons: HashSet<ClientId>,
    /// FULLSCREEN CAPTION (design). A fullscreen window uses the whole screen.
    /// Its caption comes in two kinds. PLAIN: only a title and the window
    /// buttons (the WM draws it for every app that does not draw its own):
    /// hidden in fullscreen, it slides down over the content, animated, while
    /// the pointer touches the top edge, and back up when it leaves
    /// (`fullscreen_reveal`, 0..1 on the shared ease). PERSISTENT: a caption
    /// that carries the app's own UI (mode tabs, transport, toolbars) is drawn
    /// by the app inside its client area and stays where it is. The kind is
    /// decided by the caption, not by an app list: an app that draws its own
    /// caption (`own_chrome`) is persistent; the WM-drawn caption is plain, and so
    /// is a makepad window's that shows no window buttons of its own there (it says
    /// so: `host_buttons`): a picture-only window had no way out but keys.
    /// (An app with a plain own caption can later report it, and be sent the
    /// reveal progress to slide itself, over the same hosted channel.)
    #[rust] fullscreen_reveal: Option<crate::motion::Ease>,
    /// VR mode (`crate::stereo`): the windows as panels in 3D.
    #[live] draw_vr: DrawStereoWindow,
    #[live] draw_vr_lens: DrawStereoLens,
    #[live] draw_vr_marker: DrawStereoWindow,
    #[rust] vr: Option<StereoView>,
    #[rust] vr_lens: Option<VrLensPlan>,
    /// `draw_tile` is drawing inside the VR pass: capture, record, and
    /// leave the flat composite to `draw_vr`.
    #[rust] vr_capture: bool,
    /// (client, rect, corner radius) captured into the VR pass this frame.
    #[rust] vr_frames: Vec<(ClientId, Rect, f32)>,
    #[rust] vr_desktop: Option<(DesktopView, Rect, Rect)>,
    #[rust] vr_targets: Vec<(ClientId, Rect)>,
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[layout]
    layout: Layout,
    #[redraw]
    #[live]
    draw_border: DrawTileBorder,
    #[live]
    draw_panel: DrawTilePanel,
    #[live]
    draw_tab: DrawGroupTab,
    #[live]
    draw_tab_text: DrawText,
    #[live]
    draw_menu_bg: DrawMenuBg,
    #[live]
    draw_menu_row: DrawMenuRow,
    #[live]
    draw_menu_line: DrawMenuLine,
    #[live]
    draw_menu_text: DrawText,
    #[live]
    menu_text_color: Vec4f,
    #[live]
    menu_dim_color: Vec4f,
    #[live]
    tab_fg_active: Vec4f,
    #[live]
    tab_fg_inactive: Vec4f,
    #[live]
    tab_strip_color: Vec4f,
    #[rust]
    templates: HashMap<LiveId, ScriptObjectRef>,
    #[rust]
    items: HashMap<ClientId, WidgetRef>,
    /// Clients hosted IN-PROCESS: their tile is the `ModuleTile` template
    /// (module_view.rs), not a process run view. Marked by the WM before
    /// the tile is first asked for.
    #[rust]
    module_clients: HashSet<ClientId>,
    /// Clients that are foreign Wayland windows (wayland_view.rs).
    #[rust]
    wayland_clients: HashSet<ClientId>,
    #[rust]
    domain_clients: HashSet<ClientId>,
    /// The shell's glass shows the wallpaper's held blur whatever window lies under it. On
    /// MakepadOS a blur of the live desktop, two full-screen passes and their pyramids, costs more
    /// than the rest of a frame.
    #[rust(cfg!(makepad_os))]
    held_glass: bool,
    #[rust]
    anims: HashMap<ClientId, TileAnim>,
    /// The last frame's draw order, back to front (closing tiles, then the
    /// live tiles/floats/scratchpad, then preview floats on top). Reused
    /// by `handle_event` so hit dispatch mirrors the visual stack — see
    /// the note there.
    #[rust]
    zorder: Vec<ClientId>,
    /// Grouped tiles this frame, keyed by the member the tile is showing.
    #[rust]
    group_tabs: HashMap<ClientId, GroupTabs>,
    /// Per client: what its tile was last told about being shown, and since
    /// when it has been unseen (see `update_visibility`).
    #[rust] visibility: HashMap<ClientId, Visibility>,
    /// When the next window waiting out [`HIDE_AFTER_SECS`] is looked at again.
    #[rust] hide_timer: Timer,
    /// Every tab `draw_tile` drew, in screen coordinates.
    #[rust]
    tab_hits: Vec<TabHit>,
    /// Last frame's group memberships. A tile that appears this frame and
    /// was a member of one of them was REVEALED by a tab switch, not
    /// opened — see `TileAnim::settled`.
    #[rust]
    prev_group_members: Vec<Vec<ClientId>>,
    /// A press on a tab, still undecided between a click and a tear-out.
    #[rust]
    pending_tab_drag: Option<PendingTabDrag>,
    /// The tile a SHIFT-drag is hovering: its border is drawn in the accent
    /// as the "drop me in here as a tab" hint.
    #[rust]
    hint: Option<ClientId>,
    /// The theme accent, for that hint.
    #[rust]
    accent: Vec4f,
    #[rust]
    area: Area,
    #[rust]
    pub desk_rect: Rect,
    #[rust]
    next_frame: NextFrame,
    #[rust]
    last_anim_time: f64,
    #[rust]
    animating: bool,
}

impl ScriptHook for WmDesk {
    fn on_after_apply(
        &mut self,
        vm: &mut ScriptVm,
        apply: &Apply,
        _scope: &mut Scope,
        value: ScriptValue,
    ) {
        if !apply.is_eval() {
            if let Some(obj) = value.as_object() {
                vm.vec_with(obj, |vm, vec| {
                    for kv in vec {
                        if let Some(id) = kv.key.as_id() {
                            if let Some(template_obj) = kv.value.as_object() {
                                self.templates
                                    .insert(id, vm.new_object_ref(template_obj));
                            }
                        }
                    }
                });
            }
        }
    }
}

impl WmDesk {
    pub fn set_startup_style(&mut self, cx: &mut Cx, sheet: &desktop_style::StyleSheet) {
        self.startup_sheet = Some(sheet.clone());
        for item in self.items.values() {
            if let Some(mut view) = item.borrow_mut::<MpRunView>() {view.set_startup_style(cx, sheet);}
        }
    }
    pub fn chrome_pointer(&mut self, cx: &mut Cx, p: Option<Vec2d>) -> Option<(ClientId, ChromeHit)> {
        let hit = p.and_then(|p| self.chrome_hit(p));
        let hover = hit.filter(|(_, h)| matches!(h, ChromeHit::Close | ChromeHit::Minimize | ChromeHit::Maximize));
        if self.chrome_hover != hover {
            self.chrome_hover = hover;
            cx.redraw_area(self.area);
        }
        hit
    }
    pub fn press_chrome(&mut self, cx: &mut Cx, hit: (ClientId, ChromeHit)) {
        self.chrome_pressed = Some(hit);
        cx.redraw_area(self.area);
    }
    pub fn release_chrome(&mut self, cx: &mut Cx) -> Option<(ClientId, ChromeHit)> {
        let pressed = self.chrome_pressed.take();
        if pressed.is_some() { cx.redraw_area(self.area); }
        pressed
    }
    fn item(&mut self, cx: &mut Cx, client: ClientId) -> Option<WidgetRef> {
        if let Some(item) = self.items.get(&client) {
            if let Some(app) = self.window_apps.get(&client) {
                if let Some(mut view) = item.borrow_mut::<MpRunView>() {
                    view.set_startup_app(app);
                }
            }
            return Some(item.clone());
        }
        let template_id = if self.module_clients.contains(&client) {
            id!(ModuleTile)
        } else if self.domain_clients.contains(&client) {
            id!(DomainTile)
        } else if self.wayland_clients.contains(&client) {
            id!(WaylandTile)
        } else {
            id!(Tile)
        };
        let template_ref = self.templates.get(&template_id)?;
        let template_value: ScriptValue = template_ref.as_object().into();
        let vm_id = cx.script_ref_vm_id(template_ref)?;
        let widget_ref =
            cx.with_script_vm_id(vm_id, |vm| WidgetRef::script_from_value(vm, template_value));
        cx.widget_tree_insert_child(self.uid, LiveId(client), widget_ref.clone());
        if let Some(mut view) = widget_ref.borrow_mut::<MpRunView>() {
            if let Some(sheet) = &self.startup_sheet {view.set_startup_style(cx, sheet);}
            if let Some(app) = self.window_apps.get(&client) {view.set_startup_app(app);}
        }
        if let Some(mut view) = widget_ref.borrow_mut::<MpWaylandView>() {
            view.set_client(client);
        }
        if let Some(mut view) = widget_ref.borrow_mut::<MpDomainView>() {
            view.set_client(client);
        }
        self.items.insert(client, widget_ref.clone());
        Some(widget_ref)
    }

    pub fn with_run_view<R>(
        &mut self,
        cx: &mut Cx,
        client: ClientId,
        f: impl FnOnce(&mut Cx, &mut MpRunView) -> R,
    ) -> Option<R> {
        let item = self.item(cx, client)?;
        let mut view = item.borrow_mut::<MpRunView>()?;
        Some(f(cx, &mut view))
    }

    /// The next tile asked for `client` is a module tile.
    /// Drop a compile-time RunView splash so the isolate actually draws.
    pub fn mark_module(&mut self, client: ClientId) {
        self.module_clients.insert(client);
        self.items.remove(&client);
    }

    /// `client` is a foreign Wayland window.
    pub fn is_wayland(&self, client: ClientId) -> bool {
        self.wayland_clients.contains(&client)
    }

    /// The next tile asked for `client` is a foreign Wayland window's.
    pub fn mark_wayland(&mut self, client: ClientId) {
        self.wayland_clients.insert(client);
        self.items.remove(&client);
    }

    pub fn mark_domain(&mut self, client: ClientId) {
        self.domain_clients.insert(client);
        self.items.remove(&client);
    }

    pub fn with_domain_view<R>(&mut self, cx: &mut Cx, client: ClientId,
        f: impl FnOnce(&mut Cx, &mut MpDomainView) -> R) -> Option<R> {
        let item = self.item(cx, client)?;
        let mut view = item.borrow_mut::<MpDomainView>()?;
        Some(f(cx, &mut view))
    }

    /// The tile as its host trait, whichever kind it is (tile.rs).
    pub fn with_tile<R>(
        &mut self,
        cx: &mut Cx,
        client: ClientId,
        f: impl FnOnce(&mut Cx, &mut dyn TileHost) -> R,
    ) -> Option<R> {
        let item = self.item(cx, client)?;
        if let Some(mut view) = item.borrow_mut::<MpRunView>() {
            return Some(f(cx, &mut *view as &mut dyn TileHost));
        }
        if let Some(mut view) = item.borrow_mut::<MpModuleView>() {
            return Some(f(cx, &mut *view as &mut dyn TileHost));
        }
        if let Some(mut view) = item.borrow_mut::<MpWaylandView>() {
            return Some(f(cx, &mut *view as &mut dyn TileHost));
        }
        if let Some(mut view) = item.borrow_mut::<MpDomainView>() {
            return Some(f(cx, &mut *view as &mut dyn TileHost));
        }
        None
    }

    pub fn with_module_view<R>(
        &mut self,
        cx: &mut Cx,
        client: ClientId,
        f: impl FnOnce(&mut Cx, &mut MpModuleView) -> R,
    ) -> Option<R> {
        let item = self.item(cx, client)?;
        let mut view = item.borrow_mut::<MpModuleView>()?;
        Some(f(cx, &mut view))
    }

    /// Start the close animation: the tile keeps its last frame while it
    /// pops back to 87% and fades, and is dropped when that finishes.
    /// `tile` shows a later window of the app `owner` (see `window_owners`).
    pub fn set_window_owner(&mut self, tile: ClientId, owner: ClientId) {
        self.window_owners.insert(tile, owner);
    }

    pub fn remove_client(&mut self, client: ClientId) {
        self.window_owners.remove(&client);
        match self.anims.get_mut(&client) {
            Some(anim) if anim.close_t.is_none() => {
                anim.close_t = Some(0.0);
                anim.focus_target = 0.0;
            }
            Some(_) => {}
            None => {
                self.items.remove(&client);
                self.module_clients.remove(&client);
                self.domain_clients.remove(&client);
                self.host_buttons.remove(&client);
            }
        }
    }

    /// Drop whatever finished its close animation.
    fn reap_closed(&mut self) {
        let done: Vec<ClientId> = self
            .anims
            .iter()
            .filter(|(_, a)| a.done_closing())
            .map(|(c, _)| *c)
            .collect();
        for client in done {
            self.anims.remove(&client);
            self.items.remove(&client);
            self.module_clients.remove(&client);
            self.domain_clients.remove(&client);
            self.host_buttons.remove(&client);
        }
    }

    fn lrect_to_rect(r: LRect) -> Rect {
        Rect {
            pos: dvec2(r.x, r.y),
            size: dvec2(r.w, r.h),
        }
    }

    /// Step every tile animation; true while anything is still moving.
    fn step_anims(&mut self, dt: f64) -> bool {
        let mut moving = false;
        for anim in self.anims.values_mut() {
            moving |= anim.step(dt);
        }
        moving
    }

    /// One window record for the motion recorder (`frametrace`).
    fn ft_tile(&self, client: ClientId, src: frametrace::Src, drawn: Rect, shown: Rect, cfg: Option<Vec2d>) {
        use frametrace::r4;
        let rr = |r: Rect| r4(r.pos.x, r.pos.y, r.size.x, r.size.y);
        let lr = |r: LRect| r4(r.x, r.y, r.w, r.h);
        let anim = self.anims.get(&client).map(|a| frametrace::Anim {
            cur: lr(a.cur), tgt: lr(a.target), moving: a.moving(), open: a.open_t as f32, close: a.close_t.map(|t| t as f32),
        });
        let host = self.items.get(&client).and_then(|item| item.borrow_mut::<MpRunView>().map(|v| v.trace_sizes())).map(|(c, t, px, serial, has)| frametrace::Host {
            cfg: [c.x as f32, c.y as f32], tsz: t.map(|t| [t.x as f32, t.y as f32]), px, serial, has,
        });
        frametrace::win(frametrace::Win {
            client,
            cap: None,
            app: frametrace::app_id(self.window_apps.get(&client).map_or("", |a| a.as_str())),
            src,
            drawn: rr(drawn),
            shown: rr(shown),
            req: cfg.map(|c| [c.x as f32, c.y as f32]),
            anim,
            host,
            hidden: self.visibility.get(&client).is_some_and(|v| v.hidden),
            minimized: self.minimized.contains(&client),
            mode: 0,
        });
    }

    /// The motion recorder's frame record, after every window of the frame.
    fn ft_frame(&self, scope: &mut Scope, pass_size: Vec2d) {
        use frametrace::r4;
        let lr = |r: LRect| r4(r.x, r.y, r.w, r.h);
        let Some(state) = scope.data.get_mut::<WmState>() else { return };
        let desk = self.desk_rect;
        let shown_areas = &self.shown_areas;
        let shots = &self.space_shots;
        let (animating, zorder) = (self.animating, &self.zorder);
        let hits = &self.title_hits;
        // The dock's icons, for the test rig only (the stream is on): its
        // menu items are rebuilt to find them.
        let mut dock = Vec::new();
        if frametrace::streaming() && crate::desktop::dock_shown(state) {
            for item in crate::desktop::dock_items(state) {
                if let Some(app) = item.id.strip_prefix("apps.") {
                    let r = crate::desktop::dock_icon_bounds(state, pass_size, app);
                    dock.push((frametrace::app_id(app), r4(r.pos.x, r.pos.y, r.size.x, r.size.y)));
                }
            }
        }
        frametrace::end_frame(|f| {
            f.t = crate::host::now();
            f.desk = r4(desk.pos.x, desk.pos.y, desk.size.x, desk.size.y);
            for i in 0..state.screens.live_count() {
                let l = state.layout_at(i);
                f.disp.push(frametrace::Disp {
                    rect: lr(state.screens.screens[i].rect),
                    area: shown_areas.iter().find(|(k, _)| *k == i).map(|(_, a)| lr(*a)),
                    cur: l.spaces.cur() as u16,
                    active: l.active as u16,
                    slots: l.spaces.items().iter().map(|sp| sp.slot as u16).collect(),
                    slide: state.spaces.slides.get(i).map(|s| frametrace::Slide { pos: s.pos.x as f32, v: s.pos.v as f32, from: s.from as u16, to: s.to as u16 }),
                });
            }
            f.active_screen = state.screens.active as u16;
            f.dragging.extend(state.dragging.iter().copied());
            f.held.extend(shots.keys().map(|k| (k.0 as u16, k.1 as u16)));
            f.held.sort_unstable();
            f.underlay = state.spaces.underlay.len() as u16;
            f.strip = state.spaces.strip.t() as f32;
            f.dock_out = state.dock_autohide.out_fraction() as f32;
            f.animating = animating;
            f.focus = state.layout().focused_client();
            f.dock.extend(dock);
            f.hits.extend(hits.iter().map(|(c, r, h)| (*c, r4(r.pos.x, r.pos.y, r.size.x, r.size.y), match h {
                ChromeHit::Title => "title",
                ChromeHit::Close => "close",
                ChromeHit::Minimize => "min",
                ChromeHit::Maximize => "max",
                ChromeHit::Resize(-1, -1) => "r--", ChromeHit::Resize(0, -1) => "r0-", ChromeHit::Resize(1, -1) => "r+-",
                ChromeHit::Resize(-1, 0) => "r-0", ChromeHit::Resize(1, 0) => "r+0",
                ChromeHit::Resize(-1, 1) => "r-+", ChromeHit::Resize(0, 1) => "r0+", ChromeHit::Resize(1, 1) => "r++",
                ChromeHit::Resize(_, _) => "r",
            })));
            f.zorder.extend(zorder.iter().copied());
            for w in f.wins.iter_mut() {
                if state.screens.screen_of(w.client).is_none() { continue; }
                let l = state.layout_of(w.client);
                w.mode = match l.window_mode(w.client) {
                    crate::layout::WindowMode::Normal => 0,
                    crate::layout::WindowMode::Maximised => 1,
                    crate::layout::WindowMode::Fullscreen => 2,
                };
            }
        });
    }

    /// Draw one tile: the border ring (nothing else — the wallpaper stays
    /// visible behind the child, which composites itself at the window
    /// opacity), plus the child at the ring's inset.
    fn draw_tile(
        &mut self,
        cx: &mut Cx2d,
        scope: &mut Scope,
        client: ClientId,
        borders: &BorderTheme,
    ) {
        let Some((cur, target, focus, (scale, fade), closing)) = self
            .anims
            .get(&client)
            .map(|a| (a.cur, a.target, a.focus, a.popin(), a.close_t.is_some()))
        else {
            return;
        };
        let vr = self.vr_capture;
        let fade = if self.minimized.contains(&client) {
            let t = self.anims.get(&client).map(|a| a.move_t()).unwrap_or(1.0);
            if t >= 1.0 { self.ft_tile(client, frametrace::Src::MinGone, Rect::default(), Rect::default(), None); return; }
            fade * (1.0 - ease_out_quint(t))
        } else { fade };
        let mut draw_rect = Self::lrect_to_rect(cur);
        // The rect BEFORE the popin scale: while closing, the frozen frame
        // stays pinned to this and the shrinking quad only CROPS it.
        let unscaled_rect = draw_rect;
        if scale < 1.0 {
            let center = draw_rect.pos + draw_rect.size * 0.5;
            draw_rect.size *= scale;
            draw_rect.pos = center - draw_rect.size * 0.5;
        }
        // The ring's edges land on device pixels, so a 2px border is
        // exactly 2px on every side whatever the tween left behind.
        let dpi = cx.current_dpi_factor().max(1.0);
        draw_rect = snap_to_device(draw_rect, dpi);
        let spanned = self.spanned_tiles.contains(&client);
        let classic_frame = if self.style.weights[3] > 0.0 { self.classic_frame(client) } else { 0.0 };
        let inset = if spanned { 0.0 } else { self.style.value([BORDER_SIZE, 0.0, 0.0, classic_frame]) };
        let grouped = self.group_tabs.contains_key(&client);
        // MAKEPAD_WM_MOTION=1: one line per drawn window per frame, what the
        // person sees (the shown rect and where it came from), for the motion
        // recorder and its analyser (tools/rig/motion.py).
        if spaces::motion_trace() {
            log!("MOTION {:.4} {} {:.1} {:.1} {:.1} {:.1} plain", crate::host::now(), client, draw_rect.pos.x, draw_rect.pos.y, draw_rect.size.x, draw_rect.size.y);
        }

        let mut inner = snap_child_rect(
            Rect {
                pos: draw_rect.pos + dvec2(inset, inset),
                size: dvec2(
                    (draw_rect.size.x - inset * 2.0).max(1.0),
                    (draw_rect.size.y - inset * 2.0).max(1.0),
                ),
            },
            dpi,
        );

        // The child's settled geometry is also the desk's input/IME mapping.
        // It follows the layout even when only the surface quad needs to move.
        let own_chrome = self.draws_own_chrome(client);
        let settled_child = self.settled_child_rect(target, client, spanned, grouped, dpi);
        let minimized = self.minimized.contains(&client);
        let mut scrubbing = false;
        if let Some(state) = scope.data.get_mut::<WmState>() {
            if !minimized {
                state.tile_origins.insert(
                    client,
                    LRect::new(settled_child.pos.x, settled_child.pos.y, settled_child.size.x, settled_child.size.y),
                );
            }
            scrubbing = state.history.holds_resize(crate::host::now());
        }
        let (has_frame, arrival, serial) = self.tile_presence(client);
        let startup_glass = self.startup_glass(client, has_frame, arrival);
        // Rounded windows reuse their capture until the client or its chrome changes.
        let shadow = WindowShadow::for_tile(&self.style, spanned, self.square(&client), focus);
        // A domain that draws its own caption presents a finished window: the desk shows its
        // surface as the window, shadowed and cut at its edge, with no capture to fill first.
        let direct = shadow.filter(|_| !vr && own_chrome && has_frame && arrival >= 1.0 && !startup_glass && !grouped
            && !self.style.active() && self.domain_clients.contains(&client) && !self.terminal_clients.contains(&client));
        if direct.is_some() {
            if let Some(frame) = self.desktop_frames.remove(&client) { frame.forget(cx); }
        }
        let captured = !vr && shadow.is_some() && direct.is_none();
        if !captured { self.capture_sigs.remove(&client); }
        // Checkpoint before this window's shadow even on a cache hit. The
        // desktop underneath can change independently of the foreground.
        let mut backdrop = if self.composing && !vr && (self.terminal_clients.contains(&client) || startup_glass) {
            Some(self.compositor.as_mut().unwrap().backdrop(cx, inner, 3.0))
        } else {None};
        let sig = serial.filter(|_| captured && has_frame && !minimized && !scrubbing && arrival >= 1.0 && !startup_glass)
            .and_then(|serial| self.capture_signature(cx, client, draw_rect, settled_child.size, focus, fade, serial, backdrop.as_ref().map(|_| inner)));
        if let (Some(shadow), Some(frame)) = (shadow, sig.and_then(|sig| self.reuse_capture(cx, client, sig, draw_rect.pos))) {
            if !frame.frozen() && self.composing { self.compositor.as_mut().unwrap().content_pass(frame.pass_id()); }
            self.draw_rounded_window(cx, client, &frame, draw_rect, shadow, fade, backdrop);
            self.desktop_frames.insert(client, frame);
            self.ft_tile(client, frametrace::Src::Reuse, draw_rect, draw_rect, None);
            return;
        }
        // In VR mode every window is captured: its texture is the panel. A
        // domain's surface is finished already: its capture is flat.
        let flat = self.domain_clients.contains(&client);
        let mut capture = (vr || captured).then(|| match self.desktop_frames.remove(&client) {
            Some(frame) if frame.flat() == flat => frame,
            other => {
                if let Some(frame) = other { frame.forget(cx); }
                if flat { WindowFrame::new_flat(cx, "wm_window_surface") } else { WindowFrame::new_with_name(cx, "wm_window_surface") }
            }
        });
        if let Some(frame) = &mut capture { frame.begin(cx, draw_rect); }
        // Only a reusable foreground leaves the glass for the desktop quad.
        if let Some(snapshot) = backdrop.take_if(|_| sig.is_none()) {
            self.terminal_glass.draw_surface_with_backdrop(cx, inner, Some(snapshot), fade as f32);
        }
        // A space snapshot can draw this same tile earlier in the frame.
        let hits_start = self.title_hits.len();
        let title_h = if spanned || own_chrome { 0.0 } else { self.style.title_height().min((inner.size.y * 0.3).max(0.0)) };
        if title_h > 0.1 {
            self.draw_window_chrome(cx, client, draw_rect, title_h, focus, fade);
            inner.pos.y += title_h;
            inner.size.y = (inner.size.y-title_h).max(1.0);
        } else if own_chrome && !spanned && has_frame && classic_frame > 0.0 {
            // The app draws its caption inside the classic raised frame.
            self.draw_window_frame(cx, draw_rect, self.style.weights[3] as f32, fade);
        }

        // A translucent panel only while the child has nothing to show —
        // once it has a frame the desk paints nothing behind it.
        // The dark starting wash CROSSFADES with the arriving content:
        // full while no frame exists, then fading out exactly as the
        // first frames fade in — the tile's darkness stays continuous,
        // never a bright wallpaper flash between the two.
        // The wash IS the terminal glass (same color, same focus
        // opacity), so a terminal's first frame changes nothing but
        // the prompt appearing. (Omarchy shows no placeholder at all
        // — windows map only with their first buffer — this is our
        // equivalent for cargo-launched children.)
        let glass = if focus > 0.5 { 0.88 } else { 0.84 };
        let wash = wash_alpha(glass, if has_frame { arrival } else { 0.0 });
        if wash > 0.004 && !startup_glass && !flat {
            self.draw_panel.alpha = wash * fade as f32;
            self.draw_panel.draw_abs(cx, inner);
        }

        // A SHIFT-drag hovering this tile paints its ring in the accent
        // instead of the focus gradient: the drop will make the dragged
        // window a tab HERE, and the ring is where that will show.
        let (ring_start, ring_end) = if self.hint == Some(client) {
            (self.accent, self.accent)
        } else {
            (
                lerp_color(borders.inactive, borders.active, focus),
                lerp_color(borders.inactive, borders.active_end, focus),
            )
        };
        self.draw_border.color = fade_color(ring_start, fade);
        self.draw_border.color_end = fade_color(ring_end, fade);
        self.draw_border.angle = borders.angle;
        self.draw_border.border_size = BORDER_SIZE as f32;
        if self.style.weights[0] > 0.001 && !spanned {
            self.draw_border.color.w *= self.style.weights[0] as f32;
            self.draw_border.color_end.w *= self.style.weights[0] as f32;
            self.draw_border.draw_abs(cx, draw_rect);
        }

        // A grouped leaf gives the top of its interior to the tab strip;
        // the child gets what is left, at both the drawn and the settled
        // size, so its swapchain is never sized as if the strip were not
        // there.
        let (strip, child_rect) = split_groupbar(inner, grouped);
        let child_rect = if strip.is_some() {
            snap_child_rect(child_rect, dpi)
        } else {
            child_rect
        };
        if let Some(strip) = strip {
            self.draw_group_tabs(cx, client, strip, borders, fade);
        }

        // Hyprland stretches the frozen snapshot into the shrinking box —
        // no crop (that experiment read odd; git has it).
        let _ = (closing, unscaled_rect);
        let live_resize = scope.data.get_mut::<WmState>().is_some_and(|s| s.live_resize);
        let edge = direct.map(|shadow| {
            self.draw_window_shadow(cx, client, draw_rect, shadow, fade);
            self.window_edge(shadow, fade)
        });
        let parts = if capture.is_none() { self.shown_parts(client, child_rect) } else { None };
        if let Some(item) = self.item(cx, client) {
            if let Some(mut view) = item.borrow_mut::<MpDomainView>() {
                view.set_solid(self.window_apps.get(&client).is_some_and(|app| fills_its_window(app)));
            }
            with_tile_host(&item, |view| {
                // Minimize only changes the compositor quad. Reconfiguring the
                // app to the taskbar target would destroy its responsive layout.
                if !minimized && !scrubbing {
                    view.set_target_size(Some(settled_child.size));
                }
                view.set_live_resize(live_resize);
                view.set_fullscreen(spanned);
                view.set_close_crop(None);
                view.set_fade(fade as f32);
                view.set_window_edge(edge);
                view.set_visible_parts(parts);
            });
            item.draw_walk_all(cx, scope, Walk::abs_rect(child_rect));
        }
        if own_chrome && !spanned {
            self.draw_host_chrome(cx, client, draw_rect, inner.size.y, has_frame, focus, fade);
        }
        let ft_cfg = Some(settled_child.size);
        self.ft_tile(client, if capture.is_some() { frametrace::Src::LiveCap } else { frametrace::Src::Live }, draw_rect, draw_rect, ft_cfg);
        if let Some(mut frame) = capture {
            frame.end(cx);
            if vr {
                self.vr_frames.push((client, draw_rect, shadow.map_or(0.0, |s| s.radius)));
                self.desktop_frames.insert(client, frame);
                return;
            }
            if self.composing {
                self.compositor.as_mut().unwrap().content_pass(frame.pass_id());
            }
            match sig {
                Some(sig) => {
                    let hits = self.title_hits[hits_start..].iter().map(|(_, r, hit)| (*r, *hit)).collect();
                    self.capture_sigs.insert(client, TileCapture { sig, origin: draw_rect.pos, child_rect, hits });
                }
                None => { self.capture_sigs.remove(&client); }
            }
            if let Some(shadow) = shadow {
                self.draw_rounded_window(cx, client, &frame, draw_rect, shadow, fade, backdrop);
            }
            self.desktop_frames.insert(client, frame);
        } else if self.composing {
            self.compositor.as_mut().unwrap().content(draw_rect);
        }
    }

    /// The group's tab strip: one equal-width tab per member, the active
    /// one filled with the theme's active border color and labelled in the
    /// background color, the rest a dimmed wash of the inactive border.
    /// Every tab is recorded in `tab_hits` so the next click can find it.
    fn draw_group_tabs(
        &mut self,
        cx: &mut Cx2d,
        client: ClientId,
        strip: Rect,
        borders: &BorderTheme,
        fade: f64,
    ) {
        let Some(tabs) = self.group_tabs.get(&client) else {
            return;
        };
        let members = tabs.members.clone();
        let active = tabs.active;
        if members.is_empty() {
            return;
        }

        // A base under the tabs: the gutters between them, and whatever a
        // low-alpha inactive tab lets through, read as chrome instead of
        // as wallpaper.
        self.draw_tab.color = fade_color(
            Vec4f {
                w: 0.92,
                ..self.tab_strip_color
            },
            fade,
        );
        self.draw_tab.draw_abs(cx, strip);

        let active_fill = fade_color(borders.active, fade);
        let inactive_fill = fade_color(
            Vec4f {
                w: borders.inactive.w * 0.45,
                ..borders.inactive
            },
            fade,
        );
        let fg_active = fade_color(self.tab_fg_active, fade);
        let fg_inactive = fade_color(self.tab_fg_inactive, fade);

        for (i, (member, title)) in members.iter().enumerate() {
            let (x0, x1) = tab_span(strip.size.x, i, members.len());
            let hit = Rect {
                pos: dvec2(strip.pos.x + x0, strip.pos.y),
                size: dvec2(x1 - x0, strip.size.y),
            };
            let is_active = i == active;
            self.draw_tab.color = if is_active {
                active_fill
            } else {
                inactive_fill
            };
            self.draw_tab.draw_abs(
                cx,
                Rect {
                    pos: hit.pos,
                    size: dvec2((hit.size.x - TAB_GUTTER).max(1.0), hit.size.y),
                },
            );

            let text_w = hit.size.x - TAB_GUTTER - TAB_PAD * 2.0;
            if text_w > 1.0 {
                let (label, label_w) = self.tab_label(cx, title, text_w);
                let px = self.draw_tab_text.text_style.font_size as f64 / 0.75;
                let pos = dvec2(
                    (hit.pos.x + TAB_PAD + (text_w - label_w) * 0.5).floor(),
                    (hit.pos.y + (hit.size.y - px * 1.2) * 0.5).floor(),
                );
                self.draw_tab_text.color = if is_active { fg_active } else { fg_inactive };
                self.draw_tab_text.draw_abs(cx, pos, &label);
            }

            self.tab_hits.push(TabHit {
                rect: hit,
                visible: client,
                member: *member,
                index: i,
            });
        }
    }

    /// A title cut to fit one tab, with the width it actually measured.
    fn tab_label(&mut self, cx: &mut Cx2d, title: &str, max_w: f64) -> (String, f64) {
        let face = &mut self.draw_tab_text;
        let mut measure = |s: &str| {
            face.prepare_single_line_run(cx, s)
                .map(|r| r.width_in_lpxs as f64)
                .unwrap_or(0.0)
        };
        let label = elide_middle(title, max_w, &mut measure);
        let width = measure(&label);
        (label, width)
    }

    /// A press inside a group tab belongs to the strip, never to the child
    /// below it: it makes that member the group's active one and hands the
    /// focus move to the WM over the same action a tile-body click raises.
    fn hit_group_tab(&mut self, cx: &mut Cx, scope: &mut Scope, abs: Vec2d) -> bool {
        let Some((visible, member, index)) = self
            .tab_hits
            .iter()
            .find(|h| h.rect.contains(abs))
            .map(|h| (h.visible, h.member, h.index))
        else {
            return false;
        };
        if member != visible {
            if let Some(state) = scope.data.get_mut::<WmState>() {
                // `group_set_active` acts on the FOCUSED leaf, so focus the
                // group's visible member first — the click may well have
                // landed on a strip belonging to some other tile.
                // The strip may be on another screen: act on its layout.
                let layout = state.layout_of_mut(visible);
                layout.set_focus(visible);
                layout.group_set_active(index + 1);
            }
        }
        // The same press may still turn into a tear-out; until it travels
        // TAB_TEAR_THRESHOLD it was only a tab click, which has already
        // happened above.
        self.pending_tab_drag = Some(PendingTabDrag { member, start: abs });
        cx.widget_action(self.uid, MpRunViewAction::Clicked { client: member });
        self.redraw(cx);
        true
    }

    /// A pending tab press that has travelled far enough: the member is
    /// torn out of its group and the WM turns the press into an ordinary
    /// tiled drag. Below the threshold nothing happens, so a click that
    /// wobbles a pixel or two still just switches tabs.
    fn tab_drag_escaped(&mut self, cx: &mut Cx, abs: Vec2d) -> bool {
        let Some(pending) = self.pending_tab_drag.as_ref() else {
            return false;
        };
        if !tab_press_escaped(pending.start, abs) {
            return false;
        }
        let client = pending.member;
        self.pending_tab_drag = None;
        cx.widget_action(self.uid, WmDeskAction::TearOutTab { client, abs });
        self.redraw(cx);
        true
    }
}

struct TileCapture {
    sig: u64,
    origin: Vec2d,
    child_rect: Rect,
    hits: Vec<(Rect, ChromeHit)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Hash)]
pub enum ChromeHit { Title, Close, Minimize, Maximize, Resize(i8,i8) }
impl WmDesk {
    pub fn window_at(&self, p: Vec2d) -> Option<ClientId> {
        self.zorder.iter().rev().copied().find(|c| !self.minimized.contains(c) && self.anims.get(c).is_some_and(|a| a.cur.contains(p.x, p.y)))
    }
    /// The rect the window under `p` is shown at (screenshots pick it).
    pub fn window_shown_at(&self, p: Vec2d) -> Option<Rect> {
        let client = self.window_at(p)?;
        Some(Self::lrect_to_rect(self.anims.get(&client)?.cur))
    }
    /// The window under `p`: its client and, once its app has presented, the
    /// app's own image (the texture of the frame it last presented and that
    /// frame's size in pixels).
    pub fn window_image_at(&self, p: Vec2d) -> Option<(ClientId, Option<(Texture, [u32; 2])>)> {
        let client = self.window_at(p)?;
        let item = self.items.get(&client)?;
        Some((client, with_tile_host(item, |tile| tile.presented_image()).flatten()))
    }
    /// Whether `client` still has a window on the desk.
    pub fn has_window(&self, client: ClientId) -> bool {
        self.items.contains_key(&client)
    }
    /// Files dropped at `p`: the window under it gets them as a drop at that
    /// point; its client, when it took them.
    pub fn drop_files_at(&mut self, cx: &mut Cx, p: Vec2d, paths: Vec<String>) -> Option<ClientId> {
        let client = self.window_at(p)?;
        let item = self.items.get(&client)?.clone();
        with_tile_host(&item, |tile| tile.drop_files(cx, p, paths)).filter(|taken| *taken).map(|_| client)
    }
    pub fn chrome_hit(&self, p: Vec2d) -> Option<(ClientId, ChromeHit)> {
        let top = self.window_at(p)?;
        self.title_hits.iter().rev().find(|(c,r,_)| *c==top && r.contains(p)).map(|(c,_,h)| (*c,*h))
    }
    /// Whether the tile's app has presented, how far its first frames have
    /// faded in, and the serial of what it shows.
    fn tile_presence(&self, client: ClientId) -> (bool, f32, Option<u64>) {
        self.items
            .get(&client)
            .and_then(|item| with_tile_host(item, |v| (v.has_frame(), v.arrival_fade(), v.content_serial())))
            .unwrap_or((false, 1.0, None))
    }
    /// A macOS window is frosted glass over the stack below it until its app
    /// has presented and faded in. A domain's launch card is opaque: no glass
    /// would show under it.
    fn startup_glass(&self, client: ClientId, has_frame: bool, arrival: f32) -> bool {
        self.style.target == DesktopStyle::Macos && !self.domain_clients.contains(&client) && (!has_frame || arrival < 1.0)
    }
    /// Where a tile's pixels can land this frame, shadow included: what glass
    /// above it may sample. `None` once it is minimized away.
    fn tile_bounds(&self, client: ClientId) -> Option<Rect> {
        let anim = self.anims.get(&client)?;
        if self.minimized.contains(&client) && anim.move_t() >= 1.0 {
            return None;
        }
        let r = Self::lrect_to_rect(anim.cur);
        let spanned = self.spanned_tiles.contains(&client);
        let shadow = WindowShadow::for_tile(&self.style, spanned, self.square(&client), anim.focus);
        Some(shadow.map_or(r, |shadow| shadow.bounds(r, SHADOW_REACH)))
    }
    /// Where the shell's glass reads `WmState::dock_backdrop`, blur support
    /// included: the dock, while it shows.
    fn shell_glass_footprints(&self, state: &WmState, size: Vec2d) -> Vec<Rect> {
        if !crate::desktop::dock_shown(state) {
            return Vec::new();
        }
        vec![glass_footprint(crate::desktop::dock_bounds(state, size), SHELL_GLASS_LEVEL)]
    }
    /// The window covers its screen, so it has square corners and no shadow.
    fn square(&self, client: &ClientId) -> bool {
        self.maximized.contains(client) || self.filling.contains(client)
    }
    /// A window drawn this frame is still frosted glass (`startup_glass`).
    fn any_startup_glass(&self) -> bool {
        self.zorder.iter().any(|client| {
            let (has_frame, arrival, _) = self.tile_presence(*client);
            self.tile_bounds(*client).is_some() && self.startup_glass(*client, has_frame, arrival)
        })
    }
    /// Whether the frame composites the desk through a backdrop scene: glass
    /// shows (`glass`) and reads more than the wallpaper — another layer or a
    /// window on startup glass (`busy`), a terminal sampling the stack, or a
    /// window inside a glass footprint. Otherwise, and always with `held_glass`
    /// for a window that only reaches a footprint, the wallpaper's held blur is
    /// the shell's backdrop.
    fn composes(&self, glass: bool, busy: bool, footprints: &[Rect]) -> bool {
        glass && (busy || self.zorder.iter().any(|client| {
            let Some(bounds) = self.tile_bounds(*client) else { return false };
            self.terminal_clients.contains(client) || !self.held_glass && footprints.iter().any(|footprint| footprint.intersects(bounds))
        }))
    }
    /// `MAKEPAD_WM_TRACE_BLUR=1`: the backdrop's stacks and passes, on change.
    fn trace_blur(&mut self, stacks: usize, passes: usize) {
        if self.blur_counts != (stacks, passes) {
            self.blur_counts = (stacks, passes);
            if std::env::var_os("MAKEPAD_WM_TRACE_BLUR").is_some() { log!("wm: backdrop stacks={} passes={}", stacks, passes); }
        }
    }
    /// Everything a window's capture is made of besides its pixels'
    /// source: None when it cannot be told (always re-capture).
    fn capture_signature(&self, cx: &Cx2d, client: ClientId, rect: Rect, target_size: Vec2d, focus: f64, fade: f64, serial: u64, glass: Option<Rect>) -> Option<u64> {
        use std::hash::{Hash, Hasher};
        if self.style.active() || self.group_tabs.contains_key(&client) || self.hint == Some(client) {
            return None;
        }
        let domain = self.domain_clients.contains(&client);
        if self.composing && self.terminal_clients.contains(&client)
            && (!domain || self.style.target != crate::desktop::DesktopStyle::Macos || fade != 1.0 || glass != Some(rect)) {
            return None;
        }
        // A domain's flat capture holds the whole window past the screen edge.
        // In-process content clips at the owning window's edges, so a partly
        // hidden capture of it lacks the pixels a move could bring onscreen.
        let root = Rect { pos: Vec2d::default(), size: cx.owning_window_or_root_pass_size() };
        if !domain && !rect.is_inside_of(root) { return None; }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        // Only domains can republish input geometry without drawing. A step
        // on the desk's grid must also move by whole pixels in the capture.
        let dpi = cx.current_dpi_factor().max(1.0);
        let capture_dpi = cx.owning_window_dpi_factor();
        if !domain || (capture_dpi / dpi).fract() != 0.0 {
            (rect.pos.x.to_bits(), rect.pos.y.to_bits()).hash(&mut h);
        }
        (self.items.get(&client)?.widget_uid(), rect.size.x.to_bits(), rect.size.y.to_bits(), target_size.x.to_bits(), target_size.y.to_bits()).hash(&mut h);
        (dpi.to_bits(), capture_dpi.to_bits(), (focus * 1000.0) as i32, (fade * 1000.0) as i32).hash(&mut h);
        (self.titles.get(&client), self.window_apps.get(&client), self.chrome_hover.filter(|(c, _)| *c == client), self.chrome_pressed.filter(|(c, _)| *c == client)).hash(&mut h);
        (std::mem::discriminant(&self.style.target), self.style.dark, self.spanned_tiles.contains(&client), self.draws_own_chrome(client)).hash(&mut h);
        // The saved resize edges move with the window, except the one the screen's top takes away.
        (serial, glass.is_some(), self.at_screen_top(rect)).hash(&mut h);
        Some(h.finish())
    }
    fn reuse_capture(&mut self, cx: &mut Cx2d, client: ClientId, sig: u64, pos: Vec2d) -> Option<WindowFrame> {
        let saved = self.capture_sigs.get(&client).filter(|saved| saved.sig == sig)?;
        let frame = self.desktop_frames.get_mut(&client)?;
        frame.freeze(cx);
        if pos != saved.origin && !frame.frozen() { return None; }
        // Start from the original capture on every move, including a return
        // to its origin, so fractional translations never accumulate.
        let delta = pos - saved.origin;
        if self.domain_clients.contains(&client) {
            let mut view = self.items.get(&client)?.borrow_mut::<MpDomainView>()?;
            view.place_cached(cx, saved.child_rect.translate(delta));
        }
        self.title_hits.extend(saved.hits.iter().map(|(r, hit)| (client, r.translate(delta), *hit)));
        self.desktop_frames.remove(&client)
    }
    /// The windows of this frame that hide what is under them, back to front, and where: at rest or
    /// in motion, but solid and at full size. Of a rounded window, shown direct or from its
    /// capture, it is the part inside its corners and rim. None while glass or a style change shows the
    /// desk in other ways.
    fn find_covers(&self, dropdown: Option<ClientId>, dpi: f64) -> Vec<(ClientId, Rect)> {
        if self.composing || self.style.active() { return Vec::new(); }
        self.zorder.iter().filter_map(|client| {
            let anim = self.anims.get(client)?;
            let spanned = self.spanned_tiles.contains(client);
            let grouped = self.group_tabs.contains_key(client);
            if self.minimized.contains(client) || dropdown == Some(*client) || self.terminal_clients.contains(client)
                || anim.close_t.is_some() || anim.popin() != (1.0, 1.0) { return None; }
            let edge = WindowShadow::for_tile(&self.style, spanned, self.square(client), anim.focus).map(|s| self.window_edge(s, 1.0));
            if !with_tile_host(self.items.get(client)?, |view| view.opaque())? { return None; }
            let mut r = self.settled_child_rect(anim.cur, *client, spanned, grouped, dpi);
            if let Some(edge) = edge { r = edge.inside(r, dpi)?; }
            // The desk clips its windows.
            let desk = self.desk_rect;
            let (lo, hi) = (r.pos, r.pos + r.size);
            let pos = dvec2(lo.x.max(desk.pos.x), lo.y.max(desk.pos.y));
            let end = dvec2(hi.x.min(desk.pos.x + desk.size.x), hi.y.min(desk.pos.y + desk.size.y));
            Some((*client, whole_pixels(Rect { pos, size: end - pos }, dpi)?))
        }).collect()
    }
    /// What shows of `r`, a part of `client`'s window, under the windows above it; None for all.
    fn shown_parts(&self, client: ClientId, r: Rect) -> Option<Vec<Rect>> {
        if self.covers.is_empty() { return None; }
        let at = self.zorder.iter().position(|c| *c == client)?;
        let above = &self.zorder[at + 1..];
        let parts = visible_parts(r, self.covers.iter().filter(|(c, _)| above.contains(c)).map(|(_, o)| *o), 0.0);
        (parts != [r]).then_some(parts)
    }
    /// Tells the wallpaper which parts of it the windows leave uncovered.
    fn uncover_wallpaper(&self, cx: &Cx) {
        if self.covers.is_empty() { return; }
        if let Some(mut layer) = self.wallpaper_layer.borrow_mut::<crate::scene::WallpaperLayer>() {
            layer.set_parts(visible_parts(self.wallpaper.area().rect(cx), self.covers.iter().map(|(_, o)| *o), 0.0));
        }
    }
    /// Tell each client whether any of its window shows: minimized and
    /// settled, on a space that is not shown, or fully covered by a window
    /// above it (opaque, fully faded in, not moving) means no. A hidden client
    /// does no frame work; the tile keeps its last frame. A window that has not
    /// drawn yet is never hidden, and a hidden one must stay unseen for
    /// `HIDE_AFTER_SECS` first, so a window flicking past does not stop and
    /// restart its child.
    fn update_visibility(&mut self, cx: &mut Cx, mobile: bool) {
        let now = crate::host::now();
        let drawn: HashSet<ClientId> = self.zorder.iter().copied().collect();
        let settled = |a: &TileAnim| a.close_t.is_none() && a.popin() == (1.0, 1.0) && a.move_t() >= 1.0;
        let mut unseen: HashSet<ClientId> = HashSet::new();
        for (i, client) in self.zorder.iter().enumerate() {
            let gone = self.minimized.contains(client);
            // Fully covered by the windows above it (one or several together) is unseen: the
            // app gets no frames until it shows again. With glass the desk blurs what lies
            // behind a window; a covered window's last frame is what it shows there.
            let covered = self.anims.get(client).is_some_and(|me| {
                let over: Vec<LRect> = self.zorder[i + 1..].iter().filter(|over| {
                    !self.minimized.contains(over)
                }).filter_map(|over| self.anims.get(over).filter(|a| settled(a)).map(|a| a.cur)).collect();
                covered_by_union(me.cur, &over)
            });
            if gone || covered {
                unseen.insert(*client);
            }
        }
        if !mobile {
            unseen.extend(self.items.keys().filter(|c| !drawn.contains(c)).copied());
        }
        // An app with several windows hides only when every one of them is unseen.
        let owner = |c: &ClientId| self.window_owners.get(c).copied().unwrap_or(*c);
        let seen_apps: HashSet<ClientId> = self.items.keys().filter(|c| !unseen.contains(c)).map(owner).collect();
        unseen.retain(|c| !seen_apps.contains(&owner(c)));
        let clients: Vec<ClientId> = self.items.keys().copied().collect();
        for client in clients {
            let want_hidden = unseen.contains(&client);
            let state = self.visibility.entry(client).or_default();
            let hide_now = match (want_hidden, state.unseen_since) {
                (false, _) => { state.unseen_since = None; false }
                (true, None) => { state.unseen_since = Some(now); false }
                (true, Some(since)) => now - since >= HIDE_AFTER_SECS,
            };
            if state.hidden == hide_now {
                continue;
            }
            let sent = self.items.get(&client).and_then(|item| with_tile_host(item, |v| {
                // A JIT load screen is not the app's frame: hiding it would hold the
                // app's first frame until the window is uncovered.
                if hide_now && !v.app_drawn() { return false; }
                v.set_visible(cx, !hide_now)
            })).unwrap_or(false);
            if sent {
                self.visibility.entry(client).or_default().hidden = hide_now;
            }
        }
        self.visibility.retain(|c, _| self.items.contains_key(c));
        // The window waiting out `HIDE_AFTER_SECS` soonest is looked at again then; one past it
        // that could not be hidden (no frame of its own yet) waits for the desk's next draw. A
        // redraw each frame while any waited kept the WM drawing at the display's rate for as
        // long as a service's run view, which is never laid out, waited to hide (11-07).
        cx.stop_timer(self.hide_timer);
        if let Some(left) = next_hide_check(self.visibility.values(), now) {
            self.hide_timer = cx.start_timeout(left);
        }
    }
    fn classic_frame(&self, client: ClientId) -> f64 {
        if self.maximized.contains(&client) { 0.0 } else { CLASSIC_FRAME }
    }

    fn chrome_terms(&self, client: ClientId, spanned: bool) -> (f64, f64) {
        if spanned {
            return (0.0, 0.0);
        }
        let inset = match self.style.target {
            DesktopStyle::Windows2000 => self.classic_frame(client),
            DesktopStyle::Omarchy => BORDER_SIZE,
            _ => 0.0,
        };
        let title = if self.draws_own_chrome(client) { 0.0 } else { self.style.target.title_height() };
        (inset, title)
    }

    pub(crate) fn tile_extent(&self, client: ClientId) -> Vec2d {
        let (inset, title) = self.chrome_terms(client, false);
        chrome_extent(inset, title)
    }

    /// The rect the child is configured at for a window whose settled desk
    /// rect is `target`: its client area inside the border and title,
    /// snapped to the device grid. A window with its own chrome needs no extra title.
    fn settled_child_rect(&self, target: LRect, client: ClientId, spanned: bool, grouped: bool, dpi: f64) -> Rect {
        let settled = snap_to_device(Self::lrect_to_rect(target), dpi);
        let (settled_inset, title) = self.chrome_terms(client, spanned);
        let mut settled_inner = snap_child_rect(
            Rect {
                pos: settled.pos + dvec2(settled_inset, settled_inset),
                size: dvec2(
                    (settled.size.x - settled_inset * 2.0).max(1.0),
                    (settled.size.y - settled_inset * 2.0).max(1.0),
                ),
            },
            dpi,
        );
        let title_h = title.min(settled_inner.size.y * 0.3);
        settled_inner.pos.y += title_h;
        settled_inner.size.y = (settled_inner.size.y - title_h).max(1.0);
        let (_, settled_child) = split_groupbar(settled_inner, grouped);
        if grouped { snap_child_rect(settled_child, dpi) } else { settled_child }
    }

    /// A client says it draws its own chrome (or stopped).
    /// A domain app ended (`own` false: its card gets the desk's title bar) or runs again.
    pub(crate) fn set_own_chrome(&mut self, cx: &mut Cx, client: ClientId, own: bool) {
        if self.draws_own_chrome(client) == own { return; }
        if own { self.desk_chrome.remove(&client); } else { self.desk_chrome.insert(client); }
        if self.domain_clients.contains(&client) {
            self.with_domain_view(cx, client, |_, v| v.set_own_chrome(own));
        }
        self.redraw(cx);
    }
    /// The plain caption of the fullscreen window, slid down over its content
    /// by `fullscreen_reveal`.
    fn draw_fullscreen_caption(&mut self, cx: &mut Cx2d) {
        let Some(p) = self.fullscreen_reveal.as_ref().map(|e| e.value().clamp(0.0, 1.0)).filter(|p| *p > 0.001) else { return };
        let Some(client) = self.fullscreen_plain_client() else { return };
        let Some(a) = self.anims.get(&client) else { return };
        let h = self.style.title_height().max(1.0);
        let screen = Self::lrect_to_rect(a.cur);
        let focus = a.focus;
        let r = Rect { pos: dvec2(screen.pos.x, screen.pos.y - h * (1.0 - p)), size: dvec2(screen.size.x, h + 1.0) };
        self.draw_window_chrome(cx, client, r, h, focus, p);
        if self.composing { self.compositor.as_mut().unwrap().content(r); }
    }
    /// The fullscreen window shown now whose caption is the WM's (plain).
    fn fullscreen_plain_client(&self) -> Option<ClientId> {
        self.zorder.iter().rev().copied().find(|c| self.spanned_tiles.contains(c) && takes_plain_caption(self.draws_own_chrome(*c), self.host_buttons.contains(c)) && !self.minimized.contains(c))
    }
    /// A makepad client says whether it shows window buttons of its own now (`host_buttons`).
    pub(crate) fn set_host_buttons(&mut self, cx: &mut Cx, client: ClientId, on: bool) {
        let changed = if on { self.host_buttons.insert(client) } else { self.host_buttons.remove(&client) };
        if changed { self.redraw(cx); }
    }
    /// An event started something that moves: the clock of the animation
    /// loop starts now, so its first step is one frame, not the time since
    /// the last animation.
    fn kick(&mut self) {
        if !self.animating {
            self.last_anim_time = 0.0;
        }
        self.animating = true;
    }
    /// The pointer moved: the plain caption of a fullscreen window wants to be
    /// out while the pointer touches the top edge (and stays out while it is
    /// over the caption). True when that changed.
    pub fn fullscreen_pointer(&mut self, y: f64) -> bool {
        if self.fullscreen_plain_client().is_none() {
            return false;
        }
        let h = self.style.title_height().max(1.0);
        let open = self.fullscreen_reveal.as_ref().is_some_and(|e| e.target() > 0.5);
        let want = fullscreen_caption_wanted(open, y, h);
        if want == open && self.fullscreen_reveal.is_some() {
            return false;
        }
        let e = self.fullscreen_reveal.get_or_insert_with(|| crate::motion::Ease::at(0.0, 0.25));
        e.retarget(f64::from(want as u8));
        self.kick();
        true
    }
    /// The app draws its own caption (`own_chrome.rs`).
    pub fn draws_own_chrome(&self, client: ClientId) -> bool {
        !self.wayland_clients.contains(&client) && !self.module_clients.contains(&client) && !self.desk_chrome.contains(&client)
    }
    pub fn chrome_button_rect(&self, client: ClientId, hit: ChromeHit) -> Option<Rect> {
        self.title_hits.iter().rev().find(|(c,_,h)|*c==client && *h==hit).map(|(_,r,_)|*r)
    }
    /// Only observe an app's own maximize button. Its click still goes to the app.
    pub(crate) fn snap_anchor(&self, p: Vec2d, focused: Option<ClientId>) -> Option<(ClientId, Rect)> {
        let client = self.window_at(p)?;
        if self.spanned_tiles.contains(&client) { return None; }
        let button = if let Some(button) = self.chrome_button_rect(client, ChromeHit::Maximize) {
            button
        } else {
            if Some(client) != focused || !self.draws_own_chrome(client) || self.host_buttons.contains(&client) {
                return None;
            }
            let mut title = Self::lrect_to_rect(self.anims.get(&client)?.cur);
            title.size.y = DesktopStyle::Windows.title_height();
            win11_button_rect(title, ChromeHit::Maximize)
        };
        button.contains(p).then_some((client, button))
    }

    /// Reused and freshly captured windows have the same stacking order.
    fn draw_rounded_window(&mut self, cx: &mut Cx2d, client: ClientId, frame: &WindowFrame, r: Rect, shadow: WindowShadow, fade: f64, backdrop: Option<gauss_view::GaussBlurSnapshot>) {
        self.draw_window_shadow(cx, client, r, shadow, fade);
        let edge = self.window_edge(shadow, fade);
        let parts = self.shown_parts(client, r);
        self.draw_window_surface(cx, frame, r, edge, backdrop, parts);
    }

    /// The shadow under `client`'s window at `r`, where the windows above it let it show; the
    /// compositor learns what it covers.
    fn draw_window_shadow(&mut self, cx: &mut Cx2d, client: ClientId, r: Rect, shadow: WindowShadow, fade: f64) {
        let bounds = shadow.bounds(r, shadow_reach(cx));
        let strips = shadow_strips(r, bounds).map(|strip| (strip, self.shown_parts(client, strip)));
        let draw = &mut self.draw_shadow;
        let (key, ambient) = (shadow.key, shadow.ambient);
        draw.key = vec4(key.sigma, key.y, key.alpha, 0.0);
        draw.ambient = vec4(ambient.sigma, ambient.y, ambient.alpha, 0.0);
        draw.shape = vec4(shadow.radius, shadow.outline, fade as f32, 0.0);
        for (strip, parts) in strips {
            if strip.size.x == 0.0 { break; }
            let origin = r.pos - strip.pos;
            draw.window_box = vec4(origin.x as f32, origin.y as f32, r.size.x as f32, r.size.y as f32);
            draw_parts(cx, parts.as_deref(), |cx| draw.draw_abs(cx, strip));
        }
        if self.composing { self.compositor.as_mut().unwrap().content(bounds); }
    }

    /// The edge of a window's surface: its shadow's corner and the rim just inside it.
    fn window_edge(&self, shadow: WindowShadow, fade: f64) -> WindowEdge {
        let black = self.style.target == DesktopStyle::Windows && !self.style.dark;
        WindowEdge { radius: shadow.radius, rim: vec2(if black { 0.0 } else { 1.0 }, shadow.rim * fade as f32) }
    }

    /// An app draws its own caption once it presents. Until then the entire card
    /// drags, with the caption buttons and resize edges taking priority over it.
    fn draw_host_chrome(&mut self, cx: &mut Cx2d, client: ClientId, r: Rect, inner_h: f64, has_frame: bool, focus: f64, fade: f64) {
        if !has_frame {
            self.title_hits.push((client, r, ChromeHit::Title));
            let boot_h = self.style.title_height().min((inner_h * 0.3).max(0.0));
            if boot_h > 0.1 {
                self.draw_window_chrome(cx, client, r, boot_h, focus, fade);
                return;
            }
        }
        // HostedWindowOp carries the request to maximise, but only the desk
        // knows whether it succeeded. Own the restore slot until restored.
        if has_frame && self.maximized.contains(&client) && !self.host_buttons.contains(&client) {
            match self.style.target {
                DesktopStyle::Windows2000 => self.draw_classic_button(cx, client, r, ChromeHit::Maximize, true, fade as f32),
                DesktopStyle::Windows => {
                    let mut title = r;
                    title.size.y = DesktopStyle::Windows.title_height();
                    self.draw_win11_button(cx, client, title, ChromeHit::Maximize, focus, fade as f32);
                }
                _ => {}
            }
        }
        self.add_resize_hits(client, r);
    }

    /// A window at the top of a macOS screen has nowhere to grow there, and its tabs and
    /// buttons take a pointer pushed against the edge.
    fn at_screen_top(&self, r: Rect) -> bool {
        self.style.target == DesktopStyle::Macos && self.shown_areas.iter().any(|(_, a)| (r.pos.y - a.y).abs() < 0.5)
    }
    fn add_resize_hits(&mut self, client: ClientId, r: Rect) {
        if self.style.target.floating()
            && (self.maximized.contains(&client) || self.spanned_tiles.contains(&client)) { return; }
        let at_top = self.at_screen_top(r);
        for (edge, x, y) in resize_edges(r) {
            if y < 0 && at_top { continue; }
            self.title_hits.push((client, edge, ChromeHit::Resize(x, y)));
        }
    }

    fn draw_win11_button(&mut self, cx: &mut Cx2d, client: ClientId, title: Rect, hit: ChromeHit, focus: f64, opacity: f32) {
        use crate::shell::{rgb, alpha, ui::Ico};
        let button = win11_button_rect(title, hit);
        let dark = self.style.dark;
        let (mut face, mut ink) = win11_caption(dark, focus);
        let glyph = match hit {
            ChromeHit::Minimize => Ico::WindowMin,
            ChromeHit::Maximize if self.maximized.contains(&client) => Ico::WindowRestore,
            ChromeHit::Maximize => Ico::WindowMax,
            _ => Ico::Close,
        };
        if self.chrome_hover == Some((client, hit)) {
            let pressed = self.chrome_pressed == Some((client, hit));
            if hit == ChromeHit::Close {
                face = if pressed { rgb(178,41,28) } else { rgb(196,43,28) };
                ink = rgb(255,255,255);
            } else {
                let overlay = if dark { rgb(255,255,255) } else { rgb(0,0,0) };
                face = lerp_color(face, overlay, if dark != pressed { 0.06 } else { 0.04 });
            }
        }
        // The entire window, including the red close face, is clipped once
        // by the compositor. Maximized windows have square corners.
        self.shell_draw.solid(cx, button, alpha(face, opacity));
        self.shell_draw.icon_centered(cx, glyph, button, 10.0, alpha(ink, opacity));
        self.title_hits.push((client, button, hit));
    }

    fn draw_classic_button(&mut self, cx: &mut Cx2d, client: ClientId, title: Rect, hit: ChromeHit, restore: bool, opacity: f32) {
        use crate::shell::{rgb, alpha, ui::rect};
        let inset = match hit {
            ChromeHit::Close => 18.0,
            ChromeHit::Maximize => 36.0,
            ChromeHit::Minimize => 52.0,
            _ => return,
        };
        let button = rect(title.pos.x + title.size.x - inset, title.pos.y + 2.0, 16.0, 14.0);
        let pressed = self.chrome_hover == Some((client, hit)) && self.chrome_pressed == Some((client, hit));
        self.chrome.radius = 0.0;
        self.chrome.bevel = self.style.weights[3] as f32;
        self.chrome.pressed = if pressed { self.chrome.bevel } else { 0.0 };
        self.chrome.color = alpha(rgb(212,208,200), opacity * self.chrome.bevel);
        self.chrome.draw_abs(cx, button);
        self.chrome.pressed = 0.0;
        draw_retro_caption(&mut self.shell_draw, cx, button, hit, pressed, restore, opacity);
        self.title_hits.push((client, button, hit));
    }

    /// The Windows 2000 raised frame sits in the inset around the app.
    fn draw_window_frame(&mut self, cx: &mut Cx2d, r: Rect, weight: f32, fade: f64) {
        use crate::shell::{rgb, alpha};
        if weight <= 0.001 { return; }
        let t=&self.style;
        let opacity = ((1.0-t.weights[0])*fade) as f32 * weight;
        let color=alpha(if t.dark && t.target.supports_dark() {rgb(40,40,42)}else{rgb(212,208,200)},opacity);
        let radius=t.value([0.0,10.0,8.0,0.0]) as f32;
        let width=t.value([2.0,2.0,2.0,CLASSIC_FRAME]);
        if radius == 0.0 {
            for (strip, color) in raised_frame(r, width, color, weight) { self.shell_draw.solid(cx, strip, color); }
            return;
        }
        // Between two styles its corners are round.
        self.chrome.pressed=0.0;
        self.chrome.top_only=0.0;self.chrome.title_gradient=0.0;
        self.chrome.radius=radius;
        self.chrome.bevel=weight;
        self.chrome.color=color;
        self.chrome.frame_width=width as f32;
        self.chrome.draw_abs(cx,r);
        self.chrome.frame_width=0.0;
    }
    fn draw_window_chrome(&mut self, cx: &mut Cx2d, client: ClientId, r: Rect, h: f64, focus: f64, fade: f64) {
        use crate::shell::{rgb, alpha, ui::{rect,Ico,HAlign}};
        let classic = self.style.weights[3] as f32;
        let frame = if classic > 0.0 && !self.spanned_tiles.contains(&client) { self.classic_frame(client) } else { 0.0 };
        if frame > 0.0 { self.draw_window_frame(cx, r, classic, fade); }
        let t=&self.style;
        let opacity = ((1.0-t.weights[0])*fade) as f32;
        let edge=frame*t.weights[3];
        let title=rect(r.pos.x+edge,r.pos.y+edge,r.size.x-edge*2.0,h);
        self.chrome.top_only=1.0;
        self.chrome.title_gradient=classic;
        self.chrome.title_gradient_end=if focus>0.5 {rgb(166,202,240)}else{rgb(192,192,192)};
        // The compositor masks the complete window, including its content.
        // The title fills that surface without an independently inset edge.
        self.chrome.radius=0.0;
        self.chrome.bevel=0.0;
        let mac_focus = focus.clamp(0.0, 1.0);
        let modern_title = if t.target == DesktopStyle::Macos {
            if t.dark {lerp_color(rgb(40,40,42),rgb(48,48,51),mac_focus)}
            else {lerp_color(rgb(246,246,246),rgb(237,237,240),mac_focus)}
        } else if t.target == DesktopStyle::Windows {
            win11_caption(t.dark, focus).0
        } else if t.dark && t.target.supports_dark() {rgb(48,48,51)}else{rgb(237,237,240)};
        self.chrome.color=lerp_color(alpha(modern_title,opacity),alpha(if focus>0.5 {rgb(10,36,106)}else{rgb(128,128,128)},opacity),classic as f64);
        let title_fill=rect(title.pos.x,title.pos.y,title.size.x,(h-2.0*classic as f64).max(1.0));
        self.chrome.draw_abs(cx,title_fill);
        if classic>0.01 {
            self.shell_draw.solid(cx,rect(title.pos.x,title.pos.y+h-2.0,title.size.x,2.0),alpha(rgb(212,208,200),opacity*classic));
        }
        self.title_hits.push((client,title,ChromeHit::Title));
        let ink = alpha(match t.target {
            DesktopStyle::Windows => win11_caption(t.dark, focus).1,
            DesktopStyle::Macos => lerp_color(rgb(152,152,158), if t.dark {rgb(229,229,231)} else {rgb(36,36,38)}, mac_focus),
            _ if classic > 0.5 && focus <= 0.5 => rgb(212,208,200),
            _ if classic > 0.5 || (t.dark && t.target.supports_dark()) => rgb(255,255,255),
            _ => rgb(30,30,34),
        }, opacity);
        let text=self.titles.get(&client).cloned().unwrap_or_default();
        let (inset, right, icon_left) = match t.target {
            DesktopStyle::Windows2000 => (21.0, 56.0, 2.0),
            DesktopStyle::Macos => (86.0, 86.0, 0.0),
            DesktopStyle::Windows => (36.0, 142.0, 12.0),
            _ => (28.0, 142.0, 7.0),
        };
        if t.target != DesktopStyle::Macos {
            let app = self.window_apps.get(&client).map(String::as_str).unwrap_or("app");
            let size = 16.0;
            self.app_icons.draw(cx, app, t.target, rect(title.pos.x+icon_left,title.pos.y+(title_fill.size.y-size)*0.5,size,size),opacity,ink);
        }
        let text_rect=rect(title.pos.x+inset,title.pos.y,(title.size.x-inset-right).max(1.0),title_fill.size.y);
        self.shell_draw.label_elided(cx,text_rect,classic>0.5,12.0,ink,if t.target==DesktopStyle::Macos {HAlign::Center}else{HAlign::Left},&text);
        self.chrome.top_only=0.0;self.chrome.title_gradient=0.0;
        if t.target == DesktopStyle::Windows2000 {
            for hit in [ChromeHit::Close, ChromeHit::Minimize, ChromeHit::Maximize] {
                self.draw_classic_button(cx, client, title, hit, frame == 0.0, opacity);
            }
            self.add_resize_hits(client, r);
            return;
        }
        if t.target == DesktopStyle::Windows {
            for hit in [ChromeHit::Close, ChromeHit::Minimize, ChromeHit::Maximize] {
                self.draw_win11_button(cx, client, title, hit, focus, opacity);
            }
            self.add_resize_hits(client, r);
            return;
        }
        let mac=t.weights[1];
        for (i,hit,ico,color) in [(0,ChromeHit::Close,Ico::Close,rgb(255,95,86)),(1,ChromeHit::Minimize,Ico::WindowMin,rgb(255,189,46)),(2,ChromeHit::Maximize,Ico::WindowMax,rgb(39,201,63))] {
            let slot=if i==0 {0}else if i==1 {2}else{1};
            let width=t.value([30.0,30.0,46.0,16.0]);
            let right=title.pos.x+title.size.x-width-2.0-(slot as f64)*(width+2.0);
            let left=title.pos.x+10.0+(i as f64)*23.0;
            let bw=width+(18.0-width)*mac;
            let button=rect(right+(left-right)*mac,title.pos.y+3.0,bw,(h-6.0).max(1.0));
            let hovered = self.chrome_hover == Some((client, hit));
            let pressed = hovered && self.chrome_pressed == Some((client, hit));
            self.chrome.radius=(mac*14.0) as f32;
            self.chrome.bevel=classic;
            self.chrome.pressed=if pressed {classic}else{0.0};
            let group_hover = self.chrome_hover.is_some_and(|(c,h)| c==client && matches!(h,ChromeHit::Close|ChromeHit::Minimize|ChromeHit::Maximize));
            let color = lerp_color(if t.dark {rgb(85,85,88)}else{rgb(181,181,181)}, color, if group_hover {1.0}else{mac_focus});
            self.chrome.color=lerp_color(alpha(rgb(212,208,200),opacity*classic),alpha(color,opacity),mac);
            let face=if mac>0.99 {rect(button.pos.x+2.0,button.pos.y+(button.size.y-14.0)*0.5,14.0,14.0)}else{button};
            if mac>0.99 && pressed {self.chrome.color = lerp_color(self.chrome.color,alpha(rgb(0,0,0),opacity),0.12);}
            self.chrome.draw_abs(cx,face);
            if mac>0.99 && group_hover {
                let (caption, ink) = match hit {
                    ChromeHit::Close => (MacCaption::Close, rgb(153,35,30)),
                    ChromeHit::Minimize => (MacCaption::Minimize, rgb(153,112,0)),
                    _ => (MacCaption::Maximize, rgb(0,108,25)),
                };
                self.mac_caption.caption = caption;
                self.mac_caption.ink = alpha(ink,opacity);
                self.mac_caption.draw_abs(cx,face);
            }
            if mac<0.99 { self.shell_draw.icon_centered(cx,ico,button,11.0,alpha(if t.dark && t.target.supports_dark() {rgb(255,255,255)}else{rgb(20,20,20)},opacity*(1.0-mac) as f32)); }
            self.title_hits.push((client,button,hit));
        }
        self.chrome.pressed=0.0;
        self.add_resize_hits(client, r);
    }
}

impl Widget for WmDesk {
    fn semantics(&self, _cx: &Cx, node: &mut a11y_tree::Node) {
        node.role = a11y_tree::Role::Pane;
        node.name = "Desktop".into();
    }
    fn semantics_parts(&self, cx: &Cx, out: &mut Vec<(u64, Option<u64>, a11y_tree::Node)>) {
        for (client, item) in &self.items {
            if !item.area().is_valid(cx) { continue; }
            out.push((*client, None, a11y_tree::Node {
                id: a11y_tree::NodeId::widget(item.widget_uid().0),
                role: a11y_tree::Role::Pane,
                name: self.window_apps.get(client).or_else(|| self.titles.get(client)).cloned().unwrap_or_else(|| format!("App {client}")),
                ..Default::default()
            }));
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        self.vr_lens = None;
        frametrace::begin_frame();
        cx.begin_turtle(walk, self.layout);
        let mut rect = cx.turtle().rect();
        self.desk_rect = rect;
        self.covers.clear();

        // A run view can be created by a client message before its first
        // layout. Keep its launch identity current in both desktop and phone
        // modes so the compiling surface uses the application's real icon.
        if let Some(state) = scope.data.get_mut::<WmState>() {
            self.window_apps.retain(|client, _| state.clients.contains_key(client));
            for (client, slot) in &state.clients {
                if self.window_apps.get(client) != Some(&slot.app) {
                    self.window_apps.insert(*client, slot.app.clone());
                }
            }
        }

        if scope.data.get_mut::<WmState>().is_some_and(|s|s.style.target.mobile()) {
            // No desk tiles here: nothing to tell an app about its screens.
            if let Some(state) = scope.data.get_mut::<WmState>() { state.tile_origins.clear(); state.vr.output = None; }
            // VR mode shows desk windows only: a phone style draws none.
            if let Some(mut view) = self.vr.take() { view.close(cx); }
            self.draw_phone_scene(cx,scope,rect);
            cx.end_turtle_with_area(&mut self.area);
            return DrawStep::done();
        }

        let Some(state) = scope.data.get_mut::<WmState>() else {
            cx.end_turtle_with_area(&mut self.area);
            return DrawStep::done();
        };

        state.dock_backdrop = None;
        self.terminal_clients = state.clients.iter().filter(|(_,s)| s.app == "terminal" && state.style.target != DesktopStyle::Windows2000).map(|(c,_)| *c).collect();
        self.style = state.style.clone();
        self.titles = state.clients.iter().map(|(c,s)| (*c,s.display_title().to_string())).collect();
        self.title_hits.clear();
        // The screens are clipped to this frame's desk rect (the AI pane
        // may be sliding it), before anything is laid out.
        if state.sync_screens(
            LRect::new(rect.pos.x, rect.pos.y, rect.size.x, rect.size.y),
            crate::host::now(),
        ) {
            // The WM drains screens_changed on the next event that is not a draw.
            let _ = cx.new_next_frame();
        }
        state.screens_dirty = true;
        rect.size.y = (rect.size.y - self.style.reserved_height()).max(1.0);
        let gap = state.gap;
        let gaps_out = state.gaps_out;
        let area = LRect::new(
            rect.pos.x + gaps_out,
            rect.pos.y + gaps_out,
            (rect.size.x - gaps_out * 2.0).max(1.0),
            (rect.size.y - gaps_out * 2.0).max(1.0),
        );
        // A layout change since the last frame may have ended a span (a
        // close, a float, a workspace move): settle them before drawing.
        state.screens.normalize_spans();
        // Each screen tiles its own layout in its own area (the dock only
        // reserved on the main one); the single desk is the one area above.
        let shown: Vec<(usize, LRect)> = if state.per_screen() {
            let reserved = self.style.reserved_height();
            (0..state.screens.live_count())
                .map(|i| (i, state.screens.area(i, reserved, gaps_out)))
                .collect()
        } else {
            vec![(state.screens.active, area)]
        };
        self.shown_areas = shown.clone();
        // `rects` already hands floats (and the scratchpad) back after the
        // tiled windows, so drawing in order puts them on top.
        // A screen a span covers shows only the span's client, drawn once
        // over all of its screens: its own tiles and floats are hidden.
        let spans: Vec<(ClientId, LRect)> = if state.per_screen() { state.screens.span_rects() } else { Vec::new() };
        let mut targets: Vec<(ClientId, LRect)> = shown
            .iter()
            .filter(|(i, _)| state.screens.spanned(*i).is_none() && !state.spaces.slides.active(*i))
            .flat_map(|(i, a)| state.layout_at(*i).rects(*a, gap))
            .collect();
        targets.extend(spans.iter().copied());
        // Windows a fullscreen window is growing over stay under it a moment.
        if !state.spaces.underlay.is_empty() {
            if crate::host::now() - state.spaces.underlay_at > UNDERLAY_SECS {
                state.spaces.underlay.clear();
            } else {
                let under: Vec<(ClientId, LRect)> = state
                    .spaces
                    .underlay
                    .iter()
                    .filter(|(i, c, _)| shown.iter().any(|(s, _)| s == i) && !targets.iter().any(|(t, _)| t == c))
                    .map(|(_, c, r)| (*c, *r))
                    .collect();
                targets.splice(0..0, under);
            }
        }
        self.spanned_tiles = spans.iter().map(|(c, _)| *c).collect();
        // A tray dropdown is drawn bare: the app's card is its whole look.
        self.spanned_tiles.extend(state.dropdown_client);
        // Include hidden spaces too: their slide captures use the same window frames.
        self.maximized.clear();
        self.filling.clear();
        // The window the pointer holds shows unfitted over several screens (below).
        let loose = match state.dragging.as_slice() { [client] if shown.len() > 1 => Some(*client), _ => None };
        for (i, s) in state.screens.screens.iter().enumerate() {
            if s.layout.desktop.enabled {
                self.maximized.extend(s.layout.desktop.windows.iter().filter(|w| w.maximized).map(|w| w.client));
                if let Some((_, area)) = shown.iter().find(|(k, _)| *k == i && self.style.target == DesktopStyle::Macos) {
                    self.filling.extend(s.layout.desktop.filling(*area, loose));
                }
            }
            self.spanned_tiles.extend(s.layout.spaces.items().iter().filter_map(|sp| sp.fullscreen_client()));
        }
        // The captures a slide or the strip needs, before anything is synced.
        let (cap_borders, cap_areas) = (state.borders, shown.clone());
        self.capture_spaces(cx, scope, &cap_borders, &cap_areas);
        let Some(state) = scope.data.get_mut::<WmState>() else {
            cx.end_turtle_with_area(&mut self.area);
            return DrawStep::done();
        };
        if shown.len() > 1 {
            // A floating window follows the pointer across displays until the drop assigns
            // it to its new work area. Fitting it to the old display would stop it at the seam.
            if let [client] = state.dragging.as_slice() {
                if let Some(raw) = state.layout_of(*client).float_rect(*client) {
                    if let Some((_, rect)) = targets.iter_mut().find(|(c, _)| c == client) {
                        *rect = raw;
                    }
                }
            }
            // Every screen's tiles under every screen's floats, the
            // dragged window on top: a float crossing a seam (it changes
            // screen only on the drop) is not hidden by the next screen's
            // tiles. One screen keeps `rects`' own order.
            targets.sort_by_key(|(c, _)| {
                let float = state.layout_of(*c).is_float(*c);
                (float, float && state.dragging.contains(c))
            });
        }
        let shown_clients: Vec<ClientId> = shown
            .iter()
            .flat_map(|(i, _)| {
                let l = state.layout_at(*i);
                l.clients_on(l.active)
            })
            .collect();
        let was_minimized = self.minimized.clone();
        self.minimized = shown_clients.iter().copied().filter(|c| state.layout_of(*c).desktop.minimized(*c)).collect();
        for client in &self.minimized {
            if self.anims.contains_key(client) {
                targets.push((*client,LRect::new(rect.pos.x+rect.size.x*0.5,rect.pos.y+rect.size.y+12.0,48.0,34.0)));
            }
        }
        let focused = state.layout().focused_client();
        {
            let rect_of = |c: ClientId| targets.iter().find(|(t, _)| *t == c).map(|(_, r)| Self::lrect_to_rect(*r));
            state.backdrop.observe(focused.and_then(rect_of));
        }
        self.accent = state.accent;
        self.hint = state.drop_hint;
        let borders = state.borders;
        let dragging = state.dragging.clone();
        let pane_sliding = state.pane_sliding;
        // A preview float dims everything behind it (Quick Look).
        let previews: Vec<ClientId> = targets
            .iter()
            .map(|(c, _)| *c)
            .filter(|c| {
                state
                    .clients
                    .get(c)
                    .map(|slot| slot.is_preview)
                    .unwrap_or(false)
            })
            .collect();

        // Which tiles wear a tab strip this frame, and what the tabs say.
        // Read straight out of the layout every frame — the desk keeps no
        // group state of its own — and keyed by the member the tile shows,
        // which is the client `rects` handed back for that slot.
        self.group_tabs.clear();
        self.tab_hits.clear();
        let prev_groups = std::mem::take(&mut self.prev_group_members);
        let groups: Vec<_> = shown
            .iter()
            .filter(|(i, _)| !state.layout_at(*i).desktop.enabled && state.screens.spanned(*i).is_none())
            .flat_map(|(i, a)| state.layout_at(*i).groups(*a, gap))
            .collect();
        for group in groups {
            let Some(visible) = group.clients.get(group.active).copied() else {
                continue;
            };
            // A fullscreen window is exactly the one place a strip must not
            // steal a row: it is showing one member, full bleed.
            let drawn = targets.iter().any(|(c, _)| *c == visible);
            if !drawn || state.layout_of(visible).is_client_fullscreen(visible) {
                continue;
            }
            let members = group
                .clients
                .iter()
                .map(|c| {
                    let title = state
                        .clients
                        .get(c)
                        .map(|slot| slot.display_title().to_string())
                        .unwrap_or_default();
                    (*c, title)
                })
                .collect();
            self.prev_group_members.push(group.clients.clone());
            self.group_tabs.insert(
                visible,
                GroupTabs {
                    members,
                    active: group.active,
                },
            );
        }

        // Sync animation targets. Tiles that vanished from the layout
        // without a close animation (workspace switch) go immediately.
        let live: Vec<ClientId> = targets.iter().map(|(c, _)| *c).collect();
        // A space just arrived (a slide ended): its windows were there all
        // along and appear at once.
        let arrived = state.spaces.slides.take_ended();
        for (client, target) in &targets {
            match self.anims.get_mut(client) {
                Some(anim) => {
                    anim.close_t = None;
                    if was_minimized.contains(client) && !self.minimized.contains(client) { anim.open_t = 0.0; }
                    if dragging.contains(client) || pane_sliding {
                        anim.snap_to(*target);
                    } else {
                        anim.retarget(*target);
                    }
                    anim.focus_target = if Some(*client) == focused { 1.0 } else { 0.0 };
                }
                None => {
                    // A tile the layout only now hands back either OPENED
                    // (popin from 87%, fade in) or was REVEALED by a group
                    // tab switch — the same window that was behind the
                    // strip a frame ago. Revealing must be instant: a
                    // pulse there reads as the window reloading. A member
                    // of one of last frame's groups is a reveal; anything
                    // else is genuinely new.
                    let focus = Some(*client) == focused;
                    let revealed = arrived || prev_groups.iter().any(|m| m.contains(client));
                    let anim = if revealed {
                        TileAnim::settled(*target, focus)
                    } else {
                        TileAnim::new(*target, focus)
                    };
                    self.anims.insert(*client, anim);
                }
            }
        }
        // Tiles on other workspaces keep their widget (and their child's
        // swapchain) but lose their animation state — they pop back in
        // when the workspace returns.
        self.anims
            .retain(|client, anim| live.contains(client) || anim.close_t.is_some());
        self.capture_sigs.retain(|client, _| self.anims.contains_key(client));
        // A dropped capture also leaves the gauss request table, which is
        // keyed by its pass slot and would otherwise greet the next capture.
        let dropped: Vec<ClientId> = self
            .desktop_frames
            .keys()
            .filter(|client| !self.anims.contains_key(client))
            .copied()
            .collect();
        for client in dropped {
            if let Some(frame) = self.desktop_frames.remove(&client) {
                frame.forget(cx);
            }
        }

        // Closing tiles paint under the live ones.
        let closing: Vec<ClientId> = self
            .anims
            .iter()
            .filter(|(c, a)| a.close_t.is_some() && !live.contains(c))
            .map(|(c, _)| *c)
            .collect();
        // The exact back-to-front order the three loops below draw in,
        // kept for `handle_event`: `Event::hits` claims a positional event
        // FIRST-WINS (see finger.rs), so dispatch has to offer it to
        // widgets topmost-first or a float sitting over a tile loses the
        // click to whichever the HashMap iterates first instead of
        // winning it.
        self.zorder = compose_zorder(
            &closing,
            &targets.iter().map(|(c, _)| *c).collect::<Vec<_>>(),
            &previews,
        );
        let acrylic = self.style.weights[2] > 0.001 && scope.data.get_mut::<WmState>()
            .is_some_and(|s| !s.accessibility.reduce_transparency && crate::desktop::dock_shown(s));
        // The Control Center hangs over the windows: its blur takes them all (not with held glass).
        let control_center = !self.held_glass && self.style.weights[1] > 0.001 && scope.data.get_mut::<WmState>()
            .is_some_and(|s| s.control_center_open && !s.accessibility.reduce_transparency);
        // VR mode: the source screen's windows go to the VR pass instead.
        let vr_plan = scope.data.get_mut::<WmState>().and_then(|state| {
            let plan = vr_plan(state, &self.zorder, &self.minimized);
            if plan.is_none() {
                state.vr.output = None;
            }
            plan
        });
        let glass = acrylic || self.style.weights[1] > 0.001 || self.zorder.iter().any(|c| self.terminal_clients.contains(c));
        let size = cx.owning_window_or_root_pass_size();
        // Layers besides windows and the wallpaper that the glass would show.
        let busy = acrylic || control_center || vr_plan.is_some() || !previews.is_empty() || self.style.active()
            || self.any_startup_glass();
        let (busy, footprints) = scope.data.get_mut::<WmState>().map_or((busy, Vec::new()), |state| {
            let spaces = state.spaces.busy() || !state.spaces.underlay.is_empty() || state.spaces.sheet
                || crate::spaces::app::strip_layout(state).is_some();
            (busy || spaces, self.shell_glass_footprints(state, size))
        });
        let backdrop_blur = cx.supports_backdrop_blur();
        self.composing = backdrop_blur && self.composes(glass, busy, &footprints);
        if self.composing {
            let compositor = self.compositor.get_or_insert_with(|| backdrop::BackdropCompositor::new(cx));
            compositor.begin(cx);
            let bounds = self.wallpaper.area().rect(cx);
            if let Some(mut wallpaper) = self.wallpaper.borrow_mut::<View>() {
                wallpaper.draw_cached_texture(cx, bounds);
            }
        }
        if vr_plan.is_none() && self.vr.is_some() {
            if let Some(mut view) = self.vr.take() { view.close(cx); }
            self.vr_desktop = None;
            self.vr_targets.clear();
            // Out of VR: the captures were children of its pass; the flat
            // path makes the ones it needs again.
            for (_, frame) in self.desktop_frames.drain() {
                frame.forget(cx);
            }
            log!("wm: vr view closed");
        }
        if vr_plan.is_none() {
            let dropdown = scope.data.get_mut::<WmState>().and_then(|state| state.dropdown_client);
            self.covers = self.find_covers(dropdown, cx.current_dpi_factor().max(1.0));
        }
        self.uncover_wallpaper(cx);
        let in_vr = |c: &ClientId| vr_plan.as_ref().is_some_and(|p| p.clients.contains(c));
        for client in closing {
            if in_vr(&client) {
                continue;
            }
            self.draw_tile(cx, scope, client, &borders);
        }
        for (client, _) in &targets {
            if previews.contains(client) || in_vr(client) {
                continue;
            }
            self.draw_tile(cx, scope, *client, &borders);
        }
        // A slide shows two captured spaces where the live ones would be.
        self.draw_slides(cx, scope);
        // Then the scrim and the previews floating over it.
        if !previews.is_empty() {
            self.draw_panel.alpha = 0.5;
            self.draw_panel.draw_abs(cx, rect);
            if self.composing { self.compositor.as_mut().unwrap().content(rect); }
            for client in &previews {
                if in_vr(client) {
                    continue;
                }
                self.draw_tile(cx, scope, *client, &borders);
            }
        }
        self.covers.clear();
        self.draw_fullscreen_caption(cx);
        let mobile = self.style.target.mobile();
        self.update_visibility(cx, mobile);
        let vr_lens = vr_plan.and_then(|plan| self.draw_vr(cx, scope, plan, &borders));
        // The strip and the cheat sheet are above everything.
        self.draw_strip(cx, scope);
        let desk_rect = self.desk_rect;
        self.draw_sheet(cx, scope, desk_rect);

        if self.composing {
            // The dock samples the final window stack. When no window reaches
            // its blur footprint it can share an earlier terminal checkpoint.
            let dock = if acrylic || control_center {
                // Start and Quick Settings share this checkpoint with the taskbar.
                // A window above the taskbar can still be behind either flyout.
                Some((self.desk_rect, SHELL_GLASS_LEVEL))
            } else if self.style.weights[1] > 0.001 {
                scope.data.get_mut::<WmState>()
                    .filter(|state| crate::desktop::dock_shown(state))
                    .map(|state| (crate::desktop::dock_bounds(state, size), SHELL_GLASS_LEVEL))
            } else { None };
            let (snapshot, stacks, passes) = self.compositor.as_mut().unwrap().finish(cx, self.desk_rect, dock);
            self.trace_blur(stacks, passes);
            if let Some(state) = scope.data.get_mut::<WmState>() { state.dock_backdrop = snapshot; }
        } else if backdrop_blur && self.style.weights[1] > 0.001 {
            // Only the wallpaper lies under the shell's glass: its held blur
            // is the backdrop, and the frame blurs nothing.
            let compositor = self.compositor.get_or_insert_with(|| BackdropCompositor::new(cx));
            compositor.idle();
            let shown = scope.data.get_mut::<WmState>().is_some_and(|state| crate::desktop::dock_shown(state));
            let bounds = self.wallpaper.area().rect(cx);
            let snapshot = self.wallpaper.borrow_mut::<View>().filter(|_| shown)
                .and_then(|mut wallpaper| compositor.still_backdrop(cx, &mut wallpaper, bounds, SHELL_GLASS_LEVEL));
            self.trace_blur(0, 0);
            if let Some(state) = scope.data.get_mut::<WmState>() { state.dock_backdrop = snapshot; }
        } else {
            if let Some(compositor) = self.compositor.as_mut() {
                compositor.idle();
            }
            if let Some(state) = scope.data.get_mut::<WmState>() { state.dock_backdrop = None; }
        }

        if let Some(lens) = vr_lens {
            self.vr_lens = Some(lens);
        }

        let backdrop_dirty = scope.data.get_mut::<WmState>().is_some_and(|s| s.backdrop.take_dirty());
        let spaces_busy = scope.data.get_mut::<WmState>().is_some_and(|s| s.spaces.busy() || !s.spaces.underlay.is_empty());
        if spaces::trace_frames() {
            let pos = scope.data.get_mut::<WmState>().and_then(|s| s.spaces.slides.get(s.screens.active).map(|l| l.pos.x));
            log!("wm: desk frame {:.4} busy={} moving={} slide={:?} shots={}", crate::host::now(), spaces_busy, self.anims.values().any(|a| a.moving()), pos, self.space_shots.len());
        }
        let dock_sliding = scope.data.get_mut::<WmState>().is_some_and(|s| s.dock_autohide.sliding());
        let animating = spaces_busy || dock_sliding || self.fullscreen_reveal.as_ref().is_some_and(|e| !e.settled()) || self.anims.values().any(|a| {
            a.moving()
                || a.open_t < 1.0
                || a.close_t.is_some()
                || (a.focus - a.focus_target).abs() > 0.001
        });
        if animating {
            if !self.animating {
                self.last_anim_time = 0.0;
            }
            self.kick();
            self.next_frame = cx.new_next_frame();
        } else {
            self.animating = false;
        }

        let pass_size = cx.owning_window_or_root_pass_size();
        self.ft_frame(scope, pass_size);
        cx.end_turtle_with_area(&mut self.area);
        // The background draws before the desk updates its focus rect.
        if backdrop_dirty {
            self.wallpaper.redraw(cx);
            cx.redraw_area(self.area);
        }
        DrawStep::done()
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        // A dated title icon (the Calendar's) turns its page at local midnight.
        if self.hide_timer.is_event(event).is_some() || self.app_icons.rolled_over(event) {
            cx.redraw_area(self.area);
        }
        // The held wallpaper blur lived on the GPU alone.
        if let (Event::GpuReset, Some(compositor)) = (event, self.compositor.as_mut()) {
            compositor.forget_still();
        }
        if scope.data.get_mut::<WmState>().is_some_and(|s|s.style.target.mobile()) {
            self.handle_phone_event(cx,event,scope);
            return;
        }
        // While a slide runs the spaces are pictures: nothing under the
        // pointer can be clicked.
        if matches!(event, Event::MouseDown(_) | Event::MouseUp(_) | Event::MouseMove(_) | Event::Scroll(_) | Event::Pinch(_))
            && scope.data.get_mut::<WmState>().is_some_and(|s| s.spaces.slides.any())
        {
            return;
        }
        // VR mode: follow the head tracker (uniform updates, no redraw) and
        // move the pointer marker.
        if let Some(state) = scope.data.get_mut::<WmState>() {
            if let Some(view) = &mut self.vr {
                if view.handle_event(cx, event, state.vr.look, state.vr.recenter, state.vr.headset()) {
                    cx.redraw_area(self.area);
                }
            }
            if let Event::MouseMove(e) = event {
                if state.vr.active() && state.vr.pointer != Some((e.abs.x, e.abs.y)) {
                    state.vr.pointer = Some((e.abs.x, e.abs.y));
                    if let Some(view) = &mut self.vr {
                        view.move_marker(cx, &mut self.draw_vr_marker, state.vr.pointer);
                    }
                }
            }
        }
        if let Some(ne) = self.next_frame.is_event(event) {
            if self.animating {
                // A first frame after idle has no meaningful delta.
                let dt = if self.last_anim_time <= 0.0 {
                    1.0 / 60.0
                } else {
                    (ne.time - self.last_anim_time).clamp(0.001, 0.025)
                };
                self.last_anim_time = ne.time;
                if let Some(e) = &mut self.fullscreen_reveal {
                    e.step(dt);
                }
                self.step_anims(dt);
                if let Some(state) = scope.data.get_mut::<WmState>() {
                    state.spaces.step(dt);
                    state.dock_autohide.step(dt);
                }
                self.reap_closed();
                self.next_frame = cx.new_next_frame();
                cx.redraw_area(self.area);
            }
        }
        // The group strips are the desk's own chrome, drawn above every
        // tile: a press on one is taken here, before any tile is offered
        // the event. The child underneath is drawn BELOW the strip, so it
        // would never have claimed the press anyway — this only makes the
        // ordering explicit and stops the tab click doubling as a click
        // into whatever window happens to sit there.
        match event {
            Event::MouseDown(e) => {
                if self.hit_group_tab(cx, scope, e.abs) {
                    return;
                }
            }
            // A tab press that walks off the strip tears its window out of
            // the group; the WM takes the press over from there.
            Event::MouseMove(e) if self.pending_tab_drag.is_some() => {
                if self.tab_drag_escaped(cx, e.abs) {
                    return;
                }
            }
            Event::MouseUp(_) => self.pending_tab_drag = None,
            _ => {}
        }
        // Forward to tiles, TOPMOST FIRST. `Event::hits` (finger.rs) is a
        // first-wins claim: the first widget whose hit test succeeds marks
        // the event handled and every later `.hits()` call on it returns
        // `Hit::Nothing`. Offering the event in HashMap order (arbitrary,
        // unrelated to the visual stack) let a background tile claim a
        // click that landed on a float drawn over it — the float lost
        // input to whatever `self.items` happened to iterate first. Going
        // in reverse `zorder` (the frame's own back-to-front draw order)
        // makes the actually-topmost widget claim it instead; anything not
        // in `zorder` (a hidden workspace's tiles) is offered last, same
        // as before.
        let input=matches!(event,Event::MouseDown(_) | Event::MouseUp(_) | Event::MouseMove(_) | Event::Scroll(_) | Event::Pinch(_) | Event::KeyDown(_) | Event::KeyUp(_) | Event::TextInput(_));
        let mut items: Vec<WidgetRef> = self
            .zorder
            .iter()
            .rev()
            .filter(|c| !input || !self.minimized.contains(c))
            .filter_map(|c| self.items.get(c).cloned())
            .collect();
        for (client, item) in &self.items {
            if !input && !self.zorder.contains(client) {
                items.push(item.clone());
            }
        }
        if let Event::MouseMove(e) = event {
            if self.fullscreen_pointer(e.abs.y) {
                cx.redraw_area(self.area);
            }
        }
        // Scroll is NOT a captured hit: every area containing the point
        // receives it, so a wheel over a float would also scroll the tile
        // underneath. Deliver a scroll (or pinch) only to the TOPMOST
        // window under the pointer.
        let wheel_at = match event {
            Event::Scroll(e) => Some(e.abs),
            Event::Pinch(e) => Some(e.abs),
            _ => None,
        };
        if let Some(abs) = wheel_at {
            let top = self
                .zorder
                .iter()
                .rev()
                .find(|c| {
                    !self.minimized.contains(c) && self.anims
                        .get(c)
                        .map(|a| Self::lrect_to_rect(a.cur).contains(abs))
                        .unwrap_or(false)
                })
                .copied();
            if let Some(client) = top {
                if let Some(item) = self.items.get(&client).cloned() {
                    item.handle_event(cx, event, scope);
                }
            }
            return;
        }
        for item in items {
            item.handle_event(cx, event, scope);
        }
    }
}

/// Does the pointer at `y` want the plain fullscreen caption out? It comes
/// when the pointer touches the top edge and stays while it is over the
/// caption (`h` high, with a little room), then goes.
/// Whether a full-screen window takes the WM's plain caption: one whose caption is the desk's
/// (`draws_own` false: a foreign window, a module, an ended domain app), or a makepad window that
/// shows no window buttons of its own now (`leaves_buttons`).
pub fn takes_plain_caption(draws_own: bool, leaves_buttons: bool) -> bool {
    !draws_own || leaves_buttons
}

pub fn fullscreen_caption_wanted(open: bool, y: f64, h: f64) -> bool {
    if open { y < h + 8.0 } else { y <= 1.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadow_only_shades_the_rim_and_blends_each_corner_once() {
        use crate::shell::ui::rect;
        for (w, h) in [(1000.0, 720.0), (24.0, 28.0), (109.5, 23.0)] {
            let strips = shadow_strips(rect(-7.5, 14.0, w, h), rect(-31.5, -10.0, w + 48.0, h + 48.0));
            let mut area = 0.0;
            for (i, a) in strips.iter().enumerate() {
                area += a.size.x * a.size.y;
                for b in &strips[..i] {
                    if a.size.x == 0.0 { continue; }
                    assert!(a.pos.x + a.size.x <= b.pos.x || b.pos.x + b.size.x <= a.pos.x
                        || a.pos.y + a.size.y <= b.pos.y || b.pos.y + b.size.y <= a.pos.y);
                }
            }
            let outer = (w + 48.0) * (h + 48.0);
            assert_eq!(area, outer - (w - 24.0).max(0.0) * (h - 24.0).max(0.0));
            if w == 1000.0 { assert!(area < outer * 0.16); }
        }
    }

    #[test]
    fn boot_window_chrome_hits() {
        use makepad_widgets::makepad_draw::cx_draw::CxDraw;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut desk = cx.with_vm(WmDesk::script_new);
        let client = 7;
        let target = LRect::new(100.0, 60.0, 640.0, 480.0);
        let r = WmDesk::lrect_to_rect(target);
        desk.mark_domain(client);
        desk.anims.insert(client, TileAnim::settled(target, true));
        desk.zorder.push(client);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        let mut cx = Cx2d::new(&mut draw);
        let own = desk.draws_own_chrome(client);
        assert!(own);
        let settled = desk.settled_child_rect(target, client, false, false, 2.0);
        assert_eq!(settled, r);
        desk.draw_host_chrome(&mut cx, client, r, r.size.y, false, 1.0, 1.0);
        assert_eq!(desk.title_hits[0], (client, r, ChromeHit::Title));
        assert_eq!(desk.chrome_hit(r.pos + r.size * 0.5), Some((client, ChromeHit::Title)));
        for hit in [ChromeHit::Close, ChromeHit::Minimize, ChromeHit::Maximize] {
            let button = desk.chrome_button_rect(client, hit).unwrap();
            assert_eq!(desk.chrome_hit(button.pos + button.size * 0.5), Some((client, hit)));
        }
        let close = desk.chrome_button_rect(client, ChromeHit::Close).unwrap();
        assert_eq!(desk.chrome_hit(close.pos + dvec2(5.0, 0.5)), Some((client, ChromeHit::Resize(0, -1))));
        for (edge, x, y) in resize_edges(r) {
            assert_eq!(desk.chrome_hit(edge.pos + edge.size * 0.5), Some((client, ChromeHit::Resize(x, y))));
        }
        desk.title_hits.clear();
        desk.draw_host_chrome(&mut cx, client, r, r.size.y, true, 1.0, 1.0);
        assert_eq!(desk.title_hits.len(), 8);
        assert!(desk.title_hits.iter().all(|(_, _, hit)| matches!(hit, ChromeHit::Resize(..))));
        assert_eq!(desk.settled_child_rect(target, client, false, false, 2.0), settled);

        desk.title_hits.clear();
        desk.style.select(DesktopStyle::Omarchy);
        desk.style.step(1.0);
        desk.draw_host_chrome(&mut cx, client, r, r.size.y, false, 1.0, 1.0);
        assert_eq!(desk.title_hits.len(), 9);
        assert_eq!(desk.chrome_hit(r.pos + r.size * 0.5), Some((client, ChromeHit::Title)));
    }

    #[test]
    fn win11_snap_observes_own_chrome_and_the_desk_owns_restore() {
        use makepad_widgets::makepad_draw::cx_draw::CxDraw;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut desk = cx.with_vm(WmDesk::script_new);
        desk.style.select(DesktopStyle::Windows);
        desk.style.step(1.0);
        let client = 7;
        let r = LRect::new(-900.0, 40.0, 800.0, 572.0);
        desk.anims.insert(client, TileAnim::settled(r, true));
        desk.zorder.push(client);
        let button = crate::shell::ui::rect(-192.0, 40.0, 46.0, 32.0);
        let p = button.pos + button.size * 0.5;
        assert_eq!(desk.snap_anchor(p, Some(client)), Some((client, button)));
        assert_eq!(desk.chrome_hit(p), None);
        assert_eq!(desk.snap_anchor(p, None), None);
        assert_eq!(desk.snap_anchor(p + dvec2(46.0, 0.0), Some(client)), None);
        desk.host_buttons.insert(client);
        assert_eq!(desk.snap_anchor(p, Some(client)), None);
        desk.host_buttons.clear();
        desk.maximized.insert(client);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        let mut cx = Cx2d::new(&mut draw);
        desk.draw_host_chrome(&mut cx, client, WmDesk::lrect_to_rect(r), r.h, true, 1.0, 1.0);
        assert_eq!(desk.title_hits, [(client, button, ChromeHit::Maximize)]);
        assert_eq!(desk.chrome_hit(p), Some((client, ChromeHit::Maximize)));
        assert_eq!(desk.snap_anchor(p, Some(client)), Some((client, button)));
    }

    #[test]
    fn classic_hosted_restore_uses_the_caption_slot_only_with_controls() {
        use makepad_widgets::makepad_draw::cx_draw::CxDraw;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut desk = cx.with_vm(WmDesk::script_new);
        desk.style.select(DesktopStyle::Windows2000);
        desk.style.step(1.0);
        let client = 7;
        desk.maximized.insert(client);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        let mut cx = Cx2d::new(&mut draw);
        let r = crate::shell::ui::rect(30.0, 0.0, 800.0, 572.0);
        desk.draw_host_chrome(&mut cx, client, r, r.size.y, true, 1.0, 1.0);
        assert_eq!(desk.title_hits, [(client, crate::shell::ui::rect(794.0, 2.0, 16.0, 14.0), ChromeHit::Maximize)]);
        desk.title_hits.clear();
        desk.host_buttons.insert(client);
        desk.draw_host_chrome(&mut cx, client, r, r.size.y, true, 1.0, 1.0);
        assert!(desk.title_hits.is_empty());
    }

    #[test]
    fn classic_caption_glyphs_are_the_windows_2000_bitmaps() {
        let bitmap = |hit, restore| {
            let mut rows = vec![vec![b'.'; 16]; 14];
            for &(x, y, w, h) in retro_glyph(hit, restore) {
                for row in &mut rows[y as usize..(y + h) as usize] {
                    for dot in &mut row[x as usize..(x + w) as usize] {
                        assert_eq!(*dot, b'.', "a translucent caption must not ink a dot twice");
                        *dot = b'#';
                    }
                }
            }
            // The 2 point bevel stays clear on every side.
            assert!(rows.iter().enumerate().all(|(y, row)| row.iter().enumerate()
                .all(|(x, dot)| *dot == b'.' || ((2..14).contains(&x) && (2..12).contains(&y)))));
            rows[2..11].iter().map(|row| String::from_utf8(row[3..12].to_vec()).unwrap()).collect::<Vec<_>>()
        };
        assert_eq!(bitmap(ChromeHit::Close, false), [
            ".........", ".##....##", "..##..##.", "...####..", "....##...",
            "...####..", "..##..##.", ".##....##", ".........",
        ]);
        assert_eq!(bitmap(ChromeHit::Minimize, false), [
            ".........", ".........", ".........", ".........", ".........",
            ".........", ".........", ".######..", ".######..",
        ]);
        assert_eq!(bitmap(ChromeHit::Maximize, false), [
            "#########", "#########", "#.......#", "#.......#", "#.......#",
            "#.......#", "#.......#", "#.......#", "#########",
        ]);
        assert_eq!(bitmap(ChromeHit::Maximize, true), [
            "..######.", "..######.", "..#....#.", "######.#.", "######.#.",
            "#....###.", "#....#...", "#....#...", "######...",
        ]);
    }

    #[test]
    fn classic_frame_reserves_four_points_only_when_restored() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut desk = cx.with_vm(WmDesk::script_new);
        desk.style.select(DesktopStyle::Windows2000);
        desk.style.step(1.0);
        let target = LRect::new(0.0, 0.0, 800.0, 572.0);
        for (client, title) in [(1, 0.0), (2, 20.0)] {
            if title > 0.0 { desk.desk_chrome.insert(client); }
            let child = |d: &WmDesk| d.settled_child_rect(target, client, false, false, 1.0);
            assert_eq!(child(&desk), crate::shell::ui::rect(4.0, 4.0 + title, 792.0, 564.0 - title));
            assert_eq!(desk.tile_extent(client), dvec2(8.0, 8.0 + title));
            desk.maximized.insert(client);
            assert_eq!(child(&desk), crate::shell::ui::rect(0.0, title, 800.0, 572.0 - title));
            desk.add_resize_hits(client, WmDesk::lrect_to_rect(target));
            assert!(desk.title_hits.is_empty());
            desk.maximized.remove(&client);
            assert_eq!(desk.tile_extent(client), dvec2(8.0, 8.0 + title));
        }
    }

    /// A macOS window over the whole screen, maximised or sized there, is square and unshadowed,
    /// and one at the screen's top leaves the pointer pushed against the edge to its app.
    #[test]
    fn a_macos_window_at_the_screen_edge_shows_and_takes_every_pixel() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut desk = cx.with_vm(WmDesk::script_new);
        let screen = LRect::new(0.0, 0.0, 1920.0, 1080.0);
        desk.shown_areas = vec![(0, screen)];
        let shadow = |desk: &WmDesk| WindowShadow::for_tile(&desk.style, false, desk.square(&1), 1.0).is_some();
        let resizes = |desk: &mut WmDesk, r: LRect| {
            desk.title_hits.clear();
            desk.add_resize_hits(1, WmDesk::lrect_to_rect(r));
            desk.title_hits.iter().map(|(_, _, hit)| *hit).collect::<Vec<_>>()
        };
        assert!(shadow(&desk));
        assert_eq!(resizes(&mut desk, LRect::new(40.0, 40.0, 800.0, 600.0)).len(), 8);
        let at_top = resizes(&mut desk, LRect::new(40.0, 0.0, 800.0, 600.0));
        assert!(at_top.len() == 5 && at_top.iter().all(|hit| !matches!(hit, ChromeHit::Resize(_, -1))));
        desk.filling.insert(1);
        assert!(!shadow(&desk));
        assert_eq!(resizes(&mut desk, screen).len(), 5, "it can still be made smaller");
        desk.filling.clear();
        desk.maximized.insert(1);
        assert!(!shadow(&desk));
        assert!(resizes(&mut desk, screen).is_empty());
        assert_eq!(desk.settled_child_rect(screen, 1, false, false, 1.0), WmDesk::lrect_to_rect(screen));
    }

    /// A square frame is strips on its edges alone: each point of the ring drawn once, in the
    /// colour of its bevel, and none of the window inside.
    #[test]
    fn a_square_frame_draws_its_edges_once_and_nothing_inside() {
        use crate::shell::{rgb, ui::rect};
        use makepad_widgets::makepad_draw::cx_draw::CxDraw;
        let (w, h, width) = (40, 30, CLASSIC_FRAME as i32);
        let face = rgb(212, 208, 200);
        let strips = raised_frame(rect(10.0, 20.0, w as f64, h as f64), CLASSIC_FRAME, face, 1.0);
        for (x, y) in (-1..=w).flat_map(|x| (-1..=h).map(move |y| (x, y))) {
            let p = dvec2(10.5 + x as f64, 20.5 + y as f64);
            let drawn: Vec<_> = strips.iter().filter(|(r, _)| r.contains(p)).map(|(_, c)| *c).collect();
            let (near, far) = (x.min(y), (w - 1 - x).min(h - 1 - y));
            let want = match (near.min(far), near < far) {
                (inset, _) if inset < 0 || inset >= width => vec![],
                (0, true) => vec![rgb(212, 208, 200)],
                (0, false) => vec![rgb(64, 64, 64)],
                (1, true) => vec![rgb(255, 255, 255)],
                (1, false) => vec![rgb(128, 128, 128)],
                _ => vec![face],
            };
            let bytes = |colors: &[Vec4f]| colors.iter().map(|c| [c.x, c.y, c.z, c.w].map(|v| (v * 255.0).round())).collect::<Vec<_>>();
            assert_eq!(bytes(&drawn), bytes(&want), "at {x},{y}");
        }

        // The desk draws them, and no quad over the window.
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut desk = cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            crate::shell::script_mod(vm);
            WmDesk::script_new(vm)
        });
        desk.style.select(DesktopStyle::Windows2000);
        desk.style.step(1.0);
        let root = DrawPass::new(&mut cx);
        root.set_size(&mut cx, dvec2(1280.0, 800.0));
        let mut list = DrawList2d::new(&mut cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        draw.begin_pass(&root, Some(1.0));
        let mut cx = Cx2d::new(&mut draw);
        list.begin_always(&mut cx);
        desk.draw_window_frame(&mut cx, rect(10.0, 20.0, 400.0, 300.0), 1.0, 1.0);
        assert_eq!(desk.chrome.draw_vars.area, Area::Empty);
        list.end(&mut cx);
        drop(cx);
        draw.end_pass(&root);
    }

    #[test]
    fn focus_lifts_both_shadow_layers_only_on_rounded_windows() {
        let mut style = StyleTween::default();
        for family in DesktopStyle::ALL {
            style.select(family);
            style.step(1.0);
            for dark in [false, true] {
                style.dark = dark;
                let shadow = |focus| WindowShadow::for_tile(&style, false, false, focus);
                if !matches!(family, DesktopStyle::Macos | DesktopStyle::Windows) {
                    assert!(shadow(1.0).is_none());
                    continue;
                }
                assert!(WindowShadow::for_tile(&style, true, false, 1.0).is_none());
                assert!(WindowShadow::for_tile(&style, false, true, 1.0).is_none());
                let (low, mid, high) = (shadow(0.0).unwrap(), shadow(0.5).unwrap(), shadow(1.0).unwrap());
                assert_eq!(high.radius, if family == DesktopStyle::Macos { 10.0 } else { 8.0 });
                for (a, b, c) in [(low.key, mid.key, high.key), (low.ambient, mid.ambient, high.ambient)] {
                    assert!(a.sigma < b.sigma && b.sigma < c.sigma);
                    assert!(a.y < b.y && b.y < c.y);
                    assert!(a.alpha < b.alpha && b.alpha < c.alpha);
                }
                if family == DesktopStyle::Windows {
                    assert_eq!(high.key.alpha, if dark { 0.46 } else { 0.24 });
                    assert_eq!(high.ambient.alpha, if dark { 0.28 } else { 0.12 });
                    assert_eq!(high.rim, if dark { 0.10 } else { 0.14 });
                    assert_eq!(high.outline, 0.0);
                } else {
                    assert_eq!(high.key.alpha, if dark { 0.58 } else { 0.36 });
                    assert_eq!(high.ambient.alpha, if dark { 0.36 } else { 0.16 });
                    assert_eq!(high.rim, if dark { 0.20 } else { 0.45 });
                }
                let r = rect(50.0, 60.0, 300.0, 200.0);
                let bounds = high.bounds(r, SHADOW_REACH);
                assert!(bounds.pos.x <= r.pos.x - 78.0);
                assert!(bounds.pos.y + bounds.size.y >= r.pos.y + r.size.y + 98.0);
                let strips = shadow_strips(r, bounds);
                assert!(strips.iter().all(|s| s.is_inside_of(bounds) && !s.contains(r.center())));
                let shaded: f64 = strips.iter().map(|s| s.size.x * s.size.y).sum();
                assert_eq!(shaded, bounds.size.x * bounds.size.y - (r.size.x - 24.0) * (r.size.y - 24.0));
            }
        }
    }

    #[test]
    fn an_asked_size_is_the_size_the_app_is_told() {
        let asked = dvec2(900.0, 500.0);
        for (row, inset, title) in [
            ("own chrome, modern target", 0.0, 0.0),
            ("desk chrome", 0.0, 32.0),
            ("own chrome, classic target", CLASSIC_FRAME, 0.0),
        ] {
            let tile = asked + chrome_extent(inset, title);
            let inner = snap_child_rect(Rect {
                pos: dvec2(inset, inset),
                size: dvec2(tile.x - 2.0 * inset, tile.y - 2.0 * inset),
            }, 1.0);
            assert_eq!(dvec2(inner.size.x, inner.size.y - title), asked, "{row}");
        }
        assert_eq!(
            (asked + chrome_extent(0.0, 32.0), asked + chrome_extent(0.0, 0.0)),
            (dvec2(900.0, 532.0), dvec2(900.0, 500.0)),
            "the desk adds only what it draws"
        );
    }

    #[test]
    fn a_window_to_hide_is_looked_at_once_when_its_wait_ends() {
        let v = |hidden: bool, since: Option<f64>| Visibility { hidden, unseen_since: since };
        assert_eq!(next_hide_check([].iter(), 10.0), None);
        assert_eq!(next_hide_check([v(false, None), v(true, Some(9.9))].iter(), 10.0), None, "seen, or hidden already");
        let left = next_hide_check([v(false, Some(9.8)), v(false, Some(9.7))].iter(), 10.0).unwrap();
        assert!((left - 0.1).abs() < 1e-9, "the soonest: {left}");
        assert_eq!(next_hide_check([v(false, Some(1.0))].iter(), 10.0), None, "past its wait and not hidden (no frame of its own yet): no poll");
    }

    #[test]
    fn the_plain_fullscreen_caption_comes_at_the_top_edge_and_goes_when_the_pointer_does() {
        assert!(!fullscreen_caption_wanted(false, 40.0, 28.0));
        assert!(!fullscreen_caption_wanted(false, 5.0, 28.0), "near the edge is not touching it");
        assert!(fullscreen_caption_wanted(false, 0.0, 28.0));
        // whose it is: the desk's caption's, and a makepad window's that shows no window buttons
        // of its own (a picture-only full-screen window); never one with its own
        assert!(takes_plain_caption(false, false));
        assert!(takes_plain_caption(true, true), "a makepad window that leaves its buttons to the WM");
        assert!(!takes_plain_caption(true, false), "a makepad window with its own buttons");
        assert!(fullscreen_caption_wanted(true, 30.0, 28.0), "stays while over the caption");
        assert!(!fullscreen_caption_wanted(true, 80.0, 28.0));
    }

    /// A monospace stand-in for a real font: every character is one unit
    /// wide, so a width is just a character count.
    fn mono(s: &str) -> f64 {
        s.chars().count() as f64
    }

    #[test]
    fn the_wash_starts_at_the_glass_and_ends_gone() {
        for glass in [0.84f32, 0.88] {
            assert!((wash_alpha(glass, 0.0) - glass).abs() < 1.0e-6);
            assert_eq!(wash_alpha(glass, 1.0), 0.0);
        }
    }

    #[test]
    fn the_wash_never_lets_more_wallpaper_through_than_the_glass_does() {
        // The flicker this replaces: with `glass * (1 - arrival)` the pair
        // uncovers 0.28 of the wallpaper mid-crossfade against 0.12 at the
        // ends. Coverage must never dip below the glass while the content
        // is opaque, at any point of the fade.
        for glass in [0.84f32, 0.88] {
            let mut prev = f32::INFINITY;
            for step in 0..=200 {
                let arrival = step as f32 / 200.0;
                let covered = arrival + wash_alpha(glass, arrival) * (1.0 - arrival);
                assert!(
                    covered >= glass - 1.0e-4,
                    "glass {glass} arrival {arrival}: covered {covered}"
                );
                // ...and it only ever grows, so nothing brightens on the way.
                if prev.is_finite() {
                    assert!(covered >= prev - 1.0e-4, "arrival {arrival} went backwards");
                }
                prev = covered;
            }
            assert!((prev - 1.0).abs() < 1.0e-4);
        }
    }

    #[test]
    fn the_wash_retreats_monotonically() {
        let mut prev = 1.0f32;
        for step in 0..=100 {
            let wash = wash_alpha(0.88, step as f32 / 100.0);
            assert!(wash <= prev + 1.0e-6, "step {step}: {wash} > {prev}");
            prev = wash;
        }
    }

    #[test]
    fn the_groupbar_comes_off_the_child_not_the_tile() {
        let inner = Rect {
            pos: dvec2(10.0, 20.0),
            size: dvec2(400.0, 300.0),
        };
        // Not a group: the child keeps the whole interior.
        let (strip, child) = split_groupbar(inner, false);
        assert!(strip.is_none());
        assert_eq!(child, inner);

        let (strip, child) = split_groupbar(inner, true);
        let strip = strip.expect("a grouped leaf wears a strip");
        assert_eq!(strip.pos, inner.pos);
        assert_eq!(strip.size.x, inner.size.x);
        assert_eq!(strip.size.y, GROUPBAR_H);
        // The child starts under the strip and the two exactly tile the
        // interior — no row is drawn twice and none is lost.
        assert_eq!(child.pos.x, inner.pos.x);
        assert_eq!(child.pos.y, inner.pos.y + GROUPBAR_H);
        assert_eq!(child.size.x, inner.size.x);
        assert_eq!(strip.size.y + child.size.y, inner.size.y);
    }

    #[test]
    fn a_short_tile_keeps_most_of_its_window() {
        // A third of the tile is the cap; below 3px there is no strip at
        // all rather than a one-pixel smear.
        let short = Rect {
            pos: dvec2(0.0, 0.0),
            size: dvec2(200.0, 30.0),
        };
        let (strip, child) = split_groupbar(short, true);
        assert_eq!(strip.expect("still a strip").size.y, 10.0);
        assert_eq!(child.size.y, 20.0);

        let tiny = Rect {
            pos: dvec2(0.0, 0.0),
            size: dvec2(200.0, 2.0),
        };
        let (strip, child) = split_groupbar(tiny, true);
        assert!(strip.is_none());
        assert_eq!(child, tiny);
    }

    #[test]
    fn tabs_are_equal_width_and_leave_no_seam() {
        // 101 is deliberately indivisible by 3: the spans must still meet.
        for (w, n) in [(300.0, 3), (101.0, 3), (7.0, 5), (400.0, 1)] {
            let mut prev_end = 0.0;
            let mut widths = Vec::new();
            for i in 0..n {
                let (x0, x1) = tab_span(w, i, n);
                assert_eq!(x0, prev_end, "seam between tab {} and {}", i - 1, i);
                assert!(x1 >= x0);
                widths.push(x1 - x0);
                prev_end = x1;
            }
            assert_eq!(prev_end, w.floor(), "the tabs must cover the strip");
            // "Equal widths": within the one pixel rounding can cost.
            let min = widths.iter().cloned().fold(f64::MAX, f64::min);
            let max = widths.iter().cloned().fold(f64::MIN, f64::max);
            assert!(max - min <= 1.0, "w={} n={} widths={:?}", w, n, widths);
        }
    }

    #[test]
    fn a_title_is_cut_in_the_middle_not_at_the_end() {
        // Fits: untouched.
        assert_eq!(elide_middle("terminal", 20.0, mono), "terminal");
        // Does not fit: the head AND the tail survive, and the result is
        // inside the budget.
        let cut = elide_middle("makepad-example-splash", 11.0, mono);
        assert!(mono(&cut) <= 11.0, "{:?}", cut);
        assert_eq!(cut, "makep\u{2026}plash");
        // The head takes the odd character when the budget is uneven.
        assert_eq!(elide_middle("abcdefghij", 6.0, mono), "abc\u{2026}ij");
        assert_eq!(elide_middle("abcdefghij", 5.0, mono), "ab\u{2026}ij");
        // One more character would not have fit — the cut is maximal.
        assert_eq!(mono(&cut), 11.0);
        // Nothing fits: the ellipsis alone, never a panic.
        assert_eq!(elide_middle("terminal", 1.0, mono), "\u{2026}");
        assert_eq!(elide_middle("", 0.0, mono), "");
    }

    #[test]
    fn a_tab_click_survives_a_shaky_hand() {
        let start = dvec2(400.0, 53.0);
        // A click that wobbles a few pixels is still a click.
        assert!(!tab_press_escaped(start, start));
        assert!(!tab_press_escaped(start, dvec2(405.0, 56.0)));
        assert!(!tab_press_escaped(start, dvec2(391.0, 44.0)));
        // Past the threshold in either axis, either direction, it tears.
        assert!(tab_press_escaped(start, dvec2(410.0, 53.0)));
        assert!(tab_press_escaped(start, dvec2(390.0, 53.0)));
        assert!(tab_press_escaped(start, dvec2(400.0, 90.0)));
        assert!(tab_press_escaped(start, dvec2(400.0, 20.0)));
    }

    #[test]
    fn a_revealed_group_member_never_pops_in() {
        let rect = LRect::new(0.0, 0.0, 400.0, 300.0);
        // A genuinely new window opens from 87% and fades up.
        let opened = TileAnim::new(rect, true);
        let (scale, fade) = opened.popin();
        assert_eq!(scale, POPIN_SCALE);
        assert_eq!(fade, 0.0);

        // A tab switch reveals a window that was already running: full
        // size and fully opaque on its very first frame, and its drawn
        // rect is the target, not a tween start.
        let revealed = TileAnim::settled(rect, true);
        assert_eq!(revealed.popin(), (1.0, 1.0));
        assert_eq!(revealed.cur, rect);
        assert_eq!(revealed.target, rect);
        assert!(revealed.close_t.is_none());
        // And it stays there — nothing left to animate.
        let mut revealed = revealed;
        assert!(!revealed.step(1.0 / 60.0));
        assert_eq!(revealed.popin(), (1.0, 1.0));
        assert_eq!(revealed.cur, rect);
    }

    #[test]
    fn curves_are_eased_and_bounded() {
        assert_eq!(ease_out_quint(0.0), 0.0);
        assert!((ease_out_quint(1.0) - 1.0).abs() < 1e-6);
        // easeOutQuint is far past halfway at the halfway point.
        assert!(ease_out_quint(0.5) > 0.85, "{}", ease_out_quint(0.5));
        // Monotone, always inside [0,1].
        let mut prev = 0.0;
        for i in 0..=100 {
            let v = ease_out_quint(i as f64 / 100.0);
            assert!(v >= prev - 1e-9 && (0.0..=1.0).contains(&v));
            prev = v;
        }
        // almostLinear stays close to the diagonal.
        for i in 0..=10 {
            let t = i as f64 / 10.0;
            assert!((almost_linear(t) - t).abs() < 0.16, "t={}", t);
        }
        // Out of range input is clamped, not extrapolated.
        assert_eq!(ease_out_quint(-1.0), 0.0);
        assert!((ease_out_quint(2.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn a_linear_bezier_is_the_identity() {
        for i in 0..=10 {
            let t = i as f64 / 10.0;
            assert!((bezier(1.0 / 3.0, 1.0 / 3.0, 2.0 / 3.0, 2.0 / 3.0, t) - t).abs() < 1e-3);
        }
    }

    #[test]
    fn tiles_settle_on_target_and_close_after_the_out_animation() {
        let a = LRect::new(0.0, 0.0, 100.0, 100.0);
        let b = LRect::new(200.0, 0.0, 100.0, 100.0);
        let mut anim = TileAnim::new(a, false);
        anim.retarget(b);
        assert_eq!(anim.cur, a);
        // The spring settles exactly on the target well inside a second.
        for _ in 0..60 {
            anim.step(1.0 / 60.0);
        }
        assert_eq!(anim.cur, b);
        assert!(!anim.moving());
        assert!(!anim.step(1.0 / 60.0) || anim.open_t < 1.0);

        // Opening: starts at 87% and fully faded out.
        let mut opening = TileAnim::new(a, true);
        let (scale, fade) = opening.popin();
        assert!((scale - POPIN_SCALE).abs() < 1e-9 && fade == 0.0);
        for _ in 0..30 {
            opening.step(1.0 / 60.0);
        }
        assert_eq!(opening.popin(), (1.0, 1.0));

        // Closing: the 220ms frozen-frame zoom-out, then reapable.
        let mut closing = TileAnim::new(a, true);
        closing.open_t = 1.0;
        closing.close_t = Some(0.0);
        assert!(!closing.done_closing());
        for _ in 0..((DUR_WINDOWS_OUT * 60.0) as usize + 2) {
            closing.step(1.0 / 60.0);
        }
        assert!(closing.done_closing());
        let (scale, fade) = closing.popin();
        assert!((scale - POPIN_SCALE).abs() < 1e-9 && fade == 0.0);
    }

    /// The drag-jumble fix: `snap_to` (what `WmDesk` calls every frame for
    /// the client `WmState::dragging` names) must land EXACTLY on target
    /// with zero tween left running — unlike `retarget`, which restarted
    /// every frame would leave `cur` chasing a moving target forever, at a
    /// wobbling size once its independently-rounded edges disagree.
    #[test]
    fn drag_snap_lands_exactly_with_no_tween_left_running() {
        let a = LRect::new(0.0, 0.0, 900.0, 700.0);
        let mut anim = TileAnim::new(a, true);
        // A `retarget` mid-drag would leave this at 0.0 — chasing.
        let b = LRect::new(12.0, 5.0, 900.0, 700.0);
        anim.snap_to(b);
        assert_eq!(anim.cur, b);
        assert_eq!(anim.target, b);
        assert!(!anim.moving());
        assert_eq!(anim.move_t(), 1.0);
        // A further `step` never moves `cur`: the position tween has
        // nothing left to animate (open_t may still be settling).
        anim.step(1.0 / 60.0);
        assert_eq!(anim.cur, b);

        // Many snaps in a row (one pointer-move per frame, as a real drag
        // sends) never restart a tween: size stays byte-identical, so its
        // device-pixel rounding can never wobble between two values.
        let mut pos = b;
        for i in 1..=20 {
            pos = LRect::new(12.0 + i as f64, 5.0 + i as f64, 900.0, 700.0);
            anim.snap_to(pos);
            assert_eq!(anim.cur.w, 900.0);
            assert_eq!(anim.cur.h, 700.0);
            assert!(!anim.moving(), "a drag frame must never leave a tween running");
        }
        assert_eq!(anim.cur, pos);
    }

    #[test]
    fn domain_capture_follows_moves_after_paint_and_keeps_input_aligned() {
        check_domain_capture(false);
    }

    #[test]
    fn terminal_foreground_follows_moves_and_keeps_input_aligned() {
        check_domain_capture(true);
    }

    fn check_domain_capture(terminal: bool) {
        use crate::shell::ui::rect;
        use makepad_widgets::makepad_draw::cx_draw::CxDraw;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut desk = cx.with_vm(WmDesk::script_new);
        let item = WidgetRef::new_with_inner(Box::new(cx.with_vm(MpDomainView::script_new)));
        let id = 1;
        desk.items.insert(id, item.clone());
        desk.domain_clients.insert(id);
        desk.desk_chrome.insert(id);
        desk.zorder.push(id);
        let root = DrawPass::new(&mut cx);
        let size = dvec2(1280.0, 900.0);
        root.set_size(&mut cx, size);
        let mut list = DrawList2d::new(&mut cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        draw.begin_pass(&root, Some(2.0));
        let mut cx = Cx2d::new(&mut draw);
        list.begin_always(&mut cx);
        cx.begin_root_turtle(size, Layout::flow_overlay());

        let window = rect(10.0, 20.0, 320.0, 240.0);
        let title = rect(10.0, 20.0, 320.0, 32.0);
        let child = rect(10.0, 52.0, 320.0, 208.0);
        let key = |desk: &WmDesk, cx: &Cx2d, r: Rect| {
            let glass = (terminal && desk.composing).then_some(r);
            desk.capture_signature(cx, id, r, child.size, 1.0, 1.0, 7, glass)
        };
        let plain = key(&desk, &cx, window).unwrap();
        if terminal {
            desk.terminal_clients.insert(id);
            desk.composing = true;
        }
        let sig = key(&desk, &cx, window).unwrap();
        if terminal { assert_ne!(sig, plain); }
        let mut frame = WindowFrame::new_flat(&mut cx, "capture");
        frame.begin(&mut cx, window);
        item.borrow_mut::<MpDomainView>().unwrap().place_cached(&mut cx, child);
        frame.end(&mut cx);
        cx.set_key_focus(item.area());
        let pass = frame.pass_id();
        desk.desktop_frames.insert(id, frame);
        desk.capture_sigs.insert(id, TileCapture { sig, origin: window.pos, child_rect: child, hits: vec![(title, ChromeHit::Title)] });
        let shift = dvec2(410.5, 125.0);
        let moved = window.translate(shift);
        cx.passes[pass].paint_dirty = true;
        assert!(desk.reuse_capture(&mut cx, id, sig, moved.pos).is_none());
        assert!(desk.title_hits.is_empty());
        cx.passes[pass].paint_dirty = false;
        for delta in [shift, dvec2(65.0, 486.5), Vec2d::default()] {
            let r = window.translate(delta);
            desk.title_hits.clear();
            desk.anims.insert(id, TileAnim::settled(LRect::new(r.pos.x, r.pos.y, r.size.x, r.size.y), true));
            assert_eq!(key(&desk, &cx, r), Some(sig));
            let frame = desk.reuse_capture(&mut cx, id, sig, r.pos).unwrap();
            assert!(frame.frozen());
            assert_eq!(frame.pass_id(), pass);
            assert_eq!(desk.chrome_hit(title.center() + delta), Some((id, ChromeHit::Title)));
            assert_eq!(item.area().clipped_rect(&cx), child.translate(delta));
            assert_eq!(cx.keyboard.next_key_focus(), item.area());
            desk.desktop_frames.insert(id, frame);
        }
        // At the screen's top the window loses its upper resize edge, away from it it has it
        // again: neither place takes the hits saved in the other.
        desk.shown_areas = vec![(0, LRect::new(0.0, 0.0, size.x, size.y))];
        let top = window.translate(dvec2(0.0, -20.0));
        let at_top = key(&desk, &cx, top).unwrap();
        assert_ne!(at_top, sig);
        assert_eq!(key(&desk, &cx, top.translate(dvec2(300.0, 0.0))), Some(at_top));
        assert_eq!(key(&desk, &cx, window), Some(sig));
        desk.shown_areas.clear();
        let glass = terminal.then_some(moved);
        assert_ne!(desk.capture_signature(&cx, id, moved, child.size, 1.0, 1.0, 8, glass), Some(sig));
        assert_ne!(desk.capture_signature(&cx, id, moved, moved.size, 1.0, 1.0, 7, glass), Some(sig));
        assert_ne!(desk.capture_signature(&cx, id, moved, child.size, 0.5, 1.0, 7, glass), Some(sig));
        // Past the screen edge a domain's flat capture still holds the whole
        // window: a drag along the edge keeps reusing it.
        let off = window.translate(dvec2(-10.5, 0.0));
        assert_eq!(key(&desk, &cx, off), Some(sig));
        desk.group_tabs.insert(id, GroupTabs { members: vec![(id, "A".into()), (2, "B".into())], active: 0 });
        assert_eq!(key(&desk, &cx, moved), None);
        desk.group_tabs.clear();
        desk.terminal_clients.insert(id);
        desk.composing = true;
        assert_eq!(desk.capture_signature(&cx, id, moved, child.size, 1.0, 1.0, 7, None), None);
        assert_eq!(desk.capture_signature(&cx, id, moved, child.size, 1.0, 1.0, 7, Some(child.translate(shift))), None);
        assert_eq!(desk.capture_signature(&cx, id, moved, child.size, 1.0, 0.9999, 7, Some(moved)), None);
        desk.style.target = crate::desktop::DesktopStyle::Windows;
        assert_eq!(key(&desk, &cx, moved), None);
        desk.style.target = crate::desktop::DesktopStyle::Macos;
        desk.domain_clients.clear();
        assert_eq!(key(&desk, &cx, moved), None);
        desk.composing = false;
        assert_ne!(key(&desk, &cx, moved), key(&desk, &cx, window));
        assert_eq!(key(&desk, &cx, off), None, "in-process content clips at the screen edge");
        cx.end_pass_sized_turtle();
        list.end(&mut cx);
        drop(cx);
        draw.end_pass(&root);
    }

    /// A domain that draws its own caption is shown as the window: its surface carries the
    /// window's edge and rim over the shadow, with no capture filled first. While it fades in,
    /// the wash under it needs cutting at the edge too: it is captured, its surface plain.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn an_own_chrome_domain_draws_straight_onto_the_desk() {
        use makepad_widgets::makepad_draw::cx_draw::CxDraw;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut desk = cx.with_vm(WmDesk::script_new);
        let item = WidgetRef::new_with_inner(Box::new(cx.with_vm(MpDomainView::script_new)));
        let (id, alias) = (1, LentId { index: 900, gen: 1 });
        {
            let mut view = item.borrow_mut::<MpDomainView>().unwrap();
            view.child_window(&mut cx, &ChildWindowEvent {
                child: 1, window: LentId { index: 3, gen: 1 }, texture: alias, width: 640, height: 480, dpi: 2.0, title: String::new(),
            });
            view.child_frame(&mut cx, alias);
            view.first_frame_ago(60.0);
        }
        desk.items.insert(id, item.clone());
        desk.domain_clients.insert(id);
        desk.zorder.push(id);
        desk.anims.insert(id, TileAnim::settled(LRect::new(10.0, 20.0, 320.0, 240.0), true));
        let white = vec4(1.0, 1.0, 1.0, 1.0);
        let borders = BorderTheme { active: white, active_end: white, angle: 0.0, inactive: white };
        let root = DrawPass::new(&mut cx);
        let size = dvec2(1280.0, 900.0);
        root.set_size(&mut cx, size);
        let mut list = DrawList2d::new(&mut cx);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        draw.begin_pass(&root, Some(2.0));
        let mut cx = Cx2d::new(&mut draw);
        list.begin_always(&mut cx);
        cx.begin_root_turtle(size, Layout::flow_overlay());
        let mut scope = Scope::empty();
        desk.draw_tile(&mut cx, &mut scope, id, &borders);
        let edge = item.borrow::<MpDomainView>().unwrap().window_edge();
        assert!(desk.desktop_frames.is_empty(), "a finished surface is not captured");
        assert_eq!(edge.radius, 10.0);
        assert!(edge.rim.y > 0.0);
        item.borrow_mut::<MpDomainView>().unwrap().first_frame_ago(0.0);
        desk.draw_tile(&mut cx, &mut scope, id, &borders);
        assert!(desk.desktop_frames.contains_key(&id));
        assert_eq!(item.borrow::<MpDomainView>().unwrap().window_edge(), WindowEdge::default());
        cx.end_pass_sized_turtle();
        list.end(&mut cx);
        drop(cx);
        draw.end_pass(&root);
    }

    /// Three ordinary macOS windows clear of the dock: no backdrop scene,
    /// the wallpaper's held blur serves the dock. The frame a window's
    /// shadow reaches the dock's blur footprint, the desk composites again.
    #[test]
    fn the_desk_composites_only_while_something_reaches_the_glass() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut desk = cx.with_vm(WmDesk::script_new);
        let dock = Rect { pos: dvec2(660.0, 1000.0), size: dvec2(600.0, 70.0) };
        let footprints = [glass_footprint(dock, SHELL_GLASS_LEVEL)];
        let place = |desk: &mut WmDesk, client: ClientId, x: f64, y: f64| {
            desk.anims.insert(client, TileAnim::settled(LRect::new(x, y, 500.0, 400.0), false));
        };
        for (client, x) in [(1, 40.0), (2, 700.0), (3, 1360.0)] {
            place(&mut desk, client, x, 200.0);
            desk.zorder.push(client);
        }
        assert!(!desk.composes(true, false, &footprints));
        // Dragged down until only its shadow reaches the footprint.
        let shadow = WindowShadow::for_tile(&desk.style, false, false, 0.0).unwrap().bounds(Rect::default(), SHADOW_REACH);
        let edge = footprints[0].pos.y - 400.0 - (shadow.size.y + shadow.pos.y);
        place(&mut desk, 2, 700.0, edge - 1.0);
        assert!(!desk.composes(true, false, &footprints));
        place(&mut desk, 2, 700.0, edge + 1.0);
        assert!(desk.composes(true, false, &footprints));
        // On a mobile GPU the shell's glass keeps the wallpaper's blur under it.
        desk.held_glass = true;
        assert!(!desk.composes(true, false, &footprints));
        desk.held_glass = false;
        place(&mut desk, 2, 700.0, 200.0);
        assert!(!desk.composes(true, false, &footprints));
        // No bar along the top: a window flush there costs no backdrop.
        place(&mut desk, 1, 0.0, 0.0);
        assert!(!desk.composes(true, false, &footprints));
        place(&mut desk, 1, 40.0, 200.0);
        // A minimized-away window reaches nothing; one still flying does.
        place(&mut desk, 2, 700.0, 1010.0);
        desk.minimized.insert(2);
        assert!(!desk.composes(true, false, &footprints));
        desk.anims.get_mut(&2).unwrap().retarget(LRect::new(700.0, 200.0, 500.0, 400.0));
        assert!(desk.composes(true, false, &footprints));
        desk.minimized.clear();
        place(&mut desk, 2, 700.0, 200.0);
        // A terminal samples the stack itself; another layer under the glass
        // shows in it; with no glass shown nothing composites.
        desk.terminal_clients.insert(3);
        assert!(desk.composes(true, false, &footprints));
        desk.terminal_clients.clear();
        assert!(desk.composes(true, true, &footprints));
        assert!(!desk.composes(false, true, &footprints));
    }

    #[test]
    fn translation_keeps_framebuffer_size_on_every_pixel_grid() {
        for dpi in [1.0, 1.25, 1.5, 2.0, 3.0] {
            let size = dvec2(684.5, 853.1);
            let initial = snap_to_device(Rect { pos: dvec2(0.0, 0.0), size }, dpi);
            for step in 0..100 {
                let r = snap_to_device(Rect { pos: dvec2(step as f64 * 0.13, step as f64 * 0.17), size }, dpi);
                assert_eq!(r.size, initial.size);
                assert!((r.pos.x * dpi - (r.pos.x * dpi).round()).abs() < 1e-9);
                assert_eq!(snap_child_rect(r, dpi), r);
            }
        }
        let r = snap_to_device(Rect { pos: dvec2(10.25, 36.4), size: dvec2(684.5, 853.1) }, 2.0);
        assert_eq!(r.pos, dvec2(10.5, 36.5));
        assert_eq!(r.size, dvec2(684.5, 853.0));
    }

    #[test]
    fn border_theme_reads_the_theme_source() {
        // Tokyo night names no gradient of its own, so it wears
        // hyprland's default: cyan → green at 45°.
        let t = BorderTheme::from_theme_source(makepad_shell_kit::theme::BUNDLED_TOKYO_NIGHT_SPLASH);
        assert!((t.active.x - 0x33 as f32 / 255.0).abs() < 0.01);
        assert!((t.active_end.y - 1.0).abs() < 0.01);
        assert_ne!(t.active, t.active_end);
        assert_eq!(t.angle, 45.0);
        assert!((t.inactive.w - 0.85).abs() < 0.01);
        // A theme with one stop draws solid.
        let solid = BorderTheme::from_theme_source("    active_border: #ff0000\n");
        assert_eq!(solid.active, solid.active_end);
        // Two stops and an angle survive to the shader.
        let grad = BorderTheme::from_theme_source(
            "active_border: #26a269\nactive_border_end: #2ec27e\nactive_border_angle: 45.0\n",
        );
        assert_ne!(grad.active, grad.active_end);
        assert_eq!(grad.angle, 45.0);
    }

    /// `handle_event` dispatches `zorder` in reverse — the bug this fixes:
    /// a float drawn over a tile lost its click to whichever the desk's
    /// `HashMap<ClientId, WidgetRef>` happened to iterate first, because
    /// `Event::hits` claims a positional event FIRST-WINS regardless of
    /// the visual stack. Composing the SAME order the draw loops use, and
    /// reversing it for dispatch, makes the actually-topmost widget the
    /// one whose `hits()` call sees the point first.
    #[test]
    fn a_window_inside_another_is_covered_by_it() {
        let outer = LRect::new(0.0, 0.0, 100.0, 80.0);
        assert!(lrect_contains(outer, LRect::new(10.0, 10.0, 50.0, 50.0)));
        assert!(lrect_contains(outer, outer));
        assert!(!lrect_contains(outer, LRect::new(60.0, 10.0, 50.0, 50.0)));
        assert!(!lrect_contains(LRect::new(10.0, 10.0, 50.0, 50.0), outer));
    }

    /// A window under others is unseen only when they cover all of it, together: one
    /// window over it, two side by side over it, but not with a sliver left showing.
    #[test]
    fn a_window_is_covered_only_when_every_part_is_under_others() {
        let me = LRect::new(100.0, 100.0, 400.0, 300.0);
        assert!(!covered_by_union(me, &[]));
        assert!(covered_by_union(me, &[LRect::new(0.0, 0.0, 1000.0, 800.0)]), "a maximised window over it");
        let left = LRect::new(50.0, 50.0, 260.0, 400.0);
        let right = LRect::new(300.0, 80.0, 300.0, 400.0);
        assert!(covered_by_union(me, &[left, right]), "two windows together");
        assert!(!covered_by_union(me, &[left]), "one half still shows");
        let short = LRect::new(300.0, 80.0, 300.0, 300.0); // ends at y 380, me ends at 400
        assert!(!covered_by_union(me, &[left, short]), "a 20 pt strip at the bottom still shows");
        assert!(!covered_by_union(me, &[LRect::new(600.0, 600.0, 100.0, 100.0)]), "not overlapping");
    }

    #[test]
    fn what_shows_of_a_window_is_what_the_ones_above_leave() {
        use crate::shell::ui::rect;
        let area = |parts: &[Rect]| parts.iter().map(|r| r.size.x * r.size.y).sum::<f64>();
        let me = rect(100.0, 100.0, 400.0, 300.0);
        let shows = |over: &[Rect]| visible_parts(me, over.iter().copied(), 0.0);
        assert_eq!(shows(&[]), [me]);
        assert_eq!(shows(&[rect(500.0, 0.0, 50.0, 900.0)]), [me], "side by side");
        assert_eq!(shows(&[rect(0.0, 0.0, 300.0, 900.0)]), [rect(300.0, 100.0, 200.0, 300.0)]);
        assert_eq!(shows(&[me]), []);
        let hole = shows(&[rect(200.0, 200.0, 100.0, 50.0)]);
        assert_eq!(hole, [rect(100.0, 100.0, 400.0, 100.0), rect(100.0, 250.0, 400.0, 150.0), rect(100.0, 200.0, 100.0, 50.0), rect(300.0, 200.0, 200.0, 50.0)]);
        assert_eq!(area(&hole), 400.0 * 300.0 - 100.0 * 50.0);

        // Pixel by pixel: the parts are disjoint, and are just what no rect above covers.
        let mut seed = 7u64;
        let mut next = |n: u64| { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (seed >> 33) % n };
        for _ in 0..200 {
            let over: Vec<Rect> = (0..next(5)).map(|_| rect(next(40) as f64, next(40) as f64, (1 + next(30)) as f64, (1 + next(30)) as f64)).collect();
            let parts = visible_parts(rect(5.0, 5.0, 40.0, 40.0), over.iter().copied(), 0.0);
            for y in 0..50 {
                for x in 0..50 {
                    let p = dvec2(x as f64 + 0.5, y as f64 + 0.5);
                    let shown = (5..45).contains(&x) && (5..45).contains(&y) && !over.iter().any(|o| o.contains(p));
                    assert_eq!(parts.iter().filter(|r| r.contains(p)).count(), shown as usize, "{x},{y} under {over:?}");
                }
            }
        }
        // A crowd of small windows: few parts, and all that shows is in them.
        let crowd: Vec<Rect> = (0..50).map(|i| rect(110.0 + 7.0 * i as f64, 110.0 + 5.0 * i as f64, 4.0, 3.0)).collect();
        let parts = shows(&crowd);
        assert!(parts.len() <= 32);
        assert!(area(&parts) >= area(&[me]) - area(&crowd) && area(&parts) <= area(&[me]));

        assert_eq!(whole_pixels(rect(10.0, 10.0, 5.0, 5.0), 1.5).unwrap(), rect(10.0, 10.0, 22.0 / 1.5 - 10.0, 22.0 / 1.5 - 10.0));
        assert_eq!(whole_pixels(rect(10.2, 10.0, 0.7, 5.0), 1.0), None);
    }

    /// Three big windows on each other (Browser, System Settings, the DSO): the wallpaper and each
    /// window are drawn only where they show, and every pixel still has the same quad on top. A
    /// window that may be see-through hides nothing.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn stacked_windows_shade_each_pixel_once() {
        use crate::shell::ui::rect;
        use makepad_widgets::makepad_draw::cx_draw::CxDraw;
        use makepad_widgets::widget_async::with_isolate;
        let size = dvec2(1920.0, 1080.0);
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let (mut desk, layer, show) = cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            assert!(crate::eval_theme(vm, "wm_theme", makepad_shell_kit::theme::BUNDLED_TOKYO_NIGHT_SPLASH));
            crate::device_shaders::script_mod(vm);
            crate::window_frame::script_mod(vm);
            crate::run_view::script_mod(vm);
            crate::domain_view::script_mod(vm);
            crate::module_view::script_mod(vm);
            crate::shell::script_mod(vm);
            crate::desktop::script_mod(vm);
            crate::mobile_surface::script_mod(vm);
            phone::script_mod(vm);
            crate::stereo::script_mod(vm);
            super::script_mod(vm);
            crate::scene::script_mod(vm);
            let layer = vm.eval(script! {
                use mod.prelude.widgets.*
                use mod.widgets.*
                WallpaperLayer{ wallpaper := WmWallpaperView{width: Fill height: Fill SolidView{width: Fill height: Fill}} }
            });
            let show = vm.eval(script! { use mod.widgets.* WallpaperShow{} });
            (WmDesk::script_new_with_default(vm), WidgetRef::script_from_value(vm, layer), WidgetRef::script_from_value(vm, show))
        });
        show.borrow_mut::<crate::scene::WallpaperShow>().unwrap().layer = layer.clone();
        desk.wallpaper = layer.child(id!(wallpaper));
        desk.wallpaper_layer = layer.clone();
        desk.desk_rect = Rect { pos: Vec2d::default(), size };
        desk.style.select(DesktopStyle::Windows2000);
        desk.style.step(1.0);
        for (client, app) in [(1, "browser"), (2, "settings"), (3, "dso")] {
            let item = if app == "settings" {
                let vm_id = cx.alloc_splash_vm();
                let root = with_isolate(&mut cx, vm_id, |cx| cx.with_vm(|vm| {
                    let ui = vm.eval(script! { use mod.prelude.widgets.* View{} });
                    WidgetRef::script_from_value(vm, ui)
                }));
                let mut view = cx.with_vm(MpModuleView::script_new_with_default);
                view.set_root(&mut cx, client, vm_id, root);
                desk.module_clients.insert(client);
                WidgetRef::new_with_inner(Box::new(view))
            } else {
                let mut view = cx.with_vm(MpDomainView::script_new_with_default);
                let alias = LentId { index: 900 + client as u32, gen: 1 };
                view.child_window(&mut cx, &ChildWindowEvent {
                    child: client as u32, window: LentId { index: 3, gen: 1 }, texture: alias, width: 1492, height: 892, dpi: 1.0, title: String::new(),
                });
                view.child_frame(&mut cx, alias);
                view.first_frame_ago(60.0);
                desk.domain_clients.insert(client);
                WidgetRef::new_with_inner(Box::new(view))
            };
            desk.items.insert(client, item);
            desk.window_apps.insert(client, app.into());
            desk.zorder.push(client);
        }
        let place = |desk: &mut WmDesk, spots: [(f64, f64); 3]| {
            for (client, (x, y)) in (1..).zip(spots) {
                desk.anims.insert(client, TileAnim::settled(LRect::new(x, y, 1500.0, 900.0), client == 3));
            }
        };
        let white = vec4(1.0, 1.0, 1.0, 1.0);
        let borders = BorderTheme { active: white, active_end: white, angle: 0.0, inactive: white };
        let root = DrawPass::new(&mut cx);
        root.set_size(&mut cx, size);
        let mut list = DrawList2d::new(&mut cx);
        // A quad the window's pass draws: its shader, its rect and what its clip leaves of it.
        type Quad = (usize, Rect, Rect);
        // One frame as `draw_walk` orders it; its quads in paint order, and the draw calls they are.
        let mut frame = |cx: &mut Cx, desk: &mut WmDesk, cut: bool| -> (Vec<Quad>, usize) {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            draw.begin_pass(&root, Some(1.0));
            {
                let mut cx = Cx2d::new(&mut draw);
                list.begin_always(&mut cx);
                cx.begin_root_turtle(size, Layout::flow_overlay());
                layer.draw_walk_all(&mut cx, &mut Scope::empty(), Walk::fill());
                if cut { desk.covers = desk.find_covers(None, 1.0); }
                desk.uncover_wallpaper(&cx);
                for client in desk.zorder.clone() { desk.draw_tile(&mut cx, &mut Scope::empty(), client, &borders); }
                desk.covers.clear();
                show.draw_walk_all(&mut cx, &mut Scope::empty(), Walk::fill());
                cx.end_pass_sized_turtle();
                list.end(&mut cx);
            }
            draw.end_pass(&root);
            drop(draw);
            fn collect(cx: &Cx, list: DrawListId, out: &mut Vec<Quad>, calls: &mut usize) {
                let items = &cx.draw_lists[list].draw_items;
                for i in 0..items.len() {
                    if let Some(sub) = items[i].sub_list() { collect(cx, sub, out, calls); }
                    let (Some(call), Some(data)) = (items[i].draw_call(), items[i].instances.as_ref()) else { continue };
                    let map = &cx.draw_shaders[call.draw_shader_id.index].mapping;
                    let (Some(pos), Some(ext), Some(clip)) = (map.rect_pos, map.rect_size, map.draw_clip) else { continue };
                    let hidden = map.dyn_instances.inputs.iter().find(|input| input.id == id!(hidden)).map(|input| input.offset);
                    *calls += 1;
                    for q in data.chunks_exact(map.instances.total_slots) {
                        if hidden.is_some_and(|at| q[at] > 0.5) { continue; }
                        let at = |i: usize| dvec2(q[i] as f64, q[i + 1] as f64);
                        let r = Rect { pos: at(pos), size: at(ext) };
                        let (lo, hi) = (at(clip), at(clip + 2));
                        let lo = dvec2(r.pos.x.max(lo.x), r.pos.y.max(lo.y));
                        let hi = dvec2((r.pos.x + r.size.x).min(hi.x), (r.pos.y + r.size.y).min(hi.y));
                        out.push((call.draw_shader_id.index, r, Rect { pos: lo, size: dvec2((hi.x - lo.x).max(0.0), (hi.y - lo.y).max(0.0)) }));
                    }
                }
            }
            let (mut quads, mut calls) = (Vec::new(), 0);
            collect(cx, list.id(), &mut quads, &mut calls);
            (quads, calls)
        };
        // The wallpaper and the windows' contents, in screens; the chrome is thin.
        let shaded = |quads: &[Quad]| quads.iter().filter(|(_, r, _)| r.size.x > 1000.0 && r.size.y > 500.0)
            .map(|(_, _, seen)| seen.size.x * seen.size.y).sum::<f64>() / (size.x * size.y);
        let stacked = [(60.0, 40.0), (100.0, 80.0), (140.0, 120.0)];
        place(&mut desk, stacked);
        // The first frame draws the in-process app, which hides nothing before.
        frame(&mut cx, &mut desk, true);
        for spots in [stacked, [(60.0, 40.0), (100.0, 80.0), (-300.5, 500.0)], [(0.0, 0.0), (900.0, 300.0), (400.0, 90.0)]] {
            place(&mut desk, spots);
            let (whole, whole_calls) = frame(&mut cx, &mut desk, false);
            let (cut, cut_calls) = frame(&mut cx, &mut desk, true);
            assert_eq!(whole_calls, cut_calls, "the parts of a quad are one draw call");
            assert!(shaded(&whole) > 2.2, "{}", shaded(&whole));
            assert!((0.95..=1.05).contains(&shaded(&cut)), "{spots:?}: {}", shaded(&cut));
            for y in (0..1080).step_by(3) {
                for x in (0..1920).step_by(3) {
                    let p = dvec2(x as f64 + 0.5, y as f64 + 0.5);
                    let top = |quads: &[Quad]| quads.iter().rev().find(|(_, _, seen)| seen.contains(p)).map(|(shader, r, _)| (*shader, *r));
                    assert_eq!(top(&cut), top(&whole), "{spots:?} at {x},{y}");
                }
            }
        }

        // All over each other: the lower two draw nothing, and take the pointer where they were.
        place(&mut desk, [stacked[2]; 3]);
        let (cut, _) = frame(&mut cx, &mut desk, true);
        assert!(shaded(&cut) <= 1.05);
        let content = desk.items[&3].area().rect(&cx);
        assert_eq!([1, 3].map(|c| desk.items[&c].area().clipped_rect(&cx)), [content; 2]);

        // What may let the windows under it show hides nothing.
        let hides = |desk: &WmDesk| desk.find_covers(None, 1.0).iter().map(|(c, _)| *c).collect::<Vec<_>>();
        assert_eq!(hides(&desk), [1, 2, 3]);
        assert_eq!(desk.find_covers(Some(3), 1.0).len(), 2, "a tray dropdown");
        desk.anims.get_mut(&3).unwrap().open_t = 0.5;
        desk.anims.get_mut(&2).unwrap().close_t = Some(0.1);
        assert_eq!(hides(&desk), [1], "windows that fade");
        place(&mut desk, stacked);
        desk.window_apps.insert(3, "terminal".into());
        frame(&mut cx, &mut desk, true);
        assert_eq!(hides(&desk), [1, 2], "an app that may be see-through");
        desk.minimized.insert(2);
        assert_eq!(hides(&desk), [1]);
        desk.composing = true;
        assert_eq!(hides(&desk), [], "glass samples what is under it");
        desk.composing = false;
        // A rounded window hides what is well inside its corners, shown direct or from its capture;
        // its shadow and what shows of it are cut too.
        desk.minimized.clear();
        desk.window_apps.insert(3, "dso".into());
        desk.style.select(DesktopStyle::Macos);
        assert_eq!(hides(&desk), [], "while the style changes");
        for style in [DesktopStyle::Macos, DesktopStyle::Windows] {
            desk.style.select(style);
            desk.style.step(1.0);
            place(&mut desk, stacked);
            // The first frame draws the in-process app into its capture.
            frame(&mut cx, &mut desk, true);
            let covers = desk.find_covers(None, 1.0);
            assert_eq!(covers.iter().map(|(c, _)| *c).collect::<Vec<_>>(), [1, 2, 3], "{style:?}");
            if style == DesktopStyle::Macos { assert_eq!(covers[0].1, rect(66.0, 46.0, 1488.0, 888.0)); }
            let (whole, whole_calls) = frame(&mut cx, &mut desk, false);
            let (cut, cut_calls) = frame(&mut cx, &mut desk, true);
            assert_eq!(whole_calls, cut_calls, "{style:?}");
            assert!(shaded(&whole) > 2.2, "{style:?}: {}", shaded(&whole));
            assert!((0.95..=1.1).contains(&shaded(&cut)), "{style:?}: {}", shaded(&cut));
            // No shadow is drawn under a window above it: only its own reaches in past its edge.
            let top_window = covers[2].1;
            let within = Rect { pos: top_window.pos + dvec2(12.0, 12.0), size: top_window.size - dvec2(24.0, 24.0) };
            let shadow = desk.draw_shadow.draw_vars.draw_shader_id.unwrap().index;
            let under = |quads: &[Quad]| quads.iter().filter(|(shader, _, seen)| *shader == shadow && seen.size.x > 0.0 && seen.size.y > 0.0 && seen.intersects(within)).count();
            assert!(under(&whole) > 0 && under(&cut) == 0, "{style:?}: {}", under(&cut));
            // The rounded edge's shading runs along the edges only.
            let edged = [desk.window_surface.draw_vars.draw_shader_id.unwrap().index,
                desk.items[&3].borrow::<MpDomainView>().unwrap().edge_shader()];
            let frames = cut.iter().filter(|(shader, ..)| edged.contains(shader)).map(|(_, _, seen)| seen.size.x * seen.size.y).sum::<f64>();
            assert!(frames > 0.0 && frames < 0.06 * size.x * size.y, "{style:?}: {frames}");
            for y in (0..1080).step_by(3) {
                for x in (0..1920).step_by(3) {
                    let p = dvec2(x as f64 + 0.5, y as f64 + 0.5);
                    let top = |quads: &[Quad]| quads.iter().rev().find(|(_, _, seen)| seen.contains(p)).map(|(shader, r, _)| (*shader, *r));
                    assert_eq!(top(&cut), top(&whole), "{style:?} at {x},{y}");
                }
            }
        }
    }

    #[test]
    fn zorder_is_back_to_front_previews_last() {
        let closing: Vec<ClientId> = vec![9];
        let rest: Vec<ClientId> = vec![1, 2, 3];
        let previews: Vec<ClientId> = vec![3];
        let order = compose_zorder(&closing, &rest, &previews);
        // Closing first (bottom), then the non-preview rest in their given
        // order, the preview pulled out of the middle and moved to the
        // very top.
        assert_eq!(order, vec![9, 1, 2, 3]);
        // Reversed for dispatch: the float (3) is offered the event
        // before either tile, so it wins `Event::hits`'s first-wins claim.
        let dispatch: Vec<ClientId> = order.into_iter().rev().collect();
        assert_eq!(dispatch, vec![3, 2, 1, 9]);
        assert_eq!(dispatch[0], 3, "the preview must be tried first");

        // No previews: the rest keeps its own order, nothing moves.
        assert_eq!(compose_zorder(&[], &[1, 2], &[]), vec![1, 2]);
        // Everything closing and nothing else: unchanged.
        assert_eq!(compose_zorder(&[5, 6], &[], &[]), vec![5, 6]);
    }
}

/// Run `f` on a tile's host trait, whichever tile kind the widget is.
pub fn with_tile_host<R>(item: &WidgetRef, f: impl FnOnce(&mut dyn TileHost) -> R) -> Option<R> {
    if let Some(mut view) = item.borrow_mut::<MpRunView>() {
        return Some(f(&mut *view as &mut dyn TileHost));
    }
    if let Some(mut view) = item.borrow_mut::<MpModuleView>() {
        return Some(f(&mut *view as &mut dyn TileHost));
    }
    if let Some(mut view) = item.borrow_mut::<MpWaylandView>() {
        return Some(f(&mut *view as &mut dyn TileHost));
    }
    if let Some(mut view) = item.borrow_mut::<MpDomainView>() {
        return Some(f(&mut *view as &mut dyn TileHost));
    }
    None
}

// ======================================================================
// VR mode (crate::stereo): the source screen's windows as panels in 3D
// ======================================================================

/// What one frame of VR mode draws.
struct VrPlan {
    /// The source screen's shown windows, back to front, and their depths.
    clients: Vec<ClientId>,
    depths: HashMap<ClientId, f32>,
    /// The source screen (desk points): the layout the panels are placed by.
    source: LRect,
    /// Where the eye pair goes: the headset's slice, or `source` (preview).
    output: Rect,
    /// A headset shows the pair: the windows also stay flat on `source`.
    mirror: bool,
    /// A configured headset is absent: retain the shared 2D desktop.
    /// Explicit `screen = preview` still draws the SBS diagnostic view.
    mono_only: bool,
    /// The headset screen's EDID identity (when sysfs gave one); only
    /// meaningful with `mirror`.
    headset_identity: Option<([u8; 3], u16)>,
    headset: Option<String>,
    params: StereoParams,
    look: (f32, f32),
    recenter: u32,
    pointer: Option<(f64, f64)>,
    physical_pointer: Option<(f64, f64)>,
}

struct VrLensPlan {
    optics: Optics,
    params: StereoParams,
    output: Rect,
}

/// This frame's VR plan, `None` while VR mode is off. A source screen that
/// went away hands over to the active one.
fn vr_plan(state: &mut WmState, zorder: &[ClientId], minimized: &HashSet<ClientId>) -> Option<VrPlan> {
    let name = state.vr.source.clone()?;
    let live = state.screens.live_count();
    let found = (0..live).find(|&i| state.screens.screens[i].name == name && !state.screens.is_headset(i));
    let i = match found {
        Some(i) => i,
        None => {
            let screens = &state.screens;
            let i = if screens.is_headset(screens.active) { screens.main } else { screens.active };
            let i = i.min(live.saturating_sub(1));
            state.vr.source = Some(screens.screens[i].name.clone());
            i
        }
    };
    let source = state.screens.screens[i].rect;
    let headset = (0..live)
        .find(|&h| h != i && state.screens.is_headset(h))
        .map(|h| {
            let screen = &state.screens.screens[h];
            // Eye viewports cover the physical output. A desktop bar or
            // sliding pane must never crop or stretch the headset image,
            // including the settling frames of a mode-switch hotplug.
            state.screen_source.names.iter().position(|n| n == &screen.name)
                .and_then(|i| state.screen_source.geoms.get(i)).copied()
                .unwrap_or(screen.rect)
        });
    let out = headset.unwrap_or(source);
    let output = Rect { pos: dvec2(out.x, out.y), size: dvec2(out.w.max(2.0), out.h.max(1.0)) };
    let clients: Vec<ClientId> = zorder
        .iter()
        .copied()
        .filter(|c| state.screens.screen_of(*c) == Some(i) && !minimized.contains(c))
        .collect();
    let known = &state.clients;
    state.vr.retain(|c| known.contains_key(&c));
    // Slots go to the topmost window first, so overlapping windows keep
    // their stacking (the front one nearer).
    let depths = clients.iter().rev().map(|c| (*c, state.vr.depth_of(*c))).collect();
    let mono_only = headset.is_none() && state.vr.config.screen.is_some();
    state.vr.output = (!mono_only).then_some(out);
    Some(VrPlan {
        clients,
        depths,
        source,
        output,
        mirror: headset.is_some(),
        mono_only,
        headset_identity: state.vr.headset_identity(),
        headset: headset.and_then(|_| state.vr.headset().map(str::to_owned)),
        params: state.vr.config.params,
        look: state.vr.look,
        recenter: state.vr.recenter,
        pointer: state.vr.pointer,
        physical_pointer: state.vr.physical_pointer,
    })
}

impl WmDesk {
    /// Invert the very same camera used by the monitor and stereo view.
    /// A drag retains its original viewport even if it leaves that screen.
    pub fn vr_pointer(&self, point: Vec2d, captured: Option<Rect>) -> Option<(Vec2d, Option<ClientId>, Rect)> {
        let (view, source, output) = self.vr_desktop?;
        let viewport = if let Some(captured) = captured {
            captured
        } else if source != output && source.contains(point) {
            view.mirror
        } else if output.contains(point) {
            let mut eye = output;
            eye.size.x *= 0.5;
            if point.x >= eye.pos.x + eye.size.x { eye.pos.x += eye.size.x; }
            eye
        } else { return None; };
        let logical = view.unmap(point, viewport);
        let client = viewport.contains(point).then(|| self.vr_targets.iter()
            .find(|(_, rect)| rect.contains(logical)).map(|(client, _)| *client)).flatten();
        Some((logical, client, viewport))
    }

    pub fn vr_move_pointer(&mut self, cx: &mut Cx, pointer: Option<(f64, f64)>) {
        if let Some(view) = &mut self.vr {
            view.move_marker(cx, &mut self.draw_vr_marker, pointer);
        }
    }

    /// Draw outside WmScene's cached pass, including when that cache is
    /// reused. The eye pass belongs to this final consumer, so a new head
    /// pose does not make an unchanged 2D desktop paint again.
    pub fn draw_vr_output(&mut self, cx: &mut Cx2d) {
        if let (Some(lens), Some(view)) = (&self.vr_lens, &mut self.vr) {
            view.draw_lens(cx, &mut self.draw_vr_lens, &lens.optics, &lens.params,
                lens.output);
        }
    }

    /// One VR frame: the windows captured under the VR pass, both eyes
    /// drawn far to near with the pointer marker on top, the windows flat
    /// on their screen too when a headset shows the pair, then the lens
    /// pass into the output rect.
    fn draw_vr(&mut self, cx: &mut Cx2d, scope: &mut Scope, plan: VrPlan, borders: &BorderTheme) -> Option<VrLensPlan> {
        let mut view = match self.vr.take() {
            Some(view) => view,
            None => {
                let view = StereoView::new(cx, plan.recenter, plan.headset_identity);
                for line in view.tracker_status() {
                    log!("wm: vr tracker {}", line);
                }
                view
            }
        };
        let size = if plan.mono_only { dvec2(plan.output.size.x * 2.0, plan.output.size.y) } else { plan.output.size };
        let mut mirror_source = plan.source;
        if plan.mirror || plan.mono_only {
            let root_size = cx.owning_window_or_root_pass_size();
            if let Some(state) = scope.data.get_mut::<WmState>().filter(|s| crate::desktop::dock_shown(s)) {
                let dock = crate::desktop::dock_bounds(state, root_size);
                if dock.pos.x < mirror_source.x + mirror_source.w && dock.pos.x + dock.size.x > mirror_source.x
                    && dock.pos.y > mirror_source.y + mirror_source.h * 0.5 {
                    mirror_source.h = mirror_source.h.min(dock.pos.y - mirror_source.y);
                }
            }
        }
        view.begin(cx, size, plan.params.background);
        self.vr_capture = true;
        self.vr_frames.clear();
        for client in &plan.clients {
            self.draw_tile(cx, scope, *client, borders);
        }
        self.vr_capture = false;

        view.prepare(cx, plan.look, plan.recenter, plan.headset.as_deref(), plan.headset_identity, &plan.params);
        // The headset's own optics on its own screen only; the preview on
        // an ordinary display stays uncalibrated.
        let optics = view.optics(&plan.params, plan.mirror.then_some(plan.headset_identity.map(|id| id.0)), size);
        let desktop = view.desktop_view(plan.source, mirror_source, &optics);
        let source_rect = Self::lrect_to_rect(plan.source);
        self.vr_desktop = Some((desktop, source_rect, if plan.mono_only { Rect::default() } else { plan.output }));
        view.stamp(cx, &mut self.draw_vr, &optics, size);
        view.stamp(cx, &mut self.draw_vr_marker, &optics, size);
        let mut quads: Vec<(f32, ClientId, Rect, crate::stereo::Placement, f32)> = self
            .vr_frames
            .iter()
            .map(|(client, r, radius)| {
                let depth = plan.depths.get(client).copied().unwrap_or(plan.params.depth_min);
                let placed = desktop.place(*r, depth);
                (depth, *client, *r, placed, *radius)
            })
            .collect();
        // Painter's order: far to near (a stable sort keeps the stacking
        // order between windows at one depth).
        quads.sort_by(|a, b| b.0.total_cmp(&a.0));
        self.vr_targets = quads.iter().rev().map(|(_, client, rect, _, _)| (*client, *rect)).collect();
        // Chrome and hosted input must use the same stacking as both
        // rendered views, including a manually changed depth.
        let captured: HashSet<_> = quads.iter().map(|q| q.1).collect();
        let mut order = quads.iter().map(|q| q.1);
        for client in self.zorder.iter_mut().filter(|c| captured.contains(c)) {
            if let Some(next) = order.next() { *client = next; }
        }
        self.draw_vr.color = vec4(0.0, 0.0, 0.0, 0.0);
        for (_, client, _, placed, _) in &quads {
            if let Some(frame) = self.desktop_frames.get(client) {
                self.draw_vr.draw_vars.set_texture(0, frame.texture());
                view.draw_quad(cx, &mut self.draw_vr, placed, size);
            }
        }
        // The pointer marker, on the nearest window under the pointer, else
        // on a backdrop plane as far as the farthest window; pointer moves
        // rewrite its instances (`move_marker`), no redraw.
        let targets = quads.iter().rev().map(|(_, _, r, placed, _)| (*r, *placed)).collect();
        let far = plan.depths.values().copied().fold(plan.params.depth_min, f32::max);
        let backdrop = desktop.place(Self::lrect_to_rect(desktop.visible), far);
        let pointer = match plan.physical_pointer {
            Some((x, y)) => self.vr_pointer(dvec2(x, y), None).map(|(p, _, _)| (p.x, p.y)),
            None => plan.pointer,
        };
        view.draw_marker(cx, &mut self.draw_vr_marker, size, targets, desktop.visible, backdrop, pointer);
        view.end(cx);

        if plan.mirror || plan.mono_only {
            cx.begin_turtle(Walk::abs_rect(source_rect), Layout { clip_x: true, clip_y: true, ..Layout::flow_overlay() });
            self.draw_panel.alpha = 1.0;
            self.draw_panel.draw_abs(cx, source_rect);
            for (_, client, r, _, radius) in &quads {
                if let Some(frame) = self.desktop_frames.remove(client) {
                    let scaled = desktop.map_rect(*r);
                    let edge = WindowEdge { radius: *radius * (scaled.size.x / r.size.x.max(1.0)) as f32, ..WindowEdge::default() };
                    self.draw_window_surface(cx, &frame, scaled, edge, None, None);
                    self.desktop_frames.insert(*client, frame);
                }
            }
            cx.end_turtle();
        }

        let ready = !plan.mono_only && (!plan.mirror || view.output_ready(plan.headset_identity, size));
        self.vr = Some(view);
        ready.then_some(VrLensPlan { optics, params: plan.params, output: plan.output })
    }
}
