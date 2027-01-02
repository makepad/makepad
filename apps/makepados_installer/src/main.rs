//! MakepadOS Installer: the window, the CLI and the close guard. The UI is
//! `InstallerShell` (panels.rs) driven by `AppView` (app_view.rs).
//!
//! `--privileged-op <request>` is the elevated child the installer starts
//! through the macOS administrator sheet: it is answered by the shared core
//! before any window opens. `--makepados-usb-write …` is the elevated USB
//! stick writer (`usb_stick::helper_main`), answered the same way, and
//! `--makepados-store-seed …` the elevated writer of a PC's store partition
//! (`pc_store_seed::helper_main`). `pc-probe`, `pc-install`, `pc-switch` and
//! `pc-uninstall` are the PC installer without a window (`pc_cli`).
//! `--startup-status` inspects the startup disks and `--sync-host-assets`
//! runs the installed stub's normal authorized Sync without opening a window.
//! `--simulate`
//! (or `MAKEPAD_APPLE_INSTALLER_SIMULATE=1`) locks Dry Run on;
//! `MAKEPAD_APPLE_INSTALLER_SIM_ACTIVATED=1` lets a simulated install end
//! as an installed Mac; `=macos-updated` also updates the simulated macOS
//! after it, for the firmware update.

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
                window.inner_size: vec2(760, 620)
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
        if matches!(args.get(1).map(String::as_str), Some("--startup-status" | "--sync-host-assets")) {
            if args.len() != 2 || std::env::var_os("MAKEPAD_APPLE_INSTALLER_SIMULATE").is_some() {
                eprintln!("Use either --startup-status or --sync-host-assets alone on the installed Mac");
                return Some(2);
            }
            return Some(match installed_mac(args[1] == "--sync-host-assets") {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("MakepadOS Installer: {e}");
                    1
                }
            });
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(code) = makepad_app_makepados_installer::vm_image::command_line(&args[1..]) {
            return Some(code);
        }
        if let Some(code) = makepad_app_makepados_installer::pc_cli::command_line(&args[1..]) {
            return Some(code);
        }
        if let Some(code) = makepad_app_makepados_installer::pc_store_seed::helper_main(&args) {
            return Some(code);
        }
        if let Some(code) = makepad_app_makepados_installer::usb_stick::helper_main(&args) {
            return Some(code);
        }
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

fn installed_mac(sync: bool) -> makepad_os_apple_installer::Result<()> {
    use makepad_os_apple_installer::{
        inspect_blessed_dedicated_stub, inspect_host, sync_stub_host_assets, InstallerError, StartupDisks,
    };
    let host = inspect_host(false)?;
    let stub = inspect_blessed_dedicated_stub(&host);
    let disks = StartupDisks::inspect(&host, stub.as_ref())?;
    let default = disks.default_os().map_or("unknown", |os| os.label());
    println!("Default startup disk: {default}. MakepadOS activated: {}", disks.makepados_ready);
    if sync {
        let stub = stub.ok_or_else(|| InstallerError::InvalidTargetPath("No activated MakepadOS stub on this Mac".into()))?;
        eprintln!("Sync requests a pairing key for each connected Bluetooth keyboard, mouse or trackpad. After administrator approval, macOS Keychain may ask separately for each device.");
        println!("{}", sync_stub_host_assets(&host, &stub)?);
    }
    Ok(())
}
