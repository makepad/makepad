//! The Windows 2000 Start menu and its cascading submenus.
use super::*;
use super::super::{rgb, ui::HAlign};

pub(super) const ROW: f64 = 32.0;
const SUB_ROW: f64 = 22.0;
const FRAME: f64 = 2.0;
const BANNER: f64 = 22.0;
const DIVIDER: f64 = 6.0; // Two etched lines with two pixels of air on each side.

#[derive(Default)]
pub(super) struct ClassicMenus {
    ancestors: Vec<MenuModel>,
    panels: Vec<Panel>,
    branding: Option<DrawList2d>,
    hover: Option<(Timer, usize, usize)>,
    pressed: bool,
    highlight: bool,
}

impl ClassicMenus {
    fn row_at(&self, p: Vec2d) -> Option<(usize, usize)> {
        // An overlapping child owns its border as well as its rows.
        let depth = self.panels.iter().rposition(|panel| contains(panel.card, p))?;
        let panel = &self.panels[depth];
        let offset = panel.rows.iter().position(|r| contains(*r, p))?;
        Some((depth, panel.first + offset))
    }

    fn cancel_hover(&mut self, cx: &mut Cx) {
        if let Some((timer, ..)) = self.hover.take() {
            cx.stop_timer(timer);
        }
    }
}

#[derive(Default)]
struct Panel {
    card: Rect,
    first: usize,
    rows: Vec<Rect>,
}

fn has_divider(row: &MenuRow) -> bool {
    row.divider || row.target == "start.power"
}

fn work_area(screen: Rect) -> Rect {
    rect(screen.pos.x, screen.pos.y, screen.size.x, (screen.size.y - DesktopStyle::Windows2000.shelf_height()).max(0.0))
}

impl Panel {
    /// Keep the exact painted rectangles for pointer routing, including the
    /// dead space above a divided row. Only lay out the visible page.
    fn layout(&mut self, area: Rect, model: &MenuModel, anchor: Option<Rect>) {
        let start = anchor.is_none() && model.path == "start";
        let row_h = if start { ROW } else { SUB_ROW };
        let banner = if start { BANNER } else { 0.0 };
        let width = area.size.x.min(if start { 196.0 } else { 236.0 });
        let mut y = FRAME;
        self.first = model.scroll;
        self.rows.clear();
        for row in model.rows.iter().skip(self.first) {
            let gap = if !self.rows.is_empty() && has_divider(row) { DIVIDER } else { 0.0 };
            if y + gap + row_h + FRAME > area.size.y { break; }
            y += gap;
            self.rows.push(rect(FRAME + banner, y, width - banner - 2.0 * FRAME, row_h));
            y += row_h;
        }
        let height = (y.max(FRAME + row_h) + FRAME).min(area.size.y);
        let right = area.pos.x + area.size.x - width;
        let bottom = area.pos.y + area.size.y - height;
        let (x, y) = if let Some(parent) = anchor {
            let beside = parent.pos.x + parent.size.x + FRAME - 1.0;
            let left = parent.pos.x - FRAME - width + 1.0;
            let x = if beside > right && left >= area.pos.x { left } else { beside.min(right) };
            (x, (parent.pos.y - FRAME).clamp(area.pos.y, bottom))
        } else {
            (area.pos.x, bottom)
        };
        self.card = rect(x, y, width, height);
        for row in &mut self.rows {
            row.pos += self.card.pos;
        }
    }
}

fn draw_banner(cx: &mut Cx2d, d: &mut ShellDraw, list: &mut DrawList2d, strip: Rect) {
    // The full-width border fills the strip with one vertical gradient.
    let blue = rgb(10, 36, 106);
    d.bordered(cx, strip, blue, rgb(16, 132, 208), blue, 90.0, BANNER);
    let px = 18.0;
    let windows = d.measure(cx, true, px, "Windows");
    let year = d.measure(cx, false, px, "2000");
    if windows + year + 12.0 > strip.size.y { return; }
    // Turn the two font runs together, with the origin at the foot of the strip.
    let transform = Mat4f { v: [
        0.0, -1.0, 0.0, 0.0,
        1.0,  0.0, 0.0, 0.0,
        0.0,  0.0, 1.0, 0.0,
        strip.pos.x as f32, (strip.pos.y + strip.size.y - 5.0) as f32, 0.0, 1.0,
    ] };
    list.begin_always(cx);
    list.set_view_transform_self_only(cx, &transform);
    let white = rgb(255, 255, 255);
    d.label(cx, rect(0.0, 0.0, windows, BANNER), true, px, white, HAlign::Left, "Windows");
    d.label(cx, rect(windows + 3.0, 0.0, year, BANNER), false, px, white, HAlign::Left, "2000");
    list.end(cx);
}

impl ShellMenu {
    pub(crate) fn classic_start_open(&self) -> bool {
        self.desktop_style == DesktopStyle::Windows2000 && self.model.open
            && self.classic.ancestors.first().unwrap_or(&self.model).path == "start"
    }

    /// The same model stack owns keyboard and mouse routing.
    pub(super) fn draw_classic_menus(&mut self, cx: &mut Cx2d, screen: Rect) {
        let area = work_area(screen);
        let skin = self.tokens.menu;
        let mut anchor = None;
        let start = self.classic_start_open();
        self.classic.panels.resize_with(self.classic.ancestors.len() + 1, Panel::default);
        for (depth, panel) in self.classic.panels.iter_mut().enumerate() {
            let model = self.classic.ancestors.get(depth).unwrap_or(&self.model);
            panel.layout(area, model, anchor);
            self.d.card(cx, panel.card, &skin.surface);
            let root = start && depth == 0;
            if root {
                let list = self.classic.branding.get_or_insert_with(|| DrawList2d::new(cx));
                let strip = rect(panel.card.pos.x + FRAME, panel.card.pos.y + FRAME, BANNER, panel.card.size.y - 2.0 * FRAME);
                draw_banner(cx, &mut self.d, list, strip);
            }
            if model.rows.is_empty() {
                let left = FRAME + if root { BANNER } else { 0.0 };
                let r = rect(panel.card.pos.x + left, panel.card.pos.y, panel.card.size.x - left - FRAME, panel.card.size.y);
                self.d.label(cx, r, false, 12.0, rgb(128, 128, 128), HAlign::Center, "(Empty)");
            }
            let size = if root { 24.0 } else { 16.0 };
            for (offset, &r) in panel.rows.iter().enumerate() {
                let index = panel.first + offset;
                let row = &model.rows[index];
                if offset > 0 && has_divider(row) {
                    let y = r.pos.y - DIVIDER * 0.5;
                    self.d.solid(cx, rect(r.pos.x + 2.0, y - 1.0, r.size.x - 4.0, 1.0), rgb(128, 128, 128));
                    self.d.solid(cx, rect(r.pos.x + 2.0, y, r.size.x - 4.0, 1.0), rgb(255, 255, 255));
                }
                let selected = model.sel == index && !row.disabled
                    && (depth < self.classic.ancestors.len() || self.classic.highlight);
                let ink = if row.disabled {
                    rgb(128, 128, 128)
                } else if selected {
                    self.d.solid(cx, r, skin.selected_bg());
                    skin.selected_text
                } else {
                    skin.surface.text
                };
                let slot = rect(r.pos.x + 4.0, r.pos.y + (r.size.y - size) * 0.5, size, size);
                let app = match row.target.as_str() {
                    "start.programs" => Some("applications"),
                    "start.documents" => Some("files"),
                    "start.settings" => Some("settings"),
                    "start.run" => Some("terminal"),
                    target if row.kind == MenuKind::App => Some(target.strip_prefix("apps.").unwrap_or("app")),
                    _ => None,
                };
                if let Some(name) = app {
                    self.app_icons.draw(cx, name, DesktopStyle::Windows2000, slot, 1.0, ink);
                } else if let Some(icon) = row.icon {
                    self.d.icon_centered(cx, icon, slot, size, ink);
                }
                let label = rect(r.pos.x + size + 10.0, r.pos.y, r.size.x - size - 28.0, r.size.y);
                self.d.label_elided(cx, label, false, 12.0, ink, HAlign::Left, &row.label);
                if row.has_children {
                    let x = r.pos.x + r.size.x - 12.0;
                    let y = r.pos.y + r.size.y * 0.5;
                    for i in 0..4 {
                        let h = 7.0 - 2.0 * i as f64;
                        self.d.solid(cx, rect(x + i as f64, y - (h * 0.5).floor(), 1.0, h), ink);
                    }
                }
            }
            anchor = panel.rows.get(model.sel.saturating_sub(panel.first)).copied();
            self.card = panel.card;
        }
        if let Some(active) = self.classic.panels.last() {
            self.row_rects.clone_from(&active.rows);
        }
    }

    fn classic_restore_parent(&mut self, depth: usize) {
        if depth < self.classic.ancestors.len() {
            self.model = self.classic.ancestors.remove(depth);
            self.classic.ancestors.truncate(depth);
        }
        self.classic.panels.truncate(depth + 1);
    }

    fn classic_choose(&mut self, cx: &mut Cx, depth: usize, index: usize, descend: bool) {
        if self.classic.ancestors.get(depth).is_some_and(|parent| parent.sel == index) {
            return; // Keep the existing attached submenu while crossing to it.
        }
        self.classic_restore_parent(depth);
        self.model.sel = index;
        self.classic.highlight = true;
        if descend && self.model.rows.get(index).is_some_and(|r| r.has_children && !r.disabled) {
            self.classic_activate(cx);
        }
    }

    fn classic_activate(&mut self, cx: &mut Cx) {
        let Some(row) = self.model.rows.get(self.model.sel) else { return };
        if row.disabled { return; }
        if row.has_children {
            let parent = self.model.clone();
            self.model.activate();
            self.classic.ancestors.push(parent);
            self.classic.highlight = false;
        } else if let Some(target) = self.model.activate() {
            self.close(cx);
            cx.widget_action(self.uid, ShellMenuAction::Activate(target));
        }
    }

    fn classic_cancel(&mut self, cx: &mut Cx) {
        self.close(cx);
        cx.widget_action(self.uid, ShellMenuAction::Cancel);
    }

    pub(super) fn classic_pointer(&mut self, cx: &mut Cx, event: &Event) -> bool {
        match event {
            Event::Timer(t) => {
                let Some((timer, depth, index)) = self.classic.hover else { return false };
                if timer.is_timer(t).is_none() { return false; }
                self.classic.hover = None;
                self.classic_choose(cx, depth, index, true);
            }
            Event::MouseMove(e) => {
                if !self.gate.moved(e.abs) { return true; }
                let hit = self.classic.row_at(e.abs);
                if self.classic.hover.is_some_and(|(_, d, i)| hit == Some((d, i))) { return true; }
                self.classic.cancel_hover(cx);
                let Some((depth, index)) = hit else { return true };
                if self.classic.pressed {
                    self.classic_choose(cx, depth, index, true);
                } else {
                    // A diagonal trip to the child crosses other parent rows:
                    // give the pointer time to get there before replacing it.
                    if let Some(parent) = self.classic.ancestors.get(depth) {
                        if parent.sel == index { return true; }
                    } else {
                        self.classic_choose(cx, depth, index, false);
                        if !self.model.rows.get(index).is_some_and(|r| r.has_children && !r.disabled) {
                            self.area.redraw(cx);
                            return true;
                        }
                    }
                    self.classic.hover = Some((cx.start_timeout(0.225), depth, index));
                }
            }
            Event::MouseDown(e) => {
                self.classic.cancel_hover(cx);
                if e.button.contains(MouseButton::PRIMARY) {
                    self.classic.pressed = true;
                    if let Some((depth, index)) = self.classic.row_at(e.abs) {
                        self.classic_choose(cx, depth, index, true);
                    } else if !self.classic.panels.iter().any(|panel| contains(panel.card, e.abs)) {
                        self.classic_cancel(cx);
                    }
                } else {
                    self.classic_cancel(cx);
                }
            }
            Event::MouseUp(e) => {
                if self.classic.pressed && e.button.contains(MouseButton::PRIMARY) {
                    self.classic.pressed = false;
                    if let Some((depth, index)) = self.classic.row_at(e.abs) {
                        self.classic_choose(cx, depth, index, true);
                        if self.classic.ancestors.len() == depth { self.classic_activate(cx); }
                    }
                }
            }
            Event::Scroll(e) => {
                self.classic.cancel_hover(cx);
                if let Some(depth) = self.classic.panels.iter().rposition(|p| contains(p.card, e.abs)) {
                    self.classic_restore_parent(depth);
                    let panel = &self.classic.panels[depth];
                    if e.scroll.y > 0.5 && self.model.scroll + panel.rows.len() < self.model.rows.len() {
                        self.model.scroll += 1;
                    } else if e.scroll.y < -0.5 {
                        self.model.scroll = self.model.scroll.saturating_sub(1);
                    }
                }
            }
            _ => return false,
        }
        self.area.redraw(cx);
        true
    }

    pub(super) fn classic_key(&mut self, cx: &mut Cx, e: &KeyEvent) -> bool {
        self.classic.cancel_hover(cx);
        match e.key_code {
            KeyCode::Escape => self.classic_cancel(cx),
            KeyCode::ArrowLeft | KeyCode::Backspace if self.model.filter.is_empty() => {
                if let Some(parent) = self.classic.ancestors.pop() { self.model = parent; }
                else { self.classic_cancel(cx); }
            }
            KeyCode::Backspace => {
                self.model.filter.pop(); self.model.rebuild(); self.model.scroll = 0;
            }
            KeyCode::ArrowUp => self.model.move_sel(-1),
            KeyCode::ArrowDown => self.model.move_sel(1),
            KeyCode::ReturnKey | KeyCode::NumpadEnter => self.classic_activate(cx),
            KeyCode::ArrowRight => {
                if self.model.rows.get(self.model.sel).is_some_and(|r| r.has_children) {
                    self.classic_activate(cx);
                }
            }
            key => {
                if e.modifiers.control || e.modifiers.logo || e.modifiers.alt { return true; }
                if let Some(ch) = key.to_char(e.modifiers.shift).filter(|c| !c.is_control()) {
                    self.model.filter.push(ch);
                    self.model.sel = 0; self.model.scroll = 0; self.model.rebuild();
                }
            }
        }
        if !self.model.open { return true; }
        self.classic.highlight = true;
        let row_h = if self.model.path == "start" { ROW } else { SUB_ROW };
        let mut remaining = work_area(self.screen).size.y - 2.0 * FRAME - row_h;
        let mut first = self.model.sel;
        while first > self.model.scroll {
            remaining -= row_h + if has_divider(&self.model.rows[first]) { DIVIDER } else { 0.0 };
            if remaining < 0.0 { break; }
            first -= 1;
        }
        self.model.scroll = first;
        self.gate.reset();
        self.area.redraw(cx);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_submenus_route_to_apps_and_settings() {
        let mut model = MenuModel::default();
        model.open_at("start", MenuSkin::Launcher);
        assert_eq!(model.rows[model.sel].target, "start.programs");
        assert_eq!(model.activate(), None);
        assert_eq!(model.path, "apps");
        assert!(model.back());
        assert_eq!(model.path, "start");
        model.sel = model.rows.iter().position(|row| row.target == "start.settings").unwrap();
        assert_eq!(model.activate(), None);
        assert_eq!(model.path, "style");
        assert!(model.rows.iter().any(|row| row.target == "style.theme" && !row.disabled));
    }

    #[test]
    fn programs_opens_on_dwell_and_pending_hover_cannot_reopen_after_escape() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let window = WindowHandle::new(&mut cx);
        let mut menu = cx.with_vm(ShellMenu::script_new);
        menu.desktop_style = DesktopStyle::Windows2000;
        menu.open_at(&mut cx, "start", MenuSkin::Launcher);
        menu.screen = rect(0.0, 0.0, 800.0, 600.0);
        let mut root = Panel::default();
        root.layout(work_area(menu.screen), &menu.model, None);
        menu.classic.panels.push(root);
        let hover = |x, y| Event::MouseMove(MouseMoveEvent {
            abs: dvec2(x, y), lock_delta: Vec2d::default(), window_id: window.window_id(),
            modifiers: KeyModifiers::default(), time: 0.0, handled: std::cell::Cell::new(Area::Empty),
        });
        let fire = |timer: Timer| Event::Timer(TimerEvent { timer_id: timer.0, time: None });
        menu.pointer(&mut cx, &hover(90.0, 388.0));
        let timer = menu.classic.hover.unwrap().0;
        menu.pointer(&mut cx, &hover(95.0, 388.0));
        assert_eq!(menu.model.path, "start");
        assert!(menu.pointer(&mut cx, &fire(timer)));
        assert_eq!(menu.model.path, "apps");
        assert!(menu.classic_start_open());
        menu.pointer(&mut cx, &hover(90.0, 452.0));
        let timer = menu.classic.hover.unwrap().0;
        menu.key(&mut cx, &KeyEvent { key_code: KeyCode::Escape, ..Default::default() });
        assert!(!menu.pointer(&mut cx, &fire(timer)));
        assert!(!menu.classic_start_open());
    }

    #[test]
    fn start_frame_banner_and_divider_do_not_activate_rows() {
        let mut model = MenuModel::default();
        model.open_at("start", MenuSkin::Launcher);
        let area = work_area(rect(100.0, 20.0, 800.0, 600.0));
        let mut menu = ClassicMenus::default();
        let mut panel = Panel::default();
        panel.layout(area, &model, None);
        assert_eq!(panel.card.pos, dvec2(100.0, 390.0));
        assert_eq!(panel.card.pos.y + panel.card.size.y, 592.0);
        assert_eq!(panel.rows[0], rect(124.0, 392.0, 170.0, 32.0));
        menu.panels.push(panel);
        assert_eq!(menu.row_at(dvec2(101.0, 410.0)), None);
        assert_eq!(menu.row_at(dvec2(113.0, 410.0)), None);
        assert_eq!(menu.row_at(dvec2(125.0, 410.0)), Some((0, 0)));
        assert_eq!(menu.row_at(dvec2(125.0, 555.0)), None);
        assert_eq!(menu.row_at(dvec2(125.0, 559.0)), Some((0, 5)));
    }

    #[test]
    fn cascades_fit_above_taskbar_and_cover_parent_hits() {
        let mut model = MenuModel::default();
        model.open_at("start", MenuSkin::Launcher);
        let area = work_area(rect(0.0, 0.0, 320.0, 240.0));
        let mut menu = ClassicMenus::default();
        let mut root = Panel::default();
        root.layout(area, &model, None);
        let mut child = Panel::default();
        model.open_at("desktop", MenuSkin::Menu);
        model.scroll = 1;
        child.layout(area, &model, Some(root.rows[0]));
        assert_eq!(child.rows[0].size.y, 22.0);
        assert!(child.card.pos.y + child.card.size.y <= 212.0);
        let p = child.rows[0].pos + dvec2(5.0, 5.0);
        let edge = dvec2(child.card.pos.x, p.y);
        assert!(contains(root.card, p));
        menu.panels.extend([root, child]);
        assert_eq!(menu.row_at(p), Some((1, 1)));
        assert_eq!(menu.row_at(edge), None);
    }
}
