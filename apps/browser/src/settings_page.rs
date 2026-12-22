//! The Settings card (Cmd/Ctrl+, or Settings in the ⋮ menu): smooth scrolling, the FPS graph,
//! WebGL, WebGPU and WebAudio, and the JIT for every site at once, each a real checkbox. The 3D
//! and audio switches set the profile's shared permission stores, so every site thread sees a
//! change on its next check (a page already holding a context keeps it until it reloads); a site's
//! own grant or block from the site card still wins over the switch. The JIT switch (off by
//! default) reaches every site thread at once: on, hot WebAssembly and JavaScript run natively;
//! off, the pages drop their compiled code. The person's setting of it is kept with the profile
//! (`SavedSettings`); a launch flag still decides its own run.
//!
//! A testing flag (`--disable-web-3d`, `--enable-web-audio`, ...) or a build without the feature
//! locks a switch: its box is dimmed, checked when the flag forces it on. With Chromium showing the
//! pages the engine switches only show what the native engine would start with.
//!
//! Cost: nothing per frame. Opening the card or pressing a box reads three atomics and sets six
//! boxes; the action handler looks up two widgets while the card is closed.
#![forbid(unsafe_code)]

use crate::native_backend::NativeBackend;
use crate::persist::ProfileFile;
use crate::webview::WebView;
use makepad_web_renderer::wt::{WebAudioPolicy, WebGpuPolicy};
use makepad_widgets::event::{DigitId, TouchState, TouchUpdateEvent};
use makepad_widgets::*;
use std::sync::Arc;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    // The existing page overlay stays above the renderer and below menus.
    mod.widgets.MpHoverLayer = MpHoverLayer{
        flow: Overlay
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

    // One switch: a checkbox row as wide as the card, in the browser theme's inks.
    let SettingsCheck = CheckBox{
        width: Fill
        height: Fit
        padding: Inset{left: 16 right: 16 top: 8 bottom: 8}
        margin: Inset{}
        draw_bg +: {
            color: mod.browser_theme.omnibox_bg
            color_hover: mod.browser_theme.omnibox_bg_hover
            color_down: mod.browser_theme.omnibox_chip_hover
            color_focus: mod.browser_theme.omnibox_bg
            color_active: mod.browser_theme.omnibox_bg
            color_disabled: mod.browser_theme.omnibox_bg
            border_color: mod.browser_theme.toolbar_icon_muted
            border_color_hover: mod.browser_theme.tab_text
            border_color_down: mod.browser_theme.tab_text
            border_color_focus: mod.browser_theme.omnibox_ring
            border_color_active: mod.browser_theme.omnibox_ring
            border_color_disabled: mod.browser_theme.toolbar_icon_disabled
            mark_color_active: mod.browser_theme.omnibox_ring
            mark_color_active_hover: mod.browser_theme.omnibox_ring
            // A locked box shows its mark in this ink: set per box, none while locked off.
            mark_color_disabled: #0000
        }
        draw_text +: {
            color: mod.browser_theme.tab_text
            color_hover: mod.browser_theme.tab_text
            color_down: mod.browser_theme.tab_text
            color_focus: mod.browser_theme.tab_text
            color_active: mod.browser_theme.tab_text
            color_disabled: mod.browser_theme.toolbar_icon_disabled
            text_style: theme.font_regular{font_size: 9.8}
        }
    }

    // The card, centred under the toolbar over the page.
    mod.widgets.SettingsLayer = View{
        visible: false
        width: Fill
        height: Fill
        flow: Right
        align: Align{x: 0.5 y: 0.0}
        padding: Inset{top: 56 left: 0 right: 0 bottom: 0}
        settings_card := RoundedShadowView{
            cursor: MouseCursor.Default
            width: 340
            height: Fit
            flow: Down
            padding: Inset{top: 6 bottom: 8 left: 0 right: 0}
            draw_bg +: {
                color: mod.browser_theme.menu_bg
                border_radius: 8.0
                border_size: 1.0
                border_color: mod.browser_theme.menu_border
                shadow_color: mod.browser_theme.menu_shadow
                shadow_radius: 16.0
                shadow_offset: vec2(0.0, 4.0)
            }
            View{
                width: Fill
                height: 34
                flow: Right
                align: Align{x: 0.0 y: 0.5}
                padding: Inset{left: 16 right: 8 top: 0 bottom: 0}
                settings_title := Label{
                    width: Fill
                    text: "Settings"
                    draw_text +: {color: mod.browser_theme.tab_text text_style: theme.font_bold{font_size: 10.5}}
                }
                settings_close_btn := ButtonFlatter{
                    text: "×"
                    width: 26
                    height: 26
                    padding: Inset{}
                    margin: Inset{}
                    align: Align{x: 0.5 y: 0.5}
                    draw_text +: {
                        color: mod.browser_theme.toolbar_icon
                        color_hover: mod.browser_theme.tab_text
                        text_style: theme.font_regular{font_size: 13}
                    }
                    draw_bg +: {
                        border_radius: 13.0
                        border_size: 0.0
                        color: #00000000
                        color_hover: mod.browser_theme.btn_hover
                        color_down: mod.browser_theme.btn_down
                        color_focus: #00000000
                    }
                }
            }
            MpMenuDivider{}
            settings_smooth_scroll := SettingsCheck{text: "Smooth scrolling"}
            settings_fps_hud := SettingsCheck{text: "FPS graph"}
            settings_webgl := SettingsCheck{text: "WebGL"}
            settings_webgpu := SettingsCheck{text: "WebGPU"}
            settings_webaudio := SettingsCheck{text: "WebAudio"}
            settings_captions := SettingsCheck{visible: false text: "Live captions for this page"}
            settings_jit := SettingsCheck{
                text: "JIT (WebAssembly & JavaScript)"
            }
            // Starts where the box's label does: its 16 px padding and the label's 13 px margin.
            settings_jit_note := Label{
                width: Fill
                margin: Inset{top: -4}
                padding: Inset{left: 29 right: 16 top: 0 bottom: 8}
                text: "Compiles hot WebAssembly and JavaScript to native code with the Relax backend. Off by default."
                draw_text +: {color: mod.browser_theme.toolbar_icon_muted text_style: theme.font_regular{font_size: 8.6}}
            }
        }
    }
}

/// The native engine's switches on the card, each for every site at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineSwitch {
    WebGl,
    WebGpu,
    WebAudio,
    /// Relax native code for hot WebAssembly and JavaScript.
    Jit,
}

/// A switch as its box shows it: on or off, and whether the person may change it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwitchState {
    pub on: bool,
    pub editable: bool,
}

impl SwitchState {
    /// Without the feature built it is off; a per-site policy follows the store's default; a flag's
    /// `AllowAll` forces it on and `Disabled` off.
    fn of(built: bool, per_site: bool, all: bool, default_on: bool) -> Self {
        match (built, per_site) {
            (false, _) => Self { on: false, editable: false },
            (true, true) => Self { on: default_on, editable: true },
            (true, false) => Self { on: all, editable: false },
        }
    }
}

impl EngineSwitch {
    pub const ALL: [Self; 4] = [Self::WebGl, Self::WebGpu, Self::WebAudio, Self::Jit];

    fn path(self) -> &'static [LiveId] {
        match self {
            Self::WebGl => ids!(settings_webgl),
            Self::WebGpu => ids!(settings_webgpu),
            Self::WebAudio => ids!(settings_webaudio),
            Self::Jit => ids!(settings_jit),
        }
    }

    /// What the native engine would start with, from this process's flags (locked: there is no
    /// engine to change).
    pub fn from_flags(self) -> SwitchState {
        let on = match self {
            Self::WebGl | Self::WebGpu => {
                let args: Vec<String> = std::env::args().skip(1).collect();
                cfg!(feature = "web-3d")
                    && crate::gpu_permissions::parse_flags(&|name| std::env::var(name).ok(), &args).policy != WebGpuPolicy::Disabled
            }
            Self::WebAudio => cfg!(feature = "audio") && crate::media_perm::web_audio_from_process().0 != WebAudioPolicy::Disabled,
            Self::Jit => cfg!(feature = "jit") && makepad_web_runtime::JIT_SUPPORTED
                && crate::launch::js_jit_override().unwrap_or(crate::launch::JS_JIT_DEFAULT),
        };
        SwitchState { on, editable: false }
    }
}

/// The switches the person set on the card that outlive the run: `settings.json` in the profile
/// (nothing on disk for an incognito or memory profile). A launch flag decides one run and is
/// never written; a damaged file counts as no choice.
pub(crate) struct SavedSettings {
    file: Option<Arc<ProfileFile>>,
    /// The JIT switch; `None` until the person sets it.
    pub(crate) jit: Option<bool>,
}

impl SavedSettings {
    /// Reads `file` (off the UI thread: the profile opens on a worker).
    pub(crate) fn load(file: Option<Arc<ProfileFile>>) -> Self {
        let text = file.as_ref().and_then(|f| std::fs::read(f.path()).ok()).unwrap_or_default();
        let jit = makepad_strict_json::parse(&text).ok().and_then(|json| json.get("jit")?.as_bool());
        Self { file, jit }
    }

    fn set_jit(&mut self, on: bool) {
        if self.jit == Some(on) {
            return;
        }
        self.jit = Some(on);
        if let Some(file) = &self.file {
            file.stage(move || makepad_strict_json::obj(vec![("jit", makepad_strict_json::Value::Bool(on))]).to_json());
        }
    }
}

impl NativeBackend {
    pub fn engine_switch(&self, switch: EngineSwitch) -> SwitchState {
        let gpu = |default_on| SwitchState::of(cfg!(feature = "web-3d"), self.web3d.policy == WebGpuPolicy::PromptPerOrigin,
            self.web3d.policy == WebGpuPolicy::AllowAll, default_on);
        let (audio_policy, audio_store) = &self.web_audio;
        match switch {
            EngineSwitch::WebGl => gpu(self.web3d.store.webgl_default_allow()),
            EngineSwitch::WebGpu => gpu(self.web3d.store.webgpu_default_allow()),
            EngineSwitch::WebAudio => SwitchState::of(cfg!(feature = "audio"), *audio_policy == WebAudioPolicy::PromptPerOrigin,
                *audio_policy == WebAudioPolicy::AllowAll, audio_store.default_allow()),
            EngineSwitch::Jit => SwitchState::of(cfg!(feature = "jit") && makepad_web_runtime::JIT_SUPPORTED, true, false, self.jit_enabled),
        }
    }

    /// Turns the switch on or off for every site; a locked switch stays as it is. Whether it changed.
    pub fn set_engine_switch(&mut self, switch: EngineSwitch, on: bool) -> bool {
        if !self.engine_switch(switch).editable {
            return false;
        }
        match switch {
            EngineSwitch::WebGl => self.web3d.store.set_webgl_default_allow(on),
            EngineSwitch::WebGpu => self.web3d.store.set_webgpu_default_allow(on),
            EngineSwitch::WebAudio => self.web_audio.1.set_default_allow(on),
            EngineSwitch::Jit => {
                self.set_jit_enabled(on);
                self.settings.set_jit(on);
            }
        }
        // The omnibox chips and the site card read the stores.
        self.mark_changed();
        true
    }
}

impl WebView {
    /// The switch; with Chromium showing the pages, what the native engine would start with.
    pub fn engine_switch(&self, switch: EngineSwitch) -> SwitchState {
        self.native.as_ref().map_or_else(|| switch.from_flags(), |native| native.engine_switch(switch))
    }

    pub fn set_engine_switch(&mut self, cx: &mut Cx, switch: EngineSwitch, on: bool) {
        if self.native.as_mut().is_some_and(|native| native.set_engine_switch(switch, on)) {
            self.after_native(cx);
        }
    }
}

/// Shows `state` on the box at `path`. A disabled box draws its mark in `mark_color_disabled`:
/// a dim mark for a switch locked on, none for one locked off.
fn show_switch(cx: &mut Cx, ui: &WidgetRef, path: &[LiveId], state: SwitchState) {
    let mut check = ui.check_box(cx, path);
    if state.on && !state.editable {
        script_apply_eval!(cx, check, {draw_bg +: {mark_color_disabled: mod.browser_theme.toolbar_icon_disabled}});
    } else {
        script_apply_eval!(cx, check, {draw_bg +: {mark_color_disabled: #0000}});
    }
    check.set_active(cx, state.on, Animate::No);
    check.set_disabled(cx, !state.editable);
}

impl crate::App {
    pub(crate) fn settings_open(&self, cx: &Cx) -> bool {
        self.ui.view(cx, ids!(settings_layer)).visible()
    }

    /// Shows or hides the card; it opens showing every switch as it is now.
    pub(crate) fn set_settings_open(&mut self, cx: &mut Cx, open: bool) {
        if self.settings_open(cx) == open {
            return;
        }
        if open {
            let prev = cx.next_key_focus();
            self.settings_prev_focus = (!prev.is_empty()).then_some(prev);
            self.set_menu_open(cx, false);
            self.hide_suggestions(cx);
            crate::site_perms_ui::close(cx, &self.ui);
            self.sync_settings(cx);
        }
        self.ui.view(cx, ids!(settings_layer)).set_visible(cx, open);
        if open {
            self.ui.widget(cx, ids!(settings_smooth_scroll)).set_key_focus(cx);
        } else if let Some(prev) = self.settings_prev_focus.take() {
            let layer = self.ui.view(cx, ids!(settings_layer)).area();
            let now = cx.next_key_focus();
            let in_settings = now.is_empty() || (layer.is_valid(cx) && now.is_valid(cx) && layer.rect(cx).contains(now.rect(cx).pos));
            if prev.is_valid(cx) && in_settings {
                cx.set_key_focus(prev);
            }
        }
        self.ui.redraw(cx);
    }

    /// Every box as its switch is now.
    pub(crate) fn sync_settings(&mut self, cx: &mut Cx) {
        let native = self.with_webview(cx, |_, wv| wv.native.is_some()).unwrap_or(false);
        let title = match (native, self.profile.dir()) {
            (true, None) if crate::persist::incognito() => "Settings · Incognito",
            (true, None) => "Settings · Memory only",
            _ => "Settings",
        };
        self.ui.label(cx, ids!(settings_title)).set_text(cx, title);
        self.ui.check_box(cx, ids!(settings_smooth_scroll)).set_active(cx, self.smooth_scroll_enabled, Animate::No);
        self.ui.check_box(cx, ids!(settings_fps_hud)).set_active(cx, self.fps_hud_enabled, Animate::No);
        #[cfg(feature = "web-ai")]
        if let Some(state) = self.with_webview(cx, |_, wv| wv.native.as_ref().map(|n| SwitchState {
            on: n.captions_on(), editable: n.captions_available(),
        })).flatten() {
            self.ui.widget(cx, ids!(settings_captions)).set_visible(cx, true);
            show_switch(cx, &self.ui, ids!(settings_captions), state);
        }
        for switch in EngineSwitch::ALL {
            let state = self.with_webview(cx, |_, wv| wv.engine_switch(switch)).unwrap_or_else(|| switch.from_flags());
            show_switch(cx, &self.ui, switch.path(), state);
        }
    }

    pub(crate) fn set_smooth_scroll(&mut self, cx: &mut Cx, enabled: bool) {
        self.smooth_scroll_enabled = enabled;
        self.with_webview(cx, |cx, w| {
            if w.smooth_scroll() != enabled { w.set_smooth_scroll(cx, enabled); }
        });
        self.ui.check_box(cx, ids!(settings_smooth_scroll)).set_active(cx, enabled, Animate::No);
    }

    pub(crate) fn set_fps_hud(&mut self, cx: &mut Cx, enabled: bool) {
        let changed = self.fps_hud_enabled != enabled;
        self.fps_hud_enabled = enabled;
        self.with_webview(cx, |_, w| w.set_fps_hud_monitoring(enabled));
        self.ui.check_box(cx, ids!(settings_fps_hud)).set_active(cx, enabled, Animate::No);
        let widget = self.ui.widget(cx, ids!(fps_hud));
        if let Some(mut hud) = widget.borrow_mut::<crate::fps_hud::FpsHud>() {
            hud.set_hud_visible(cx, enabled);
        }
        // A HUD that has never been visible doesn't have its own draw list yet.
        if changed { self.ui.view(cx, ids!(fps_layer)).redraw(cx); }
    }

    /// The ⋮ menu's Settings item, the card's close button and its boxes.
    pub(crate) fn settings_actions(&mut self, cx: &mut Cx, actions: &Actions) {
        if self.ui.button(cx, ids!(menu_settings)).clicked(actions) {
            self.set_settings_open(cx, true);
        }
        if !self.settings_open(cx) {
            return;
        }
        if self.ui.button(cx, ids!(settings_close_btn)).clicked(actions) {
            return self.set_settings_open(cx, false);
        }
        if let Some(on) = self.ui.check_box(cx, ids!(settings_smooth_scroll)).changed(actions) {
            self.set_smooth_scroll(cx, on);
        }
        if let Some(on) = self.ui.check_box(cx, ids!(settings_fps_hud)).changed(actions) {
            self.set_fps_hud(cx, on);
        }
        #[cfg(feature = "web-ai")]
        if let Some(on) = self.ui.check_box(cx, ids!(settings_captions)).changed(actions) {
            self.with_webview(cx, |cx, wv| {
                if let Some(n) = wv.native.as_mut() { n.set_live_captions(cx, on); }
            });
            self.sync_settings(cx);
        }
        for switch in EngineSwitch::ALL {
            let Some(on) = self.ui.check_box(cx, switch.path()).changed(actions) else { continue };
            self.with_webview(cx, |cx, wv| wv.set_engine_switch(cx, switch, on));
            // The box shows what the switch is now: a locked one snaps back.
            let state = self.with_webview(cx, |_, wv| wv.engine_switch(switch)).unwrap_or_else(|| switch.from_flags());
            show_switch(cx, &self.ui, switch.path(), state);
            self.refresh_chrome(cx);
        }
    }

    /// A press outside the open card closes it; the press still reaches what it is on.
    pub(crate) fn settings_press(&mut self, cx: &mut Cx, abs: Vec2d) {
        if !self.settings_open(cx) {
            return;
        }
        let card = self.ui.view(cx, ids!(settings_card)).area();
        if !(card.is_valid(cx) && card.rect(cx).contains(abs)) {
            self.set_settings_open(cx, false);
        }
    }

    pub(crate) fn settings_touch(&mut self, cx: &mut Cx, tu: &TouchUpdateEvent) {
        for touch in &tu.touches {
            let digit: DigitId = live_id_num!(touch, touch.uid).into();
            match touch.state {
                TouchState::Start => {
                    if !self.active_touch_digits.contains(&digit) { self.active_touch_digits.push(digit); }
                    self.settings_press(cx, touch.abs);
                }
                TouchState::Stop => self.active_touch_digits.retain(|&d| d != digit),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use makepad_widgets::event::TouchPoint;
    use makepad_web_renderer::wt::WebAudioPermissionStore;
    use std::sync::Arc;

    /// Draws `widgets` once into a pass of `size`, so their areas are real; keep the result alive
    /// while the areas are used.
    pub(crate) fn draw_once(cx: &mut Cx, widgets: &[WidgetRef], size: Vec2d) -> (DrawPass, DrawList2d) {
        let pass = DrawPass::new(cx);
        let mut root = DrawList2d::new(cx);
        pass.set_size(cx, size);
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(cx, &event);
        let mut cx = Cx2d::new(&mut draw);
        cx.begin_pass(&pass, None);
        root.begin_always(&mut cx);
        cx.begin_root_turtle(size, Layout::flow_overlay());
        for widget in widgets {
            widget.draw_all(&mut cx, &mut Scope::empty());
        }
        cx.end_pass_sized_turtle();
        root.end(&mut cx);
        cx.end_pass(&pass);
        (pass, root)
    }

    fn press(cx: &mut Cx, app: &mut crate::App, abs: Vec2d) -> Area {
        let ev = Event::MouseDown(MouseDownEvent {
            abs, button: MouseButton::PRIMARY, window_id: WindowId(0, 0), modifiers: Default::default(), time: 0.0, handled: Default::default(),
        });
        app.handle_event(cx, &ev);
        match ev { Event::MouseDown(md) => md.handled.get(), _ => Area::Empty }
    }

    #[test]
    fn the_jit_switch_is_kept_with_the_profile() {
        let jit = cfg!(feature = "jit") && makepad_web_runtime::JIT_SUPPORTED;
        let profile = crate::persist::TestProfile::new("jit-switch");
        let run = |change: Option<bool>| {
            let writer = Arc::new(profile.start());
            let mut native = NativeBackend::new(WidgetUid(1), false, writer.clone());
            let started = (native.jit_enabled, native.settings.jit);
            if let Some(on) = change {
                assert_eq!(native.set_engine_switch(EngineSwitch::Jit, on), jit, "editable where it is built");
            }
            drop(native);
            writer.finish();
            started
        };
        assert_eq!(run(Some(true)), (false, None), "off until the person turns it on");
        assert_eq!(run(None), (jit, jit.then_some(true)), "the next run starts with it on");
        assert_eq!(run(Some(false)), (jit, jit.then_some(true)));
        assert_eq!(run(None), (false, jit.then_some(false)), "and off again");
        if jit {
            let saved = profile.dir.join("settings.json");
            assert_eq!(std::fs::read_to_string(&saved).unwrap(), r#"{"jit":false}"#);
            std::fs::write(&saved, b"{\"jit\":").unwrap();
            assert_eq!(run(None), (false, None), "a damaged file is no choice");
        }
        let memory = NativeBackend::new(WidgetUid(1), false, Default::default());
        assert_eq!(memory.settings.jit, None, "a memory profile keeps nothing");
    }

    #[test]
    fn settings_checkboxes_toggle_scroll_fps_webgl_webgpu_webaudio() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
        app.with_webview(&mut cx, |_, view| {
            view.native = Some(NativeBackend::new(view.widget_uid(), false, Default::default()));
        }).unwrap();
        let check = |cx: &Cx, app: &crate::App, path: &[LiveId]| {
            let check = app.ui.check_box(cx, path);
            (check.active(cx), !app.ui.widget(cx, path).disabled(cx))
        };
        let toggle = |cx: &mut Cx, app: &mut crate::App, path: &[LiveId], on: bool| {
            let uid = app.ui.widget(cx, path).widget_uid();
            let actions = cx.capture_actions(|cx| cx.widget_action(uid, CheckBoxAction::Change(on)));
            app.handle_actions(cx, &actions);
        };
        let native = |cx: &mut Cx, app: &mut crate::App, f: &dyn Fn(&NativeBackend) -> bool| {
            app.with_webview(cx, |_, view| f(view.native.as_ref().unwrap())).unwrap()
        };

        // The ⋮ menu's Settings item opens the card and closes the menu; Cmd+, toggles it too.
        app.set_menu_open(&mut cx, true);
        let menu_settings = app.ui.widget(&cx, ids!(menu_settings)).widget_uid();
        let actions = cx.capture_actions(|cx| cx.widget_action(menu_settings, ButtonAction::Clicked(Default::default())));
        app.handle_actions(&mut cx, &actions);
        assert!(app.settings_open(&cx) && !app.menu_open, "Settings opens from the menu, which closes");
        let comma = KeyEvent { key_code: KeyCode::Comma, modifiers: KeyModifiers { logo: true, ..Default::default() }, ..Default::default() };
        assert!(crate::is_app_shortcut(&comma) && app.handle_shortcut(&mut cx, &comma) && !app.settings_open(&cx), "Cmd+, closes it");
        let shifted = KeyEvent { modifiers: KeyModifiers { shift: true, ..comma.modifiers }, ..comma.clone() };
        assert!(!crate::is_app_shortcut(&shifted), "Cmd+Shift+, stays the page's");
        assert!(app.handle_shortcut(&mut cx, &comma) && app.settings_open(&cx), "and opens it again");
        app.handle_event(&mut cx, &Event::MacosMenuCommand(live_id!(settings)));
        assert!(!app.settings_open(&cx), "macOS menu command closes Settings");
        app.handle_event(&mut cx, &Event::MacosMenuCommand(live_id!(settings)));
        assert!(app.settings_open(&cx), "macOS menu command opens Settings");

        // Every switch starts on, except the FPS graph; each box shows it, unlocked.
        let web = [(ids!(settings_webgl), cfg!(feature = "web-3d")), (ids!(settings_webgpu), cfg!(feature = "web-3d")),
            (ids!(settings_webaudio), cfg!(feature = "audio"))];
        assert_eq!(check(&cx, &app, ids!(settings_smooth_scroll)), (true, true), "smooth scrolling starts on");
        assert_eq!(check(&cx, &app, ids!(settings_fps_hud)), (false, true), "the FPS graph starts off");
        assert_eq!(app.ui.widget(&cx, ids!(settings_captions)).visible(), cfg!(feature = "web-ai"));
        assert!(!app.ui.widget(&cx, ids!(caption_bar)).visible());
        #[cfg(feature = "web-ai")]
        {
            assert_eq!(check(&cx, &app, ids!(settings_captions)), (false, false));
            toggle(&mut cx, &mut app, ids!(settings_captions), true);
            assert!(!native(&mut cx, &mut app, &|n| n.captions_on()), "no active page");
        }
        for (path, built) in web {
            assert_eq!(check(&cx, &app, path), (built, built), "{path:?} starts on where it is built");
        }
        // The JIT starts off, unlocked where it is built, and its box turns it on and off again.
        let jit = cfg!(feature = "jit") && makepad_web_runtime::JIT_SUPPORTED;
        assert_eq!(check(&cx, &app, ids!(settings_jit)), (false, jit), "the JIT starts off");
        toggle(&mut cx, &mut app, ids!(settings_jit), true);
        assert!(native(&mut cx, &mut app, &|n| n.jit_enabled == jit), "the JIT goes on where it is built");
        assert_eq!(check(&cx, &app, ids!(settings_jit)), (jit, jit), "and its box shows it");
        toggle(&mut cx, &mut app, ids!(settings_jit), false);
        assert!(native(&mut cx, &mut app, &|n| !n.jit_enabled), "and off again");
        assert_eq!(check(&cx, &app, ids!(settings_jit)), (false, jit));

        // Each box sets its switch at once.
        toggle(&mut cx, &mut app, ids!(settings_smooth_scroll), false);
        assert!(!app.smooth_scroll_enabled && app.with_webview(&mut cx, |_, w| !w.smooth_scroll()).unwrap());
        toggle(&mut cx, &mut app, ids!(settings_fps_hud), true);
        assert!(app.fps_hud_enabled && app.ui.widget(&cx, ids!(fps_hud)).visible(), "the FPS graph shows");
        assert_eq!(check(&cx, &app, ids!(settings_fps_hud)), (true, true));
        toggle(&mut cx, &mut app, ids!(settings_fps_hud), false);
        assert!(!app.ui.widget(&cx, ids!(fps_hud)).visible(), "and hides");
        if cfg!(feature = "web-3d") {
            toggle(&mut cx, &mut app, ids!(settings_webgl), false);
            assert!(native(&mut cx, &mut app, &|n| !n.web3d.store.webgl_default_allow() && n.web3d.store.webgpu_default_allow()),
                "WebGL alone goes off");
            toggle(&mut cx, &mut app, ids!(settings_webgpu), false);
            assert!(native(&mut cx, &mut app, &|n| !n.web3d.store.webgpu_default_allow()), "WebGPU goes off");
            assert_eq!((check(&cx, &app, ids!(settings_webgl)), check(&cx, &app, ids!(settings_webgpu))), ((false, true), (false, true)));
        }
        if cfg!(feature = "audio") {
            toggle(&mut cx, &mut app, ids!(settings_webaudio), false);
            assert!(native(&mut cx, &mut app, &|n| !n.web_audio.1.default_allow()), "WebAudio goes off");
            toggle(&mut cx, &mut app, ids!(settings_webaudio), true);
            assert!(native(&mut cx, &mut app, &|n| n.web_audio.1.default_allow() && n.web_audio.1.is_allowed(n.web_audio.0, "https://a.test")),
                "WebAudio back on reaches the store every site thread reads");
            assert_eq!(check(&cx, &app, ids!(settings_webaudio)), (true, true));
        }

        // Escape and a press outside the card close it; a press on it stays claimed and keeps it open.
        app.handle_event(&mut cx, &Event::KeyDown(KeyEvent { key_code: KeyCode::Escape, ..Default::default() }));
        assert!(!app.settings_open(&cx), "Escape closes Settings");
        let toolbar = app.ui.widget(&cx, ids!(toolbar));
        let layer = app.ui.widget(&cx, ids!(settings_layer));
        let _drawn = draw_once(&mut cx, &[toolbar.clone(), layer.clone()], dvec2(900., 600.));
        let omnibox = app.ui.text_input(&cx, ids!(omnibox)).area();
        cx.set_key_focus(omnibox);
        app.set_settings_open(&mut cx, true);
        let _drawn_open = draw_once(&mut cx, &[toolbar, layer], dvec2(900., 600.));
        assert_ne!(cx.next_key_focus(), omnibox, "opening Settings takes key focus away from the omnibox");
        let card = app.ui.view(&cx, ids!(settings_card)).area().rect(&cx);
        assert!(card.size.x == 340. && card.size.y > 150., "the card is laid out: {card:?}");
        let claimed = press(&mut cx, &mut app, card.pos + dvec2(24., 12.));
        assert!(!claimed.is_empty(), "a press on the card's title is claimed so it never reaches the page");
        assert!(app.settings_open(&cx), "a press on the card's title keeps it open");
        press(&mut cx, &mut app, dvec2(4., 590.));
        assert!(!app.settings_open(&cx), "a press outside closes it");
        assert_eq!(cx.next_key_focus(), omnibox, "closing Settings restores the prior key focus");
        app.set_settings_open(&mut cx, true);
        let touch = TouchPoint {
            uid: 7, abs: dvec2(4., 590.), state: TouchState::Start, time: 0.0,
            rotation_angle: 0.0, force: 1.0, radius: Default::default(), handled: Default::default(), sweep_lock: Default::default(),
        };
        app.handle_event(&mut cx, &Event::TouchUpdate(TouchUpdateEvent { time: 0.0, window_id: WindowId(0, 0), modifiers: Default::default(), touches: vec![touch] }));
        assert!(!app.settings_open(&cx), "a touch outside closes Settings too");

        // Flags lock the switches: off and dimmed for --disable-web-3d / --disable-web-audio, on and
        // dimmed for --enable-web-audio; a press on a locked box changes nothing.
        app.with_webview(&mut cx, |_, view| {
            let native = view.native.as_mut().unwrap();
            native.web3d = crate::gpu_permissions::Web3dSettings::new(crate::gpu_permissions::parse_flags(&|_| None, &["--disable-web-3d".into()]));
            native.web_audio = (WebAudioPolicy::Disabled, Arc::new(WebAudioPermissionStore::new()));
        }).unwrap();
        app.set_settings_open(&mut cx, true);
        for (path, _) in web {
            assert_eq!(check(&cx, &app, path), (false, false), "{path:?} is off and locked by the flag");
        }
        toggle(&mut cx, &mut app, ids!(settings_webaudio), true);
        assert!(native(&mut cx, &mut app, &|n| !n.web_audio.1.default_allow()), "a locked switch does not move");
        assert_eq!(check(&cx, &app, ids!(settings_webaudio)), (false, false), "and its box snaps back");
        app.with_webview(&mut cx, |_, view| view.native.as_mut().unwrap().web_audio.0 = WebAudioPolicy::AllowAll).unwrap();
        app.sync_settings(&mut cx);
        assert_eq!(check(&cx, &app, ids!(settings_webaudio)), (cfg!(feature = "audio"), false), "--enable-web-audio shows it on and locked");
    }
}
