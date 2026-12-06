//! browser: a Chrome-like browser as a plain full-window Makepad app.
//! The page is rendered by CEF (GPU-accelerated into a shared IOSurface
//! texture) or by the pure-Rust native engine (`--native`, and wherever there
//! is no browser host); every bit of chrome is Makepad. Runs standalone or
//! inside makepad-app-wm / Studio tiles via the shared --stdin-loop client
//! runtime.

pub use makepad_widgets;
use makepad_ai_services::port::{AiServicePort, PortEvent};
use makepad_browser_view::BrowserViews;
use makepad_widgets::*;

mod ai;
mod chrome;
mod native_backend;
mod tabs;
mod theme;
mod webview;

use chrome::{TabStrip, TabStripAction};
use tabs::TabId;
use std::cell::RefCell;
use theme::Palette;
use webview::{EngineMode, WebView, WebViewAction};

app_main!(App);

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    load_all_resources() do #(App::script_component(vm)){
        ui: Root{
            main_window := Window{
                window.inner_size: vec2(1280, 860)
                window.title: "browser"
                body +: {
                    flow: Overlay
                    View{
                        width: Fill
                        height: Fill
                        flow: Down
                        tab_strip := TabStrip{}
                        toolbar := MpToolbar{}
                        webview := WebView{}
                        console_panel := MpConsolePanel{}
                        status_bar := MpStatusBar{}
                    }
                    // The ⋮ menu: a square panel under the button.
                    menu_layer := View{
                        width: Fill
                        height: Fill
                        flow: Right
                        align: Align{x: 1.0 y: 0.0}
                        padding: Inset{top: 78 right: 6 left: 0 bottom: 0}
                        menu := SolidView{
                            visible: false
                            width: 240
                            height: Fit
                            flow: Down
                            padding: Inset{top: 4 bottom: 4 left: 0 right: 0}
                            draw_bg +: {
                                color: mod.theme.color_bg_app
                            }
                            menu_new_tab := MpMenuItem{text: "New tab"}
                            menu_close_tab := MpMenuItem{text: "Close tab"}
                            menu_reload := MpMenuItem{text: "Reload"}
                            Hr{}
                            menu_native_showcase := MpMenuItem{text: "Native test page"}
                            menu_console := MpMenuItem{text: "Developer console"}
                            menu_gpu := MpMenuItem{text: "chrome://gpu"}
                            menu_about := MpMenuItem{text: "About browser"}
                        }
                    }
                }
            }
        }
    }
}

thread_local! {
    static PALETTE: RefCell<Option<Palette>> = const { RefCell::new(None) };
}

static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Milliseconds since `main` started (startup measurements).
pub fn uptime_ms() -> u128 {
    START.get_or_init(std::time::Instant::now).elapsed().as_millis()
}

/// Microseconds since `main` started (resize tracing).
pub fn uptime_us() -> u128 {
    START.get_or_init(std::time::Instant::now).elapsed().as_micros()
}

fn palette() -> Palette {
    PALETTE.with(|p| {
        p.borrow().as_ref()
            .expect("browser system theme registered before use")
            .clone()
    })
}

/// Cmd shortcuts the browser chrome owns (never forwarded to the page).
pub fn is_app_shortcut(key_event: &KeyEvent) -> bool {
    if console_shortcut(key_event) || (key_event.modifiers.control && key_event.key_code==KeyCode::Tab) {return true;}
    if !key_event.modifiers.logo {
        return false;
    }
    matches!(
        key_event.key_code,
        KeyCode::KeyT
            | KeyCode::KeyW
            | KeyCode::KeyL
            | KeyCode::KeyR
            | KeyCode::KeyN
            | KeyCode::LBracket
            | KeyCode::RBracket
            | KeyCode::Key1
            | KeyCode::Key2
            | KeyCode::Key3
            | KeyCode::Key4
            | KeyCode::Key5
            | KeyCode::Key6
            | KeyCode::Key7
            | KeyCode::Key8
            | KeyCode::Key9
    )
}

fn console_shortcut(ke: &KeyEvent) -> bool {
    ke.key_code==KeyCode::F12 || (ke.modifiers.logo && ke.modifiers.alt && ke.key_code==KeyCode::KeyJ)
}

/// The engine asked for: `--native` or `--cef`, else
/// `MAKEPAD_BROWSER_ENGINE=native|cef`, else whatever the machine has.
fn engine_mode() -> EngineMode {
    let flag = std::env::args().skip(1).find_map(|arg| match arg.as_str() {
        "--native" => Some(EngineMode::Native),
        "--cef" => Some(EngineMode::Cef),
        _ => None,
    });
    flag.unwrap_or_else(|| match std::env::var("MAKEPAD_BROWSER_ENGINE").as_deref() {
        Ok("native") => EngineMode::Native,
        Ok("cef") => EngineMode::Cef,
        _ => EngineMode::Auto,
    })
}

/// The `file:` address of a file named on the command line.
fn file_url(arg: &str) -> Option<String> {
    if arg.contains("://") {
        return None;
    }
    let path = std::fs::canonicalize(arg).ok()?;
    let path = path.to_string_lossy().replace('\\', "/");
    let path = path.strip_prefix("//?/").unwrap_or(&path);
    let mut url = String::from(if path.starts_with('/') { "file://" } else { "file:///" });
    for c in path.chars() {
        match c {
            '%' => url.push_str("%25"),
            ' ' => url.push_str("%20"),
            '#' => url.push_str("%23"),
            '?' => url.push_str("%3F"),
            c => url.push(c),
        }
    }
    Some(url)
}

/// URLs given on the command line (everything that is not a flag).
fn initial_urls() -> Vec<String> {
    let mut urls = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--cwd" || arg == "--message-format" {
            let _ = args.next();
            continue;
        }
        if arg.starts_with("--") {
            continue;
        }
        urls.push(file_url(&arg).unwrap_or_else(|| tabs::resolve_omnibox(&arg)));
    }
    urls
}

#[derive(Script, ScriptHook)]
pub struct App {
    #[live]
    ui: WidgetRef,
    #[rust]
    omnibox_focused: bool,
    #[rust]
    shown_url: String,
    #[rust]
    shown_tab: Option<TabId>,
    #[rust]
    menu_open: bool,
    #[rust]
    console_open: bool,
    #[rust]
    focus_console_after_draw: bool,
    #[rust]
    console_revision: Option<(TabId,u64)>,
    #[rust]
    focus_omnibox_pending: bool,
    #[rust]
    focus_frame: NextFrame,
    #[rust]
    focus_retries: u32,
    #[rust]
    ai_port: Option<AiServicePort>,
    #[rust]
    ai_context: String,
}

struct AiBrowserTarget<'a> {
    cx: &'a mut Cx,
    webview: &'a mut WebView,
}

impl ai::BrowserTarget for AiBrowserTarget<'_> {
    fn page(&self) -> Option<ai::PageState> {
        let info = self.webview.active_info();
        info.id.map(|_| ai::PageState {
            title: info.title,
            url: info.url,
        })
    }

    fn tabs(&self) -> Vec<ai::TabState> {
        self.webview
            .ai_tabs()
            .into_iter()
            .map(|(title, url, active)| ai::TabState { title, url, active })
            .collect()
    }

    fn navigate(&mut self, url: &str) -> bool {
        if self.webview.active_id().is_none() {
            return false;
        }
        self.webview.navigate(self.cx, url);
        true
    }

    fn new_tab(&mut self, url: &str) {
        self.webview.new_tab(self.cx, url, true);
    }
}

impl App {
    fn with_webview<R>(&self, cx: &mut Cx, f: impl FnOnce(&mut Cx, &mut WebView) -> R) -> Option<R> {
        let webview = self.ui.widget(cx, ids!(webview));
        let mut inner = webview.borrow_mut::<WebView>()?;
        Some(f(cx, &mut inner))
    }

    fn new_tab(&mut self, cx: &mut Cx, url: Option<String>) {
        let url = url.unwrap_or_else(|| palette().new_tab_url());
        let is_ntp = theme::is_new_tab_url(&url);
        self.with_webview(cx, |cx, wv| {
            wv.new_tab(cx, &url, true);
        });
        self.refresh_chrome(cx);
        if is_ntp {
            self.focus_omnibox(cx);
        }
    }

    fn close_active_tab(&mut self, cx: &mut Cx) {
        let closed_last = self
            .with_webview(cx, |cx, wv| {
                if let Some(id) = wv.active_id() {
                    wv.close_tab(cx, id);
                }
                wv.tab_count() == 0
            })
            .unwrap_or(false);
        if closed_last {
            self.new_tab(cx, None);
        } else {
            self.refresh_chrome(cx);
        }
    }

    fn focus_omnibox(&mut self, cx: &mut Cx) {
        self.focus_console_after_draw = false;
        let omnibox = self.ui.text_input(cx, ids!(omnibox));
        omnibox.set_key_focus(cx);
        omnibox.borrow_mut().map(|mut inner| inner.select_all(cx));
        // A focus set while a mouse click is still being dispatched (the +
        // button, a tab close) does not survive the rest of that click; the
        // key-path (Cmd+L) proves the focus itself works. Re-assert it on the
        // next frame.
        self.focus_omnibox_pending = true;
        self.focus_frame = cx.new_next_frame();
    }

    fn set_menu_open(&mut self, cx: &mut Cx, open: bool) {
        if self.menu_open == open {
            return;
        }
        self.menu_open = open;
        self.ui.view(cx, ids!(menu)).set_visible(cx, open);
        self.ui.redraw(cx);
    }

    /// Push the model into the chrome: tab strip, omnibox text (unless the
    /// user is typing in it), nav button states, window title.
    fn refresh_chrome(&mut self, cx: &mut Cx) {
        let (summaries, info) = self
            .with_webview(cx, |_cx, wv| (wv.summaries(), wv.active_info()))
            .unwrap_or_default();

        self.refresh_ai_context(&info);

        if let Some(mut strip) = self.ui.widget(cx, ids!(tab_strip)).borrow_mut::<TabStrip>() {
            strip.set_tabs(cx, summaries);
        }

        let shown = if theme::is_new_tab_url(&info.url) || theme::is_native_welcome_url(&info.url) {
            String::new()
        } else {
            info.url.clone()
        };
        // The omnibox follows the page unless the user is typing in it — but
        // switching tabs always replaces what it shows.
        let tab_changed = info.id != self.shown_tab;
        self.shown_tab = info.id;
        if shown != self.shown_url || tab_changed {
            self.shown_url = shown.clone();
            if !self.omnibox_focused || tab_changed {
                self.ui.text_input(cx, ids!(omnibox)).set_text(cx, &shown);
            }
        }

        self.refresh_status(cx, &info);
        if self.console_open { self.refresh_console(cx); }

        let palette = palette();
        let on = theme::parse_hex(&palette.foreground).unwrap_or_default();
        let off = theme::parse_hex(&palette.muted).unwrap_or_default();
        let mut back = self.ui.button(cx, ids!(back_btn));
        let back_color = if info.can_go_back { on } else { off };
        script_apply_eval!(cx, back, {
            draw_icon +: {
                color: #(back_color)
            }
        });
        let mut forward = self.ui.button(cx, ids!(forward_btn));
        let forward_color = if info.can_go_forward { on } else { off };
        script_apply_eval!(cx, forward, {
            draw_icon +: {
                color: #(forward_color)
            }
        });

        let title = if info.title.is_empty() {
            "browser".to_string()
        } else {
            format!("{} — browser", info.title)
        };
        self.ui.window(cx, ids!(main_window)).set_title(cx, &title);
        // The bar shows the page title too when the window manager hosts us.
        makepad_wm_api::set_title(cx, &title);

        self.ui.redraw(cx);
    }

    /// The status line: the address under the pointer or what is loading, and
    /// the engine with the page's numbers.
    fn refresh_status(&mut self, cx: &mut Cx, info: &webview::ActiveInfo) {
        let left = match &info.hovered_url {
            Some(url) => url.chars().take(300).collect(),
            None if info.loading && !self.shown_url.is_empty() => {
                format!("Loading {}", self.shown_url.chars().take(300).collect::<String>())
            }
            None if info.loading => "Loading".to_string(),
            None => String::new(),
        };
        let right = match info.stats {
            Some(stats) => format!(
                "{} · {} DOM · {} boxes · {} items · {} JS ops · {} err · {} ms",
                info.engine_label, stats.dom_nodes, stats.layout_boxes, stats.display_items, chrome::format_ops(stats.js_ops), stats.js_errors, stats.load_ms
            ),
            None => info.engine_label.to_string(),
        };
        let native=info.stats.is_some();
        self.ui.widget(cx,ids!(console_btn)).set_visible(cx,native);
        self.ui.widget(cx,ids!(menu_console)).set_visible(cx,native);
        if let Some(stats)=info.stats {self.ui.button(cx,ids!(console_btn)).set_text(cx,&format!("Console · {} err",stats.js_errors));}
        self.ui.label(cx, ids!(status_left)).set_text(cx, &left);
        self.ui.label(cx, ids!(status_right)).set_text(cx, &right);
    }

    fn toggle_console(&mut self,cx: &mut Cx) {
        self.console_open = !self.console_open;
        self.focus_console_after_draw = self.console_open;
        self.ui.view(cx,ids!(console_panel)).set_visible(cx,self.console_open);
        if self.console_open {
            self.focus_omnibox_pending = false;
            self.refresh_console(cx);
            self.ui.text_input(cx,ids!(console_input)).set_key_focus(cx);
        } else {self.with_webview(cx,|cx,w|w.focus(cx));}
    }

    fn refresh_console(&mut self,cx: &mut Cx) {
        let old=self.console_revision;
        let change=self.with_webview(cx,|_,w|{
            let Some((id,version,entries))=w.console() else {
                return old.is_some().then_some((None,Vec::new()));
            };
            (old!=Some((id,version))).then(||(Some((id,version)),entries.iter().cloned().collect::<Vec<_>>()))
        }).flatten();
        if let Some((revision,rows))=change {
            self.console_revision=revision;
            let errors=rows.iter().filter(|e|e.level==3).count();
            self.ui.label(cx,ids!(console_summary)).set_text(cx,&format!("{} entries · {errors} errors",rows.len()));
            if let Some(mut log)=self.ui.widget(cx,ids!(console_log)).borrow_mut::<chrome::ConsoleLogView>() {
                log.set_rows(cx,rows);
            }
        }
    }

    fn refresh_ai_context(&mut self, info: &webview::ActiveInfo) {
        let context = if info.id.is_some() {
            format!("active tab: {} — {}", info.title, info.url)
        } else {
            "no active tab".to_string()
        };
        if context == self.ai_context {
            return;
        }
        self.ai_context = context.clone();
        if let Some(port) = self.ai_port.as_ref() {
            port.set_context(&context);
        }
    }

    fn refresh_ai_context_from_webview(&mut self, cx: &mut Cx) {
        let info = self
            .with_webview(cx, |_cx, webview| webview.active_info())
            .unwrap_or_default();
        self.refresh_ai_context(&info);
    }

    fn drain_ai_port(&mut self, cx: &mut Cx, event: &Event) {
        let events = match self.ai_port.as_mut() {
            Some(port) => port.handle_event(cx, event),
            None => return,
        };
        for event in events {
            match event {
                PortEvent::Registered(endpoint) => {
                    log!("browser: AI service registered as {}", endpoint.as_str());
                    self.ai_context.clear();
                    self.refresh_ai_context_from_webview(cx);
                }
                PortEvent::Call(call) => {
                    let result = self
                        .with_webview(cx, |cx, webview| {
                            let mut target = AiBrowserTarget { cx, webview };
                            ai::answer(&call, &mut target)
                        })
                        .unwrap_or_else(|| {
                            makepad_ai_services::wire::ToolResult::unavailable(
                                &call.call_id,
                                "the browser view is not ready",
                            )
                        });
                    if let Some(port) = self.ai_port.as_ref() {
                        port.reply(result);
                    }
                    self.refresh_chrome(cx);
                }
                PortEvent::Cancel { .. } | PortEvent::ChatOpen { .. } => {}
                PortEvent::Subscribe { .. } | PortEvent::Unsubscribe { .. } => {}
            }
        }
    }

    fn navigate_from_omnibox(&mut self, cx: &mut Cx, text: &str) {
        let url = tabs::resolve_omnibox(text);
        if url.is_empty() {
            return;
        }
        self.with_webview(cx, |cx, wv| {
            if wv.tab_count() == 0 {
                wv.new_tab(cx, &url, true);
            } else {
                wv.navigate(cx, &url);
            }
        });
        self.refresh_chrome(cx);
    }

    fn handle_shortcut(&mut self, cx: &mut Cx, ke: &KeyEvent) -> bool {
        if console_shortcut(ke) {
            if self.with_webview(cx,|_,w|w.active_info().stats.is_some())==Some(true) {self.toggle_console(cx);}
            return true;
        }
        // Ctrl+Tab / Ctrl+Shift+Tab cycle tabs (Chrome), as do Cmd+Shift+] / [.
        if ke.modifiers.control && ke.key_code == KeyCode::Tab {
            let delta = if ke.modifiers.shift { -1 } else { 1 };
            self.with_webview(cx, |cx, wv| wv.activate_offset(cx, delta));
            self.refresh_chrome(cx);
            return true;
        }
        if !ke.modifiers.logo {
            return false;
        }
        if ke.modifiers.shift
            && matches!(ke.key_code, KeyCode::LBracket | KeyCode::RBracket)
        {
            let delta = if ke.key_code == KeyCode::LBracket { -1 } else { 1 };
            self.with_webview(cx, |cx, wv| wv.activate_offset(cx, delta));
            self.refresh_chrome(cx);
            return true;
        }
        match ke.key_code {
            KeyCode::KeyT | KeyCode::KeyN => self.new_tab(cx, None),
            KeyCode::KeyW => self.close_active_tab(cx),
            KeyCode::KeyL => self.focus_omnibox(cx),
            KeyCode::KeyR => {
                self.with_webview(cx, |cx, wv| wv.reload(cx));
            }
            KeyCode::LBracket => {
                self.with_webview(cx, |cx, wv| wv.go_back(cx));
            }
            KeyCode::RBracket => {
                self.with_webview(cx, |cx, wv| wv.go_forward(cx));
            }
            KeyCode::Key1
            | KeyCode::Key2
            | KeyCode::Key3
            | KeyCode::Key4
            | KeyCode::Key5
            | KeyCode::Key6
            | KeyCode::Key7
            | KeyCode::Key8 => {
                let index = match ke.key_code {
                    KeyCode::Key1 => 0,
                    KeyCode::Key2 => 1,
                    KeyCode::Key3 => 2,
                    KeyCode::Key4 => 3,
                    KeyCode::Key5 => 4,
                    KeyCode::Key6 => 5,
                    KeyCode::Key7 => 6,
                    _ => 7,
                };
                self.with_webview(cx, |cx, wv| wv.activate_index(cx, index));
                self.refresh_chrome(cx);
            }
            KeyCode::Key9 => {
                self.with_webview(cx, |cx, wv| {
                    let last = wv.tab_count().saturating_sub(1);
                    wv.activate_index(cx, last);
                });
                self.refresh_chrome(cx);
            }
            _ => return false,
        }
        true
    }
}

impl MatchEvent for App {
    fn handle_startup(&mut self, cx: &mut Cx) {
        // A warm-pool standby is not a running Browser: its service opens on
        // `WmEvent::Adopted`, never while dormant — the assistant must not
        // steer a page nobody can see.
        if !makepad_wm_api::warm_start() {
            self.ai_port = AiServicePort::open(cx, ai::manifest());
        }
        log!("browser: window up at {} ms after main", uptime_ms());
        // Decided before the first tab, so a machine without a browser host
        // starts on a page the native engine is made for.
        let mut mode = engine_mode();
        if mode == EngineMode::Auto && BrowserViews::availability().is_err() {
            mode = EngineMode::Native;
        }
        self.with_webview(cx, |cx, wv| wv.set_engine_mode(cx, mode));
        let urls = initial_urls();
        if urls.is_empty() {
            // Never boot empty: the first tab opens the web, or the native
            // engine's own start page (Cmd+T tabs still get the themed New
            // Tab page).
            let start = match mode {
                EngineMode::Native => theme::native_welcome_url(&palette()),
                EngineMode::Auto | EngineMode::Cef => "https://www.google.com/".to_string(),
            };
            self.new_tab(cx, Some(start));
        } else {
            for url in urls {
                self.new_tab(cx, Some(url));
            }
        }
    }

    fn handle_actions(&mut self, cx: &mut Cx, actions: &Actions) {
        // Tab strip.
        for action in actions {
            let Some(action) = action.as_widget_action() else {
                continue;
            };
            match action.cast::<TabStripAction>() {
                TabStripAction::Activate(id) => {
                    self.with_webview(cx, |cx, wv| wv.activate(cx, id));
                    self.refresh_chrome(cx);
                }
                TabStripAction::Close(id) => {
                    let closed_last = self
                        .with_webview(cx, |cx, wv| {
                            wv.close_tab(cx, id);
                            wv.tab_count() == 0
                        })
                        .unwrap_or(false);
                    if closed_last {
                        self.new_tab(cx, None);
                    } else {
                        self.refresh_chrome(cx);
                    }
                }
                TabStripAction::New => self.new_tab(cx, None),
                TabStripAction::None => {}
            }
            match action.cast::<WebViewAction>() {
                WebViewAction::TabsChanged => self.refresh_chrome(cx),
                WebViewAction::OpenUrl { source, url, new_tab, initiator } => {
                    self.with_webview(cx, |cx, wv| wv.open_from_page(cx, source, &url, new_tab, initiator));
                }
                WebViewAction::None => {}
            }
        }

        if self.ui.button(cx,ids!(console_btn)).clicked(actions) || self.ui.button(cx,ids!(console_close)).clicked(actions)
            || self.ui.button(cx,ids!(menu_console)).clicked(actions) {
            self.set_menu_open(cx,false); self.toggle_console(cx);
        }
        if self.ui.button(cx,ids!(console_clear)).clicked(actions) {self.with_webview(cx,|cx,w|w.clear_console(cx));}
        let input=self.ui.text_input(cx,ids!(console_input));
        if let Some((text,_))=input.returned(actions) {
            if !text.trim().is_empty() {self.with_webview(cx,|cx,w|w.eval_js(cx,text));}
            input.set_text(cx,""); input.set_key_focus(cx);
        }

        // Toolbar.
        if self.ui.button(cx, ids!(back_btn)).clicked(actions) {
            self.with_webview(cx, |cx, wv| wv.go_back(cx));
        }
        if self.ui.button(cx, ids!(forward_btn)).clicked(actions) {
            self.with_webview(cx, |cx, wv| wv.go_forward(cx));
        }
        if self.ui.button(cx, ids!(reload_btn)).clicked(actions) {
            // Chrome semantics: the button stops a page that is still loading.
            self.with_webview(cx, |cx, wv| {
                if wv.active_info().loading {
                    wv.stop(cx);
                } else {
                    wv.reload(cx);
                }
            });
        }
        if self.ui.button(cx, ids!(star_btn)).clicked(actions) {
            // Bookmarks are not wired yet; the star just re-focuses the page.
            self.with_webview(cx, |cx, wv| wv.focus(cx));
        }
        if self.ui.button(cx, ids!(menu_btn)).clicked(actions) {
            let open = !self.menu_open;
            self.set_menu_open(cx, open);
        }

        // Menu.
        if self.ui.button(cx, ids!(menu_new_tab)).clicked(actions) {
            self.set_menu_open(cx, false);
            self.new_tab(cx, None);
        }
        if self.ui.button(cx, ids!(menu_close_tab)).clicked(actions) {
            self.set_menu_open(cx, false);
            self.close_active_tab(cx);
        }
        if self.ui.button(cx, ids!(menu_reload)).clicked(actions) {
            self.set_menu_open(cx, false);
            self.with_webview(cx, |cx, wv| wv.reload(cx));
        }
        if self.ui.button(cx, ids!(menu_native_showcase)).clicked(actions) {
            self.set_menu_open(cx, false);
            self.new_tab(cx, Some(theme::native_welcome_url(&palette())));
        }
        if self.ui.button(cx, ids!(menu_gpu)).clicked(actions) {
            self.set_menu_open(cx, false);
            self.new_tab(cx, Some("chrome://gpu".to_string()));
        }
        if self.ui.button(cx, ids!(menu_about)).clicked(actions) {
            self.set_menu_open(cx, false);
            let native = self.with_webview(cx, |_cx, wv| wv.active_info().engine_label == "Native") == Some(true);
            let engine = if native {
                "pages parsed, styled, laid out and painted by the native Rust engine."
            } else {
                "pages rendered by Chromium in the browser host, shown as shared GPU textures."
            };
            let html = format!(
                "<!doctype html><title>About browser</title><body style=\"background:{bg};color:{fg};font:14px -apple-system,Helvetica,sans-serif;padding:32px\">\
                 <h2 style=\"font-weight:500\">browser</h2>\
                 <p>Makepad chrome; {engine}</p></body>",
                bg = palette().darker_background,
                fg = palette().foreground,
            );
            let url = format!("data:text/html;charset=utf-8,{}", theme::percent_encode(&html));
            self.new_tab(cx, Some(url));
        }

        // Omnibox.
        let omnibox = self.ui.text_input(cx, ids!(omnibox));
        if let Some((text, _modifiers)) = omnibox.returned(actions) {
            self.navigate_from_omnibox(cx, &text);
        }
        if omnibox.escaped(actions) {
            let shown = self.shown_url.clone();
            omnibox.set_text(cx, &shown);
            self.with_webview(cx, |cx, wv| wv.focus(cx));
        }
        for action in actions {
            let Some(widget_action) = action.as_widget_action() else {
                continue;
            };
            if widget_action.widget_uid != omnibox.widget_uid() {
                continue;
            }
            match widget_action.cast::<TextInputAction>() {
                TextInputAction::KeyFocus => {
                    self.omnibox_focused = true;
                    if let Some(mut inner) = omnibox.borrow_mut() {
                        inner.select_all(cx);
                    }
                }
                TextInputAction::KeyFocusLost => {
                    if std::env::var_os("MAKEPAD_CEF_DEBUG").is_some() {
                        let now = cx.keyboard.key_focus();
                        let webview = self.ui.widget(cx, ids!(webview)).area();
                        log!(
                            "omnibox lost key focus to {}",
                            if now == webview { "the webview" } else if now == Area::Empty { "nothing (Area::Empty)" } else { "another widget" }
                        );
                    }
                    self.omnibox_focused = false;
                    let shown = self.shown_url.clone();
                    omnibox.set_text(cx, &shown);
                }
                _ => {}
            }
        }
    }
}

impl AppMain for App {
    fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
        #[cfg(feature = "tweaker")]
        makepad_widgets_tweaker::link(vm);
        crate::makepad_widgets::script_mod(vm);
        makepad_web_renderer::script_mod(vm);
        let palette=Palette::for_vm(vm);
        PALETTE.with(|p|*p.borrow_mut()=Some(palette.clone()));
        palette.apply(vm);
        chrome::script_mod(vm);
        webview::script_mod(vm);
        self::script_mod(vm)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
        if matches!(event,Event::BackPressed{..}) {
            let can_back=self.with_webview(cx,|_,view|view.active_info().can_go_back).unwrap_or(false);
            if can_back && event.back_pressed() {self.with_webview(cx,|cx,view|view.go_back(cx));return;}
        }
        if let Event::Startup = event {
            let _ = uptime_ms();
            adopt_renamed_profile();
        }
        if let Event::WindowGeomChange(e)=event {
            let narrow=e.new_geom.inner_size.x<620.0;
            for path in [ids!(forward_btn),ids!(reload_btn),ids!(bookmark_btn)] {self.ui.widget(cx,path).set_visible(cx,!narrow);}
        }
        // The window manager asked politely (SUPER+W): go now, ahead of the
        // kill that follows its grace. A warm-pool browser needs no waking:
        // its pages paint nothing until a tile presents it.
        if let Event::Custom(json) = event {
            match makepad_wm_api::WmEvent::parse(json) {
                Some(makepad_wm_api::WmEvent::Adopted) if self.ai_port.is_none() => {
                    self.ai_port = AiServicePort::open(cx, ai::manifest());
                }
                _ => {}
            }
            if let Some(makepad_wm_api::WmEvent::CloseRequested) = makepad_wm_api::WmEvent::parse(json) {
                cx.quit();
                return;
            }
        }
        self.drain_ai_port(cx, event);
        if let Event::KeyDown(ke) = event {
            if self.handle_shortcut(cx, ke) {
                return;
            }
        }
        if self.focus_omnibox_pending && self.focus_frame.is_event(event).is_some() {
            let omnibox = self.ui.text_input(cx, ids!(omnibox));
            if omnibox.area().is_valid(cx) || self.focus_retries >= 60 {
                self.focus_omnibox_pending = false;
                self.focus_retries = 0;
                omnibox.set_key_focus(cx);
                omnibox.borrow_mut().map(|mut inner| inner.select_all(cx));
            } else {
                // At startup the first tab arrives before the chrome has been
                // drawn: no area to focus yet, so try again next frame.
                self.focus_retries += 1;
                self.focus_frame = cx.new_next_frame();
            }
        }
        if let Event::MouseDown(_) = event {
            if self.menu_open {
                // Any click outside the menu closes it; the menu's own
                // buttons still get the event through the ui below.
                let menu = self.ui.view(cx, ids!(menu)).area();
                if let Event::MouseDown(md) = event {
                    if !(menu.is_valid(cx) && menu.rect(cx).contains(md.abs)) {
                        self.set_menu_open(cx, false);
                    }
                }
            }
        }
        self.match_event(cx, event);
        self.ui.handle_event(cx, event, &mut Scope::empty());
        if self.focus_console_after_draw && matches!(event, Event::Draw(_)) {
            let input = self.ui.text_input(cx, ids!(console_input));
            if input.area().is_valid(cx) {
                input.set_key_focus(cx);
                self.focus_console_after_draw = false;
            }
        }
    }
}

/// The pages keep their profile (cookies, logins) at
/// `~/.makepad-cef/makepad-app-browser` (browser_view's profile for this
/// app). The binary was `browser` before it became `makepad-app-browser`: an
/// existing old profile moves over once, so the rename does not sign the
/// user out of everything. Never over an existing new profile.
#[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
fn adopt_renamed_profile() {
    if std::env::var_os("MAKEPAD_HIDE_WINDOWS").is_some() {
        return;
    }
    let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) else { return };
    let profiles = std::path::Path::new(&home).join(".makepad-cef");
    let (old, new) = (profiles.join("browser"), profiles.join("makepad-app-browser"));
    if !old.is_dir() || new.exists() {
        return;
    }
    match std::fs::rename(&old, &new) {
        Ok(()) => log!("browser: moved the profile {} to {}", old.display(), new.display()),
        Err(err) => log!("browser: could not move the profile {} to {}: {err}", old.display(), new.display()),
    }
}
