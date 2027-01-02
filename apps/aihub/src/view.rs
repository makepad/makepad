//! Both the tray and the regular window open on Usage. The header and tabs
//! stay in place while the selected section scrolls inside its own clip.

use crate::serve::{Phase, Published};
use crate::settings::{Backend, IdleOff, Settings};
use crate::usage::{Provider, ProviderState};
use std::sync::Arc;

#[path = "usage_view.rs"]
mod usage_view;
#[path = "services_view.rs"]
mod services_view;
use makepad_ai_hub_panel::hub_control::{Get, HubCommand, HubSnapshot};
use makepad_ai_hub_panel::style::{self, CARD_GAP, SWITCH_W};
use makepad_ai_hub_panel::HubPanel;
use makepad_shell_kit::graph::DrawShellTrace;
use makepad_shell_kit::ui::{contains, cut_top, inset, rect, DrawShellFill, HAlign, Ico, ShellDraw};
use makepad_shell_kit::{alpha, ShellTokens};
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.HubAppViewBase = #(HubAppView::register_widget(vm))
    mod.widgets.HubAppView = set_type_default() do mod.widgets.HubAppViewBase {
        width: Fill
        height: Fill
        draw_bg +: {}
        d +: {corner_radius: 14.0 control_radius: 10.0 use_mono: 0.0 bevel: 0.0}
        g +: {}
    }
}

#[derive(Clone, Debug, Default)]
pub enum HubAppAction {
    SetEnabled(bool),
    SetService(Backend, bool),
    SetIdleOff(Backend, IdleOff),
    /// "Open at login" (where the app offers it)
    SetLogin(bool),
    /// The Usage section's switch: read the CLIs' account usage or not.
    SetUsage(bool),
    /// End a tool's warm CLI and start a fresh one.
    Reconnect(Provider),
    RefreshAll,
    /// Spend one of this account's free resets of its limits (the person confirmed it).
    ResetLimits(Provider, String),
    Hub(HubCommand),
    #[default]
    None,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Tab {
    #[default]
    Usage,
    Services,
    Models,
}

impl Tab {
    const ALL: [(Tab, &'static str); 3] = [(Tab::Usage, "Usage"), (Tab::Services, "Services"), (Tab::Models, "Models")];
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Hit {
    Tab(Tab),
    RefreshAll,
    Enabled,
    Service(Backend),
    IdleOff(Backend, IdleOff),
    Login,
    Usage,
    Reconnect(Provider),
    /// An account's line (an index into the drawn lines): opens or closes its detail.
    Row(usize),
    /// The line's Reset limits button: asks first.
    Reset(usize),
    ResetConfirm(usize),
    ResetCancel(usize),
}

/// What the window shows, set by the app from its settings and the hub owner.
#[derive(Clone, Debug, Default)]
pub struct ViewState {
    pub settings: Settings,
    pub published: Published,
    pub snapshot: HubSnapshot,
    /// Unix ms now, for the "turned off at" / "turns off in" lines.
    pub now_ms: u64,
    /// When each backend's inactivity turn-off fires, if it is on and has a limit.
    pub off_at: Vec<(Backend, u64)>,
    /// "Open at login": None = not offered here, else the switch's state.
    pub login: Option<bool>,
    /// Each tool's usage as its worker last published it.
    pub usage: Vec<Arc<ProviderState>>,
}

const PAD: f64 = 10.0;
/// The fixed chrome above the scrolled body: margin, header, tabs and the gaps after them.
const TOP_GAP: f64 = 5.0;
const HEADER_H: f64 = 40.0;
const HEADER_GAP: f64 = 4.0;
const TABS_H: f64 = 26.0;
const TABS_GAP: f64 = 3.0;
const HEADER_ICON: f64 = 32.0;

#[derive(Script, ScriptHook, Widget)]
pub struct HubAppView {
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
    draw_bg: DrawShellFill,
    #[live]
    d: ShellDraw,
    #[live]
    tokens: ShellTokens,
    /// the usage history's sparklines
    #[live]
    g: DrawShellTrace,
    /// drawn as a flyout card (the tray dropdown)
    #[live]
    card: bool,
    #[rust]
    state: Arc<ViewState>,
    #[rust]
    tab: Tab,
    #[rust]
    viewport: Rect,
    #[rust]
    panel: HubPanel,
    #[rust]
    hits: Vec<(Hit, Rect)>,
    #[rust]
    hot: Option<Hit>,
    #[rust]
    scroll: f64,
    #[rust]
    content_h: f64,
    /// the last selftest line about the login switch
    #[rust]
    noted: String,
    #[rust]
    view_h: f64,
    /// The account lines as last drawn, for their hits.
    #[rust]
    rows: Vec<(Provider, String)>,
    /// The account line whose detail is open.
    #[rust]
    expanded: Option<(Provider, String)>,
    /// The account line asking "Use 1 of N resets?".
    #[rust]
    confirm: Option<(Provider, String)>,
    #[redraw]
    #[area]
    #[rust]
    area: Area,
}

impl HubAppView {
    pub fn set_state(&mut self, cx: &mut Cx, state: Arc<ViewState>) {
        self.panel.update(cx, &state.snapshot);
        self.state = state;
        self.redraw(cx);
    }

    pub fn open(&mut self, tab: Tab) {
        self.tab = tab;
        self.scroll = 0.0;
        self.hits.clear();
        self.panel.leave();
        self.hot = None;
        self.rows.clear();
        self.confirm = None;
        self.expanded = None;
    }

    pub fn preview(&mut self, cx: &mut Cx) {
        let tab = std::env::var("MAKEPAD_AI_HUB_TAB").unwrap_or_default();
        self.open(Tab::ALL.into_iter().find(|(_, name)| name.eq_ignore_ascii_case(&tab)).map(|(tab, _)| tab).unwrap_or_default());
        self.panel.set_reduced_motion(true);
        self.expanded = Some((Provider::Codex, crate::demo::EXPANDED.into()));
        self.set_state(cx, Arc::new(crate::demo::state()));
    }

    fn hit_at(&self, p: Vec2d) -> Option<Hit> {
        hit_in(&self.hits, self.viewport, p)
    }

    fn draw_all(&mut self, cx: &mut Cx2d, window: Rect) {
        let tok = self.tokens;
        let st = self.state.clone();
        self.hits.clear();
        let edge = if self.card {
            self.d.card(cx, window, &tok.popups);
            tok.popups.border_width
        } else {
            self.draw_bg.color = tok.popups.background;
            self.draw_bg.draw_abs(cx, window);
            0.0
        };
        self.view_h = window.size.y;
        let pad = PAD + edge;
        let inner = inset(window, edge);
        cx.push_clip_rect(inner);
        let x = window.pos.x + pad;
        let w = window.size.x - 2.0 * pad;
        let top = rect(x, inner.pos.y + TOP_GAP, w, f64::INFINITY);
        let (header, rest) = cut_top(top, HEADER_H);
        self.draw_header(cx, &tok, header, &st);
        let (_, rest) = cut_top(rest, HEADER_GAP);
        let (tabs, rest) = cut_top(rest, TABS_H);
        self.draw_tabs(cx, &tok, tabs, &st.snapshot);
        let y = rest.pos.y + TABS_GAP;
        self.viewport = rect(inner.pos.x, y, inner.size.x, inner.pos.y + inner.size.y - y);
        cx.push_clip_rect(self.viewport);
        let gap = if self.tab == Tab::Usage { 0.0 } else { CARD_GAP };
        let body = rect(x, y + gap - self.scroll, w, f64::INFINITY);
        let height = match self.tab {
            Tab::Usage => self.draw_usage(cx, &tok, tok.popups.text, body, &st).pos.y - body.pos.y,
            Tab::Services => self.draw_services(cx, &tok, body, &st, window),
            Tab::Models => self.panel.draw(cx, &mut self.d, &tok, &st.snapshot, body),
        };
        cx.pop_clip_rect();
        cx.pop_clip_rect();
        self.content_h = y + gap + height + pad - window.pos.y;
        // An open account, a download or a client list can disappear while scrolled.
        let max = (self.content_h - self.view_h).max(0.0);
        if self.scroll > max {
            self.scroll = max;
            self.redraw(cx);
        }
    }

    pub fn content_height(&self) -> f64 {
        self.content_h
    }

    fn draw_header(&mut self, cx: &mut Cx2d, tok: &ShellTokens, r: Rect, st: &ViewState) {
        let status = tok.status_text();
        let muted = style::muted_text(tok);
        let hub = &st.published;
        let (label, color, detail) = match &hub.phase {
            Phase::Serving => ("Serving", status.ok, hub.addr.map_or_else(|| "LAN only".into(), |a| format!("{a}  ·  LAN only"))),
            Phase::Starting => ("Starting", status.warn, "Connecting to the fleet".into()),
            Phase::Stopping => ("Stopping", status.warn, "Finishing requests".into()),
            Phase::Failed(why) => ("Error", status.err, first_line(why).to_string()),
            Phase::Off if !st.settings.enabled => ("Off", muted, "LAN sharing is off".into()),
            Phase::Off if !hub.notes.is_empty() => ("Error", status.err, first_line(&hub.notes[0].1).to_string()),
            Phase::Off => ("Off", muted, "Turn on a service to start sharing".into()),
        };
        let icon = rect(r.pos.x, r.pos.y + (r.size.y - HEADER_ICON) * 0.5, HEADER_ICON, HEADER_ICON);
        self.d.rounded(cx, icon, alpha(color, 0.13), 9.0);
        self.d.icon_centered(cx, Ico::Chip, icon, 20.0, color);
        let x = r.pos.x + HEADER_ICON + 10.0;
        let width = r.size.x - HEADER_ICON - 10.0 - SWITCH_W - 12.0;
        let name_w = self.d.measure(cx, true, 14.0, "AI Hub");
        // an 18 px title line over a 15 px detail line
        let text_y = r.pos.y + (r.size.y - 33.0) * 0.5;
        self.d.label_elided(cx, rect(x, text_y, width, 18.0), true, 14.0, tok.popups.text, HAlign::Left, "AI Hub");
        let badge_w = (self.d.measure(cx, true, 10.5, label) + 26.0).min(width - name_w - 8.0);
        if badge_w > 24.0 {
            style::badge(cx, &mut self.d, tok, rect(x + name_w + 8.0, text_y + 0.5, badge_w, 17.0), label, color, true);
        }
        self.d.label_elided(cx, rect(x, text_y + 18.0, width, 15.0), false, 11.0, muted, HAlign::Left, &detail);
        let sw = style::switch(cx, &mut self.d, tok, r, st.settings.enabled, self.hot == Some(Hit::Enabled));
        self.hits.push((Hit::Enabled, inset(sw, -6.0)));
    }

    fn draw_tabs(&mut self, cx: &mut Cx2d, tok: &ShellTokens, r: Rect, snap: &HubSnapshot) {
        self.d.rounded(cx, r, style::well_bg(tok), 8.0);
        let active = !snap.activity.is_empty() || snap.catalogue.as_ref().is_some_and(|c| {
            c.models.iter().any(|m| matches!(m.get, Get::Downloading { .. } | Get::Queued))
        });
        let rail = inset(r, 2.0);
        let width = rail.size.x / Tab::ALL.len() as f64;
        for (i, (tab, label)) in Tab::ALL.into_iter().enumerate() {
            let seg = rect(rail.pos.x + i as f64 * width, rail.pos.y, width, rail.size.y);
            let hit = Hit::Tab(tab);
            let hot = self.hot == Some(hit);
            let selected = self.tab == tab;
            style::segment_surface(cx, &mut self.d, tok, seg, 6.0, selected, hot);
            let ink = if selected || hot { tok.popups.text } else { style::muted_text(tok) };
            let mut text = seg;
            if tab == Tab::Models && active {
                let w = self.d.measure(cx, true, 12.0, label);
                if w + 16.0 < width {
                    text.size.x -= 12.0;
                    let dot = rect(seg.pos.x + (width + w) * 0.5, seg.pos.y + (seg.size.y - 6.0) * 0.5, 6.0, 6.0);
                    self.d.rounded(cx, dot, tok.status_colors().ok, 3.0);
                }
            }
            self.d.label_elided(cx, text, true, 12.0, ink, HAlign::Center, label);
            self.hits.push((hit, seg));
        }
    }
}

/// The fixed header and the clipped, scrolled body can occupy the same coordinates.
fn hit_in(hits: &[(Hit, Rect)], viewport: Rect, p: Vec2d) -> Option<Hit> {
    let in_body = contains(viewport, p);
    hits.iter().rev().find_map(|&(hit, r)| {
        let visible = match hit {
            Hit::Tab(_) | Hit::Enabled => !in_body,
            _ => in_body,
        };
        (visible && contains(r, p)).then_some(hit)
    })
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("")
}

impl Widget for HubAppView {
    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        cx.begin_turtle(walk, self.layout);
        let window = cx.turtle().rect();
        self.draw_all(cx, window);
        cx.end_turtle_with_area(&mut self.area);
        DrawStep::done()
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if self.panel.is_glow_frame(event) {
            self.redraw(cx);
        }
        match event {
            Event::MouseMove(e) => {
                let hot = self.hit_at(e.abs);
                let hub_hot = if self.tab == Tab::Models && contains(self.viewport, e.abs) {
                    self.panel.hover(e.abs)
                } else {
                    self.panel.clear_hover()
                };
                if hot != self.hot || hub_hot {
                    self.hot = hot;
                    self.redraw(cx);
                }
            }
            Event::MouseDown(e) => {
                if self.tab == Tab::Models && contains(self.viewport, e.abs) && self.panel.hit_at_point(e.abs) {
                    if let Some(command) = self.panel.click(e.abs, &self.state.snapshot) {
                        cx.widget_action(self.uid, HubAppAction::Hub(command));
                    }
                    self.redraw(cx);
                    return;
                }
                let hit = self.hit_at(e.abs);
                // a question not answered is dropped by any other click
                if self.confirm.is_some() && !matches!(hit, Some(Hit::ResetConfirm(_) | Hit::ResetCancel(_))) {
                    self.confirm = None;
                    self.redraw(cx);
                }
                let line = |i: usize| self.rows.get(i).cloned();
                let st = &self.state.settings;
                let action = match hit {
                    Some(Hit::Tab(tab)) => {
                        if self.tab != tab {
                            self.open(tab);
                            self.redraw(cx);
                        }
                        return;
                    }
                    Some(Hit::RefreshAll) => HubAppAction::RefreshAll,
                    Some(Hit::Row(i)) => {
                        let line = line(i);
                        self.expanded = if self.expanded == line { None } else { line };
                        self.redraw(cx);
                        return;
                    }
                    Some(Hit::Reset(i)) => {
                        self.confirm = line(i);
                        self.redraw(cx);
                        return;
                    }
                    Some(Hit::ResetCancel(_)) => {
                        self.confirm = None;
                        self.redraw(cx);
                        return;
                    }
                    Some(Hit::ResetConfirm(i)) => {
                        let Some((provider, account)) = line(i).filter(|l| self.confirm.as_ref() == Some(l)) else { return };
                        self.confirm = None;
                        self.redraw(cx);
                        HubAppAction::ResetLimits(provider, account)
                    }
                    Some(Hit::Enabled) => HubAppAction::SetEnabled(!st.enabled),
                    Some(Hit::Service(b)) => HubAppAction::SetService(b, !st.service(b).on),
                    Some(Hit::IdleOff(b, i)) => HubAppAction::SetIdleOff(b, i),
                    Some(Hit::Login) => HubAppAction::SetLogin(!self.state.login.unwrap_or(false)),
                    Some(Hit::Usage) => HubAppAction::SetUsage(!st.usage),
                    Some(Hit::Reconnect(p)) => HubAppAction::Reconnect(p),
                    None => return,
                };
                cx.widget_action(self.uid, action);
            }
            Event::Scroll(e) => {
                let max = (self.content_h - self.view_h).max(0.0);
                let next = (self.scroll + e.scroll.y).clamp(0.0, max);
                if next != self.scroll {
                    self.scroll = next;
                    self.redraw(cx);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_opens_first_and_scrolled_buttons_cannot_cover_the_tabs() {
        assert_eq!(Tab::default(), Tab::Usage);
        assert_eq!(Tab::ALL.map(|(tab, _)| tab), [Tab::Usage, Tab::Services, Tab::Models]);
        let viewport = rect(0.0, 100.0, 500.0, 400.0);
        let hits = [
            (Hit::Tab(Tab::Usage), rect(20.0, 70.0, 150.0, 26.0)),
            (Hit::Row(0), rect(20.0, 50.0, 460.0, 200.0)),
            (Hit::Reset(0), rect(30.0, 88.0, 90.0, 24.0)),
        ];
        assert_eq!(hit_in(&hits, viewport, dvec2(65.0, 90.0)), Some(Hit::Tab(Tab::Usage)));
        assert_eq!(hit_in(&hits, viewport, dvec2(65.0, 98.0)), None);
        assert_eq!(hit_in(&hits, viewport, dvec2(65.0, 105.0)), Some(Hit::Reset(0)));
        assert_eq!(hit_in(&hits, viewport, dvec2(65.0, 180.0)), Some(Hit::Row(0)));
    }
}
