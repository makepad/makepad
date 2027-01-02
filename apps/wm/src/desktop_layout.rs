//! Floating presentation over the persistent tiling tree. Switching styles never
//! destroys groups, split ratios, workspace membership, or an app instance.
use crate::layout::{ClientId, LRect};

#[derive(Clone, Debug, PartialEq)]
pub struct DesktopWindow {
    pub client: ClientId,
    pub rect: LRect,
    pub minimized: bool,
    pub maximized: bool,
    pub snap: Option<crate::snap::Zone>,
}
#[derive(Clone, Debug, Default)]
pub struct DesktopWindows {
    pub enabled: bool,
    pub windows: Vec<DesktopWindow>,
    /// Bottom of the area a maximised window leaves to a floating shelf (the
    /// macOS dock hovers over the desk, so the area does not reserve it).
    pub shelf_reserve: f64,
}
impl DesktopWindows {
    pub fn ensure(&mut self, client: ClientId, area: LRect) {
        if self.get(client).is_some() {
            return;
        }
        let offset = (self.windows.len() % 7) as f64 * 30.0;
        let mut rect = area.centered((area.w * 0.72).min(1000.0), (area.h * 0.76).min(720.0));
        rect.x = (area.x + 42.0 + offset).min(area.x + area.w - rect.w);
        rect.y = (area.y + 32.0 + offset).min(area.y + area.h - rect.h);
        self.windows.push(DesktopWindow {
            client,
            rect,
            minimized: false,
            maximized: false,
            snap: None,
        });
    }
    /// The size the app asked for (`w` x `h`, its whole window): clamped to `area` (the
    /// screen minus bar and dock) and centred there. A maximised or snapped
    /// window keeps its place. True when the window changed.
    pub fn request_size(&mut self, client: ClientId, w: f64, h: f64, area: LRect) -> bool {
        let Some(win) = self.get_mut(client) else { return false };
        if win.maximized || win.snap.is_some() || !(w > 0.0 && h > 0.0) {
            return false;
        }
        let rect = area.centered(w.max(1.0), h.max(1.0));
        let changed = win.rect != rect;
        win.rect = rect;
        changed
    }
    /// The window takes the size `w` x `h` (its whole window) now: from the rect it is shown
    /// at, so a maximised or snapped window leaves that state and shrinks from where it was
    /// drawn; the top-left corner stays and the rect is kept within `area`.
    /// True when the window changed.
    pub fn resize_to(&mut self, client: ClientId, w: f64, h: f64, area: LRect) -> bool {
        let Some(win) = self.get_mut(client) else { return false };
        if !(w > 0.0 && h > 0.0) {
            return false;
        }
        let shown = if win.maximized { area } else if let Some(zone) = win.snap { zone.bounds(area) } else { win.rect };
        if (shown.w - w).abs() < 0.5 && (shown.h - h).abs() < 0.5 {
            return false;
        }
        win.maximized = false;
        win.snap = None;
        win.rect = fit(LRect::new(shown.x, shown.y, w.max(1.0), h.max(1.0)), area);
        true
    }
    pub fn get(&self, client: ClientId) -> Option<&DesktopWindow> {
        self.windows.iter().find(|w| w.client == client)
    }
    pub fn get_mut(&mut self, client: ClientId) -> Option<&mut DesktopWindow> {
        self.windows.iter_mut().find(|w| w.client == client)
    }
    pub fn minimized(&self, client: ClientId) -> bool {
        self.enabled && self.get(client).is_some_and(|w| w.minimized)
    }
    pub fn raise(&mut self, client: ClientId) {
        if let Some(i) = self.windows.iter().position(|w| w.client == client) {
            let w = self.windows.remove(i);
            self.windows.push(w);
        }
    }
    /// The drawn rects in this display's work area.
    pub fn rects(&self, clients: &[ClientId], area: LRect) -> Vec<(ClientId, LRect)> {
        self.windows
            .iter()
            .filter(|w| clients.contains(&w.client) && !w.minimized)
            .map(|w| {
                let r = if w.maximized { LRect::new(area.x, area.y, area.w, (area.h - self.shelf_reserve).max(1.0)) } else if let Some(zone)=w.snap {zone.bounds(area)} else { fit(w.rect, area) };
                (w.client, r)
            })
            .collect()
    }
    /// The windows sized by hand that fill all of `area` where they show: fitted into it, or
    /// where the pointer holds the `loose` one.
    pub fn filling(&self, area: LRect, loose: Option<ClientId>) -> impl Iterator<Item = ClientId> + '_ {
        self.windows.iter()
            .filter(move |w| w.snap.is_none() && fills(if loose == Some(w.client) { w.rect } else { fit(w.rect, area) }, area))
            .map(|w| w.client)
    }
}
/// How near a dragged edge comes to the area's edge before it lands on it: a pointer stopped by
/// the screen's edge has grabbed the window a few points inside its own.
const EDGE_PULL: f64 = 8.0;

/// A window dragged to `r` lands flush on the `area` edges it nearly touches. `edges` are the ones
/// a resize moves (-1 the left or top, 1 the right or bottom, 0 neither); None moves the window.
pub fn pull_to_edges(mut r: LRect, area: LRect, edges: Option<(i8, i8)>) -> LRect {
    let axis = |at: f64, len: f64, lo: f64, size: f64, edge: Option<i8>| {
        let (end, hi) = (at + len, lo + size);
        let near = |a: f64, b: f64| (a - b).abs() < EDGE_PULL;
        match edge {
            None if near(at, lo) => (lo, len),
            None if near(end, hi) => (hi - len, len),
            Some(-1) if near(at, lo) => (lo, end - lo),
            Some(1) if near(end, hi) => (at, hi - at),
            _ => (at, len),
        }
    };
    (r.x, r.w) = axis(r.x, r.w, area.x, area.w, edges.map(|e| e.0));
    (r.y, r.h) = axis(r.y, r.h, area.y, area.h, edges.map(|e| e.1));
    r
}
/// `r` fills all of `area`.
pub fn fills(r: LRect, area: LRect) -> bool {
    const EPS: f64 = 0.5;
    r.x <= area.x + EPS && r.y <= area.y + EPS && r.x + r.w >= area.x + area.w - EPS && r.y + r.h >= area.y + area.h - EPS
}
/// Keep every title bar reachable after an output/pane resize.
pub fn fit(mut r: LRect, area: LRect) -> LRect {
    r.w = r.w.min(area.w).max(1.0);
    r.h = r.h.min(area.h).max(1.0);
    // Allow the body offscreen/behind a dock, keeping a title-bar grab reachable.
    let reachable_w = r.w.min(80.0);
    let reachable_h = r.h.min(28.0);
    r.x =
        r.x.clamp(area.x - r.w + reachable_w, area.x + area.w - reachable_w);
    r.y = r.y.clamp(area.y, area.y + area.h - reachable_h);
    r
}
#[cfg(test)]
mod tests {
    use super::*;
    /// 149: Stage asks for 1680x1040 and opened at the default 715x606 on a 1969x1231
    /// desk. The asked size is honoured, centred; an ask bigger than the desk is clamped
    /// to it; a maximised window keeps its place.
    #[test]
    fn an_apps_requested_size_is_honoured_clamped_and_centred() {
        let area = LRect::new(0.0, 26.0, 1969.0, 1231.0 - 26.0 - 74.0);
        let mut d = DesktopWindows::default();
        d.enabled = true;
        d.ensure(1, area);
        assert!(d.request_size(1, 1680.0, 1040.0, area));
        let r = d.get(1).unwrap().rect;
        assert_eq!((r.w, r.h), (1680.0, 1040.0));
        assert!((r.x + r.w * 0.5 - (area.x + area.w * 0.5)).abs() < 1e-9 && (r.y + r.h * 0.5 - (area.y + area.h * 0.5)).abs() < 1e-9, "{r:?}");
        // bigger than the desk: the desk's usable area, exactly
        assert!(d.request_size(1, 4000.0, 3000.0, area));
        assert_eq!(d.get(1).unwrap().rect, area);
        // a maximised window is left alone
        d.get_mut(1).unwrap().maximized = true;
        assert!(!d.request_size(1, 800.0, 600.0, area));
        assert!(!d.request_size(2, 800.0, 600.0, area), "unknown window");
    }
    /// A shown window resized by its app (`HostedResize`): it takes the size from where it is,
    /// a maximised or snapped one leaves that state, asking for the size it has changes nothing.
    #[test]
    fn an_apps_resize_of_a_shown_window_releases_maximise_and_keeps_the_corner() {
        let area = LRect::new(0.0, 26.0, 1969.0, 1100.0);
        let mut d = DesktopWindows::default();
        d.enabled = true;
        d.ensure(1, area);
        let before = d.get(1).unwrap().rect;
        assert!(!d.resize_to(1, before.w, before.h, area), "same size, no change");
        assert!(d.resize_to(1, 640.0, 480.0, area));
        let r = d.get(1).unwrap().rect;
        assert_eq!((r.x, r.y, r.w, r.h), (before.x, before.y, 640.0, 480.0));
        d.get_mut(1).unwrap().maximized = true;
        assert!(d.resize_to(1, 640.0, 480.0, area));
        let w = d.get(1).unwrap();
        assert!(!w.maximized);
        assert_eq!((w.rect.w, w.rect.h), (640.0, 480.0));
        assert!(!d.resize_to(2, 300.0, 300.0, area), "unknown window");
    }
    #[test]
    fn maximize_and_minimize_keep_restore_rect_and_stack() {
        let area = LRect::new(0.0, 30.0, 1200.0, 800.0);
        let mut d = DesktopWindows::default();
        d.enabled = true;
        d.ensure(1, area);
        d.ensure(2, area);
        let original = d.get(1).unwrap().rect;
        d.get_mut(1).unwrap().maximized = true;
        assert_eq!(d.rects(&[1, 2], area)[0].1, area);
        d.get_mut(1).unwrap().minimized = true;
        assert_eq!(d.rects(&[1, 2], area).len(), 1);
        d.get_mut(1).unwrap().minimized = false;
        d.get_mut(1).unwrap().maximized = false;
        d.raise(1);
        assert_eq!(d.rects(&[1, 2], area).last(), Some(&(1, original)));
    }
    /// A window goes to the screen's true edges: maximised, dragged or sized there, the frame
    /// itself is flush, with nothing kept free for its shadow, a bar or a hidden dock.
    #[test]
    fn windows_reach_all_four_screen_edges() {
        let screen = LRect::new(0.0, 0.0, 1920.0, 1080.0);
        let mut d = DesktopWindows { enabled: true, ..Default::default() };
        d.ensure(1, screen);
        d.get_mut(1).unwrap().maximized = true;
        assert_eq!(d.rects(&[1], screen)[0].1, screen);
        d.get_mut(1).unwrap().maximized = false;
        assert!(d.request_size(1, 1920.0, 1080.0, screen));
        assert_eq!(d.rects(&[1], screen)[0].1, screen);

        // each edge resized until the pointer stops a few points before the screen's
        let mut r = LRect::new(300.0, 200.0, 900.0, 600.0);
        r = pull_to_edges(LRect::new(4.0, r.y, r.x + r.w - 4.0, r.h), screen, Some((-1, 0)));
        r = pull_to_edges(LRect::new(r.x, -3.0, r.w, r.y + r.h + 3.0), screen, Some((0, -1)));
        r = pull_to_edges(LRect::new(r.x, r.y, 1916.0, 1074.0), screen, Some((1, 1)));
        assert_eq!(r, screen);
        assert_eq!(fit(r, screen), screen);
        assert!(fills(r, screen) && !fills(LRect::new(0.0, 0.0, 1919.0, 1080.0), screen));

        // dragged up past the top it still shows flush, so it still fills the screen; held over
        // the seam to another screen it shows where the pointer has it
        d.get_mut(1).unwrap().rect.y = -12.0;
        assert_eq!(d.rects(&[1], screen)[0].1, screen);
        assert!(d.filling(screen, None).eq([1]));
        assert!(d.filling(screen, Some(1)).next().is_none());
        d.get_mut(1).unwrap().rect.y = 12.0;
        assert!(d.filling(screen, None).next().is_none());

        // moved into a corner, the size stays; away from the edges it follows the pointer
        let moved = |x, y| pull_to_edges(LRect::new(x, y, 900.0, 600.0), screen, None);
        assert_eq!(moved(1023.0, 476.0), LRect::new(1020.0, 480.0, 900.0, 600.0));
        assert_eq!(moved(-5.0, 6.0), LRect::new(0.0, 0.0, 900.0, 600.0));
        assert_eq!(moved(-40.0, 100.0), LRect::new(-40.0, 100.0, 900.0, 600.0));
        // a resize leaves the edges it does not move alone
        let near = LRect::new(5.0, 5.0, 900.0, 600.0);
        assert_eq!(pull_to_edges(near, screen, Some((1, 0))), near);
    }
    #[test]
    fn shrinking_the_workarea_keeps_windows_reachable() {
        assert_eq!(
            fit(
                LRect::new(900.0, 700.0, 800.0, 500.0),
                LRect::new(10.0, 40.0, 300.0, 200.0)
            ),
            LRect::new(230.0, 212.0, 300.0, 200.0)
        );
    }
    #[test]
    fn snapping_keeps_restore_size_and_tracks_a_resized_workarea() {
        let area=LRect::new(10.,42.,1380.,794.);
        let mut d=DesktopWindows::default();
        d.ensure(1,area);
        let restore=d.get(1).unwrap().rect;
        d.get_mut(1).unwrap().snap=Some(crate::snap::Zone::BottomRight);
        assert_eq!(d.rects(&[1],area)[0].1,LRect::new(700.,439.,690.,397.));
        let small=LRect::new(10.,42.,800.,600.);
        assert_eq!(d.rects(&[1],small)[0].1,LRect::new(410.,342.,400.,300.));
        assert_eq!(d.get(1).unwrap().rect,restore);
        d.get_mut(1).unwrap().snap=None;
        assert_eq!(d.rects(&[1],area)[0].1,restore);
    }
}
