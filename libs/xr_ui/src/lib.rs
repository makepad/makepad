#![forbid(unsafe_code)]
//! Headset UI for apps that stream their XR view (`makepad-xr-stream`): the same look and the
//! same gestures in every app.
//!
//! - [`XrWristMenu`]: a menu card on the left wrist. The app writes its rows (buttons, toggles,
//!   sliders, text) when what they show changes; the menu lays them out, hit-tests the right
//!   hand's tip (a controller's or a fingertip) or aim, lights the hover and reports presses
//!   (trigger, or the tip pushed through a cell) and captured slider drags.
//! - [`XrPanel`] on a [`Card`]: a floating card (beside a hand, facing the head, pinned in the
//!   room) with the same rows.
//! - [`input`]: aim, tip, trigger and grab the same for controllers and tracked hands; button
//!   edges.
//! - [`InteractionFilter`]: steady interaction poses, separate from raw tracking/rendering.
//! - [`XrTips`]: pointed controller styluses and fingertip dots, lit while touching.
//! - [`RemoteRenderer`]: draw a split overlay on the headset and return immediate input.
//! - [`haptic`]: the standard ticks (hover, press, grab, snap, limit).
//! - [`edit`]: grab-to-edit, one gesture one edit one undo step, through the app's [`EditSink`].
//!
//! A panel retains its picture until content or interaction changes. Stereo cards draw
//! sliders as geometry. Compositor quads paint the slider directly into the texture.
//! See the crate's README for adding XR to an app.

pub mod card;
pub mod edit;
pub mod haptic;
pub mod input;
pub mod menu;
pub mod panel;
pub mod remote_render;
pub mod smooth;
pub mod shapes;
pub mod tip;

pub use card::Card;
pub use edit::{EditSink, GrabEdits};
pub use haptic::{Haptic, Haptics};
pub use menu::{MenuOpen, MenuStep, SliderDrag, XrWristMenu};
pub use panel::{CellKind, DrawXrCard, Height, Rows, Tone, Width, XrPanel};
pub use remote_render::RemoteRenderer;
pub use tip::XrTips;
pub use shapes::{XrShapeKind, XrShapes, XrShapeStyle};
pub use smooth::InteractionFilter;

use makepad_widgets::*;

/// The card shader, the panel, the menu and the tips (an app with headset UI registers them).
pub fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
    panel::script_mod(vm);
    tip::script_mod(vm);
    shapes::script_mod(vm);
    menu::script_mod(vm)
}
