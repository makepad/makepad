pub use makepad_widgets::desktop_style::DesktopStyle;
use makepad_widgets::tween::{Easing, QuickTo};
use makepad_widgets::*;
use crate::dock_layout::{self, DockDrop, DockPlan, DockSettings, DockSlots, INSET, MARGIN, SPLITTER};
use std::sync::Arc;

/// Seconds of a theme switch.
const STYLE_SECS: f64 = 0.65;

/// Weight 1 on `style`, 0 elsewhere.
fn one_hot(style: DesktopStyle) -> [f64; DesktopStyle::COUNT] {
    let mut w = [0.0; DesktopStyle::COUNT];
    w[style as usize] = 1.0;
    w
}

/// The crossfade between desktop styles: one weight per `DesktopStyle`
/// (indexed by its discriminant), moved together by one smoothstep tween
/// (GSAP `quickTo` with a restart on every select).
#[derive(Clone, Debug)]
pub struct StyleTween {
    pub target: DesktopStyle,
    pub dark: bool,
    /// The desk clones the presentation state each frame. Share the saved
    /// order until a gesture or menu command changes it.
    pub dock: Arc<DockSettings>,
    pub weights: [f64; DesktopStyle::COUNT],
    q: QuickTo<[f64; DesktopStyle::COUNT]>,
}
impl Default for StyleTween {
    fn default() -> Self {
        Self {
            target: DesktopStyle::Macos,
            dark: false,
            dock: Default::default(),
            weights: one_hot(DesktopStyle::Macos),
            q: QuickTo::at(one_hot(DesktopStyle::Macos)),
        }
    }
}
impl StyleTween {
    /// Heads for `style` from the visible mix, over the full duration (even
    /// when it is the current target: the appearance toggle restarts it).
    pub fn select(&mut self, style: DesktopStyle) {
        self.target = style;
        self.q
            .restart(one_hot(style), STYLE_SECS, Easing::SmoothStep);
    }
    /// Advances by `dt` seconds; `false` once landed (exactly on the target).
    pub fn step(&mut self, dt: f64) -> bool {
        let moving = self.q.step(dt);
        self.weights = self.q.value();
        moving
    }
    pub fn active(&self) -> bool {
        !self.q.is_settled()
    }
    // Desktop-only geometry arrays have no contribution in phone modes.
    pub fn value(&self, values: [f64; 4]) -> f64 {
        self.weights.iter().zip(values).map(|(w, v)| w * v).sum()
    }
    /// Allocation and layout targets use the destination style. Interpolated
    /// values are only for presentation; feeding them back into app geometry
    /// recreates child framebuffers throughout the transition.
    pub fn target_value(&self, values: [f64; 4]) -> f64 {
        values.get(self.target as usize).copied().unwrap_or(0.0)
    }
    pub fn reserved_height(&self) -> f64 {
        self.target_value([0.0, 0.0, WIN11_HEIGHT, CLASSIC_HEIGHT])
    }
    /// What a maximised window leaves at the bottom for a shelf that floats
    /// over the desk (the macOS dock and its margin); the taskbars are
    /// already out of the desk's area (`reserved_height`).
    pub fn shelf_reserve(&self) -> f64 {
        self.target_value([0.0, dock_layout::dock_height(self.dock.dock_icon_size) + MARGIN, 0.0, 0.0])
    }
    pub fn title_height(&self) -> f64 {
        self.value([0.0, 32.0, DesktopStyle::Windows.title_height(), 20.0])
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interrupted_switch_starts_from_the_visible_mix_and_lands_exactly() {
        let mut t = StyleTween::default();
        t.select(DesktopStyle::Omarchy);
        t.step(0.2);
        let old = t.weights;
        t.select(DesktopStyle::Windows2000);
        t.step(0.0);
        assert_eq!(t.weights, old);
        t.step(1.0);
        for (index, weight) in t.weights.iter().enumerate() {
            let expected = if index == DesktopStyle::Windows2000 as usize { 1.0 } else { 0.0 };
            assert_eq!(*weight, expected, "style weight at index {index}");
        }
    }
    #[test]
    fn dock_glass_follows_the_icons_and_hover_keeps_their_baseline() {
        let screen = rect(-1280.0, 40.0, 1280.0, 800.0);
        for (size, apps) in [32.0, 52.0, 54.0, 72.0].into_iter().flat_map(|size| [10, 25, 50].map(|n| (size, n))) {
            let plan = DockPlan::mac(screen.size.x, apps, size);
            let bar = shelf_layout(screen, &StyleTween::default(), plan, 0.0);
            let slots = mac_slots(bar, plan, 7);
            let first = mac_dock_cell(bar, slots, 0);
            let icon = mac_icon_box(first, 0.0);
            let last = mac_icon_box(mac_dock_cell(bar, slots, plan.slots() - 1), 0.0);
            let pad = icon.pos.y - bar.pos.y;
            assert!((icon.size.x - size * plan.scale).abs() < 1e-6);
            assert!((bar.size.y - icon.size.y - pad - (11.5 - icon.size.y / 16.0)).abs() < 1e-6);
            assert!((icon.pos.x - bar.pos.x - pad).abs() < 1e-6);
            assert!((bar.pos.x + bar.size.x - last.pos.x - last.size.x - pad).abs() < 1e-6);
            assert!((mac_dock_radius(plan.icon_size()) as f64 - pad - icon.size.x * 0.25).abs() < 1e-5);
            let dot = mac_running_dot(first);
            assert_eq!(dot.size, dvec2(4.0, 4.0));
            // The coloured tile ends at y=60 in the 64 pt SVG canvas.
            let gap = dot.pos.y - (icon.pos.y + icon.size.y * 60.0 / 64.0);
            assert!((4.0..=5.0).contains(&gap), "gap {gap} at scale {}", plan.scale);
            let bottom = screen.pos.y + screen.size.y;
            let hits = [(first, ShelfHit::Launcher)];
            assert_eq!(shelf_hit(&hits, Some((bar, bottom)), dvec2(dot.pos.x, bottom)), Some(ShelfHit::Launcher));
            for hover in [0.0, 0.5, 1.0] {
                let grown = mac_icon_box(first, hover);
                assert!((grown.pos.x + grown.size.x * 0.5 - dot.pos.x - 2.0).abs() < 1e-6);
                assert!((grown.pos.y + grown.size.y - icon.pos.y - icon.size.y).abs() < 1e-6);
                assert!(grown.size.x <= first.size.x + 1e-6);
            }
        }
    }

    #[test]
    fn splitter_is_between_groups_and_reachable_with_either_group_empty() {
        let screen = rect(-1280.0, 40.0, 1280.0, 800.0);
        for size in [32.0, 52.0, 72.0] {
            for (pinned, running) in [(0, 0), (0, 2), (7, 0), (7, 3)] {
                let plan = DockPlan::mac(screen.size.x, pinned + running, size);
                let bar = shelf_layout(screen, &StyleTween::default(), plan, 0.0);
                let slots = mac_slots(bar, plan, pinned);
                let divider = splitter_rect(bar, slots);
                let left = mac_dock_cell(bar, slots, pinned);
                assert_eq!(divider.size.x, 12.0);
                assert!((left.pos.x + left.size.x - divider.pos.x).abs() < 1e-6);
                if running > 0 {
                    let right = mac_dock_cell(bar, slots, pinned + 1);
                    assert!((divider.pos.x + 12.0 - right.pos.x).abs() < 1e-6);
                } else {
                    assert!((divider.pos.x + 12.0 + INSET - bar.pos.x - bar.size.x).abs() < 1e-6);
                }
                let hits = [(left, ShelfHit::Launcher), (divider, ShelfHit::Splitter)];
                let bottom = screen.pos.y + screen.size.y;
                for dx in [-5.9, 0.0, 5.9] {
                    assert_eq!(shelf_hit(&hits, Some((bar, bottom)), dvec2(slots.divider + dx, bottom)), Some(ShelfHit::Splitter));
                }
            }
        }
    }

    #[test]
    fn an_icon_press_becomes_a_drag_at_six_points_and_stays_one() {
        let down = dvec2(235.0, 620.0);
        let mut grab = DockGrab::Icon {
            app: "clock".into(), pinned: false, down, point: down, target: None,
            slots: DockSlots { top: 600.0, divider: 226.0, pitch: 60.0, pinned: 2 },
        };
        grab.update(dvec2(229.1, 620.0));
        assert!(matches!(grab, DockGrab::Icon { target: None, .. }));
        grab.update(dvec2(229.0, 620.0));
        assert!(matches!(grab, DockGrab::Icon { target: Some(DockDrop::Cancel), .. }));
        grab.update(dvec2(160.0, 620.0));
        assert!(matches!(grab, DockGrab::Icon { target: Some(DockDrop::Insert(1)), .. }));
        grab.update(down);
        assert_eq!(grab.cursor(), MouseCursor::Grabbing);
    }

    /// A pointer pushed against the screen's bottom edge clicks the dock icon
    /// above it; the gaps between icons go to the nearest icon; nothing
    /// beside the dock or above it is a dock hit.
    #[test]
    fn the_dock_hits_reach_the_bottom_pixel_row() {
        let screen = rect(0.0, 0.0, 1280.0, 800.0);
        let height = dock_layout::dock_height(52.0);
        let bar = rect(400.0, 800.0 - height - MARGIN, 480.0, height);
        let cell = |i: f64| rect(410.0 + i * 62.0, bar.pos.y + 6.0, 60.0, height - 12.0);
        let hits = vec![
            (cell(0.0), ShelfHit::Launcher),
            (cell(1.0), ShelfHit::App("files".into())),
            (cell(2.0), ShelfHit::App("code".into())),
        ];
        let reach = Some((bar, screen.pos.y + screen.size.y));
        let bottom = screen.size.y; // the last row, at any scale the WM maps it to
        assert_eq!(shelf_hit(&hits, reach, dvec2(500.0, bottom)), Some(ShelfHit::App("files".into())));
        assert_eq!(shelf_hit(&hits, reach, dvec2(500.0, bottom - 0.5)), Some(ShelfHit::App("files".into())));
        // in the margin under the bar and in the bar's padding
        assert_eq!(shelf_hit(&hits, reach, dvec2(560.0, bar.pos.y + bar.size.y + 1.0)), Some(ShelfHit::App("code".into())));
        assert_eq!(shelf_hit(&hits, reach, dvec2(420.0, bar.pos.y + 1.0)), Some(ShelfHit::Launcher));
        // the 2 pt gap between two cells goes to the nearer one
        assert_eq!(shelf_hit(&hits, reach, dvec2(470.6, bottom)), Some(ShelfHit::Launcher));
        assert_eq!(shelf_hit(&hits, reach, dvec2(471.6, bottom)), Some(ShelfHit::App("files".into())));
        // beside the dock and above it: no hit
        assert_eq!(shelf_hit(&hits, reach, dvec2(300.0, bottom)), None);
        assert_eq!(shelf_hit(&hits, reach, dvec2(500.0, bar.pos.y - 1.0)), None);
        // the dock sits low: a few points over the bottom edge
        assert!(800.0 - (bar.pos.y + bar.size.y) <= 4.0);
    }

    #[test]
    fn classic_quick_launch_shows_only_launchable_apps_with_browser_and_dso() {
        let pick = |have: &[&str]| classic_quick_launch_for(|id| have.contains(&id));
        assert_eq!(pick(&["browser", "dso", "settings"]), vec![None, Some("browser"), Some("dso")]);
        assert_eq!(pick(&["browser", "files", "terminal"]), vec![None, Some("browser"), Some("files"), Some("terminal")]);
        assert_eq!(pick(&["browser", "dso", "files", "terminal"]), vec![None, Some("browser"), Some("dso"), Some("files"), Some("terminal")]);
        assert_eq!(pick(&[]), vec![None]);
    }

    #[test]
    fn classic_taskbar_matches_the_work_area_on_a_displaced_screen() {
        let screen = rect(-1280.0, 40.0, 1280.0, 800.0);
        let mut style = StyleTween::default();
        style.select(DesktopStyle::Windows2000);
        assert_eq!(style.reserved_height(), 28.0);
        style.step(1.0);
        let bar = shelf_layout(screen, &style, DockPlan::mac(screen.size.x, 3, 52.0), 0.0);
        assert_eq!(bar, rect(-1280.0, 812.0, 1280.0, 28.0));
        assert_eq!(style.shelf_reserve(), 0.0);
        assert_eq!(style.title_height(), DesktopStyle::Windows2000.title_height());
    }

    #[test]
    fn visibility_filter_follows_the_settings_in_both_trays() {
        use crate::shell::bar::{BarTray, TrayId};
        use makepad_wm_api::os_settings::{MenuBarModule, MenuBarVisibility};
        let bar = rect(0.0, 0.0, 1280.0, 48.0);
        let shown = |data: &BarData| -> (Vec<BarModule>, Vec<BarModule>) {
            (data.taskbar_cells(DesktopStyle::Macos, bar).map(|(m, _, _)| m).collect(),
                win11_tray_cells(data, bar).map(|(m, _)| m).collect())
        };
        let tray = |id| BarTray { id, glyph: None, tooltip: String::new() };
        let mut data = BarData::fixture();
        data.tray = vec![tray(TrayId::Off(1))];
        let (menu, windows) = shown(&data);
        assert_eq!(menu, [BarModule::Network, BarModule::Power, BarModule::Monitor, BarModule::ControlCenter, BarModule::Clock]);
        assert_eq!(windows, [BarModule::Clock, BarModule::ControlCenter]);

        data.gamepads = 1;
        data.muted = true;
        data.desk_link = vec![("laptop".into(), "192.0.2.7".into())];
        data.temps.as_mut().unwrap().heat = crate::shell::temps::Heat::Warm;
        let (menu, windows) = shown(&data);
        for module in [BarModule::Gamepad, BarModule::DeskLink, BarModule::Temps] {
            assert!(menu.contains(&module) && windows.contains(&module), "{module:?}");
        }
        assert!(menu.contains(&BarModule::Audio));

        for module in [MenuBarModule::Gamepad, MenuBarModule::DeskLink, MenuBarModule::Temps, MenuBarModule::Network] {
            data.menu_bar.set_visibility(module, MenuBarVisibility::Hidden);
        }
        data.menu_bar.set_visibility(MenuBarModule::Bluetooth, MenuBarVisibility::Always);
        data.menu_bar.set_visibility(MenuBarModule::Battery, MenuBarVisibility::ControlCenterOnly);
        let (menu, windows) = shown(&data);
        assert_eq!(menu, [BarModule::Bluetooth, BarModule::Audio, BarModule::Monitor, BarModule::ControlCenter, BarModule::Clock]);
        assert_eq!(windows, [BarModule::Clock, BarModule::ControlCenter, BarModule::Bluetooth]);

        // the print queue appears with a job or a fault, and goes with it
        assert!(!menu.contains(&BarModule::Printers) && !windows.contains(&BarModule::Printers));
        data.printing.jobs = 1;
        let (menu, windows) = shown(&data);
        assert!(menu.contains(&BarModule::Printers) && windows.contains(&BarModule::Printers));
        data.printing = crate::shell::bar::PrintBadge { jobs: 0, fault: Some("Paper jam".into()) };
        let (menu, windows) = shown(&data);
        assert!(menu.contains(&BarModule::Printers) && windows.contains(&BarModule::Printers));
        data.printing = Default::default();

        // A service's own tray follows its module; another app's always shows.
        data.tray = vec![tray(TrayId::App { client: 1, tray: 1 }), tray(TrayId::App { client: 2, tray: 1 })];
        data.service_trays = vec![(TrayId::App { client: 2, tray: 1 }, MenuBarModule::Devhub)];
        let (menu, _) = shown(&data);
        assert!(menu.contains(&BarModule::Tray(0)) && !menu.contains(&BarModule::Tray(1)));

        // the JIT's chip: wherever a JIT reports, at rest too unless told otherwise; while it
        // compiles even under "when active"
        use crate::jit_cache::{JitBadge, JitTone};
        let jit = |tone| Some(JitBadge { tone, text: String::new(), percent: None, tooltip: String::new() });
        let both = |data: &BarData| { let (menu, windows) = shown(data); (menu.contains(&BarModule::Jit), windows.contains(&BarModule::Jit)) };
        assert_eq!(both(&data), (false, false), "no JIT here");
        data.jit = jit(JitTone::Idle);
        assert_eq!(both(&data), (true, true));
        data.menu_bar.set_visibility(MenuBarModule::O3Prewarm, MenuBarVisibility::WhenActive);
        assert_eq!(both(&data), (false, false));
        data.jit = jit(JitTone::Busy);
        assert_eq!(both(&data), (true, true));
        data.menu_bar.set_visibility(MenuBarModule::O3Prewarm, MenuBarVisibility::Hidden);
        assert_eq!(both(&data), (false, false));
    }

    #[test]
    fn win11_taskbar_centers_tiles_and_groups_the_status_icons() {
        use crate::shell::bar::{BarTray, TrayId};
        let screen = rect(-1280.0, 40.0, 1280.0, 800.0);
        let mut style = StyleTween::default();
        style.select(DesktopStyle::Windows);
        style.step(1.0);
        let bar = shelf_layout(screen, &style, DockPlan::mac(screen.size.x, 3, 52.0), 0.0);
        assert_eq!(style.reserved_height(), 48.0);
        assert_eq!(style.title_height(), 32.0);
        assert_eq!(bar, rect(-1280.0, 792.0, 1280.0, 48.0));
        let mut data = BarData::default();
        for i in 0..2 {
            data.tray.push(BarTray { id: TrayId::App { client: i, tray: 1 }, glyph: None, tooltip: String::new() });
        }
        let cells: Vec<_> = win11_tray_cells(&data, bar).collect();
        assert_eq!(cells[0], (BarModule::Clock, rect(-92.0, 792.0, 86.0, 48.0)));
        assert_eq!(cells[1], (BarModule::ControlCenter, rect(-176.0, 792.0, 84.0, 48.0)));
        assert_eq!(cells[2].0, BarModule::Tray(1));
        assert_eq!(cells[3].0, BarModule::Tray(0));
        assert_eq!(cells.len(), 4, "no style switch and no idle module in the tray");
        let hits: Vec<_> = cells.iter().map(|(m, r)| (*r, ShelfHit::Module(*m))).collect();
        for (r, hit) in &hits {
            assert_eq!(shelf_hit(&hits, None, r.pos + r.size * 0.5).as_ref(), Some(hit));
        }
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut shelf = cx.with_vm(DesktopShelf::script_new);
        shelf.bounds = bar;
        shelf.hits = hits;
        for module in [BarModule::Power, BarModule::Network, BarModule::Bluetooth, BarModule::Audio] {
            assert_eq!(shelf.anchor(&ShelfHit::Module(module)), Some(cells[1].1));
        }
        assert_eq!(shelf.anchor(&ShelfHit::Module(BarModule::Tray(0))), Some(cells[3].1));
        let left = cells[3].1.pos.x - bar.pos.x;
        let plan = dock_layout::plan(left - 12.0, 7, WIN11_PITCH);
        let tile = win11_tile(bar, left, plan, 0);
        assert_eq!(tile, rect(-814.0, 796.0, 40.0, 40.0));
        assert_eq!(win11_tile(bar, left, plan, 7).pos.x, -506.0);
        assert_eq!(win11_indicator(tile, true, false), (rect(-802.0,831.0,16.0,3.0), rgb(0,103,192)));
        assert_eq!(win11_indicator(tile, true, true).1, rgb(96,205,255));
        assert_eq!(win11_indicator(tile, false, false).0, rect(-797.0,831.0,6.0,3.0));
        for w in [240.0, 400.0, 640.0, 1280.0] {
            let bar = rect(0.0, 0.0, w, 48.0);
            let tray = win11_tray_cells(&data, bar).last().unwrap().1;
            let plan = dock_layout::plan(tray.pos.x - 12.0, 60, WIN11_PITCH);
            let last = win11_tile(bar, tray.pos.x, plan, plan.slots() - 1);
            assert!(last.pos.x + last.size.x < tray.pos.x);
        }
    }

    #[test]
    fn taskbar_module_rects_match_the_buttons_and_open_flyouts_above_the_shelf() {
        use crate::shell::{bar::{bar_placement, BarModule, BarTray, TrayId}, panels::panel_card_rect};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut shelf = cx.with_vm(DesktopShelf::script_new);
        shelf.bar_data.tray.push(BarTray { id: TrayId::App { client: 1, tray: 1 }, glyph: None, tooltip: String::new() });
        let screen = rect(-1280.0, 40.0, 1280.0, 800.0);
        let bottom = screen.pos.y + screen.size.y;
        for style in [DesktopStyle::Windows, DesktopStyle::Windows2000] {
            for segmented in [false, true] {
                let placed = bar_placement(style, segmented, true, 26.0);
                assert_eq!(placed.strip, None);
                assert_eq!(placed.reserved_top, 0.0);
            }
            let h = style.shelf_height();
            shelf.bounds = rect(screen.pos.x, bottom - h, screen.size.x, h);
            shelf.hits = shelf.bar_data.taskbar_cells(style, shelf.bounds)
                .map(|(module, _, cell)| (cell, ShelfHit::Module(module))).collect();
            for module in [BarModule::Tray(0), BarModule::Network, BarModule::Audio, BarModule::Monitor, BarModule::Clock] {
                let hit = ShelfHit::Module(module);
                let anchor = shelf.anchor(&hit).unwrap();
                assert_eq!(shelf.hit(anchor.pos + anchor.size * 0.5), Some(hit));
                assert!(anchor.pos.x > screen.pos.x + screen.size.x * 0.8);
                assert_eq!(anchor.pos.y + anchor.size.y, bottom);
                let card = panel_card_rect(anchor, screen, 360.0, 470.0, 8.0, 26.0);
                assert_eq!(card.pos.y + card.size.y, shelf.bounds.pos.y - 8.0);
                assert_eq!(card.pos.x + card.size.x, screen.pos.x + screen.size.x - 8.0);
            }
            assert!(shelf.anchor(&ShelfHit::Module(BarModule::Tray(1))).is_none());
        }
    }

    /// The main screen's shelf stands aside during fullscreen.
    #[test]
    fn the_dock_hides_under_a_fullscreen_main_screen() {
        for style in [DesktopStyle::Macos, DesktopStyle::Windows, DesktopStyle::Windows2000] {
            assert!(dock_visible(style, false), "{style:?}");
            assert!(!dock_visible(style, true), "{style:?}");
        }
        for style in [DesktopStyle::Ios, DesktopStyle::Android] {
            assert!(!dock_visible(style, false), "{style:?}");
            assert!(!dock_visible(style, true), "{style:?}");
        }
    }
}

use crate::desk::WmState;
use makepad_app_host::ClientId;
use crate::shell::{
    alpha, rgb,
    bar::{jit_chip, mic_dot, printer_glyph, BarData, BarModule, MIC_DOT_SLOT},
    ui::{rect, HAlign, Ico, ShellDraw},
};
use makepad_widgets::app_icon::AppIconDraw;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Script, ScriptHook)]
#[repr(u32)]
pub enum MacCaption {
    #[pick]
    None = 0,
    Close = 1,
    Minimize = 2,
    Maximize = 3,
}

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    let MacCaption = set_type_default() do #(MacCaption::script_api(vm))
    // Square chrome lies on whole points and is told from its distance to the edges alone; only
    // rounded chrome measures a box. The caption glyphs are `DrawMacCaption`'s: in here they
    // would cost every title bar and button their registers.
    set_type_default() do #(DrawDesktopChrome::script_shader(vm)) {
        ..mod.draw.DrawQuad
        color: #eeeeee
        radius: 6.0
        bevel: 0.0
        pressed: 0.0
        selected: 0.0
        top_only: 0.0
        title_gradient: 0.0
        title_gradient_end: #a6caf0
        frame_width: 0.0
        pixel: fn() {
            let p = self.pos * self.rect_size
            let q = self.rect_size - p
            let near = min(p.x, p.y)
            let far = min(q.x, q.y)
            let inset = min(near, far)
            // Inside a frame: nearly all of the window.
            if self.frame_width > 0.0 && inset >= self.frame_width { return vec4(0.0) }
            // A coverage ramp would blend a square frame's edges into the desk, and show the
            // wallpaper along a title's join with the app surface.
            let square = self.radius <= 0.0 && self.frame_width + self.top_only + self.bevel >= 1.0
            let bevel = if inset < 2.0 {self.bevel} else {0.0}
            // The plain face of square chrome: nearly all of a title or a button.
            if square && bevel + self.selected <= 0.0 {
                return vec4(mix(self.color.rgb, self.title_gradient_end.rgb, self.pos.x * self.title_gradient) * self.color.w, self.color.w)
            }
            let lit = floor(near) < floor(far)
            var alpha = self.color.w
            if !square {
                let half = self.rect_size * 0.5
                let k = min(self.radius, min(half.x, half.y))
                let b = max(p, q) - self.rect_size + vec2(k, k)
                var d = min(max(b.x, b.y), 0.0) + length(max(b, vec2(0.0, 0.0))) - k
                if self.frame_width > 0.0 {
                    d = max(d, 0.0 - length(max(vec2(self.frame_width) - min(p, q), vec2(0.0, 0.0))))
                }
                alpha *= clamp(d * -0.70710678 * self.draw_pass.dpi_factor, 0.0, 1.0)
            }
            let at = floor((p + self.rect_pos) * self.draw_pass.dpi_factor)
            let checker = self.selected * step(0.5, fract((at.x + at.y) * 0.5))
            // Two whole-point rings, the bottom and right edges owning the corners. Raised
            // frames have a face-coloured rim. Soft buttons have the white highlight on the
            // outside and invert when pressed.
            let outer = inset < 1.0
            let light = if outer == (self.frame_width > 0.0) {#xd4d0c8.rgb} else {#xffffff.rgb}
            let shade = if outer {0.25098039} else {0.50196078}
            let sunk = if lit {self.pressed} else {1.0 - self.pressed}
            let ring = mix(light, vec3(shade), sunk)
            let fill = mix(self.color.rgb, vec3(1.0), checker)
            let face = mix(fill, self.title_gradient_end.rgb, self.pos.x * self.title_gradient)
            return vec4(mix(face, ring, bevel) * alpha, alpha)
        }
    }
    // The glyph on a macOS window button, over its face.
    set_type_default() do #(DrawMacCaption::script_shader(vm)) {
        ..mod.draw.DrawQuad
        caption: MacCaption.None
        ink: #0000
        pixel: fn() {
            let sdf = Sdf2d.viewport(self.pos * self.rect_size)
            let c = self.rect_size * 0.5
            match self.caption {
                MacCaption.Close => {
                    sdf.move_to(c.x-2.8,c.y-2.8)
                    sdf.line_to(c.x+2.8,c.y+2.8)
                    sdf.move_to(c.x-2.8,c.y+2.8)
                    sdf.line_to(c.x+2.8,c.y-2.8)
                    sdf.stroke(self.ink,1.35)
                }
                MacCaption.Minimize => {
                    sdf.move_to(c.x-3.25,c.y)
                    sdf.line_to(c.x+3.25,c.y)
                    sdf.stroke(self.ink,1.5)
                }
                MacCaption.Maximize => {
                    sdf.move_to(c.x-3.1,c.y-0.9)
                    sdf.line_to(c.x+0.9,c.y+3.1)
                    sdf.line_to(c.x-3.1,c.y+3.1)
                    sdf.close_path()
                    sdf.fill(self.ink)
                    sdf.move_to(c.x+3.1,c.y+0.9)
                    sdf.line_to(c.x-0.9,c.y-3.1)
                    sdf.line_to(c.x+3.1,c.y-3.1)
                    sdf.close_path()
                    sdf.fill(self.ink)
                }
                _ => {}
            }
            return sdf.result
        }
    }
    mod.widgets.DesktopShelfBase = #(DesktopShelf::register_widget(vm))
    mod.widgets.DesktopShelf = set_type_default() do mod.widgets.DesktopShelfBase {
        width: Fill height: Fill
        d +: {text.text_style: theme.font_regular text_bold.text_style: theme.font_bold}
        chrome +: {}
        start_logo +: {
            opacity: instance(1.0)
            pixel: fn() {
                let p = abs(self.pos - vec2(0.5)) * self.rect_size
                let gap = 0.75
                let aa = 0.5 / self.draw_pass.dpi_factor
                let a = smoothstep(gap-aa, gap+aa, min(p.x, p.y)) * self.opacity
                return mix(#x4cc2ff, #x0078d4, self.pos.y) * a
            }
        }
        acrylic: GaussRoundedView {
            width: Fill height: Fill show_bg: true
            draw_bg +: {
                blur_level: 4.5 tint_alpha: 0.85
                border_width: 0.0 shadow_radius: 0.0 shadow_offset: vec2(0.0)
                // A flush rectangular shelf needs full coverage at the screen
                // edges. Keep the rounded mask and lens on floating surfaces.
                pixel: fn() {
                    let p = self.rect_pos2 + self.pos * self.rect_size3
                    let blurred = self.sample_gauss(p / max(self.source_size, vec2(1.0)))
                    let color = mix(blurred.rgb, self.tint_color.rgb, self.tint_alpha)
                    return vec4(color, 1.0) * self.layer_opacity
                }
            }
        }
        glass: GlassPanel {
            width: Fill height: Fill
            draw_bg +: {
                blur_level: 4.5
                lensing_strength: 0.0
                diffraction_strength: 0.0
                tint_color: #dddded
                tint_alpha: 0.22
                surface_alpha: 0.88
                specular_strength: 0.025
                border_alpha: 0.20
                border_width: 0.65
                shadow_radius: 10.0
                shadow_color: #0005
            }
        }
    }
}
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawDesktopChrome {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    pub color: Vec4f,
    #[live]
    pub radius: f32,
    #[live]
    pub bevel: f32,
    #[live]
    pub pressed: f32,
    #[live]
    pub selected: f32,
    #[live]
    pub top_only: f32,
    #[live]
    pub title_gradient: f32,
    #[live]
    pub title_gradient_end: Vec4f,
    #[live]
    pub frame_width: f32,
}
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawMacCaption {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    pub caption: MacCaption,
    #[live]
    pub ink: Vec4f,
}
#[derive(Clone, Debug, PartialEq)]
pub enum ShelfHit {
    Launcher,
    Splitter,
    App(String),
    /// The dock's last slot when apps did not fit: how many apps are drawn
    /// before it, so the rest are `dock_items()[shown..]`.
    More(usize),
    Window(ClientId),
    Module(crate::shell::bar::BarModule),
    ShowDesktop,
}

pub enum DockGrab {
    Resize { start_y: f64, size: f64 },
    Icon {
        app: String,
        pinned: bool,
        slots: DockSlots,
        down: Vec2d,
        point: Vec2d,
        target: Option<DockDrop>,
    },
}

impl DockGrab {
    pub fn cursor(&self) -> MouseCursor {
        match self {
            Self::Resize { .. } => MouseCursor::NsResize,
            Self::Icon { target: Some(_), .. } => MouseCursor::Grabbing,
            Self::Icon { .. } => MouseCursor::Hand,
        }
    }

    pub fn update(&mut self, p: Vec2d) {
        if let Self::Icon { pinned, slots, down, point, target, .. } = self {
            *point = p;
            if target.is_some() || (p - *down).length() >= 6.0 {
                *target = Some(slots.target(*pinned, p.x, p.y));
            }
        }
    }
}

#[derive(Script, ScriptHook, Widget)]
pub struct DesktopShelf {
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
    chrome: DrawDesktopChrome,
    #[rust]
    app_icons: AppIconDraw,
    #[live]
    d: ShellDraw,
    #[live]
    glass: WidgetRef,
    #[live]
    acrylic: WidgetRef,
    #[live]
    start_logo: DrawQuad,
    #[rust]
    clock_sample: String,
    #[rust]
    date: String,
    #[redraw]
    #[rust]
    area: Area,
    #[rust]
    hits: Vec<(Rect, ShelfHit)>,
    #[rust]
    pub bar_data: crate::shell::bar::BarData,
    #[rust]
    slots: Option<DockSlots>,
    #[rust]
    pub grab: Option<DockGrab>,
    #[rust]
    positions: HashMap<String, f64>,
    #[rust]
    reflow_frame: NextFrame,
    #[rust]
    reflow_time: f64,
    #[rust]
    bounds: Rect,
    /// A bottom shelf's reach: its bar and the screen's bottom edge under it
    /// (the dock's hits go down to the last pixel row).
    #[rust]
    bottom_reach: Option<(Rect, f64)>,
    /// The area the shelf laid out in at the last draw (the whole window).
    #[rust]
    screen: Rect,
    #[rust]
    overlay: Option<DrawList2d>,
    #[rust]
    hover: Option<ShelfHit>,
    #[rust]
    dark: bool,
    #[rust]
    hover_mix: Vec<(ShelfHit, f64)>,
    #[rust]
    hover_frame: NextFrame,
    #[rust]
    hover_time: f64,
    #[rust]
    starting: HashMap<String, f64>,
    #[rust]
    start_frame: NextFrame,
    #[rust]
    bounce: bool,
    #[rust]
    start_visible: bool,
}
impl DesktopShelf {
    pub fn hit(&self, p: Vec2d) -> Option<ShelfHit> {
        shelf_hit(&self.hits, self.bottom_reach, p)
    }
    pub fn anchor(&self, hit: &ShelfHit) -> Option<Rect> {
        // Start and the individual settings pages can open the same flyouts
        // directly, without a click on the grouped Windows status icons.
        let find = |target: &ShelfHit| self.hits.iter().find(|(_, h)| h == target);
        let (r, _) = find(hit).or_else(|| match hit {
            ShelfHit::Module(BarModule::Power | BarModule::Network | BarModule::Bluetooth | BarModule::Audio | BarModule::DeskLink) =>
                find(&ShelfHit::Module(BarModule::ControlCenter)),
            _ => None,
        })?;
        Some(rect(r.pos.x, self.bounds.pos.y, r.size.x, self.bounds.size.y))
    }
    pub fn begin_grab(&mut self, cx: &mut Cx, hit: &ShelfHit, p: Vec2d, dock: &DockSettings) -> bool {
        let Some(slots) = self.slots else { return false };
        let grab = match hit {
            ShelfHit::Splitter => DockGrab::Resize { start_y: p.y, size: dock.dock_icon_size },
            ShelfHit::App(app) => DockGrab::Icon {
                app: app.clone(), pinned: dock.dock_pinned.contains(app), slots,
                down: p, point: p, target: None,
            },
            _ => return false,
        };
        if matches!(grab, DockGrab::Icon { .. }) {
            self.positions.clear();
            for (r, hit) in &self.hits {
                if let ShelfHit::App(app) = hit {
                    self.positions.insert(app.clone(), r.pos.x);
                }
            }
            self.reflow_time = 0.0;
        }
        self.clear_hover(cx);
        cx.set_cursor(grab.cursor());
        self.grab = Some(grab);
        true
    }
    pub fn clear_hover(&mut self, cx: &mut Cx) {
        self.hover = None;
        self.hover_mix.clear();
        self.redraw(cx);
    }
    /// The area the shelf last laid out in.
    pub fn screen_rect(&self) -> Rect {
        self.screen
    }
    pub fn contains(&self, p: Vec2d) -> bool {
        (self.bounds.contains(p) && self.bounds.size.y > 0.0)
            || self.bottom_reach.is_some_and(|(bar, bottom)| in_bottom_reach(bar, bottom, p))
    }
    pub fn hover_at(&mut self, cx: &mut Cx, p: Vec2d) -> Option<ShelfHit> {
        let h = self.hit(p);
        if h != self.hover {
            self.hover = h.clone();
            self.hover_time = 0.0;
            self.hover_frame = cx.new_next_frame();
            self.redraw(cx);
        }
        h
    }
    fn draw_carried(&mut self, cx: &mut Cx2d, size: f64) {
        let Some(DockGrab::Icon { app, point, target: Some(target), .. }) = &self.grab else { return };
        let removing = *target == DockDrop::Remove;
        let opacity = if removing { 0.55 } else { 1.0 };
        let icon = rect(point.x - size * 0.5, point.y - size * 0.5, size, size);
        let ink = if self.dark { rgb(245,245,248) } else { rgb(30,30,34) };
        if !crate::wayland_view::draw_foreign_icon(cx, app, icon, opacity) {
            self.app_icons.draw(cx, app, DesktopStyle::Macos, icon, opacity, alpha(ink, opacity));
        }
        if removing {
            let hint = rect(point.x - 34.0, icon.pos.y + size + 4.0, 68.0, 24.0);
            self.chrome.radius = 8.0;
            self.chrome.color = alpha(rgb(30,30,34), 0.78);
            self.chrome.draw_abs(cx, hint);
            self.d.label(cx, hint, false, 12.0, rgb(255,255,255), HAlign::Center, "Remove");
        }
    }
    fn classic_taskbar(&mut self, cx: &mut Cx2d, state: &WmState, bar: Rect, tray_left: f64, opacity: f32) {
        use crate::shell::{bar::BarModule, menu::ShellMenu};
        let (x, y, w) = (bar.pos.x, bar.pos.y, bar.size.x);
        let light = alpha(rgb(255, 255, 255), opacity);
        let shadow = alpha(rgb(128, 128, 128), opacity);
        let ink = alpha(rgb(0, 0, 0), opacity);
        self.d.solid(cx, rect(x, y, w, 1.0), light);
        self.d.solid(cx, rect(x, y + 1.0, w, 1.0), alpha(rgb(223, 223, 223), opacity));
        // Centre the controls in the band below the two top highlights.
        let top = (y + (bar.size.y - 22.0) * 0.5 + 1.0).round();
        let tray = rect(x + tray_left - 2.0, top, w - tray_left, 22.0);
        // Keep the full-height module hits of draw_taskbar_tray. The old
        // trailing Show Desktop slot now holds the style switcher.
        if state.style.target == DesktopStyle::Windows2000 {
            self.classic_edge(cx, tray, shadow, light);
            let palette = rect(x + w - 25.0, top, 22.0, 22.0);
            self.d.icon_centered(cx, Ico::Palette, palette, 16.0, ink);
            self.hits.push((palette, ShelfHit::Module(BarModule::Style)));
        }
        let open = cx.widget_tree().find_flood(self.uid, ids!(shell_menu))
            .borrow::<ShellMenu>().is_some_and(|menu| menu.classic_start_open());
        let start = rect(x + 2.0, top, 58.0, 22.0);
        self.classic_button(cx, start, ShelfHit::Launcher, "applications", "Start", open, opacity);
        let mut left = x + 64.0;
        let clients = state.dock_clients();
        // On small desktops collapse Quick Launch before squeezing window titles.
        let room = tray.pos.x - left - if clients.is_empty() { 0.0 } else { 28.0 };
        let quick = ((room - 24.0) / 22.0).floor().max(0.0) as usize;
        let shortcuts = classic_quick_launch(&state.launchable);
        for (i, app) in shortcuts.into_iter().take(quick).enumerate() {
            if i == 0 {
                self.classic_divider(cx, left, top, light, shadow);
                left += 12.0;
            }
            let cell = rect(left, top, 22.0, 22.0);
            let icon = crate::shell::ui::inset(cell, 3.0);
            let hit = app.map_or(ShelfHit::ShowDesktop, |id| ShelfHit::App(id.into()));
            if self.hover.as_ref() == Some(&hit) { self.classic_edge(cx, cell, light, shadow); }
            if let Some(app) = app {
                self.app_icons.draw(cx, app, DesktopStyle::Windows2000, icon, opacity, ink);
            } else {
                self.d.icon(cx, Ico::Monitor, icon, ink);
            }
            self.hits.push((cell, hit));
            left += cell.size.x;
        }
        if tray.pos.x - left > 12.0 {
            self.classic_divider(cx, left, top, light, shadow);
            left += 12.0;
        }
        let active = state.layout().focused_client().filter(|c| !state.layout().desktop.minimized(*c));
        let pitch = ((tray.pos.x - left).max(0.0) / clients.len().max(1) as f64).min(163.0);
        let gap = 3.0f64.min((pitch / 4.0).floor());
        for (i, client) in clients.into_iter().enumerate() {
            let Some(slot) = state.clients.get(&client) else { continue };
            let x = left + i as f64 * pitch;
            let button = rect(x.round(), top, (x + pitch).round() - x.round() - gap, 22.0);
            self.classic_button(cx, button, ShelfHit::Window(client), &slot.app, slot.display_title(), Some(client) == active, opacity);
        }
    }

    fn classic_edge(&mut self, cx: &mut Cx2d, r: Rect, tl: Vec4f, br: Vec4f) {
        let (x,y,w,h) = (r.pos.x,r.pos.y,r.size.x,r.size.y);
        self.d.solid(cx, rect(x, y, w, 1.0), tl);
        self.d.solid(cx, rect(x, y, 1.0, h), tl);
        self.d.solid(cx, rect(x, y + h - 1.0, w, 1.0), br);
        self.d.solid(cx, rect(x + w - 1.0, y, 1.0, h), br);
    }

    fn classic_divider(&mut self, cx: &mut Cx2d, x: f64, y: f64, light: Vec4f, shadow: Vec4f) {
        self.d.solid(cx, rect(x, y, 1.0, 22.0), shadow);
        self.d.solid(cx, rect(x + 1.0, y, 1.0, 22.0), light);
        self.classic_edge(cx, rect(x + 5.0, y + 1.0, 3.0, 20.0), light, shadow);
    }

    fn classic_button(&mut self, cx: &mut Cx2d, r: Rect, hit: ShelfHit, app: &str, label: &str, pressed: bool, opacity: f32) {
        let start = hit == ShelfHit::Launcher;
        self.chrome.pressed = if pressed { 1.0 } else { 0.0 };
        self.chrome.selected = if start { 0.0 } else { self.chrome.pressed };
        self.chrome.radius = 0.0;
        self.chrome.bevel = 1.0;
        self.chrome.color = alpha(rgb(212, 208, 200), opacity);
        self.chrome.draw_abs(cx, r);
        let shift = self.chrome.pressed as f64;
        let ink = alpha(rgb(0, 0, 0), opacity);
        if r.size.x >= 24.0 {
            let icon = rect(r.pos.x + 4.0 + shift, r.pos.y + 3.0 + shift, 16.0, 16.0);
            if start {
                // Pixel columns give the four coloured panes a waving silhouette.
                for (i, rise) in [2,1,1,0,0,0,1,1,2,2,3,3,3,2,2,1].into_iter().enumerate() {
                    let x = icon.pos.x + i as f64;
                    let y = icon.pos.y + rise as f64;
                    self.d.solid(cx, rect(x, y, 1.0, 13.0), ink);
                    if matches!(i, 1..=6 | 9..=14) {
                        let (top, bottom) = if i < 8 { (rgb(255, 48, 0), rgb(0, 80, 255)) } else { (rgb(0, 184, 0), rgb(255, 212, 0)) };
                        self.d.solid(cx, rect(x, y + 1.0, 1.0, 5.0), alpha(top, opacity));
                        self.d.solid(cx, rect(x, y + 7.0, 1.0, 5.0), alpha(bottom, opacity));
                    }
                }
            } else if !crate::wayland_view::draw_foreign_icon(cx, app, icon, opacity) {
                self.app_icons.draw(cx, app, DesktopStyle::Windows2000, icon, opacity, ink);
            }
            let text = rect(r.pos.x + 23.0 + shift, r.pos.y + shift, r.size.x - 26.0, r.size.y);
            if text.size.x >= 10.0 {
                self.d.label_elided(cx, text, start || pressed, 12.0, ink, HAlign::Left, label);
            }
        }
        self.hits.push((r, hit));
    }

    fn win11_highlight(&mut self, cx: &mut Cx2d, tile: Rect, opacity: f32) {
        let white = rgb(255,255,255);
        self.d.rounded(cx, tile, alpha(white, opacity * if self.dark { 0.06 } else { 0.70 }), 4.0);
        self.d.solid(cx, rect(tile.pos.x + 4.0, tile.pos.y, tile.size.x - 8.0, 1.0),
            alpha(white, opacity * if self.dark { 0.09 } else { 0.55 }));
    }

    fn win11_tray(&mut self, cx: &mut Cx2d, bar: Rect, opacity: f32) -> f64 {
        use crate::shell::bar::{local_now, volume_icon};
        let ink = alpha(if self.dark { rgb(255,255,255) } else { rgb(26,26,26) }, opacity);
        let edge = alpha(if self.dark { rgb(255,255,255) } else { rgb(0,0,0) }, opacity * 0.08);
        self.d.solid(cx, rect(bar.pos.x, bar.pos.y, bar.size.x, 1.0), edge);
        let show = rect(bar.pos.x + bar.size.x - SHOW_DESKTOP_WIDTH, bar.pos.y, SHOW_DESKTOP_WIDTH, bar.size.y);
        self.d.solid(cx, rect(show.pos.x, show.pos.y + 8.0, 1.0, show.size.y - 16.0), alpha(ink, opacity * 0.26));
        if self.hover == Some(ShelfHit::ShowDesktop) { self.d.solid(cx, show, edge); }
        self.hits.push((show, ShelfHit::ShowDesktop));

        // Use the same minute tick as the bar. No calendar conversion on animation frames.
        if self.clock_sample != self.bar_data.clock {
            self.clock_sample.clone_from(&self.bar_data.clock);
            self.date = local_now().map(|t| format!("{:02}/{:02}/{:04}", t.day, t.month, t.year)).unwrap_or_default();
        }
        let mut left = show.pos.x;
        for (module, cell) in win11_tray_cells(&self.bar_data, bar) {
            left = cell.pos.x;
            let hit = ShelfHit::Module(module);
            if self.hover.as_ref() == Some(&hit) || self.bar_data.open_panel == Some(module) {
                let tile = rect(cell.pos.x + 1.0, cell.pos.y + 4.0, cell.size.x - 2.0, cell.size.y - 8.0);
                self.win11_highlight(cx, tile, opacity);
            }
            self.hits.push((cell, hit));
            let (x, y) = (cell.pos.x + cell.size.x * 0.5, cell.pos.y + cell.size.y * 0.5);
            let size = cell.size.x.min(16.0);
            let icon = rect(x - size * 0.5, y - size * 0.5, size, size);
            match module {
                BarModule::Clock => {
                    let time = self.clock_sample.split_whitespace().find(|s| s.contains(':')).unwrap_or(&self.clock_sample);
                    let line = |top| rect(cell.pos.x, top, (cell.size.x - 8.0).max(0.0), 16.0);
                    self.d.label_elided(cx, line(y - 16.0), false, 12.0, ink, HAlign::Right, time);
                    self.d.label_elided(cx, line(y), false, 12.0, ink, HAlign::Right, &self.date);
                }
                BarModule::ControlCenter => {
                    let data = &self.bar_data;
                    let wifi = if data.network == Some(false) { Ico::WifiOff } else { Ico::Wifi };
                    let volume = volume_icon(data.volume, data.muted);
                    let glyphs = [(BarModule::Network, wifi), (BarModule::Audio, volume), (BarModule::Power, Ico::Battery)]
                        .map(|(module, glyph)| data.shows(module, DesktopStyle::Windows).then_some(glyph));
                    let count = glyphs.iter().flatten().count();
                    let pitch = cell.size.x / 3.5;
                    for (i, glyph) in glyphs.into_iter().flatten().enumerate() {
                        let slot = rect(x + (i as f64 - count as f64 * 0.5) * pitch, cell.pos.y, pitch, cell.size.y);
                        self.d.icon_centered(cx, glyph, slot, pitch.min(16.0), ink);
                    }
                }
                BarModule::Tray(i) => {
                    if let Some(texture) = self.bar_data.tray[i].glyph.as_ref() {
                        self.d.glyph(cx, texture, icon, ink);
                    } else {
                        self.d.icon(cx, Ico::Dot, icon, ink);
                    }
                }
                BarModule::Bluetooth => self.d.icon(cx, Ico::Bluetooth, icon, ink),
                BarModule::Gamepad => self.d.icon(cx, Ico::Gamepad, icon, ink),
                BarModule::Temps => self.d.icon(cx, Ico::Thermometer, icon, ink),
                BarModule::Printers => printer_glyph(cx, &mut self.d, &self.bar_data.printing, icon, icon.size.x, ink),
                BarModule::Jit => if let Some(badge) = self.bar_data.jit.as_ref() { jit_chip(cx, &mut self.d, badge, icon, icon.size.x, ink) },
                BarModule::DeskLink => self.d.icon(cx, Ico::Record, icon, ink),
                _ => {}
            }
        }
        left - bar.pos.x
    }

    fn button(
        &mut self,
        cx: &mut Cx2d,
        r: Rect,
        hit: ShelfHit,
        active: bool,
        label: &str,
        running: bool,
        style: DesktopStyle,
        opacity: f32,
    ) {
        let hover = self.hover.as_ref() == Some(&hit);
        let amount = self
            .hover_mix
            .iter()
            .find(|(h, _)| h == &hit)
            .map(|(_, v)| *v)
            .unwrap_or(0.0);
        let mac = style == DesktopStyle::Macos;
        self.chrome.pressed = 0.0;
        self.chrome.selected = 0.0;
        let ink = alpha(
            if style.supports_dark() && self.dark {
                rgb(240, 240, 245)
            } else {
                rgb(28, 30, 36)
            },
            opacity,
        );
        if !mac && (hover || active) {
            self.win11_highlight(cx, r, opacity);
        }
        let app_id = match &hit {
            ShelfHit::App(app) => app.as_str(),
            ShelfHit::Launcher => "applications",
            _ => "app",
        };
        let mut icon_box = if mac {
            mac_icon_box(r, amount)
        } else {
            let size = 24.0f64.min(r.size.x).min(r.size.y);
            rect(r.pos.x + (r.size.x - size) * 0.5, r.pos.y + (r.size.y - size) * 0.5, size, size)
        };
        if self.bounce {
            if let Some(since) = self.starting.get(app_id) {
                self.start_visible = true;
                // A soft hop, then a rest. Move only the picture: its hit target and
                // running indicator stay still, including while the pointer hovers it.
                let phase = ((crate::host::now() - since) / 0.95).fract();
                let hop = if phase < 0.65 { (std::f64::consts::PI * phase / 0.65).sin().powi(2) } else { 0.0 };
                icon_box.pos.y -= icon_box.size.y * 0.24 * hop;
            }
        }
        if !mac && hit == ShelfHit::Launcher {
            self.start_logo.draw_vars.set_dyn_instance(cx, id!(opacity), &[opacity]);
            self.start_logo.draw_abs(cx, icon_box);
        } else if matches!(hit, ShelfHit::More(_)) {
            // The apps that did not fit: a tile of the weight of an app icon
            // (opaque, the icons' corner radius, white count), not a wash of
            // the ink over the shelf glass, which vanished on it.
            self.chrome.radius = (icon_box.size.x * 0.22) as f32;
            self.chrome.bevel = 0.0;
            self.chrome.color = alpha(rgb(92, 95, 108), opacity);
            self.chrome.draw_abs(cx, icon_box);
            let count = label.split(' ').next().unwrap_or("");
            self.d.label(cx, icon_box, true, (icon_box.size.x * 0.36).max(9.0), alpha(rgb(255, 255, 255), opacity), HAlign::Center, &format!("+{count}"));
        } else if !crate::wayland_view::draw_foreign_icon(cx, app_id, icon_box, opacity) {
            self.app_icons
                .draw(cx, app_id, style, icon_box, opacity, ink);
        }
        if running && !mac {
            let (indicator, color) = win11_indicator(r, active, self.dark);
            self.d.rounded(cx, indicator, crate::shell::fade(color, opacity), 1.5);
        } else if running {
            self.chrome.radius = 2.0;
            self.chrome.bevel = 0.0;
            self.chrome.color = alpha(if self.dark { rgb(242, 242, 248) } else { rgb(32, 32, 38) }, opacity * 0.82);
            self.chrome.draw_abs(cx, mac_running_dot(r));
        }
        if hover {
            let label = if mac {
                makepad_app_registry::find(app_id).map_or(label, |entry| entry.label)
            } else { label };
            let width = (label.len() as f64 * 7.0 + 22.0).max(60.0);
            let tip = rect(
                r.pos.x + (r.size.x - width) * 0.5,
                r.pos.y - 35.0,
                width,
                25.0,
            );
            self.chrome.color = alpha(
                if style.supports_dark() && self.dark {
                    rgb(48, 48, 52)
                } else {
                    rgb(240, 240, 244)
                },
                opacity,
            );
            self.chrome.radius = 6.0;
            self.chrome.bevel = 0.0;
            self.chrome.draw_abs(cx, tip);
            self.d
                .label(cx, tip, false, 12.0, ink, HAlign::Center, label);
        }
        let cell = if mac { r } else {
            // Fill the vertical gap down to the edge, without extending the
            // first and last tiles across empty stretches of the taskbar.
            let gap = ((WIN11_PITCH - r.size.x) * 0.5).clamp(0.0, 2.0);
            rect(r.pos.x - gap, self.bounds.pos.y, r.size.x + gap * 2.0, self.bounds.size.y)
        };
        self.hits.push((cell, hit));
    }
}
pub fn app_icon(id: &str) -> Ico {
    match id {
        "browser" => Ico::Globe,
        "photos" | "image" | "camera" => Ico::Photo,
        "terminal" => Ico::Keyboard,
        "files" => Ico::Menu,
        "sheets" => Ico::Calendar,
        "task" => Ico::Pulse,
        "video" => Ico::Play,
        "pdf" => Ico::Check,
        "mixer" => Ico::Speaker,
        "amp" => Ico::Play,
        "code" => Ico::Prompt,
        "score" => Ico::Bell,
        "route" => Ico::Globe,
        "fab" => Ico::Refresh,
        _ => Ico::Monitor,
    }
}
/// All desktop shelves share a bottom edge. The dock shrinks its glass
/// with its icons, keeping the running lights and bottom margin fixed.
fn shelf_layout(screen: Rect, style: &StyleTween, mac: DockPlan, drop: f64) -> Rect {
    let dock_width = mac.slots() as f64 * mac.pitch + 2.0 * INSET + SPLITTER;
    let dock_height = dock_layout::dock_height(mac.icon_size());
    rect(
        screen.pos.x + style.value([8.0, (screen.size.x - dock_width) * 0.5, 0.0, 0.0]),
        screen.pos.y + style.value([0.0, screen.size.y - dock_height - MARGIN, screen.size.y - WIN11_HEIGHT, screen.size.y - CLASSIC_HEIGHT]) + drop,
        style.value([32.0, dock_width, screen.size.x, screen.size.x]),
        style.value([0.0, dock_height, WIN11_HEIGHT, CLASSIC_HEIGHT]),
    )
}

const CLASSIC_HEIGHT: f64 = DesktopStyle::Windows2000.shelf_height();
const WIN11_HEIGHT: f64 = DesktopStyle::Windows.shelf_height();
const WIN11_PITCH: f64 = 44.0;
const SHOW_DESKTOP_WIDTH: f64 = 6.0;

/// Right to left. App tray indices always refer to the unmodified host list.
/// Reserve room for Start and the app overflow even on a narrow display.
fn win11_tray_cells(data: &BarData, bar: Rect) -> impl Iterator<Item = (BarModule, Rect)> {
    let shows = |module| data.shows(module, DesktopStyle::Windows);
    let items: Vec<BarModule> = data.temps.is_some().then_some(BarModule::Temps).into_iter()
        .chain([BarModule::Jit])
        .chain((0..data.tray.len()).rev().map(BarModule::Tray))
        .chain([BarModule::Printers, BarModule::Bluetooth, BarModule::Gamepad, BarModule::DeskLink])
        .filter(|&module| shows(module))
        .collect();
    let count = items.len();
    let available = (bar.size.x - SHOW_DESKTOP_WIDTH - 2.0 * WIN11_PITCH - 12.0).max(0.0);
    let scale = (available / (86.0 + 84.0 + 28.0 * count as f64)).min(1.0);
    let mut x = bar.pos.x + bar.size.x - SHOW_DESKTOP_WIDTH;
    [(BarModule::Clock, 86.0), (BarModule::ControlCenter, 84.0)].into_iter()
        .chain(items.into_iter().map(|module| (module, 28.0)))
        .map(move |(module, w)| {
            let right = x;
            x -= w * scale;
            (module, rect(x.round(), bar.pos.y, right.round() - x.round(), bar.size.y))
        })
}

fn win11_tile(bar: Rect, tray_left: f64, plan: DockPlan, i: usize) -> Rect {
    let n = plan.slots() as f64;
    let pitch = plan.pitch.min((tray_left - 12.0).max(1.0) / n);
    let start = ((bar.size.x - pitch * n) * 0.5).min(tray_left - pitch * n - 6.0);
    let size = (pitch - 4.0).clamp(1.0, 40.0);
    rect(bar.pos.x + (start + (i as f64 + 0.5) * pitch - size * 0.5).round(),
        bar.pos.y + (bar.size.y - size) * 0.5, size, size)
}

fn win11_indicator(tile: Rect, active: bool, dark: bool) -> (Rect, Vec4f) {
    let (width, color) = match (active, dark) {
        (true, false) => (16.0, rgb(0,103,192)),
        (true, true) => (16.0, rgb(96,205,255)),
        (false, false) => (6.0, rgb(133,133,133)),
        (false, true) => (6.0, alpha(rgb(255,255,255), 0.45)),
    };
    (rect(tile.pos.x + (tile.size.x - width) * 0.5, tile.pos.y + tile.size.y - 5.0, width, 3.0), color)
}

/// The shelf item at `p`: the item drawn there, or, for a bottom shelf, the
/// item whose column is nearest anywhere from the bar's top down to the
/// screen's last row (a pointer pushed against the bottom edge hits the icon
/// above it; gaps between icons go to the nearest one).
fn shelf_hit(hits: &[(Rect, ShelfHit)], bottom_reach: Option<(Rect, f64)>, p: Vec2d) -> Option<ShelfHit> {
    if let Some((_, h)) = hits.iter().find(|(r, _)| r.contains(p)) {
        return Some(h.clone());
    }
    let (bar, bottom) = bottom_reach?;
    if !in_bottom_reach(bar, bottom, p) {
        return None;
    }
    let distance = |r: &Rect| if p.x < r.pos.x { r.pos.x - p.x } else if p.x > r.pos.x + r.size.x { p.x - r.pos.x - r.size.x } else { 0.0 };
    hits.iter()
        .filter(|(r, _)| r.pos.y + r.size.y > bar.pos.y)
        .min_by(|(a, _), (b, _)| distance(a).total_cmp(&distance(b)))
        .map(|(_, h)| h.clone())
}
/// From the bar's top to the screen's bottom edge, across the bar's width.
fn in_bottom_reach(bar: Rect, bottom: f64, p: Vec2d) -> bool {
    bar.size.y > 0.0 && p.x >= bar.pos.x && p.x < bar.pos.x + bar.size.x && p.y >= bar.pos.y && p.y <= bottom
}
fn mac_dock_radius(size: f64) -> f32 {
    // The 64 pt SVG's corner centre is 3 pt of inset plus a 13 pt radius.
    (dock_layout::icon_padding(size) + size * (3.0 + 13.0) / 64.0) as f32
}

/// Grow upwards about the resting icon's bottom centre.
fn mac_icon_box(cell: Rect, hover: f64) -> Rect {
    let resting = cell.size.x * dock_layout::ICON_SHARE;
    let growth = (cell.size.x - resting) * hover;
    let size = resting + growth;
    rect(cell.pos.x + (cell.size.x - size) * 0.5, cell.pos.y + dock_layout::icon_padding(resting) - growth, size, size)
}

fn mac_running_dot(cell: Rect) -> Rect {
    rect(cell.pos.x + cell.size.x * 0.5 - 2.0, cell.pos.y + cell.size.y - 7.0, 4.0, 4.0)
}

/// The same windows drive the running dots, activation and the context
/// menu. Include minimized windows and other spaces on all live displays.
pub(crate) fn dock_windows(state: &WmState) -> Vec<(ClientId, &crate::clients::ClientSlot)> {
    let mut windows: Vec<_> = state.screens.screens[..state.screens.live_count()].iter()
        .flat_map(|screen| &screen.layout.desktop.windows)
        .filter_map(|window| {
            let client = window.client;
            let slot = state.clients.get(&client)?;
            (Some(client) != state.dropdown_client && !slot.warm && !slot.pane && !slot.service
                && !slot.is_preview && slot.closing.is_none() && slot.is_dock_instance())
                .then_some((client, slot))
        }).collect();
    // Launch order stays put when a window is raised.
    windows.sort_unstable_by_key(|(id, _)| *id);
    windows
}

fn mac_apps<'a>(state: &'a WmState, windows: &[(ClientId, &'a crate::clients::ClientSlot)]) -> Vec<&'a str> {
    state.style.dock.partition(windows.iter().map(|(_, slot)| slot.app.as_str()))
}

fn app_item(app: &str, title: &str) -> crate::shell::menu::MenuItem {
    crate::shell::menu::MenuItem {
        id: format!("apps.{app}"),
        label: title.to_string(),
        icon: Some(app_icon(app)),
        kind: crate::shell::menu::MenuKind::App,
        checked: false,
        divider: false,
        disabled: false,
        description: String::new(),
        aliases: vec![app.to_string()],
    }
}

pub(crate) fn dock_items(state: &WmState) -> Vec<crate::shell::menu::MenuItem> {
    if state.style.target == DesktopStyle::Macos {
        let windows = dock_windows(state);
        let titles: HashMap<_, _> = windows.iter().map(|(_, s)| (s.app.as_str(), s.display_title())).collect();
        return mac_apps(state, &windows).into_iter().map(|id| {
            let title = makepad_app_registry::find(id).map(|a| a.label)
                .or_else(|| titles.get(id).copied()).unwrap_or(id);
            app_item(id, title)
        }).collect();
    }
    windows_items(state, &dock_windows(state))
}

fn classic_quick_launch_for(mut allows: impl FnMut(&str) -> bool) -> Vec<Option<&'static str>> {
    let mut out = vec![None];
    for id in ["browser", "dso", "files", "terminal"] {
        if allows(id) {
            out.push(Some(id));
        }
    }
    out
}

fn classic_quick_launch(launchable: &crate::apps::Launchable) -> Vec<Option<&'static str>> {
    classic_quick_launch_for(|id| crate::clients::find_app(id).is_some_and(|app| launchable.allows(&app)))
}

fn windows_items(state: &WmState, windows: &[(ClientId, &crate::clients::ClientSlot)]) -> Vec<crate::shell::menu::MenuItem> {
    // The dock's pinned apps are the taskbar's shortcuts, in launcher order.
    // The full catalog lives in Start.
    let pinned = &state.style.dock.dock_pinned;
    let mut apps: Vec<_> = crate::shell::launcher::apps(&state.launchable)
        .into_iter().filter(|app| !app.disabled
            && app.id.strip_prefix("apps.").is_some_and(|id| pinned.iter().any(|pin| pin == id))).collect();
    let mut seen: std::collections::HashSet<_> = apps.iter()
        .map(|item| item.id.trim_start_matches("apps.")).collect();
    let mut extra = Vec::new();
    for (_, slot) in windows {
        if seen.insert(slot.app.as_str()) {
            extra.push(app_item(&slot.app, slot.display_title()));
        }
    }
    apps.extend(extra);
    apps
}

fn mac_dock_plan(screen: Rect, state: &WmState) -> DockPlan {
    let apps = mac_apps(state, &dock_windows(state));
    DockPlan::mac(screen.size.x, apps.len(), state.style.dock.dock_icon_size)
}

fn mac_slots(bar: Rect, plan: DockPlan, pins: usize) -> DockSlots {
    let pitch = ((bar.size.x - 2.0 * INSET - SPLITTER) / plan.slots() as f64).clamp(0.0, plan.pitch);
    let pinned = pins.min(plan.shown);
    DockSlots {
        top: bar.pos.y,
        divider: bar.pos.x + INSET + (1 + pinned) as f64 * pitch + SPLITTER * 0.5,
        pitch,
        pinned,
    }
}

fn mac_dock_cell(bar: Rect, slots: DockSlots, slot: usize) -> Rect {
    let extra = if slot > slots.pinned { SPLITTER } else { 0.0 };
    rect(bar.pos.x + INSET + slot as f64 * slots.pitch + extra, bar.pos.y, slots.pitch, bar.size.y)
}

fn splitter_rect(bar: Rect, slots: DockSlots) -> Rect {
    rect(slots.divider - SPLITTER * 0.5, bar.pos.y, SPLITTER, bar.size.y)
}

/// The rect the dock lays out in: the main screen's on a multi-screen
/// desktop (where the desk reserves its height), else `full`, the whole
/// window as before. The shelf's drawing, hits and magnification,
/// and the compositor's blur footprint all use this rect.
fn dock_screen(state: &WmState, full: Rect) -> Rect {
    match state.screens.main_rect() {
        Some(r) if !state.style.target.mobile() => rect(r.x, r.y, r.w, r.h),
        _ => full,
    }
}
/// Whether the shelf (the macOS dock, the Windows and Windows 2000
/// taskbars) is drawn,
/// takes hits and is sampled by the compositor: a desktop (not mobile)
/// style, unless the main screen, where it sits, shows a fullscreen
/// window, whose own bottom edge it would otherwise cover. It comes back
/// when the fullscreen ends; a maximized window keeps it.
pub fn dock_visible(style: DesktopStyle, main_fullscreen: bool) -> bool {
    !style.mobile() && !main_fullscreen
}
/// `dock_visible` for the WM's current style and screens.
pub fn dock_shown(state: &WmState) -> bool {
    dock_visible(state.style.target, state.screens.main_fullscreen())
        && (!state.dock_autohides() || state.dock_autohide.drawn())
}
/// How far the auto-hiding dock is slid down off its resting place (px).
fn dock_drop(state: &WmState) -> f64 {
    if state.dock_autohides() { (1.0 - state.dock_autohide.out_fraction()) * DOCK_SLIDE_TRAVEL } else { 0.0 }
}
/// The dock's resting place at its full height plus its margin below the
/// screen edge: sliding this far hides all of it.
pub(crate) const DOCK_SLIDE_TRAVEL: f64 = 96.0;
pub fn dock_bounds(state: &WmState, size: Vec2d) -> Rect {
    let screen = dock_screen(state, rect(0.0,0.0,size.x,size.y));
    shelf_layout(screen, &state.style, mac_dock_plan(screen, state), dock_drop(state))
}
impl DesktopShelf {
    /// Hit testing uses the last rendered footprint, even during a slide.
    /// A hidden dock only needs the screen edge to start its reveal.
    pub fn dock_zone(&self, state: &WmState) -> crate::dock_autohide::Zone {
        let screen = dock_screen(state, self.screen);
        crate::dock_autohide::Zone {
            left: screen.pos.x,
            right: screen.pos.x + screen.size.x,
            bottom: screen.pos.y + screen.size.y,
            dock_left: self.bounds.pos.x,
            dock_right: self.bounds.pos.x + self.bounds.size.x,
            dock_top: self.bounds.pos.y - dock_drop(state),
        }
    }
}
pub fn dock_icon_bounds(state: &WmState, size: Vec2d, app: &str) -> Rect {
    let apps = mac_apps(state, &dock_windows(state));
    let screen = dock_screen(state, rect(0.0,0.0,size.x,size.y));
    let plan = DockPlan::mac(screen.size.x, apps.len(), state.style.dock.dock_icon_size);
    let dock = shelf_layout(screen, &state.style, plan, dock_drop(state));
    let slots = mac_slots(dock, plan, state.style.dock.dock_pinned.len());
    let slot = apps.iter().position(|id| *id == app).map(|i| plan.slot_of_app(i)).unwrap_or(0);
    mac_icon_box(mac_dock_cell(dock, slots, slot), 0.0)
}

impl Widget for DesktopShelf {
    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        cx.begin_turtle(walk, self.layout);
        let screen = cx.turtle().rect();
        self.hits.clear();
        self.slots = None;
        self.bounds = Rect::default();
        self.bottom_reach = None;
        self.screen = screen;
        self.start_visible = false;
        if let Some(state) = scope.data.get_mut::<WmState>() {
            let pending: std::collections::HashSet<String> = state.clients.values()
                .filter(|s| s.starting && !s.warm && !s.pane && !s.service && s.closing.is_none() && s.is_dock_instance())
                .map(|s| s.app.clone()).chain(crate::wayland_host::starting_apps()).collect();
            self.starting.retain(|app, _| pending.contains(app));
            let now = crate::host::now();
            for app in pending { self.starting.entry(app).or_insert(now); }
            self.bounce = !state.accessibility.reduce_motion && dock_shown(state) && !self.starting.is_empty();
            let t = &state.style;
            let style = t.target;
            let dark = style.supports_dark() && t.dark;
            if self.dark != dark {
                self.dark = dark;
                let tint = if dark {
                    rgb(24, 24, 28)
                } else {
                    rgb(221, 221, 237)
                };
                let tint_alpha = if dark { 0.32 } else { 0.20 };
                script_apply_eval!(cx,self.glass,{draw_bg +: {tint_color: #(tint) fallback_color: #(tint) tint_alpha: #(tint_alpha)}});
            }
            let opacity = (1.0 - t.weights[0]) as f32;
            if opacity > 0.001 && dock_shown(state) {
                let dock_area = dock_screen(state, screen);
                let windows = dock_windows(state);
                let mut apps = mac_apps(state, &windows);
                let running: HashMap<_, _> = windows.iter().map(|(_, s)| (s.app.as_str(), s.display_title())).collect();
                let mut pins = t.dock.dock_pinned.len();
                let mut ghost = None;
                if let Some(DockGrab::Icon { app, target: Some(target), pinned, .. }) = &self.grab {
                    if let Some(from) = apps.iter().position(|id| *id == app.as_str()) {
                        ghost = Some(from);
                        if let DockDrop::Insert(index) = *target {
                            let id = apps.remove(from);
                            apps.insert(index, id);
                            ghost = Some(index);
                            pins += usize::from(!pinned);
                        }
                    }
                }
                let mac_plan = DockPlan::mac(dock_area.size.x, apps.len(), t.dock.dock_icon_size);
                let r = shelf_layout(dock_area, t, mac_plan, dock_drop(state));
                let slots = mac_slots(r, mac_plan, pins);
                let radius = mac_dock_radius(mac_plan.icon_size());
                if style == DesktopStyle::Macos { self.slots = Some(slots); }
                self.bounds = r;
                if style != DesktopStyle::Windows {
                    self.bottom_reach = Some((r, dock_area.pos.y + dock_area.size.y));
                }
                // Window-backed Gaussian blur, sampled from the live desktop.
                if t.weights[1] > 0.01 {
                    if let Some(mut glass) = self.glass.borrow_mut::<gauss_view::GaussRoundedView>()
                    {
                        // Glass uses half the visible corner radius.
                        glass.draw_bg.draw_vars.set_dyn_instance(cx, id!(corner_radius), &[radius * 0.5]);
                        glass.draw_surface_with_backdrop(
                            cx,
                            r,
                            state.dock_backdrop.clone(),
                            t.weights[1] as f32,
                        );
                    }
                }
                let acrylic = t.weights[2] as f32;
                if acrylic > 0.001 {
                    let tint = if dark { rgb(32,32,32) } else { rgb(243,243,243) };
                    if let (false, Some(snapshot), Some(mut glass)) = (state.accessibility.reduce_transparency,
                        state.dock_backdrop.clone(), self.acrylic.borrow_mut::<gauss_view::GaussRoundedView>())
                    {
                        glass.draw_bg.draw_vars.set_dyn_instance(cx, id!(tint_color), &[tint.x, tint.y, tint.z, 1.0]);
                        glass.draw_surface_with_backdrop(cx, r, Some(snapshot), acrylic);
                    } else {
                        self.d.solid(cx, r, alpha(tint, acrylic));
                    }
                }
                // Glass redirects drawing through its backdrop pass; keep its
                // foreground in a separate list. Opaque shelves stay in the
                // scene's recording so closing a child cannot detach them.
                let glass_foreground = t.weights[1] > 0.001 || acrylic > 0.001;
                if glass_foreground {
                    if self.overlay.is_none() {
                        self.overlay = Some(DrawList2d::new(cx));
                    }
                    self.overlay.as_mut().unwrap().begin_always(cx);
                }
                self.chrome.new_draw_call(cx);
                self.chrome.pressed = 0.0;
                self.chrome.selected = 0.0;
                let color = if style == DesktopStyle::Windows2000 {
                    rgb(212, 208, 200)
                } else if dark {
                    rgb(32, 32, 32)
                } else {
                    rgb(234, 238, 245)
                };
                self.chrome.color = alpha(color, opacity * (1.0 - t.weights[1] as f32));
                self.chrome.radius = radius * t.weights[1] as f32;
                self.chrome.bevel = 0.0;
                if style == DesktopStyle::Windows2000 {
                    // The square taskbar must cover even the last pixel row.
                    self.d.solid(cx, r, self.chrome.color);
                } else if style != DesktopStyle::Windows && self.chrome.color.w > 0.0 {
                    self.chrome.draw_abs(cx, r);
                }
                for style in [
                    DesktopStyle::Macos,
                    DesktopStyle::Windows,
                    DesktopStyle::Windows2000,
                ] {
                    let opacity = t.weights[style as usize] as f32;
                    if opacity < 0.001 {
                        continue;
                    }
                    let hit_start = self.hits.len();
                    let (y, w, h) = (r.pos.y, r.size.x, r.size.y);
                    let tray_left = if style == DesktopStyle::Windows && style == t.target {
                        self.win11_tray(cx, r, opacity)
                    } else if style == DesktopStyle::Windows2000 && style == t.target {
                        self.bar_data.draw_taskbar_tray(cx, &mut self.d, r, style, dark, self.hover.as_ref(), &mut self.hits)
                    } else { w - 24.0 };
                    let mut tray_left = tray_left;
                    if self.bar_data.mic_live && style != DesktopStyle::Macos {
                        tray_left -= MIC_DOT_SLOT;
                        mic_dot(cx, &mut self.d, rect(r.pos.x + tray_left, r.pos.y, MIC_DOT_SLOT, r.size.y));
                    }
                    if style == DesktopStyle::Windows2000 {
                        self.classic_taskbar(cx, state, r, tray_left, opacity);
                    } else {
                        let mac = style == DesktopStyle::Macos;
                        let shortcuts = if mac { Vec::new() } else { windows_items(state, &windows) };
                        let active = state.layout().focused_client()
                            .filter(|c| !state.layout().desktop.minimized(*c))
                            .and_then(|c| state.clients.get(&c)).map(|slot| slot.app.as_str());
                        let plan = if mac {
                            mac_plan
                        } else {
                            dock_layout::plan((tray_left - 12.0).max(1.0), shortcuts.len(), WIN11_PITCH)
                        };
                        let slot = |i: usize| {
                            if mac {
                                mac_dock_cell(r, slots, i)
                            } else {
                                win11_tile(r, tray_left, plan, i)
                            }
                        };
                        let start_open = !mac && cx.widget_tree().find_flood(self.uid, ids!(shell_menu))
                            .borrow::<crate::shell::menu::ShellMenu>()
                            .is_some_and(|m| m.win11_start_open());
                        // The modal menu now receives pointer moves, including
                        // the one that leaves the Start tile.
                        if start_open { self.hover = None; }
                        self.button(
                            cx,
                            slot(0),
                            ShelfHit::Launcher,
                            start_open,
                            if mac { "Applications" } else { "Start" },
                            false,
                            style,
                            opacity,
                        );
                        let dt = if self.reflow_time == 0.0 { 1.0 / 60.0 } else { now - self.reflow_time };
                        let reflow = 1.0 - (-dt * 22.0).exp();
                        let mut moving = false;
                        if mac {
                            let line = rect((slots.divider - 0.5).round(), (y + h * 0.16).round(), 1.0, (h * 0.68).round());
                            let color = if dark { alpha(rgb(255,255,255), 0.28) } else { alpha(rgb(0,0,0), 0.18) };
                            self.d.solid(cx, line, crate::shell::fade(color, opacity));
                            self.hits.push((splitter_rect(r, slots), ShelfHit::Splitter));
                        }
                        for i in 0..plan.shown {
                            let (id, label) = if mac {
                                let id = apps[i];
                                (id, running.get(id).copied().unwrap_or(id))
                            } else {
                                let app = &shortcuts[i];
                                (app.id.trim_start_matches("apps."), app.label.as_str())
                            };
                            let mut cell = slot(i + 1);
                            if mac && ghost == Some(i) {
                                let icon = mac_icon_box(cell, 0.0);
                                self.chrome.radius = (icon.size.x * 0.23) as f32;
                                self.chrome.color = alpha(rgb(255,255,255), 0.20 * opacity);
                                self.chrome.draw_abs(cx, icon);
                                continue;
                            }
                            if mac && ghost.is_some() && !state.accessibility.reduce_motion {
                                if let Some(x) = self.positions.get_mut(id) {
                                    *x += (cell.pos.x - *x) * reflow;
                                    if (*x - cell.pos.x).abs() > 0.1 {
                                        moving = true;
                                        cell.pos.x = *x;
                                    }
                                }
                            }
                            self.button(cx, cell, ShelfHit::App(id.into()), !mac && Some(id) == active, label,
                                running.contains_key(id), style, opacity);
                        }
                        if plan.overflow > 0 {
                            self.button(
                                cx,
                                slot(plan.shown + 1),
                                ShelfHit::More(plan.shown),
                                false,
                                &format!("{} more", plan.overflow),
                                false,
                                style,
                                opacity,
                            );
                        }
                        if mac && ghost.is_some() {
                            self.reflow_time = if moving { now } else { 0.0 };
                            if moving { self.reflow_frame = cx.new_next_frame(); }
                            self.draw_carried(cx, plan.icon_size());
                        }
                    }
                    if style != t.target {
                        self.hits.truncate(hit_start);
                    }
                }
                if glass_foreground { self.overlay.as_mut().unwrap().end(cx); }
            }
        }
        cx.end_turtle_with_area(&mut self.area);
        if self.start_visible { self.start_frame = cx.new_next_frame(); }
        DrawStep::done()
    }
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        // A dated icon (the Calendar) turns its page at local midnight.
        if self.app_icons.rolled_over(event) { self.redraw(cx); }
        if self.start_frame.is_event(event).is_some() && self.start_visible { self.redraw(cx); }
        if self.reflow_frame.is_event(event).is_some() && self.grab.is_some() { self.redraw(cx); }
        if let Some(ne) = self.hover_frame.is_event(event) {
            if let Some(hit) = &self.hover {
                if !self.hover_mix.iter().any(|(h, _)| h == hit) {
                    self.hover_mix.push((hit.clone(), 0.0));
                }
            }
            let dt = if self.hover_time == 0.0 {
                1.0 / 60.0
            } else {
                (ne.time - self.hover_time).min(0.05)
            };
            self.hover_time = ne.time;
            let mut active = false;
            for (hit, value) in &mut self.hover_mix {
                let target = if Some(&*hit) == self.hover.as_ref() {
                    1.0
                } else {
                    0.0
                };
                *value += (target - *value) * (1.0 - (-dt * 20.0).exp());
                active |= (target - *value).abs() > 0.001;
            }
            self.hover_mix
                .retain(|(hit, value)| *value > 0.001 || Some(hit) == self.hover.as_ref());
            if active {
                self.hover_frame = cx.new_next_frame();
            }
            self.redraw(cx);
        }
    }
}

/// The person's accessibility choices for the phone's glass and motion,
/// read from `~/.makepad/wm/accessibility.splash` — a settings file, never
/// an environment variable — in the same shape as `apps.splash`:
/// `reduce_transparency: true` / `reduce_motion: true`, one per line.
/// Reduce Transparency draws every glass surface opaque with a hairline;
/// Reduce Motion makes presses and presents instant.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Accessibility {
    pub reduce_transparency: bool,
    pub reduce_motion: bool,
}

impl Accessibility {
    pub fn load(path: &std::path::Path) -> Self {
        std::fs::read_to_string(path).map(|text| Self::parse(&text)).unwrap_or_default()
    }

    pub fn parse(text: &str) -> Self {
        let mut out = Accessibility::default();
        for raw in text.lines() {
            let line = raw.split("//").next().unwrap_or("").trim().trim_matches(|c| c == '{' || c == '}' || c == ',').trim();
            let Some((key, value)) = line.split_once(':') else { continue };
            let on = matches!(value.trim().trim_matches(',').trim().to_lowercase().as_str(), "true" | "on" | "1" | "yes");
            match key.trim().to_lowercase().as_str() {
                "reduce_transparency" => out.reduce_transparency = on,
                "reduce_motion" => out.reduce_motion = on,
                _ => {}
            }
        }
        out
    }
}

#[cfg(test)]
mod accessibility_tests {
    use super::Accessibility;

    #[test]
    fn the_settings_file_reads_like_the_other_wm_files_and_defaults_off() {
        let text = "// glass and motion\n{\n  reduce_transparency: true,\n  Reduce_Motion: on\n  nonsense\n}\n";
        assert_eq!(Accessibility::parse(text), Accessibility { reduce_transparency: true, reduce_motion: true });
        assert_eq!(Accessibility::parse("reduce_motion: false"), Accessibility::default());
        assert_eq!(Accessibility::load(std::path::Path::new("/nonexistent/accessibility.splash")), Accessibility::default());
    }
}
