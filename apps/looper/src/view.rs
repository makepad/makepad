use crate::drop::{overlay_text, verdict, DropVerdict};
use makepad_widgets::*;
use std::path::{Path, PathBuf};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.LooperViewBase = #(LooperView::register_widget(vm))
    mod.widgets.LooperView = set_type_default() do mod.widgets.LooperViewBase{
        width: Fill height: Fill flow: Overlay
        align: Align{x: 0.5 y: 0.5}
        player := VideoPlayer{
            video +: { is_looping: true }
            controls +: {
                // Hidden until a clip opens: an empty window shows only its one line.
                visible: false
                picture_gestures: false
                wide_from: 100000.0
                top_row +: {
                    leading +: {
                        fullscreen_button := PlayerGlass{
                            width: Fit height: 40
                            padding: Inset{left: 16 right: 16}
                            cursor: MouseCursor.Hand grab_key_focus: false
                            draw_bg +: {corner_radius: 20.0}
                            fullscreen_label := PlayerClock{
                                text: "Full screen"
                                draw_text +: {text_style: theme.font_regular{font_size: 12}}
                            }
                        }
                    }
                    volume_pill +: {
                        width: 180 height: 48
                        draw_bg +: {corner_radius: 24.0}
                    }
                }
                bottom_row +: {
                    bar +: {
                        height: 52
                        draw_bg +: {corner_radius: 26.0}
                        skip_button +: { visible: false }
                    }
                }
            }
        }
        empty := Label{
            text: "Drop a video here"
            draw_text +: {
                color: #xffffffcc
                text_style: theme.font_regular{font_size: 16}
            }
        }
        drop_veil := RectView{
            visible: false width: Fill height: Fill
            align: Align{x: 0.5 y: 0.5}
            draw_bg +: {color: #x00000099}
            drop_chip := PlayerGlass{
                width: Fit height: 56
                padding: Inset{left: 24 right: 24}
                draw_bg +: {corner_radius: 28.0}
                drop_text := PlayerClock{text: ""}
            }
        }
    }
}

/// What the view asks of the app, which owns the window.
#[derive(Clone, Debug, Default)]
pub enum LooperAction {
    /// Something the state file holds changed: a clip began, the volume or the mute moved.
    Changed { path: Option<PathBuf>, volume: f64, muted: bool },
    /// F, Return or the chip: fullscreen on the window's screen, and back.
    ToggleFullscreen,
    /// Escape: leave fullscreen, or quit a windowed looper.
    LeaveFullscreenOrQuit,
    #[default]
    None,
}

#[derive(Script, ScriptHook, Widget)]
pub struct LooperView {
    #[source]
    source: ScriptObjectRef,
    #[deref]
    view: View,
    #[rust]
    path: Option<PathBuf>,
    #[rust]
    good: Option<PathBuf>,
    #[rust]
    verdict: DropVerdict,
    #[rust]
    error_text: Option<String>,
    #[rust]
    error_timer: Timer,
    #[rust]
    last_changed: String,
    #[rust]
    forced_mute: bool,
    #[rust]
    fullscreen: bool,
    #[rust]
    pointer_hidden: bool,
}

impl Widget for LooperView {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        if let Event::KeyDown(key) = event {
            self.handle_key(cx, key);
        }
        let actions = cx.capture_actions(|cx| self.view.handle_event(cx, event, scope));
        if self.view.view(cx, ids!(fullscreen_button)).finger_up(&actions)
            .is_some_and(|fe| fe.is_over && !fe.cancelled)
        {
            cx.widget_action(self.widget_uid(), LooperAction::ToggleFullscreen);
        }
        let mut settings_changed = matches!(event, Event::Startup)
            || matches!(event, Event::KeyDown(key) if matches!(key.key_code, KeyCode::KeyM | KeyCode::ArrowUp | KeyCode::ArrowDown));
        let mut began = false;
        if !actions.is_empty() {
            let controls = self.view.player_controls(cx, ids!(controls));
            if actions.filter_widget_actions_cast::<PlayerControlsAction>(controls.widget_uid())
                .any(|action| matches!(action, PlayerControlsAction::Volume(_) | PlayerControlsAction::ToggleMute))
            {
                self.forced_mute = false;
                settings_changed = true;
            }
            let video = self.view.video_player(cx, ids!(player)).video(cx);
            began = actions.filter_widget_actions_cast::<VideoAction>(video.widget_uid())
                .any(|action| matches!(action, VideoAction::PlaybackBegan));
        }
        cx.extend_actions(actions);
        self.handle_drop(cx, event);
        if began && self.path != self.good {
            self.good.clone_from(&self.path);
            settings_changed = true;
        }
        self.handle_playback_error(cx, event);
        if settings_changed {
            self.emit_changed(cx);
        }
        self.update_pointer(cx);
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        self.view.draw_walk(cx, scope, walk)
    }
}

impl LooperView {
    /// The saved path already passed PlaybackBegan on an earlier run.
    pub fn set_last_played(&mut self, path: Option<PathBuf>) {
        self.good = path;
    }

    pub fn open(&mut self, cx: &mut Cx, path: &Path) {
        if self.error_text.take().is_some() {
            cx.stop_timer(std::mem::take(&mut self.error_timer));
            self.update_veil(cx);
        }
        self.path = Some(path.to_path_buf());
        let player = self.view.video_player(cx, ids!(player));
        player.open(cx, &path.to_string_lossy());
        player.set_controls_enabled(cx, true);
        self.view.widget(cx, ids!(empty)).set_visible(cx, false);
    }

    pub fn set_volume(&mut self, cx: &mut Cx, volume: f64, muted: bool) {
        let player = self.view.video_player(cx, ids!(player));
        player.set_volume(cx, volume);
        player.set_muted(cx, muted);
    }

    pub fn force_mute(&mut self, cx: &mut Cx) {
        let player = self.view.video_player(cx, ids!(player));
        self.forced_mute = !player.is_muted();
        player.set_muted(cx, true);
    }

    pub fn set_fullscreen(&mut self, cx: &mut Cx, fullscreen: bool) {
        if self.fullscreen != fullscreen {
            self.fullscreen = fullscreen;
            let label = if fullscreen { "Window" } else { "Full screen" };
            self.view.label(cx, ids!(fullscreen_label)).set_text(cx, label);
        }
        self.update_pointer(cx);
    }

    pub fn controls_shown(&self, cx: &mut Cx) -> bool {
        self.view.widget(cx, ids!(controls)).visible()
            && self.view.player_controls(cx, ids!(controls)).is_shown()
    }

    pub fn drag_clients(&self, cx: &mut Cx) -> Vec<WidgetRef> {
        if self.controls_shown(cx) {
            vec![
                self.view.widget(cx, ids!(bar)),
                self.view.widget(cx, ids!(volume_pill)),
                self.view.widget(cx, ids!(fullscreen_button)),
            ]
        } else {
            Vec::new()
        }
    }

    fn handle_drop(&mut self, cx: &mut Cx, event: &Event) {
        if !matches!(event, Event::Drag(_) | Event::Drop(_) | Event::DragEnd) {
            return;
        }
        match event.drag_hits(cx, self.view.area()) {
            DragHit::Drag(d) if d.state != DragState::Out => {
                let next = item_verdict(&d.items);
                *d.response.lock().unwrap() = match next {
                    DropVerdict::Play { .. } | DropVerdict::Unknown => DragResponse::Copy,
                    _ => DragResponse::None,
                };
                self.set_verdict(cx, next);
            }
            DragHit::Drop(d) => {
                self.set_verdict(cx, DropVerdict::Nothing);
                match item_verdict(&d.items) {
                    DropVerdict::Play { path, .. } => self.open(cx, Path::new(&path)),
                    DropVerdict::NotVideo { name } => log!("looper: dropped {name}: not a video"),
                    _ => log!("looper: dropped item: not a video"),
                }
            }
            _ => self.set_verdict(cx, DropVerdict::Nothing),
        }
    }

    fn set_verdict(&mut self, cx: &mut Cx, next: DropVerdict) {
        if self.verdict != next {
            self.verdict = next;
            self.update_veil(cx);
        }
    }

    fn update_veil(&mut self, cx: &mut Cx) {
        let drag_text = overlay_text(&self.verdict);
        let text = drag_text.as_ref().or(self.error_text.as_ref());
        if let Some(text) = text {
            self.view.label(cx, ids!(drop_text)).set_text(cx, text);
        }
        self.view.widget(cx, ids!(drop_veil)).set_visible(cx, text.is_some());
    }

    fn handle_playback_error(&mut self, cx: &mut Cx, event: &Event) {
        if self.error_timer.is_event(event).is_some() {
            self.error_timer = Timer::empty();
            self.error_text = None;
            if self.verdict == DropVerdict::Nothing {
                self.update_veil(cx);
            }
        }
        if !matches!(event, Event::VideoDecodingError(_)) {
            return;
        }
        let Some(path) = self.path.as_ref() else { return };
        if self.view.video_player(cx, ids!(player)).video(cx).last_error().is_none() {
            return;
        }
        let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
        let message = format!("Cannot play {name}");
        let previously_played = self.path == self.good;
        if !previously_played {
            if let Some(good) = self.good.clone() {
                self.open(cx, &good);
            }
        }
        cx.stop_timer(std::mem::take(&mut self.error_timer));
        if !previously_played {
            self.error_timer = cx.start_timeout(4.0);
        }
        self.error_text = Some(message);
        self.update_veil(cx);
    }

    fn emit_changed(&mut self, cx: &mut Cx) {
        let player = self.view.video_player(cx, ids!(player));
        let volume = (player.volume() * 1000.0).round() / 1000.0;
        let muted = !self.forced_mute && player.is_muted();
        let key = format!("{:?} {volume:.3} {muted}", self.good);
        if self.last_changed != key {
            self.last_changed = key;
            cx.widget_action(self.widget_uid(), LooperAction::Changed {
                path: self.good.clone(), volume, muted,
            });
        }
    }

    fn update_pointer(&mut self, cx: &mut Cx) {
        let hide = crate::pointer_hidden(self.fullscreen, self.controls_shown(cx), self.path.is_some());
        if hide != self.pointer_hidden {
            self.pointer_hidden = hide;
            cx.set_cursor(if hide { MouseCursor::Hidden } else { MouseCursor::Default });
            log!("looper: pointer hidden {hide}");
        }
    }

    fn handle_key(&mut self, cx: &mut Cx, key: &KeyEvent) {
        let player = self.view.video_player(cx, ids!(player));
        match key.key_code {
            KeyCode::KeyF | KeyCode::ReturnKey => {
                cx.widget_action(self.widget_uid(), LooperAction::ToggleFullscreen);
            }
            KeyCode::Escape => {
                cx.widget_action(self.widget_uid(), LooperAction::LeaveFullscreenOrQuit);
            }
            KeyCode::KeyQ => cx.quit(),
            KeyCode::ArrowUp | KeyCode::ArrowDown => {
                let delta = if key.key_code == KeyCode::ArrowUp { 0.05 } else { -0.05 };
                player.set_volume(cx, player.volume() + delta);
                self.forced_mute = false;
            }
            KeyCode::KeyM => {
                player.set_muted(cx, !player.is_muted());
                self.forced_mute = false;
            }
            KeyCode::ArrowLeft | KeyCode::ArrowRight => {
                let step = if key.modifiers.shift { 30.0 } else { 5.0 };
                let delta = if key.key_code == KeyCode::ArrowLeft { -step } else { step };
                let here = player.video(cx).current_position_ms() as f64 / 1000.0;
                player.seek(cx, here + delta);
            }
            _ => return,
        }
        self.view.player_controls(cx, ids!(controls)).wake(cx);
    }
}

fn item_verdict(items: &[DragItem]) -> DropVerdict {
    let paths = items.iter().filter_map(|item| match item {
        DragItem::FilePath { path, .. } => Some(path.as_str()),
        _ => None,
    });
    // This flag is used only if paths is empty; in that case every item is a non-file.
    verdict(paths, !items.is_empty())
}
