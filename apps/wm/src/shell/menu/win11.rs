//! Windows 11 Start. The app rows retain the launcher's ordering, ids and search
//! scoring. The shortcuts below the grid address live windows and WM commands.
use super::*;
use super::super::{rgb, ui::HAlign};
use crate::desk::WmState;

pub(in crate::shell) fn draw_win11_flyout(
    cx: &mut Cx2d, widget: &WidgetRef, card: Rect, dark: bool, snapshot: Option<gauss_view::GaussBlurSnapshot>,
) {
    let Some(mut glass) = widget.borrow_mut::<gauss_view::GaussRoundedView>() else { return };
    let tint = if dark { rgb(32, 32, 32) } else { rgb(243, 243, 243) };
    let edge = if dark { 1.0 } else { 0.0 };
    let vars = &mut glass.draw_bg.draw_vars;
    vars.set_dyn_instance(cx, live_id!(tint_color), &[tint.x, tint.y, tint.z, 1.0]);
    vars.set_dyn_instance(cx, live_id!(fallback_color), &[tint.x, tint.y, tint.z, 1.0]);
    vars.set_dyn_instance(cx, live_id!(border_color), &[edge, edge, edge, 1.0]);
    vars.set_dyn_instance(cx, live_id!(border_alpha), &[if dark { 0.10 } else { 0.14 }]);
    glass.draw_surface_with_backdrop(cx, card, snapshot, 1.0);
}

pub(in crate::shell) fn draw_win11_settings(cx: &mut Cx2d, gear: &mut DrawSvg, slot: Rect, ink: Vec4f) {
    if gear.svg_doc.is_none() {
        gear.load_from_str(r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24">
            <g stroke="black" stroke-width="1.6" stroke-linejoin="round" fill="none">
            <path d="M10 2h4l.7 2.7 2.2 1.2 2.6-.7 2 3.5-2 2v2.6l2 2-2 3.5-2.6-.7-2.2 1.2L14 22h-4l-.7-2.7-2.2-1.2-2.6.7-2-3.5 2-2v-2.6l-2-2 2-3.5 2.6.7 2.2-1.2Z"/>
            <circle cx="12" cy="12" r="3.5"/></g></svg>"#);
    }
    gear.color = ink;
    gear.draw_abs(cx, rect(slot.pos.x + (slot.size.x - 17.0) * 0.5, slot.pos.y + (slot.size.y - 17.0) * 0.5, 17.0, 17.0));
}

const COLS: usize = 6;
const ROWS: usize = 3;
pub(super) const LIST_ROW: f64 = 40.0;

pub(super) fn items(launchable: &crate::apps::Launchable) -> Vec<MenuItem> {
    let mut items = launcher::apps(launchable);
    for (id, label, icon) in [
        ("start.settings", "Settings", Ico::Monitor),
        ("start.power", "Power", Ico::Power),
        ("menubar.theme", "Themes", Ico::Palette),
        ("desktop.appearance", "Dark mode", Ico::Moon),
        ("style.background", "Change background", Ico::Photo),
        ("menubar.keys", "Keyboard shortcuts", Ico::Keyboard),
    ] {
        items.push(MenuItem::new(id, label, MenuKind::Action).icon(icon));
    }
    items
}

struct Recommendation {
    target: String,
    title: String,
    detail: String,
    app: Option<String>,
    icon: Option<Ico>,
}

fn recommendations(state: Option<&WmState>, items: &[MenuItem]) -> Vec<Recommendation> {
    let mut entries = Vec::new();
    if let Some(state) = state {
        // dock_windows includes minimized windows, in launch order, on all displays.
        for (client, slot) in crate::desktop::dock_windows(state).into_iter().rev().take(6) {
            let name = makepad_app_registry::find(&slot.app).map_or(slot.display_title(), |app| app.label);
            let detail = if name.eq_ignore_ascii_case(slot.display_title()) { "Open window" } else { slot.display_title() };
            entries.push(Recommendation {
                target: format!("window-menu.show:{client}"), title: name.into(),
                detail: detail.into(), app: Some(slot.app.clone()), icon: None,
            });
        }
    }
    for id in ["apps.files", "menubar.theme", "menubar.keys", "style.background", "desktop.appearance", "start.settings"] {
        if entries.len() == 6 { break; }
        let Some(item) = items.iter().find(|it| it.id == id) else { continue };
        let app = id.strip_prefix("apps.");
        if app.is_some() && entries.iter().any(|entry| entry.app.as_deref() == app) { continue; }
        entries.push(Recommendation {
            target: id.into(), title: item.label.clone(),
            detail: if app.is_some() { "Open app" } else { "Quick action" }.into(),
            app: app.map(str::to_string), icon: item.icon,
        });
    }
    entries
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Button {
    AllApps,
    Back,
    Recent(usize),
    Settings,
    Power,
}

#[derive(Default)]
pub(super) struct Start {
    user: String,
    recommended: Option<Vec<Recommendation>>,
    all: bool,
    buttons: Vec<(Rect, Button)>,
    hot: Option<Button>,
    highlight: bool,
    pub(super) pending_key: Option<KeyCode>,
    composition: Option<String>,
}

impl Start {
    pub(super) fn open(&mut self) {
        self.user = std::env::var("USERNAME").or_else(|_| std::env::var("USER"))
            .ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| "Local account".into());
        self.recommended = None;
        self.all = false;
        self.buttons.clear();
        self.hot = None;
        self.highlight = false;
        self.pending_key = None;
        self.composition = None;
    }

    fn button(&mut self, r: Rect, button: Button) -> bool {
        self.buttons.push((r, button));
        self.hot == Some(button)
    }

    fn hit(&self, p: Vec2d) -> Option<Button> {
        self.buttons.iter().find_map(|&(r, button)| contains(r, p).then_some(button))
    }

    fn command(&self, button: Button) -> (&str, &str) {
        match button {
            Button::AllApps => ("win11.all", "All apps"),
            Button::Back => ("win11.back", "Back"),
            Button::Recent(i) => {
                let item = &self.recommended.as_ref().unwrap()[i];
                (&item.target, &item.title)
            }
            Button::Settings => ("start.settings", "Settings"),
            Button::Power => ("start.power", "Power"),
        }
    }

    fn key(&self, button: Button) -> u64 {
        let target = LiveId::from_str(self.command(button).0).0;
        if matches!(button, Button::Recent(_)) {
            live_id_num!(start_recommended, target).0
        } else {
            live_id_num!(start_control, target).0
        }
    }
}

/// Geometry is in the active display's coordinate space. Short displays lose
/// recommendation rows first, then fall back to the scrollable app list.
struct LayoutPlan {
    card: Rect,
    search: Rect,
    header: Rect,
    body: Rect,
    footer: Rect,
    grid: bool,
    cell_h: f64,
    visible: usize,
}

impl LayoutPlan {
    fn new(screen: Rect, pinned: bool) -> Self {
        let w = (screen.size.x - 24.0).clamp(0.0, 600.0);
        let bottom = (screen.size.y - DesktopStyle::Windows.shelf_height() - 12.0).max(0.0);
        let h = (bottom - 12.0).clamp(0.0, 640.0);
        let x = screen.pos.x + ((screen.size.x - w) * 0.5).floor();
        let y = screen.pos.y + bottom - h;
        let card = rect(x, y, w, h);
        let pad = (w * 0.05).round();
        let search = rect(x + pad, y + if h < 450.0 { 12.0 } else { 28.0 }, w - pad * 2.0, 32.0);
        let header_h = if h >= 208.0 { 40.0 } else { 0.0 };
        let footer_h = if h >= 164.0 { 56.0 } else { 0.0 };
        let header = rect(search.pos.x + 12.0, search.pos.y + if h < 450.0 { 38.0 } else { 48.0 }, search.size.x - 24.0, header_h);
        let footer = rect(x + 1.0, y + h - footer_h - 1.0, w - 2.0, footer_h);
        let top = header.pos.y + header.size.y + 4.0;
        let body = rect(search.pos.x, top, search.size.x, footer.pos.y - top - 12.0);
        let grid = pinned && w >= 420.0 && body.size.y >= 192.0;
        let cell_h = if grid { (body.size.y / 5.5).floor().clamp(64.0, 78.0) } else { LIST_ROW };
        let visible = if grid { COLS * ROWS } else { ((body.size.y / cell_h).floor() as usize).max(1) };
        Self { card, search, header, body, footer, grid, cell_h, visible }
    }

    fn slot(&self, i: usize) -> Rect {
        let cols = if self.grid { COLS } else { 1 };
        let pitch = self.body.size.x / cols as f64;
        rect(self.body.pos.x + pitch * (i % cols) as f64, self.body.pos.y + self.cell_h * (i / cols) as f64, pitch, self.cell_h)
    }
}

impl ShellMenu {
    pub(crate) fn win11_start_open(&self) -> bool {
        self.desktop_style == DesktopStyle::Windows && self.model.open && self.model.path == "win11"
    }

    /// The shell accepts key-only shortcuts. A layout-aware text event for
    /// that key supersedes its provisional character. Paste and composition
    /// also belong to Start, never to the window behind it.
    pub(crate) fn start_input(&mut self, cx: &mut Cx, event: &Event) -> bool {
        if !self.win11_start_open() { return false; }
        let input = match event {
            Event::KeyUp(e) => {
                if self.start.pending_key == Some(e.key_code) { self.start.pending_key = None; }
                return false;
            }
            Event::TextInput(e) => e,
            _ => return false,
        };
        let filter = &mut self.model.filter;
        if self.start.pending_key.take().is_some() && !input.was_paste {
            if !input.replace_last && input.composition.is_none()
                && input.input.chars().count() == 1 && filter.ends_with(&input.input) {
                return true;
            }
            filter.pop();
        }
        if input.replace_last {
            if let Some(previous) = self.start.composition.take().filter(|s| filter.ends_with(s)) {
                filter.truncate(filter.len() - previous.len());
            }
        }
        self.start.composition = input.composition.as_ref().map(|_| input.input.clone());
        filter.extend(input.input.chars().filter(|ch| !ch.is_control()));
        self.model.sel = 0;
        self.model.scroll = 0;
        self.model.rebuild();
        self.start.hot = None;
        self.start.highlight = true;
        self.gate.reset();
        self.redraw(cx);
        true
    }

    fn start_layout(&self, screen: Rect) -> LayoutPlan {
        LayoutPlan::new(screen, !self.start.all && self.model.filter.is_empty())
    }

    pub(super) fn draw_win11_start(&mut self, cx: &mut Cx2d, screen: Rect, state: Option<&WmState>) {
        self.screen = screen;
        let plan = self.start_layout(screen);
        self.card = plan.card;
        self.row_rects.clear();
        self.start.buttons.clear();
        if self.card.size.x <= 0.0 || self.card.size.y <= 0.0 { return; }
        let snapshot = state.filter(|s| !s.accessibility.reduce_transparency).and_then(|s| s.dock_backdrop.clone());
        draw_win11_flyout(cx, &self.flyout, self.card, self.dark, snapshot);
        cx.push_clip_rect(self.card);
        let fg = if self.dark { rgb(255, 255, 255) } else { rgb(26, 26, 26) };
        let muted = fade(fg, 0.71);
        let accent = if self.dark { rgb(96, 205, 255) } else { rgb(0, 103, 192) };
        let hover = alpha(rgb(255, 255, 255), if self.dark { 0.09 } else { 0.72 });
        let divider = fade(fg, 0.10);
        let d = &mut self.desktop_d;

        let searching = !self.model.filter.is_empty();
        let search = plan.search;
        d.rounded(cx, search, if searching { accent } else { fade(fg, 0.27) }, 16.0);
        let field = if self.dark { rgb(31, 31, 31) } else { rgb(255, 255, 255) };
        d.rounded(cx, super::super::ui::inset(search, 1.0), field, 15.0);
        d.icon_centered(cx, Ico::Search, rect(search.pos.x + 4.0, search.pos.y, 36.0, 32.0), 16.0, accent);
        let text = if searching { &self.model.filter } else { "Search for apps, settings, and documents" };
        let query = rect(search.pos.x + 40.0, search.pos.y, search.size.x - 56.0, search.size.y);
        d.label_elided(cx, query, false, 14.0, if searching { fg } else { muted }, HAlign::Left, text);

        let header = plan.header;
        let title = if searching { "Search results" } else if plan.grid { "Pinned" } else { "All apps" };
        let back = plan.grid || searching || self.start.all;
        if header.size.y > 0.0 {
            let width = header.size.x - if back { 96.0 } else { 0.0 };
            d.label_elided(cx, rect(header.pos.x, header.pos.y, width, header.size.y), true, 15.0, fg, HAlign::Left, title);
        }
        if back && header.size.y > 0.0 {
            let action = if plan.grid { Button::AllApps } else { Button::Back };
            let b = rect(header.pos.x + header.size.x - 88.0, header.pos.y + 7.0, 88.0, 26.0);
            let fill = if self.start.button(b, action) { hover } else { fade(hover, 0.63) };
            d.bordered(cx, b, fill, divider, divider, 0.0, 1.0);
            let (icon, ix, tx) = if plan.grid { (Ico::ChevronRight, 61.0, 6.0) } else { (Ico::ChevronLeft, 6.0, 22.0) };
            d.icon_centered(cx, icon, rect(b.pos.x + ix, b.pos.y, 20.0, 26.0), 11.0, fg);
            d.label(cx, rect(b.pos.x + tx, b.pos.y, 58.0, 26.0), false, 12.0, fg, HAlign::Center, self.start.command(action).1);
        }

        let model = &mut self.model;
        if plan.grid {
            model.scroll = 0;
            model.sel = model.sel.min(plan.visible - 1);
        } else {
            model.scroll = model.scroll.min(model.rows.len().saturating_sub(plan.visible));
        }
        cx.push_clip_rect(plan.body);
        for (i, row) in model.rows.iter().skip(model.scroll).take(plan.visible).enumerate() {
            let cell = plan.slot(i);
            self.row_rects.push(rect(cell.pos.x, cell.pos.y, cell.size.x, cell.size.y.min(plan.body.size.y)));
            let selected = self.start.highlight && i + model.scroll == model.sel;
            if selected { d.rounded(cx, cell, hover, 4.0); }
            let (icon, label, align) = if plan.grid {
                let x = cell.pos.x + ((cell.size.x - 32.0) * 0.5).round();
                let y = cell.pos.y + ((cell.size.y - 54.0) * 0.5).round();
                (rect(x, y, 32.0, 32.0), rect(cell.pos.x + 2.0, y + 36.0, cell.size.x - 4.0, 18.0), HAlign::Center)
            } else {
                (rect(cell.pos.x + 12.0, cell.pos.y + 8.0, 24.0, 24.0),
                    rect(cell.pos.x + 48.0, cell.pos.y, cell.size.x - 56.0, cell.size.y), HAlign::Left)
            };
            if let Some(app) = row.target.strip_prefix("apps.") {
                if !crate::wayland_view::draw_foreign_icon(cx, app, icon, 1.0) {
                    self.app_icons.draw(cx, app, DesktopStyle::Windows, icon, 1.0, fg);
                }
            } else if row.target == "start.settings" {
                draw_win11_settings(cx, &mut self.gear, icon, fg);
            } else if let Some(glyph) = row.icon {
                d.icon_centered(cx, glyph, icon, 18.0, fg);
            }
            d.label_elided(cx, label, false, if plan.grid { 12.0 } else { 14.0 }, fg, align, &row.label);
        }
        if model.rows.is_empty() {
            let msg = if searching { "No results found" } else { "No apps available" };
            d.label(cx, plan.body, false, 14.0, muted, HAlign::Center, msg);
        } else if !plan.grid && model.rows.len() > plan.visible {
            let rail = plan.visible as f64 * LIST_ROW;
            let unit = rail / model.rows.len() as f64;
            let thumb = rect(plan.body.pos.x + plan.body.size.x - 4.0, plan.body.pos.y + unit * model.scroll as f64, 4.0, unit * plan.visible as f64);
            d.rounded(cx, thumb, fade(fg, 0.40), 2.0);
        }
        cx.pop_clip_rect();

        if plan.grid {
            let end = plan.body.pos.y + plan.cell_h * ROWS as f64;
            let y = end + 16.0;
            let space = plan.footer.pos.y - y - 48.0;
            let rows = ((space / 46.0).floor() as usize).min(3);
            if rows > 0 {
                d.label(cx, rect(header.pos.x, y, header.size.x, 36.0), true, 15.0, fg, HAlign::Left, "Recommended");
                let w = plan.body.size.x * 0.5;
                let h = (space / rows as f64).floor().min(58.0);
                let items = self.start.recommended.get_or_insert_with(|| recommendations(state, &model.items));
                for (i, entry) in items.iter().take(rows * 2).enumerate() {
                    let cell = rect(plan.body.pos.x + w * (i % 2) as f64, y + 36.0 + h * (i / 2) as f64, w, h);
                    let button = Button::Recent(i);
                    self.start.buttons.push((cell, button));
                    if self.start.hot == Some(button) { d.rounded(cx, cell, hover, 4.0); }
                    let icon = rect(cell.pos.x + 12.0, cell.pos.y + (h - 28.0) * 0.5, 28.0, 28.0);
                    if let Some(app) = &entry.app {
                        if !crate::wayland_view::draw_foreign_icon(cx, app, icon, 1.0) {
                            self.app_icons.draw(cx, app, DesktopStyle::Windows, icon, 1.0, fg);
                        }
                    } else if let Some(glyph) = entry.icon {
                        d.rounded(cx, icon, fade(accent, 0.10), 6.0);
                        d.icon_centered(cx, glyph, icon, 17.0, accent);
                    }
                    let x = cell.pos.x + 50.0;
                    let mid = cell.pos.y + h * 0.5;
                    d.label_elided(cx, rect(x, mid - 17.0, w - 56.0, 17.0), false, 13.0, fg, HAlign::Left, &entry.title);
                    d.label_elided(cx, rect(x, mid, w - 56.0, 17.0), false, 12.0, muted, HAlign::Left, &entry.detail);
                }
            }
        }

        let footer = plan.footer;
        if footer.size.y == 0.0 {
            cx.pop_clip_rect();
            return;
        }
        cx.push_clip_rect(footer);
        d.rounded(cx, rect(footer.pos.x, footer.pos.y - 8.0, footer.size.x, 64.0), alpha(rgb(0, 0, 0), if self.dark { 0.13 } else { 0.035 }), 8.0);
        d.solid(cx, rect(footer.pos.x, footer.pos.y, footer.size.x, 1.0), divider);
        let avatar = rect(header.pos.x, footer.pos.y + 12.0, 32.0, 32.0);
        d.rounded(cx, avatar, fade(fg, 0.11), 16.0);
        d.icon_centered(cx, Ico::Person, avatar, 19.0, fg);
        d.label_elided(cx, rect(header.pos.x + 44.0, footer.pos.y, header.size.x - 140.0, 56.0), false, 13.0, fg, HAlign::Left, &self.start.user);
        for (button, offset) in [(Button::Settings, 80.0), (Button::Power, 36.0)] {
            let b = rect(header.pos.x + header.size.x - offset, footer.pos.y + 10.0, 36.0, 36.0);
            if self.start.button(b, button) { d.rounded(cx, b, hover, 4.0); }
            if button == Button::Settings { draw_win11_settings(cx, &mut self.gear, b, fg); }
            else { d.icon_centered(cx, Ico::Power, b, 17.0, fg); }
        }
        cx.pop_clip_rect();
        cx.pop_clip_rect();
    }

    fn press_start_button(&mut self, cx: &mut Cx, button: Button) {
        match button {
            Button::AllApps | Button::Back => {
                if !self.model.filter.is_empty() {
                    self.model.filter.clear();
                    self.model.rebuild();
                } else {
                    self.start.all = button == Button::AllApps;
                }
                self.model.sel = 0;
                self.model.scroll = 0;
                self.start.hot = None;
                self.start.highlight = false;
                self.start.buttons.clear();
                self.row_rects.clear();
            }
            _ => {
                let target = self.start.command(button).0.to_owned();
                self.close(cx);
                cx.widget_action(self.uid, ShellMenuAction::Activate(target));
            }
        }
        self.gate.reset();
        self.redraw(cx);
    }

    pub(super) fn start_click(&mut self, cx: &mut Cx, point: Vec2d) -> bool {
        let Some(button) = self.start.hit(point) else { return false };
        self.press_start_button(cx, button);
        true
    }

    pub(super) fn start_hover(&mut self, cx: &mut Cx, point: Vec2d, row: Option<usize>) {
        let hot = self.start.hit(point);
        let cursor = if hot.is_some() || row.is_some() { MouseCursor::Hand }
            else if contains(self.start_layout(self.screen).search, point) { MouseCursor::Text }
            else { MouseCursor::Default };
        cx.set_cursor(cursor);
        if self.start.hot != hot || self.start.highlight != row.is_some() {
            self.start.hot = hot;
            self.start.highlight = row.is_some();
            self.redraw(cx);
        }
    }

    pub(super) fn start_visible(&self, screen: Rect) -> usize {
        self.start_layout(screen).visible
    }

    pub(super) fn start_scroll(&mut self, amount: isize) {
        let plan = self.start_layout(self.screen);
        if plan.grid { return; }
        let max = self.model.rows.len().saturating_sub(plan.visible);
        self.model.scroll = self.model.scroll.saturating_add_signed(amount).min(max);
        self.start.hot = None;
        self.start.highlight = false;
    }

    /// The grid and lists use the launcher's ordinary filter and activation.
    /// Tab steps out of the app area into the page, recent and footer buttons.
    pub(super) fn start_navigation(&mut self, cx: &mut Cx, key: &KeyEvent, screen: Rect) -> bool {
        let plan = self.start_layout(screen);
        self.start.pending_key = None;
        if matches!(key.key_code, KeyCode::Escape | KeyCode::Backspace) { self.start.composition = None; }
        match key.key_code {
            KeyCode::Tab => {
                let buttons = &self.start.buttons;
                let current = buttons.iter().position(|&(_, b)| Some(b) == self.start.hot).map_or(0, |i| i + 1);
                let next = (if key.modifiers.shift { current + buttons.len() } else { current + 1 }) % (buttons.len() + 1);
                self.start.hot = next.checked_sub(1).map(|i| buttons[i].1);
                self.start.highlight = next == 0;
            }
            KeyCode::Escape | KeyCode::Backspace | KeyCode::ArrowLeft if self.start.all && self.model.filter.is_empty() => {
                self.press_start_button(cx, Button::Back);
                return true;
            }
            KeyCode::Backspace if self.model.filter.is_empty() => return true,
            KeyCode::ReturnKey | KeyCode::NumpadEnter => {
                let Some(button) = self.start.hot else { return false };
                self.press_start_button(cx, button);
                return true;
            }
            KeyCode::ArrowDown | KeyCode::ArrowUp | KeyCode::ArrowLeft | KeyCode::ArrowRight |
            KeyCode::PageUp | KeyCode::PageDown => {
                let row = if plan.grid { COLS as i64 } else { 1 };
                let delta = match key.key_code {
                    KeyCode::ArrowDown => row,
                    KeyCode::ArrowUp => -row,
                    KeyCode::ArrowLeft => -1,
                    KeyCode::ArrowRight => 1,
                    KeyCode::PageUp => -(plan.visible as i64),
                    _ => plan.visible as i64,
                };
                self.model.move_sel(delta);
                if plan.grid { self.model.sel = self.model.sel.min(plan.visible - 1); }
                self.start.hot = None;
                self.start.highlight = true;
                self.follow_cursor(screen);
            }
            _ => {
                self.start.hot = None;
                self.start.highlight = true;
                return false;
            }
        }
        self.gate.reset();
        self.redraw(cx);
        true
    }

    pub(super) fn start_semantics(&self, out: &mut Vec<(u64, Option<u64>, a11y_tree::Node)>) {
        for &(bounds, button) in &self.start.buttons {
            let (_, name) = self.start.command(button);
            let node = a11y_tree::Node {
                role: a11y_tree::Role::Button, name: name.into(),
                bounds: makepad_platform::a11y::semantic_rect(bounds),
                actions: a11y_tree::Actions::PRESS,
                ..Default::default()
            };
            out.push((self.start.key(button), None, node));
        }
    }

    pub(super) fn start_press_part(&mut self, cx: &mut Cx, key: u64) -> bool {
        let Some(&(_, button)) = self.start.buttons.iter().find(|&&(_, b)| self.start.key(b) == key) else { return false };
        self.press_start_button(cx, button);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_grid_centres_above_the_taskbar_and_compacts_on_small_displays() {
        let desktop = rect(-1280.0, 40.0, 1280.0, 800.0);
        let plan = LayoutPlan::new(desktop, true);
        assert_eq!(plan.card, rect(-940.0, 140.0, 600.0, 640.0));
        assert_eq!(plan.visible, 18);
        assert_eq!(plan.slot(5).pos.y, plan.slot(0).pos.y);
        assert_eq!(plan.slot(6).pos.x, plan.slot(0).pos.x);
        assert_eq!(plan.slot(17).pos.y, plan.slot(0).pos.y + 2.0 * plan.cell_h);
        let narrow = LayoutPlan::new(rect(10.0, 20.0, 360.0, 480.0), true);
        assert!(!narrow.grid);
        assert_eq!(narrow.card.pos, dvec2(22.0, 32.0));
        assert_eq!(narrow.card.pos.y + narrow.card.size.y, 440.0);
        let last = narrow.slot(narrow.visible - 1);
        assert!(last.pos.y + last.size.y <= narrow.footer.pos.y);
    }

    #[test]
    fn all_apps_reaches_the_last_row_and_typing_searches_past_the_pinned_grid() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut menu = cx.with_vm(ShellMenu::script_new);
        menu.desktop_style = DesktopStyle::Windows;
        menu.open_at(&mut cx, "apps", MenuSkin::Launcher);
        menu.screen = rect(0.0, 0.0, 1024.0, 768.0);
        assert!(menu.win11_start_open());
        menu.model.items = (0..20).map(|i| MenuItem::new(&format!("apps.item{i}"), "Item", MenuKind::App)).collect();
        menu.model.items.push(MenuItem::new("apps.wl.editor", "Editor", MenuKind::App));
        menu.model.items.push(MenuItem::new("start.settings", "Settings", MenuKind::Action));
        menu.model.rebuild();
        assert_eq!(menu.model.rows.len(), 21);
        let key = |code| KeyEvent { key_code: code, ..Default::default() };
        menu.key(&mut cx, &key(KeyCode::ArrowDown));
        assert_eq!(menu.model.sel, 6);
        menu.press_start_button(&mut cx, Button::AllApps);
        menu.start_scroll(100);
        assert_eq!(menu.model.scroll + menu.start_visible(menu.screen), 21);
        menu.key(&mut cx, &key(KeyCode::Escape));
        assert!(menu.win11_start_open());
        assert!(!menu.start.all);
        menu.key(&mut cx, &key(KeyCode::KeyE));
        let text = |value: &str| Event::TextInput(TextInputEvent { input: value.into(), ..Default::default() });
        assert!(menu.start_input(&mut cx, &text("e")));
        assert_eq!(menu.model.filter, "e");
        menu.key(&mut cx, &key(KeyCode::KeyD));
        assert_eq!(menu.model.rows.len(), 1);
        assert_eq!(menu.model.activate().as_deref(), Some("apps.wl.editor"));
        menu.key(&mut cx, &key(KeyCode::Escape));
        assert_eq!(menu.model.rows.len(), 21);
        assert!(menu.start_input(&mut cx, &text("editor")));
        assert_eq!(menu.model.activate().as_deref(), Some("apps.wl.editor"));
        menu.key(&mut cx, &key(KeyCode::Escape));
        menu.key(&mut cx, &key(KeyCode::KeyS));
        assert_eq!(menu.model.activate().as_deref(), Some("start.settings"));
    }

    #[test]
    fn the_taskbar_theme_menu_opens_upward_on_its_own_display() {
        let screen = rect(800.0, 40.0, 1024.0, 768.0);
        let anchor = rect(1784.0, 764.0, 32.0, 40.0);
        let spec = MenuCardSpec {
            anchor: Some(anchor), style: DesktopStyle::Windows, filter_empty: true, row_height: 30.0,
            dividers: &[false, false, true, false], empty_block_h: 50.0, panel_padding: 14.0, gaps_out: 5.0, frozen_top: None,
        };
        let (card, visible) = menu_card_layout(&spec, screen);
        assert_eq!(visible, 4);
        assert!(card.pos.y + card.size.y < screen.pos.y + screen.size.y - 48.0);
        assert!(card.pos.x + card.size.x < screen.pos.x + screen.size.x);
    }
}
