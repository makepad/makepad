//! How the dock fits its items along its axis: a pure function, so the
//! overlap guarantee is a unit test and not a look at the screen.
//!
//! The dock holds the launcher slot first, then one slot per app. When the
//! natural pitch does not fit, icons and spacing shrink together by one
//! factor, down to `MIN_SCALE`. Past that the apps that do not fit give way
//! to one "more" slot at the end, which opens a menu of the rest.

use makepad_widgets::makepad_micro_serde::*;
use std::collections::HashSet;

pub const DOCK_KEY: &str = "dock.layout";
pub const SPLITTER: f64 = 12.0;
pub const INSET: f64 = 2.0;
pub const MARGIN: f64 = 4.0;
pub const ICON_SHARE: f64 = 54.0 / 62.0;

#[derive(Clone, Debug, PartialEq, SerJson, DeJson)]
pub struct DockSettings {
    pub dock_pinned: Vec<String>,
    pub dock_icon_size: f64,
}

impl Default for DockSettings {
    fn default() -> Self {
        Self {
            dock_pinned: ["files", "browser", "msh", "terminal", "notes", "mail", "calendar", "calculator"]
                .into_iter().map(String::from).collect(),
            dock_icon_size: 52.0,
        }
    }
}

impl DockSettings {
    /// The dock before anyone changed it, for a build that can start `apps` (ids in menu order):
    /// the default pins it has. An image packs only some of them; its other apps take the places
    /// of the rest, so a small image's dock shows what it can start.
    pub fn for_apps<'a>(apps: impl Iterator<Item = &'a str> + Clone) -> Self {
        let mut dock = Self::default();
        let places = dock.dock_pinned.len();
        dock.dock_pinned.retain(|id| apps.clone().any(|app| app == id));
        for app in apps {
            if dock.dock_pinned.len() == places { break; }
            if !dock.dock_pinned.iter().any(|id| id == app) { dock.dock_pinned.push(app.to_string()); }
        }
        dock
    }

    pub fn from_document(bytes: &[u8]) -> Option<Self> {
        let mut dock = Self::deserialize_json(std::str::from_utf8(bytes).ok()?).ok()?;
        if !dock.dock_icon_size.is_finite() { return None; }
        dock.dock_icon_size = dock.dock_icon_size.clamp(32.0, 72.0);
        let mut seen = HashSet::new();
        dock.dock_pinned.retain(|id| !id.is_empty() && seen.insert(id.clone()));
        Some(dock)
    }

    pub fn menu_change<'a>(&self, target: &'a str) -> Option<(&'a str, DockDrop)> {
        if let Some(app) = target.strip_prefix("window-menu.keep:") {
            return Some((app, DockDrop::Insert(self.dock_pinned.len())));
        }
        target.strip_prefix("window-menu.remove:").map(|app| (app, DockDrop::Remove))
    }

    pub fn apply(&mut self, app: &str, drop: DockDrop) {
        let pins = &mut self.dock_pinned;
        if drop == DockDrop::Cancel { return; }
        pins.retain(|id| id != app);
        if let DockDrop::Insert(index) = drop {
            pins.insert(index.min(pins.len()), app.to_string());
        }
    }

    /// One slot per app, regardless of how many windows it has.
    pub fn partition<'a>(&'a self, running: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
        let mut seen = HashSet::new();
        self.dock_pinned.iter().map(String::as_str).chain(running)
            .filter(|id| seen.insert(*id)).collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockDrop {
    Insert(usize),
    Remove,
    Cancel,
}

/// Keep the original cells as the reference while the ghost moves around.
/// Otherwise the divider can run away from a drag, or oscillate under it.
#[derive(Clone, Copy, Debug)]
pub struct DockSlots {
    pub top: f64,
    pub divider: f64,
    pub pitch: f64,
    pub pinned: usize,
}

impl DockSlots {
    pub fn target(self, pinned: bool, x: f64, y: f64) -> DockDrop {
        if y < self.top - 64.0 {
            return if pinned { DockDrop::Remove } else { DockDrop::Cancel };
        }
        if !pinned && x >= self.divider { return DockDrop::Cancel; }
        let first = self.divider - SPLITTER * 0.5 - self.pitch * self.pinned as f64;
        let slot = (x - first) / self.pitch;
        // A reorder follows cell centres. An insertion follows the nearest gap.
        let index = if pinned { slot.floor() } else { slot.round() };
        DockDrop::Insert((index as usize).min(self.pinned.saturating_sub(usize::from(pinned))))
    }
}

pub fn resized_icon(start_size: f64, delta_y: f64) -> f64 {
    (start_size - delta_y).clamp(32.0, 72.0)
}

pub fn icon_padding(size: f64) -> f64 {
    INSET + (size / ICON_SHARE - size) * 0.5
}

pub fn dock_height(size: f64) -> f64 {
    // The painted tile ends at 60/64 of the canvas. Leave 4.5 points to
    // the dot, then its four points and three points of glass below it.
    icon_padding(size) + size * 60.0 / 64.0 + 4.5 + 4.0 + 3.0
}

/// The smallest share of the theme's icon size the dock shrinks to.
pub const MIN_SCALE: f64 = 0.6;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DockPlan {
    /// The one factor applied to icon size and spacing alike (1.0 = theme size).
    pub scale: f64,
    /// Distance between slot origins along the axis: the natural pitch times `scale`.
    pub pitch: f64,
    /// Apps drawn as icons; the rest are behind the "more" slot.
    pub shown: usize,
    /// Apps behind the "more" slot.
    pub overflow: usize,
}

impl DockPlan {
    pub fn mac(width: f64, apps: usize, size: f64) -> Self {
        plan((width - 24.0 - 2.0 * INSET - SPLITTER).max(1.0), apps, size / ICON_SHARE)
    }

    pub fn icon_size(self) -> f64 {
        self.pitch * ICON_SHARE
    }

    /// The launcher slot, the shown apps, and the "more" slot when apps overflow.
    pub fn slots(&self) -> usize {
        1 + self.shown + usize::from(self.overflow > 0)
    }
    /// Slot index (0 is the launcher) the app at `index` of the dock's app list
    /// is drawn in; an overflowed app is reached through the "more" slot.
    pub fn slot_of_app(&self, index: usize) -> usize {
        if index < self.shown { index + 1 } else { self.shown + 1 }
    }
}

/// `avail` is the length the slots may fill; `apps` the app count (the
/// launcher slot is extra); `natural_pitch` the theme's slot length.
pub fn plan(avail: f64, apps: usize, natural_pitch: f64) -> DockPlan {
    let slots = apps + 1;
    let natural = slots as f64 * natural_pitch;
    if natural <= avail {
        return DockPlan { scale: 1.0, pitch: natural_pitch, shown: apps, overflow: 0 };
    }
    if avail >= natural * MIN_SCALE {
        let scale = avail / natural;
        return DockPlan { scale, pitch: natural_pitch * scale, shown: apps, overflow: 0 };
    }
    let pitch = natural_pitch * MIN_SCALE;
    let capacity = (avail / pitch).floor() as usize;
    let shown = capacity.saturating_sub(2).min(apps);
    DockPlan { scale: MIN_SCALE, pitch, shown, overflow: apps - shown }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_pins_are_launchable_registry_apps_with_the_shell_beside_the_terminal() {
        let dock = DockSettings::default();
        let shell = dock.dock_pinned.iter().position(|id| id == "msh").expect("Makepad Shell is pinned");
        assert_eq!(dock.dock_pinned[shell + 1], "terminal");
        for id in &dock.dock_pinned {
            assert!(makepad_app_registry::find(id).is_some_and(|app| app.wm_launchable), "{id}");
        }
    }

    #[test]
    fn an_images_dock_holds_the_apps_it_packs() {
        let pins = |apps: &[&'static str]| DockSettings::for_apps(apps.iter().copied()).dock_pinned;
        // An instrument's image: one default pin, and the rest of what it can start after it.
        assert_eq!(pins(&["codedb", "browser", "settings", "dso"]), ["browser", "codedb", "settings", "dso"]);
        assert!(pins(&[]).is_empty());
        // A build with every default pin has the default dock, whatever else it starts.
        let defaults = DockSettings::default().dock_pinned;
        let all: Vec<&str> = ["sheets", "settings"].into_iter().chain(defaults.iter().map(String::as_str)).chain(["fab"]).collect();
        assert_eq!(DockSettings::for_apps(all.iter().copied()).dock_pinned, defaults);
        // One missing pin frees one place.
        let apps: Vec<&str> = all.iter().copied().filter(|id| *id != "mail").collect();
        let dock = DockSettings::for_apps(apps.iter().copied()).dock_pinned;
        assert_eq!((dock.len(), dock.last().map(String::as_str)), (defaults.len(), Some("sheets")));
    }

    #[test]
    fn dock_order_survives_restart_including_an_empty_dock() {
        let mut dock = DockSettings::default();
        dock.apply("notes", DockDrop::Insert(0));
        dock.apply("wl.editor", DockDrop::Insert(2));
        dock.dock_icon_size = 63.5;
        assert_eq!(DockSettings::from_document(dock.serialize_json().as_bytes()), Some(dock.clone()));
        dock.dock_pinned.clear();
        assert_eq!(DockSettings::from_document(dock.serialize_json().as_bytes()), Some(dock));
        assert_eq!(DockSettings::from_document(b"invalid"), None);
    }

    #[test]
    fn dragged_apps_reorder_pin_and_return_to_the_running_section_on_removal() {
        let mut dock = DockSettings { dock_pinned: vec!["files".into(), "notes".into()], dock_icon_size: 52.0 };
        let running = ["clock", "files", "clock", "mail"];
        assert_eq!(dock.partition(running.into_iter()), ["files", "notes", "clock", "mail"]);
        let mut slots = DockSlots { top: 600.0, divider: 226.0, pitch: 60.0, pinned: 2 };
        assert_eq!(slots.target(false, 226.0, 620.0), DockDrop::Cancel);
        dock.apply("clock", slots.target(false, 160.0, 620.0));
        assert_eq!(dock.dock_pinned, ["files", "clock", "notes"]);
        assert_eq!(dock.partition(running.into_iter()), ["files", "clock", "notes", "mail"]);
        slots.pinned += 1;
        slots.divider += slots.pitch;
        dock.apply("files", slots.target(true, 249.0, 620.0));
        assert_eq!(dock.dock_pinned, ["clock", "notes", "files"]);
        dock.apply("files", slots.target(true, 130.0, 620.0));
        assert_eq!(dock.dock_pinned, ["files", "clock", "notes"]);
        assert_eq!(slots.target(true, 190.0, 536.0), DockDrop::Insert(1));
        dock.apply("clock", slots.target(true, 190.0, 535.0));
        assert_eq!(dock.dock_pinned, ["files", "notes"]);
        assert_eq!(dock.partition(running.into_iter()), ["files", "notes", "clock", "mail"]);
        dock.apply("notes", slots.target(true, 190.0, 535.0));
        assert_eq!(dock.partition(["mail"].into_iter()), ["files", "mail"]);
    }

    #[test]
    fn dragging_the_divider_tracks_vertical_motion_from_the_press() {
        assert_eq!(resized_icon(52.0, -100.0), 72.0);
        assert_eq!(resized_icon(52.0, 100.0), 32.0);
        assert_eq!(resized_icon(52.0, -3.25), 55.25);
        assert_eq!(resized_icon(52.0, 0.0), 52.0);
    }

    const ICON: f64 = 54.0;
    const PITCH: f64 = 62.0;
    const PAD: f64 = 44.0;

    /// The slot origins, the icon rects (at full magnification) and the dock length.
    fn extent(p: &DockPlan) -> (Vec<(f64, f64)>, f64) {
        let icon = (ICON + 8.0) * p.scale;
        let spans = (0..p.slots())
            .map(|i| {
                let x = i as f64 * p.pitch;
                (x + (p.pitch - icon) * 0.5, x + (p.pitch + icon) * 0.5)
            })
            .collect();
        (spans, p.slots() as f64 * p.pitch)
    }

    #[test]
    fn many_items_never_overlap_and_stay_inside_at_every_display_width() {
        for width in [1280.0, 1920.0, 2560.0, 3440.0] {
            let avail = width - PAD;
            for apps in 0..200 {
                let p = plan(avail, apps, PITCH);
                let (spans, len) = extent(&p);
                assert!(len <= avail + 1e-9, "{apps} apps at {width}: {len} > {avail}");
                for w in spans.windows(2) {
                    assert!(w[0].1 <= w[1].0 + 1e-9, "{apps} apps at {width}: icons overlap");
                }
                assert!(spans.first().unwrap().0 >= -1e-9);
                assert!(spans.last().unwrap().1 <= len + 1e-9);
                assert!(p.scale >= MIN_SCALE - 1e-12 && p.scale <= 1.0);
                assert_eq!(p.shown + p.overflow, apps);
                assert!((p.pitch - PITCH * p.scale).abs() < 1e-9, "icon and spacing share one factor");
            }
        }
    }

    #[test]
    fn a_dock_that_fits_keeps_theme_size_and_shrinks_only_when_it_must() {
        let p = plan(1280.0 - PAD, 10, PITCH);
        assert_eq!((p.scale, p.overflow, p.shown), (1.0, 0, 10));
        // 1236 / 62 = 19 slots fit at theme size; the 20th shrinks everything.
        let p = plan(1280.0 - PAD, 18, PITCH);
        assert_eq!(p.scale, 1.0);
        let p = plan(1280.0 - PAD, 19, PITCH);
        assert!(p.scale < 1.0 && p.scale > MIN_SCALE && p.overflow == 0);
        assert!((p.slots() as f64 * p.pitch - (1280.0 - PAD)).abs() < 1e-9, "fills the dock exactly");
    }

    #[test]
    fn past_the_minimum_the_rest_goes_behind_one_more_slot() {
        // 1236 / (62 * 0.6) = 33 slots at the minimum: launcher + 31 apps + more.
        let p = plan(1280.0 - PAD, 40, PITCH);
        assert_eq!(p.scale, MIN_SCALE);
        assert_eq!((p.shown, p.overflow, p.slots()), (31, 9, 33));
        assert_eq!(p.slot_of_app(0), 1);
        assert_eq!(p.slot_of_app(30), 31);
        assert_eq!(p.slot_of_app(31), 32, "an overflowed app is reached through the more slot");
        assert_eq!(p.slot_of_app(39), 32);
        // Exactly the capacity of apps needs no more slot.
        let p = plan(1280.0 - PAD, 32, PITCH);
        assert_eq!((p.shown, p.overflow), (32, 0));
        // Wider displays hold more before overflowing.
        assert!(plan(1280.0 - PAD, 80, PITCH).overflow > 0);
        assert_eq!(plan(3440.0 - PAD, 80, PITCH).overflow, 0);
    }
}
