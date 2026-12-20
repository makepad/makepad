//! 3D procedural backgrounds for the desktop: a full-screen shader quad in
//! the wallpaper layer, in place of the theme's gradient, selectable with
//! the background cycler (SUPER+CTRL+SPACE) after the image backgrounds.
//!
//! The desk redraws a procedural background when its theme, focus or size changes.
use makepad_widgets::*;
use std::path::PathBuf;

pub mod pictures;
mod shader;
mod widget;
pub use widget::WmBackdrop;

pub fn script_mod(vm: &mut ScriptVm) {
    shader::script_mod(vm);
    widget::script_mod(vm);
}

/// The backgrounds, in cycler order (the shader's `kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Starfield,
    Terrain,
    Crystal,
    Flow,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Starfield, Kind::Terrain, Kind::Crystal, Kind::Flow];

    pub fn name(self) -> &'static str {
        match self {
            Kind::Starfield => "starfield",
            Kind::Terrain => "terrain",
            Kind::Crystal => "crystal",
            Kind::Flow => "flow",
        }
    }

    pub fn from_name(name: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.name() == name)
    }

    /// Does the background react to the pointer (so it redraws when it moves)?
    pub fn follows_pointer(self) -> bool {
        self == Kind::Crystal
    }

    /// The direction the background's light comes from, toward the light,
    /// as a unit vector (x right, y up, -z away from the viewer). The
    /// shader lights its own surfaces with it, and a window skin that
    /// wants its highlights to agree reads the same one.
    pub fn light_dir(self) -> [f32; 3] {
        let v: [f32; 3] = match self {
            Kind::Starfield => [0.3, 0.6, -0.74],
            Kind::Terrain => [-0.45, 0.35, -0.82],
            Kind::Crystal => [0.0, 0.8, 0.6],
            Kind::Flow => [0.0, 0.3, 0.95],
        };
        let n = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
        [v[0] / n, v[1] / n, v[2] / n]
    }
}

/// The background named by `MAKEPAD_WM_BACKDROP`, which picks one at start.
pub fn env_kind() -> Option<Kind> {
    std::env::var("MAKEPAD_WM_BACKDROP").ok().and_then(|n| Kind::from_name(&n))
}

/// What the wallpaper layer shows.
#[derive(Clone, Debug)]
pub enum Choice {
    /// The style's gradient.
    Plain,
    Image(PathBuf),
    Procedural(Kind),
}

/// What the desk tells the background each frame (`WmState::backdrop`).
#[derive(Default)]
pub struct Env {
    /// The focus window's rect, in window coordinates.
    pub focus: Option<Rect>,
    /// Something the background shows changed since it was last drawn.
    dirty: bool,
    /// The procedural background on show, for what follows its light.
    pub kind: Option<Kind>,
}

impl Env {
    /// The focus window's rect on the desk.
    pub fn observe(&mut self, focus: Option<Rect>) {
        self.dirty |= self.focus != focus && self.kind.is_some();
        self.focus = focus;
    }

    /// Did anything the background shows change since this was last asked?
    /// (The desk then redraws it once.)
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_focus_change_redraws_the_background_once() {
        let mut e = Env::default();
        e.kind = Some(Kind::Starfield);
        e.observe(None);
        assert!(!e.take_dirty());
        let r = Rect { pos: dvec2(10.0, 10.0), size: dvec2(100.0, 80.0) };
        e.observe(Some(r));
        assert!(e.take_dirty());
        e.observe(Some(r));
        assert!(!e.take_dirty());
    }

    #[test]
    fn a_kind_has_its_name_and_a_unit_light() {
        for k in Kind::ALL {
            assert_eq!(Kind::from_name(k.name()), Some(k));
            let l = k.light_dir();
            assert!((l[0] * l[0] + l[1] * l[1] + l[2] * l[2] - 1.0).abs() < 1e-5);
        }
    }
}
