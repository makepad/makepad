//! System Settings — the standalone window around `SettingsView`.
//!
//! `--pane <name>` opens a pane, `--tab <theme|gradient|shader|image|ai>`
//! looks at one wallpaper source.

use makepad_ai_services::port::{AiServicePort, PortEvent};
use makepad_app_settings::panes::{wallpaper::SourceTab, Pane};
use makepad_app_settings::{module, SettingsView};
pub use makepad_widgets;
use makepad_widgets::*;

app_main!(App);

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    startup() do #(App::script_component(vm)){
        ui: Root{
            main_window := Window{
                window.title: "System Settings"
                window.inner_size: vec2(920, 640)
                pass +: {clear_color: theme.color_bg_app}
                body +: {
                    padding: 0
                    margin: 0
                    spacing: 0
                    settings := SettingsView{}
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
    ai_port: Option<AiServicePort>,
}

impl App {
    fn drain_ai_port(&mut self, cx: &mut Cx, event: &Event) {
        let events = match self.ai_port.as_mut() {
            Some(port) => port.handle_event(cx, event),
            None => return,
        };
        for ev in events {
            if let PortEvent::Call(call) = ev {
                let result = self
                    .ui
                    .widget(cx, ids!(settings))
                    .borrow_mut::<SettingsView>()
                    .map(|mut view| module::answer(cx, &mut view, &call))
                    .unwrap_or_else(|| {
                        makepad_ai_services::wire::ToolResult::unavailable(&call.call_id, "the settings window is gone")
                    });
                if let Some(port) = self.ai_port.as_ref() {
                    port.reply(result);
                }
            }
        }
    }
}

impl MatchEvent for App {
    fn handle_startup(&mut self, cx: &mut Cx) {
        self.ai_port = AiServicePort::open(cx, module::manifest());
        let args: Vec<String> = std::env::args().collect();
        let value = |name: &str| args.iter().position(|a| a == name).and_then(|at| args.get(at + 1));
        if let Some(mut view) = self.ui.widget(cx, ids!(settings)).borrow_mut::<SettingsView>() {
            // a tab opens the wallpaper page, so a named pane comes after it
            if let Some(tab) = value("--tab").and_then(|name| SourceTab::from_name(name)) {
                view.open_tab(cx, tab);
            }
            if let Some(pane) = value("--pane").and_then(|name| Pane::from_name(name)) {
                view.open_pane(cx, pane);
            }
        }
    }
}

impl AppMain for App {
    fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
        #[cfg(feature = "tweaker")]
        makepad_widgets_tweaker::link(vm);
        makepad_widgets::script_mod(vm);
        makepad_app_settings::script_mod(vm);
        self::script_mod(vm)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
        if matches!(event, Event::Custom(json)
            if matches!(makepad_wm_api::WmEvent::parse(json), Some(makepad_wm_api::WmEvent::CloseRequested)))
        {
            cx.quit();
            return;
        }
        self.drain_ai_port(cx, event);
        self.match_event(cx, event);
        self.ui.handle_event(cx, event, &mut Scope::empty());
    }
}
