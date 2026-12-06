//! Standalone Mail. Gmail by default; `--apple-mail` (or `--mail-root <DIR>`)
//! opens a folder of Apple Mail read-only, and `--demo` the demo mailbox.
//! `--ai-demo` shows the AI virtual mailboxes with a sample one, offline: no
//! account, no Google, its files in a scratch folder of the run.
//!
//! The mailbox has a second window, Bookkeeping & VAT. It is made when the
//! mailbox asks for it, hidden when it is closed, and ends with the main one.

pub use makepad_widgets;
use makepad_ai_services::port::{AiServicePort, PortEvent};
use makepad_app_mail::{
    ai,
    bookkeeping::BookkeepingAction,
    bookkeeping_window::BookkeepingView,
    mailbox_view::{MailboxView, MailboxViewAction},
    source::LocalConfig,
    view::MailView,
};
use makepad_strict_json::Value;
use makepad_widgets::*;

// The spreadsheet of an AI virtual mailbox draws its cells in the code font.
app_main!(App, font_assets: ["makepad_widgets/resources/jetbrains_mono_variable.ttf"]);

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    startup() do #(App::script_component(vm)){
        ui: Root{
            main_window := Window{
                window.title: "Mail"
                window.inner_size: vec2(1360, 860)
                pass +: { clear_color: theme.color_bg_app }
                body +: {
                    padding: 0 margin: 0 spacing: 0 flow: Overlay
                    mail := MailView{}
                    mailbox_view := MailboxView{visible: false}
                }
            }
            // The books of the mailbox. Not made until asked for.
            bookkeeping_window := Window{
                create_on_start: false
                window.title: "Bookkeeping & VAT"
                window.inner_size: vec2(1520, 920)
                pass +: { clear_color: theme.color_bg_app }
                body +: {
                    padding: 0 margin: 0 spacing: 0
                    bookkeeping := BookkeepingView{}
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
    #[rust]
    ai_context: String,
    #[rust]
    closing: bool,
    /// The real mailbox (Gmail or Apple Mail) shows, not the demo.
    #[rust]
    mailbox_mode: bool,
    /// The mailbox and the books were told that the app is going.
    #[rust]
    shut_down: bool,
}

impl App {
    /// The app is going. The books first: the draft being written and a
    /// spreadsheet's last edits are saved, a sign-in waiting for its
    /// browser, the worker's requests in flight, the AI scanner, the
    /// bookkeeping worker, a PDF being parsed and the assistant's fleet
    /// probes are stopped. Both views wait for their last save here.
    fn shutdown_mailbox(&mut self, cx: &mut Cx) {
        if !self.mailbox_mode || std::mem::replace(&mut self.shut_down, true) {
            return;
        }
        if let Some(mut view) = self.ui.child_by_path(ids!(bookkeeping)).borrow_mut::<BookkeepingView>() {
            view.shutdown(cx);
        }
        if let Some(mut view) = self.ui.child_by_path(ids!(mailbox_view)).borrow_mut::<MailboxView>() {
            view.shutdown(cx);
        }
        makepad_ai_hub::hub_chat::stop_fleet_probes();
    }

    fn ai_summary(&self, cx: &mut Cx) -> String {
        self.ui
            .widget(cx, ids!(mail))
            .borrow::<MailView>()
            .map(|view| view.ai_summary())
            .unwrap_or_default()
    }

    fn ai_answer(&self, cx: &mut Cx, call: &makepad_ai_services::wire::ServiceCall) -> makepad_ai_services::wire::ToolResult {
        self.ui
            .widget(cx, ids!(mail))
            .borrow::<MailView>()
            .map(|view| view.ai_answer(call))
            .unwrap_or_else(|| {
                makepad_ai_services::wire::ToolResult::unavailable(&call.call_id, "mail is gone")
            })
    }

    fn refresh_ai_context(&mut self, cx: &mut Cx) {
        if self.ai_port.is_none() {
            return;
        }
        let text = self.ai_summary(cx);
        if text == self.ai_context {
            return;
        }
        self.ai_context = text.clone();
        if let Some(port) = self.ai_port.as_ref() {
            port.set_context(&text);
        }
    }

    fn drain_ai_port(&mut self, cx: &mut Cx, event: &Event) {
        let events = match self.ai_port.as_mut() {
            Some(port) => port.handle_event(cx, event),
            None => return,
        };
        for ev in events {
            match ev {
                PortEvent::Registered(endpoint) => {
                    log!("mail: AI service registered as {}", endpoint.as_str());
                    self.ai_context.clear();
                    self.refresh_ai_context(cx);
                }
                PortEvent::Call(call) => {
                    let result = self.ai_answer(cx, &call);
                    if let Some(port) = self.ai_port.as_ref() {
                        port.reply(result);
                    }
                }
                PortEvent::Cancel { .. } | PortEvent::ChatOpen { .. } => {}
                PortEvent::Subscribe { .. } | PortEvent::Unsubscribe { .. } => {}
            }
        }
    }
}

fn size_from_args(args: &[String]) -> Option<Vec2d> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let value = match arg.strip_prefix("--size=") {
            Some(value) => value,
            None if arg == "--size" => args.next()?,
            None => continue,
        };
        let (width, height) = value.split_once(['x', 'X'])?;
        return Some(dvec2(width.trim().parse().ok()?, height.trim().parse().ok()?));
    }
    None
}

fn is_close_requested(json: &str) -> bool {
    let Ok(value) = makepad_strict_json::parse(json.as_bytes()) else {
        return false;
    };
    let Some(wm) = value.get("wm") else {
        return false;
    };
    match wm {
        Value::Obj(pairs) => pairs.iter().any(|(k, v)| {
            k == "CloseRequested" && matches!(v, Value::Arr(items) if items.is_empty())
        }),
        _ => false,
    }
}

impl MatchEvent for App {
    fn handle_startup(&mut self, cx: &mut Cx) {
        let args: Vec<_> = std::env::args().collect();
        // `--size WxH` (or `--size=WxH`) sets the window size at start, so the
        // layout's breakpoints can be checked without resizing by hand.
        if let Some(size) = size_from_args(&args) {
            self.ui.window(cx, ids!(main_window)).resize(cx, size);
        }
        let has = |flag: &str| args.iter().any(|a| a == flag);
        self.mailbox_mode = !has("--demo");
        if self.mailbox_mode {
            // Resolve the initial, hidden child before the indexed tree has been drawn.
            let mailbox = self.ui.child_by_path(ids!(mailbox_view));
            if let Some(mut view) = mailbox.borrow_mut::<MailboxView>() {
                // Apple Mail is an explicit choice: its folder needs Full
                // Disk Access, which a default start never asks for.
                if has("--ai-demo") {
                    let dir = std::env::temp_dir().join(format!("makepad-mail-ai-demo-{}", std::process::id()));
                    view.configure_ai_demo(dir);
                    log!("mail: AI virtual mailboxes, sample data, offline");
                } else if has("--apple-mail") || has("--mail-root") {
                    let arg = |key: &str| args.iter().position(|a| a == key).and_then(|i| args.get(i+1)).map(std::path::PathBuf::from);
                    // A test instance reads the mail in its own home, never the person's.
                    let home = std::env::var_os("MAKEPAD_TEST_HOME")
                        .map(std::path::PathBuf::from)
                        .filter(|home| home.is_absolute())
                        .or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from))
                        .unwrap_or_default();
                    view.configure_apple_mail(LocalConfig::for_mail_root(
                        arg("--mail-root").unwrap_or_else(|| home.join("Library/Mail")),
                        arg("--mail-cache"),
                    ));
                    log!("mail: Apple Mail folder, read-only");
                } else {
                    view.configure_gmail();
                    log!("mail: Gmail");
                }
                // This app has the window the books open in.
                view.enable_bookkeeping(cx);
            } else {
                error!("mail: the mailbox view was not created");
                return;
            }
            self.ui.child_by_path(ids!(mail)).set_visible(cx, false);
            mailbox.set_visible(cx, true);
            // Private mailbox contents are not registered with the demo AI bus.
            return;
        }
        self.ai_port = AiServicePort::open(cx, ai::manifest());
        if let Some(mut view) = self.ui.widget(cx, ids!(mail)).borrow_mut::<MailView>() {
            view.set_storage(cx.storage("mail"));
        }
    }

    fn handle_actions(&mut self, cx: &mut Cx, actions: &Actions) {
        if !self.mailbox_mode {
            return;
        }
        let mailbox = self.ui.child_by_path(ids!(mailbox_view));
        let bookkeeping = self.ui.child_by_path(ids!(bookkeeping));
        for action in actions.filter_widget_actions_cast::<MailboxViewAction>(mailbox.widget_uid()) {
            match action {
                MailboxViewAction::OpenBookkeeping(context) => {
                    if let Some(mut view) = bookkeeping.borrow_mut::<BookkeepingView>() {
                        view.configure_context(cx, context);
                    }
                    self.ui.window(cx, ids!(bookkeeping_window)).show(cx);
                }
                // The account's caches go next: the books let go of its
                // mail first. Their own `.xlsx` files are never deleted.
                MailboxViewAction::SigningOut => {
                    if let Some(mut view) = bookkeeping.borrow_mut::<BookkeepingView>() {
                        view.clear_mail_client(cx);
                    }
                }
                MailboxViewAction::None => {}
            }
        }
        for action in actions.filter_widget_actions_cast::<BookkeepingAction>(bookkeeping.widget_uid()) {
            if let BookkeepingAction::OpenEmailInMainWindow { msg_key } = action {
                if let Some(mut view) = mailbox.borrow_mut::<MailboxView>() {
                    view.focus_message_by_key(cx, &msg_key);
                }
                self.ui.window(cx, ids!(main_window)).show(cx);
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn native_mail_dark_appearance() -> bool {
    // the same host answer as the standalone workspace appearance picker; contrast variants
    // resolve to the corresponding light/dark theme
    makepad_widgets::makepad_platform::host_dark().unwrap_or(false)
}

impl AppMain for App {
    fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
        #[cfg(target_os = "macos")]
        {
            let dark = native_mail_dark_appearance();
            if desktop_style::install_default(vm, |_| {
                desktop_style::StyleSheet::load(desktop_style::DesktopStyle::Macos.sheet(dark))
            }) {
                log!("mail: using macOS {} appearance", if dark { "dark" } else { "light" });
            }
        }
        #[cfg(feature = "tweaker")]
        makepad_widgets_tweaker::link(vm);
        makepad_widgets::script_mod(vm);
        makepad_app_mail::script_mod(vm);
        self::script_mod(vm)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
        // Quit and a signal end the app with this event and no close
        // request before it.
        if let Event::Shutdown = event {
            self.shutdown_mailbox(cx);
        }
        if let (Event::WindowCloseRequested(request), true) = (event, self.mailbox_mode) {
            if self.ui.window(cx, ids!(bookkeeping_window)).window_id() == Some(request.window_id) {
                // The books' window is put away, not closed: its edits are
                // sent to be written, the assistant stops, and the mailbox
                // shows it again as it was.
                request.accept_close.set(false);
                if let Some(mut view) = self.ui.child_by_path(ids!(bookkeeping)).borrow_mut::<BookkeepingView>() {
                    view.flush_and_pause(cx);
                }
                self.ui.window(cx, ids!(bookkeeping_window)).set_visible(cx, false);
                return;
            }
            if self.ui.window(cx, ids!(main_window)).window_id() == Some(request.window_id) {
                // The main window ends the app, also while the books' window
                // is open or put away.
                self.shutdown_mailbox(cx);
                cx.quit();
                return;
            }
        }
        if let Event::Custom(json) = event {
            if is_close_requested(json) {
                if self.mailbox_mode {
                    self.shutdown_mailbox(cx);
                    cx.quit();
                    return;
                }
                let ready = self
                    .ui
                    .widget(cx, ids!(mail))
                    .borrow_mut::<MailView>()
                    .map(|mut view| view.request_close(cx))
                    .unwrap_or(true);
                if ready {
                    cx.quit();
                } else {
                    self.closing = true;
                }
                return;
            }
        }
        self.drain_ai_port(cx, event);
        self.match_event(cx, event);
        self.ui.handle_event(cx, event, &mut Scope::empty());
        if self.closing {
            let quit = self
                .ui
                .widget(cx, ids!(mail))
                .borrow::<MailView>()
                .map(|view| view.should_quit())
                .unwrap_or(true);
            if quit {
                cx.quit();
            }
        }
        self.refresh_ai_context(cx);
    }
}
