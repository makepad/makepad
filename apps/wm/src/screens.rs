//! Pure screen geometry for per-screen layouts on a wide Linux desktop.
//!
//! Nothing here touches a `Cx` or any platform type: every function takes
//! plain `LRect`s and primitives, so it unit-tests without a display and
//! without the GPU. The gate that decides whether per-screen behaviour runs
//! at all (`per_screen_enabled`) is a pure function for the same reason.
//!
//! Coordinate space: the same window-coordinate space as `MouseEvent.abs`
//! and the WM's own `LRect` (see `layout.rs`). On Linux direct this is the
//! wide desktop's window coordinates; callers must not feed this module
//! macOS/Windows `screens()` output, which is in OS display coordinates.

use std::collections::HashMap;

use makepad_wm_api::{screens_in_window, span_rect, ScreenSpan, SpanError, WmEvent, WmScreen};

use crate::layout::{transfer_client, ClientId, Detached, FullscreenMode, LRect, WmLayout, SCRATCHPAD};

/// How long (seconds) a screen name must stay missing before its windows
/// migrate: mode changes and `active=false` flaps must not scatter windows.
pub const REMOVAL_DEBOUNCE: f64 = 2.0;

/// Running the Linux direct backend and not the gallery. Otherwise
/// per-screen behaviour is off and the WM uses one fallback entry covering
/// the whole desk (today's behaviour). A mobile style does NOT turn it off:
/// the per-screen layouts are kept and only the active one is shown. How
/// many screens it takes is `screen_rects_for`'s business.
pub fn per_screen_enabled(linux_direct: bool, gallery: bool) -> bool {
    linux_direct && !gallery
}

/// The intersection of `screen` and `desk`; `None` if they don't overlap
/// (or touch only along an edge, which has zero area).
pub fn clip_to_desk(screen: LRect, desk: LRect) -> Option<LRect> {
    let x0 = screen.x.max(desk.x);
    let y0 = screen.y.max(desk.y);
    let x1 = (screen.x + screen.w).min(desk.x + desk.w);
    let y1 = (screen.y + screen.h).min(desk.y + desk.h);
    if x1 > x0 && y1 > y0 {
        Some(LRect::new(x0, y0, x1 - x0, y1 - y0))
    } else {
        None
    }
}

/// The per-screen rects the desk should use, left to right: each screen
/// that survives clipping is `(name, clip_to_desk(geom, desk))`, in the
/// same order as `names`/`geoms` (a screen fully off the desk is skipped).
///
/// - `per_screen` false (gallery, not Linux direct: macOS/Windows
///   `screens()` aren't desk coordinates): one fallback entry `("", desk)`.
/// - `named` false (the set is still the `""` fallback, see
///   `ScreenSet::is_named`): it takes at least two clipped screens to go
///   per-screen; fewer, or `names`/`geoms` disagreeing in length, gives the
///   fallback — today's single-screen behaviour.
/// - `named` true: a named set never falls back on a hotplug. One clipped
///   screen stays a named entry, so a lost screen goes through the removal
///   debounce; a length mismatch (names and geoms read mid-hotplug) or no
///   clipped screen at all gives an EMPTY Vec, which `ScreenSet::reconcile`
///   ignores (wait for the next publish).
pub fn screen_rects_for(
    per_screen: bool,
    named: bool,
    names: &[String],
    geoms: &[LRect],
    desk: LRect,
) -> Vec<(String, LRect)> {
    let fallback = || vec![("".to_string(), desk)];
    if !per_screen {
        return fallback();
    }
    if names.len() != geoms.len() {
        return if named { Vec::new() } else { fallback() };
    }
    let clipped: Vec<(String, LRect)> = names
        .iter()
        .zip(geoms.iter())
        .filter_map(|(name, geom)| clip_to_desk(*geom, desk).map(|r| (name.clone(), r)))
        .collect();
    let need = if named { 1 } else { 2 };
    if clipped.len() >= need {
        clipped
    } else if named {
        Vec::new()
    } else {
        fallback()
    }
}

/// Squared Euclidean distance from `(x, y)` to the nearest point of `r`
/// (zero when the point is inside or on its boundary).
fn dist_sq_to_rect(x: f64, y: f64, r: &LRect) -> f64 {
    let dx = if x < r.x {
        r.x - x
    } else if x > r.x + r.w {
        x - (r.x + r.w)
    } else {
        0.0
    };
    let dy = if y < r.y {
        r.y - y
    } else if y > r.y + r.h {
        y - (r.y + r.h)
    } else {
        0.0
    };
    dx * dx + dy * dy
}

/// Which screen a point belongs to. Edges are inclusive, so a point on a
/// seam shared by two screens belongs to the first of them in `rects`
/// order. Outside every screen (e.g. the dead band under a shorter screen
/// on a wide desktop), the nearest screen by Euclidean distance wins.
/// `None` only when `rects` is empty.
pub fn screen_at(rects: &[LRect], x: f64, y: f64) -> Option<usize> {
    if rects.is_empty() {
        return None;
    }
    for (i, r) in rects.iter().enumerate() {
        if x >= r.x && x <= r.x + r.w && y >= r.y && y <= r.y + r.h {
            return Some(i);
        }
    }
    rects
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            dist_sq_to_rect(x, y, a)
                .partial_cmp(&dist_sq_to_rect(x, y, b))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(i, _)| i)
}

/// A screen's usable tiling area: `rect` with `reserved_bottom` (the dock,
/// per that screen) removed from its bottom edge, then inset by
/// `gaps_out` on every side.
pub fn screen_area(rect: LRect, reserved_bottom: f64, gaps_out: f64) -> LRect {
    screen_area_top(rect, 0.0, reserved_bottom, gaps_out)
}

/// `screen_area` with `reserved_top` (the bar, where it floats over the
/// screen) also removed, from the top edge.
pub fn screen_area_top(rect: LRect, reserved_top: f64, reserved_bottom: f64, gaps_out: f64) -> LRect {
    let top = reserved_top.min(rect.h).max(0.0);
    let h = (rect.h - top - reserved_bottom).max(0.0);
    let w = (rect.w - gaps_out * 2.0).max(0.0);
    let h = (h - gaps_out * 2.0).max(0.0);
    LRect::new(rect.x + gaps_out, rect.y + top + gaps_out, w, h)
}

/// One physical screen and the layout that tiles it.
pub struct ScreenLayout {
    /// Connector name (`""` for the single fallback entry).
    pub name: String,
    /// Desk-clipped screen rect, before gaps and the dock reservation.
    pub rect: LRect,
    pub layout: WmLayout,
}

/// One client drawn fullscreen across `names`, a contiguous run of live
/// screens. The client stays in its `home` screen's layout (one of the
/// spanned screens), where it holds that workspace's true `Fullscreen`;
/// the desk draws it over the whole run instead of each spanned screen's
/// own layout.
#[derive(Clone, Debug, PartialEq)]
pub struct Span {
    pub client: ClientId,
    /// Connector names, left to right.
    pub names: Vec<String>,
    /// Index of the screen whose layout holds `client`.
    pub home: usize,
}

/// One `WmLayout` per screen, left to right in `screens()` order.
///
/// Index invariants (after every `reconcile`):
/// - `screens[..live_count()]` are the LIVE screens, index-aligned with the
///   last non-empty `reconcile` input.
/// - `screens[live_count()..]` are PENDING: missing from the input, waiting
///   out `REMOVAL_DEBOUNCE` with their layouts intact, at stale rects. They
///   are never drawn, never hit by the pointer, never a move-to-screen
///   source or target, and never made active.
/// - `active < live_count()` and `main < live_count()`.
/// - every span names live (or pending) screens only, each live screen
///   is covered by at most one SHOWN span (spans are per workspace, like
///   fullscreen), and a span's client holds the true `Fullscreen` of
///   its workspace on `home`, which is inside the span. With two or more
///   live screens every true `Fullscreen` has a span (see
///   `normalize_spans`).
pub struct ScreenSet {
    pub screens: Vec<ScreenLayout>,
    /// The pointer / explicit-focus screen: new windows, menus and
    /// workspace keys act here. Always a live screen.
    pub active: usize,
    /// The primary screen, from `main_name`, else 0. The dock sits here, so
    /// `reserved_bottom` (the dock's height) applies to this screen only.
    pub main: usize,
    /// In-session: the connector a migrated window came from, so it goes
    /// back when that screen returns.
    pub homes: HashMap<ClientId, String>,
    /// Screen name and the time it was first seen missing.
    pending_removal: Vec<(String, f64)>,
    /// The live screen the pointer was last seen on (`on_pointer`), so a
    /// crossing is a change of the POINTER's screen: a focus change that
    /// made another screen active is not undone by the next mouse move.
    /// Reset by `reconcile`, which may shift indices.
    pointer: Option<usize>,
    /// Clients drawn across one or more screens (see `Span`).
    spans: Vec<Span>,
    /// The bar's height while it floats over the top of every screen (a
    /// multi-screen desktop), else 0: the bar then sits in a strip above
    /// the desk and takes nothing from it. See `reserved_top_for`.
    pub bar_top: f64,
    /// The connector of a stereo headset screen (see `crate::stereo`): a
    /// screen of the desktop for windows, but no bar sits on it and shell
    /// surfaces open on the main screen instead.
    pub headset: Option<String>,
}

fn contains_rect(outer: LRect, inner: LRect) -> bool {
    outer.x <= inner.x
        && outer.y <= inner.y
        && outer.x + outer.w >= inner.x + inner.w
        && outer.y + outer.h >= inner.y + inner.h
}

/// How far a window moves when it goes from screen `src` to `dst`: not at
/// all when `dst` covers `src` (a merge into the whole desk keeps
/// positions), otherwise by the origin delta (same place on the new screen).
fn carry_offset(src: LRect, dst: LRect) -> (f64, f64) {
    if contains_rect(dst, src) {
        (0.0, 0.0)
    } else {
        (dst.x - src.x, dst.y - src.y)
    }
}

/// `a` and `b` (distinct) of one slice, both mutably.
fn two_mut<T>(v: &mut [T], a: usize, b: usize) -> (&mut T, &mut T) {
    assert_ne!(a, b);
    if a < b {
        let (l, r) = v.split_at_mut(b);
        (&mut l[a], &mut r[0])
    } else {
        let (l, r) = v.split_at_mut(a);
        (&mut r[0], &mut l[b])
    }
}

/// Put a client detached from screen `src_rect` on `dst`'s workspace `ws`;
/// `adopt` shifts its float and desktop-style rects by the screen offset and
/// fits them inside `area`.
fn place(src_rect: LRect, dst: &mut ScreenLayout, ws: usize, d: Detached, area: LRect, gap: f64) {
    dst.layout.ensure_desktop_slot(ws);
    let off = carry_offset(src_rect, dst.rect);
    dst.layout.adopt(ws, d, off, area, gap);
}

impl ScreenSet {
    /// Today's single-desk WM: one fallback entry named `""` over `desk`.
    pub fn new(layout: WmLayout, desk: LRect) -> Self {
        Self {
            screens: vec![ScreenLayout { name: String::new(), rect: desk, layout }],
            active: 0,
            main: 0,
            homes: HashMap::new(),
            pending_removal: Vec::new(),
            pointer: None,
            spans: Vec::new(),
            bar_top: 0.0,
            headset: None,
        }
    }

    /// Live screen `i` is the stereo headset's.
    pub fn is_headset(&self, i: usize) -> bool {
        i < self.live_count() && self.headset.as_deref().is_some_and(|h| self.screens[i].name == h)
    }

    pub fn active_layout(&self) -> &WmLayout {
        &self.screens[self.active].layout
    }

    pub fn active_layout_mut(&mut self) -> &mut WmLayout {
        &mut self.screens[self.active].layout
    }

    /// Which screen's layout holds `c`.
    pub fn screen_of(&self, c: ClientId) -> Option<usize> {
        self.screens.iter().position(|s| s.layout.workspace_of(c).is_some())
    }

    /// The active screen's focused client.
    pub fn focused_client(&self) -> Option<ClientId> {
        self.active_layout().focused_client()
    }

    pub fn all_clients(&self) -> Vec<ClientId> {
        self.screens.iter().flat_map(|s| s.layout.all_clients()).collect()
    }

    /// Every screen's rect, index-aligned with `screens` (a screen waiting
    /// out the removal debounce included, at the end).
    pub fn rects(&self) -> Vec<LRect> {
        self.screens.iter().map(|s| s.rect).collect()
    }

    /// Not the single `""` fallback any more (see `screen_rects_for`'s
    /// `named`).
    pub fn is_named(&self) -> bool {
        !(self.screens.len() == 1 && self.screens[0].name.is_empty())
    }

    /// How many screens are live; they are `screens[..live_count()]`, and
    /// the pending ones follow. Multi-screen behaviour (per-screen bar,
    /// move-to-screen, fullscreen as a span) is `live_count() >= 2`.
    pub fn live_count(&self) -> usize {
        self.screens.len() - self.pending_removal.len()
    }

    /// Make the live screen holding `c` active (`focus_client` on another
    /// screen's window). `None`, and `active` unchanged, when `c` is
    /// unknown or sits on a pending screen.
    pub fn activate_screen_of(&mut self, c: ClientId) -> Option<usize> {
        let i = self.screen_of(c).filter(|&i| i < self.live_count())?;
        self.active = i;
        Some(i)
    }

    /// Where a shell surface (menu, flyout, OSD, notifications) opened for
    /// live screen `i` draws: that screen's rect, or the active screen's
    /// when `i` is no longer live. `None` with fewer than two live screens:
    /// the surface keeps today's whole-overlay rect.
    pub fn surface_rect(&self, i: usize) -> Option<LRect> {
        let live = self.live_count();
        if live < 2 {
            return None;
        }
        let i = if i < live { i } else { self.active };
        // Nothing flat opens on a headset: the main screen takes it.
        let i = if self.is_headset(i) { self.main } else { i };
        // Below the screen's bar segment, as on one screen.
        self.screens.get(i).map(|s| screen_area_top(s.rect, self.reserved_top_for(i), 0.0, 0.0))
    }

    /// The windows every live screen shows (its visible workspace's),
    /// in screen order, each screen's in `clients_on` order: what the one
    /// dock or taskbar lists, the same whichever screen is active. One
    /// screen gives exactly its `clients_on(active)`.
    pub fn shown_clients(&self) -> Vec<ClientId> {
        self.screens[..self.live_count()]
            .iter()
            .flat_map(|s| s.layout.clients_on(s.layout.active))
            .collect()
    }

    /// The main screen's rect, where the dock sits; `None` with fewer than
    /// two live screens (the dock spans the whole overlay, as before).
    pub fn main_rect(&self) -> Option<LRect> {
        if self.live_count() < 2 || self.main >= self.live_count() {
            return None;
        }
        Some(self.screens[self.main].rect)
    }

    /// The clients fullscreen (SUPER+F) on the live screens, each screen's
    /// focused workspace: for the AI hub's local use (`local_use`), which
    /// counts a game's or a foreign window's. A maximised window (a span) is not.
    pub fn fullscreen_clients(&self) -> impl Iterator<Item = ClientId> + '_ {
        self.screens[..self.live_count()].iter().filter_map(|s| {
            let w = &s.layout.workspaces[s.layout.focus_ws()];
            w.fullscreen.filter(|_| w.fullscreen_mode == FullscreenMode::Fullscreen)
        })
    }

    /// The single live screen's focused workspace holds a true
    /// `Fullscreen` (a `Maximized` window is not one). With two or more
    /// live screens false: a fullscreen there is a span, see
    /// `main_fullscreen`.
    pub fn one_screen_fullscreen(&self) -> bool {
        if self.live_count() >= 2 {
            return false;
        }
        let layout = self.active_layout();
        let w = &layout.workspaces[layout.focus_ws()];
        w.fullscreen.is_some() && w.fullscreen_mode == FullscreenMode::Fullscreen
    }

    /// The main screen, where the dock sits, shows a window fullscreen:
    /// with two or more live screens, a shown span covers it (a `Current`
    /// span of a window on it, or any span reaching it; one whose
    /// workspace is switched away is not shown); on one screen, its
    /// focused workspace's true `Fullscreen`. A `Maximized` window is not
    /// fullscreen.
    pub fn main_fullscreen(&self) -> bool {
        let live = self.live_count();
        if live >= 2 {
            return self.main < live && self.spanned(self.main).is_some();
        }
        self.one_screen_fullscreen()
    }

    /// The dock's reservation on screen `i`: the dock sits on the main
    /// screen only, so every other screen keeps its full height.
    pub fn reserved_for(&self, i: usize, reserved_bottom: f64) -> f64 {
        if i == self.main {
            reserved_bottom
        } else {
            0.0
        }
    }

    /// The bar's reservation on screen `i`: `bar_top` (the bar floats over
    /// the top of every screen), except on a screen a shown span covers,
    /// whose bar segment is hidden under the span's window.
    pub fn reserved_top_for(&self, i: usize) -> f64 {
        if self.spanned(i).is_some() || self.is_headset(i) {
            0.0
        } else {
            self.bar_top
        }
    }

    /// Screen `i`'s tiling area (`screen_area` with the bar reserved per
    /// `reserved_top_for` and the dock only on the main screen), never
    /// narrower or shorter than one point, like the WM's single-desk area.
    pub fn area(&self, i: usize, reserved_bottom: f64, gaps_out: f64) -> LRect {
        let a = screen_area_top(
            self.screens[i].rect,
            self.reserved_top_for(i),
            self.reserved_for(i, reserved_bottom),
            gaps_out,
        );
        LRect::new(a.x, a.y, a.w.max(1.0), a.h.max(1.0))
    }

    /// The live screens as the app protocol reports them, left to right,
    /// in desk coordinates: the single unnamed fallback entry (and any
    /// other blank name) is called `screen<i>`, as a standalone app's
    /// unnamed screens are.
    pub fn live_wm_screens(&self) -> Vec<WmScreen> {
        self.screens[..self.live_count()]
            .iter()
            .enumerate()
            .map(|(i, s)| WmScreen {
                name: if s.name.is_empty() { format!("screen{i}") } else { s.name.clone() },
                x: s.rect.x,
                y: s.rect.y,
                w: s.rect.w,
                h: s.rect.h,
                primary: i == self.main,
            })
            .collect()
    }

    /// The screens `c` currently covers fullscreen, by protocol name: its
    /// span's screens while the span is SHOWN; while `c` instead holds a
    /// plain `Fullscreen` on its home (the span hidden by an overlap, or
    /// by one of its other screens pending removal), just the home screen,
    /// matching what is actually drawn; while `c`'s workspace is switched
    /// away (nothing drawn at all), the span's names, so a client told
    /// about a span it is not currently showing still knows what it is
    /// (Hyprland-style). On a single screen: that screen while `c` holds
    /// a true `Fullscreen` on its workspace (a `Maximized` one keeps the
    /// bar, so spans nothing).
    pub fn fullscreen_span_of(&self, c: ClientId) -> Option<Vec<String>> {
        let (i, ws) = self.fullscreen_at(c)?;
        if let Some((k, span)) = self.spans.iter().enumerate().find(|(_, s)| s.client == c) {
            if self.shown(k) {
                return Some(span.names.clone());
            }
            let layout = &self.screens[i].layout;
            if i < self.live_count()
                && ws == layout.active
                && !layout.scratchpad_open
                && !layout.desktop.minimized(c)
            {
                return self.live_wm_screens().get(i).map(|s| vec![s.name.clone()]);
            }
            return Some(span.names.clone());
        }
        if i >= self.live_count() || self.live_count() >= 2 {
            return None;
        }
        self.live_wm_screens().get(i).map(|s| vec![s.name.clone()])
    }

    /// `(screen, workspace)` of `c` while it holds the true `Fullscreen`
    /// of its workspace on a live screen.
    fn holds_fullscreen(&self, c: ClientId) -> Option<(usize, usize)> {
        self.fullscreen_at(c).filter(|&(i, _)| i < self.live_count())
    }

    /// `(screen, workspace)` of `c` while it holds the true `Fullscreen`
    /// of its workspace, on any screen (a pending one included).
    fn fullscreen_at(&self, c: ClientId) -> Option<(usize, usize)> {
        let i = self.screen_of(c)?;
        let layout = &self.screens[i].layout;
        let ws = layout.workspace_of(c)?;
        let w = &layout.workspaces[ws];
        (w.fullscreen == Some(c) && w.fullscreen_mode == FullscreenMode::Fullscreen).then_some((i, ws))
    }

    /// Leave `c`'s fullscreen space (if it has one): the window goes back
    /// to its desktop, as it was.
    fn drop_fullscreen(&mut self, c: ClientId, gap: f64, reserved_bottom: f64, gaps_out: f64) {
        if let Some((i, _)) = self.fullscreen_at(c) {
            let area = screen_area_top(self.screens[i].rect, self.bar_top, self.reserved_for(i, reserved_bottom), gaps_out);
            self.screens[i].layout.leave_fullscreen_space(c, area, gap);
        }
    }

    /// Resolve `names` against the live screens: the index range they
    /// cover and its bounding box, or why not (gone, no longer adjacent).
    fn resolve(&self, names: &[String]) -> Result<(std::ops::Range<usize>, LRect), SpanError> {
        let (range, (x, y, w, h)) = span_rect(&self.live_wm_screens(), &ScreenSpan::Screens(names.to_vec()), None)?;
        Ok((range, LRect::new(x, y, w, h)))
    }

    /// Draw `c` fullscreen across `span` (resolved against the live
    /// screens, `Current` being `c`'s own). `c` keeps its layout: when its
    /// screen is not part of the span it first moves to the span's
    /// leftmost screen (as move-to-screen would), a float there becomes a
    /// tile, and it takes its workspace's true `Fullscreen` and focus; its
    /// screen becomes active. A span already covering one of those screens
    /// (another client's, or `c`'s own earlier one) is replaced: that
    /// client leaves fullscreen. With one live screen this is just that
    /// screen's `Fullscreen` and no span is recorded. On an error nothing
    /// changes; an unknown client (or one on a pending screen) is `Empty`.
    pub fn set_span(
        &mut self,
        c: ClientId,
        span: &ScreenSpan,
        gap: f64,
        reserved_bottom: f64,
        gaps_out: f64,
    ) -> Result<(), SpanError> {
        let mut home = self.screen_of(c).filter(|&i| i < self.live_count()).ok_or(SpanError::Empty)?;
        let live = self.live_wm_screens();
        let (range, _) = span_rect(&live, span, Some(home))?;
        if self.live_count() >= 2 && !range.contains(&home) {
            let to = range.start;
            let rb = self.reserved_for(to, reserved_bottom);
            let top = self.bar_top;
            let (s, d) = two_mut(&mut self.screens, home, to);
            let offset = (d.rect.x - s.rect.x, d.rect.y - s.rect.y);
            let area = screen_area_top(d.rect, top, rb, gaps_out);
            if !transfer_client(&mut s.layout, &mut d.layout, c, offset, area, gap) {
                return Err(SpanError::Empty);
            }
            self.homes.remove(&c);
            home = to;
        }
        // Nothing is changed past this point unless the span is taken.
        if self.screens[home].layout.workspace_of(c).is_none() {
            return Err(SpanError::Empty);
        }
        // Replace `c`'s own span and every span SHOWN on these screens. A
        // span on a workspace that is switched away keeps its fullscreen,
        // like a hidden workspace's fullscreen on one screen.
        let displaced: Vec<ClientId> = self
            .spans
            .iter()
            .filter(|s| {
                s.client == c
                    || (self.visible(s) && s.names.iter().any(|n| live[range.clone()].iter().any(|l| &l.name == n)))
            })
            .map(|s| s.client)
            .collect();
        self.spans.retain(|s| !displaced.contains(&s.client));
        for other in displaced {
            if other != c {
                self.drop_fullscreen(other, gap, reserved_bottom, gaps_out);
            }
        }
        let area = screen_area_top(self.screens[home].rect, self.bar_top, self.reserved_for(home, reserved_bottom), gaps_out);
        if self.screens[home].layout.enter_fullscreen_space(c, area, gap).is_none() {
            return Err(SpanError::Empty);
        }
        self.active = home;
        if self.live_count() >= 2 {
            let names = live[range].iter().map(|s| s.name.clone()).collect();
            self.spans.push(Span { client: c, names, home });
        }
        Ok(())
    }

    /// `c` leaves its span and its fullscreen space (on a single screen
    /// too). True when it had either.
    pub fn clear_span(&mut self, c: ClientId, gap: f64, reserved_bottom: f64, gaps_out: f64) -> bool {
        let had_span = self.spans.iter().any(|s| s.client == c);
        self.spans.retain(|s| s.client != c);
        let had_fullscreen = self.fullscreen_at(c).is_some();
        self.drop_fullscreen(c, gap, reserved_bottom, gaps_out);
        had_span || had_fullscreen
    }

    /// `c` is gone (closed): its span is forgotten. Its fullscreen space went
    /// with the window (`WmLayout::remove`).
    pub fn forget_span(&mut self, c: ClientId) {
        self.spans.retain(|s| s.client != c);
    }

    /// `c`'s span, if it has one.
    pub fn span_of(&self, c: ClientId) -> Option<&Span> {
        self.spans.iter().find(|s| s.client == c)
    }

    /// Every recorded span.
    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    /// The span covering live screen `i` while it is SHOWN: its client
    /// still holds its `Fullscreen` on its home screen's visible
    /// workspace and is not minimized. A span whose workspace is switched
    /// away leaves its screens to their own layouts until it returns.
    fn shown_span(&self, i: usize) -> Option<&Span> {
        let name = &self.screens.get(i).filter(|_| i < self.live_count())?.name;
        self.spans
            .iter()
            .enumerate()
            .find(|(k, s)| s.names.contains(name) && self.shown(*k))
            .map(|(_, s)| s)
    }

    /// `span` could be drawn: its client holds its `Fullscreen` on its
    /// home screen's visible workspace (no open scratchpad, not
    /// minimized), and every screen it names is live and still adjacent
    /// (a screen waiting out its removal debounce hides the span).
    fn visible(&self, span: &Span) -> bool {
        let Some((home, ws)) = self.holds_fullscreen(span.client) else { return false };
        let layout = &self.screens[home].layout;
        home == span.home
            && ws == layout.active
            && !layout.scratchpad_open
            && !layout.desktop.minimized(span.client)
            && self.resolve(&span.names).is_ok()
    }

    /// Span `k` is drawn: visible, and no span set after it that is
    /// visible too covers one of its screens (a workspace switched back
    /// under a newer span: the newer one wins, the older one shows as its
    /// home layout's plain `Fullscreen` until the newer one ends).
    fn shown(&self, k: usize) -> bool {
        let span = &self.spans[k];
        self.visible(span)
            && !self.spans[k + 1..]
                .iter()
                .any(|t| t.names.iter().any(|n| span.names.contains(n)) && self.visible(t))
    }

    /// The span client under `(x, y)` and its home screen: the pointer is
    /// over a live screen a shown span covers. Input there belongs to the
    /// span's window, never to that screen's hidden layout.
    pub fn span_at(&self, x: f64, y: f64) -> Option<(ClientId, usize)> {
        let live = self.live_count();
        let rects: Vec<LRect> = self.screens[..live].iter().map(|s| s.rect).collect();
        let span = self.shown_span(screen_at(&rects, x, y)?)?;
        Some((span.client, span.home))
    }

    /// The home screen of the shown span covering live screen `i`.
    pub fn span_home(&self, i: usize) -> Option<usize> {
        self.shown_span(i).map(|s| s.home)
    }

    /// The client drawn across live screen `i`, if a shown span covers it.
    pub fn spanned(&self, i: usize) -> Option<ClientId> {
        self.shown_span(i).map(|s| s.client)
    }

    /// Each shown span's client and the bounding box of its screens'
    /// rects (desk coordinates, no gaps, no dock reservation).
    pub fn span_rects(&self) -> Vec<(ClientId, LRect)> {
        (0..self.spans.len())
            .filter(|&k| self.shown(k))
            .map(|k| &self.spans[k])
            .filter_map(|s| self.resolve(&s.names).ok().map(|(_, r)| (s.client, r)))
            .collect()
    }

    /// Restore the span invariants after anything that may have broken
    /// them (a reconcile, a layout change that ended a fullscreen):
    /// - a span whose client no longer holds its `Fullscreen` (closed,
    ///   floated, moved to another workspace, maximized) is forgotten;
    /// - a span naming a screen that waits out its removal debounce is
    ///   kept as it is (hidden, see `visible`): it continues if the screen
    ///   returns and is dropped when the removal expires;
    /// - a span whose names are no longer all live and adjacent, or whose
    ///   client is no longer on one of them, is dropped; the client keeps
    ///   its fullscreen space on its own screen;
    /// - with two or more live screens, a true `Fullscreen` without a span
    ///   (one taken on the single desk before a screen appeared) becomes
    ///   a span of its own screen, per workspace like the fullscreen it
    ///   was (hidden workspaces first, so the visible one is the newest).
    /// True when a span was added or removed.
    pub fn normalize_spans(&mut self) -> bool {
        let before = self.spans.clone();
        let mut kept = Vec::new();
        for mut span in std::mem::take(&mut self.spans) {
            let Some((home, _)) = self.fullscreen_at(span.client) else { continue };
            let home_named = span.names.contains(&self.screens[home].name);
            let pending = span.names.iter().any(|n| self.pending_removal.iter().any(|(p, _)| p == n));
            let ok = if pending {
                home_named
            } else {
                matches!(self.resolve(&span.names), Ok((range, _)) if range.contains(&home))
            };
            if ok {
                span.home = home;
                kept.push(span);
            }
        }
        self.spans = kept;
        if self.live_count() >= 2 {
            for i in 0..self.live_count() {
                let layout = &self.screens[i].layout;
                let mut order: Vec<usize> = (0..layout.workspaces.len()).collect();
                order.sort_by_key(|&ws| ws == layout.active);
                for ws in order {
                    let w = &self.screens[i].layout.workspaces[ws];
                    let Some(c) = w.fullscreen.filter(|_| w.fullscreen_mode == FullscreenMode::Fullscreen) else {
                        continue;
                    };
                    if !self.spans.iter().any(|s| s.client == c) {
                        self.spans.push(Span { client: c, names: vec![self.screens[i].name.clone()], home: i });
                    }
                }
            }
        }
        self.spans != before
    }

    /// Indices of the screens that are really there (not waiting out the
    /// removal debounce), left to right.
    fn live(&self) -> Vec<usize> {
        (0..self.live_count()).collect()
    }

    fn index_of(&self, name: &str) -> Option<usize> {
        self.screens.iter().position(|s| s.name == name)
    }

    /// A kept screen got `rect`: shift its floats by the move, keep them
    /// reachable, and hand the layout its new outer rect.
    fn set_rect(s: &mut ScreenLayout, rect: LRect, reserved_top: f64, reserved_bottom: f64, gaps_out: f64) {
        if s.rect != rect {
            // A screen that grew into, or shrank to part of, its old rect
            // (the "" desk renamed to a screen, a screen merged into the
            // desk) keeps its windows where they are; only a moved screen
            // carries them along.
            let (dx, dy) = if contains_rect(rect, s.rect) || contains_rect(s.rect, rect) {
                (0.0, 0.0)
            } else {
                (rect.x - s.rect.x, rect.y - s.rect.y)
            };
            s.layout.translate(dx, dy);
            s.layout.fit_floats(screen_area_top(rect, reserved_top, reserved_bottom, gaps_out));
        }
        s.layout.set_outer(rect);
        s.rect = rect;
    }

    /// Every client of screen `src` goes to `dst` on the same workspace
    /// number (scratchpad included), tiles re-inserted in focus order, each
    /// recorded in `homes` (an earlier home wins). `dst` keeps the focus it
    /// had on a workspace that already had one.
    fn migrate_all(&mut self, src: usize, dst: usize, gap: f64, reserved_bottom: f64, gaps_out: f64) {
        let src_name = self.screens[src].name.clone();
        let rb = self.reserved_for(dst, reserved_bottom);
        let top = self.bar_top;
        let (s, d) = two_mut(&mut self.screens, src, dst);
        let area = screen_area_top(d.rect, top, rb, gaps_out);
        // A fullscreen space does not travel: its window returns to its
        // desktop and goes with that.
        let src_area = screen_area_top(s.rect, top, 0.0, gaps_out);
        for c in s.layout.spaces.items().iter().filter_map(|sp| sp.fullscreen_client()).collect::<Vec<_>>() {
            s.layout.leave_fullscreen_space(c, src_area, gap);
        }
        for ws in 0..=SCRATCHPAD {
            let taken = s.layout.take_workspace_clients(ws);
            if taken.is_empty() {
                continue;
            }
            let prior = d.layout.workspaces[ws].focus;
            for t in taken {
                let c = t.client;
                place(s.rect, d, ws, t, area, gap);
                if !src_name.is_empty() {
                    self.homes.entry(c).or_insert_with(|| src_name.clone());
                }
            }
            if prior.is_some() {
                d.layout.workspaces[ws].focus = prior;
            }
        }
    }

    /// Clients whose home is screen `dst` go back to it from wherever they
    /// are now (same workspace number) and leave `homes`.
    fn return_home(&mut self, dst: usize, gap: f64, reserved_bottom: f64, gaps_out: f64) {
        let name = self.screens[dst].name.clone();
        let rb = self.reserved_for(dst, reserved_bottom);
        let top = self.bar_top;
        let mut back: Vec<ClientId> =
            self.homes.iter().filter(|(_, h)| **h == name).map(|(c, _)| *c).collect();
        back.sort();
        for c in back {
            self.homes.remove(&c);
            let Some(src) = self.screen_of(c) else { continue };
            if src == dst {
                continue;
            }
            let (s, d) = two_mut(&mut self.screens, src, dst);
            let Some(t) = s.layout.detach(c) else { continue };
            let area = screen_area_top(d.rect, top, rb, gaps_out);
            place(s.rect, d, t.ws, t, area, gap);
        }
    }

    /// Bring the set in line with the screens now published (`new`, left to
    /// right, from `screen_rects_for`). `now` is in seconds. Rules:
    /// - same name: layout kept, floats moved with the screen and fitted;
    /// - the old single `""` entry is renamed to `main_name` (else the
    ///   first new name), never migrated;
    /// - back to the single `""` entry: every other screen merges into the
    ///   survivor (the main screen) at once, same workspace numbers;
    /// - added name: an empty layout, then its `homes` clients come back;
    /// - removed name: kept (at the end) until missing for
    ///   `REMOVAL_DEBOUNCE`, then migrated to the main screen (else the
    ///   active one) on the same workspace numbers, recorded in `homes`.
    /// `active` stays on its screen by name (the main screen if that one
    /// went), `main` is `main_name`'s index, else 0. An empty `new` is
    /// ignored. A merged survivor's own clients have no `homes` entry, so
    /// after a later split they stay on the screen the fallback is renamed to.
    ///
    /// True when something changed: the live screens (names or rects), the
    /// main or active screen, or a pending screen started or expired. An
    /// idempotent call (the same input while a screen waits out its
    /// debounce) is false and keeps the pointer's last screen, which is
    /// forgotten only when the live names changed (indices may shift).
    pub fn reconcile(
        &mut self,
        new: &[(String, LRect)],
        main_name: Option<&str>,
        now: f64,
        gap: f64,
        reserved_bottom: f64,
        gaps_out: f64,
    ) -> bool {
        let snapshot = |set: &Self| {
            let live: Vec<(String, LRect)> = set.screens[..set.live_count()]
                .iter()
                .map(|s| (s.name.clone(), s.rect))
                .collect();
            (live, set.main, set.active, set.screens.len())
        };
        let before = snapshot(self);
        self.reconcile_inner(new, main_name, now, gap, reserved_bottom, gaps_out);
        self.normalize_spans();
        let after = snapshot(self);
        let names = |v: &[(String, LRect)]| v.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
        if names(&before.0) != names(&after.0) {
            self.pointer = None;
        }
        before != after
    }

    /// A pending removal has been missing for `REMOVAL_DEBOUNCE` or longer
    /// at `now`: the next `reconcile` expires it.
    pub fn removal_due(&self, now: f64) -> bool {
        self.pending_removal.iter().any(|(_, t)| now - *t >= REMOVAL_DEBOUNCE)
    }

    fn reconcile_inner(
        &mut self,
        new: &[(String, LRect)],
        main_name: Option<&str>,
        now: f64,
        gap: f64,
        reserved_bottom: f64,
        gaps_out: f64,
    ) {
        if new.is_empty() {
            return;
        }
        let main_name = main_name.filter(|m| new.iter().any(|(n, _)| n == m));
        let active_name = self.screens.get(self.active).map(|s| s.name.clone());

        if new.len() == 1 && new[0].0.is_empty() {
            // Back to one desk: merge everything into the survivor.
            let keep = self
                .index_of("")
                .unwrap_or_else(|| self.main.min(self.screens.len() - 1));
            // The survivor is the one desk, so the dock is on it.
            self.main = keep;
            Self::set_rect(&mut self.screens[keep], new[0].1, self.bar_top, reserved_bottom, gaps_out);
            for i in (0..self.screens.len()).rev() {
                if i != keep {
                    self.migrate_all(i, keep, gap, reserved_bottom, gaps_out);
                }
            }
            let survivor = self.screens.swap_remove(keep);
            self.screens.clear();
            self.screens.push(ScreenLayout { name: String::new(), ..survivor });
            self.pending_removal.clear();
            self.active = 0;
            self.main = 0;
            self.prune_homes();
            return;
        }

        if self.screens.len() == 1 && self.screens[0].name.is_empty() {
            // The fallback becomes the main screen; windows stay.
            self.screens[0].name = main_name.unwrap_or(&new[0].0).to_string();
        }

        // The dock (`reserved_bottom`) is on the main screen only.
        let main_screen = main_name.unwrap_or(&new[0].0).to_string();
        let mut old = std::mem::take(&mut self.screens);
        let mut added = Vec::new();
        for (name, rect) in new {
            if let Some(i) = old.iter().position(|s| &s.name == name) {
                let mut s = old.remove(i);
                let rb = if *name == main_screen { reserved_bottom } else { 0.0 };
                Self::set_rect(&mut s, *rect, self.bar_top, rb, gaps_out);
                self.screens.push(s);
            } else {
                let mut layout = WmLayout::new();
                layout.set_outer(*rect);
                self.screens.push(ScreenLayout { name: name.clone(), rect: *rect, layout });
                added.push(self.screens.len() - 1);
            }
        }
        // What is left in `old` is missing: start (or keep) its debounce.
        self.pending_removal.retain(|(n, _)| old.iter().any(|s| &s.name == n));
        for s in &old {
            if !self.pending_removal.iter().any(|(n, _)| *n == s.name) {
                self.pending_removal.push((s.name.clone(), now));
            }
        }
        self.screens.extend(old);

        self.main = main_name.and_then(|m| self.index_of(m)).unwrap_or(0);
        self.active = active_name
            .and_then(|n| self.index_of(&n))
            .filter(|&i| i < new.len())
            .unwrap_or(self.main);

        let expired: Vec<String> = self
            .pending_removal
            .iter()
            .filter(|(_, t)| now - *t >= REMOVAL_DEBOUNCE)
            .map(|(n, _)| n.clone())
            .collect();
        for name in expired {
            self.pending_removal.retain(|(n, _)| *n != name);
            let Some(src) = self.index_of(&name) else { continue };
            // Pending screens sit after every live one, so `dst < src`.
            let dst = if main_name.is_some() { self.main } else { self.active };
            self.migrate_all(src, dst, gap, reserved_bottom, gaps_out);
            self.screens.remove(src);
        }

        for dst in added {
            self.return_home(dst, gap, reserved_bottom, gaps_out);
        }
        self.prune_homes();
        if self.active >= self.screens.len() {
            self.active = self.main.min(self.screens.len() - 1);
        }
    }

    /// Forget homes of windows that closed.
    fn prune_homes(&mut self) {
        let all = self.all_clients();
        self.homes.retain(|c, _| all.contains(c));
    }

    /// The pointer is at (x, y): `Some(screen)` when the pointer crossed
    /// into a different live screen than the one it was last seen on and
    /// that screen was not already active (it becomes active), `None`
    /// otherwise. A screen made active some other way (a click on the
    /// dock, a bar entry, move-to-screen) stays active until the pointer
    /// itself crosses. Every screen of a shown span is its home screen
    /// here: moving across a span is no crossing.
    pub fn on_pointer(&mut self, x: f64, y: f64) -> Option<usize> {
        let live = self.live();
        let rects: Vec<LRect> = live.iter().map(|&i| self.screens[i].rect).collect();
        let mut i = live[screen_at(&rects, x, y)?];
        // Any screen of a shown span counts as its home screen, so moving
        // across the span is no crossing and entering it activates home.
        if let Some(span) = self.shown_span(i) {
            i = span.home;
        }
        let crossed = self.pointer != Some(i);
        self.pointer = Some(i);
        if !crossed || i == self.active {
            return None;
        }
        self.active = i;
        Some(i)
    }

    /// The desk's clip moved (the AI pane, a style's bar) but the physical
    /// screens did not: the live screens, by `new`'s names in the same
    /// order, take their new clipped rects and outers in place. No window
    /// moves or is fitted, so a pane that opens and closes again leaves
    /// every float where it was. False (nothing changed) when `new` does
    /// not name exactly the live screens in order; reconcile then.
    pub fn set_clip(&mut self, new: &[(String, LRect)]) -> bool {
        let live = self.live_count();
        if new.len() != live || new.iter().zip(&self.screens).any(|((n, _), s)| *n != s.name) {
            return false;
        }
        for ((_, rect), s) in new.iter().zip(self.screens.iter_mut()) {
            s.rect = *rect;
            s.layout.set_outer(*rect);
        }
        true
    }

    /// The live screen whose edges pull at a window of screen `home` dragged to `r`: a moved
    /// one goes where its centre is when it drops, a resized one stays on `home`.
    pub fn pulling_screen(&self, home: usize, r: LRect, resize: bool) -> usize {
        if resize { return home; }
        let rects: Vec<LRect> = self.screens[..self.live_count()].iter().map(|s| s.rect).collect();
        let (x, y) = r.center();
        screen_at(&rects, x, y).unwrap_or(home)
    }

    /// A drag dropped `c` (a float or desktop-style window) over live
    /// screen `to`: it moves there where it already is (no offset, only
    /// fitted into `to`'s area), onto `to`'s active workspace, and `to`
    /// becomes active, leaving any span it had. False when `c` is unknown,
    /// already on `to`, or on a pending screen.
    pub fn drop_on_screen(
        &mut self,
        c: ClientId,
        to: usize,
        gap: f64,
        reserved_bottom: f64,
        gaps_out: f64,
    ) -> bool {
        let live = self.live_count();
        let Some(from) = self.screen_of(c) else { return false };
        if to >= live || from >= live || from == to {
            return false;
        }
        self.clear_span(c, gap, reserved_bottom, gaps_out);
        let rb = self.reserved_for(to, reserved_bottom);
        let top = self.bar_top;
        let (s, d) = two_mut(&mut self.screens, from, to);
        let area = screen_area_top(d.rect, top, rb, gaps_out);
        if !transfer_client(&mut s.layout, &mut d.layout, c, (0.0, 0.0), area, gap) {
            return false;
        }
        self.homes.remove(&c);
        self.active = to;
        true
    }

    /// Move `c` to the next (or previous) live screen, wrapping, onto that
    /// screen's active workspace; the target becomes active and `c` its
    /// focus. A spanned `c` leaves its span (and fullscreen) first.
    /// `None` with one screen or when `c` is unknown.
    pub fn move_to_screen(
        &mut self,
        c: ClientId,
        forward: bool,
        gap: f64,
        reserved_bottom: f64,
        gaps_out: f64,
    ) -> Option<usize> {
        let live = self.live();
        if live.len() < 2 {
            return None;
        }
        let from = self.screen_of(c)?;
        let pos = live.iter().position(|&i| i == from)?;
        let n = live.len();
        let to = live[if forward { (pos + 1) % n } else { (pos + n - 1) % n }];
        if to == from {
            return None;
        }
        // A spanned window leaves its span (and fullscreen) to move.
        self.clear_span(c, gap, reserved_bottom, gaps_out);
        let rb = self.reserved_for(to, reserved_bottom);
        let top = self.bar_top;
        let (s, d) = two_mut(&mut self.screens, from, to);
        let offset = (d.rect.x - s.rect.x, d.rect.y - s.rect.y);
        let area = screen_area_top(d.rect, top, rb, gaps_out);
        if !transfer_client(&mut s.layout, &mut d.layout, c, offset, area, gap) {
            return None;
        }
        self.homes.remove(&c);
        self.active = to;
        Some(to)
    }
}

/// The `WmEvent::Screens` a client whose window (its child's framebuffer)
/// sits at `tile` in desk coordinates should hold: every live screen
/// shifted into the window's own coordinates, plus what it spans.
pub fn screens_event_for(tile: LRect, live: &[WmScreen], span: Option<Vec<String>>) -> WmEvent {
    WmEvent::Screens {
        screens: screens_in_window(live, tile.x, tile.y),
        span,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::go;

    /// Show the space that holds `c`.
    fn show_space_of(l: &mut WmLayout, c: ClientId) {
        let i = l.space_of(c).unwrap();
        l.goto_space(i);
    }

    fn n(s: &str) -> String {
        s.to_string()
    }

    // --- per_screen_enabled ---------------------------------------------

    #[test]
    fn per_screen_enabled_needs_linux_direct() {
        assert!(!per_screen_enabled(false, false));
    }

    #[test]
    fn per_screen_enabled_off_for_gallery() {
        assert!(!per_screen_enabled(true, true));
    }

    #[test]
    fn per_screen_enabled_true_when_all_hold() {
        assert!(per_screen_enabled(true, false));
    }

    #[test]
    fn mobile_does_not_affect_the_gate() {
        // The signature has no mobile input: a mobile style keeps the
        // per-screen layouts (only the active one is shown), so a style
        // switch can't send the fallback and merge every screen.
        let direct_desktop = per_screen_enabled(true, false);
        let direct_mobile = per_screen_enabled(true, false);
        assert_eq!(direct_desktop, direct_mobile);
        let desk = LRect::new(0.0, 0.0, 3840.0, 1080.0);
        let names = vec![n("A"), n("B")];
        let geoms = vec![
            LRect::new(0.0, 0.0, 1920.0, 1080.0),
            LRect::new(1920.0, 0.0, 1920.0, 1080.0),
        ];
        assert_eq!(screen_rects_for(direct_mobile, true, &names, &geoms, desk).len(), 2);
    }

    // --- screen_rects_for: fallback cases --------------------------------

    #[test]
    fn screen_rects_for_off_falls_back_to_desk() {
        let desk = LRect::new(0.0, 0.0, 3840.0, 1080.0);
        let names = vec![n("A"), n("B")];
        let geoms = vec![
            LRect::new(0.0, 0.0, 1920.0, 1080.0),
            LRect::new(1920.0, 0.0, 1920.0, 1080.0),
        ];
        let got = screen_rects_for(false, false, &names, &geoms, desk);
        assert_eq!(got, vec![(n(""), desk)]);
    }

    #[test]
    fn screen_rects_for_mismatched_lengths_falls_back_to_desk() {
        let desk = LRect::new(0.0, 0.0, 3840.0, 1080.0);
        let names = vec![n("A"), n("B")];
        let geoms = vec![LRect::new(0.0, 0.0, 1920.0, 1080.0)];
        let got = screen_rects_for(true, false, &names, &geoms, desk);
        assert_eq!(got, vec![(n(""), desk)]);
    }

    #[test]
    fn screen_rects_for_single_surviving_screen_falls_back_to_desk() {
        // One geom entirely off the desk clips to empty, leaving only one
        // non-empty rect -- fewer than two, so it falls back.
        let desk = LRect::new(0.0, 0.0, 1920.0, 1080.0);
        let names = vec![n("A"), n("B")];
        let geoms = vec![
            LRect::new(0.0, 0.0, 1920.0, 1080.0),
            LRect::new(5000.0, 0.0, 1920.0, 1080.0),
        ];
        let got = screen_rects_for(true, false, &names, &geoms, desk);
        assert_eq!(got, vec![(n(""), desk)]);
    }

    #[test]
    fn screen_rects_for_unnamed_single_screen_falls_back() {
        let desk = LRect::new(0.0, 0.0, 1920.0, 1080.0);
        let names = vec![n("A")];
        let geoms = vec![LRect::new(0.0, 0.0, 1920.0, 1080.0)];
        assert_eq!(screen_rects_for(true, false, &names, &geoms, desk), vec![(n(""), desk)]);
    }

    #[test]
    fn screen_rects_for_off_falls_back_even_when_named() {
        let desk = LRect::new(0.0, 0.0, 3840.0, 1080.0);
        let names = vec![n("A"), n("B")];
        let geoms = vec![
            LRect::new(0.0, 0.0, 1920.0, 1080.0),
            LRect::new(1920.0, 0.0, 1920.0, 1080.0),
        ];
        assert_eq!(screen_rects_for(false, true, &names, &geoms, desk), vec![(n(""), desk)]);
    }

    #[test]
    fn screen_rects_for_named_keeps_one_remaining_screen() {
        let desk = LRect::new(0.0, 0.0, 1920.0, 1080.0);
        let names = vec![n("A")];
        let geoms = vec![LRect::new(0.0, 0.0, 1920.0, 1080.0)];
        assert_eq!(screen_rects_for(true, true, &names, &geoms, desk), vec![(n("A"), desk)]);
    }

    #[test]
    fn screen_rects_for_named_mismatch_or_nothing_left_is_empty() {
        let desk = LRect::new(0.0, 0.0, 1920.0, 1080.0);
        let names = vec![n("A"), n("B")];
        let geoms = vec![LRect::new(0.0, 0.0, 1920.0, 1080.0)];
        assert!(screen_rects_for(true, true, &names, &geoms, desk).is_empty());
        let off = vec![LRect::new(5000.0, 0.0, 1920.0, 1080.0)];
        assert!(screen_rects_for(true, true, &[n("A")], &off, desk).is_empty());
        assert!(screen_rects_for(true, true, &[], &[], desk).is_empty());
    }

    // --- screen_rects_for: the two-screen wide-desktop cases -------------

    #[test]
    fn two_equal_screens_clip_below_the_bar() {
        // Bar strip on top: desk starts at y=26.
        let desk = LRect::new(0.0, 26.0, 3840.0, 1080.0 - 26.0);
        let names = vec![n("DP-1"), n("DP-2")];
        let geoms = vec![
            LRect::new(0.0, 0.0, 1920.0, 1080.0),
            LRect::new(1920.0, 0.0, 1920.0, 1080.0),
        ];
        let got = screen_rects_for(true, false, &names, &geoms, desk);
        assert_eq!(
            got,
            vec![
                (n("DP-1"), LRect::new(0.0, 26.0, 1920.0, 1080.0 - 26.0)),
                (n("DP-2"), LRect::new(1920.0, 26.0, 1920.0, 1080.0 - 26.0)),
            ]
        );
    }

    #[test]
    fn shorter_right_screen_has_no_dead_band() {
        let desk = LRect::new(0.0, 0.0, 3840.0, 1080.0);
        let names = vec![n("DP-1"), n("DP-2")];
        let geoms = vec![
            LRect::new(0.0, 0.0, 1920.0, 1080.0),
            LRect::new(1920.0, 0.0, 1920.0, 720.0),
        ];
        let got = screen_rects_for(true, false, &names, &geoms, desk);
        assert_eq!(
            got,
            vec![
                (n("DP-1"), LRect::new(0.0, 0.0, 1920.0, 1080.0)),
                (n("DP-2"), LRect::new(1920.0, 0.0, 1920.0, 720.0)),
            ]
        );
    }

    #[test]
    fn ai_pane_clips_the_left_screen_start() {
        // AI pane open: desk starts at x=400.
        let desk = LRect::new(400.0, 0.0, 3440.0, 1080.0);
        let names = vec![n("DP-1"), n("DP-2")];
        let geoms = vec![
            LRect::new(0.0, 0.0, 1920.0, 1080.0),
            LRect::new(1920.0, 0.0, 1920.0, 1080.0),
        ];
        let got = screen_rects_for(true, false, &names, &geoms, desk);
        assert_eq!(
            got,
            vec![
                (n("DP-1"), LRect::new(400.0, 0.0, 1920.0 - 400.0, 1080.0)),
                (n("DP-2"), LRect::new(1920.0, 0.0, 1920.0, 1080.0)),
            ]
        );
    }

    // --- screen_at --------------------------------------------------------

    #[test]
    fn screen_at_seam_belongs_to_the_first_screen() {
        let rects = vec![
            LRect::new(0.0, 0.0, 1920.0, 1080.0),
            LRect::new(1920.0, 0.0, 1920.0, 720.0),
        ];
        // x = 1920 is the right edge of screen 0 and the left edge of
        // screen 1 -- the first in order wins.
        assert_eq!(screen_at(&rects, 1920.0, 100.0), Some(0));
    }

    #[test]
    fn screen_at_dead_band_picks_the_nearest_screen() {
        let rects = vec![
            LRect::new(0.0, 0.0, 1920.0, 1080.0),
            LRect::new(1920.0, 0.0, 1920.0, 720.0),
        ];
        // Below the shorter right screen's bottom edge, still within its
        // x-range: outside both rects, nearest is screen 1.
        assert_eq!(screen_at(&rects, 2500.0, 900.0), Some(1));
    }

    #[test]
    fn screen_at_empty_is_none() {
        let rects: Vec<LRect> = vec![];
        assert_eq!(screen_at(&rects, 0.0, 0.0), None);
    }

    /// A window dragged to another screen lands flush on that screen's edges, and the drop
    /// leaves it there.
    #[test]
    fn a_window_dragged_across_screens_is_pulled_to_the_edges_it_lands_on() {
        let mut set = two_screens();
        let land = |set: &ScreenSet, x: f64, y: f64| {
            let r = LRect::new(x, y, 400.0, 300.0);
            crate::desktop_layout::pull_to_edges(r, set.area(set.pulling_screen(1, r, false), RB, GO), None)
        };
        // B's window near A's left edge and bottom, then on either side of the seam
        assert_eq!(land(&set, 5.0, 776.0), LRect::new(0.0, 780.0, 400.0, 300.0));
        assert_eq!(land(&set, 1516.0, 100.0).x, 1520.0);
        assert_eq!(land(&set, 1925.0, 100.0).x, 1920.0);
        let r = land(&set, 5.0, 776.0);
        set.screens[1].layout.set_float_rect(13, r);
        assert!(set.drop_on_screen(13, 0, GAP, RB, GO));
        assert_eq!(set.screens[0].layout.float_rect(13), Some(r));
        // a resize past the seam still belongs to the window's own screen
        assert_eq!(set.pulling_screen(1, r, true), 1);
    }

    // --- screen_area --------------------------------------------------------

    #[test]
    fn screen_area_applies_reserved_bottom_and_gaps() {
        let rect = LRect::new(0.0, 26.0, 1920.0, 1054.0);
        let got = screen_area(rect, 60.0, 10.0);
        // Height loses 60 off the bottom, then 10 off every side.
        assert_eq!(
            got,
            LRect::new(10.0, 36.0, 1920.0 - 20.0, 1054.0 - 60.0 - 20.0)
        );
    }
    // --- ScreenSet ----------------------------------------------------------

    const GAP: f64 = 0.0;
    const RB: f64 = 0.0;
    const GO: f64 = 0.0;
    const DESK: LRect = LRect { x: 0.0, y: 0.0, w: 3840.0, h: 1080.0 };
    const RA: LRect = LRect { x: 0.0, y: 0.0, w: 1920.0, h: 1080.0 };
    const RB_: LRect = LRect { x: 1920.0, y: 0.0, w: 1920.0, h: 1080.0 };

    fn ab() -> Vec<(String, LRect)> {
        vec![(n("A"), RA), (n("B"), RB_)]
    }

    fn sorted(mut v: Vec<ClientId>) -> Vec<ClientId> {
        v.sort();
        v
    }

    /// Fallback "" layout: 1, 2 tiled on workspace 0, float 3 on ws 0.
    fn fallback_set() -> ScreenSet {
        let mut l = WmLayout::new();
        let area = screen_area(DESK, RB, GO);
        l.insert(1, area, GAP);
        l.insert(2, area, GAP);
        l.add_float(3, LRect::new(100.0, 100.0, 400.0, 300.0), 0);
        ScreenSet::new(l, DESK)
    }

    /// [A, B] with B holding 10, 11 tiled on ws 0, 12 tiled on ws 3,
    /// float 13 on ws 0 and 14 on the scratchpad; A holds 1 on ws 0.
    fn two_screens() -> ScreenSet {
        let mut set = ScreenSet::new(WmLayout::new(), DESK);
        set.reconcile(&ab(), Some("A"), 0.0, GAP, RB, GO);
        let aa = screen_area(RA, RB, GO);
        let ba = screen_area(RB_, RB, GO);
        set.screens[0].layout.insert(1, aa, GAP);
        let b = &mut set.screens[1].layout;
        b.insert_on(0, 10, ba, GAP);
        b.insert_on(0, 11, ba, GAP);
        b.insert_on(3, 12, ba, GAP);
        b.add_float(13, LRect::new(2000.0, 100.0, 400.0, 300.0), 0);
        b.insert_on(SCRATCHPAD, 14, ba, GAP);
        set
    }

    // --- protocol: WmEvent::Screens ---------------------------------------

    fn ws(name: &str, r: LRect, primary: bool) -> WmScreen {
        WmScreen { name: n(name), x: r.x, y: r.y, w: r.w, h: r.h, primary }
    }

    #[test]
    fn screens_event_is_window_local() {
        let live = vec![ws("A", RA, true), ws("B", RB_, false)];
        // A tile on B, 10pt in from its corner, 26pt down for the bar.
        let tile = LRect::new(1930.0, 36.0, 800.0, 600.0);
        let ev = screens_event_for(tile, &live, None);
        assert_eq!(
            ev,
            WmEvent::Screens {
                screens: vec![
                    WmScreen { name: n("A"), x: -1930.0, y: -36.0, w: 1920.0, h: 1080.0, primary: true },
                    WmScreen { name: n("B"), x: -10.0, y: -36.0, w: 1920.0, h: 1080.0, primary: false },
                ],
                span: None,
            }
        );
        // Only the window's origin matters: a resize in place is the same event.
        let grown = LRect::new(1930.0, 36.0, 1800.0, 1000.0);
        assert_eq!(screens_event_for(grown, &live, None), ev);
        // Moving changes it (what the WM's debounce compares).
        assert_ne!(screens_event_for(LRect::new(0.0, 36.0, 800.0, 600.0), &live, None), ev);
        // The span rides along untouched.
        let spanned = screens_event_for(tile, &live, Some(vec![n("B")]));
        assert!(matches!(spanned, WmEvent::Screens { span: Some(ref s), .. } if s == &vec![n("B")]));
        // It survives the wire.
        assert_eq!(WmEvent::parse(&ev.to_json()), Some(ev));
    }

    #[test]
    fn live_wm_screens_names_fallback_and_marks_main() {
        let set = fallback_set();
        assert_eq!(set.live_wm_screens(), vec![ws("screen0", DESK, true)]);
        let set = two_screens();
        assert_eq!(set.live_wm_screens(), vec![ws("A", RA, true), ws("B", RB_, false)]);
        let mut set = ScreenSet::new(WmLayout::new(), DESK);
        set.reconcile(&ab(), Some("B"), 0.0, GAP, RB, GO);
        assert_eq!(set.live_wm_screens(), vec![ws("A", RA, false), ws("B", RB_, true)]);
        // A screen waiting out the removal debounce is not reported.
        set.reconcile(&[(n("A"), RA)], Some("A"), 1.0, GAP, RB, GO);
        assert_eq!(set.live_wm_screens(), vec![ws("A", RA, true)]);
    }

    #[test]
    fn fullscreen_span_is_the_true_fullscreen_clients_screen() {
        fn fullscreen(set: &mut ScreenSet, i: usize, c: ClientId, mode: FullscreenMode) {
            let l = &mut set.screens[i].layout;
            let w = l.workspace_of(c).unwrap();
            l.workspaces[w].fullscreen = Some(c);
            l.workspaces[w].fullscreen_mode = mode;
        }
        let mut set = two_screens();
        assert_eq!(set.fullscreen_span_of(10), None);
        fullscreen(&mut set, 1, 10, FullscreenMode::Fullscreen);
        // Several screens: a true Fullscreen is a span of its screen once
        // the set is normalized (until then it spans nothing).
        assert_eq!(set.fullscreen_span_of(10), None);
        assert!(set.normalize_spans());
        assert_eq!(set.fullscreen_span_of(10), Some(vec![n("B")]));
        assert_eq!(set.fullscreen_span_of(11), None);
        assert_eq!(set.fullscreen_span_of(1), None);
        assert_eq!(set.fullscreen_span_of(99), None);
        // Maximized keeps the bar: no span.
        fullscreen(&mut set, 1, 10, FullscreenMode::Maximized);
        assert_eq!(set.fullscreen_span_of(10), None);
        assert!(set.normalize_spans());
        assert_eq!(set.span_of(10), None);
        // The single unnamed desk reports its synthesized name.
        let mut set = fallback_set();
        fullscreen(&mut set, 0, 1, FullscreenMode::Fullscreen);
        assert_eq!(set.fullscreen_span_of(1), Some(vec![n("screen0")]));
    }

    #[test]
    fn new_is_one_fallback_entry() {
        let set = fallback_set();
        assert_eq!(set.screens.len(), 1);
        assert_eq!(set.screens[0].name, "");
        assert_eq!(set.rects(), vec![DESK]);
        assert_eq!(set.active, 0);
        assert_eq!(sorted(set.all_clients()), vec![1, 2, 3]);
    }

    #[test]
    fn fallback_is_renamed_to_main_and_keeps_its_windows() {
        let mut set = fallback_set();
        set.reconcile(&ab(), Some("A"), 0.0, GAP, RB, GO);
        assert_eq!(set.screens.len(), 2);
        assert_eq!(set.screens[0].name, "A");
        assert_eq!(set.screens[1].name, "B");
        assert_eq!(set.rects(), vec![RA, RB_]);
        assert_eq!(set.main, 0);
        assert_eq!(sorted(set.screens[0].layout.all_clients()), vec![1, 2, 3]);
        assert!(set.screens[1].layout.all_clients().is_empty());
        assert_eq!(set.screen_of(3), Some(0));
        assert!(set.homes.is_empty());
    }

    #[test]
    fn fallback_is_renamed_to_a_main_on_the_right() {
        let mut set = fallback_set();
        set.reconcile(&ab(), Some("B"), 0.0, GAP, RB, GO);
        assert_eq!(set.main, 1);
        // The desk at x=0 became B at x=1920: B lies inside the old desk,
        // so nothing is shifted by +1920; the float on A's half is only
        // fitted to keep its title bar reachable on B.
        let f = set.screens[1].layout.float_rect(3).unwrap();
        assert_eq!((f.w, f.h, f.y), (400.0, 300.0, 100.0));
        assert!(f.x < 1920.0, "float was shifted by the origin delta: {:?}", f);
        assert_eq!(sorted(set.screens[1].layout.all_clients()), vec![1, 2, 3]);
        assert!(set.screens[0].layout.all_clients().is_empty());
    }

    #[test]
    fn fallback_without_main_goes_to_the_first_screen() {
        let mut set = fallback_set();
        set.reconcile(&ab(), None, 0.0, GAP, RB, GO);
        assert_eq!(set.main, 0);
        assert_eq!(sorted(set.screens[0].layout.all_clients()), vec![1, 2, 3]);
    }

    #[test]
    fn removal_waits_for_the_debounce() {
        let mut set = two_screens();
        set.reconcile(&[(n("A"), RA)], Some("A"), 10.0, GAP, RB, GO);
        set.reconcile(&[(n("A"), RA)], Some("A"), 11.9, GAP, RB, GO);
        assert_eq!(set.screens.len(), 2);
        assert_eq!(set.screens[1].name, "B");
        assert_eq!(sorted(set.screens[1].layout.all_clients()), vec![10, 11, 12, 13, 14]);
        assert_eq!(set.screens[0].layout.all_clients(), vec![1]);
        assert!(set.homes.is_empty());
    }

    #[test]
    fn a_flap_shorter_than_the_debounce_changes_nothing() {
        let mut set = two_screens();
        set.reconcile(&[(n("A"), RA)], Some("A"), 10.0, GAP, RB, GO);
        set.reconcile(&ab(), Some("A"), 11.0, GAP, RB, GO);
        assert_eq!(set.screens.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), vec!["A", "B"]);
        assert_eq!(set.live_count(), 2);
        assert_eq!(sorted(set.screens[1].layout.all_clients()), vec![10, 11, 12, 13, 14]);
        // Gone again later: the debounce starts over.
        set.reconcile(&[(n("A"), RA)], Some("A"), 12.5, GAP, RB, GO);
        assert_eq!(set.screens.len(), 2);
        assert_eq!(sorted(set.screens[1].layout.all_clients()), vec![10, 11, 12, 13, 14]);
    }

    #[test]
    fn removal_after_the_debounce_migrates_to_main_on_the_same_workspaces() {
        let mut set = two_screens();
        set.reconcile(&[(n("A"), RA)], Some("A"), 10.0, GAP, RB, GO);
        set.reconcile(&[(n("A"), RA)], Some("A"), 12.0, GAP, RB, GO);
        assert_eq!(set.screens.len(), 1);
        assert_eq!(set.screens[0].name, "A");
        let a = &set.screens[0].layout;
        assert_eq!(sorted(a.clients_on(0)), vec![1, 10, 11, 13]);
        assert_eq!(a.clients_on(3), vec![12]);
        assert_eq!(a.clients_on(SCRATCHPAD), vec![14]);
        // The float moved with its screen (B's origin to A's) and stayed whole.
        assert_eq!(a.float_rect(13), Some(LRect::new(80.0, 100.0, 400.0, 300.0)));
        for c in [10, 11, 12, 13, 14] {
            assert_eq!(set.homes.get(&c).map(|s| s.as_str()), Some("B"));
        }
        assert!(set.homes.get(&1).is_none());
    }

    #[test]
    fn a_returning_screen_takes_its_windows_back() {
        let mut set = two_screens();
        set.reconcile(&[(n("A"), RA)], Some("A"), 10.0, GAP, RB, GO);
        set.reconcile(&[(n("A"), RA)], Some("A"), 12.0, GAP, RB, GO);
        set.reconcile(&ab(), Some("A"), 20.0, GAP, RB, GO);
        assert_eq!(set.screens.len(), 2);
        assert_eq!(set.screens[0].layout.all_clients(), vec![1]);
        let b = &set.screens[1].layout;
        assert_eq!(sorted(b.clients_on(0)), vec![10, 11, 13]);
        assert_eq!(b.clients_on(3), vec![12]);
        assert_eq!(b.clients_on(SCRATCHPAD), vec![14]);
        assert_eq!(b.float_rect(13), Some(LRect::new(2000.0, 100.0, 400.0, 300.0)));
        assert!(set.homes.is_empty());
    }

    #[test]
    fn a_moved_screen_moves_its_floats() {
        let mut set = two_screens();
        let moved = LRect::new(2020.0, 0.0, 1920.0, 1080.0);
        set.reconcile(&[(n("A"), RA), (n("B"), moved)], Some("A"), 1.0, GAP, RB, GO);
        assert_eq!(set.screens[1].rect, moved);
        assert_eq!(
            set.screens[1].layout.float_rect(13),
            Some(LRect::new(2100.0, 100.0, 400.0, 300.0))
        );
        assert_eq!(sorted(set.screens[1].layout.all_clients()), vec![10, 11, 12, 13, 14]);
    }

    #[test]
    fn going_back_to_the_fallback_merges_every_client() {
        let mut set = two_screens();
        set.active = 1;
        set.reconcile(&[(n(""), DESK)], None, 1.0, GAP, RB, GO);
        assert_eq!(set.screens.len(), 1);
        assert_eq!(set.screens[0].name, "");
        assert_eq!(set.screens[0].rect, DESK);
        assert_eq!(sorted(set.all_clients()), vec![1, 10, 11, 12, 13, 14]);
        let l = &set.screens[0].layout;
        assert_eq!(l.clients_on(3), vec![12]);
        assert_eq!(l.clients_on(SCRATCHPAD), vec![14]);
        // B lies inside the desk, so its float keeps its place.
        assert_eq!(l.float_rect(13), Some(LRect::new(2000.0, 100.0, 400.0, 300.0)));
        assert_eq!(set.active, 0);
        assert_eq!(set.main, 0);
    }

    #[test]
    fn active_is_clamped_after_a_removal() {
        let mut set = two_screens();
        set.active = 1;
        set.reconcile(&[(n("A"), RA)], Some("A"), 10.0, GAP, RB, GO);
        set.reconcile(&[(n("A"), RA)], Some("A"), 12.0, GAP, RB, GO);
        assert_eq!(set.screens.len(), 1);
        assert_eq!(set.active, 0);
        assert_eq!(set.active_layout().all_clients().len(), 6);
    }

    #[test]
    fn active_follows_its_screen_by_name() {
        let mut set = two_screens();
        set.active = 1;
        // A new screen on the left shifts B to index 2.
        let rl = LRect::new(-1920.0, 0.0, 1920.0, 1080.0);
        let new = vec![(n("L"), rl), (n("A"), RA), (n("B"), RB_)];
        set.reconcile(&new, Some("A"), 1.0, GAP, RB, GO);
        assert_eq!(set.screens[set.active].name, "B");
        assert_eq!(set.main, 1);
    }

    #[test]
    fn on_pointer_reports_only_a_crossing() {
        let mut set = two_screens();
        assert_eq!(set.active, 0);
        assert_eq!(set.on_pointer(100.0, 100.0), None);
        assert_eq!(set.on_pointer(2500.0, 100.0), Some(1));
        assert_eq!(set.active, 1);
        assert_eq!(set.on_pointer(2600.0, 200.0), None);
        assert_eq!(set.on_pointer(10.0, 10.0), Some(0));
        assert_eq!(set.active, 0);
    }

    #[test]
    fn focused_client_is_the_active_screens() {
        let mut set = two_screens();
        assert_eq!(set.focused_client(), Some(1));
        set.on_pointer(2500.0, 100.0);
        // B's last arrival on workspace 0 is the float 13.
        assert_eq!(set.focused_client(), Some(13));
    }

    #[test]
    fn move_to_screen_wraps_and_follows() {
        let mut set = two_screens();
        assert_eq!(set.move_to_screen(1, true, GAP, RB, GO), Some(1));
        assert_eq!(set.screen_of(1), Some(1));
        assert_eq!(set.active, 1);
        assert_eq!(set.focused_client(), Some(1));
        // Forward from the last screen wraps to the first.
        assert_eq!(set.move_to_screen(1, true, GAP, RB, GO), Some(0));
        assert_eq!(set.screen_of(1), Some(0));
        // Backward from the first wraps to the last.
        assert_eq!(set.move_to_screen(1, false, GAP, RB, GO), Some(1));
        assert_eq!(set.screen_of(1), Some(1));
    }

    #[test]
    fn move_to_screen_is_none_with_one_screen() {
        let mut set = fallback_set();
        assert_eq!(set.move_to_screen(1, true, GAP, RB, GO), None);
        assert_eq!(set.screen_of(1), Some(0));
    }

    #[test]
    fn move_to_screen_is_not_reverted_by_the_next_pointer_move_on_the_source_screen() {
        let mut set = two_screens();
        // The pointer is sitting on A (screen 0) when the key chord fires.
        assert_eq!(set.on_pointer(100.0, 100.0), None);
        assert_eq!(set.active, 0);
        // Move client 1 (on A) to B with the keyboard: active follows it.
        assert_eq!(set.move_to_screen(1, true, GAP, RB, GO), Some(1));
        assert_eq!(set.active, 1);
        // The mouse hasn't physically moved -- it's still over A. A
        // MouseMove at the same spot is not a crossing (the pointer never
        // left A), so it must not undo the keyboard move.
        assert_eq!(set.on_pointer(100.0, 100.0), None);
        assert_eq!(set.active, 1);
    }

    #[test]
    fn move_to_screen_of_an_unknown_client_is_none() {
        let mut set = two_screens();
        assert_eq!(set.move_to_screen(99, true, GAP, RB, GO), None);
    }
    #[test]
    fn rename_onto_a_right_hand_main_keeps_a_float_already_there() {
        let mut l = WmLayout::new();
        l.add_float(3, LRect::new(2500.0, 100.0, 400.0, 300.0), 0);
        let mut set = ScreenSet::new(l, DESK);
        set.reconcile(&ab(), Some("B"), 0.0, GAP, RB, GO);
        assert_eq!(
            set.screens[1].layout.float_rect(3),
            Some(LRect::new(2500.0, 100.0, 400.0, 300.0))
        );
    }

    #[test]
    fn merge_into_a_non_origin_survivor_keeps_every_position() {
        let mut set = two_screens();
        set.reconcile(&ab(), Some("B"), 1.0, GAP, RB, GO);
        assert_eq!(set.main, 1);
        set.screens[0].layout.add_float(5, LRect::new(300.0, 200.0, 400.0, 300.0), 0);
        set.reconcile(&[(n(""), DESK)], None, 2.0, GAP, RB, GO);
        let l = &set.screens[0].layout;
        // The survivor B (x=1920) lies inside the desk: its float stays.
        assert_eq!(l.float_rect(13), Some(LRect::new(2000.0, 100.0, 400.0, 300.0)));
        // A's float, merged in, stays too.
        assert_eq!(l.float_rect(5), Some(LRect::new(300.0, 200.0, 400.0, 300.0)));
        assert_eq!(sorted(set.all_clients()), vec![1, 5, 10, 11, 12, 13, 14]);
    }

    #[test]
    fn named_set_losing_a_screen_debounces_through_screen_rects_for() {
        let mut set = two_screens();
        assert!(set.is_named());
        let desk_a = RA;
        let names = vec![n("A")];
        let geoms = vec![RA];
        let new = screen_rects_for(per_screen_enabled(true, false), set.is_named(), &names, &geoms, desk_a);
        assert_eq!(new, vec![(n("A"), RA)]);
        set.reconcile(&new, Some("A"), 10.0, GAP, RB, GO);
        assert_eq!(set.screens.len(), 2);
        assert_eq!(set.live_count(), 1);
        assert_eq!(set.screens[1].name, "B");
        assert_eq!(sorted(set.screens[1].layout.all_clients()), vec![10, 11, 12, 13, 14]);
        set.reconcile(&new, Some("A"), 11.5, GAP, RB, GO);
        assert_eq!(set.live_count(), 1);
        assert_eq!(set.screens.len(), 2);
        set.reconcile(&new, Some("A"), 12.0, GAP, RB, GO);
        assert_eq!(set.screens.len(), 1);
        assert_eq!(set.live_count(), 1);
        assert_eq!(sorted(set.all_clients()), vec![1, 10, 11, 12, 13, 14]);
        assert!(set.is_named());
    }

    #[test]
    fn an_empty_input_changes_nothing() {
        let mut set = two_screens();
        set.reconcile(&[], Some("A"), 10.0, GAP, RB, GO);
        set.reconcile(&[], Some("A"), 20.0, GAP, RB, GO);
        assert_eq!(set.live_count(), 2);
        assert_eq!(sorted(set.screens[1].layout.all_clients()), vec![10, 11, 12, 13, 14]);
    }

    #[test]
    fn pending_screens_are_never_active_or_movable() {
        let mut set = two_screens();
        set.reconcile(&[(n("A"), RA)], Some("A"), 10.0, GAP, RB, GO);
        assert_eq!(set.live_count(), 1);
        // 10 sits on the pending B.
        assert_eq!(set.screen_of(10), Some(1));
        assert_eq!(set.activate_screen_of(10), None);
        assert_eq!(set.active, 0);
        assert_eq!(set.move_to_screen(10, true, GAP, RB, GO), None);
        assert_eq!(set.on_pointer(2500.0, 100.0), None);
        assert_eq!(set.active, 0);
        assert_eq!(set.activate_screen_of(1), Some(0));
    }

    #[test]
    fn the_dock_is_reserved_on_the_main_screen_only() {
        let mut set = ScreenSet::new(WmLayout::new(), DESK);
        set.reconcile(&ab(), Some("B"), 0.0, GAP, 60.0, 10.0);
        assert_eq!(set.main, 1);
        assert_eq!(set.reserved_for(0, 60.0), 0.0);
        assert_eq!(set.reserved_for(1, 60.0), 60.0);
        assert_eq!(set.area(0, 60.0, 10.0), screen_area(RA, 0.0, 10.0));
        assert_eq!(set.area(1, 60.0, 10.0), screen_area(RB_, 60.0, 10.0));
        // A float as tall as the screen moved onto the non-main screen is
        // fitted into the full height there, not one shortened by the dock.
        let tall = LRect::new(2000.0, 10.0, 400.0, 1060.0);
        set.screens[1].layout.add_float(5, tall, 0);
        set.active = 1;
        assert_eq!(set.move_to_screen(5, true, GAP, 60.0, 10.0), Some(0));
        assert_eq!(set.screens[0].layout.float_rect(5).map(|r| r.h), Some(1060.0));
    }

    #[test]
    fn the_merged_desk_is_main_and_keeps_the_dock() {
        let mut set = two_screens();
        set.reconcile(&ab(), Some("B"), 1.0, GAP, RB, GO);
        assert_eq!(set.main, 1);
        set.reconcile(&[(n(""), DESK)], None, 2.0, GAP, RB, GO);
        assert_eq!(set.main, 0);
        assert_eq!(set.reserved_for(0, 60.0), 60.0);
    }

    #[test]
    fn a_single_fallback_entry_tiles_like_the_bare_layout() {
        // Single-screen invariance: one "" entry over the desk hands out
        // exactly the tile rects the bare WmLayout does for the same area.
        let area = LRect::new(10.0, 36.0, 1900.0, 1000.0);
        let gap = 8.0;
        let mut bare = WmLayout::new();
        let mut inner = WmLayout::new();
        for c in 1..=4 {
            bare.insert(c, area, gap);
            inner.insert(c, area, gap);
        }
        bare.add_float(9, LRect::new(300.0, 200.0, 400.0, 300.0), 0);
        inner.add_float(9, LRect::new(300.0, 200.0, 400.0, 300.0), 0);
        let set = ScreenSet::new(inner, DESK);
        assert_eq!(set.live_count(), 1);
        assert_eq!(set.active_layout().rects(area, gap), bare.rects(area, gap));
        assert_eq!(set.active_layout().groups(area, gap).len(), bare.groups(area, gap).len());
        // The fallback's own area is the WM's single-desk area.
        assert_eq!(set.area(0, 60.0, 10.0), screen_area(DESK, 60.0, 10.0));
    }

    #[test]
    fn a_float_dropped_over_another_screen_moves_there_in_place() {
        let mut set = two_screens();
        // Float 13 (on B) was dragged so its centre sits over A.
        set.screens[1].layout.set_float_rect(13, LRect::new(300.0, 100.0, 400.0, 300.0));
        assert!(set.drop_on_screen(13, 0, GAP, RB, GO));
        assert_eq!(set.screen_of(13), Some(0));
        assert_eq!(set.active, 0);
        assert_eq!(
            set.screens[0].layout.float_rect(13),
            Some(LRect::new(300.0, 100.0, 400.0, 300.0))
        );
        // Already there, unknown, or a screen that is not live: nothing.
        assert!(!set.drop_on_screen(13, 0, GAP, RB, GO));
        assert!(!set.drop_on_screen(99, 1, GAP, RB, GO));
        assert!(!set.drop_on_screen(13, 5, GAP, RB, GO));
    }

    #[test]
    fn a_focus_change_is_not_undone_by_the_pointer_staying_put() {
        let mut set = two_screens();
        assert_eq!(set.on_pointer(100.0, 100.0), None);
        // A dock click / bar entry focuses a window on B; the pointer is
        // still on A.
        assert_eq!(set.activate_screen_of(12), Some(1));
        assert_eq!(set.on_pointer(110.0, 105.0), None);
        assert_eq!(set.active, 1);
        // Only a real crossing moves it back.
        assert_eq!(set.on_pointer(2500.0, 100.0), None);
        assert_eq!(set.on_pointer(100.0, 100.0), Some(0));
        assert_eq!(set.active, 0);
    }

    #[test]
    fn reconcile_forgets_the_pointer_screen() {
        let mut set = two_screens();
        assert_eq!(set.on_pointer(2500.0, 100.0), Some(1));
        // A screen inserted on the left shifts every index.
        let rz = LRect::new(-1920.0, 0.0, 1920.0, 1080.0);
        let zab = vec![(n("Z"), rz), (n("A"), RA), (n("B"), RB_)];
        assert!(set.reconcile(&zab, Some("A"), 1.0, GAP, RB, GO));
        assert_eq!(set.active, 2);
        // Index 1 is A now, not B: the pointer on A is a crossing.
        assert_eq!(set.on_pointer(100.0, 100.0), Some(1));
    }

    #[test]
    fn an_idempotent_reconcile_is_no_change_and_keeps_the_pointer() {
        let mut set = two_screens();
        assert_eq!(set.on_pointer(2500.0, 100.0), Some(1));
        assert!(!set.reconcile(&ab(), Some("A"), 1.0, GAP, RB, GO));
        // The dock (say) made A active; the pointer has not crossed since.
        assert_eq!(set.activate_screen_of(1), Some(0));
        assert_eq!(set.on_pointer(2500.0, 100.0), None);
        assert_eq!(set.active, 0);
    }

    #[test]
    fn reconciles_during_the_debounce_change_nothing_until_expiry() {
        // [A, B, C]: C goes, A and B stay live while C is pending.
        let rc = LRect::new(3840.0, 0.0, 1920.0, 1080.0);
        let mut set = ScreenSet::new(WmLayout::new(), DESK);
        let abc = vec![(n("A"), RA), (n("B"), RB_), (n("C"), rc)];
        assert!(set.reconcile(&abc, Some("A"), 0.0, GAP, RB, GO));
        set.screens[2].layout.insert(20, screen_area(rc, RB, GO), GAP);
        set.screens[0].layout.insert(1, screen_area(RA, RB, GO), GAP);
        assert!(!set.removal_due(0.0));
        // C unplugged at t = 10.
        assert!(set.reconcile(&ab(), Some("A"), 10.0, GAP, RB, GO));
        assert_eq!(set.live_count(), 2);
        assert!(!set.removal_due(10.0));
        // Pointer on B, then the dock activates A.
        assert_eq!(set.on_pointer(2500.0, 100.0), Some(1));
        assert_eq!(set.activate_screen_of(1), Some(0));
        // Frames and events reconcile with unchanged input for 2 s.
        for k in 1..20 {
            let t = 10.0 + k as f64 * 0.1;
            assert!(!set.removal_due(t), "t {t}");
            assert!(!set.reconcile(&ab(), Some("A"), t, GAP, RB, GO), "t {t}");
        }
        // Still pointer-on-B: no crossing, A stays active, C still pending.
        assert_eq!(set.on_pointer(2500.0, 100.0), None);
        assert_eq!(set.active, 0);
        assert_eq!(set.screens.len(), 3);
        assert_eq!(set.screen_of(20), Some(2));
        // The debounce ends: due, and the expiry is a change.
        assert!(set.removal_due(12.0));
        assert!(set.reconcile(&ab(), Some("A"), 12.0, GAP, RB, GO));
        assert!(!set.removal_due(12.0));
        assert_eq!(set.screens.len(), 2);
        assert_eq!(set.screen_of(20), Some(0));
        // Expiry left the live indices alone: still no crossing.
        assert_eq!(set.on_pointer(2500.0, 100.0), None);
        assert_eq!(set.active, 0);
    }

    #[test]
    fn a_desk_clip_that_narrows_and_restores_moves_no_window() {
        let mut set = two_screens();
        set.screens[0].layout.add_float(7, LRect::new(10.0, 100.0, 1800.0, 300.0), 0);
        let f13 = set.screens[1].layout.float_rect(13);
        // The AI pane opens: A's clipped rect loses 600 on the left.
        let narrow = vec![(n("A"), LRect::new(600.0, 0.0, 1320.0, 1080.0)), (n("B"), RB_)];
        assert!(set.set_clip(&narrow));
        assert_eq!(set.rects(), vec![LRect::new(600.0, 0.0, 1320.0, 1080.0), RB_]);
        assert!(set.set_clip(&ab()));
        assert_eq!(set.rects(), vec![RA, RB_]);
        assert_eq!(set.screens[0].layout.float_rect(7), Some(LRect::new(10.0, 100.0, 1800.0, 300.0)));
        assert_eq!(set.screens[1].layout.float_rect(13), f13);
        // Not the live screens in order: refused, nothing changed.
        assert!(!set.set_clip(&[(n("B"), RB_), (n("A"), RA)]));
        assert!(!set.set_clip(&[(n("A"), RA)]));
        assert_eq!(set.rects(), vec![RA, RB_]);
    }

    #[test]
    fn activate_screen_of_switches_to_a_live_screen() {
        let mut set = two_screens();
        assert_eq!(set.activate_screen_of(12), Some(1));
        assert_eq!(set.active, 1);
        assert_eq!(set.activate_screen_of(99), None);
        assert_eq!(set.active, 1);
    }

    // --- Surfaces on the active screen, the dock on the main screen ----

    #[test]
    fn one_screen_gives_no_surface_or_dock_target() {
        let set = fallback_set();
        assert_eq!(set.surface_rect(0), None);
        assert_eq!(set.main_rect(), None);
    }

    #[test]
    fn surfaces_target_their_screen_and_the_dock_the_main_one() {
        let mut set = two_screens();
        assert_eq!(set.surface_rect(0), Some(RA));
        assert_eq!(set.surface_rect(1), Some(RB_));
        assert_eq!(set.main_rect(), Some(RA));
        // A stale index (a screen that went away) takes the active one.
        set.active = 1;
        assert_eq!(set.surface_rect(7), Some(RB_));
        set.reconcile(&ab(), Some("B"), 0.0, GAP, RB, GO);
        assert_eq!(set.main_rect(), Some(RB_));
    }

    #[test]
    fn a_pending_screen_is_no_surface_target() {
        let mut set = two_screens();
        set.active = 0;
        set.reconcile(&[(n("A"), RA)], Some("A"), 10.0, GAP, RB, GO);
        // B waits out its debounce: one live screen, today's whole desk.
        assert_eq!(set.live_count(), 1);
        assert_eq!(set.surface_rect(1), None);
        assert_eq!(set.main_rect(), None);
    }

    fn to_rect(r: LRect) -> makepad_widgets::Rect {
        makepad_widgets::rect(r.x, r.y, r.w, r.h)
    }

    fn inside(outer: makepad_widgets::Rect, inner: makepad_widgets::Rect) -> bool {
        inner.pos.x >= outer.pos.x - 1e-6
            && inner.pos.y >= outer.pos.y - 1e-6
            && inner.pos.x + inner.size.x <= outer.pos.x + outer.size.x + 1e-6
            && inner.pos.y + inner.size.y <= outer.pos.y + outer.size.y + 1e-6
    }

    /// The menu card laid out in a screen that does not start at 0 (the
    /// right screen of two, under the bar strip) stays inside it, for
    /// every desktop style, centred or anchored to a bar module, a module
    /// at either end of the segment included.
    #[test]
    fn the_menu_card_stays_inside_a_target_that_does_not_start_at_zero() {
        use crate::desktop::DesktopStyle;
        use crate::shell::menu::{menu_card_layout, MenuCardSpec};
        let screen = makepad_widgets::rect(1920.0, 26.0, 1280.0, 974.0);
        let dividers = vec![false, true, false, false, false, false, false, false];
        let anchors = [
            None,
            Some(makepad_widgets::rect(1924.0, 0.0, 40.0, 26.0)),
            Some(makepad_widgets::rect(3180.0, 0.0, 40.0, 26.0)),
            // A module of the left segment: still clamped onto this screen.
            Some(makepad_widgets::rect(1700.0, 0.0, 40.0, 26.0)),
        ];
        for style in [
            DesktopStyle::Omarchy,
            DesktopStyle::Macos,
            DesktopStyle::Windows,
            DesktopStyle::Windows2000,
        ] {
            for anchor in anchors {
                for filter_empty in [true, false] {
                    let spec = MenuCardSpec {
                        anchor,
                        style,
                        filter_empty,
                        row_height: 30.0,
                        dividers: &dividers,
                        empty_block_h: 60.0,
                        panel_padding: 14.0,
                        gaps_out: 10.0,
                        frozen_top: None,
                    };
                    let (card, visible) = menu_card_layout(&spec, screen);
                    assert!(visible >= 1);
                    assert!(
                        inside(screen, card),
                        "{style:?} anchor {anchor:?}: {card:?} outside {screen:?}"
                    );
                }
            }
        }
    }

    /// A flyout anchored to a module near the seam is clamped inside its
    /// own segment's screen, not centred across the seam.
    #[test]
    fn a_panel_anchor_is_clamped_inside_its_screen() {
        use crate::shell::panels::panel_card_rect;
        let left = to_rect(LRect::new(0.0, 26.0, 1920.0, 1054.0));
        let right = to_rect(LRect::new(1920.0, 26.0, 1920.0, 1054.0));
        let w = 360.0;
        let margin = 10.0;
        // The left screen's last module, right at the seam.
        let a = makepad_widgets::rect(1890.0, 0.0, 28.0, 26.0);
        let card = panel_card_rect(a, left, w, 400.0, margin, 26.0);
        assert!(inside(left, card), "{card:?}");
        assert_eq!(card.pos.x + card.size.x, 1920.0 - margin);
        // The right screen's first module, right at the seam.
        let b = makepad_widgets::rect(1922.0, 0.0, 28.0, 26.0);
        let card = panel_card_rect(b, right, w, 400.0, margin, 26.0);
        assert!(inside(right, card), "{card:?}");
        assert_eq!(card.pos.x, 1920.0 + margin);
        // In the middle of a screen: centred on the module, under the bar.
        let c = makepad_widgets::rect(2800.0, 0.0, 40.0, 26.0);
        let card = panel_card_rect(c, right, w, 400.0, margin, 26.0);
        assert_eq!(card.pos.x, (2820.0f64 - 180.0).floor());
        assert_eq!(card.pos.y, 36.0);
        // A height past the screen's bottom is cut at the margin.
        let card = panel_card_rect(c, right, w, 5000.0, margin, 26.0);
        assert!(inside(right, card), "{card:?}");
    }

    /// The one dock lists every live screen's shown windows, screen by
    /// screen, and does not change as the pointer makes another screen
    /// active; a screen waiting out its removal is not listed.
    #[test]
    fn the_dock_lists_every_live_screens_windows_whichever_is_active() {
        let mut set = two_screens();
        let one_screen = |s: &ScreenSet, i: usize| {
            let l = &s.screens[i].layout;
            l.clients_on(l.active)
        };
        let mut want = one_screen(&set, 0);
        want.extend(one_screen(&set, 1));
        assert_eq!(sorted(want.clone()), vec![1, 10, 11, 13]);
        set.active = 0;
        assert_eq!(set.shown_clients(), want);
        set.active = 1;
        assert_eq!(set.shown_clients(), want);
        // Screen order first: A's window leads.
        assert_eq!(set.shown_clients()[0], 1);
        // B pending: only A's.
        set.reconcile(&[(n("A"), RA)], Some("A"), 10.0, GAP, RB, GO);
        assert_eq!(set.shown_clients(), vec![1]);
        // One fallback screen: exactly its own list, as before.
        let set = fallback_set();
        assert_eq!(set.shown_clients(), one_screen(&set, 0));
    }

    // --- spans --------------------------------------------------------

    const RC: LRect = LRect { x: 3840.0, y: 0.0, w: 1920.0, h: 1080.0 };

    /// A, B, C left to right; 1 on A, 10 and 11 on B (workspace 0), 20 on C.
    fn three_screens() -> ScreenSet {
        let mut set = ScreenSet::new(WmLayout::new(), DESK);
        set.reconcile(&[(n("A"), RA), (n("B"), RB_), (n("C"), RC)], Some("A"), 0.0, GAP, RB, GO);
        set.screens[0].layout.insert(1, screen_area(RA, RB, GO), GAP);
        let ba = screen_area(RB_, RB, GO);
        set.screens[1].layout.insert_on(0, 10, ba, GAP);
        set.screens[1].layout.insert_on(0, 11, ba, GAP);
        set.screens[2].layout.insert(20, screen_area(RC, RB, GO), GAP);
        set
    }

    fn holds(set: &ScreenSet, c: ClientId) -> bool {
        set.holds_fullscreen(c).is_some()
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| n(s)).collect()
    }

    #[test]
    fn span_set_and_clear() {
        let mut set = three_screens();
        set.set_span(10, &ScreenSpan::Screens(names(&["A", "B"])), GAP, RB, GO).unwrap();
        let span = set.span_of(10).unwrap();
        assert_eq!((span.names.clone(), span.home), (names(&["A", "B"]), 1));
        assert!(holds(&set, 10));
        let slot = set.screens[1].layout.workspace_of(10).unwrap();
        assert_eq!(set.screens[1].layout.workspaces[slot].focus, Some(10));
        assert_eq!(set.active, 1);
        assert_eq!((set.spanned(0), set.spanned(1), set.spanned(2)), (Some(10), Some(10), None));
        assert_eq!(set.span_rects(), vec![(10, LRect::new(0.0, 0.0, 3840.0, 1080.0))]);
        assert_eq!(set.fullscreen_span_of(10), Some(names(&["A", "B"])));
        // The client never left its layout.
        assert_eq!(set.screen_of(10), Some(1));

        assert!(set.clear_span(10, GAP, RB, GO));
        assert_eq!(set.span_of(10), None);
        assert!(!holds(&set, 10));
        assert_eq!((set.spanned(0), set.spanned(1)), (None, None));
        assert_eq!(set.fullscreen_span_of(10), None);
        assert!(set.span_rects().is_empty());
        assert!(!set.clear_span(10, GAP, RB, GO));
    }

    #[test]
    fn span_current_and_all() {
        let mut set = three_screens();
        set.set_span(10, &ScreenSpan::Current, GAP, RB, GO).unwrap();
        assert_eq!(set.span_of(10).unwrap().names, names(&["B"]));
        assert_eq!(set.span_rects(), vec![(10, RB_)]);
        set.set_span(10, &ScreenSpan::All, GAP, RB, GO).unwrap();
        assert_eq!(set.spans().len(), 1);
        assert_eq!(set.span_of(10).unwrap().names, names(&["A", "B", "C"]));
        assert_eq!(set.span_rects(), vec![(10, LRect::new(0.0, 0.0, 5760.0, 1080.0))]);
    }

    #[test]
    fn span_errors_change_nothing() {
        let mut set = three_screens();
        set.set_span(1, &ScreenSpan::Current, GAP, RB, GO).unwrap();
        let unknown = set.set_span(10, &ScreenSpan::Screens(names(&["B", "Z"])), GAP, RB, GO);
        assert_eq!(unknown, Err(SpanError::UnknownScreen(n("Z"))));
        let apart = set.set_span(10, &ScreenSpan::Screens(names(&["A", "C"])), GAP, RB, GO);
        assert_eq!(apart, Err(SpanError::NotAdjacent));
        assert_eq!(set.set_span(99, &ScreenSpan::Current, GAP, RB, GO), Err(SpanError::Empty));
        assert_eq!(set.spans().len(), 1);
        assert_eq!(set.spanned(0), Some(1));
        assert!(!holds(&set, 10));
        assert_eq!(set.screen_of(10), Some(1));
    }

    /// A refused request leaves the client as it was: its own span, its
    /// fullscreen and what its `WmEvent::Screens` reply reports.
    #[test]
    fn a_refused_span_keeps_the_clients_current_span() {
        let mut set = three_screens();
        set.set_span(10, &ScreenSpan::Screens(names(&["A", "B"])), GAP, RB, GO).unwrap();
        let tile = LRect::new(1930.0, 36.0, 800.0, 600.0);
        let before = screens_event_for(tile, &set.live_wm_screens(), set.fullscreen_span_of(10));
        for refused in [ScreenSpan::Screens(names(&["A", "C"])), ScreenSpan::Screens(names(&["B", "Z"]))] {
            assert!(set.set_span(10, &refused, GAP, RB, GO).is_err());
            assert_eq!(set.span_of(10).unwrap().names, names(&["A", "B"]));
            assert!(holds(&set, 10));
            assert_eq!((set.spanned(0), set.spanned(1)), (Some(10), Some(10)));
            let reply = screens_event_for(tile, &set.live_wm_screens(), set.fullscreen_span_of(10));
            assert_eq!(reply, before);
            assert!(matches!(reply, WmEvent::Screens { span: Some(ref s), .. } if s == &names(&["A", "B"])));
        }
        // A window without a span stays a normal window.
        assert!(set.set_span(20, &ScreenSpan::Screens(names(&["A", "C"])), GAP, RB, GO).is_err());
        assert_eq!((set.span_of(20), set.fullscreen_span_of(20)), (None, None));
        // One screen: the request is only checked, the fullscreen stays.
        let mut set = fallback_set();
        let w = set.screens[0].layout.workspace_of(1).unwrap();
        set.screens[0].layout.workspaces[w].fullscreen = Some(1);
        set.screens[0].layout.workspaces[w].fullscreen_mode = FullscreenMode::Fullscreen;
        let unknown = ScreenSpan::Screens(names(&["Z"]));
        assert!(span_rect(&set.live_wm_screens(), &unknown, Some(0)).is_err());
        assert_eq!(set.fullscreen_span_of(1), Some(vec![n("screen0")]));
    }

    /// The dock (on the main screen, A here) stands aside while a shown
    /// span covers the main screen, whatever its home; a span elsewhere,
    /// a hidden span or a maximized window keeps it. On one screen it is
    /// the focused workspace's true Fullscreen.
    #[test]
    fn the_main_screen_is_fullscreen_under_a_shown_span_covering_it() {
        let mut set = three_screens();
        assert!(!set.main_fullscreen());
        set.set_span(20, &ScreenSpan::Current, GAP, RB, GO).unwrap();
        assert!(!set.main_fullscreen());
        set.set_span(1, &ScreenSpan::Current, GAP, RB, GO).unwrap();
        assert!(set.main_fullscreen());
        assert!(set.clear_span(1, GAP, RB, GO));
        assert!(!set.main_fullscreen());
        // A span from B reaching A.
        set.set_span(10, &ScreenSpan::Screens(names(&["A", "B"])), GAP, RB, GO).unwrap();
        assert!(set.main_fullscreen());
        // Its workspace switched away: not shown, the dock returns.
        go(&mut set.screens[1].layout, 3);
        assert!(!set.main_fullscreen());
        show_space_of(&mut set.screens[1].layout, 10);
        assert!(set.main_fullscreen());
        assert!(set.clear_span(10, GAP, RB, GO));
        // Maximized on the main screen is not fullscreen.
        let w = set.screens[0].layout.workspace_of(1).unwrap();
        set.screens[0].layout.workspaces[w].fullscreen = Some(1);
        set.screens[0].layout.workspaces[w].fullscreen_mode = FullscreenMode::Maximized;
        assert!(!set.main_fullscreen());
        // One screen.
        let mut set = fallback_set();
        assert!(!set.main_fullscreen());
        let w = set.screens[0].layout.workspace_of(1).unwrap();
        set.screens[0].layout.workspaces[w].fullscreen = Some(1);
        set.screens[0].layout.workspaces[w].fullscreen_mode = FullscreenMode::Fullscreen;
        assert!(set.main_fullscreen() && set.one_screen_fullscreen());
        set.screens[0].layout.workspaces[w].fullscreen_mode = FullscreenMode::Maximized;
        assert!(!set.main_fullscreen());
    }

    #[test]
    fn one_span_per_screen() {
        let mut set = three_screens();
        set.set_span(1, &ScreenSpan::Current, GAP, RB, GO).unwrap();
        set.set_span(20, &ScreenSpan::Current, GAP, RB, GO).unwrap();
        // Disjoint spans coexist.
        assert_eq!((set.spanned(0), set.spanned(1), set.spanned(2)), (Some(1), None, Some(20)));
        // A new span over an occupied screen replaces that span; its
        // client leaves fullscreen. The untouched one stays.
        set.set_span(10, &ScreenSpan::Screens(names(&["A", "B"])), GAP, RB, GO).unwrap();
        assert_eq!(set.span_of(1), None);
        assert!(!holds(&set, 1));
        assert_eq!((set.spanned(0), set.spanned(1), set.spanned(2)), (Some(10), Some(10), Some(20)));
        // Another client of the same workspace takes the span over.
        set.set_span(11, &ScreenSpan::Current, GAP, RB, GO).unwrap();
        assert_eq!(set.span_of(10), None);
        assert!(!holds(&set, 10));
        assert_eq!((set.spanned(0), set.spanned(1)), (None, Some(11)));
    }

    #[test]
    fn span_away_from_home_moves_the_client_into_it() {
        let mut set = three_screens();
        set.set_span(1, &ScreenSpan::Screens(names(&["B", "C"])), GAP, RB, GO).unwrap();
        assert_eq!(set.screen_of(1), Some(1));
        assert_eq!(set.span_of(1).unwrap().home, 1);
        assert_eq!((set.spanned(1), set.spanned(2)), (Some(1), Some(1)));
        assert_eq!(set.active, 1);
        assert!(holds(&set, 1));
    }

    #[test]
    fn a_float_keeps_being_a_float_in_its_fullscreen_space() {
        let mut set = two_screens();
        set.set_span(13, &ScreenSpan::All, GAP, RB, GO).unwrap();
        assert!(set.screens[1].layout.is_float(13));
        assert!(holds(&set, 13));
        assert_eq!(set.spanned(0), Some(13));
    }

    #[test]
    fn spanned_only_while_its_workspace_is_shown() {
        let mut set = three_screens();
        set.set_span(10, &ScreenSpan::Screens(names(&["A", "B"])), GAP, RB, GO).unwrap();
        go(&mut set.screens[1].layout, 3);
        assert!(set.span_of(10).is_some());
        assert_eq!((set.spanned(0), set.spanned(1)), (None, None));
        assert!(set.span_rects().is_empty());
        show_space_of(&mut set.screens[1].layout, 10);
        assert_eq!(set.spanned(0), Some(10));
    }

    #[test]
    fn a_span_ends_with_its_fullscreen() {
        let mut set = three_screens();
        set.set_span(10, &ScreenSpan::Screens(names(&["A", "B"])), GAP, RB, GO).unwrap();
        // Closing it (the layout drops its fullscreen) ...
        set.screens[1].layout.remove(10);
        assert_eq!(set.spanned(0), None);
        assert!(set.normalize_spans());
        assert_eq!(set.span_of(10), None);
        // ... or maximizing it instead.
        set.set_span(11, &ScreenSpan::Current, GAP, RB, GO).unwrap();
        let ws = set.screens[1].layout.workspace_of(11).unwrap();
        set.screens[1].layout.workspaces[ws].fullscreen_mode = FullscreenMode::Maximized;
        assert!(set.normalize_spans());
        assert_eq!(set.span_of(11), None);
        assert_eq!(set.screens[1].layout.workspaces[ws].fullscreen_mode, FullscreenMode::Maximized);
    }

    #[test]
    fn reconcile_drops_a_span_whose_screen_went() {
        let mut set = three_screens();
        set.set_span(10, &ScreenSpan::Screens(names(&["A", "B"])), GAP, RB, GO).unwrap();
        // A goes: while it waits out the debounce the span is kept but
        // hidden (B shows its own layout, 10 still holds its fullscreen).
        set.reconcile(&[(n("B"), RB_), (n("C"), RC)], Some("B"), 1.0, GAP, RB, GO);
        assert!(set.span_of(10).is_some());
        assert!(holds(&set, 10));
        assert_eq!(set.spanned(0), None);
        assert!(set.span_rects().is_empty());
        // Drawn as B's plain Fullscreen while A is pending: report B only,
        // not the hidden [A, B] span.
        assert_eq!(set.fullscreen_span_of(10), Some(names(&["B"])));
        // The removal expires: the span is dropped, 10 keeps its fullscreen
        // space on B alone.
        set.reconcile(&[(n("B"), RB_), (n("C"), RC)], Some("B"), 1.0 + REMOVAL_DEBOUNCE, GAP, RB, GO);
        assert_eq!(set.span_of(10).map(|s| s.names.clone()), Some(names(&["B"])));
        assert!(holds(&set, 10));
        assert_eq!(set.screen_of(10), Some(0));
        assert_eq!(set.fullscreen_span_of(10), Some(names(&["B"])));
        // Its own (home) screen going: kept while pending, dropped on expiry.
        let mut set = three_screens();
        set.set_span(10, &ScreenSpan::Screens(names(&["B", "C"])), GAP, RB, GO).unwrap();
        set.reconcile(&[(n("A"), RA), (n("C"), RC)], Some("A"), 1.0, GAP, RB, GO);
        assert!(set.span_of(10).is_some());
        assert_eq!(set.spanned(1), None);
        set.reconcile(&[(n("A"), RA), (n("C"), RC)], Some("A"), 1.0 + REMOVAL_DEBOUNCE, GAP, RB, GO);
        assert!(set.spans().is_empty());
        assert!(set.fullscreen_at(10).is_none());
        // The single-desk fallback has no debounce: dropped at once.
        let mut set = three_screens();
        set.set_span(10, &ScreenSpan::All, GAP, RB, GO).unwrap();
        set.reconcile(&[(n(""), DESK)], None, 1.0, GAP, RB, GO);
        assert!(set.spans().is_empty());
        assert!(!holds(&set, 10));
    }

    #[test]
    fn a_span_survives_a_screen_flap() {
        let mut set = three_screens();
        set.set_span(10, &ScreenSpan::Screens(names(&["A", "B"])), GAP, RB, GO).unwrap();
        set.reconcile(&[(n("B"), RB_), (n("C"), RC)], Some("A"), 1.0, GAP, RB, GO);
        assert_eq!(set.spanned(0), None);
        // A is back inside the debounce: the span continues.
        set.reconcile(&[(n("A"), RA), (n("B"), RB_), (n("C"), RC)], Some("A"), 2.0, GAP, RB, GO);
        let span = set.span_of(10).unwrap();
        assert_eq!((span.names.clone(), span.home), (names(&["A", "B"]), 1));
        assert_eq!((set.spanned(0), set.spanned(1)), (Some(10), Some(10)));
        assert_eq!(set.span_rects(), vec![(10, LRect::new(0.0, 0.0, 3840.0, 1080.0))]);
    }

    #[test]
    fn reconcile_keeps_or_drops_a_span_by_adjacency() {
        // B and A swap: still adjacent, the span follows its home index.
        let mut set = three_screens();
        set.set_span(10, &ScreenSpan::Screens(names(&["A", "B"])), GAP, RB, GO).unwrap();
        let ra2 = LRect::new(1920.0, 0.0, 1920.0, 1080.0);
        let rb2 = LRect::new(0.0, 0.0, 1920.0, 1080.0);
        set.reconcile(&[(n("B"), rb2), (n("A"), ra2), (n("C"), RC)], Some("A"), 1.0, GAP, RB, GO);
        let span = set.span_of(10).unwrap();
        assert_eq!((span.home, set.screen_of(10)), (0, Some(0)));
        assert_eq!((set.spanned(0), set.spanned(1), set.spanned(2)), (Some(10), Some(10), None));
        // A moves to the right end (B, C, A): A and B are no longer side
        // by side, so the span is dropped.
        let mut set = three_screens();
        set.set_span(10, &ScreenSpan::Screens(names(&["A", "B"])), GAP, RB, GO).unwrap();
        let rb3 = LRect::new(0.0, 0.0, 1920.0, 1080.0);
        let rc3 = LRect::new(1920.0, 0.0, 1920.0, 1080.0);
        let ra3 = LRect::new(3840.0, 0.0, 1920.0, 1080.0);
        set.reconcile(&[(n("B"), rb3), (n("C"), rc3), (n("A"), ra3)], Some("A"), 1.0, GAP, RB, GO);
        // Only its own screen is left of the span; the fullscreen space stays.
        assert_eq!(set.span_of(10).map(|s| s.names.len()), Some(1));
        assert!(holds(&set, 10));
    }

    #[test]
    fn move_to_screen_and_drop_clear_the_span() {
        let mut set = three_screens();
        set.set_span(10, &ScreenSpan::Screens(names(&["A", "B"])), GAP, RB, GO).unwrap();
        assert_eq!(set.move_to_screen(10, true, GAP, RB, GO), Some(2));
        assert_eq!(set.span_of(10), None);
        assert!(!holds(&set, 10));
        assert_eq!(set.spanned(0), None);

        let mut set = two_screens();
        set.set_span(10, &ScreenSpan::Current, GAP, RB, GO).unwrap();
        assert!(set.drop_on_screen(10, 0, GAP, RB, GO));
        assert_eq!(set.span_of(10), None);
        assert!(!holds(&set, 10));
    }

    #[test]
    fn pointer_over_a_span_is_its_home_screen() {
        let mut set = three_screens();
        set.set_span(1, &ScreenSpan::Screens(names(&["A", "B"])), GAP, RB, GO).unwrap();
        assert_eq!(set.active, 0);
        assert_eq!(set.on_pointer(100.0, 100.0), None);
        // Across the span: no crossing.
        assert_eq!(set.on_pointer(2500.0, 100.0), None);
        assert_eq!(set.active, 0);
        // Out to C and back into the span's far screen: home activates.
        assert_eq!(set.on_pointer(4000.0, 100.0), Some(2));
        assert_eq!(set.on_pointer(2500.0, 100.0), Some(0));
        assert_eq!(set.focused_client(), Some(1));
    }

    #[test]
    fn a_single_desk_fullscreen_becomes_a_span_on_split() {
        let mut set = fallback_set();
        // One screen: a span is today's Fullscreen, nothing recorded.
        set.set_span(1, &ScreenSpan::Current, GAP, RB, GO).unwrap();
        assert!(set.spans().is_empty());
        assert!(holds(&set, 1));
        assert_eq!(set.fullscreen_span_of(1), Some(names(&["screen0"])));
        // A hidden workspace's Fullscreen too.
        let area = screen_area(DESK, RB, GO);
        set.screens[0].layout.insert_on(2, 7, area, GAP);
        set.screens[0].layout.workspaces[2].fullscreen = Some(7);
        set.screens[0].layout.workspaces[2].fullscreen_mode = FullscreenMode::Fullscreen;
        set.reconcile(&ab(), Some("A"), 0.0, GAP, RB, GO);
        // Each spans its screen on its own workspace; the visible one shows.
        assert_eq!(set.span_of(1).unwrap().names, names(&["A"]));
        assert_eq!(set.span_of(7).unwrap().names, names(&["A"]));
        assert_eq!(set.spanned(0), Some(1));
        set.screens[0].layout.active = 2;
        assert_eq!(set.spanned(0), Some(7));
    }

    #[test]
    fn spans_are_per_workspace() {
        let mut set = three_screens();
        let aa = screen_area(RA, RB, GO);
        set.set_span(1, &ScreenSpan::Current, GAP, RB, GO).unwrap();
        // A switches to workspace 2 and SUPER+F's a window there: the
        // hidden span keeps its fullscreen.
        go(&mut set.screens[0].layout, 2);
        set.screens[0].layout.insert_on(2, 5, aa, GAP);
        assert_eq!(set.spanned(0), None);
        set.set_span(5, &ScreenSpan::Current, GAP, RB, GO).unwrap();
        assert_eq!(set.spanned(0), Some(5));
        assert!(set.span_of(1).is_some() && holds(&set, 1));
        // Back to its space: the first span shows again.
        show_space_of(&mut set.screens[0].layout, 1);
        assert_eq!(set.spanned(0), Some(1));
        assert!(holds(&set, 5));
        assert!(!set.normalize_spans());
    }

    #[test]
    fn a_newer_shown_span_wins_an_overlap() {
        let mut set = three_screens();
        let aa = screen_area(RA, RB, GO);
        go(&mut set.screens[0].layout, 2);
        set.screens[0].layout.insert_on(2, 5, aa, GAP);
        // 5 spans A and B from A's third desktop, then A goes back to 0.
        set.set_span(5, &ScreenSpan::Screens(names(&["A", "B"])), GAP, RB, GO).unwrap();
        go(&mut set.screens[0].layout, 0);
        // B's own window spans B: 5's span is hidden, so it is kept.
        set.set_span(10, &ScreenSpan::Current, GAP, RB, GO).unwrap();
        assert!(set.span_of(5).is_some() && holds(&set, 5));
        // A shows 5's space again: both are visible on B, the newer wins
        // and 5 is only its home layout's plain fullscreen on A.
        show_space_of(&mut set.screens[0].layout, 5);
        assert_eq!((set.spanned(0), set.spanned(1)), (None, Some(10)));
        assert_eq!(set.span_rects(), vec![(10, RB_)]);
        // 5 is drawn as A's plain Fullscreen, not its hidden [A, B] span:
        // report A only, matching the framebuffer.
        assert_eq!(set.fullscreen_span_of(5), Some(names(&["A"])));
        // The newer span ends: 5 spans both screens again.
        set.clear_span(10, GAP, RB, GO);
        assert_eq!((set.spanned(0), set.spanned(1)), (Some(5), Some(5)));
    }

    #[test]
    fn span_at_resolves_to_the_span_client_and_home() {
        let mut set = three_screens();
        assert_eq!(set.span_at(2500.0, 100.0), None);
        set.set_span(1, &ScreenSpan::Screens(names(&["A", "B"])), GAP, RB, GO).unwrap();
        assert_eq!(set.span_at(100.0, 100.0), Some((1, 0)));
        assert_eq!(set.span_at(2500.0, 100.0), Some((1, 0)));
        assert_eq!(set.span_at(4000.0, 100.0), None);
        assert_eq!((set.span_home(1), set.span_home(2)), (Some(0), None));
        go(&mut set.screens[0].layout, 3);
        assert_eq!(set.span_at(2500.0, 100.0), None);
    }

    // --- the bar over the screens -------------------------------------

    #[test]
    fn screen_area_top_reserves_the_bar_above_the_gaps() {
        let rect = LRect::new(0.0, 0.0, 1920.0, 1080.0);
        // No bar reservation is exactly `screen_area`.
        assert_eq!(screen_area_top(rect, 0.0, 60.0, 10.0), screen_area(rect, 60.0, 10.0));
        // The bar comes off the top, the dock off the bottom, then the gaps.
        assert_eq!(
            screen_area_top(rect, 26.0, 60.0, 10.0),
            LRect::new(10.0, 36.0, 1900.0, 1080.0 - 26.0 - 60.0 - 20.0)
        );
        // A screen shorter than the bar keeps a zero-height area.
        assert_eq!(screen_area_top(LRect::new(0.0, 0.0, 100.0, 20.0), 26.0, 0.0, 0.0).h, 0.0);
    }

    /// One screen: the bar is a strip above the desk, which already
    /// starts below it, so nothing is reserved and the area is today's
    /// (`bar_top` stays 0 off the multi-screen desktop).
    #[test]
    fn one_screen_reserves_no_bar_and_keeps_todays_area() {
        let desk = LRect::new(0.0, 26.0, 1400.0, 874.0);
        let set = ScreenSet::new(WmLayout::new(), desk);
        assert_eq!(set.bar_top, 0.0);
        assert_eq!(set.reserved_top_for(0), 0.0);
        assert_eq!(set.area(0, 60.0, 10.0), screen_area(desk, 60.0, 10.0));
        assert_eq!(set.area(0, 60.0, 10.0), LRect::new(10.0, 36.0, 1380.0, 874.0 - 60.0 - 20.0));
        assert_eq!(set.surface_rect(0), None);
    }

    #[test]
    fn every_screen_reserves_the_floating_bar() {
        let mut set = two_screens();
        set.bar_top = 26.0;
        assert_eq!((set.reserved_top_for(0), set.reserved_top_for(1)), (26.0, 26.0));
        // The dock stays on the main screen (A) only.
        assert_eq!(set.area(0, 60.0, 10.0), screen_area_top(RA, 26.0, 60.0, 10.0));
        assert_eq!(set.area(1, 60.0, 10.0), screen_area_top(RB_, 26.0, 0.0, 10.0));
        // Shell surfaces open below the screen's bar segment.
        assert_eq!(set.surface_rect(1), Some(LRect::new(1920.0, 26.0, 1920.0, 1054.0)));
        // The bar hidden (ToggleBar): nothing reserved.
        set.bar_top = 0.0;
        assert_eq!(set.area(1, 60.0, 10.0), screen_area(RB_, 0.0, 10.0));
        assert_eq!(set.surface_rect(1), Some(RB_));
    }

    #[test]
    fn a_spanned_screen_reserves_no_bar() {
        let mut set = three_screens();
        set.bar_top = 26.0;
        set.set_span(10, &ScreenSpan::Screens(names(&["A", "B"])), GAP, RB, GO).unwrap();
        assert_eq!(
            (set.reserved_top_for(0), set.reserved_top_for(1), set.reserved_top_for(2)),
            (0.0, 0.0, 26.0)
        );
        assert_eq!(set.area(0, 0.0, 0.0), RA);
        assert_eq!(set.area(2, 0.0, 0.0), screen_area_top(RC, 26.0, 0.0, 0.0));
        assert_eq!(set.surface_rect(1), Some(RB_));
        // The span still covers its screens' whole rects.
        assert_eq!(set.span_rects(), vec![(10, LRect::new(0.0, 0.0, 3840.0, 1080.0))]);
        // Its space switched away: B's own layout and bar are back.
        go(&mut set.screens[1].layout, 3);
        assert_eq!((set.reserved_top_for(0), set.reserved_top_for(1)), (26.0, 26.0));
        show_space_of(&mut set.screens[1].layout, 10);
        assert!(set.clear_span(10, GAP, RB, GO));
        assert_eq!(set.reserved_top_for(0), 26.0);
    }
}
