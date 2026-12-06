//! `AgentVmWidget`: the whole panel. A top bar (isolation badge, agent,
//! workspace, start/stop/reset), the agent's terminal with an optional
//! guest surface preview, and a drawer with the egress firewall log and the
//! workspace diff gate.
//!
//! What runs on the UI thread, and when:
//! - per signal from a worker: the published state is copied out (a few
//!   fields under a short lock), up to [`EVENT_BUDGET`] session events are
//!   taken with `try_event`, and terminal output is parsed (linear in its
//!   bytes). A flood continues on the next signal instead of holding a frame.
//! - per key: a few bytes go to the session's bounded queue with a
//!   non-blocking send; a full queue keeps them for the next signal.
//! - the firewall log and the diff are laid out again only when they
//!   changed, the log capped at [`LOG_LINES`] lines.
//! Starting, stopping, diffing and applying run on the controller's worker.

use crate::controller::{default_workspace, display_path, parse_path, Command, Controller, Phase, StartRequest, AGENTS};
use crate::term_view::AgentTermView;
use makepad_agent_vm::backend::find_images_here;
use makepad_agent_vm::cow_workspace::{DiffKind, DiffSummary};
use makepad_agent_vm::proto::{MAX_DATA_CHUNK, STREAM_PTY};
use makepad_agent_vm::proxy::EgressAuditEvent;
use makepad_agent_vm::supervisor::{HostEvent, HostSession, SendError, Surface};
use makepad_widgets::*;
use std::sync::Arc;

script_mod! {
    use mod.prelude.widgets.*
    use mod.widgets.*

    let PanelTitle = Label{
        draw_text +: {
            color: #xaeb6c4
            text_style: theme.font_bold{font_size: 9.5}
        }
    }
    let Note = Label{
        width: Fill
        draw_text +: {
            color: #x8c95a4
            text_style: theme.font_regular{font_size: 9}
        }
    }
    let Mono = Label{
        width: Fill
        draw_text +: {
            color: #xc3cad6
            text_style: theme.font_code{font_size: 8.5}
        }
    }
    let Row = View{
        width: Fill
        height: Fit
        flow: Right
        spacing: 8
        align: Align{y: 0.5}
    }

    // A hairline between sections.
    let Rule = SolidView{
        width: Fill
        height: 1
        draw_bg +: {color: #x272c35}
    }

    mod.widgets.AgentVmWidgetBase = #(AgentVmWidget::register_widget(vm))

    /** A coding agent in a micro-VM: terminal, firewall log, diff gate. */
    mod.widgets.AgentVmWidget = set_type_default() do mod.widgets.AgentVmWidgetBase{
        width: Fill
        height: Fill
        flow: Down

        SolidView{
            width: Fill
            height: Fill
            flow: Down
            draw_bg +: {color: #x14171c}

            top_bar := Row{
                padding: Inset{left: 12 right: 12 top: 8 bottom: 8}
                badge := Label{
                    text: "[READY]"
                    draw_text +: {
                        color: #x9fe0a8
                        text_style: theme.font_bold{font_size: 10}
                    }
                }
                agent := DropDown{width: 96 labels: ["sh" "agy" "codex" "claude"]}
                workspace := TextInput{width: Fill height: Fit empty_text: "Workspace directory (never your home folder)"}
                cow := CheckBox{text: "Copy-on-write"}
                start := Button{text: "Start VM"}
                stop := Button{text: "Stop VM (1ms)"}
                reset := Button{text: "Reset"}
                resources := Label{
                    text: ""
                    draw_text +: {
                        color: #x8c95a4
                        text_style: theme.font_regular{font_size: 9}
                    }
                }
            }
            Row{
                padding: Inset{left: 12 right: 12 top: 0 bottom: 8}
                status := Note{text: ""}
            }
            Rule{}

            View{
                width: Fill
                height: Fill
                flow: Right

                View{
                    width: Fill
                    height: Fill
                    flow: Down
                    Row{
                        padding: Inset{left: 12 right: 12 top: 6 bottom: 6}
                        tab_terminal := Button{text: "Terminal"}
                        tab_surface := Button{text: "Guest Surface"}
                        surface_info := Note{text: ""}
                    }
                    term_pane := View{
                        width: Fill
                        height: Fill
                        term := AgentTermView{}
                    }
                    surface_pane := SolidView{
                        visible: false
                        width: Fill
                        height: Fill
                        align: Align{x: 0.5 y: 0.5}
                        draw_bg +: {color: #x0f1216}
                        surface := Image{width: Fill height: Fill fit: ImageFit.Smallest}
                    }
                }

                SolidView{
                    width: 420
                    height: Fill
                    flow: Down
                    spacing: 8
                    padding: Inset{left: 12 right: 12 top: 10 bottom: 10}
                    draw_bg +: {color: #x1a1e25}

                    PanelTitle{text: "Egress Firewall"}
                    Row{
                        allow_list := TextInput{width: Fill height: Fit empty_text: "Allowed hosts, comma separated"}
                        allow_apply := Button{text: "Apply"}
                    }
                    ScrollYView{
                        width: Fill
                        height: Fill
                        flow: Down
                        egress_log := Mono{text: "No connections yet"}
                    }
                    Rule{}
                    PanelTitle{text: "Workspace Diff Gate"}
                    Row{
                        diff_refresh := Button{text: "Refresh Diff"}
                        diff_apply := Button{text: "Apply to Host"}
                        diff_discard := Button{text: "Discard"}
                    }
                    diff_summary := Note{text: "Changes the agent makes wait here until you apply them"}
                    ScrollYView{
                        width: Fill
                        height: Fill
                        flow: Down
                        diff_view := Mono{text: ""}
                    }
                }
            }
        }
    }
}

/// Session events handled per signal; the rest waits for the next one.
const EVENT_BUDGET: usize = 256;
/// Firewall log lines shown (the newest).
const LOG_LINES: usize = 200;
/// Characters of diff preview shown; the list of changed paths is always
/// complete.
const DIFF_PREVIEW_CHARS: usize = 200_000;

/// The firewall log as text, newest first.
pub fn egress_log_text(events: &[EgressAuditEvent]) -> String {
    if events.is_empty() {
        return "No connections yet".to_string();
    }
    let mut out = String::new();
    for event in events.iter().rev().take(LOG_LINES) {
        let seconds = event.timestamp_ms / 1000;
        let (h, m, s) = ((seconds / 3600) % 24, (seconds / 60) % 60, seconds % 60);
        let verdict = if event.allowed { "ALLOW" } else { "DENY " };
        out.push_str(&format!("{h:02}:{m:02}:{s:02}Z {verdict} {}:{}", event.host, event.port));
        if event.allowed {
            out.push_str(&format!("  up {} B, down {} B", event.bytes_tx, event.bytes_rx));
        }
        out.push_str(&format!("\n    {}\n", event.reason));
    }
    if events.len() > LOG_LINES {
        out.push_str(&format!("... {} older connection(s)\n", events.len() - LOG_LINES));
    }
    out
}

/// The diff as text: every changed path first, then the previews.
pub fn diff_text(diff: &DiffSummary) -> String {
    let mut out = String::new();
    for entry in &diff.entries {
        let mark = match entry.kind {
            DiffKind::Added => 'A',
            DiffKind::Modified => 'M',
            DiffKind::Deleted => 'D',
        };
        out.push_str(&format!("{mark} {}\n", entry.path.display()));
    }
    let mut shown = 0;
    for (index, entry) in diff.entries.iter().enumerate() {
        if shown + entry.preview.len() > DIFF_PREVIEW_CHARS {
            let rest = diff.entries.len() - index;
            out.push_str(&format!("\n{rest} preview(s) not shown: too long. The list above is complete.\n"));
            break;
        }
        shown += entry.preview.len();
        out.push_str(&format!("\n=== {} ===\n{}\n", entry.path.display(), entry.preview.trim_end()));
    }
    out
}

/// The hosts in what the user typed, split at commas and white space.
pub fn parse_allow_list(text: &str) -> Vec<String> {
    text.split(|c: char| c == ',' || c.is_whitespace()).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

#[derive(Script, ScriptHook, Widget)]
pub struct AgentVmWidget {
    #[deref]
    view: View,
    #[rust]
    controller: Option<Controller>,
    /// The running guest's session, as last published.
    #[rust]
    session: Option<Arc<HostSession>>,
    #[rust]
    seen_generation: Option<u64>,
    #[rust]
    seen_audit: Option<u64>,
    #[rust]
    phase: Option<Phase>,
    /// Typed bytes the session's queue had no room for yet.
    #[rust]
    pending_input: Vec<u8>,
    #[rust]
    pending_resize: Option<(u16, u16)>,
    #[rust(true)]
    copy_on_write: bool,
    #[rust]
    agent: usize,
    #[rust]
    surface_texture: Option<(Texture, usize, usize)>,
}

impl AgentVmWidget {
    fn ensure_started(&mut self, cx: &mut Cx) {
        if self.controller.is_some() {
            return;
        }
        let wake: crate::controller::Wake = Arc::new(SignalToUI::set_ui_signal);
        let controller = Controller::new(wake, Box::new(find_images_here), &|name| std::env::var(name).ok());
        let hosts = controller.proxy().policy().allow_list().join(", ");
        self.view.text_input(cx, ids!(allow_list)).set_text(cx, &hosts);
        if let Some(workspace) = default_workspace() {
            self.view.text_input(cx, ids!(workspace)).set_text(cx, &display_path(&workspace));
        }
        self.view.check_box(cx, ids!(cow)).set_active(cx, true, Animate::No);
        self.controller = Some(controller);
        self.sync_state(cx);
    }

    fn set_status(&mut self, cx: &mut Cx, text: &str) {
        self.view.label(cx, ids!(status)).set_text(cx, text);
    }

    /// Copies the worker's published state into the widgets.
    fn sync_state(&mut self, cx: &mut Cx) {
        let Some(controller) = self.controller.as_ref() else { return };
        let generation = controller.read(|shared| shared.generation);
        if self.seen_generation == Some(generation) {
            return;
        }
        let (phase, badge, status, resources, session, diff) = controller.read(|shared| {
            (shared.phase, shared.badge(), shared.status.clone(), shared.resources.clone(), shared.session.clone(), shared.diff.clone())
        });
        self.seen_generation = Some(generation);
        self.phase = Some(phase);
        self.session = session;
        if self.session.is_none() {
            self.pending_input.clear();
            self.pending_resize = None;
        }
        self.view.label(cx, ids!(badge)).set_text(cx, badge);
        self.view.label(cx, ids!(status)).set_text(cx, &status);
        self.view.label(cx, ids!(resources)).set_text(cx, &resources);
        match diff {
            Some(diff) if diff.is_empty() => {
                self.view.label(cx, ids!(diff_summary)).set_text(cx, "No changes in the sandbox");
                self.view.label(cx, ids!(diff_view)).set_text(cx, "");
            }
            Some(diff) => {
                let summary = format!(
                    "{} added, {} modified, {} deleted. Apply writes exactly these to the host.",
                    diff.count(DiffKind::Added),
                    diff.count(DiffKind::Modified),
                    diff.count(DiffKind::Deleted)
                );
                self.view.label(cx, ids!(diff_summary)).set_text(cx, &summary);
                self.view.label(cx, ids!(diff_view)).set_text(cx, &diff_text(&diff));
            }
            None => {
                self.view.label(cx, ids!(diff_summary)).set_text(cx, "Changes the agent makes wait here until you apply them");
                self.view.label(cx, ids!(diff_view)).set_text(cx, "");
            }
        }
    }

    fn with_term<R>(&mut self, cx: &mut Cx, act: impl FnOnce(&mut AgentTermView, &mut Cx) -> R) -> Option<R> {
        let widget = self.view.widget(cx, ids!(term));
        let mut term = widget.borrow_mut::<AgentTermView>()?;
        Some(act(&mut term, cx))
    }

    fn show_surface(&mut self, cx: &mut Cx, surface: Surface) {
        let (width, height) = (surface.width as usize, surface.height as usize);
        let pixels = surface.to_argb();
        if pixels.len() != width * height || pixels.is_empty() {
            return;
        }
        let format = TextureFormat::VecBGRAu8_32 { width, height, data: Some(pixels), updated: TextureUpdated::Full };
        let texture = Texture::new_with_format(cx, format);
        self.view.image(cx, ids!(surface)).set_texture(cx, Some(texture.clone()));
        self.surface_texture = Some((texture, width, height));
        self.view.label(cx, ids!(surface_info)).set_text(cx, &format!("guest surface {width} x {height}"));
        self.view.view(cx, ids!(surface_pane)).redraw(cx);
    }

    /// Handles what the workers signalled: new state, console and terminal
    /// output, session events, firewall log entries.
    fn pump(&mut self, cx: &mut Cx) {
        self.sync_state(cx);
        let Some(controller) = self.controller.as_mut() else { return };
        controller.flush();
        let console = controller.take_console();
        let audit = controller.proxy().audit_generation();
        let log = (self.seen_audit != Some(audit)).then(|| egress_log_text(&controller.proxy().audit_snapshot()));
        if !console.is_empty() {
            self.with_term(cx, |term, cx| term.feed(cx, &console));
        }
        if let Some(log) = log {
            self.seen_audit = Some(audit);
            self.view.label(cx, ids!(egress_log)).set_text(cx, &log);
        }

        let Some(session) = self.session.clone() else { return };
        let mut output = Vec::new();
        let mut ended = None;
        let mut surface = false;
        let mut budget = EVENT_BUDGET;
        while budget > 0 {
            let Some(event) = session.try_event() else { break };
            budget -= 1;
            match event {
                HostEvent::PtyOut { stream_id: STREAM_PTY, data } => output.extend(data),
                HostEvent::Exit { stream_id: STREAM_PTY, code, signal } => {
                    let agent = AGENTS[self.agent.min(AGENTS.len() - 1)];
                    ended = Some(if signal != 0 {
                        format!("{agent} was ended by signal {signal}")
                    } else {
                        format!("{agent} exited with code {code}")
                    });
                }
                HostEvent::Closed { error } => {
                    ended.get_or_insert(match error {
                        Some(error) => format!("The guest's session broke ({error})"),
                        None => "The guest closed its session".to_string(),
                    });
                }
                HostEvent::Surface => surface = true,
                HostEvent::PtyOut { .. } | HostEvent::Exit { .. } | HostEvent::Pong { .. } => {}
            }
        }
        if budget == 0 {
            // More is waiting: take it on the next turn of the event loop.
            SignalToUI::set_ui_signal();
        }
        if !output.is_empty() {
            self.with_term(cx, |term, cx| term.feed(cx, &output));
        }
        if surface {
            if let Some(surface) = session.take_surface() {
                self.show_surface(cx, surface);
            }
        }
        if let Some(why) = ended {
            // Nothing else runs in the guest: it stops with its agent.
            if let Some(controller) = self.controller.as_mut() {
                controller.send(Command::Stop(why));
            }
        }
    }

    /// Sends what was typed and a changed grid size to the guest. A full
    /// queue keeps both for the next signal.
    fn forward_terminal(&mut self, cx: &mut Cx) {
        let Some((typed, resize)) = self.with_term(cx, |term, _| (term.take_input(), term.take_resize())) else { return };
        if let Some(resize) = resize {
            self.pending_resize = Some(resize);
        }
        let Some(session) = self.session.clone() else {
            // No guest to type into.
            self.pending_input.clear();
            return;
        };
        self.pending_input.extend(typed);
        let mut retry = false;
        if let Some((cols, rows)) = self.pending_resize {
            match session.resize(STREAM_PTY, cols, rows) {
                Err(SendError::Full) => retry = true,
                _ => self.pending_resize = None,
            }
        }
        while !self.pending_input.is_empty() {
            let chunk = self.pending_input.len().min(MAX_DATA_CHUNK / 2);
            match session.pty_input(STREAM_PTY, &self.pending_input[..chunk]) {
                Ok(()) => {
                    self.pending_input.drain(..chunk);
                }
                Err(SendError::Full) => {
                    retry = true;
                    break;
                }
                Err(SendError::Closed) | Err(SendError::TooLarge) => {
                    self.pending_input.clear();
                }
            }
        }
        if retry {
            SignalToUI::set_ui_signal();
        }
    }

    fn handle_actions(&mut self, cx: &mut Cx, actions: &Actions) {
        if let Some(active) = self.view.check_box(cx, ids!(cow)).changed(actions) {
            self.copy_on_write = active;
        }
        if let Some(agent) = self.view.drop_down(cx, ids!(agent)).changed(actions) {
            self.agent = agent;
        }
        if self.view.button(cx, ids!(start)).clicked(actions) {
            let text = self.view.text_input(cx, ids!(workspace)).text();
            if text.trim().is_empty() {
                self.set_status(cx, "Name the workspace directory the agent may work in first");
            } else {
                let grid = self.with_term(cx, |term, cx| {
                    term.clear(cx);
                    term.take_key_focus(cx);
                    term.grid()
                });
                let (cols, rows) = grid.unwrap_or((80, 24));
                let request = StartRequest {
                    agent: AGENTS[self.agent.min(AGENTS.len() - 1)].to_string(),
                    workspace: parse_path(&text),
                    copy_on_write: self.copy_on_write,
                    cols,
                    rows,
                };
                self.send(Command::Start(request));
            }
        }
        if self.view.button(cx, ids!(stop)).clicked(actions) {
            self.send(Command::Stop("Stopped".to_string()));
        }
        if self.view.button(cx, ids!(reset)).clicked(actions) {
            self.with_term(cx, |term, cx| term.clear(cx));
            self.send(Command::Reset);
        }
        if self.view.button(cx, ids!(diff_refresh)).clicked(actions) {
            self.send(Command::RefreshDiff);
        }
        if self.view.button(cx, ids!(diff_apply)).clicked(actions) {
            self.send(Command::ApplyDiff);
        }
        if self.view.button(cx, ids!(diff_discard)).clicked(actions) {
            self.send(Command::Discard);
        }
        let allow_list = self.view.text_input(cx, ids!(allow_list));
        if self.view.button(cx, ids!(allow_apply)).clicked(actions) || allow_list.returned(actions).is_some() {
            self.apply_allow_list(cx, &allow_list.text());
        }
        if self.view.button(cx, ids!(tab_terminal)).clicked(actions) {
            self.show_tab(cx, false);
        }
        if self.view.button(cx, ids!(tab_surface)).clicked(actions) {
            self.show_tab(cx, true);
        }
    }

    fn send(&mut self, command: Command) {
        if let Some(controller) = self.controller.as_mut() {
            controller.send(command);
        }
    }

    fn apply_allow_list(&mut self, cx: &mut Cx, text: &str) {
        let Some(controller) = self.controller.as_ref() else { return };
        // Takes effect for the next connection; open ones stay open.
        let rejected = controller.proxy().set_allow_list(parse_allow_list(text));
        let hosts = controller.proxy().policy().allow_list().to_vec();
        self.view.text_input(cx, ids!(allow_list)).set_text(cx, &hosts.join(", "));
        let status = if rejected.is_empty() {
            format!("The guest may now reach {} host(s); everything else is refused", hosts.len())
        } else {
            format!("Not host names, left out: {}. The guest may reach {} host(s).", rejected.join(", "), hosts.len())
        };
        self.set_status(cx, &status);
    }

    fn show_tab(&mut self, cx: &mut Cx, surface: bool) {
        self.view.view(cx, ids!(term_pane)).set_visible(cx, !surface);
        self.view.view(cx, ids!(surface_pane)).set_visible(cx, surface);
        if surface && self.surface_texture.is_none() {
            self.view.label(cx, ids!(surface_info)).set_text(cx, "the guest has sent no surface yet");
        }
        self.view.redraw(cx);
    }
}

impl Widget for AgentVmWidget {
    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        self.view.draw_walk(cx, scope, walk)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.ensure_started(cx);
        self.view.handle_event(cx, event, scope);
        if let Event::Actions(actions) = event {
            self.handle_actions(cx, actions);
        }
        if let Event::Signal = event {
            self.pump(cx);
        }
        self.forward_terminal(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_agent_vm::cow_workspace::DiffEntry;
    use std::path::PathBuf;

    #[test]
    fn log_and_diff_text_show_what_the_user_decides_on() {
        let event = |id: u64, host: &str, allowed: bool, reason: &str| EgressAuditEvent {
            id,
            timestamp_ms: 3_723_000 + id * 1000,
            host: host.to_string(),
            port: 443,
            allowed,
            reason: reason.to_string(),
            bytes_tx: 120,
            bytes_rx: 4096,
        };
        assert_eq!(egress_log_text(&[]), "No connections yet");
        let log = egress_log_text(&[
            event(1, "api.anthropic.com", true, "allow-list: api.anthropic.com"),
            event(2, "example.org", false, "host is not on the allow-list"),
        ]);
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines[0], "01:02:05Z DENY  example.org:443", "newest first");
        assert_eq!(lines[1], "    host is not on the allow-list");
        assert_eq!(lines[2], "01:02:04Z ALLOW api.anthropic.com:443  up 120 B, down 4096 B");
        let many: Vec<_> = (0..LOG_LINES as u64 + 5).map(|id| event(id, "api.openai.com", true, "ok")).collect();
        assert!(egress_log_text(&many).ends_with("... 5 older connection(s)\n"));

        let entry = |path: &str, kind, preview: &str| DiffEntry {
            path: PathBuf::from(path),
            kind,
            sandbox: None,
            original: None,
            preview: preview.to_string(),
        };
        let diff = DiffSummary {
            entries: vec![
                entry("src/a.rs", DiffKind::Modified, "@@ -1 +1 @@\n-old\n+new\n"),
                entry("big.bin", DiffKind::Added, &"x".repeat(DIFF_PREVIEW_CHARS)),
                entry("gone.txt", DiffKind::Deleted, "-bye\n"),
            ],
        };
        let text = diff_text(&diff);
        assert!(text.starts_with("M src/a.rs\nA big.bin\nD gone.txt\n"), "every path is listed first");
        assert!(text.contains("=== src/a.rs ===\n@@ -1 +1 @@\n-old\n+new\n"));
        assert!(text.contains("2 preview(s) not shown"), "a long preview is cut, and said so");

        assert_eq!(parse_allow_list(" api.openai.com,api.anthropic.com\n*.googleapis.com ,, "), [
            "api.openai.com",
            "api.anthropic.com",
            "*.googleapis.com"
        ]);
    }
}
