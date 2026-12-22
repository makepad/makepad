use crate::event::{SafeAreaInsets, WindowGeom};
use crate::makepad_math::{dvec2, Rect};
use crate::Vec2d;

const DEFAULT_MIN_DESKTOP_WIDTH: f64 = 860.;

/// Whether a foldable's screen is bent, as the platform reports it (on the web, the Device
/// Posture API: `navigator.devicePosture`, `@media (device-posture: folded)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DevicePosture {
    /// Flat: a foldable opened out or closed, and every screen that does not fold.
    #[default]
    Continuous,
    /// Bent part way at the fold, like a laptop on a table or an open book.
    Folded,
}

/// Which way a fold's crease runs across the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoldHingeOrientation {
    /// Left to right: one segment above the other (tabletop, a small laptop).
    Horizontal,
    /// Top to bottom: two segments side by side (an open book).
    Vertical,
}

/// The fold of a bent foldable, in window layout points: the segments either side of the
/// crease (`first` is the top or the left one) and the band between them, across both.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FoldHinge {
    pub orientation: FoldHingeOrientation,
    /// Empty-sized where the two segments touch.
    pub crease: Rect,
    pub first: Rect,
    pub second: Rect,
}

impl FoldHinge {
    /// The fold `posture` and `segments` describe: some only while the device is `Folded`
    /// and its fold splits the window into exactly two segments that do not overlap.
    pub fn from_posture(posture: DevicePosture, segments: &[Rect]) -> Option<FoldHinge> {
        if posture != DevicePosture::Folded {
            return None;
        }
        let &[a, b] = segments else { return None };
        let is_area = |r: Rect| {
            [r.pos.x, r.pos.y, r.size.x, r.size.y].iter().all(|v| v.is_finite()) && r.size.x > 0.0 && r.size.y > 0.0
        };
        if !is_area(a) || !is_area(b) {
            return None;
        }
        let (right, bottom) = (|r: Rect| r.pos.x + r.size.x, |r: Rect| r.pos.y + r.size.y);
        let (top, low) = if a.pos.y <= b.pos.y { (a, b) } else { (b, a) };
        if bottom(top) <= low.pos.y {
            let (x, y) = (top.pos.x.min(low.pos.x), bottom(top));
            return Some(FoldHinge {
                orientation: FoldHingeOrientation::Horizontal,
                crease: Rect { pos: dvec2(x, y), size: dvec2(right(top).max(right(low)) - x, low.pos.y - y) },
                first: top,
                second: low,
            });
        }
        let (left, other) = if a.pos.x <= b.pos.x { (a, b) } else { (b, a) };
        if right(left) <= other.pos.x {
            let (x, y) = (right(left), left.pos.y.min(other.pos.y));
            return Some(FoldHinge {
                orientation: FoldHingeOrientation::Vertical,
                crease: Rect { pos: dvec2(x, y), size: dvec2(other.pos.x - x, bottom(left).max(bottom(other)) - y) },
                first: left,
                second: other,
            });
        }
        None
    }
}

/// Controls how the system bars (status bar and navigation bar) icons and
/// text are tinted, on platforms that support it (currently Android and iOS;
/// iOS only has a status bar).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SystemBarAppearance {
    /// Pick dark or light system-bar icons automatically based on the
    /// luminance of the window's background color: a light background gets
    /// dark icons, a dark background gets light icons. This is the default.
    #[default]
    Auto,
    /// Force dark icons/text in the system bars (best for light backgrounds).
    DarkIcons,
    /// Force light icons/text in the system bars (best for dark backgrounds).
    LightIcons,
}

/// A screen-orientation lock, on platforms that rotate (Android and iOS).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ScreenOrientation {
    /// No lock: the screen follows the device and the user's rotation
    /// setting, within what the app's manifest / Info.plist allows.
    #[default]
    Auto,
    /// Portrait, either way up where the platform allows it.
    Portrait,
    /// Landscape, either way round.
    Landscape,
}

/// Whether the UI that the OS draws for the app is light or dark.
/// See [`crate::Cx::set_native_appearance`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum NativeAppearance {
    /// Follow the OS's own light/dark setting.
    #[default]
    System,
    Light,
    Dark,
}

/// The current context data relevant to adaptive views.
/// Later to be expanded with more context data like platfrom information, accessibility settings, etc.
#[derive(Clone, Debug, Default)]
pub struct DisplayContext {
    /// The event ID that last updated the display context
    pub updated_on_event_id: u64,
    /// The current screen size
    pub screen_size: Vec2d,
    /// Safe area insets for the current window in Makepad layout points
    /// (non-zero on devices with notches, rounded corners, home indicators, etc.)
    pub safe_area_insets: SafeAreaInsets,
    /// Controls the tint of the system bar (status/navigation bar) icons.
    /// Set via [`crate::Cx::set_system_bar_appearance`]; resolved and applied
    /// by the `Window` widget.
    pub system_bar_appearance: SystemBarAppearance,
    /// Set via [`crate::Cx::set_native_appearance`], `None` until the app first sets it.
    pub(crate) native_appearance: Option<NativeAppearance>,
    /// Whether a foldable is bent; `Continuous` where `posture_api_available` is false.
    pub device_posture: DevicePosture,
    /// The parts a fold splits the window into, in Makepad layout points, top-left first;
    /// empty while the window is one piece. See [`Self::fold_hinge`].
    pub viewport_segments: Vec<Rect>,
    /// Whether the platform reports a posture at all, so an app can offer its own fold
    /// layouts by hand where it does not.
    pub posture_api_available: bool,
}

impl DisplayContext {
    /// What a window's geometry tells about the screen. A zero size keeps the last known
    /// one: some platforms send it at startup (notably macOS), which would flip adaptive
    /// layouts to their fallback.
    pub fn follow_window_geom(&mut self, geom: &WindowGeom) {
        if geom.inner_size.x > 0.0 && geom.inner_size.y > 0.0 {
            self.screen_size = geom.inner_size;
        }
        self.safe_area_insets = geom.safe_area_insets;
        self.device_posture = geom.device_posture;
        self.viewport_segments.clone_from(&geom.viewport_segments);
        self.posture_api_available = geom.posture_api_available;
    }

    /// The fold of a bent foldable, from `device_posture` and `viewport_segments`.
    pub fn fold_hinge(&self) -> Option<FoldHinge> {
        FoldHinge::from_posture(self.device_posture, &self.viewport_segments)
    }

    pub fn is_desktop(&self) -> bool {
        self.screen_size.x >= DEFAULT_MIN_DESKTOP_WIDTH
    }

    /// Whether the given width qualifies as the wide "desktop" layout.
    /// Useful as a fallback signal when `screen_size` isn't known yet.
    pub fn is_desktop_width(&self, width: f64) -> bool {
        width >= DEFAULT_MIN_DESKTOP_WIDTH
    }

    pub fn is_screen_size_known(&self) -> bool {
        self.screen_size.x != 0.0 && self.screen_size.y != 0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect { pos: dvec2(x, y), size: dvec2(w, h) }
    }

    #[test]
    fn a_fold_across_the_window_is_a_horizontal_hinge_with_the_top_segment_first() {
        let (top, low) = (rect(0.0, 0.0, 800.0, 400.0), rect(0.0, 420.0, 800.0, 380.0));
        let hinge = FoldHinge::from_posture(DevicePosture::Folded, &[low, top]).unwrap();
        assert_eq!(hinge.orientation, FoldHingeOrientation::Horizontal);
        assert_eq!((hinge.first, hinge.second), (top, low), "the top segment is first whatever the order");
        assert_eq!(hinge.crease, rect(0.0, 400.0, 800.0, 20.0));
        let touching = FoldHinge::from_posture(DevicePosture::Folded, &[top, rect(0.0, 400.0, 800.0, 400.0)]).unwrap();
        assert_eq!(touching.crease, rect(0.0, 400.0, 800.0, 0.0), "segments that touch leave an empty crease");
    }

    #[test]
    fn a_fold_down_the_window_is_a_vertical_hinge_with_the_left_segment_first() {
        let (left, right) = (rect(0.0, 0.0, 500.0, 700.0), rect(520.0, 0.0, 500.0, 700.0));
        let hinge = FoldHinge::from_posture(DevicePosture::Folded, &[right, left]).unwrap();
        assert_eq!(hinge.orientation, FoldHingeOrientation::Vertical);
        assert_eq!((hinge.first, hinge.second), (left, right));
        assert_eq!(hinge.crease, rect(500.0, 0.0, 20.0, 700.0));
    }

    #[test]
    fn there_is_no_hinge_unless_folded_into_two_segments_apart() {
        let (top, low) = (rect(0.0, 0.0, 800.0, 400.0), rect(0.0, 420.0, 800.0, 380.0));
        assert_eq!(FoldHinge::from_posture(DevicePosture::Continuous, &[top, low]), None, "flat, like a dual screen");
        assert_eq!(FoldHinge::from_posture(DevicePosture::Folded, &[top]), None, "one segment");
        assert_eq!(FoldHinge::from_posture(DevicePosture::Folded, &[]), None);
        assert_eq!(FoldHinge::from_posture(DevicePosture::Folded, &[top, low, low]), None);
        assert_eq!(FoldHinge::from_posture(DevicePosture::Folded, &[top, rect(10.0, 300.0, 800.0, 400.0)]), None, "overlapping");
        assert_eq!(FoldHinge::from_posture(DevicePosture::Folded, &[top, rect(0.0, 420.0, 0.0, 380.0)]), None, "empty");
        assert_eq!(FoldHinge::from_posture(DevicePosture::Folded, &[top, rect(0.0, f64::NAN, 800.0, 380.0)]), None);
    }

    #[test]
    fn the_display_context_follows_the_window_and_derives_its_hinge() {
        let mut display = DisplayContext::default();
        let geom = WindowGeom {
            inner_size: dvec2(800.0, 800.0),
            device_posture: DevicePosture::Folded,
            viewport_segments: vec![rect(0.0, 0.0, 800.0, 400.0), rect(0.0, 420.0, 800.0, 380.0)],
            posture_api_available: true,
            ..Default::default()
        };
        display.follow_window_geom(&geom);
        assert_eq!(display.fold_hinge(), geom.fold_hinge());
        assert_eq!(display.fold_hinge().map(|h| h.orientation), Some(FoldHingeOrientation::Horizontal));
        assert!(display.posture_api_available);
        display.follow_window_geom(&WindowGeom { inner_size: dvec2(0.0, 0.0), ..Default::default() });
        assert_eq!(display.screen_size, dvec2(800.0, 800.0), "a zero size keeps the last known one");
        assert_eq!((display.fold_hinge(), display.viewport_segments.len()), (None, 0), "opened out flat");
    }
}
