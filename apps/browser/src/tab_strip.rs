//! The tab strip: an authentic Chrome Refresh 2023+ strip (curved active tab
//! with outward concave bottom fillets fused into the toolbar, floating
//! inactive tab hover pills, smart dividers, favicons, smooth title fade-out,
//! circular close & new-tab buttons), with a red dot on a tab whose page uses
//! the camera or microphone and a speaker (crossed when muted) that mutes it.

use crate::loading::DrawTabSpinner;
use crate::tabs::{TabId, TabSummary};
use makepad_widgets::image::DrawImage;
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    // Horizontal right-edge fade mask for overflowing tab titles.
    set_type_default() do #(DrawTabFade::script_shader(vm)) {
        ..mod.draw.DrawQuad
        color: vec4(0.0, 0.0, 0.0, 0.0)
        pixel: fn() {
            let a = smoothstep(0.0, 1.0, self.pos.x) * self.color.a
            return vec4(self.color.rgb * a, a)
        }
    }

    mod.widgets.TabStripBase = #(TabStrip::register_widget(vm))

    mod.widgets.TabStrip = set_type_default() do mod.widgets.TabStripBase{
        width: Fill
        height: Fill

        color_fade_active: mod.browser_theme.toolbar
        color_fade_hover: mod.browser_theme.tab_hover
        color_fade_frame: mod.browser_theme.frame
        color_tab_ground: mod.browser_theme.tab_ground

        // Active tab: rounded top corners + smooth concave outward bottom
        // fillets seamlessly fusing into the toolbar surface below.
        draw_tab_active +: {
            color: uniform(mod.browser_theme.toolbar)
            fillet: uniform(9.0)
            top_radius: uniform(9.5)
            pixel: fn() {
                let p = self.pos * self.rect_size
                let w = self.rect_size.x
                let h = self.rect_size.y
                let f = min(self.fillet, min(w * 0.25, h * 0.5))
                let half_body = max(w * 0.5 - f, 1.0)
                let r = min(self.top_radius, min(half_body, h - f))
                let dx = abs(p.x - w * 0.5)

                // Tab body: rounded top corners, straight vertical sides, open bottom.
                var d_body = dx - half_body
                if p.y < r {
                    let q = vec2(dx - (half_body - r), r - p.y)
                    d_body = length(max(q, vec2(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r
                }

                // Outward bottom fillets: bottom slab minus tangent quarter-circle.
                let d_slab = max(dx - (half_body + f), (h - f) - p.y)
                let d_cut = length(vec2(dx - (half_body + f), p.y - (h - f))) - f
                let d_fillet = max(d_slab, -d_cut)

                let d = min(d_body, d_fillet)
                let px = max(length(dFdx(p)), length(dFdy(p)))
                let alpha = clamp(0.5 - d / max(px, 0.0001), 0.0, 1.0)
                return Pal.premul(vec4(self.color.rgb, self.color.a * alpha))
            }
        }
        // Inactive hovered tab: Chrome Refresh floating rounded pill (8px corners).
        draw_tab_hover +: {
            color: uniform(mod.browser_theme.tab_hover)
            pixel: fn() {
                let sdf = Sdf2d.viewport_px(self.pos * self.rect_size, 0.0)
                sdf.box(0.0, 0.0, self.rect_size.x, self.rect_size.y, 4.0)
                sdf.fill(self.color)
                return sdf.result
            }
        }
        // What an inactive tab and the new-tab glyph stand on over a system
        // title bar (`Palette::title_bar`); not drawn on Chrome's own frame.
        draw_tab_ground +: {
            color: uniform(mod.browser_theme.tab_ground)
            pixel: fn() {
                let sdf = Sdf2d.viewport_px(self.pos * self.rect_size, 0.0)
                sdf.box(0.0, 0.0, self.rect_size.x, self.rect_size.y, 4.0)
                sdf.fill(self.color)
                return sdf.result
            }
        }
        // Circular hover pill behind tab close (×) and new-tab (+) glyphs.
        draw_circle_hover +: {
            color: uniform(mod.browser_theme.tab_btn_hover)
            pixel: fn() {
                let sdf = Sdf2d.viewport_px(self.pos * self.rect_size, 0.0)
                let r = min(self.rect_size.x, self.rect_size.y) * 0.5
                sdf.circle(self.rect_size.x * 0.5, self.rect_size.y * 0.5, r)
                sdf.fill(self.color)
                return sdf.result
            }
        }
        // Subtle vertical divider between adjacent inactive tabs.
        draw_sep +: {
            color: uniform(mod.browser_theme.tab_sep)
            pixel: fn() {
                let sdf = Sdf2d.viewport_px(self.pos * self.rect_size, 0.0)
                sdf.box(0.0, 0.0, self.rect_size.x, self.rect_size.y, 0.5)
                sdf.fill(self.color)
                return sdf.result
            }
        }
        draw_text +: {
            color: mod.browser_theme.tab_text
            text_style: theme.font_regular{font_size: 9.2}
        }
        draw_text_dim +: {
            color: mod.browser_theme.tab_text_inactive
            text_style: theme.font_regular{font_size: 9.2}
        }
        draw_close +: {
            svg: crate_resource("self:resources/icons/close.svg")
            color: mod.browser_theme.tab_icon_inactive
        }
        draw_close_active +: {
            svg: crate_resource("self:resources/icons/close.svg")
            color: mod.browser_theme.tab_text
        }
        draw_plus +: {
            svg: crate_resource("self:resources/icons/plus.svg")
            color: mod.browser_theme.tab_text_inactive
        }
        draw_plus_hover +: {
            svg: crate_resource("self:resources/icons/plus.svg")
            color: mod.browser_theme.tab_text
        }
        draw_globe +: {
            svg: crate_resource("self:resources/icons/globe.svg")
            color: mod.browser_theme.tab_icon_inactive
        }
        draw_globe_active +: {
            svg: crate_resource("self:resources/icons/globe.svg")
            color: mod.browser_theme.tab_text
        }
        // The page uses the camera or microphone: a solid red dot, also on background tabs.
        draw_rec_dot +: {
            color: uniform(#xE5322D)
            pixel: fn() {
                let sdf = Sdf2d.viewport_px(self.pos * self.rect_size, 0.0)
                let r = min(self.rect_size.x, self.rect_size.y) * 0.5
                sdf.circle(self.rect_size.x * 0.5, self.rect_size.y * 0.5, r)
                sdf.fill(self.color)
                return sdf.result
            }
        }
        draw_speaker +: {
            svg: crate_resource("self:resources/icons/speaker.svg")
            color: mod.browser_theme.tab_text_inactive
        }
        draw_speaker_off +: {
            svg: crate_resource("self:resources/icons/speaker_off.svg")
            color: mod.browser_theme.tab_text_inactive
        }
        draw_spinner +: {
            color_active: uniform(mod.browser_theme.omnibox_ring)
            color_inactive: uniform(mod.browser_theme.tab_text_inactive)
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
struct DrawTabFade {
    #[deref]
    draw_super: DrawQuad,
    #[live]
    color: Vec4f,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum TabStripAction {
    #[default]
    None,
    Activate(TabId),
    Close(TabId),
    New,
    /// The tab's speaker was pressed.
    ToggleMute(TabId),
}

#[derive(Clone, Copy, Debug)]
struct TabHit {
    id: TabId,
    rect: Rect,
    close: Rect,
    mute: Rect,
}

#[derive(Script, ScriptHook, Widget)]
pub struct TabStrip {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[layout]
    layout: Layout,
    /// Interactive bounds covering ONLY `[tabs .. +]` so empty space in the
    /// caption bar remains draggable and double-click maximizable via `Window`.
    #[redraw]
    #[rust]
    area: Area,
    #[live]
    draw_tab_active: DrawQuad,
    #[live]
    draw_tab_hover: DrawQuad,
    #[live]
    draw_tab_ground: DrawQuad,
    #[live]
    draw_circle_hover: DrawQuad,
    #[live]
    draw_sep: DrawQuad,
    #[live]
    draw_tab_fade: DrawTabFade,
    #[live]
    draw_text: DrawText,
    #[live]
    draw_text_dim: DrawText,
    #[live]
    draw_close: DrawSvg,
    #[live]
    draw_close_active: DrawSvg,
    #[live]
    draw_plus: DrawSvg,
    #[live]
    draw_plus_hover: DrawSvg,
    #[live]
    draw_globe: DrawSvg,
    #[live]
    draw_globe_active: DrawSvg,
    #[live]
    draw_rec_dot: DrawQuad,
    #[live]
    draw_speaker: DrawSvg,
    #[live]
    draw_speaker_off: DrawSvg,
    #[live]
    draw_spinner: DrawTabSpinner,
    #[live]
    draw_favicon: DrawImage,
    #[live]
    color_fade_active: Vec4f,
    #[live]
    color_fade_hover: Vec4f,
    #[live]
    color_fade_frame: Vec4f,
    #[live]
    color_tab_ground: Vec4f,
    #[rust]
    tabs: Vec<TabSummary>,
    #[rust]
    hits: Vec<TabHit>,
    #[rust]
    plus_rect: Rect,
    #[rust]
    hover_tab: Option<TabId>,
    #[rust]
    hover_close: bool,
    #[rust]
    hover_plus: bool,
    #[rust]
    spinner_frame: NextFrame,
    #[rust]
    spinner_phase: f32,
    #[rust]
    spinner_last_time: Option<f64>,
}

fn tabs_equal(a: &[TabSummary], b: &[TabSummary]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x.id == y.id
                && x.title == y.title
                && x.loading == y.loading
                && x.active == y.active
                && (x.capture, x.speaker, x.muted) == (y.capture, y.speaker, y.muted)
                && x.favicon.as_ref().map(|t| t.texture_id())
                    == y.favicon.as_ref().map(|t| t.texture_id())
        })
}

impl TabStrip {
    const TAB_MAX_WIDTH: f64 = 240.0;
    const TAB_MIN_WIDTH: f64 = 56.0;
    const TOP_GAP: f64 = 7.0;
    const TAB_FILLET: f64 = 9.0;
    const LEFT_PAD: f64 = 10.0;
    const PLUS_SIZE: f64 = 28.0;
    const PLUS_GAP: f64 = 10.0;
    const RIGHT_DRAG_RESERVE: f64 = 48.0;

    pub fn any_loading(&self) -> bool {
        self.tabs.iter().any(|t| t.loading)
    }

    #[cfg(test)]
    pub(crate) fn spinner_state(&self) -> (f32, NextFrame) {
        (self.spinner_phase, self.spinner_frame)
    }

    pub fn set_tabs(&mut self, cx: &mut Cx, tabs: Vec<TabSummary>) {
        let changed = !tabs_equal(&self.tabs, &tabs);
        self.tabs = tabs;
        if self.any_loading() {
            if !cx.next_frame_is_pending(self.spinner_frame) {
                self.spinner_last_time = None;
                self.spinner_frame = cx.new_next_frame();
            }
        } else {
            self.spinner_last_time = None;
            self.spinner_frame = NextFrame::default();
        }
        if changed {
            self.redraw(cx);
        }
    }

    fn hit_at(&self, pos: Vec2d) -> (Option<TabId>, bool, bool) {
        if self.plus_rect.contains(pos) {
            return (None, false, true);
        }
        for hit in &self.hits {
            if hit.rect.contains(pos) {
                return (Some(hit.id), hit.close.contains(pos), false);
            }
        }
        (None, false, false)
    }

    fn update_hover(&mut self, cx: &mut Cx, pos: Option<Vec2d>) {
        let (tab, close, plus) = pos.map(|p| self.hit_at(p)).unwrap_or((None, false, false));
        if tab != self.hover_tab || close != self.hover_close || plus != self.hover_plus {
            self.hover_tab = tab;
            self.hover_close = close;
            self.hover_plus = plus;
            self.redraw(cx);
        }
    }

    fn draw_one_tab(
        &mut self,
        cx: &mut Cx2d,
        tab: &TabSummary,
        rect: Rect,
        hovered: bool,
        show_sep_after: bool,
    ) -> (Rect, Rect) {
        let x = rect.pos.x;
        let y = rect.pos.y;
        let tab_width = rect.size.x;
        let tab_height = rect.size.y;

        // Shared vertical baseline for icons, titles, and close buttons across
        // active and inactive tabs so switching tabs never shifts content.
        let content_y = y + 2.0;
        let content_h = (tab_height - 5.0).max(16.0);

        if tab.active {
            let fillet = Self::TAB_FILLET;
            self.draw_tab_active.draw_abs(
                cx,
                Rect {
                    pos: dvec2(x - fillet, y),
                    size: dvec2(tab_width + fillet * 2.0, tab_height),
                },
            );
        } else {
            // Floating rounded pill inset slightly from edges and 4px above toolbar.
            let pill = Rect {
                pos: dvec2(x + 2.0, content_y),
                size: dvec2((tab_width - 4.0).max(1.0), content_h),
            };
            if hovered {
                self.draw_tab_hover.draw_abs(cx, pill);
            } else if self.color_tab_ground.w > 0.0 {
                self.draw_tab_ground.draw_abs(cx, pill);
            }
            if show_sep_after {
                let sep_h = 16.0;
                self.draw_sep.draw_abs(
                    cx,
                    Rect {
                        pos: dvec2(x + tab_width - 0.75, content_y + (content_h - sep_h) * 0.5),
                        size: dvec2(1.5, sep_h),
                    },
                );
            }
        }

        let wide = tab_width >= 100.0;
        let show_close = tab.active || hovered || wide;
        let icon_size = 15.0;
        let icon_y = content_y + (content_h - icon_size) * 0.5;
        let mut text_x = x + 12.0;
        if tab_width >= 72.0 {
            let icon_rect = Rect {
                pos: dvec2(x + 11.0, icon_y),
                size: dvec2(icon_size, icon_size),
            };
            if tab.loading {
                self.draw_spinner.phase = self.spinner_phase;
                self.draw_spinner.active = if tab.active { 1.0 } else { 0.0 };
                self.draw_spinner.draw_abs(cx, icon_rect);
            } else {
                match &tab.favicon {
                    Some(favicon) => {
                        self.draw_favicon.draw_vars.set_texture(0, favicon);
                        self.draw_favicon.draw_abs(cx, icon_rect);
                    }
                    None if tab.active => {
                        self.draw_globe_active.draw_abs(cx, icon_rect);
                    }
                    None => {
                        self.draw_globe.draw_abs(cx, icon_rect);
                    }
                }
            }
            text_x = x + 11.0 + icon_size + 8.0;
        }

        let close_size = 18.0;
        let close_rect = Rect {
            pos: dvec2(
                x + tab_width - close_size - 7.0,
                content_y + (content_h - close_size) * 0.5,
            ),
            size: dvec2(close_size, close_size),
        };
        let mut text_right = if show_close {
            close_rect.pos.x - 4.0
        } else {
            x + tab_width - 10.0
        };
        // Right of the title: the speaker (press to mute), then the red capture dot.
        let mut mute_rect = Rect::default();
        if tab.speaker && tab_width >= 72.0 {
            let size = 14.0;
            mute_rect = Rect { pos: dvec2(text_right - size - 2.0, content_y + (content_h - size) * 0.5), size: dvec2(size + 4.0, size) };
            let glyph = Rect { pos: mute_rect.pos + dvec2(2.0, 0.0), size: dvec2(size, size) };
            if tab.muted { self.draw_speaker_off.draw_abs(cx, glyph); } else { self.draw_speaker.draw_abs(cx, glyph); }
            text_right = mute_rect.pos.x - 2.0;
        }
        if tab.capture.camera_active || tab.capture.mic_active {
            let size = 8.0;
            text_right -= size + 4.0;
            self.draw_rec_dot.draw_abs(cx, Rect { pos: dvec2(text_right + 2.0, content_y + (content_h - size) * 0.5), size: dvec2(size, size) });
        }
        let text_width = (text_right - text_x).max(0.0);
        if text_width > 4.0 {
            let title = if tab.loading && tab.title.is_empty() {
                "Loading…".to_string()
            } else {
                tab.title.clone()
            };
            let title_w = if tab.active {
                self.draw_text
                    .prepare_single_line_run(cx, &title)
                    .map(|r| r.width_in_lpxs as f64)
                    .unwrap_or(0.0)
            } else {
                self.draw_text_dim
                    .prepare_single_line_run(cx, &title)
                    .map(|r| r.width_in_lpxs as f64)
                    .unwrap_or(0.0)
            };
            cx.begin_turtle(
                Walk {
                    abs_pos: Some(dvec2(text_x, content_y)),
                    width: Size::Fixed(text_width),
                    height: Size::Fixed(content_h),
                    ..Walk::default()
                },
                Layout {
                    clip_x: true,
                    clip_y: true,
                    align: Align { x: 0.0, y: 0.5 },
                    ..Layout::default()
                },
            );
            if tab.active {
                self.draw_text
                    .draw_walk(cx, Walk::fit(), Align::default(), &title);
            } else {
                self.draw_text_dim
                    .draw_walk(cx, Walk::fit(), Align::default(), &title);
            }
            cx.end_turtle();

            // Smooth Chrome-style right fade when the title overflows.
            if title_w > text_width {
                let fade_w = 18.0_f64.min(text_width);
                self.draw_tab_fade.color = if tab.active {
                    self.color_fade_active
                } else if hovered {
                    self.color_fade_hover
                } else if self.color_tab_ground.w > 0.0 {
                    self.color_tab_ground
                } else {
                    self.color_fade_frame
                };
                self.draw_tab_fade.draw_abs(
                    cx,
                    Rect {
                        pos: dvec2(text_right - fade_w, content_y),
                        size: dvec2(fade_w, content_h),
                    },
                );
            }
        }

        if show_close {
            if hovered && self.hover_close {
                self.draw_circle_hover.draw_abs(cx, close_rect);
            }
            let glyph_pad = 4.5;
            let glyph = Rect {
                pos: close_rect.pos + dvec2(glyph_pad, glyph_pad),
                size: dvec2(close_size - glyph_pad * 2.0, close_size - glyph_pad * 2.0),
            };
            if tab.active || (hovered && self.hover_close) {
                self.draw_close_active.draw_abs(cx, glyph);
            } else {
                self.draw_close.draw_abs(cx, glyph);
            }
            (close_rect, mute_rect)
        } else {
            (Rect::default(), mute_rect)
        }
    }
}

impl Widget for TabStrip {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if let Some(ne) = self.spinner_frame.is_event(event) {
            if self.any_loading() {
                let dt = self
                    .spinner_last_time
                    .map(|prev| (ne.time - prev).clamp(0.0, 0.1))
                    .unwrap_or(1.0 / 60.0);
                self.spinner_last_time = Some(ne.time);
                self.spinner_phase = (self.spinner_phase + dt as f32) % 1000.0;
                self.spinner_frame = cx.new_next_frame();
                self.redraw(cx);
            } else {
                self.spinner_last_time = None;
                self.spinner_frame = NextFrame::default();
            }
        }
        match event.hits(cx, self.area) {
            Hit::FingerDown(fe) => {
                if let Some(hit) = self.hits.iter().find(|h| h.mute.contains(fe.abs)) {
                    cx.widget_action(self.uid, TabStripAction::ToggleMute(hit.id));
                    return;
                }
                let (tab, close, plus) = self.hit_at(fe.abs);
                let middle = fe.mouse_button().map(|b| b.is_middle()).unwrap_or(false);
                if plus {
                    cx.widget_action(self.uid, TabStripAction::New);
                } else if let Some(id) = tab {
                    if close || middle {
                        cx.widget_action(self.uid, TabStripAction::Close(id));
                    } else {
                        cx.widget_action(self.uid, TabStripAction::Activate(id));
                    }
                }
            }
            Hit::FingerHoverIn(fe) | Hit::FingerHoverOver(fe) => {
                cx.set_cursor(MouseCursor::Default);
                self.update_hover(cx, Some(fe.abs));
            }
            Hit::FingerMove(fe) => {
                self.update_hover(cx, Some(fe.abs));
            }
            Hit::FingerHoverOut(_) => {
                self.update_hover(cx, None);
            }
            _ => {}
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        cx.begin_turtle(walk, self.layout);
        let strip = cx.turtle().rect();
        self.hits.clear();

        let available = (strip.size.x
            - Self::LEFT_PAD
            - Self::PLUS_GAP
            - Self::PLUS_SIZE
            - Self::RIGHT_DRAG_RESERVE)
            .max(0.0);
        // The one rule that makes a strip read as tabs is shared with the
        // library's own strip rather than kept as a second copy here: this
        // chrome is where it was written, and `tab_width_for` is where it
        // now lives, with the tests.
        let tab_width = tab_width_for(
            self.tabs.len(),
            available,
            Self::TAB_MAX_WIDTH,
            Self::TAB_MIN_WIDTH,
        );
        let tab_height = (strip.size.y - Self::TOP_GAP).max(16.0);
        let tabs_left = strip.pos.x + Self::LEFT_PAD;
        let y = strip.pos.y + Self::TOP_GAP;

        let tabs = self.tabs.clone();
        let mut active_slot: Option<(usize, Rect)> = None;
        let mut hits = vec![
            TabHit {
                id: TabId(0),
                rect: Rect::default(),
                close: Rect::default(),
                mute: Rect::default(),
            };
            tabs.len()
        ];

        // Pass 1: draw all inactive tabs and their dividers.
        for (i, tab) in tabs.iter().enumerate() {
            let rect = Rect {
                pos: dvec2(tabs_left + i as f64 * tab_width, y),
                size: dvec2(tab_width, tab_height),
            };
            if tab.active {
                active_slot = Some((i, rect));
                continue;
            }
            let hovered = self.hover_tab == Some(tab.id);
            let next_active = tabs.get(i + 1).map(|t| t.active).unwrap_or(false);
            let next_hovered = tabs
                .get(i + 1)
                .map(|t| self.hover_tab == Some(t.id))
                .unwrap_or(false);
            // Hide divider adjacent to the active tab or any hovered tab.
            let show_sep = !hovered && !next_active && !next_hovered;
            let (close, mute) = self.draw_one_tab(cx, tab, rect, hovered, show_sep);
            hits[i] = TabHit {
                id: tab.id,
                rect,
                close,
                mute,
            };
        }

        // Pass 2: draw the active tab on top so its outward concave bottom
        // fillets layer cleanly above neighbouring tabs.
        if let Some((i, rect)) = active_slot {
            let tab = &tabs[i];
            let hovered = self.hover_tab == Some(tab.id);
            let (close, mute) = self.draw_one_tab(cx, tab, rect, hovered, false);
            hits[i] = TabHit {
                id: tab.id,
                rect,
                close,
                mute,
            };
        }
        self.hits = hits;

        // Pass 3: circular new-tab "+" button on the same content baseline.
        let tabs_right = tabs_left + tabs.len() as f64 * tab_width;
        let content_y = y + 2.0;
        let content_h = (tab_height - 5.0).max(16.0);
        let plus_rect = Rect {
            pos: dvec2(
                tabs_right + Self::PLUS_GAP,
                content_y + (content_h - Self::PLUS_SIZE) * 0.5,
            ),
            size: dvec2(Self::PLUS_SIZE, Self::PLUS_SIZE),
        };
        if self.color_tab_ground.w > 0.0 {
            self.draw_tab_ground.draw_abs(cx, plus_rect);
        }
        if self.hover_plus {
            self.draw_circle_hover.draw_abs(cx, plus_rect);
        }
        let plus_glyph = Rect {
            pos: plus_rect.pos + dvec2(7.0, 7.0),
            size: dvec2(Self::PLUS_SIZE - 14.0, Self::PLUS_SIZE - 14.0),
        };
        if self.hover_plus {
            self.draw_plus_hover.draw_abs(cx, plus_glyph);
        } else {
            self.draw_plus.draw_abs(cx, plus_glyph);
        }
        self.plus_rect = plus_rect;

        // Record ONLY the interactive `[tabs .. +]` region as this widget's
        // area so `Window::caption_app_rects` leaves empty space to the right
        // of `+` and the top frame strip draggable / double-click zoomable.
        let interactive_left = if tabs.is_empty() { plus_rect.pos.x } else { tabs_left };
        let interactive_right = plus_rect.pos.x + plus_rect.size.x;
        let interactive_rect = Rect {
            pos: dvec2(interactive_left, y),
            size: dvec2((interactive_right - interactive_left).max(1.0), tab_height),
        };
        cx.begin_turtle(Walk::abs_rect(interactive_rect), Layout::default());
        cx.end_turtle_with_area(&mut self.area);

        cx.end_turtle();
        DrawStep::done()
    }
}
