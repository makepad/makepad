//! The browser toolbar: circular nav buttons, the recessed pill omnibox with
//! its 2px focus ring, page-info chip and site chips (3D, audio, the red
//! camera/microphone pill, the zoom badge), the bookmark star, the rounded ⋮
//! popover menu, and the status bar. The tab strip above it is `crate::tab_strip`.

pub use crate::console::{format_ops, ConsoleLogView};
pub use crate::tab_strip::{TabStrip, TabStripAction};
use makepad_widgets::*;
use std::collections::HashMap;
use std::hash::BuildHasher;

#[path = "omnibox_security.rs"]
pub(crate) mod security;

/// The input remains the focus and action target. Filter paste before it
/// enters undo history, and format programmatic addresses before painting.
#[derive(Script, ScriptHook, Widget)]
pub struct AddressField {
    #[source] source: ScriptObjectRef,
    #[deref] view: View,
    #[rust] shown: security::Address,
}

impl Widget for AddressField {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        let filtered;
        let event = match event {
            Event::TextInput(input) if input.was_paste => {
                let mut input = input.clone();
                input.input = security::paste(&input.input);
                if let Some(state) = &mut input.full_state_sync {
                    state.text = security::paste(&state.text);
                }
                filtered = Event::TextInput(input);
                &filtered
            }
            Event::TextRangeReplace(input) => {
                let mut input = input.clone();
                input.text = security::paste(&input.text);
                filtered = Event::TextRangeReplace(input);
                &filtered
            }
            _ => event,
        };
        self.view.handle_event(cx, event, scope);
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        let input = self.view.text_input(cx, ids!(omnibox));
        let warning = self.view.widget(cx, ids!(address_warning));
        let focused = !input.area().is_empty() && cx.has_key_focus(input.area());
        if !focused {
            let text = input.text();
            if text != self.shown.text {
                self.shown = security::display(&text);
                if self.shown.text != text { input.set_text(cx, &self.shown.text); }
                warning.set_text(cx, self.shown.warning);
            }
        }
        let visible = !focused && !self.shown.warning.is_empty();
        if warning.visible() != visible { warning.set_visible(cx, visible); }
        self.view.draw_walk(cx, scope, walk)
    }
}

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.AddressField = set_type_default() do #(AddressField::register_widget(vm)){}

    // Circular Chrome toolbar icon button (30x30 with smooth hover/press disc).
    let MpToolButton = ButtonFlatterIcon{
        width: 30
        height: 30
        padding: Inset{left: 0 right: 0 top: 0 bottom: 0}
        margin: Inset{left: 0 right: 0 top: 1 bottom: 0}
        align: Align{x: 0.5 y: 0.5}
        icon_walk: Walk{width: 16 height: 16}
        draw_icon +: {
            color: mod.browser_theme.toolbar_icon
        }
        draw_bg +: {
            border_radius: 15.0
            border_size: 0.0
            color: #00000000
            color_hover: mod.browser_theme.btn_hover
            color_down: mod.browser_theme.btn_down
            color_focus: #00000000
        }
    }

    mod.widgets.MpToolButton = MpToolButton

    mod.widgets.MpStarButton = MpToolButton{
        width: 26
        height: 26
        margin: Inset{top: 3 bottom: 0 left: 0 right: 0}
        icon_walk: Walk{width: 15 height: 15}
        draw_bg +: {
            border_radius: 13.0
        }
        draw_icon +: {
            svg: crate_resource("self:resources/icons/star.svg")
            color: mod.browser_theme.toolbar_icon_muted
        }
    }

    // Subtle 1px divider for the ⋮ popover menu.
    mod.widgets.MpMenuDivider = SolidView{
        width: Fill
        height: 9
        draw_bg +: {
            color: uniform(mod.browser_theme.menu_divider)
            pixel: fn() {
                let p = self.pos * self.rect_size
                let cy = floor(self.rect_size.y * 0.5)
                if p.y >= cy && p.y < cy + 1.0 {
                    return Pal.premul(self.color)
                }
                return vec4(0.0, 0.0, 0.0, 0.0)
            }
        }
    }

    mod.widgets.MpHoverLayer = View{
        width: Fill height: Fill flow: Overlay align: Align{x: 0.0 y: 1.0} new_batch: true
        hover_pill := RoundedView{
            visible: false width: Fit height: 22 align: Align{y: 0.5}
            padding: Inset{left: 8 right: 8} margin: Inset{left: 4 bottom: 3}
            draw_bg +: {color: mod.browser_theme.status_bg border_radius: 6}
            hover_url := Label{
                max_lines: 1 text_overflow: TextOverflow.Ellipsis
                draw_text +: {color: mod.browser_theme.tab_text text_style: theme.font_regular{font_size: 9}}
            }
        }
        // Live captions.
        caption_bar := View{
            visible: false
            width: Fill height: Fill
            align: Align{x: 0.5 y: 1.0}
            padding: Inset{left: 24 right: 24 bottom: 32}
            RoundedView{
                width: Fit height: Fit
                align: Align{x: 0.5 y: 0.5}
                padding: Inset{left: 14 right: 14 top: 8 bottom: 8}
                draw_bg +: {color: #x101115ed border_radius: 7.0}
                caption_text := Label{
                    max_lines: 2 text_overflow: TextOverflow.Ellipsis
                    draw_text +: {color: #fff text_style: theme.font_regular{font_size: 14}}
                }
            }
        }
    }

    // Sleek Chrome-style bottom status bar with subtle top hairline.
    mod.widgets.MpStatusBar = SolidView{
        width: Fill
        height: 22
        flow: Right
        align: Align{x: 0.0 y: 0.5}
        padding: Inset{left: 10 right: 10 top: 1 bottom: 0}
        spacing: 10
        draw_bg +: {
            alpha_blend: false
            color: uniform(mod.browser_theme.status_bg)
            border_color: uniform(mod.browser_theme.status_border)
            pixel: fn() {
                let p = self.pos * self.rect_size
                if p.y < 1.0 {
                    return Pal.premul(self.border_color)
                }
                return Pal.premul(self.color)
            }
        }
        status_left := Label{
            width: Fill
            height: Fit
            padding: Inset{}
            margin: Inset{}
            max_lines: 1
            text_overflow: TextOverflow.Ellipsis
            text: ""
            draw_text +: {
                color: mod.browser_theme.tab_text_inactive
                text_style: theme.font_regular{font_size: 8.5}
            }
        }
        console_btn := ButtonFlatter{
            text: "DevTools · 0 err"
            height: 18
            padding: Inset{left: 8 right: 8 top: 0 bottom: 0}
            margin: Inset{}
            draw_text +: {
                color: mod.browser_theme.tab_text_inactive
                color_hover: mod.browser_theme.tab_text
                text_style: theme.font_regular{font_size: 8.5}
            }
            draw_bg +: {
                border_radius: 9.0
                border_size: 0.0
                color: #00000000
                color_hover: mod.browser_theme.btn_hover
                color_down: mod.browser_theme.btn_down
                color_focus: #00000000
            }
        }
        status_right := Label{
            width: Fit
            height: Fit
            padding: Inset{}
            margin: Inset{}
            text: ""
            draw_text +: {
                color: mod.browser_theme.tab_text_inactive
                text_style: theme.font_regular{font_size: 8.5}
            }
        }
    }

    // A row of the Chrome ⋮ popover menu.
    mod.widgets.MpMenuItem = ButtonFlatter{
        width: Fill
        height: 32
        align: Align{x: 0.0 y: 0.5}
        padding: Inset{left: 16 right: 16 top: 0 bottom: 0}
        margin: Inset{}
        draw_text +: {
            color: mod.browser_theme.tab_text
            color_hover: mod.browser_theme.tab_text
            text_style: theme.font_regular{font_size: 9.8}
        }
        draw_bg +: {
            border_radius: 0.0
            border_size: 0.0
            color: #00000000
            color_hover: mod.browser_theme.menu_hover
            color_down: mod.browser_theme.menu_down
            color_focus: #00000000
        }
    }

    // The Chrome ⋮ popover menu card, anchored below the toolbar menu button by the app.
    mod.widgets.MpMenuCard = RoundedShadowView{
        visible: false
        width: 248
        height: Fit
        flow: Down
        padding: Inset{top: 6 bottom: 6 left: 0 right: 0}
        draw_bg +: {
            color: mod.browser_theme.menu_bg
            border_radius: 5.0
            border_size: 1.0
            border_color: mod.browser_theme.menu_border
            shadow_color: mod.browser_theme.menu_shadow
            shadow_radius: 16.0
            shadow_offset: vec2(0.0, 4.0)
        }
        menu_new_tab := MpMenuItem{text: "New tab"}
        menu_close_tab := MpMenuItem{text: "Close tab"}
        menu_reload := MpMenuItem{text: "Reload"}
        menu_history := MpMenuItem{text: "History"}
        menu_clear_history := MpMenuItem{text: "Clear browsing history" visible: false}
        menu_downloads := MpMenuItem{text: "Downloads"}
        menu_print := MpMenuItem{text: "Print to PDF"}
        menu_toggle_3d := MpMenuItem{text: "3D graphics" visible: false}
        menu_toggle_audio := MpMenuItem{text: "WebAudio" visible: false}
        menu_mute_tab := MpMenuItem{text: "Mute tab" visible: false}
        menu_media_reset := MpMenuItem{text: "Reset camera & microphone" visible: false}
        // The newest bookmarks, and a page with all of them (crate::bookmarks).
        menu_bookmarks_divider := MpMenuDivider{visible: false}
        bookmark_list := BookmarkList{}
        menu_bookmarks_all := MpMenuItem{text: "All bookmarks" visible: false}
        MpMenuDivider{}
        menu_native_showcase := MpMenuItem{text: "Native test page"}
        menu_console := MpMenuItem{text: "DevTools"}
        menu_gpu := MpMenuItem{text: "chrome://gpu"}
        MpMenuDivider{}
        // Smooth scrolling, the FPS graph, WebGL, WebGPU and WebAudio (crate::settings_page).
        menu_settings := MpMenuItem{text: "Settings"}
        menu_about := MpMenuItem{text: "About browser"}
    }

    // No `align y: 0.5` anywhere on the omnibox's ancestry: Makepad applies
    // such alignment as a deferred shift that moves walked content (text)
    // but not `draw_abs` quads — the TextInput's caret and selection would
    // end up above the field and clipped. Heights and paddings centre
    // everything explicitly instead (all centres sit at y = 22px in this 44px bar).
    mod.widgets.MpToolbar = SolidView{
        width: Fill
        height: 44
        flow: Right
        align: Align{x: 0.0 y: 0.0}
        padding: Inset{left: 8 right: 8 top: 6 bottom: 6}
        spacing: 2
        draw_bg +: {
            alpha_blend: false
            color: uniform(mod.browser_theme.toolbar)
            border_color: uniform(mod.browser_theme.toolbar_border)
            pixel: fn() {
                let p = self.pos * self.rect_size
                if p.y >= self.rect_size.y - 1.0 {
                    return Pal.premul(self.border_color)
                }
                return Pal.premul(self.color)
            }
        }

        back_btn := MpToolButton{
            draw_icon.svg: crate_resource("self:resources/icons/back.svg")
        }
        forward_btn := MpToolButton{
            draw_icon.svg: crate_resource("self:resources/icons/forward.svg")
        }
        reload_btn := MpToolButton{
            draw_icon.svg: crate_resource("self:resources/icons/reload.svg")
        }
        stop_btn := MpToolButton{
            visible: false
            icon_walk: Walk{width: 14 height: 14}
            draw_icon.svg: crate_resource("self:resources/icons/close.svg")
        }

        View{width: 6 height: Fit}

        // Chrome Refresh full-pill omnibox (32px tall, 16px pill radius,
        // subtle hover tint, crisp 2px blue focus ring when focused).
        omnibox_frame := SolidView{
            width: Fill
            height: 32
            flow: Right
            align: Align{x: 0.0 y: 0.0}
            padding: Inset{left: 4 right: 4 top: 0 bottom: 0}
            spacing: 4
            draw_bg +: {
                focused: instance(0.0)
                hovered: instance(0.0)
                color: uniform(mod.browser_theme.omnibox_bg)
                color_hover: uniform(mod.browser_theme.omnibox_bg_hover)
                color_focus: uniform(mod.browser_theme.omnibox_bg_focus)
                border_color_focus: uniform(mod.browser_theme.omnibox_ring)
                pixel: fn() {
                    let sdf = Sdf2d.viewport_px(self.pos * self.rect_size, 0.0)
                    let w = self.rect_size.x
                    let h = self.rect_size.y
                    // Most of the pill is clear of its edge and ring.
                    let inside = min(min(sdf.pos.x, w - sdf.pos.x) - h * 0.5, min(sdf.pos.y, h - sdf.pos.y) - 4.0)
                    if inside > 0.0 {
                        if self.focused > 0.5 { return Pal.premul(self.color_focus) }
                        return Pal.premul(mix(self.color, self.color_hover, self.hovered))
                    }
                    if self.focused > 0.5 {
                        // Inset 1px with stroke half-width 1.0 -> exact 2px ring inside pill bounds.
                        sdf.box(1.0, 1.0, w - 2.0, h - 2.0, (h - 2.0) * 0.25)
                        sdf.fill_keep(self.color_focus)
                        sdf.stroke(self.border_color_focus, 1.0)
                    } else {
                        let bg = mix(self.color, self.color_hover, self.hovered)
                        sdf.box(0.0, 0.0, w, h, h * 0.25)
                        sdf.fill(bg)
                    }
                    return sdf.result
                }
            }
            // Left circular page-info / search badge chip (24x24).
            omnibox_badge := SolidView{
                width: 24
                height: 24
                margin: Inset{top: 4 bottom: 0 left: 0 right: 2}
                align: Align{x: 0.5 y: 0.5}
                draw_bg +: {
                    focused: instance(0.0)
                    color: uniform(mod.browser_theme.omnibox_chip_bg)
                    color_focus: uniform(mod.browser_theme.omnibox_chip_bg_focus)
                    pixel: fn() {
                        let sdf = Sdf2d.viewport_px(self.pos * self.rect_size, 0.0)
                        let r = min(self.rect_size.x, self.rect_size.y) * 0.5
                        sdf.circle(self.rect_size.x * 0.5, self.rect_size.y * 0.5, r)
                        sdf.fill(mix(self.color, self.color_focus, self.focused))
                        return sdf.result
                    }
                }
                omnibox_icon_page := Icon{
                    visible: false
                    icon_walk: Walk{width: 14 height: 14}
                    draw_icon +: {
                        svg: crate_resource("self:resources/icons/tune.svg")
                        color: mod.browser_theme.toolbar_icon
                    }
                }
                omnibox_icon_search := Icon{
                    visible: true
                    icon_walk: Walk{width: 13 height: 13}
                    draw_icon +: {
                        svg: crate_resource("self:resources/icons/search.svg")
                        color: mod.browser_theme.toolbar_icon_muted
                    }
                }
            }
            address_field := mod.widgets.AddressField{
                width: Fill height: 32 flow: Right
                // The tip says what the icon warns of; a press opens the site card, as on the chip.
                address_warning := Tip{
                    visible: false
                    View{
                        width: 22 height: 32 align: Align{x: 0.5 y: 0.5}
                        cursor: MouseCursor.Hand
                        a11y_name: "Address warning"
                        // A triangle's weight is low in its box: 1pt up puts it level with the chip's icon.
                        Icon{
                            margin: Inset{bottom: 2}
                            icon_walk: Walk{width: 15 height: 15}
                            draw_icon +: {
                                svg: crate_resource("self:resources/icons/not_secure.svg")
                                color: mod.browser_theme.omnibox_warning
                            }
                        }
                    }
                }
                omnibox := TextInputFlat{
                    width: Fill
                    height: 32
                    empty_text: "Search Google or type a URL"
                    // The line box is 16.8pt for this font size; text reads as
                    // centred by its x-height, not its full ink box, so 1pt
                    // less on top puts the x-height middle on the field's
                    // middle, level with the badge chip and the star.
                    padding: Inset{left: 2 right: 4 top: 6.6 bottom: 8.6}
                    margin: Inset{left: 0 right: 0 top: 0 bottom: 0}
                    draw_bg +: {
                        border_radius: 0.0
                        border_size: 0.0
                        color: #00000000
                        color_hover: #00000000
                        color_focus: #00000000
                        color_down: #00000000
                        color_empty: #00000000
                        border_color: #00000000
                        border_color_hover: #00000000
                        border_color_focus: #00000000
                        border_color_down: #00000000
                        border_color_empty: #00000000
                    }
                    draw_selection +: {
                        color: mod.browser_theme.omnibox_selection
                        color_hover: mod.browser_theme.omnibox_selection
                        color_focus: mod.browser_theme.omnibox_selection
                        color_down: mod.browser_theme.omnibox_selection
                    }
                    draw_cursor +: {
                        color: mod.browser_theme.omnibox_cursor
                    }
                    draw_text +: {
                        color: mod.browser_theme.omnibox_text
                        color_hover: mod.browser_theme.omnibox_text
                        color_focus: mod.browser_theme.omnibox_text
                        color_empty: mod.browser_theme.omnibox_placeholder
                        color_empty_hover: mod.browser_theme.omnibox_placeholder
                        text_style: theme.font_regular{
                            font_size: 10.5
                        }
                    }
                }
            }
            // The page's camera / microphone in use (red, with Stop) and its sound (crate::media_ui).
            media_capture_pill := MediaCapturePill{}
            audio_chip := MediaAudioChip{}
            // The 3D pill: shown once the page asks for WebGL/WebGPU (crate::gpu_ui).
            gpu_3d_chip := ButtonFlatter{visible: false width: Fit height: 22 margin: Inset{top: 5} padding: Inset{left: 9 right: 9} text: "3D off"
                draw_text +: {color: mod.browser_theme.toolbar_icon color_hover: mod.browser_theme.tab_text text_style: theme.font_regular{font_size: 8.5}}
                draw_bg +: {border_radius: 11.0 border_size: 0.0 color: mod.browser_theme.omnibox_chip_bg color_hover: mod.browser_theme.omnibox_chip_hover color_down: mod.browser_theme.omnibox_chip_hover color_focus: mod.browser_theme.omnibox_chip_bg}}
            // The page zoom when it is not 100% (crate::zoom); a press resets it.
            zoom_chip := ButtonFlatter{visible: false width: Fit height: 22 margin: Inset{top: 5} padding: Inset{left: 9 right: 9} text: "100%"
                draw_text +: {color: mod.browser_theme.toolbar_icon color_hover: mod.browser_theme.tab_text text_style: theme.font_regular{font_size: 8.5}}
                draw_bg +: {border_radius: 11.0 border_size: 0.0 color: mod.browser_theme.omnibox_chip_bg color_hover: mod.browser_theme.omnibox_chip_hover color_down: mod.browser_theme.omnibox_chip_hover color_focus: mod.browser_theme.omnibox_chip_bg}}
            // The bookmark star: outlined, or filled in the accent while the page is bookmarked (crate::bookmarks).
            star_btn := MpStarButton{}
            star_on_btn := MpStarButton{
                visible: false
                draw_icon +: {
                    svg: crate_resource("self:resources/icons/star_filled.svg")
                    color: mod.browser_theme.omnibox_ring
                }
            }
        }

        View{width: 6 height: Fit}

        toolbar_downloads := MpToolButton{
            a11y_name: "Downloads"
            draw_bg +: {
                ink: uniform(mod.browser_theme.toolbar_icon)
                accent: uniform(mod.browser_theme.omnibox_ring)
                sweep: instance(0.0)
                turn: instance(0.0)
                bounce: instance(0.0)
                opened: instance(0.0)
                pixel: fn() {
                    let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                    let c = self.rect_size * 0.5
                    sdf.circle(c.x, c.y, 14.5)
                    sdf.fill(mix(mix(self.color, self.color_hover, max(self.opened, self.hover)), self.color_down, self.down))
                    let busy = step(0.001, self.sweep)
                    if self.sweep > 0.0 {
                        sdf.circle(c.x, c.y, 11.5)
                        sdf.stroke(vec4(self.accent.rgb, 0.24), 1.0)
                        let start = PI + self.turn * 2.0 * PI
                        sdf.arc_round_caps(c.x, c.y, 11.5, start, start + self.sweep * 2.0 * PI, 2.0)
                        sdf.fill(self.accent)
                    }
                    let color = mix(self.ink, self.accent, max(self.opened, busy))
                    let y = c.y + self.bounce
                    sdf.move_to(c.x, y - 6.0)
                    sdf.line_to(c.x, y + 2.5)
                    sdf.move_to(c.x - 3.8, y - 1.0)
                    sdf.line_to(c.x, y + 2.8)
                    sdf.line_to(c.x + 3.8, y - 1.0)
                    sdf.move_to(c.x - 5.5, y + 6.0)
                    sdf.line_to(c.x + 5.5, y + 6.0)
                    sdf.stroke(color, 0.9)
                    return sdf.result
                }
            }
        }
        menu_btn := MpToolButton{
            draw_icon.svg: crate_resource("self:resources/icons/menu.svg")
        }
    }
}

// Keep the friendly address across back/forward. Only documents generated by this
// browser receive an alias. A fingerprint avoids retaining a copy of every old page.
#[derive(Default)]
pub(crate) struct ProfilePages(HashMap<u64, &'static str>);

impl ProfilePages {
    pub(crate) fn remember(&mut self, data: &str, alias: &'static str) {
        self.0.insert(self.0.hasher().hash_one(data), alias);
    }

    pub(crate) fn alias(&self, url: &str) -> Option<&'static str> {
        if self.0.is_empty() || !url.starts_with(crate::history_store::PROFILE_DATA_PREFIX) { return None }
        self.0.get(&self.0.hasher().hash_one(url)).copied()
    }
}

impl crate::App {
    /// The pill with the address under the pointer, and nothing else of the chrome.
    pub(crate) fn refresh_hover_pill(&mut self, cx: &mut Cx) {
        let hovered = self.with_webview(cx, |_, wv| wv.active_hovered_url().map(str::to_owned)).flatten();
        self.show_hover_label(cx, hovered.as_deref());
    }

    fn show_hover_label(&mut self, cx: &mut Cx, hovered: Option<&str>) {
        let hover = hovered.map(|url| crate::native_chrome_ux::hover_label(&security::status(url))).unwrap_or_default();
        if hover != self.last_hover_label {
            self.ui.view(cx, ids!(hover_pill)).set_visible(cx, !hover.is_empty());
            self.ui.label(cx, ids!(hover_url)).set_text(cx, &hover);
            self.last_hover_label = hover;
        }
    }

    /// The status line: the address under the pointer or what is loading, and
    /// the engine with the page's numbers.
    pub(crate) fn refresh_status_only(&mut self, cx: &mut Cx) {
        let info = self.with_webview(cx, |_, view| view.active_status_info()).unwrap_or_default();
        self.refresh_status(cx, &info);
        if self.devtools_open { self.refresh_devtools(cx); }
    }

    pub(crate) fn refresh_status(&mut self, cx: &mut Cx, info: &crate::webview::ActiveInfo) {
        self.show_hover_label(cx, info.hovered_url.as_deref());
        let left = if let Some(status) = &info.site_status {
            status.clone()
        } else if !self.print_status.is_empty() {
            self.print_status.to_string()
        } else if info.loading {
            format!("Loading {}", security::status(&self.shown_url).chars().take(300).collect::<String>()).trim_end().to_owned()
        } else { String::new() };
        let right = match info.stats {
            Some(stats) => format!(
                "{} · {} DOM · {} boxes · {} items · {} JS ops · {} err · {} ms",
                info.engine_label, stats.dom_nodes, stats.layout_boxes, stats.display_items, format_ops(stats.js_ops), stats.js_errors, stats.load_ms
            ),
            None => info.engine_label.to_string(),
        };
        let native = info.stats.is_some();
        if self.last_native_ui != Some(native) {
            self.last_native_ui = Some(native);
            self.ui.widget(cx, ids!(console_btn)).set_visible(cx, native);
            self.ui.widget(cx, ids!(menu_console)).set_visible(cx, native);
        }
        if let Some(stats) = info.stats {
            let text = format!("DevTools · {} err", stats.js_errors);
            if text != self.last_console_btn_text {
                self.last_console_btn_text = text.clone();
                self.ui.button(cx, ids!(console_btn)).set_text(cx, &text);
            }
        }
        if left != self.last_status_left {
            self.last_status_left = left.clone();
            self.ui.label(cx, ids!(status_left)).set_text(cx, &left);
        }
        if right != self.last_status_right {
            self.last_status_right = right.clone();
            self.ui.label(cx, ids!(status_right)).set_text(cx, &right);
        }
    }

    pub(crate) fn resolve_profile_page(&self, cx: &mut Cx, url: String) -> String {
        let address = url.trim_end_matches('/');
        let (alias, data) = if address.eq_ignore_ascii_case(crate::history_store::HISTORY) {
            let p = crate::palette();
            (crate::history_store::HISTORY, self.history.page_url(&p.darker_background, &p.foreground))
        } else if address.eq_ignore_ascii_case(crate::history_store::DOWNLOADS) {
            let p = crate::palette();
            (crate::history_store::DOWNLOADS, self.downloads.page_url(&p.darker_background, &p.foreground))
        } else { return url };
        self.with_webview(cx, |_, wv| wv.remember_profile_page(&data, alias));
        data
    }
}
