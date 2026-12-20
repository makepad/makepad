//! The Startup OS screen: which OS this Mac starts by default, a choice of
//! macOS or MakepadOS, "Next boot only" (on by default), Set as Default and
//! Reboot into…, with the exact administrator commands behind Details. The worker
//! asks for the Mac password in a system dialog, then one authorization prompt
//! runs `bless` and, for a reboot, a clean `shutdown -r now`. Dry Run switches
//! only the simulated disk and asks nothing.
//!
//! Per frame nothing runs; the volumes are re-read from each scan.

use crate::app_view::AppView;
use crate::worker::{InstallerCmd, StartupJob};
use makepad_os_apple_installer::{StartupAction, StartupChoice, StartupDisks, StartupOs};
use makepad_widgets::*;

pub(crate) struct StartupState {
    pub(crate) disks: Option<StartupDisks>,
    pub(crate) error: String,
    pub(crate) os: StartupOs,
    /// The user picked an OS: scans no longer move the selection.
    pub(crate) picked: bool,
    pub(crate) next_only: bool,
    pub(crate) busy: bool,
    pub(crate) status: String,
    pub(crate) details: bool,
}

impl Default for StartupState {
    fn default() -> Self {
        Self {
            disks: None,
            error: String::new(),
            os: StartupOs::MakepadOs,
            picked: false,
            next_only: true,
            busy: false,
            status: String::new(),
            details: false,
        }
    }
}

impl StartupState {
    /// Set Default OS never restarts; Reboot restarts once or for good.
    pub(crate) fn choice(&self, reboot: bool) -> StartupChoice {
        let action = match (reboot, self.next_only) {
            (false, _) => StartupAction::SetDefault,
            (true, true) => StartupAction::RestartOnce,
            (true, false) => StartupAction::RestartAsDefault,
        };
        StartupChoice { os: self.os, action }
    }

    /// The badge: what starts when nobody holds the Power button.
    pub(crate) fn current_label(&self) -> String {
        let Some(d) = &self.disks else { return "Unknown".into() };
        match d.default_os().and_then(|os| d.volume(os)) {
            Some(v) if v.name == v.os.label() => v.name.clone(),
            Some(v) => format!("{} · {}", v.os.label(), v.name),
            None => d.default_device.as_deref().map_or("Unknown".into(), |dev| format!("Another disk ({dev})")),
        }
    }

    pub(crate) fn stub_label(&self) -> String {
        match &self.disks {
            None if self.error.is_empty() => "Looking at this Mac…".into(),
            None => format!("Cannot read the startup disks: {}", self.error),
            Some(d) => match &d.makepados {
                None => "No MakepadOS boot stub yet: install MakepadOS first.".into(),
                Some(m) if d.makepados_ready => format!("MakepadOS ({}) is ready to start.", m.name),
                Some(m) => format!("MakepadOS ({}) is not activated yet: finish the Recovery step first.", m.name),
            },
        }
    }

    /// Both buttons' exact commands; `None` while the choice is refused.
    pub(crate) fn preview(&self, admin: &str) -> Option<String> {
        let d = self.disks.as_ref()?;
        let admin = if admin.is_empty() { "<you>" } else { admin };
        let reboot = d.command_preview(self.choice(true), admin).ok()?;
        let set = d.command_preview(self.choice(false), admin).ok()?;
        Some(format!("Reboot into {}:\n{reboot}\nSet Default OS:\n{set}", self.os.label()))
    }
}

impl AppView {
    /// Re-reads the two startup volumes from the latest scan; until the user
    /// picks, the choice is the OS that does not start by default.
    pub(crate) fn refresh_startup(&mut self) {
        let Some(h) = &self.host else {
            self.startup.disks = None;
            return;
        };
        match StartupDisks::inspect(h, self.blessed_stub.as_ref()) {
            Ok(d) => {
                if !self.startup.picked {
                    self.startup.os = match d.default_os() {
                        Some(StartupOs::MakepadOs) => StartupOs::MacOs,
                        _ => StartupOs::MakepadOs,
                    };
                }
                self.startup.error.clear();
                self.startup.disks = Some(d);
            }
            Err(e) => {
                self.startup.disks = None;
                self.startup.error = e.to_string();
            }
        }
    }

    /// Why a switch cannot run, if it cannot.
    pub(crate) fn startup_blocker(&self, choice: StartupChoice) -> Option<String> {
        if self.is_busy() {
            return Some("A job is running.".into());
        }
        let Some(d) = &self.startup.disks else { return Some(self.startup.stub_label()) };
        if let Err(e) = d.check(choice) {
            return Some(e.to_string());
        }
        if self.host.as_ref().is_some_and(|h| !h.simulated) {
            return choice.action.live_restriction().map(str::to_owned);
        }
        None
    }

    pub(crate) fn startup_actions(&mut self, cx: &mut Cx, ui: &WidgetRef, actions: &Actions) {
        if let Some(i) = ui.radio_button_set(cx, ids_array!(startup_macos, startup_makepados)).selected(cx, actions) {
            self.startup.os = if i == 0 { StartupOs::MacOs } else { StartupOs::MakepadOs };
            self.startup.picked = true;
            self.startup.status.clear();
        }
        if ui.button(cx, ids!(startup_details)).clicked(actions) {
            self.startup.details = !self.startup.details;
        }
        if let Some(on) = ui.check_box(cx, ids!(startup_next_only)).changed(actions) {
            self.startup.next_only = on;
        }
        for (path, reboot) in [(ids!(startup_set_default), false), (ids!(startup_reboot), true)] {
            if ui.button(cx, path).clicked(actions) {
                self.run_startup(reboot);
            }
        }
    }

    fn run_startup(&mut self, reboot: bool) {
        let choice = self.startup.choice(reboot);
        if let Some(why) = self.startup_blocker(choice) {
            self.startup.status = why;
            return;
        }
        let (Some(host), Some(disks)) = (self.host.clone(), self.startup.disks.clone()) else { return };
        self.startup.busy = true;
        let what = disks.summary(choice).unwrap_or_default();
        self.startup.status = if host.simulated { format!("Dry run: {what}…") } else { format!("Authorize: {what}…") };
        let admin_user = self.admin_user.clone();
        self.send(InstallerCmd::SetStartup(Box::new(StartupJob { host, disks, choice, admin_user })));
    }

    /// The worker's answer: the status line and, while the Mac keeps
    /// running, the disk as it is now.
    pub(crate) fn startup_done(&mut self, result: makepad_os_apple_installer::Result<String>, host: Option<makepad_os_apple_installer::HostInfo>) {
        self.startup.busy = false;
        self.startup.status = match result {
            Ok(text) => text,
            Err(e) => format!("Not switched: {e}"),
        };
        if let Some(h) = host {
            self.host = Some(h);
            self.startup.picked = false;
            self.refresh_startup();
        }
    }

    pub(crate) fn render_startup(&mut self, cx: &mut Cx, ui: &WidgetRef) {
        let s = &self.startup;
        ui.label(cx, ids!(startup_current.text)).set_text(cx, &s.current_label());
        let ready = s.disks.as_ref().is_some_and(|d| d.makepados_ready);
        let has_stub = s.disks.as_ref().is_some_and(|d| d.makepados.is_some());
        ui.radio_button(cx, ids!(startup_macos)).set_active(cx, s.os == StartupOs::MacOs, Animate::No);
        ui.radio_button(cx, ids!(startup_makepados)).set_active(cx, s.os == StartupOs::MakepadOs, Animate::No);
        ui.widget(cx, ids!(startup_makepados)).set_disabled(cx, !ready);
        ui.widget(cx, ids!(startup_macos)).set_disabled(cx, !has_stub);
        ui.check_box(cx, ids!(startup_next_only)).set_active(cx, s.next_only, Animate::No);
        let preview = s.preview(&self.admin_user);
        ui.widget(cx, ids!(startup_details)).set_visible(cx, preview.is_some());
        ui.button(cx, ids!(startup_details)).set_text(cx, if s.details { "Details ▾" } else { "Details ▸" });
        ui.widget(cx, ids!(startup_commands)).set_visible(cx, s.details && preview.is_some());
        ui.label(cx, ids!(startup_preview)).set_text(cx, preview.as_deref().unwrap_or_default());
        let reboot = s.choice(true);
        let set = s.choice(false);
        ui.button(cx, ids!(startup_reboot)).set_text(cx, &format!("Reboot into {}", s.os.label()));
        let can = |c| self.startup_blocker(c).is_none();
        ui.button(cx, ids!(startup_reboot)).set_enabled(cx, can(reboot));
        ui.button(cx, ids!(startup_set_default)).set_enabled(cx, can(set));
        // A reboot starts at once: the one thing worth saying before it does.
        let status = match (s.status.is_empty(), self.startup_blocker(reboot)) {
            (false, _) => s.status.clone(),
            (true, Some(why)) => why,
            (true, None) => "Save your work first: the Mac restarts at once.".into(),
        };
        ui.label(cx, ids!(startup_status)).set_text(cx, &status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_apple_installer::sim::DedicatedDisk;

    #[test]
    fn startup_choice_defaults_to_next_boot_only_and_explains_every_refusal() {
        let mut v = AppView::default();
        v.simulated = true;
        assert_eq!(v.startup.choice(true).action, StartupAction::RestartOnce, "Next boot only is on by default");
        assert_eq!(v.startup.choice(false).action, StartupAction::SetDefault);
        v.startup.next_only = false;
        assert_eq!(v.startup.choice(true).action, StartupAction::RestartAsDefault);
        assert_eq!(v.startup_blocker(v.startup.choice(true)).as_deref(), Some("Looking at this Mac…"));
        let disk = DedicatedDisk::new().unwrap();
        v.host = Some(disk.host.clone());
        v.refresh_startup();
        assert_eq!(v.startup.current_label(), "macOS · Macintosh HD");
        assert!(v.startup.stub_label().starts_with("No MakepadOS boot stub"));
        assert_eq!(v.startup.preview("alice"), None, "a refused choice shows no commands");
        assert!(v.startup_blocker(v.startup.choice(true)).is_some());
        let mut live = AppView::default();
        live.host = v.host.clone();
        live.startup = StartupState { disks: v.startup.disks.clone(), os: StartupOs::MacOs, ..StartupState::default() };
        assert!(live.startup_blocker(live.startup.choice(false)).is_some_and(|why| why.contains("boot stub")));

    }
}
