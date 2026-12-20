//! The standalone window: `makepad-app-codedb [package] [--select <symbol>]
//! [--mode inspector|graph|slice|audit]`.

pub use makepad_widgets;
use makepad_app_codedb::{view::Mode, CodeDbView};
use makepad_widgets::*;

app_main!(App);

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    startup() do #(App::script_component(vm)){
        ui: Root{
            main_window := Window{
                window.title: "CodeDB"
                window.inner_size: vec2(1320, 820)
                pass.clear_color: mod.theme.color_bg_app
                body +: {
                    padding: 0 spacing: 0
                    codedb := CodeDbView{}
                }
            }
        }
    }
}

#[derive(Script, ScriptHook)]
pub struct App {
    #[live]
    ui: WidgetRef,
}

/// (package, symbol, mode) from the command line.
fn arguments(args: impl Iterator<Item = String>) -> (Option<String>, Option<String>, Option<Mode>) {
    let (mut package, mut select, mut mode) = (None, None, None);
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--select" => select = args.next(),
            "--mode" => mode = args.next().and_then(|m| Mode::parse(&m)),
            flag if flag.starts_with('-') => {}
            _ => package = package.or(Some(arg)),
        }
    }
    (package, select, mode)
}

impl MatchEvent for App {
    fn handle_startup(&mut self, cx: &mut Cx) {
        makepad_wm_api::set_title(cx, "CodeDB");
        if let Some(mut view) = self.ui.widget(cx, ids!(codedb)).borrow_mut::<CodeDbView>() {
            let (package, select, mode) = arguments(std::env::args().skip(1));
            view.configure(package, select, mode);
            view.ensure_started(cx);
        }
    }

    fn handle_actions(&mut self, _cx: &mut Cx, _actions: &Actions) {}
}

impl AppMain for App {
    fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
        #[cfg(feature = "tweaker")]
        makepad_widgets_tweaker::link(vm);
        makepad_widgets::script_mod(vm);
        makepad_app_codedb::script_mod(vm);
        self::script_mod(vm)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
        if let Event::Custom(json) = event {
            if let Some(makepad_wm_api::WmEvent::CloseRequested) = makepad_wm_api::WmEvent::parse(json) {
                cx.quit();
                return;
            }
        }
        self.match_event(cx, event);
        self.ui.handle_event(cx, event, &mut Scope::empty());
    }
}

#[cfg(test)]
mod desktop_style_tests {
    include!("../../../widgets/tests/support/app_style.rs");
}
