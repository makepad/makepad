//! MakepadOS Installer: the window, the CLI and the close guard. The UI is
//! `InstallerShell` (panels.rs) driven by `AppView` (app_view.rs).
//!
//! `--privileged-op <request>` is the elevated child the installer starts
//! through the macOS administrator sheet: it is answered by the shared core
//! before any window opens. `--simulate` (or
//! `MAKEPAD_APPLE_INSTALLER_SIMULATE=1`) locks Dry Run on.

pub use makepad_widgets;
use makepad_app_makepados_installer::app_view::AppView;
use makepad_widgets::*;

app_main!(
    App,
    font_assets: [
        "makepad_widgets/resources/jetbrains_mono_variable.ttf",
        INTER_FONT_ASSET,
    ]
);

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    startup() do #(App::script_component(vm)){
        ui: Root{
            main_window := Window{
                window.inner_size: vec2(760, 580)
                window.title: "Install MakepadOS"
                pass.clear_color: #0d131c
                body +: {
                    shell := InstallerShell{}
                }
            }
        }
    }
}

#[derive(Script, ScriptHook)]
pub struct App {
    #[live]
    ui: WidgetRef,
    #[rust]
    view: AppView,
}

impl MatchEvent for App {
    fn handle_startup(&mut self, cx: &mut Cx) {
        self.view.start(cx, &self.ui);
    }

    fn handle_actions(&mut self, cx: &mut Cx, actions: &Actions) {
        self.view.handle_actions(cx, &self.ui, actions);
    }
}

impl AppMain for App {
    fn command_line() -> Option<i32> {
        let args: Vec<String> = std::env::args().collect();
        let at = args.iter().position(|a| a == "--privileged-op")?;
        let Some(path) = args.get(at + 1) else {
            eprintln!("--privileged-op needs the request file path");
            return Some(2);
        };
        match makepad_os_apple_installer::run_privileged_op(std::path::Path::new(path)) {
            Ok(()) => Some(0),
            Err(e) => {
                eprintln!("privileged operation refused: {e}");
                Some(1)
            }
        }
    }

    fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
        #[cfg(feature = "tweaker")]
        makepad_widgets_tweaker::link(vm);
        crate::makepad_widgets::script_mod(vm);
        makepad_app_makepados_installer::script_mod(vm);
        self::script_mod(vm)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
        if let Event::WindowCloseRequested(close) = event {
            if self.view.is_busy() {
                close.accept_close.set(false);
                self.view.close_blocked(cx, &self.ui);
            }
        }
        if !self.view.started() && !matches!(event, Event::Startup | Event::Shutdown) {
            self.view.start(cx, &self.ui);
        }
        self.view.handle_event(cx, &self.ui, event);
        self.match_event(cx, event);
        self.ui.handle_event(cx, event, &mut Scope::empty());
    }
}
