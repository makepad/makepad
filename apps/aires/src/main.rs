pub use makepad_widgets;

mod glyph;
mod login;
mod preview;
mod source;
mod view;

use makepad_shell_kit::tray_app::{DropdownChange, TrayDropdown};
use makepad_widgets::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use preview::{PreviewAction, PreviewModel, PreviewPanel};
use source::PreviewJob;
use view::{Clearing, Inbox, InboxAction, Model};

app_main!(App);

const TRAY: LiveId = live_id!(aires);

script_mod! {
    use mod.prelude.widgets.*
    startup() do #(App::script_component(vm)){
        ui: Root{
            main_window := Window{
                create_on_start: false
                window.title: "aires"
                window.inner_size: vec2(420, 720)
                body +: {inbox := mod.widgets.Inbox{}}
            }
            dropdown_window := Window{
                create_on_start: false
                show_caption_bar: false
                chrome: WindowChrome.None
                window.title: "aires"
                window.dropdown: true
                window.inner_size: vec2(420, 720)
                body +: {drop_inbox := mod.widgets.Inbox{}}
            }
            // the design previews: a window of their own, never part of the inbox
            preview_window := Window{
                create_on_start: false
                window.title: "aires design previews"
                window.inner_size: vec2(1120, 780)
                body +: {previews := mod.widgets.PreviewPanel{}}
            }
        }
    }
}

#[derive(Script, ScriptHook)]
pub struct App {
    #[live]
    ui: WidgetRef,
    #[rust]
    source: Option<source::Source>,
    #[rust]
    model: Rc<RefCell<Model>>,
    #[rust(TrayDropdown::new("aires", TRAY, 420.0))]
    dropdown: TrayDropdown,
    /// What the tray shows now: the open count, whether one is new, the login switch and the
    /// previews that wait
    #[rust]
    tray_key: Option<(usize, bool, Option<bool>, usize)>,
    /// The questions waiting for the person that have their OS notification (one each)
    #[rust]
    notified: HashSet<String>,
    #[rust]
    preview_source: Option<source::PreviewSource>,
    #[rust]
    previews: Rc<RefCell<PreviewModel>>,
    /// The previews waiting for the person that have their OS notification, by its id
    #[rust]
    preview_notified: HashMap<LiveId, String>,
    /// The inbox's own window is on screen
    #[rust]
    main_shown: bool,
}

impl App {
    fn refresh_tray(&mut self, cx: &mut Cx) {
        let (count, unseen) = {
            let model = self.model.borrow();
            (model.waiting(), model.unseen.len())
        };
        // A question the person has not looked at yet marks the icon until the inbox opens.
        let new = unseen > 0 && !self.dropdown.is_open();
        let login = login::state();
        let waiting = self.previews.borrow().waiting();
        if self.tray_key == Some((count, new, login, waiting)) { return; }
        self.tray_key = Some((count, new, login, waiting));
        let mut menu = vec![TrayMenuItem::item(live_id!(open), "Open")];
        let design = match waiting { 0 => "Design previews".to_string(), n => format!("Design previews ({n})") };
        menu.push(TrayMenuItem::item(live_id!(previews), &design));
        if let Some(on) = login { menu.push(TrayMenuItem::check(live_id!(login), "Open at login", on)); }
        menu.push(TrayMenuItem::Line);
        menu.push(TrayMenuItem::item(live_id!(quit), "Quit"));
        cx.set_tray(TrayIcon {
            id: TRAY,
            dropdown: true,
            image: glyph::image(count, new),
            tooltip: match (count, new) {
                (0, _) => "aires: no questions".into(),
                (_, true) => format!("aires: {count} questions wait for you, {unseen} new"),
                _ => format!("aires: {count} questions wait for you"),
            },
            menu,
        });
    }

    /// One OS notification per question that starts waiting for the person, removed when it stops
    /// (answered, closed). A notification has the question's id, so the OS replaces one an
    /// earlier run of the app posted rather than stacking a second.
    fn notify(&mut self, cx: &mut Cx) {
        let model = self.model.borrow();
        let open: HashSet<&str> = model.questions.iter().filter(|q| q.state == makepad_devhub::ask::State::Open).map(|q| q.id.as_str()).collect();
        for q in model.questions.iter().filter(|q| open.contains(q.id.as_str())) {
            if self.notified.insert(q.id.clone()) {
                let about = [&q.why, &q.blocked, &q.decided].into_iter().find(|s| !s.is_empty()).map_or(String::new(), |s| format!(": {s}"));
                cx.post_notification(Notification { id: LiveId::from_str(&q.id), title: q.title.clone(), body: format!("from {}{about}", q.from) });
            }
        }
        self.notified.retain(|id| {
            let keep = open.contains(id.as_str());
            if !keep { cx.remove_notification(LiveId::from_str(id)); }
            keep
        });
    }

    /// One OS notification per preview revision that starts waiting for the person, removed
    /// when it stops. It only says so: no window opens or takes the focus until it is clicked.
    fn notify_previews(&mut self, cx: &mut Cx) {
        let model = self.previews.borrow();
        let mut waiting = HashSet::new();
        for r in model.previews.iter().filter(|r| r.status == makepad_devhub::preview::PreviewStatus::Pending) {
            let note = LiveId::from_str(&format!("preview {} {}", r.id, r.rev));
            waiting.insert(note);
            if self.preview_notified.insert(note, r.id.clone()).is_none() {
                cx.post_notification(Notification { id: note, title: format!("Design preview: {}", r.title), body: format!("from {}", r.from) });
            }
        }
        self.preview_notified.retain(|note, _| {
            let keep = waiting.contains(note);
            if !keep { cx.remove_notification(*note); }
            keep
        });
    }

    fn with_panel(&mut self, cx: &mut Cx, f: impl FnOnce(&mut PreviewPanel, &mut Cx)) {
        if let Some(mut panel) = self.ui.widget(cx, ids!(previews)).borrow_mut::<PreviewPanel>() { f(&mut panel, cx); }
    }

    /// Asks for the source the preview window is about to show.
    fn fetch_previews(&mut self) {
        let mut model = self.previews.borrow_mut();
        while let Some((id, rev)) = model.wanted_fetch() {
            let sent = self.preview_source.as_ref().ok_or_else(|| "preview worker unavailable".to_string())
                .and_then(|source| source.send(PreviewJob::Fetch { id: id.clone(), rev }));
            if let Err(error) = sent { model.fetch_failed(id, rev, error); }
        }
    }

    /// The preview window, on `select` or on what waits.
    fn open_previews(&mut self, cx: &mut Cx, select: Option<&str>) {
        let dropdown = self.ui.window(cx, ids!(dropdown_window));
        self.dropdown.close(cx, &dropdown, "open previews");
        cx.show_in_dock(true);
        self.ui.window(cx, ids!(preview_window)).show(cx);
        {
            let mut model = self.previews.borrow_mut();
            model.visible = true;
            model.retry_fetches();
            match select {
                Some(id) => model.select(id),
                None => model.select_default(),
            }
        }
        self.fetch_previews();
        self.with_panel(cx, |panel, cx| panel.sync(cx));
        self.ui.redraw(cx);
    }

    /// The preview window goes, and every mockup's isolate with it.
    fn close_previews(&mut self, cx: &mut Cx) {
        self.previews.borrow_mut().visible = false;
        self.with_panel(cx, |panel, cx| panel.sync(cx));
        self.ui.window(cx, ids!(preview_window)).set_visible(cx, false);
        if !self.main_shown && cx.has_tray() { cx.show_in_dock(false); }
    }

    fn content_height(&self) -> f64 {
        if self.model.borrow().questions.is_empty() { 120.0 } else { 0.0 }
    }

    fn open_window(&mut self, cx: &mut Cx) {
        let window = self.ui.window(cx, ids!(dropdown_window));
        self.dropdown.close(cx, &window, "open window");
        cx.show_in_dock(true);
        self.ui.window(cx, ids!(main_window)).show(cx);
        self.main_shown = true;
        self.ui.redraw(cx);
    }

    fn open(&mut self, cx: &mut Cx) {
        if cx.has_tray_dropdown() {
            let window = self.ui.window(cx, ids!(dropdown_window));
            self.dropdown.open(cx, &window, self.content_height());
            self.refresh_tray(cx);
            self.ui.redraw(cx);
        } else {
            self.open_window(cx);
        }
    }

    /// The inbox closed: what it showed is no longer new.
    fn seen(&mut self, cx: &mut Cx) {
        self.model.borrow_mut().mark_seen();
        self.refresh_tray(cx);
        self.ui.redraw(cx);
    }

    fn quit(&mut self, cx: &mut Cx) {
        login::pid().clear();
        cx.remove_tray(TRAY);
        cx.quit();
    }
}

impl MatchEvent for App {
    fn handle_startup(&mut self, cx: &mut Cx) {
        login::pid().write();
        {
            let mut model = self.model.borrow_mut();
            model.status = Some("Connecting to master...".into());
            match source::Source::start(&cx.thread_spawner()) {
                Ok(source) => self.source = Some(source),
                Err(error) => model.status = Some(error),
            }
            model.rebuild();
        }
        for path in [ids!(inbox), ids!(drop_inbox)] {
            if let Some(mut inbox) = self.ui.widget(cx, path).borrow_mut::<Inbox>() {
                inbox.model = self.model.clone();
            }
        }
        match source::PreviewSource::start(&cx.thread_spawner()) {
            Ok(source) => self.preview_source = Some(source),
            Err(error) => self.previews.borrow_mut().status = Some(error),
        }
        if let Some(mut panel) = self.ui.widget(cx, ids!(previews)).borrow_mut::<PreviewPanel>() {
            panel.model = self.previews.clone();
        }
        self.refresh_tray(cx);
        // (`AIRES_DEMO_PREVIEWS=1`: the demo starts in the preview window instead of the inbox)
        if source::demo_mode() && std::env::var("AIRES_DEMO_PREVIEWS").as_deref() == Ok("1") { self.open_previews(cx, None); }
        else if cx.desktop_has_tray_dropdown() && !source::demo_mode() { cx.show_in_dock(false); } else { self.open_window(cx); }
    }

    fn handle_actions(&mut self, cx: &mut Cx, actions: &Actions) {
        let mut changed = false;
        // The host's actions come from the host's widgets alone, by their uids: whatever a
        // mockup's widgets send is nobody's business here.
        let inboxes = [self.ui.widget(cx, ids!(inbox)).widget_uid(), self.ui.widget(cx, ids!(drop_inbox)).widget_uid()];
        let panel = self.ui.widget(cx, ids!(previews)).widget_uid();
        for action in actions {
            let Some(action) = action.as_widget_action() else { continue };
            if action.widget_uid == panel {
                match action.cast() {
                    PreviewAction::Verdict(verdict) => {
                        let mut model = self.previews.borrow_mut();
                        let (id, rev) = (verdict.id.clone(), verdict.rev);
                        if let Some(by) = cx.injected_by() {
                            let error = format!("not sent: injected input ({by})");
                            log!("aires: preview {id}: {error}");
                            model.errors.insert(id, (rev, error));
                        } else if !model.pending.contains_key(&id) {
                            model.errors.remove(&id);
                            let sent = self.preview_source.as_ref().ok_or_else(|| "preview worker unavailable".to_string())
                                .and_then(|source| source.send(PreviewJob::Verdict(verdict.clone())));
                            match sent {
                                Ok(()) => { model.pending.insert(id, verdict); }
                                Err(error) => {
                                    log!("aires: preview {id}: {error}");
                                    model.errors.insert(id, (rev, error));
                                }
                            }
                        }
                        changed = true;
                    }
                    PreviewAction::Report { id, rev, errors } => {
                        let sent = self.preview_source.as_ref().ok_or_else(|| "preview worker unavailable".to_string())
                            .and_then(|source| source.send(PreviewJob::Report { id: id.clone(), rev, errors }));
                        if let Err(error) = sent { log!("aires: preview report {id} rev {rev}: {error}"); }
                    }
                    PreviewAction::Wanted => {
                        self.fetch_previews();
                        changed = true;
                    }
                    PreviewAction::None => {}
                }
                continue;
            }
            if !inboxes.contains(&action.widget_uid) { continue; }
            let answer = match action.cast() {
                InboxAction::Answer(answer) => answer,
                InboxAction::Clear => {
                    let mut model = self.model.borrow_mut();
                    if let Some(by) = cx.injected_by() {
                        log!("aires: clear: not sent: injected input ({by})");
                        model.clear.clearing = Clearing::Idle;
                        model.clear.note = Some(format!("Not cleared: injected input ({by})"));
                        changed = true;
                    } else if model.clear.clearing == Clearing::Confirm {
                        match self.source.as_ref().ok_or_else(|| "answer worker unavailable".to_string()).and_then(|source| source.clear()) {
                            Ok(()) => model.clear.clearing = Clearing::Pending,
                            Err(error) => {
                                log!("aires: clear: {error}");
                                model.clear.clearing = Clearing::Idle;
                                model.clear.note = Some(format!("Not cleared: {error}"));
                            }
                        }
                        changed = true;
                    }
                    continue;
                }
                InboxAction::Previews => {
                    self.open_previews(cx, None);
                    continue;
                }
                InboxAction::None => continue,
            };
            let mut model = self.model.borrow_mut();
            if let Some(by) = cx.injected_by() {
                let error = format!("not sent: injected input ({by})");
                log!("aires: {}: {error}", answer.id);
                model.errors.insert(answer.id, error);
            } else if !model.pending.contains_key(&answer.id) {
                model.errors.remove(&answer.id);
                match self.source.as_ref().ok_or_else(|| "answer worker unavailable".to_string()).and_then(|source| source.answer(answer.clone())) {
                    Ok(()) => { model.pending.insert(answer.id.clone(), answer); }
                    Err(error) => {
                        log!("aires: {}: {error}", answer.id);
                        model.errors.insert(answer.id, error);
                    }
                }
            }
            changed = true;
        }
        if changed { self.model.borrow_mut().rebuild(); self.ui.redraw(cx); }
    }
}

impl AppMain for App {
    fn outlives_window_manager() -> bool { true }

    fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
        // Dark-Studio whatever the system's appearance: the windows are drawn in its palette,
        // and the theme's own tokens agree with it for the stock widgets
        makepad_widgets::set_base_theme(vm.cx_mut(), BaseTheme::Dark);
        makepad_widgets::theme_mod(vm);
        script_eval!(vm, {
            mod.theme.color_bg_app = #x16191e
            mod.theme.color_app_caption_bar = #x121418
            mod.theme.color_primary = #x8fb0c6
            mod.theme.color_on_primary = #x0e141a
            mod.theme.color_text = #xeef1f6
            mod.theme.color_text_meta = #x8e98a6
            mod.theme.color_outline = #x466c85
            mod.theme.color_outline_variant = #x2c333e
        });
        makepad_widgets::widgets_mod(vm);
        makepad_shell_kit::eval_default_theme(vm);
        makepad_shell_kit::script_mod(vm);
        view::script_mod(vm);
        preview::script_mod(vm);
        self::script_mod(vm)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
        match event {
            Event::Signal => {
                if let Some(source) = &self.source {
                    let (snapshot, results, cleared) = source.take();
                    if snapshot.is_some() || !results.is_empty() || !cleared.is_empty() {
                        let mut model = self.model.borrow_mut();
                        model.update(snapshot, results);
                        for result in cleared { model.cleared(result); }
                        drop(model);
                        self.notify(cx);
                        self.refresh_tray(cx);
                        let window = self.ui.window(cx, ids!(dropdown_window));
                        self.dropdown.fit(cx, &window, self.content_height());
                        self.ui.redraw(cx);
                    }
                }
                if let Some(source) = &self.preview_source {
                    let (snapshot, results) = source.take();
                    if snapshot.is_some() || !results.is_empty() {
                        let count = {
                            let mut previews = self.previews.borrow_mut();
                            previews.update(snapshot, results);
                            previews.previews.len()
                        };
                        {
                            let mut model = self.model.borrow_mut();
                            if model.previews != count {
                                model.previews = count;
                                model.rebuild();
                            }
                        }
                        self.fetch_previews();
                        self.notify_previews(cx);
                        self.refresh_tray(cx);
                        self.ui.redraw(cx);
                    }
                }
            }
            Event::TrayMenu(e) if e.tray == TRAY => {
                match e.item {
                    id if id == live_id!(open) => self.open(cx),
                    id if id == live_id!(previews) => self.open_previews(cx, None),
                    id if id == live_id!(login) => {
                        if let Some(on) = login::state() {
                            if let Err(error) = login::set(!on) { log!("aires: open at login: {error}"); }
                        }
                    }
                    id if id == live_id!(quit) => return self.quit(cx),
                    _ => {}
                }
                self.refresh_tray(cx);
            }
            Event::NotificationClick(e) => match self.preview_notified.get(&e.id).cloned() {
                Some(id) => self.open_previews(cx, Some(&id)),
                None => self.open(cx),
            },
            Event::TrayClick(e) if e.tray == TRAY => {
                self.refresh_tray(cx);
                if !cx.has_tray_dropdown() { self.open_window(cx); }
            }
            Event::WindowCloseRequested(e) => {
                let dropdown = self.ui.window(cx, ids!(dropdown_window));
                if self.ui.window(cx, ids!(preview_window)).window_id() == Some(e.window_id) {
                    e.accept_close.set(false);
                    self.close_previews(cx);
                } else if dropdown.window_id() == Some(e.window_id) {
                    e.accept_close.set(false);
                    self.dropdown.close(cx, &dropdown, "close requested");
                    self.seen(cx);
                } else if cx.has_tray() {
                    e.accept_close.set(false);
                    self.ui.window(cx, ids!(main_window)).set_visible(cx, false);
                    self.main_shown = false;
                    if !self.previews.borrow().visible { cx.show_in_dock(false); }
                    self.seen(cx);
                } else { return self.quit(cx); }
            }
            Event::Shutdown => login::pid().clear(),
            _ => {}
        }
        let window = self.ui.window(cx, ids!(dropdown_window));
        match self.dropdown.handle_event(cx, event, &window, self.content_height()) {
            Some(DropdownChange::Opened) => self.refresh_tray(cx),
            Some(DropdownChange::Closed) => self.seen(cx),
            None => {}
        }
        self.match_event(cx, event);
        self.ui.handle_event(cx, event, &mut Scope::empty());
    }
}
