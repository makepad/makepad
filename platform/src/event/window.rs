use {
    crate::{
        display_context::{DevicePosture, FoldHinge},
        makepad_math::*,
        window::WindowId,
    }, //makepad_microserde::*,
    std::cell::Cell,
    std::rc::Rc,
};

/// Safe area insets describing regions of the screen that should not contain
/// interactive content (e.g., notch/Dynamic Island, home indicator, rounded corners).
///
/// Values exposed through [`WindowGeom`] are in Makepad layout points, i.e. after
/// any window DPI override has been applied. Platform backends that receive raw
/// physical pixels or native OS points must convert them through `CxWindow`
/// before publishing them to widgets or apps.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SafeAreaInsets {
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
    pub left: f64,
}

impl SafeAreaInsets {
    pub fn scale(self, scale: f64) -> Self {
        Self {
            top: self.top * scale,
            right: self.right * scale,
            bottom: self.bottom * scale,
            left: self.left * scale,
        }
    }
}

/// How far a window's picture is turned clockwise on its display, a quarter turn at a
/// time. The window's own geometry (`WindowGeom::inner_size`, its safe area, its fold) is
/// the turned picture's, so an app lays out and hit-tests in its own upright frame; the
/// backend turns the picture as it draws it (a window pass's projection and scissor) and
/// every pointer coming back. On the web a host page asks for it
/// (`WasmWebBrowser::set_display_rotation`); elsewhere it stays `Upright`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DisplayRotation {
    #[default]
    Upright,
    Clockwise90,
    Clockwise180,
    Clockwise270,
}

impl DisplayRotation {
    /// The quarter turn nearest `degrees` clockwise (-90 is 270, 450 is 90; a half rounds
    /// up, as the page's `Math.round` does); anything that is not a finite number is upright.
    pub fn from_degrees(degrees: f64) -> Self {
        if !degrees.is_finite() {
            return Self::Upright;
        }
        Self::from_quarter_turns(((degrees / 90.0 + 0.5).floor() % 4.0 + 4.0) as u32)
    }

    /// `turns` clockwise quarter turns, taken modulo four.
    pub fn from_quarter_turns(turns: u32) -> Self {
        match turns % 4 {
            0 => Self::Upright,
            1 => Self::Clockwise90,
            2 => Self::Clockwise180,
            _ => Self::Clockwise270,
        }
    }

    pub fn quarter_turns(self) -> u32 {
        match self {
            Self::Upright => 0,
            Self::Clockwise90 => 1,
            Self::Clockwise180 => 2,
            Self::Clockwise270 => 3,
        }
    }

    pub fn degrees(self) -> u32 {
        self.quarter_turns() * 90
    }

    /// Whether the picture's width lies along the display's height.
    pub fn swaps_axes(self) -> bool {
        matches!(self, Self::Clockwise90 | Self::Clockwise270)
    }

    /// The turn in clip space, to left-multiply onto a window pass's projection: NDC
    /// `(x, y)` (+y up) goes to `(y, -x)` at 90°, `(-x, -y)` at 180° and `(-y, x)` at 270°.
    /// A rotation (determinant +1), so triangles keep their winding.
    pub fn ndc_matrix(self) -> Mat4f {
        let (cos, sin) = match self {
            Self::Upright => (1.0, 0.0),
            Self::Clockwise90 => (0.0, 1.0),
            Self::Clockwise180 => (-1.0, 0.0),
            Self::Clockwise270 => (0.0, -1.0),
        };
        // Column-major: x' = cos x + sin y, y' = -sin x + cos y.
        Mat4f {
            v: [
                cos, -sin, 0.0, 0.0,
                sin, cos, 0.0, 0.0,
                0.0, 0.0, 1.0, 0.0,
                0.0, 0.0, 0.0, 1.0,
            ],
        }
    }

    /// A scissor `[x, y, w, h]` in the picture's pixels (top-left origin, `size` = the
    /// picture's `[width, height]`) as the display's pixels, top-left origin.
    pub fn scissor_to_display(self, [x, y, w, h]: [f32; 4], [width, height]: [f32; 2]) -> [f32; 4] {
        match self {
            Self::Upright => [x, y, w, h],
            Self::Clockwise90 => [height - (y + h), x, h, w],
            Self::Clockwise180 => [width - (x + w), height - (y + h), w, h],
            Self::Clockwise270 => [y, width - (x + w), h, w],
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindowGeom {
    /// Effective Makepad layout DPI for this window. This is the OS DPI unless
    /// `dpi_override` is active, in which case it is the override value.
    pub dpi_factor: f64,
    pub can_fullscreen: bool,
    pub xr_is_presenting: bool,
    /// Fullscreen, as the backend or the host window manager (`HostedFullscreen`)
    /// reports it. A maximized window is `is_maximized` instead.
    pub is_fullscreen: bool,
    /// Maximized, as the backend reports it.
    pub is_maximized: bool,
    pub is_topmost: bool,
    pub position: Vec2d,
    pub inner_size: Vec2d,
    pub outer_size: Vec2d,
    /// Safe area insets for this window in Makepad layout points. Non-zero on
    /// devices with notches, rounded corners, home indicators, etc.
    pub safe_area_insets: SafeAreaInsets,
    /// Bounding box of the window-chrome buttons drawn by this window, in
    /// Makepad layout points with a top-left origin at the top-left corner of
    /// the content view (Y increases downward — Makepad's standard coordinate
    /// system).
    ///
    /// **Per-platform values:**
    /// - **macOS** — bounding box of the three traffic-light buttons (close /
    ///   miniaturize / zoom), queried live from the OS via `standardWindowButton:`.
    ///   Buttons sit on the left side of the title bar.
    /// - **Windows** — bounding box of the three Makepad-drawn caption buttons
    ///   (minimize / maximize / close), each 46 × 29 logical px, right-aligned at
    ///   the top of the caption bar.
    /// - **Linux / Wayland with `custom_window_chrome`** — same button layout as
    ///   Windows (right-aligned, 138 × 29 logical px).
    /// - **All other platforms** (X11 with WM decorations, LinuxDirect, Android,
    ///   iOS, Web, …) — zero rect, because the platform either provides its own
    ///   chrome outside the content area or has no title bar at all.
    ///
    /// **How to use this:**
    /// When drawing custom content inside a caption bar (e.g., a title label,
    /// search field, or toolbar), use this rect to determine which region is
    /// occupied by chrome buttons so you can apply the necessary margins and avoid
    /// overdrawing the buttons.  On macOS the occupied region is on the left; on
    /// Windows / Wayland it is on the right.  A zero rect means there are no
    /// chrome buttons to avoid.
    pub window_chrome_buttons: Rect,
    /// Whether a foldable is bent (the web's Device Posture API); `Continuous` elsewhere.
    pub device_posture: DevicePosture,
    /// The parts a fold splits this window into, in Makepad layout points from the content
    /// view's top-left, top-left first; empty while it is one piece (the web's Viewport
    /// Segments API).
    pub viewport_segments: Vec<Rect>,
    /// Whether the platform reports a posture at all.
    pub posture_api_available: bool,
    /// How the picture is turned on its display (`DisplayRotation`); the sizes, insets and
    /// segments above are already the turned picture's.
    pub display_rotation: DisplayRotation,
}

impl WindowGeom {
    /// The fold of a bent foldable across this window (`DisplayContext::fold_hinge` for the app).
    pub fn fold_hinge(&self) -> Option<FoldHinge> {
        FoldHinge::from_posture(self.device_posture, &self.viewport_segments)
    }
}

#[derive(Clone, Debug)]
pub struct WindowGeomChangeEvent {
    pub window_id: WindowId,
    pub old_geom: WindowGeom,
    pub new_geom: WindowGeom,
}

#[derive(Clone, Debug)]
pub struct WindowMovedEvent {
    pub window_id: WindowId,
    pub old_pos: Vec2d,
    pub new_pos: Vec2d,
}

#[derive(Clone, Debug)]
pub struct WindowCloseRequestedEvent {
    pub window_id: WindowId,
    pub accept_close: Rc<Cell<bool>>,
}

#[derive(Clone, Debug)]
pub struct WindowClosedEvent {
    pub window_id: WindowId,
}

#[derive(Clone, Debug)]
pub enum PopupDismissReason {
    FocusLost,
    OutsideClick,
    Escape,
    Compositor,
    ParentClosed,
}

/// Notification that a popup window should be closed.
///
/// The app **must** call `WindowHandle::close()` to actually close the popup.
/// The framework does not auto-close popup windows on dismissal.
///
/// On Wayland the compositor may force-close the surface (`PopupDone`); in
/// that case `PopupDismissed` fires after the surface is already gone.
///
/// Common reasons: `OutsideClick`, `FocusLost`, `Escape`, `Compositor`,
/// `ParentClosed`.
#[derive(Clone, Debug)]
pub struct PopupDismissedEvent {
    pub window_id: WindowId,
    pub reason: PopupDismissReason,
}
/*
#[derive(Clone, Debug)]
pub struct WindowResizeLoopEvent {
    pub was_started: bool,
    pub window_id: WindowId
}*/

#[derive(Clone, Debug, Copy)]
pub enum WindowDragQueryResponse {
    NoAnswer,
    Client,
    Caption,
    SysMenu, // windows only
}

#[derive(Clone, Debug)]
pub struct WindowDragQueryEvent {
    pub window_id: WindowId,
    pub abs: Vec2d,
    pub response: Rc<Cell<WindowDragQueryResponse>>,
}

#[cfg(test)]
mod display_rotation_tests {
    use super::DisplayRotation::{self, *};

    #[test]
    fn degrees_normalise_to_the_nearest_clockwise_quarter_turn() {
        for (degrees, turn) in [
            (0.0, Upright), (90.0, Clockwise90), (180.0, Clockwise180), (270.0, Clockwise270),
            (-90.0, Clockwise270), (-180.0, Clockwise180), (-270.0, Clockwise90), (360.0, Upright),
            (450.0, Clockwise90), (-720.0, Upright), (89.0, Clockwise90), (44.9, Upright),
            // A half rounds up, as the page's Math.round does.
            (45.0, Clockwise90), (-45.0, Upright), (-135.0, Clockwise270),
            (f64::NAN, Upright), (f64::INFINITY, Upright), (1.0e300, Upright),
        ] {
            assert_eq!(DisplayRotation::from_degrees(degrees), turn, "{degrees} degrees");
        }
        for turn in [Upright, Clockwise90, Clockwise180, Clockwise270] {
            assert_eq!(DisplayRotation::from_degrees(turn.degrees() as f64), turn);
            assert_eq!(DisplayRotation::from_quarter_turns(turn.quarter_turns() + 4), turn);
            assert_eq!(turn.swaps_axes(), turn.degrees() % 180 == 90);
        }
        assert_eq!(DisplayRotation::default(), Upright);
    }

    /// Every pixel of a scissor, one at a time, through the spec's point map: the turned
    /// scissor must cover exactly the turned pixels.
    fn turned_pixels(turn: DisplayRotation, [x, y, w, h]: [f32; 4], [pw, ph]: [f32; 2]) -> Vec<(i32, i32)> {
        let (width, height) = if turn.swaps_axes() { (ph, pw) } else { (pw, ph) };
        let mut out = Vec::new();
        for py in y as i32..(y + h) as i32 {
            for px in x as i32..(x + w) as i32 {
                // The pixel's centre, mapped, back to the pixel it falls in.
                let (cx, cy) = (px as f32 + 0.5, py as f32 + 0.5);
                let (dx, dy) = match turn {
                    Upright => (cx, cy),
                    Clockwise90 => (width - cy, cx),
                    Clockwise180 => (width - cx, height - cy),
                    Clockwise270 => (cy, height - cx),
                };
                out.push((dx.floor() as i32, dy.floor() as i32));
            }
        }
        out.sort();
        out
    }

    fn rect_pixels([x, y, w, h]: [f32; 4]) -> Vec<(i32, i32)> {
        let mut out = Vec::new();
        for py in y as i32..(y + h) as i32 {
            for px in x as i32..(x + w) as i32 {
                out.push((px, py));
            }
        }
        out.sort();
        out
    }

    #[test]
    fn a_scissor_turns_onto_exactly_the_turned_pixels() {
        // The picture's pixel size: 9 wide, 5 high (the display is 5 x 9 when a turn swaps).
        let picture = [9.0, 5.0];
        let rects = [
            [0.0, 0.0, 9.0, 5.0], // the whole picture
            [0.0, 0.0, 1.0, 1.0], // its top-left pixel
            [8.0, 4.0, 1.0, 1.0], // its bottom-right pixel
            [2.0, 1.0, 3.0, 2.0], // inside
            [0.0, 3.0, 9.0, 2.0], // a strip along the bottom edge
            [6.0, 0.0, 3.0, 5.0], // a strip along the right edge
            [4.0, 2.0, 0.0, 3.0], // clipped to nothing
        ];
        for turn in [Upright, Clockwise90, Clockwise180, Clockwise270] {
            for rect in rects {
                let out = turn.scissor_to_display(rect, picture);
                assert_eq!(rect_pixels(out), turned_pixels(turn, rect, picture), "{turn:?} {rect:?} -> {out:?}");
                let display = if turn.swaps_axes() { [picture[1], picture[0]] } else { picture };
                assert!(out[0] >= 0.0 && out[1] >= 0.0 && out[0] + out[2] <= display[0] && out[1] + out[3] <= display[1],
                    "{turn:?} {rect:?} -> {out:?} leaves the {display:?} display");
            }
        }
        // The spec's own rows, for a 100 x 60 picture (a 60 x 100 display at 90 and 270).
        let r = [10.0, 20.0, 30.0, 15.0];
        assert_eq!(Clockwise90.scissor_to_display(r, [100.0, 60.0]), [60.0 - 35.0, 10.0, 15.0, 30.0]);
        assert_eq!(Clockwise180.scissor_to_display(r, [100.0, 60.0]), [100.0 - 40.0, 60.0 - 35.0, 30.0, 15.0]);
        assert_eq!(Clockwise270.scissor_to_display(r, [100.0, 60.0]), [20.0, 100.0 - 40.0, 15.0, 30.0]);
    }
}
