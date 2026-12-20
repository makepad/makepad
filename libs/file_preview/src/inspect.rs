#![forbid(unsafe_code)]
//! Visual check for the shared sheet. Pass one or more paths and use
//! the arrow keys to retarget the same in-process preview. Pass --pane
//! to inspect the compact embedded view instead.
pub use makepad_widgets;
use makepad_file_preview::*;
use makepad_widgets::*;
use std::path::PathBuf;

app_main!(App);

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    startup() do #(App::script_component(vm)){
        ui: Root{
            main := Window{
                window.title: "Quick Look"
                window.inner_size: vec2(860, 620)
                pass.clear_color: theme.color_bg_app
                body +: {
                    flow: Overlay
                    align: Align{x: 0.5 y: 0.5}
                    compact := QuickLookPane{visible: false width: 320 height: 440}
                    preview := QuickLookSheet{}
                }
            }
        }
    }
}

#[derive(Script, ScriptHook)]
pub struct App {
    #[live] ui: WidgetRef,
    #[rust] paths: Vec<PathBuf>,
    #[rust] index: usize,
    #[rust] compact: bool,
}

impl App {
    fn select(&self, cx: &mut Cx) {
        let path = &self.paths[self.index];
        if self.compact {
            self.ui.quick_look_pane(cx, ids!(compact)).set_path(cx, path);
        } else {
            self.ui.quick_look_sheet(cx, ids!(preview)).set_path(cx, path);
        }
    }
}

impl AppMain for App {
    fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
        makepad_widgets::script_mod(vm);
        makepad_file_preview::script_mod(vm);
        self::script_mod(vm)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
        match event {
            Event::Startup => {
                for arg in std::env::args_os().skip(1) {
                    if arg == "--pane" {
                        self.compact = true;
                        self.ui.widget(cx, ids!(compact)).set_visible(cx, true);
                    } else if !arg.to_string_lossy().starts_with("--") {
                        self.paths.push(arg.into());
                    }
                }
                if self.paths.is_empty() {
                    self.paths.push(PathBuf::from("libs/file_preview/src/detect.rs"));
                }
                self.select(cx);
            }
            Event::KeyDown(e) if !self.paths.is_empty() && matches!(e.key_code, KeyCode::ArrowLeft | KeyCode::ArrowRight) => {
                let step = if e.key_code == KeyCode::ArrowLeft { self.paths.len() - 1 } else { 1 };
                self.index = (self.index + step) % self.paths.len();
                self.select(cx);
            }
            Event::Actions(actions) => {
                let action = if self.compact {
                    self.ui.quick_look_pane(cx, ids!(compact)).action(actions)
                } else {
                    self.ui.quick_look_sheet(cx, ids!(preview)).action(actions)
                };
                match action {
                    QuickLookAction::Closed => cx.quit(),
                    QuickLookAction::Open(_) => log!("Open requested"),
                    QuickLookAction::None => {}
                }
            }
            _ => {}
        }
        self.ui.handle_event(cx, event, &mut Scope::empty());
    }
}
