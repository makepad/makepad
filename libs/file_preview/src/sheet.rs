use makepad_widgets::*;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use crate::{audio::Playback, Content, PreviewKind, PreviewPayload, PreviewWorker, render::*};

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    let Command = Button{
        height: 28
        align: Align{x: 0.5 y: 0.5}
        padding: Inset{left: 11 right: 11 top: 0 bottom: 0}
        draw_text +: {text_style: theme.font_bold{font_size: 10}}
    }
    let Caption = Label{
        padding: Inset{top: 0 bottom: 0 left: 0 right: 0} align: Align{y: 0.5}
        width: Fill height: 19
        max_lines: 1 text_overflow: TextOverflow.Ellipsis
        draw_text +: {color: theme.color_text_meta text_style: theme.font_regular{font_size: 9.5}}
    }
    mod.widgets.QuickLookPaneBase = #(QuickLookPane::register_widget(vm))
    mod.widgets.QuickLookPane = set_type_default() do mod.widgets.QuickLookPaneBase{
        width: Fill height: Fill
        flow: Down
        ink: theme.color_text
        glass := GaussRoundedView{
            width: Fill height: Fill
            flow: Down
            padding: Inset{top: 6 left: 10 right: 10 bottom: 10}
            draw_bg +: {
                corner_radius: 14.0
                border_width: 1.0 border_alpha: 0.10 border_color: #fff
                tint_color: #x18181c tint_alpha: 0.32
                rim_width: 1.0 specular_strength: 0.035
                fallback_color: theme.color_bg_app
            }
            header := View{
                width: Fill height: 56 flow: Right
                padding: Inset{left: 8 right: 6} spacing: 8
                align: Align{y: 0.5}
                info := View{
                    width: Fill height: Fit flow: Down spacing: 1
                    title := Caption{
                        height: 21
                        draw_text +: {color: theme.color_text text_style: theme.font_bold{font_size: 12}}
                    }
                    subtitle := Caption{}
                }
                open_file := Command{text: "Open"}
                close_file := Command{text: "Close"}
            }
            notice := Caption{visible: false margin: Inset{left: 8 bottom: 8}}
            surface := RoundedView{
                width: Fill height: Fill
                flow: Down
                draw_bg +: {color: #x1c1c20 border_radius: 9.0}
                padding: Inset{top: 4 bottom: 4 left: 4 right: 4}
                canvas := PreviewCanvas{}
            }
            tools := View{
                visible: false width: Fill height: 40
                flow: Right spacing: 6
                padding: Inset{top: 8}
                align: Align{x: 0.5 y: 0.5}
                fit := Command{text: "Fit"}
                actual := Command{text: "1:1"}
                copy := Command{text: "Copy"}
                wrap := Command{text: "Wrap"}
                raw := Command{text: "Raw"}
                play := Command{text: "Play"}
            }
        }
    }

    mod.widgets.QuickLookSheetBase = #(QuickLookSheet::register_widget(vm))
    mod.widgets.QuickLookSheet = set_type_default() do mod.widgets.QuickLookSheetBase{
        width: Fill height: Fill
        flow: Overlay
        align: Align{x: 0.5 y: 0.5}
        padding: Inset{top: 30 bottom: 30 left: 30 right: 30}
        pane := mod.widgets.QuickLookPane{floating: true}
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum QuickLookAction {
    #[default]
    None,
    Open(PathBuf),
    Closed,
}

#[derive(Script, ScriptHook, Widget)]
pub struct QuickLookPane {
    #[deref] view: View,
    #[live] ink: Vec4f,
    #[live] floating: bool,
    #[live] reduce_transparency: bool,
    /// Disable when the embedding application owns output zero.
    #[live(true)] enable_playback: bool,
    #[rust] worker: Option<PreviewWorker>,
    #[rust] path: Option<PathBuf>,
    #[rust] devices: Vec<AudioDeviceId>,
    #[rust] playback: Option<Playback>,
    #[rust] next: NextFrame,
}

impl QuickLookPane {
    fn style(&mut self, cx: &mut Cx) {
        let dark = self.ink.x > 0.5;
        let mut profile = GlassProfile::panel(dark);
        profile.tint = if dark { vec4(24., 24., 28., 255.) / 255. } else { vec4(221., 221., 237., 255.) / 255. };
        profile.tint_alpha = if dark { 0.32 } else { 0.20 };
        profile.seal_width = 1.;
        profile.seal_alpha = if dark { 0.10 } else { 0.55 };
        profile.shadow.w = if dark { 0.24 } else { 0.12 };
        if self.reduce_transparency { profile = profile.opaque(dark); }
        self.view.gauss_rounded_view(cx, ids!(glass)).apply_profile(cx, &profile);
    }

    pub fn set_path(&mut self, cx: &mut Cx, path: impl AsRef<Path>) {
        let path = path.as_ref();
        self.clear(cx);
        self.style(cx);
        let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
        self.view.label(cx, ids!(title)).set_text(cx, &name);
        self.view.label(cx, ids!(subtitle)).set_text(cx, "Loading…");
        self.path = Some(path.to_owned());
        self.worker.get_or_insert_with(|| PreviewWorker::new(cx)).request(path);
        self.view.redraw(cx);
    }

    pub fn clear(&mut self, cx: &mut Cx) {
        self.stop(cx);
        if let Some(worker) = &mut self.worker { worker.cancel(); }
        self.path = None;
        self.view.label(cx, ids!(title)).set_text(cx, "");
        self.view.label(cx, ids!(subtitle)).set_text(cx, "Select a file");
        self.view.widget(cx, ids!(notice)).set_visible(cx, false);
        self.view.widget(cx, ids!(tools)).set_visible(cx, false);
        if let Some(mut canvas) = self.view.preview_canvas(cx, ids!(canvas)).borrow_mut() {
            canvas.clear(cx);
        }
        self.view.redraw(cx);
    }

    fn show(&mut self, cx: &mut Cx, payload: PreviewPayload) {
        let PreviewPayload { kind, subtitle, notice, content, .. } = payload;
        self.view.label(cx, ids!(subtitle)).set_text(cx, &subtitle);
        self.view.widget(cx, ids!(notice)).set_visible(cx, notice.is_some());
        if let Some(notice) = notice {
            self.view.label(cx, ids!(notice)).set_text(cx, &notice);
        }
        let picture = matches!(kind, PreviewKind::Image | PreviewKind::Svg);
        let text = matches!(content, Content::Text(_));
        let markdown = kind == PreviewKind::Markdown;
        let play = kind == PreviewKind::Audio && self.enable_playback;
        self.view.widget(cx, ids!(tools)).set_visible(cx, picture || text || play);
        self.view.button(cx, ids!(fit)).set_visible(cx, picture);
        self.view.button(cx, ids!(actual)).set_visible(cx, picture);
        self.view.button(cx, ids!(copy)).set_visible(cx, text);
        self.view.button(cx, ids!(wrap)).set_visible(cx, text && kind != PreviewKind::BinaryHex);
        self.view.button(cx, ids!(raw)).set_visible(cx, markdown);
        self.view.button(cx, ids!(play)).set_visible(cx, play);
        self.view.widget(cx, ids!(raw)).set_text(cx, "Raw");
        self.view.widget(cx, ids!(wrap)).set_text(cx, if markdown { "Unwrap" } else { "Wrap" });
        if let Some(mut canvas) = self.view.preview_canvas(cx, ids!(canvas)).borrow_mut() {
            canvas.display(cx, kind, content);
        }
        self.view.redraw(cx);
    }

    fn stop(&mut self, cx: &mut Cx) {
        if self.playback.take().is_some() {
            cx.use_audio_outputs(&[]);
            cx.audio_output(0, |_, out| out.zero());
            self.view.widget(cx, ids!(play)).set_text(cx, "Play");
        }
    }

    fn play(&mut self, cx: &mut Cx, canvas: &PreviewCanvas) {
        if self.playback.is_some() {
            self.stop(cx);
            return;
        }
        let Some(Content::Audio(audio)) = &canvas.content else { return };
        self.playback = Some(Playback::start(cx, audio, canvas.progress));
        if !self.devices.is_empty() {
            cx.use_audio_outputs(&self.devices);
            self.next = cx.new_next_frame();
        }
        self.view.widget(cx, ids!(play)).set_text(cx, "Pause");
    }

    fn actions(&mut self, cx: &mut Cx, actions: &Actions) {
        if self.view.button(cx, ids!(close_file)).clicked(actions) {
            self.dismiss(cx);
            return;
        }
        if self.view.button(cx, ids!(open_file)).clicked(actions) {
            if let Some(path) = &self.path {
                cx.widget_action(self.widget_uid(), QuickLookAction::Open(path.clone()));
            }
        }
        let slot = self.view.preview_canvas(cx, ids!(canvas));
        let Some(mut canvas) = slot.borrow_mut() else { return };
        if self.view.button(cx, ids!(fit)).clicked(actions) { canvas.reset(cx, false); }
        if self.view.button(cx, ids!(actual)).clicked(actions) { canvas.reset(cx, true); }
        if self.view.button(cx, ids!(play)).clicked(actions) { self.play(cx, &canvas); }
        if self.view.button(cx, ids!(copy)).clicked(actions) {
            if let Some(Content::Text(doc)) = &canvas.content { cx.copy_to_clipboard(&doc.source); }
        }
        if self.view.button(cx, ids!(raw)).clicked(actions) {
            canvas.raw = !canvas.raw;
            self.view.widget(cx, ids!(raw)).set_text(cx, if canvas.raw { "Rendered" } else { "Raw" });
            canvas.reset(cx, false);
        }
        if self.view.button(cx, ids!(wrap)).clicked(actions) {
            canvas.wrap = !canvas.wrap;
            self.view.widget(cx, ids!(wrap)).set_text(cx, if canvas.wrap { "Unwrap" } else { "Wrap" });
            canvas.reset(cx, false);
        }
    }

    fn dismiss(&mut self, cx: &mut Cx) {
        self.clear(cx);
        cx.widget_action(self.widget_uid(), QuickLookAction::Closed);
    }
}

impl Widget for QuickLookPane {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if let Event::AudioDevices(devices) = event {
            self.devices = devices.default_output();
            if self.playback.is_some() {
                if self.devices.is_empty() {
                    self.stop(cx);
                } else {
                    cx.use_audio_outputs(&self.devices);
                    self.next = cx.new_next_frame();
                }
            }
        }
        if matches!(event, Event::Signal) {
            if let Some(done) = self.worker.as_mut().and_then(PreviewWorker::drain) {
                if let Ok(payload) = Arc::try_unwrap(done.payload) {
                    self.show(cx, payload);
                }
            }
        }
        if self.path.is_none() { return; }
        if let Event::KeyDown(key) = event {
            if !key.is_repeat && matches!(key.key_code, KeyCode::Escape | KeyCode::Space)
                && (self.floating || self.view.widget(cx, ids!(canvas)).key_focus(cx)) {
                self.dismiss(cx);
                return;
            }
        }
        if self.next.is_event(event).is_some() {
            if let Some(pos) = &self.playback {
                let slot = self.view.preview_canvas(cx, ids!(canvas));
                if let Some(mut canvas) = slot.borrow_mut() {
                    if let Some(Content::Audio(audio)) = &canvas.content {
                        let at = pos.advance(audio);
                        canvas.progress = at.min(1.);
                        canvas.redraw(cx);
                        if at < 1. { self.next = cx.new_next_frame(); } else { self.stop(cx); }
                    }
                };
            }
        }
        if let Event::Actions(actions) = event { self.actions(cx, actions); }
        self.view.handle_event(cx, event, scope);
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        if self.floating && self.path.is_none() { return DrawStep::done(); }
        self.view.draw_walk(cx, scope, walk)
    }
}

impl QuickLookPaneRef {
    pub fn set_path(&self, cx: &mut Cx, path: impl AsRef<Path>) {
        if let Some(mut panel) = self.borrow_mut() { panel.set_path(cx, path); }
    }

    pub fn clear(&self, cx: &mut Cx) {
        if let Some(mut panel) = self.borrow_mut() { panel.clear(cx); }
    }

    pub fn action(&self, actions: &Actions) -> QuickLookAction {
        actions.find_widget_action_cast(self.widget_uid())
    }
}

#[derive(Script, ScriptHook, Widget)]
pub struct QuickLookSheet {
    #[deref] view: View,
}

impl QuickLookSheet {
    pub fn set_path(&mut self, cx: &mut Cx, path: impl AsRef<Path>) {
        self.view.quick_look_pane(cx, ids!(pane)).set_path(cx, path);
        self.view.redraw(cx);
    }

    pub fn close(&mut self, cx: &mut Cx) {
        self.view.quick_look_pane(cx, ids!(pane)).clear(cx);
        self.view.redraw(cx);
    }
}

impl Widget for QuickLookSheet {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if let Event::Actions(actions) = event {
            let action = self.view.quick_look_pane(cx, ids!(pane)).action(actions);
            if action != QuickLookAction::None { cx.widget_action(self.widget_uid(), action); }
        }
        self.view.handle_event(cx, event, scope);
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        self.view.draw_walk(cx, scope, walk)
    }
}

impl QuickLookSheetRef {
    pub fn set_path(&self, cx: &mut Cx, path: impl AsRef<Path>) {
        if let Some(mut sheet) = self.borrow_mut() { sheet.set_path(cx, path); }
    }

    pub fn close(&self, cx: &mut Cx) {
        if let Some(mut sheet) = self.borrow_mut() { sheet.close(cx); }
    }

    pub fn action(&self, actions: &Actions) -> QuickLookAction {
        actions.find_widget_action_cast(self.widget_uid())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_presentations_build_and_compile_their_shaders() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            let _ = makepad_platform::shader_error::take();
            crate::script_mod(vm);
            let widgets = vm.module(id!(widgets));
            let value = vm.value(widgets, id!(QuickLookPane));
            let pane = WidgetRef::script_from_value(vm, value);
            let value = vm.value(widgets, id!(QuickLookSheet));
            let sheet = WidgetRef::script_from_value(vm, value);
            assert!(pane.borrow::<QuickLookPane>().is_some());
            assert!(sheet.borrow::<QuickLookSheet>().is_some());
            assert_eq!(makepad_platform::shader_error::take(), None);
            assert_eq!(vm.take_errors(), Vec::<String>::new());
            assert_eq!(vm.take_warnings(), Vec::<String>::new());
        });
    }
}
