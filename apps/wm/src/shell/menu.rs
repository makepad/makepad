//! `shell/plugins/menu/` — the omarchy menu AND the launcher.
//!
//! One surface, two doors: `Super+Space` opens it at the root of
//! `default/omarchy/omarchy-menu.jsonc`, `Super+Alt+Space` opens it on the
//! `apps` provider (the launcher). Geometry, type and behavior are read
//! from `Menu.qml` / `MenuModel.js`:
//!
//! * card 300 wide, `panelPadding` 18 all round, a 34px header, 6px to the
//!   rows, hard corners, a 2px `hyprland.active-border-foreground` border,
//!   over a full-screen scrim at `background` α .5;
//! * rows 50px (58 with a detail line), 3px apart, 28px of "peek" so a
//!   clipped list always ends mid-row, icon column 36 at left margin 8 with
//!   6 to the label (18 when a row has no icon), a 14px chevron column at
//!   right margin 8, and a 17px divider (1px hairline at fg α .2) between
//!   same-parent matches and deeper ones;
//! * height = 18*2 + 34 + 6 + rows, capped at 70% of the screen; centered
//!   horizontally, centered vertically on open, and the top FREEZES on the
//!   first keystroke so the card only grows downward after that;
//! * type: header and row label `heading` 16, detail `bodySmall` 11 at α
//!   .52, chevron at α .36, empty state `displayLarge` 28 + `title` 14;
//! * no animations anywhere.
//!
//! Mouse use works exactly like the original: hover moves the cursor row
//! (through a pointer-move gate so a list moving under a still pointer does
//! not reselect), the pointing hand shows on enabled rows, a click
//! activates, a click outside the card cancels, and the wheel scrolls.

use makepad_widgets::*;
use makepad_app_host::ClientId;
use makepad_widgets::app_icon::AppIconDraw;
use crate::desktop::DesktopStyle;

use crate::binds::{combo_text, keymap};
use crate::theme;

use super::launcher;
use super::ui::{contains, rect, DrawShellFill, Ico, ShellDraw};
use super::{alpha, fade, MenuTokens, ShellTokens};

mod classic;
mod win11;
use classic::ClassicMenus;
pub(super) use win11::{draw_win11_flyout, draw_win11_settings};

// ======================================================================
// The model
// ======================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuKind {
    /// Opens a submenu.
    Menu,
    /// Runs something of ours.
    Action,
    /// An `apps` provider row.
    App,
    /// A link (omarchy opens a URL) — inert here.
    Link,
    /// Listed for shape, does nothing in nested mode.
    Inert,
}

#[derive(Clone, Debug)]
pub struct MenuItem {
    /// Dotted id — the tree IS the id space, like the jsonc.
    pub id: String,
    pub label: String,
    pub icon: Option<Ico>,
    pub kind: MenuKind,
    /// Appends " ✓" to the label.
    pub checked: bool,
    /// A divider line is drawn above this row when browsing.
    pub divider: bool,
    /// Drawn at α .4, skipped by the cursor, ignores clicks.
    pub disabled: bool,
    pub description: String,
    pub aliases: Vec<String>,
}

impl MenuItem {
    fn new(id: &str, label: &str, kind: MenuKind) -> Self {
        Self {
            id: id.to_string(),
            label: label.to_string(),
            icon: None,
            kind,
            checked: false,
            divider: false,
            disabled: false,
            description: String::new(),
            aliases: Vec::new(),
        }
    }
    fn icon(mut self, ico: Ico) -> Self {
        self.icon = Some(ico);
        self
    }
    fn divided(mut self) -> Self {
        self.divider = true;
        self
    }
    fn aliases(mut self, a: &[&str]) -> Self {
        self.aliases = a.iter().map(|s| s.to_string()).collect();
        self
    }
    fn describe(mut self, d: &str) -> Self {
        self.description = d.to_string();
        self
    }

    /// The parent id (`""` for a root entry).
    pub fn parent(&self) -> &str {
        // App ids can themselves contain dots (foreign desktop entries).
        if self.id.starts_with("window-menu.") { return "window-menu"; }
        if self.id.starts_with("dock.") { return "dock"; }
        // The settings window leads the menu of the desktop's settings.
        if self.id == "system.settings" { return "style"; }
        match self.id.rfind('.') {
            Some(i) => &self.id[..i],
            None => "",
        }
    }

    /// The last dotted segment, `_`/`-` turned into spaces — what
    /// `MenuModel.js` searches as the leaf id.
    fn leaf(&self) -> String {
        self.id
            .rsplit('.')
            .next()
            .unwrap_or("")
            .replace(['_', '-'], " ")
            .to_lowercase()
    }

    pub fn depth(&self) -> usize {
        self.id.matches('.').count()
    }
}

/// The omarchy menu tree (`default/omarchy/omarchy-menu.jsonc`), root order
/// and children as declared. Entries with nothing behind them in nested
/// mode are listed and DISABLED rather than dropped, so the menu keeps its
/// real shape and tells the truth about what it can do. `style` is the
/// exception: it is the desktop's Settings menu too, so it holds what works
/// here (`bare_metal`: a desktop on no other OS, without a headset).
pub fn omarchy_tree(bare_metal: bool) -> Vec<MenuItem> {
    let mut v: Vec<MenuItem> = Vec::new();
    let mut menu = |id: &str, label: &str, ico: Ico| {
        v.push(MenuItem::new(id, label, MenuKind::Menu).icon(ico));
    };
    menu("apps", "Apps", Ico::Menu);
    menu("learn", "Learn", Ico::Search);
    menu("trigger", "Trigger", Ico::Record);
    menu("style", "Style", Ico::Moon);
    menu("setup", "Setup", Ico::Keyboard);
    menu("install", "Install", Ico::Refresh);
    menu("remove", "Remove", Ico::Close);
    menu("update", "Update", Ico::Refresh);
    menu("about", "About", Ico::Dot);
    menu("system", "System", Ico::Power);

    // Aliases the jsonc carries so typing "settings" finds Setup, etc.
    for (id, aliases) in [
        ("apps", &["app", "applications"][..]),
        ("setup", &["settings"][..]),
        ("remove", &["uninstall"][..]),
        ("system", &["power-menu", "power"][..]),
    ] {
        if let Some(item) = v.iter_mut().find(|i| i.id == id) {
            item.aliases = aliases.iter().map(|s| s.to_string()).collect();
        }
    }

    let mut child = |parent: &str, leaf: &str, label: &str, kind: MenuKind| {
        v.push(MenuItem::new(&format!("{}.{}", parent, leaf), label, kind));
    };
    for (leaf, label) in [
        ("keybindings", "Keybindings"),
        ("omarchy", "Omarchy"),
        ("hyprland", "Hyprland"),
        ("neovim", "Neovim"),
        ("bash", "Bash"),
        ("tmux-keybindings", "Tmux"),
        ("herdr-keybindings", "Herdr"),
        ("community", "Community"),
    ] {
        child("learn", leaf, label, MenuKind::Menu);
    }
    for (leaf, label) in [
        ("emoji", "Emoji"),
        ("reminder", "Reminder"),
        ("capture", "Capture"),
        ("transcode", "Transcode"),
        ("share", "Share"),
        ("toggle", "Toggle"),
        ("hardware", "Hardware"),
        ("tests", "Tests"),
    ] {
        child("trigger", leaf, label, MenuKind::Action);
    }
    child("system", "settings", "System Settings…", MenuKind::Action);
    for (leaf, label) in [
        ("theme", "Theme"),
        ("background", "Background"),
        ("bar", "Bar"),
        ("vr", "VR Mode"),
        ("vr-recenter", "VR Recenter"),
    ] {
        if bare_metal && leaf.starts_with("vr") { continue; }
        child("style", leaf, label, MenuKind::Action);
    }
    for (leaf, label) in [
        ("monitors", "Monitors"),
        ("keybindings", "Keybindings"),
        ("input", "Input"),
        ("network", "Network"),
        ("default", "Defaults"),
        ("plugin", "Plugins"),
        ("security", "Security"),
        ("config", "Config"),
        ("direct-boot", "Direct Boot"),
        ("reset", "Reset"),
    ] {
        child("setup", leaf, label, MenuKind::Menu);
    }
    for (leaf, label) in [
        ("package", "Package"),
        ("aur", "AUR"),
        ("ai", "AI"),
        ("service", "Service"),
        ("development", "Development"),
        ("editor", "Editor"),
        ("style", "Style"),
        ("gaming", "Gaming"),
        ("browser", "Browser"),
        ("webapp", "Web App"),
        ("terminal", "Terminal"),
        ("tui", "TUI"),
        ("windows", "Windows"),
        ("preinstalls", "Preinstalls"),
    ] {
        child("install", leaf, label, MenuKind::Menu);
    }
    for (leaf, label) in [
        ("package", "Package"),
        ("ai", "AI"),
        ("service", "Service"),
        ("development", "Development"),
        ("theme", "Theme"),
        ("gaming", "Gaming"),
        ("browser", "Browser"),
        ("webapp", "Web App"),
        ("tui", "TUI"),
        ("windows", "Windows"),
        ("preinstalls", "Preinstalls"),
        ("security", "Security"),
    ] {
        child("remove", leaf, label, MenuKind::Menu);
    }
    for (leaf, label) in [
        ("omarchy", "Omarchy"),
        ("channel", "Channel"),
        ("config", "Config"),
        ("themes", "Themes"),
        ("process", "Process"),
        ("hardware", "Hardware"),
        ("firmware", "Firmware"),
        ("password", "Password"),
        ("timezone", "Timezone"),
        ("time", "Time"),
    ] {
        child("update", leaf, label, MenuKind::Action);
    }
    for (leaf, label) in [
        ("screensaver", "Screensaver"),
        ("lock", "Lock"),
        ("suspend", "Suspend"),
        ("hibernate", "Hibernate"),
        ("logout", "Logout"),
        ("reboot", "Reboot"),
        ("shutdown", "Shutdown"),
    ] {
        child("system", leaf, label, MenuKind::Action);
    }

    // What this desktop can really do. Everything else stays listed and
    // disabled — the menu never offers an action it cannot perform.
    let live: &[(&str, MenuKind, Option<Ico>, &[&str], &str)] = &[
        (
            "learn.keybindings",
            MenuKind::Menu,
            Some(Ico::Keyboard),
            &["keys", "shortcuts"],
            "Every binding this desktop answers to",
        ),
        (
            "system.settings",
            MenuKind::Action,
            Some(Ico::Monitor),
            &["settings", "preferences"],
            "Displays, sound, network and the rest",
        ),
        (
            "style.theme",
            MenuKind::Menu,
            Some(Ico::Moon),
            &["theme", "themes"],
            if bare_metal { "Switch theme" } else { "Switch or import a theme" },
        ),
        (
            "style.background",
            MenuKind::Action,
            Some(Ico::Monitor),
            &["wallpaper"],
            "Next background of this theme",
        ),
        (
            "style.bar",
            MenuKind::Action,
            Some(Ico::Menu),
            &["bar", "top bar"],
            "Show or hide the top bar",
        ),
        (
            "style.vr",
            MenuKind::Action,
            Some(Ico::Monitor),
            &["vr", "3d", "headset", "stereo"],
            "Windows as panels in 3D (SUPER+ALT+V)",
        ),
        (
            "style.vr-recenter",
            MenuKind::Action,
            Some(Ico::Monitor),
            &["recenter"],
            "VR: look straight ahead again (SUPER+ALT+Home)",
        ),
        ("apps", MenuKind::Menu, Some(Ico::Menu), &[], ""),
    ];
    for (id, kind, ico, aliases, desc) in live {
        if let Some(item) = v.iter_mut().find(|i| &i.id == id) {
            item.kind = *kind;
            if let Some(ico) = ico {
                item.icon = Some(*ico);
            }
            if !aliases.is_empty() {
                item.aliases = aliases.iter().map(|s| s.to_string()).collect();
            }
            if !desc.is_empty() {
                item.description = desc.to_string();
            }
        }
    }
    let alive: &[&str] = &[
        "apps",
        "learn",
        "learn.keybindings",
        "style",
        "system.settings",
        "style.theme",
        "style.background",
        "style.bar",
        "style.vr",
        "style.vr-recenter",
        "system",
    ];
    for item in v.iter_mut() {
        if !alive.contains(&item.id.as_str()) {
            item.disabled = true;
        }
    }
    v
}

/// The `style.theme` submenu: every installed theme, then the import list
/// where there is an omarchy to import from.
fn theme_items(bare_metal: bool) -> Vec<MenuItem> {
    let current = std::fs::read_to_string(theme::themes_dir().join("../current-theme"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| theme::DEFAULT_THEME.to_string());
    let mut v: Vec<MenuItem> = theme::installed_themes()
        .into_iter()
        .map(|name| {
            let mut item = MenuItem::new(
                &format!("style.theme.{}", name),
                &name.replace('-', " "),
                MenuKind::Action,
            )
            .icon(Ico::Moon)
            .aliases(&[name.as_str()]);
            item.checked = name == current;
            item
        })
        .collect();
    if bare_metal { return v; }
    v.push(
        MenuItem::new("style.theme.import", "Import from omarchy…", MenuKind::Menu)
            .icon(Ico::Refresh)
            .aliases(&["import", "omarchy"]),
    );
    for name in theme::OMARCHY_THEMES {
        v.push(
            MenuItem::new(
                &format!("style.theme.import.{}", name),
                &name.replace('-', " "),
                MenuKind::Action,
            )
            .icon(Ico::Moon)
            .aliases(&[name]),
        );
    }
    v
}

/// `learn.keybindings` — `omarchy-menu-keybindings`, showing OUR binds with
/// the combos this OS actually answers to.
fn key_items() -> Vec<MenuItem> {
    keymap()
        .iter()
        .enumerate()
        .map(|(i, bind)| {
            MenuItem::new(
                &format!("learn.keybindings.{}", i),
                bind.help,
                MenuKind::Inert,
            )
            .describe(&combo_text(bind))
            .icon(Ico::Keyboard)
        })
        .collect()
}

#[cfg(makepad_os)]
pub(crate) fn restart_to_startup_disk(confirmed: bool) -> i32 {
    unsafe extern "C" { fn mkp_wm_restart_to_startup_disk(confirm: u64) -> i32; }
    // SAFETY: the boot host accepts a scalar capability probe or WM_SWITCH_OS_MAGIC.
    unsafe { mkp_wm_restart_to_startup_disk(if confirmed { 0x5357_4954_4348_4F53 } else { 0 }) }
}

/// One drawn row.
#[derive(Clone, Debug)]
pub struct MenuRow {
    pub label: String,
    pub detail: String,
    pub icon: Option<Ico>,
    pub target: String,
    pub kind: MenuKind,
    pub disabled: bool,
    pub has_children: bool,
    /// A 17px divider sits above this row (same-parent matches above,
    /// deeper matches below).
    pub divider: bool,
}

/// Which token set the surface wears — the menu's, or the launcher's
/// translucent card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuSkin {
    Menu,
    Launcher,
}

pub(crate) struct DockMenu<'a> {
    pub id: &'a str,
    /// Only macOS has a pinned section.
    pub pinned: Option<bool>,
    pub launchable: bool,
}

#[derive(Clone, Debug)]
pub struct MenuModel {
    pub open: bool,
    pub skin: MenuSkin,
    /// The parent id whose children are showing.
    pub path: String,
    /// Visited parents, for Backspace/Left.
    pub stack: Vec<(String, usize)>,
    pub filter: String,
    pub sel: usize,
    pub rows: Vec<MenuRow>,
    pub scroll: usize,
    items: Vec<MenuItem>,
    /// The host can restart to the Mac's configured startup disk.
    startup_disk: bool,
    /// The card top, frozen on the first keystroke or descent.
    pub frozen_top: Option<f64>,
    /// What the `apps` provider may list (apps.rs); the host sets it from
    /// its registry at startup.
    pub launchable: crate::apps::Launchable,
    /// The apps the dock had no room for, listed under the `dock` path as
    /// `dock.<app>` rows.
    dock_rest: Vec<MenuItem>,
    /// A snapshot of the running windows belonging to a right-clicked dock item.
    window_menu: Vec<MenuItem>,
    /// Whether the dock hides itself (the Theme menu's check row).
    pub dock_autohide: bool,
    pub tap_to_click: bool,
    /// `Some(dark)` when the current style has a dark variant: the Theme
    /// menu then offers the appearance row.
    pub dark_choice: Option<bool>,
}

impl Default for MenuModel {
    fn default() -> Self {
        Self {
            open: false,
            skin: MenuSkin::Menu,
            path: String::new(),
            stack: Vec::new(),
            filter: String::new(),
            sel: 0,
            rows: Vec::new(),
            scroll: 0,
            items: Vec::new(),
            startup_disk: false,
            frozen_top: None,
            launchable: Default::default(),
            dock_rest: Vec::new(),
            window_menu: Vec::new(),
            dock_autohide: false,
            tap_to_click: false,
            dark_choice: None,
        }
    }
}

/// The path of the desktop's own menu. The caller brings its rows: there is no tree to list.
const MENU_BAR: &str = "menubar";

impl MenuModel {
    /// Every item of the tree plus the providers that are live under the
    /// current path (`style.theme`, `learn.keybindings`).
    ///
    /// The `apps` provider is ALWAYS in the index, whatever the path:
    /// `Menu.qml` searches every descendant of the open menu, so typing
    /// "vj" at the root has to find Apps > VJ. Which rows are LISTED is
    /// still the path's business — the search filter does that.
    fn all_items(path: &str, launchable: &crate::apps::Launchable) -> Vec<MenuItem> {
        let mut items = omarchy_tree(cfg!(makepad_os));
        if path.starts_with("start") {
            for (id,label,kind,icon) in [
                ("start.programs","Programs",MenuKind::Menu,Ico::Menu),
                ("start.documents","Documents",MenuKind::Action,Ico::Photo),
                ("start.settings","Settings",MenuKind::Menu,Ico::Monitor),
                ("start.search","Search",MenuKind::Menu,Ico::Search),
                ("start.run","Run…",MenuKind::Menu,Ico::Keyboard),
                ("start.power","Shut Down…",MenuKind::Action,Ico::Power),
            ] {items.push(MenuItem::new(id,label,kind).icon(icon));}
        }
        items.extend(launcher::apps(launchable));
        items.push(MenuItem::new("desktop","Theme",MenuKind::Menu));
        // The appearance toggle selects the dark variant of each sheet.
        for entry in makepad_widgets::desktop_style::picks() {
            items.push(MenuItem::new(&format!("desktop.{}",entry.id),entry.label,MenuKind::Action));
        }
        if path.starts_with("style.theme") {
            items.extend(theme_items(cfg!(makepad_os)));
        }
        if path.starts_with("learn.keybindings") {
            items.extend(key_items());
        }
        items
    }

    /// The menu tree plus, under `dock`, the apps the dock had no room for.
    fn items_for(&self, path: &str) -> Vec<MenuItem> {
        let mut items = match path {
            "win11" => win11::items(&self.launchable),
            "window-menu" => return self.window_menu.clone(),
            MENU_BAR => return Vec::new(),
            _ => Self::all_items(path, &self.launchable),
        };
        if self.startup_disk {
            let restart = MenuItem::new("system.reboot", "Restart to Startup Disk", MenuKind::Menu)
                .icon(Ico::Power)
                .aliases(&["macOS", "restart"])
                .describe("Returns to macOS if it is the default");
            if let Some(item) = items.iter_mut().find(|i| i.id == "system.reboot") {
                *item = restart.clone();
            }
            if path == "win11" {
                items.push(restart);
            } else if path == "apps" && self.skin == MenuSkin::Launcher {
                items.push(MenuItem { id: "apps.startup-disk".into(), ..restart.divided() });
            }
            // Keep the destructive action out of the parent menus' search results.
            if path == "system.reboot" {
                items.push(MenuItem::new("system.reboot.cancel", "Cancel", MenuKind::Action).icon(Ico::Close));
                items.push(MenuItem::new("system.reboot.confirm", "Restart now", MenuKind::Action)
                    .icon(Ico::Power).describe("Unsaved work will be lost"));
            }
        }
        if path.starts_with("desktop") {
            if let Some(dark) = self.dark_choice {
                let mut row = MenuItem::new("desktop.appearance", "Dark mode", MenuKind::Action);
                row.checked = dark;
                items.push(row);
            }
            let mut row = MenuItem::new("desktop.autohide-dock", "Auto-hide dock", MenuKind::Action).divided();
            row.checked = self.dock_autohide;
            items.push(row);
            for (id, label) in [
                ("desktop.window-maximise", "Maximise window"),
                ("desktop.window-fullscreen", "Fullscreen window"),
                ("desktop.window-restore", "Restore window"),
            ] {
                let row = MenuItem::new(id, label, MenuKind::Action);
                items.push(if id == "desktop.window-maximise" { row.divided() } else { row });
            }
            // The direct backend reads the touchpad itself; elsewhere the OS owns the choice.
            // (Natural scrolling lives with the devices: Display > Mouse & touchpad.)
            if cfg!(target_os = "linux") {
                let mut row = MenuItem::new("desktop.tap-to-click", "Tap to click", MenuKind::Action).divided();
                row.checked = self.tap_to_click;
                items.push(row);
            }
        }
        if path.starts_with("dock") {
            items.push(MenuItem::new("dock", "More apps", MenuKind::Menu));
            items.extend(self.dock_rest.iter().cloned());
        }
        items
    }

    fn open_window_menu(&mut self, windows: &[(ClientId, String)], app: Option<DockMenu<'_>>) {
        let items = &mut self.window_menu;
        items.clear();
        let mac = app.as_ref().is_some_and(|app| app.pinned.is_some());
        if let Some(app) = &app {
            if let Some(pinned) = app.pinned {
                let (action, label) = if pinned { ("remove", "Remove from Dock") } else { ("keep", "Keep in Dock") };
                items.push(MenuItem::new(&format!("window-menu.{action}:{}", app.id), label, MenuKind::Action));
            }
            if app.launchable {
                items.push(MenuItem::new(&format!("window-menu.new:{}", app.id), "New Window", MenuKind::Action));
            }
        }
        if !windows.is_empty() {
            for (i, (client, title)) in windows.iter().enumerate() {
                let mut row = MenuItem::new(&format!("window-menu.show:{client}"), title, MenuKind::Action);
                if app.is_some() {
                    row.label = if windows.len() == 1 { "Show".into() } else { format!("Show {title}") };
                }
                if app.is_none() { row = row.icon(Ico::Monitor); }
                if i == 0 && !items.is_empty() { row = row.divided(); }
                items.push(row);
            }
            let clients = windows.iter().map(|(client, _)| client.to_string()).collect::<Vec<_>>().join(",");
            if mac {
                items.push(MenuItem::new(&format!("window-menu.hide:{clients}"), "Hide", MenuKind::Action));
            }
            let label = if mac { "Quit" } else if windows.len() == 1 { "Close" } else { "Close All Windows" };
            let mut row = MenuItem::new(&format!("window-menu.close:{clients}"), label, MenuKind::Action).divided();
            if app.is_none() { row = row.icon(Ico::Close); }
            items.push(row);
        }
        self.open_at("window-menu", MenuSkin::Menu);
    }

    /// Opens the list of the apps the dock had no room for (`apps.<id>` items).
    pub fn open_dock_rest(&mut self, rest: Vec<MenuItem>) {
        self.dock_rest = rest
            .into_iter()
            .map(|mut item| {
                item.id = format!("dock.{}", item.id.trim_start_matches("apps."));
                item
            })
            .collect();
        self.open_at("dock", MenuSkin::Launcher);
    }

    pub fn open_at(&mut self, path: &str, skin: MenuSkin) {
        self.open = true;
        self.skin = skin;
        self.path = path.to_string();
        self.stack.clear();
        self.filter.clear();
        self.sel = 0;
        self.scroll = 0;
        self.frozen_top = None;
        self.items = self.items_for(path);
        self.rebuild();
    }

    pub fn close(&mut self) {
        self.open = false;
        self.rows.clear();
        self.stack.clear();
        self.filter.clear();
        self.frozen_top = None;
    }

    fn descend(&mut self, id: &str) {
        self.stack.push((self.path.clone(), self.sel));
        self.path = id.to_string();
        self.filter.clear();
        self.sel = 0;
        self.scroll = 0;
        self.items = self.items_for(&self.path);
        self.rebuild();
    }

    /// `goBack`: pop the visited stack, else the parent, else nothing.
    pub fn back(&mut self) -> bool {
        if let Some((path, sel)) = self.stack.pop() {
            self.path = path;
            self.filter.clear();
            self.items = self.items_for(&self.path);
            self.rebuild();
            self.sel = sel.min(self.rows.len().saturating_sub(1));
            return true;
        }
        if self.path.is_empty() {
            return false;
        }
        let parent = match self.path.rfind('.') {
            Some(i) => self.path[..i].to_string(),
            None => String::new(),
        };
        self.path = parent;
        self.filter.clear();
        self.sel = 0;
        self.items = self.items_for(&self.path);
        self.rebuild();
        true
    }

    /// The card header: the filter while typing, else the current title
    /// with the ellipsis prompt.
    pub fn header(&self) -> (String, bool) {
        if !self.filter.is_empty() {
            return (self.filter.clone(), false);
        }
        let title = if self.path.is_empty() {
            "Menu".to_string()
        } else {
            self.items
                .iter()
                .find(|i| i.id == self.path)
                .map(|i| i.label.clone())
                .unwrap_or_else(|| self.path.clone())
        };
        (format!("{}\u{2026}", title), true)
    }

    /// The breadcrumb of an item, " › " joined — the detail line of a
    /// deeper match.
    fn breadcrumb(&self, item: &MenuItem) -> String {
        let mut parts: Vec<String> = Vec::new();
        let mut id = item.parent().to_string();
        while !id.is_empty() {
            if let Some(p) = self.items.iter().find(|i| i.id == id) {
                parts.push(p.label.clone());
            }
            id = match id.rfind('.') {
                Some(i) => id[..i].to_string(),
                None => String::new(),
            };
        }
        parts.reverse();
        parts.join(" \u{203a} ")
    }

    pub fn rebuild(&mut self) {
        let needle = self.filter.trim().to_lowercase();
        let path = self.path.clone();
        let items = &self.items;
        let start = path == "win11";
        let mut rows: Vec<MenuRow> = Vec::new();

        if needle.is_empty() {
            // Browse: direct children, in declared order.
            for item in items.iter().filter(|i| if start { i.kind == MenuKind::App } else { i.parent() == path }) {
                rows.push(self.row_for(item, String::new(), item.divider));
            }
        } else {
            // Start links to the main tree, so search the whole tree from there.
            let scope = if start || path == "start" { "" } else { path.as_str() };
            let prefix = if scope.is_empty() {
                String::new()
            } else {
                format!("{}.", scope)
            };
            let mut scored: Vec<(i64, &str, usize)> = Vec::new();
            for (order, item) in items.iter().enumerate() {
                if item.id.is_empty() || item.id == path || item.disabled {
                    continue;
                }
                if !prefix.is_empty() && !item.id.starts_with(&prefix) && item.parent() != scope {
                    continue;
                }
                let Some(score) = search_score(item, &needle, item.depth(), order) else {
                    continue;
                };
                scored.push((score, &item.id, order));
            }
            scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(b.1)));
            let mut seen_deep = false;
            for (_, _, order) in scored {
                let item = &items[order];
                let deep = !start && item.parent() != path;
                let divider = deep && !seen_deep && !rows.is_empty();
                if deep {
                    seen_deep = true;
                }
                let detail = if deep { self.breadcrumb(item) } else { String::new() };
                rows.push(self.row_for(item, detail, divider));
            }
        }

        self.rows = rows;
        if self.sel >= self.rows.len() {
            self.sel = self.rows.len().saturating_sub(1);
        }
        // The cursor never lands on a disabled row.
        if self
            .rows
            .get(self.sel)
            .map(|r| r.disabled)
            .unwrap_or(false)
        {
            if let Some(next) = self.rows.iter().position(|r| !r.disabled) {
                self.sel = next;
            }
        }
    }

    fn row_for(&self, item: &MenuItem, detail: String, divider: bool) -> MenuRow {
        let label = if item.checked {
            format!("{} \u{2713}", item.label)
        } else {
            item.label.clone()
        };
        let detail = if detail.is_empty() {
            item.description.clone()
        } else {
            detail
        };
        MenuRow {
            label,
            detail,
            icon: item.icon,
            target: item.id.clone(),
            kind: item.kind,
            disabled: item.disabled,
            has_children: item.kind == MenuKind::Menu,
            divider,
        }
    }

    pub fn move_sel(&mut self, by: i64) {
        if self.rows.is_empty() {
            return;
        }
        let len = self.rows.len() as i64;
        let mut next = (self.sel as i64 + by).clamp(0, len - 1);
        // Skip disabled rows in the direction of travel.
        let step = if by >= 0 { 1 } else { -1 };
        while next >= 0 && next < len && self.rows[next as usize].disabled {
            next += step;
        }
        if next < 0 || next >= len {
            return;
        }
        self.sel = next as usize;
    }

    /// What activating the current row means. `None` when the row is a
    /// submenu (already descended) or dead.
    pub fn activate(&mut self) -> Option<String> {
        let row = self.rows.get(self.sel)?.clone();
        if row.disabled {
            return None;
        }
        match row.kind {
            MenuKind::Menu => {
                let target=match row.target.as_str() {
                    "start.programs"|"start.search"|"start.run"=>"apps",
                    "start.settings"=>"style",
                    "apps.startup-disk"=>"system.reboot",
                    other=>other,
                };
                self.descend(target);
                None
            }
            MenuKind::Inert | MenuKind::Link => None,
            MenuKind::Action | MenuKind::App => Some(row.target),
        }
    }
}

/// `MenuModel.js` `matchesQuery` + `searchScore`, lower is better.
///
/// Every whitespace term has to match the label, the leaf id or an alias by
/// substring, or the description by whole word. The tiers are then: label
/// equal to the query, an app whose label contains the query as a whole
/// word, label prefix, label substring, the searchable-name text, a
/// description whole word, else 80 — with a −2 nudge for menus and links
/// and −5 for apps, and `tier * 1000 + depth * 25 + order` as the sort key.
pub fn search_score(item: &MenuItem, needle: &str, depth: usize, order: usize) -> Option<i64> {
    let label = item.label.to_lowercase();
    let leaf = item.leaf();
    let aliases = item
        .aliases
        .iter()
        .map(|a| a.replace(['.', '_', '-'], " "))
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let name_text = format!("{} {} {}", label, leaf, aliases);
    let description = item.description.to_lowercase();
    let whole_word = |hay: &str, term: &str| hay.split_whitespace().any(|w| w == term);

    for term in needle.split_whitespace() {
        if !(name_text.contains(term) || whole_word(&description, term)) {
            return None;
        }
    }

    let mut tier: i64 = 80;
    if label == needle {
        tier = if depth == 0 { 0 } else { 2 };
    } else if item.kind == MenuKind::App && whole_word(&label, needle) {
        tier = 0;
    } else if label.starts_with(needle) {
        tier = 10;
    } else if label.contains(needle) {
        tier = 30;
    } else if name_text.contains(needle) {
        tier = 40;
    } else if whole_word(&description, needle) {
        tier = 60;
    }
    if matches!(item.kind, MenuKind::Menu | MenuKind::Link) {
        tier -= 2;
    }
    if item.kind == MenuKind::App {
        tier -= 5;
    }
    Some(tier * 1000 + depth as i64 * 25 + order as i64)
}

// ======================================================================
// The surface
// ======================================================================

/// Geometry, `Menu.qml`.
const CARD_WIDTH: f64 = 300.0;
const HEADER_HEIGHT: f64 = 34.0;
const HEADER_GAP: f64 = 6.0;
const ROW_HEIGHT: f64 = 50.0;
const ROW_HEIGHT_DETAIL: f64 = 58.0;
const ROW_SPACING: f64 = 3.0;
const ROW_PEEK: f64 = 28.0;
const DIVIDER_HEIGHT: f64 = 17.0;
const ICON_COLUMN: f64 = 36.0;
const ICON_MARGIN: f64 = 8.0;
const ICON_GAP: f64 = 6.0;
const LABEL_INSET_NO_ICON: f64 = 18.0;
const CHEVRON_COLUMN: f64 = 14.0;
const CHEVRON_MARGIN: f64 = 8.0;
/// The card never grows past 70% of the screen.
const MAX_HEIGHT_FRACTION: f64 = 0.7;
/// Empty state: gap between the accent glyph and the message.
const EMPTY_BLOCK_GAP: f64 = 8.0;

/// Splits the header row into an icon slot (square, `icon_size` wide, at
/// the left edge) and the text rect that follows it — so the search glyph
/// is always exactly `icon_size` px, inline with the filter/title text,
/// never the oversized, header-filling glyph this used to draw. Both rects
/// stay inside `header_rect` (never past the card).
fn header_icon_and_text_rects(header_rect: Rect, icon_size: f64) -> (Rect, Rect) {
    let icon_slot = rect(header_rect.pos.x, header_rect.pos.y, icon_size, header_rect.size.y);
    let text_rect = rect(
        header_rect.pos.x + icon_size + ICON_GAP,
        header_rect.pos.y,
        (header_rect.size.x - icon_size - ICON_GAP).max(0.0),
        header_rect.size.y,
    );
    (icon_slot, text_rect)
}

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    // Both Start and Quick Settings sample the desk's blurred window stack.
    mod.widgets.Win11Flyout = GlassPanel {
        draw_bg +: {
            corner_radius: 4.0
            blur_level: 4.5
            edge_blur_level: 4.5
            lensing_strength: 0.0
            diffraction_strength: 0.0
            tint_alpha: 0.85
            surface_alpha: 1.0
            rim_alpha: 0.0
            inner_shadow_alpha: 0.0
            border_width: 1.0
            shadow_radius: 32.0
            shadow_sigma: 11.0
            shadow_offset: vec2(0.0, 7.0)
            shadow_color: #0005
        }
    }

    mod.widgets.ShellMenuBase = #(ShellMenu::register_widget(vm))
    mod.widgets.ShellMenu = set_type_default() do mod.widgets.ShellMenuBase {
        width: Fill
        height: Fill
        draw_bg +: {}
        flyout: mod.widgets.Win11Flyout{}
        gear +: {}
        dock_highlight +: {
            pixel: fn() {
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                sdf.box(0.0, 0.0, self.rect_size.x, self.rect_size.y, 3.0)
                sdf.fill(self.color)
                return sdf.result
            }
        }
        dock_glass: GlassPanel {
            draw_bg +: {
                blur_level: 4.5
                edge_blur_level: 4.5
                lensing_strength: 0.0
                diffraction_strength: 0.0
                tint_alpha: 0.78
                surface_alpha: 0.96
                rim_alpha: 0.15
                inner_shadow_alpha: 0.025
                border_alpha: 0.18
                border_width: 1.0
                shadow_radius: 16.0
                shadow_sigma: 6.0
                shadow_offset: vec2(0.0, 4.0)
                shadow_color: #0004
            }
        }
        d +: {}
        desktop_d +: {text.text_style: theme.font_regular text_bold.text_style: theme.font_bold}
    }
}

/// Where the scrim is drawn. One that shows nothing (a menu under the bar or at the dock) covers
/// no pixels: blending it is a whole screen of GPU work. It is still drawn, for the area a redraw
/// of the menu goes by.
fn scrim_rect(skin: &MenuTokens, screen: Rect) -> Rect {
    if skin.scrim_color().w > 0.0 { screen } else { Rect { pos: screen.pos, size: dvec2(0.0, 0.0) } }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub enum ShellMenuAction {
    /// A row was activated: its dotted id.
    Activate(String),
    /// Escape, or a click outside the card.
    Cancel,
    #[default]
    None,
}

/// `Ui/PointerMoveGate.qml`: hover only re-selects after real pointer
/// motion, so a list moving under a still pointer never steals the cursor.
#[derive(Clone, Copy, Debug, Default)]
pub struct PointerGate {
    last: Vec2d,
    armed: bool,
}

impl PointerGate {
    pub fn reset(&mut self) {
        self.armed = false;
    }
    /// True when this move is real pointer motion (≥ 1px).
    pub fn moved(&mut self, p: Vec2d) -> bool {
        let moved = !self.armed || (p.x - self.last.x).abs() >= 1.0 || (p.y - self.last.y).abs() >= 1.0;
        // Accumulate subpixel motion instead of resetting the reference on
        // every 120 Hz event. Slow pointer movement must still change rows.
        if moved { self.last = p; self.armed = true; }
        moved
    }
}

/// Whole rows a wheel event moves the list (positive = down). A notch moves at
/// least one row; smooth travel (touchpad) adds up in `rest` until it covers one.
pub(crate) fn wheel_rows(rest: &mut f64, dy: f64, pitch: f64, notched: bool) -> isize {
    if notched {
        *rest = 0.0;
        return (dy.abs() / pitch).round().max(1.0) as isize * dy.signum() as isize;
    }
    *rest += dy;
    let rows = (*rest / pitch).trunc();
    *rest -= rows * pitch;
    rows as isize
}

/// What the menu card's placement depends on, besides the screen.
pub(crate) struct MenuCardSpec<'a> {
    /// A top-bar selector's module rect (the compact dropdown).
    pub anchor: Option<Rect>,
    pub style: DesktopStyle,
    pub filter_empty: bool,
    pub row_height: f64,
    /// One entry per row: whether a divider follows it.
    pub dividers: &'a [bool],
    pub empty_block_h: f64,
    pub panel_padding: f64,
    pub gaps_out: f64,
    pub frozen_top: Option<f64>,
}

/// Total height of the first `n` rows (`row_height` each, spacing between,
/// plus their dividers).
pub(crate) fn rows_height_of(row_height: f64, dividers: &[bool], n: usize) -> f64 {
    let d = dividers.iter().take(n).filter(|d| **d).count() as f64;
    if n == 0 {
        0.0
    } else {
        n as f64 * row_height + (n as f64 - 1.0) * ROW_SPACING + d * DIVIDER_HEIGHT
    }
}

/// The menu card rect inside `screen` (the overlay, or the active screen's
/// rect on a multi-screen desktop), and how many rows fit in it.
pub(crate) fn menu_card_layout(spec: &MenuCardSpec, screen: Rect) -> (Rect, usize) {
    if let Some(anchor) = spec.anchor {
        if spec.style == DesktopStyle::Windows && anchor.pos.y > screen.pos.y + screen.size.y * 0.5 {
            return dock_card_layout(screen, anchor, spec.row_height, spec.dividers);
        }
        let width = 248.0f64.min((screen.size.x - 12.0).max(1.0));
        let top = (anchor.pos.y + anchor.size.y + 4.0).max(screen.pos.y + 4.0);
        let available = (screen.pos.y + screen.size.y - top - 6.0).max(1.0);
        let visible = (((available - 12.0) / (spec.row_height + ROW_SPACING)).floor() as usize)
            .max(1).min(spec.dividers.len().max(1));
        let height = (12.0 + rows_height_of(spec.row_height, spec.dividers, visible)).min(available);
        let left = anchor.pos.x.clamp(screen.pos.x + 6.0, (screen.pos.x + screen.size.x - width - 6.0).max(screen.pos.x + 6.0));
        return (rect(left, top, width, height), visible);
    }
    let classic=spec.style==DesktopStyle::Windows2000;
    let pad = if classic {3.0}else{spec.panel_padding};
    let header_h=if classic && spec.filter_empty {0.0}else{HEADER_HEIGHT+HEADER_GAP};
    let gaps_out = spec.gaps_out;
    let chrome = pad * 2.0 + header_h;
    let max_h = (screen.size.y * MAX_HEIGHT_FRACTION).min(screen.size.y - gaps_out * 2.0);
    let avail = (max_h - chrome).max(spec.row_height);
    let rh = spec.row_height;
    let full = (((avail + ROW_SPACING) / (rh + ROW_SPACING)).floor() as usize).max(1);
    let visible = full.min(spec.dividers.len().max(1));
    let clipped = spec.dividers.len() > visible;
    let list_h = if spec.dividers.is_empty() {
        // The rows area collapses to exactly the empty-state block —
        // never the zero it fell out to before, never a full page.
        spec.empty_block_h
    } else if clipped {
        rows_height_of(spec.row_height, spec.dividers, visible) + ROW_PEEK
    } else {
        rows_height_of(spec.row_height, spec.dividers, spec.dividers.len())
    };
    let height = (chrome + list_h).min(max_h);
    let x = (screen.pos.x + (screen.size.x - CARD_WIDTH) * 0.5).floor();
    let y = match spec.frozen_top {
        Some(top) => top,
        None => (screen.pos.y + (screen.size.y - height) * 0.5)
            .max(screen.pos.y + gaps_out)
            .floor(),
    };
    // Bottom-docked styles sit above their shelf; once a filter is typed the
    // card keeps that top instead of dropping as the list shrinks.
    let docked = |bottom: f64| spec.frozen_top.unwrap_or(screen.pos.y + screen.size.y - height - bottom);
    let (x,y)=match spec.style {
        crate::desktop::DesktopStyle::Windows2000=>(screen.pos.x+3.0,docked(34.0)),
        crate::desktop::DesktopStyle::Windows=>(x,docked(spec.style.shelf_height()+12.0)),
        crate::desktop::DesktopStyle::Macos=>(x,docked(98.0)),
        _=>(x,y),
    };
    (rect(x.max(screen.pos.x),y.max(screen.pos.y+4.0),(if classic {244.0}else{CARD_WIDTH}).min(screen.size.x),height),visible)
}

fn dock_card_layout(screen: Rect, anchor: Rect, row_height: f64, dividers: &[bool]) -> (Rect, usize) {
    let width = 218.0f64.min((screen.size.x - 12.0).max(1.0));
    let left = screen.pos.x + 6.0;
    let x = (anchor.pos.x + (anchor.size.x - width) * 0.5).round()
        .clamp(left, (screen.pos.x + screen.size.x - width - 6.0).max(left));
    let bottom = anchor.pos.y - 8.0;
    let available = (bottom - screen.pos.y - 6.0).max(1.0);
    let height = (12.0 + rows_height_of(row_height, dividers, dividers.len())).min(available);
    let lines = dividers.iter().filter(|d| **d).count() as f64;
    let visible = ((height - 12.0 - lines * DIVIDER_HEIGHT + ROW_SPACING) / (row_height + ROW_SPACING)).floor() as usize;
    (rect(x, bottom - height, width, height), visible.max(1))
}

#[derive(Script, ScriptHook, Widget)]
pub struct ShellMenu {
    #[rust] app_icons: AppIconDraw,
    #[rust] pub desktop_style: DesktopStyle,
    #[rust] pub dark: bool,
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[layout]
    layout: Layout,
    #[redraw]
    #[live]
    draw_bg: DrawShellFill,
    #[live]
    dock_glass: WidgetRef,
    #[live]
    flyout: WidgetRef,
    #[live]
    gear: DrawSvg,
    #[live]
    dock_highlight: DrawColor,
    #[live]
    dock_overlay: DrawList2d,
    #[rust]
    dock_selection: bool,
    #[live]
    d: ShellDraw,
    #[live]
    desktop_d: ShellDraw,
    #[live]
    tokens: ShellTokens,
    #[rust]
    pub model: MenuModel,
    #[rust]
    area: Area,
    #[rust]
    screen: Rect,
    #[rust]
    card: Rect,
    /// A top-bar selector uses the menu rows as a compact anchored dropdown.
    #[rust]
    pub anchor: Option<Rect>,
    /// Where the surface draws instead of the whole overlay: the screen it
    /// was opened on, on a multi-screen desktop (set by the WM before each
    /// draw). `None` draws across the overlay, as on one screen.
    #[rust]
    pub target: Option<Rect>,
    #[rust]
    touch_press: Option<(u64, Vec2d, Vec2d)>,
    /// Smooth wheel travel (px) not yet worth a whole row.
    #[rust]
    wheel_rest: f64,
    #[rust]
    row_rects: Vec<Rect>,
    #[rust]
    gate: PointerGate,
    #[rust]
    classic: ClassicMenus,
    #[rust]
    start: win11::Start,
    /// Fixture mode: the gallery draws the surface without owning input.
    #[rust]
    pub inert: bool,
}

impl ShellMenu {
    pub(crate) fn open_window_menu(&mut self, cx: &mut Cx, windows: &[(ClientId, String)], app: Option<DockMenu<'_>>, anchor: Rect) {
        self.touch_press = None;
        self.model.open_window_menu(windows, app);
        self.dock_selection = false;
        self.anchor = Some(anchor);
        self.row_rects.clear();
        if self.dock_menu() {
            gauss_view::arm_gauss_capture(cx);
        } else {
            let height = 12.0 + self.rows_height(self.model.rows.len());
            self.anchor = Some(rect(anchor.pos.x, anchor.pos.y - height - 8.0, 0.0, 0.0));
        }
        self.classic = ClassicMenus::default();
        self.gate.reset();
        self.redraw(cx);
    }

    fn dock_menu(&self) -> bool {
        self.model.path == "window-menu" && matches!(self.desktop_style, DesktopStyle::Macos | DesktopStyle::Windows)
    }

    fn skin(&self) -> MenuTokens {
        let mut skin=match self.model.skin { MenuSkin::Menu=>self.tokens.menu, MenuSkin::Launcher=>self.tokens.launcher };
        if self.anchor.is_some() && !self.dock_menu() { skin.scrim_alpha = 0.0; return skin; }
        if self.desktop_style.floating() {
            skin.surface.background=super::rgb(245,245,249);
            skin.surface.background_alpha=1.0;
            skin.surface.text=super::rgb(24,24,28);
            skin.surface.border=super::rgb(160,160,165);skin.surface.border_end=skin.surface.border;
            skin.surface.border_width=1.0;
            skin.selected_background=super::rgb(213,228,249);
            skin.selected_background_alpha=1.0;
            skin.selected_text=skin.surface.text;
            skin.scrim_alpha=0.0;
            if self.desktop_style.supports_dark() && self.dark {
                skin.surface.background=super::rgb(40,40,43);
                skin.surface.text=super::rgb(242,242,245);
                skin.surface.border=super::rgb(82,82,88);skin.surface.border_end=skin.surface.border;
                skin.selected_background=super::rgb(36,77,117);
                skin.selected_text=super::rgb(255,255,255);
            }
        }
        if self.dock_menu() {
            skin.selected_background = if self.dark { super::rgb(10,132,255) } else { super::rgb(0,112,235) };
            skin.selected_text = super::rgb(255,255,255);
        }
        skin
    }

    pub fn open_dock_rest(&mut self, cx: &mut Cx, rest: Vec<MenuItem>) {
        self.anchor = None;
        self.touch_press = None;
        self.model.open_dock_rest(rest);
        self.classic = ClassicMenus::default();
        self.gate.reset();
        self.redraw(cx);
    }

    pub fn open_at(&mut self, cx: &mut Cx, path: &str, skin: MenuSkin) {
        self.anchor = None;
        self.touch_press = None;
        #[cfg(makepad_os)]
        { self.model.startup_disk = path != MENU_BAR && restart_to_startup_disk(false) == 0; }
        let path = if self.desktop_style == DesktopStyle::Windows && path == "apps" && skin == MenuSkin::Launcher {
            self.start.open();
            "win11"
        } else { path };
        self.model.open_at(path, skin);
        self.classic = ClassicMenus::default();
        self.gate.reset();
        self.redraw(cx);
    }

    pub fn close(&mut self, cx: &mut Cx) {
        self.model.close();
        self.classic = ClassicMenus::default();
        self.redraw(cx);
    }

    fn row_height(&self) -> f64 {
        if self.dock_menu() { return if self.desktop_style == DesktopStyle::Macos { 24.0 } else { 30.0 }; }
        if self.anchor.is_some() { return if self.desktop_style.mobile() {44.0} else {30.0}; }
        if self.desktop_style == DesktopStyle::Windows2000 { return classic::ROW; }
        if self.model.rows.iter().any(|r| !r.detail.is_empty()) {
            ROW_HEIGHT_DETAIL
        } else {
            ROW_HEIGHT
        }
    }

    /// The empty state's own height (accent glyph + gap + message line) —
    /// what the "rows area" collapses to when nothing matches.
    fn empty_block_height(&self) -> f64 {
        let tok = &self.tokens;
        tok.font.display_large + EMPTY_BLOCK_GAP + tok.font.title * 1.6
    }

    /// Total height of `n` rows including their spacing and any dividers.
    fn rows_height(&self, n: usize) -> f64 {
        let dividers: Vec<bool> = self.model.rows.iter().take(n).map(|r| r.divider).collect();
        rows_height_of(self.row_height(), &dividers, n)
    }

    /// The card rect for a screen, and how many rows fit in it.
    fn layout_card(&self, screen: Rect) -> (Rect, usize) {
        if self.win11_start_open() { return (self.card, self.start_visible(screen)); }
        let dividers: Vec<bool> = self.model.rows.iter().map(|r| r.divider).collect();
        if self.dock_menu() {
            if let Some(anchor) = self.anchor {
                return dock_card_layout(screen, anchor, self.row_height(), &dividers);
            }
        }
        let spec = MenuCardSpec {
            anchor: self.anchor,
            style: self.desktop_style,
            filter_empty: self.model.filter.is_empty(),
            row_height: self.row_height(),
            dividers: &dividers,
            empty_block_h: self.empty_block_height(),
            panel_padding: self.tokens.spacing.panel_padding,
            gaps_out: self.tokens.spacing.gaps_out,
            frozen_top: self.model.frozen_top,
        };
        menu_card_layout(&spec, screen)
    }

    /// Draw the whole surface into `screen` (scrim included).
    pub fn draw_surface(&mut self,cx:&mut Cx2d,screen:Rect) {
        self.draw_surface_in(cx, screen, None);
    }

    fn draw_surface_in(&mut self, cx: &mut Cx2d, screen: Rect, state: Option<&crate::desk::WmState>) {
        if self.win11_start_open() {
            self.draw_win11_start(cx, screen, state);
            return;
        }
        let dock = self.model.open && self.dock_menu();
        let desktop = self.desktop_style.floating() && (self.anchor.is_none() || dock);
        if dock { self.dock_overlay.begin_popup_overlay(cx); }
        if desktop {std::mem::swap(&mut self.d,&mut self.desktop_d);}
        self.draw_surface_inner(cx,screen);
        if desktop {std::mem::swap(&mut self.d,&mut self.desktop_d);}
        if dock { self.dock_overlay.end(cx); }
    }
    fn draw_surface_inner(&mut self, cx: &mut Cx2d, screen: Rect) {
        self.screen = screen;
        if !self.model.open {
            self.card = Rect::default();
            self.row_rects.clear();
            return;
        }
        if self.desktop_style == DesktopStyle::Windows2000 && self.anchor.is_none() {
            self.draw_classic_menus(cx, screen);
            return;
        }
        let tok = self.tokens;
        let skin = self.skin();
        let classic=self.desktop_style==DesktopStyle::Windows2000;
        let pad = if self.anchor.is_some() {6.0} else {tok.spacing.panel_padding};
        let header_h=if self.anchor.is_some() {0.0}else{HEADER_HEIGHT+HEADER_GAP};
        self.screen = screen;

        // Full-screen scrim, then the card.
        self.draw_bg.color = skin.scrim_color();
        self.draw_bg.draw_abs(cx, scrim_rect(&skin, screen));

        let (card, visible) = self.layout_card(screen);
        self.card = card;
        let dock = self.dock_menu();
        if dock {
            let snapshot = gauss_view::request_window_gauss(cx);
            if let Some(mut glass) = self.dock_glass.borrow_mut::<gauss_view::GaussRoundedView>() {
                let vars = &mut glass.draw_bg.draw_vars;
                let radius = if self.desktop_style == DesktopStyle::Macos { 5.0 } else { 4.0 };
                let tint = skin.surface.background;
                let edge = if self.dark { 1.0 } else { 0.0 };
                vars.set_dyn_instance(cx, id!(corner_radius), &[radius]);
                vars.set_dyn_instance(cx, id!(border_color), &[edge, edge, edge, 1.0]);
                vars.set_dyn_instance(cx, id!(tint_color), &[tint.x, tint.y, tint.z, 1.0]);
                vars.set_dyn_instance(cx, id!(fallback_color), &[tint.x, tint.y, tint.z, 1.0]);
                glass.draw_surface_with_backdrop(cx, card, snapshot, 1.0);
            }
        } else {
            self.d.card(cx, card, &skin.surface);
        }
        if classic {
            self.d.solid(cx,rect(card.pos.x,card.pos.y,card.size.x,1.0),super::rgb(255,255,255));
            self.d.solid(cx,rect(card.pos.x,card.pos.y,1.0,card.size.y),super::rgb(255,255,255));
            self.d.solid(cx,rect(card.pos.x,card.pos.y+card.size.y-1.0,card.size.x,1.0),super::rgb(64,64,64));
            self.d.solid(cx,rect(card.pos.x+card.size.x-1.0,card.pos.y,1.0,card.size.y),super::rgb(64,64,64));
        }

        if header_h>0.0 {
        // Header: the filter, or the title with its ellipsis prompt at α .58.
        let (header, placeholder) = self.model.header();
        let header_rect = rect(
            card.pos.x + pad,
            card.pos.y + pad,
            card.size.x - pad * 2.0,
            HEADER_HEIGHT,
        );
        let header_color = if placeholder {
            fade(skin.surface.text, 0.58)
        } else {
            skin.surface.text
        };
        // An inline search glyph, `iconLarge` (18px) like every row icon —
        // never the whole header row — sitting left of the filter/title
        // text and vertically centered in the 34px header.
        let (header_icon_slot, header_text_rect) =
            header_icon_and_text_rects(header_rect, tok.font.icon_large);
        self.d.icon_centered(
            cx,
            Ico::Search,
            header_icon_slot,
            tok.font.icon_large,
            header_color,
        );
        self.d.label_elided(
            cx,
            header_text_rect,
            false,
            tok.font.heading,
            header_color,
            super::ui::HAlign::Left,
            &header,
        );

        }
        let list = rect(
            card.pos.x + pad,
            card.pos.y + pad + header_h,
            card.size.x - pad * 2.0,
            (card.size.y - pad * 2.0 - header_h).max(0.0),
        );

        self.row_rects.clear();
        if self.model.rows.is_empty() {
            // Empty state: the accent glyph over the message, centered as
            // one block inside the rows area — clipped to `list` so it can
            // never draw past the card even if the block is taller than
            // the space `layout_card` gave it.
            cx.push_clip_rect(list);
            let block_h = self.empty_block_height();
            let top = list.pos.y + ((list.size.y - block_h) * 0.5).max(0.0);
            let icon = rect(list.pos.x, top, list.size.x, tok.font.display_large);
            self.d.icon_centered(
                cx,
                Ico::Search,
                icon,
                tok.font.display_large,
                skin.selected_text,
            );
            let msg = rect(
                list.pos.x,
                icon.pos.y + icon.size.y + EMPTY_BLOCK_GAP,
                list.size.x,
                tok.font.title * 1.6,
            );
            let text = format!("No matches for \"{}\"", self.model.filter);
            self.d.label_elided(
                cx,
                msg,
                false,
                tok.font.title,
                fade(skin.surface.text, 0.7),
                super::ui::HAlign::Center,
                &text,
            );
            cx.pop_clip_rect();
            return;
        }

        // Keep the cursor row inside the visible window.
        let first = self.model.scroll.min(self.model.rows.len().saturating_sub(1));
        let rh = self.row_height();

        cx.push_clip_rect(list);
        let mut y = list.pos.y;
        for (i, row) in self.model.rows.iter().enumerate().skip(first) {
            if y > list.pos.y + list.size.y {
                break;
            }
            if row.divider {
                let line = rect(
                    list.pos.x,
                    (y + DIVIDER_HEIGHT * 0.5).floor(),
                    list.size.x,
                    1.0,
                );
                self.d
                    .solid(cx, line, alpha(skin.surface.text, 0.2));
                y += DIVIDER_HEIGHT;
            }
            let row_rect = rect(list.pos.x, y, list.size.x, rh);
            if dock && y + rh > list.pos.y + list.size.y { break; }
            self.row_rects.push(row_rect);
            let selected = i == self.model.sel && (!dock || self.dock_selection);
            let dim = if row.disabled { 0.4 } else { 1.0 };
            if selected {
                if dock {
                    self.dock_highlight.color = skin.selected_bg();
                    self.dock_highlight.draw_abs(cx, row_rect);
                } else {
                    self.d.solid(cx, row_rect, skin.selected_bg());
                }
            }
            let text_color = fade(
                if selected {
                    skin.selected_text
                } else {
                    skin.surface.text
                },
                dim,
            );
            // Menu.qml pulls an icon-less label left to LABEL_INSET_NO_ICON;
            // the user wants one label column, so an icon-less row keeps an
            // EMPTY icon slot and every label starts at the same x.
            let label_x = if dock { 10.0 } else { ICON_MARGIN + ICON_COLUMN + ICON_GAP };
            if let Some(name) = row.target.strip_prefix("apps.").or_else(|| row.target.strip_prefix("dock.")) {
                let size = if self.desktop_style == DesktopStyle::Windows2000 {16.0}else{24.0};
                let icon_rect=rect(row_rect.pos.x+ICON_MARGIN+(ICON_COLUMN-size)*0.5,y+(rh-size)*0.5,size,size);
                if !crate::wayland_view::draw_foreign_icon(cx,name,icon_rect,dim as f32) {self.app_icons.draw(cx,name,self.desktop_style,icon_rect,dim as f32,text_color);}
            } else if let Some(ico) = row.icon {
                self.d.icon_centered(cx,ico,rect(row_rect.pos.x+ICON_MARGIN,y,ICON_COLUMN,rh),tok.font.icon_large,text_color);
            }
            let label_w = row_rect.size.x - label_x - CHEVRON_COLUMN - CHEVRON_MARGIN;
            if row.detail.is_empty() {
                self.d.label_elided(
                    cx,
                    rect(row_rect.pos.x + label_x, y, label_w, rh),
                    false,
                    if dock { 13.0 } else { tok.font.heading },
                    text_color,
                    super::ui::HAlign::Left,
                    &row.label,
                );
            } else {
                let half = rh * 0.5;
                self.d.label_elided(
                    cx,
                    rect(row_rect.pos.x + label_x, y + 4.0, label_w, half),
                    false,
                    tok.font.heading,
                    text_color,
                    super::ui::HAlign::Left,
                    &row.label,
                );
                self.d.label_elided(
                    cx,
                    rect(row_rect.pos.x + label_x, y + half, label_w, half - 4.0),
                    false,
                    tok.font.body_small,
                    fade(text_color, 0.52),
                    super::ui::HAlign::Left,
                    &row.detail,
                );
            }
            if row.has_children {
                self.d.icon_centered(
                    cx,
                    Ico::ChevronRight,
                    rect(
                        row_rect.pos.x + row_rect.size.x - CHEVRON_MARGIN - CHEVRON_COLUMN,
                        y,
                        CHEVRON_COLUMN,
                        rh,
                    ),
                    tok.font.heading * 0.8,
                    fade(text_color, 0.36),
                );
            }
            y += rh + ROW_SPACING;
        }
        cx.pop_clip_rect();

        let _ = visible;
    }

    /// Scroll so the cursor row is on screen (the list is the only thing
    /// that scrolls; the card top is frozen).
    fn follow_cursor(&mut self, screen: Rect) {
        let (card, visible) = self.layout_card(screen);
        let _ = card;
        if self.model.sel < self.model.scroll {
            self.model.scroll = self.model.sel;
        } else if self.model.sel >= self.model.scroll + visible {
            self.model.scroll = self.model.sel + 1 - visible;
        }
    }

    /// As `handle_key`, against the rect the surface was last drawn into —
    /// what the WM calls, since it does not track the overlay's geometry.
    pub fn key(&mut self, cx: &mut Cx, e: &KeyEvent) -> bool {
        let screen = self.screen;
        self.handle_key(cx, e, screen)
    }

    /// As `handle_pointer`, against the last-drawn screen — the WM's own
    /// modal intercept calls this directly (see `App::handle_event`'s
    /// pointer-event block) instead of letting the point reach this widget
    /// through the ordinary tree dispatch, so the click a row consumes can
    /// never ALSO fall through to whatever the scrim is dimming. `key()`
    /// is this same shape for the keyboard, which the menu already grabs
    /// exclusively while open.
    pub fn pointer(&mut self, cx: &mut Cx, event: &Event) -> bool {
        let screen = self.screen;
        self.handle_pointer(cx, event, screen)
    }

    pub fn is_open(&self) -> bool {
        self.model.open
    }

    /// The menu's key table, in order (`Menu.qml` `Keys.onPressed`).
    /// Returns true when the key was consumed.
    pub fn handle_key(&mut self, cx: &mut Cx, e: &KeyEvent, screen: Rect) -> bool {
        if !self.model.open {
            return false;
        }
        if self.desktop_style == DesktopStyle::Windows2000 && self.anchor.is_none() {
            return self.classic_key(cx, e);
        }
        if self.win11_start_open() && self.start_navigation(cx, e, screen) { return true; }
        if self.dock_menu() {
            if !self.dock_selection && e.key_code == KeyCode::ArrowDown {
                self.dock_selection = true;
                self.model.sel = self.model.scroll;
                self.redraw(cx);
                return true;
            }
            self.dock_selection = true;
            match e.key_code {
                KeyCode::ArrowLeft | KeyCode::Backspace => {
                    self.model.close();
                    cx.widget_action(self.uid, ShellMenuAction::Cancel);
                    self.redraw(cx);
                    return true;
                }
                KeyCode::ArrowDown | KeyCode::ArrowUp | KeyCode::PageUp | KeyCode::PageDown
                | KeyCode::ReturnKey | KeyCode::NumpadEnter | KeyCode::Escape => {}
                _ => return true,
            }
        }
        let has_filter = !self.model.filter.is_empty();
        match e.key_code {
            KeyCode::Escape => {
                if has_filter {
                    self.model.filter.clear();
                    self.model.sel = 0;
                    self.model.rebuild();
                } else {
                    self.model.close();
                    cx.widget_action(self.uid, ShellMenuAction::Cancel);
                }
            }
            KeyCode::Backspace => {
                if has_filter {
                    if e.modifiers.control {
                        // Ctrl+Backspace deletes a word, Ctrl+U the lot.
                        let trimmed = self.model.filter.trim_end();
                        let cut = trimmed.rfind(' ').map(|i| i + 1).unwrap_or(0);
                        self.model.filter.truncate(cut);
                    } else {
                        self.model.filter.pop();
                    }
                    self.model.sel = 0;
                    self.model.rebuild();
                } else if !self.model.back() {
                    self.model.close();
                    cx.widget_action(self.uid, ShellMenuAction::Cancel);
                }
            }
            KeyCode::KeyU if e.modifiers.control => {
                self.model.filter.clear();
                self.model.sel = 0;
                self.model.rebuild();
            }
            KeyCode::ArrowLeft => {
                if !has_filter && !self.model.back() {
                    self.model.close();
                    cx.widget_action(self.uid, ShellMenuAction::Cancel);
                }
            }
            KeyCode::ArrowDown => self.model.move_sel(1),
            KeyCode::ArrowUp => self.model.move_sel(-1),
            KeyCode::PageDown => self.model.move_sel(6),
            KeyCode::PageUp => self.model.move_sel(-6),
            KeyCode::ReturnKey | KeyCode::NumpadEnter | KeyCode::ArrowRight => {
                self.activate_selected(cx);
            }
            other => {
                if e.modifiers.control || e.modifiers.logo || e.modifiers.alt {
                    return false;
                }
                let Some(ch) = other.to_char(e.modifiers.shift) else {
                    return false;
                };
                if (ch as u32) < 32 || ch as u32 == 127 {
                    return false;
                }
                // The first keystroke freezes the card top.
                if self.model.frozen_top.is_none() {
                    self.model.frozen_top = Some(self.layout_card(screen).0.pos.y);
                }
                if self.win11_start_open() { self.start.pending_key = Some(e.key_code); }
                self.model.filter.push(ch);
                self.model.sel = 0;
                self.model.scroll = 0;
                self.model.rebuild();
            }
        }
        self.gate.reset();
        self.follow_cursor(screen);
        self.redraw(cx);
        true
    }

    fn activate_selected(&mut self, cx: &mut Cx) {
        // A descent freezes the card top too.
        if self.model.frozen_top.is_none() {
            self.model.frozen_top = Some(self.card.pos.y);
        }
        if let Some(target) = self.model.activate() {
            self.model.close();
            cx.widget_action(self.uid, ShellMenuAction::Activate(target));
        } else {
            // Descended into a submenu, or nothing to activate: said, so a
            // driver that typed a name and pressed Return can tell which.
            log!(
                "wm: shell menu Return activated nothing (filter {:?}, {} rows, selected {})",
                self.model.filter, self.model.rows.len(), self.model.sel
            );
        }
        self.gate.reset();
        self.redraw(cx);
    }

    /// Mouse, exactly like the original: hover moves the cursor through the
    /// gate, a click on an enabled row activates, a click outside cancels,
    /// and the wheel scrolls.
    pub fn handle_pointer(&mut self, cx: &mut Cx, event: &Event, screen: Rect) -> bool {
        if !self.model.open {
            return false;
        }
        if self.desktop_style == DesktopStyle::Windows2000 && self.anchor.is_none() {
            return self.classic_pointer(cx, event);
        }
        let start_open = self.win11_start_open();
        match event {
            // The OS took the menu's touch away: the press ends here — no row
            // activates, the menu stays as it is — and the next touch starts
            // fresh.
            Event::FingerCancel(e) => {
                let owned = self.touch_press.is_some_and(|(uid, _, _)| e.digit_id == live_id_num!(touch, uid).into());
                if owned {
                    self.touch_press = None;
                }
                return owned;
            }
            Event::TouchUpdate(update) => {
                use makepad_platform::event::TouchState;
                for point in &update.touches {
                    match point.state {
                        TouchState::Start if self.touch_press.is_none() => {
                            if !contains(self.card, point.abs) {
                                self.model.close();
                                cx.widget_action(self.uid, ShellMenuAction::Cancel);
                            } else {
                                self.touch_press = Some((point.uid, point.abs, point.abs));
                                if let Some(index) = self.row_at(point.abs) { self.model.sel = index; }
                            }
                        }
                        TouchState::Move => {
                            if let Some((uid, start, last)) = self.touch_press {
                                if uid != point.uid { continue; }
                                let pitch = if start_open { win11::LIST_ROW } else { self.row_height() + ROW_SPACING };
                                let steps = ((last.y - point.abs.y) / pitch).trunc() as isize;
                                if steps != 0 {
                                    if start_open {
                                        self.start_scroll(steps);
                                    } else {
                                        self.model.scroll = self.model.scroll.saturating_add_signed(steps)
                                            .min(self.model.rows.len().saturating_sub(1));
                                    }
                                    self.touch_press = Some((uid, start, point.abs));
                                }
                            }
                        }
                        TouchState::Cancel => {
                            if self.touch_press.is_some_and(|(uid, _, _)| uid == point.uid) {
                                self.touch_press = None;
                            }
                        }
                        TouchState::Stop => {
                            if let Some((uid, start, _)) = self.touch_press {
                                if uid != point.uid { continue; }
                                self.touch_press = None;
                                if (point.abs - start).length() < 12.0 {
                                    if start_open && self.start_click(cx, point.abs) { return true; }
                                    if let Some(index) = self.row_at(point.abs) {
                                        self.model.sel = index;
                                        if !self.model.rows[index].disabled { self.activate_selected(cx); }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                self.redraw(cx);
                true
            }
            Event::MouseMove(e) => {
                if !self.gate.moved(e.abs) {
                    return true;
                }
                let row = self.row_at(e.abs);
                if start_open { self.start_hover(cx, e.abs, row); }
                if self.dock_menu() && self.dock_selection != row.is_some() {
                    self.dock_selection = row.is_some();
                    self.redraw(cx);
                }
                if let Some(i) = row {
                    if !self.model.rows[i].disabled && self.model.sel != i {
                        self.model.sel = i;
                        self.redraw(cx);
                    }
                }
                true
            }
            Event::MouseDown(e) => {
                if !contains(self.card, e.abs) {
                    self.model.close();
                    cx.widget_action(self.uid, ShellMenuAction::Cancel);
                    self.redraw(cx);
                    return true;
                }
                if start_open && self.start_click(cx, e.abs) { return true; }
                if let Some(i) = self.row_at(e.abs) {
                    if !self.model.rows[i].disabled {
                        self.model.sel = i;
                        self.activate_selected(cx);
                    }
                }
                true
            }
            Event::MouseUp(_) => true,
            Event::Scroll(e) => {
                // Only the list under the pointer scrolls — the card
                // swallows its own wheel, nothing else.
                if !contains(self.card, e.abs) {
                    return false;
                }
                if e.scroll.y != 0.0 {
                    if start_open {
                        self.start_scroll(if e.scroll.y > 0.0 { 1 } else { -1 });
                    } else {
                        let pitch = self.row_height() + ROW_SPACING;
                        let notched = e.phase == makepad_widgets::makepad_platform::event::ScrollPhase::None;
                        let rows = wheel_rows(&mut self.wheel_rest, e.scroll.y, pitch, notched);
                        let visible = self.layout_card(screen).1;
                        let max = self.model.rows.len().saturating_sub(visible);
                        self.model.scroll = self.model.scroll.saturating_add_signed(rows).min(max);
                    }
                    self.gate.reset();
                    self.redraw(cx);
                }
                true
            }
            _ => false,
        }
    }

    fn row_at(&self, p: Vec2d) -> Option<usize> {
        let first = self.model.scroll;
        self.row_rects
            .iter()
            .position(|r| contains(*r, p))
            .map(|i| i + first)
            .filter(|i| *i < self.model.rows.len())
    }
}

impl Widget for ShellMenu {
    fn semantics(&self, _cx: &Cx, node: &mut a11y_tree::Node) {
        let launcher = self.model.skin == MenuSkin::Launcher;
        node.role = if launcher { a11y_tree::Role::ListBox } else { a11y_tree::Role::Menu };
        node.name = if launcher { "Applications" } else { "Desktop menu" }.into();
        node.states.set(a11y_tree::States::HIDDEN, !self.model.open || self.inert);
    }
    fn semantics_parts(&self, _cx: &Cx, out: &mut Vec<(u64, Option<u64>, a11y_tree::Node)>) {
        if !self.model.open || self.inert { return; }
        if self.win11_start_open() { self.start_semantics(out); }
        for (i, rect) in self.row_rects.iter().enumerate() {
            let index = self.model.scroll + i;
            let Some(row) = self.model.rows.get(index) else { continue; };
            let mut node = a11y_tree::Node {
                role: if self.model.skin == MenuSkin::Launcher { a11y_tree::Role::Option } else { a11y_tree::Role::MenuItem },
                name: row.label.clone(), description: row.detail.clone(),
                bounds: makepad_platform::a11y::semantic_rect(*rect),
                actions: a11y_tree::Actions::PRESS | a11y_tree::Actions::SELECT,
                pos_in_set: index as u32 + 1, set_size: self.model.rows.len() as u32,
                ..Default::default()
            };
            node.states.set(a11y_tree::States::DISABLED, row.disabled);
            node.states.insert(a11y_tree::States::SELECTABLE);
            node.states.set(a11y_tree::States::SELECTED, self.model.sel == index);
            out.push((LiveId::from_str(&row.target).0, None, node));
        }
    }
    fn handle_action(&mut self, cx: &mut Cx, action: &a11y_tree::ActionRequest, _scope: &mut Scope) -> a11y_tree::ActionResult {
        use a11y_tree::{ActionResult as R, Actions as A};
        if !self.model.open || self.inert { return R::NoSuchNode; }
        if action.action != A::PRESS && action.action != A::SELECT { return R::Unhandled; }
        let Some(key) = cx.a11y.action_part_key(action.node) else { return R::Unhandled; };
        if self.win11_start_open() && action.action == A::PRESS && self.start_press_part(cx, key) { return R::Handled; }
        let Some(index) = self.model.rows.iter().position(|row| LiveId::from_str(&row.target).0 == key) else { return R::NoSuchNode; };
        if self.model.rows[index].disabled { return R::Disabled; }
        self.model.sel = index;
        if action.action == A::PRESS { self.activate_selected(cx); }
        self.redraw(cx);
        R::Handled
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        cx.begin_turtle(walk, self.layout);
        let screen = self.target.unwrap_or_else(|| cx.turtle().rect());
        self.draw_surface_in(cx, screen, scope.data.get::<crate::desk::WmState>());
        cx.end_turtle_with_area(&mut self.area);
        DrawStep::done()
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        // A dated icon (the Calendar) turns its page at local midnight.
        if self.app_icons.rolled_over(event) {
            self.redraw(cx);
        }
        if self.inert || !self.model.open {
            return;
        }
        let screen = self.screen;
        self.handle_pointer(cx, event, screen);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scrim_that_shows_nothing_covers_no_pixels() {
        let screen = rect(0.0, 0.0, 1536.0, 1080.0);
        let mut skin = MenuTokens::default();
        assert!(skin.scrim_color().w > 0.0);
        assert_eq!(scrim_rect(&skin, screen), screen);
        skin.scrim_alpha = 0.0;
        assert_eq!(scrim_rect(&skin, screen).size, dvec2(0.0, 0.0));
    }

    #[test]
    fn a_docked_launcher_keeps_its_top_while_the_filter_shrinks_the_list() {
        let screen = rect(0.0, 0.0, 1920.0, 1200.0);
        static NO_DIVIDERS: [bool; 30] = [false; 30];
        let spec = |rows: usize, frozen_top: Option<f64>| MenuCardSpec {
            anchor: None, style: DesktopStyle::Macos, filter_empty: frozen_top.is_none(), row_height: ROW_HEIGHT_DETAIL,
            dividers: &NO_DIVIDERS[..rows], empty_block_h: 50.0, panel_padding: 14.0, gaps_out: 5.0, frozen_top,
        };
        let (open, visible) = menu_card_layout(&spec(30, None), screen);
        assert!(visible < 30);
        let (typed, _) = menu_card_layout(&spec(1, Some(open.pos.y)), screen);
        assert_eq!(typed.pos.y, open.pos.y);
        assert!(typed.size.y < open.size.y);
    }

    #[test]
    fn the_wheel_moves_whole_rows_and_smooth_travel_adds_up() {
        let mut rest = 0.0;
        // A notch of any size moves at least one row, either way.
        assert_eq!(wheel_rows(&mut rest, 3.0, 60.0, true), 1);
        assert_eq!(wheel_rows(&mut rest, -0.2, 60.0, true), -1);
        assert_eq!(wheel_rows(&mut rest, 130.0, 60.0, true), 2);
        // Smooth travel waits until it covers a row and keeps the remainder.
        assert_eq!(wheel_rows(&mut rest, 25.0, 60.0, false), 0);
        assert_eq!(wheel_rows(&mut rest, 25.0, 60.0, false), 0);
        assert_eq!(wheel_rows(&mut rest, 25.0, 60.0, false), 1);
        assert_eq!(wheel_rows(&mut rest, -80.0, 60.0, false), -1);
    }

    #[test]
    fn dock_commands_update_the_saved_order_and_follow_window_state() {
        let mut dock = crate::dock_layout::DockSettings::default();
        let mut menu = MenuModel::default();
        let id = "wl.editor";
        let windows = [(17, "Document".to_string())];
        for pinned in [false, true] {
            menu.open_window_menu(&windows, Some(DockMenu { id, pinned: Some(pinned), launchable: true }));
            let label = if pinned { "Remove from Dock" } else { "Keep in Dock" };
            assert_eq!(menu.rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
                [label, "New Window", "Show", "Hide", "Quit"]);
            let command = menu.activate().unwrap();
            let (app, change) = dock.menu_change(&command).unwrap();
            dock.apply(app, change);
            assert_eq!(dock.dock_pinned.iter().any(|a| a == id), !pinned);
        }
        menu.open_window_menu(&[], Some(DockMenu { id: "files", pinned: Some(true), launchable: true }));
        assert_eq!(menu.rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(), ["Remove from Dock", "New Window"]);
        menu.open_window_menu(&windows, Some(DockMenu { id, pinned: None, launchable: false }));
        assert_eq!(menu.rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(), ["Show", "Close"]);
    }

    #[test]
    fn dock_menu_centres_above_the_icon_and_stays_on_its_screen() {
        let screen = rect(-1280.0, 40.0, 1280.0, 800.0);
        for x in [-1280.0, -680.0, -56.0] {
            let anchor = rect(x, 750.0, 56.0, 80.0);
            let (card, visible) = dock_card_layout(screen, anchor, 24.0, &[false, false, true, false, true]);
            assert_eq!(visible, 5);
            assert_eq!(card.pos.y + card.size.y, anchor.pos.y - 8.0);
            assert!(card.pos.x >= screen.pos.x && card.pos.x + card.size.x <= 0.0);
            if x == -680.0 { assert_eq!(card.pos.x + card.size.x * 0.5, x + 28.0); }
        }
    }

    #[test]
    fn the_tree_has_the_omarchy_root_in_order() {
        let tree = omarchy_tree(false);
        let roots: Vec<&str> = tree
            .iter()
            .filter(|i| i.parent().is_empty())
            .map(|i| i.id.as_str())
            .collect();
        assert_eq!(
            roots,
            vec![
                "apps", "learn", "trigger", "style", "setup", "install", "remove", "update",
                "about", "system"
            ]
        );
        // The children the jsonc declares are there too.
        assert!(tree.iter().any(|i| i.id == "system.shutdown"));
        assert!(tree.iter().any(|i| i.id == "install.preinstalls"));
        assert!(tree.iter().any(|i| i.id == "learn.keybindings"));
        // What we cannot do is listed and disabled, never hidden.
        assert!(tree.iter().find(|i| i.id == "system.reboot").unwrap().disabled);
        assert!(!tree.iter().find(|i| i.id == "style.theme").unwrap().disabled);
    }

    /// The Settings menu starts with the settings window and lists nothing dead: no headset
    /// or omarchy rows on a desktop that has neither.
    #[test]
    fn settings_lists_the_settings_window_first_and_only_what_works() {
        for bare_metal in [false, true] {
            let tree = omarchy_tree(bare_metal);
            let rows: Vec<_> = tree.iter().filter(|i| i.parent() == "style").collect();
            assert_eq!((rows[0].id.as_str(), rows[0].label.as_str()), ("system.settings", "System Settings…"));
            assert!(rows.iter().all(|i| !i.disabled), "{rows:?}");
            assert_eq!(rows.iter().any(|i| i.id.starts_with("style.vr")), !bare_metal);
            assert_eq!(theme_items(bare_metal).iter().any(|i| i.id.starts_with("style.theme.import")), !bare_metal);
        }
        let mut m = MenuModel::default();
        m.open_at("style", MenuSkin::Menu);
        assert_eq!(m.rows[m.sel].target, "system.settings");
        assert_eq!(m.activate().as_deref(), Some("system.settings"));
        m.open_at("style", MenuSkin::Menu);
        m.filter = "settings".into();
        m.rebuild();
        assert_eq!(m.rows[0].target, "system.settings");
    }

    #[test]
    fn browsing_shows_direct_children_in_order() {
        let mut m = MenuModel::default();
        m.open_at("", MenuSkin::Menu);
        assert_eq!(m.rows.len(), 11);
        assert!(m.rows.iter().any(|r|r.target=="desktop"));
        assert_eq!(m.rows[0].label, "Apps");
        assert_eq!(m.rows[9].label, "System");
        // Submenu rows carry the chevron.
        assert!(m.rows[0].has_children);
    }

    #[test]
    fn the_dock_rest_lists_only_the_apps_the_dock_had_no_room_for() {
        let mut m = MenuModel::default();
        let rest = vec![
            MenuItem::new("apps.clock", "Clock", MenuKind::App),
            MenuItem::new("apps.files", "Files", MenuKind::App),
        ];
        m.open_dock_rest(rest);
        assert!(m.open);
        let rows: Vec<_> = m.rows.iter().map(|r| (r.label.as_str(), r.target.as_str())).collect();
        assert_eq!(rows, vec![("Clock", "dock.clock"), ("Files", "dock.files")]);
        assert_eq!(m.header().0, "More apps\u{2026}");
    }

    #[test]
    fn search_scores_the_way_menumodel_does() {
        let apps = MenuItem::new("apps", "Apps", MenuKind::Menu);
        let style = MenuItem::new("style", "Style", MenuKind::Menu);
        // An exact top-level label match is tier 0, minus the menu nudge.
        let exact = search_score(&apps, "apps", 0, 0).unwrap();
        let prefix = search_score(&style, "st", 0, 3).unwrap();
        assert!(exact < prefix);
        // A non-matching term drops the row entirely.
        assert!(search_score(&apps, "zzz", 0, 0).is_none());
        // Depth and declaration order break ties, in that order.
        let deep = MenuItem::new("style.theme", "Apps", MenuKind::Menu);
        assert!(search_score(&apps, "apps", 0, 0).unwrap() < search_score(&deep, "apps", 1, 0).unwrap());
        // Apps outrank menus at the same tier.
        let app = MenuItem::new("apps.terminal", "Terminal", MenuKind::App);
        let menu = MenuItem::new("terminal", "Terminal", MenuKind::Menu);
        assert!(search_score(&app, "term", 1, 0).unwrap() < search_score(&menu, "term", 1, 0).unwrap());
    }

    #[test]
    fn back_walks_the_visited_stack_then_the_parents() {
        let mut m = MenuModel::default();
        m.open_at("", MenuSkin::Menu);
        m.sel = 3; // Style
        assert_eq!(m.rows[3].label, "Style");
        m.activate();
        assert_eq!(m.path, "style");
        assert!(m.rows.iter().any(|r| r.label == "Theme"));
        assert!(m.back());
        assert_eq!(m.path, "");
        assert_eq!(m.sel, 3);
        // At the root there is nowhere left to go.
        assert!(!m.back());
    }

    #[test]
    fn restart_requires_a_separate_confirmation_and_defaults_to_cancel() {
        let mut menu = MenuModel { startup_disk: true, ..MenuModel::default() };
        for (path, skin) in [("", MenuSkin::Menu), ("system", MenuSkin::Menu), ("apps", MenuSkin::Launcher), ("win11", MenuSkin::Launcher)] {
            menu.open_at(path, skin);
            menu.filter = "restart".into();
            menu.rebuild();
            assert!(!menu.rows.iter().any(|r| r.target == "system.reboot.confirm"));
            menu.sel = menu.rows.iter().position(|r| r.label == "Restart to Startup Disk").unwrap();
            assert_eq!(menu.activate(), None);
            assert_eq!(menu.path, "system.reboot");
            assert_eq!(menu.activate().as_deref(), Some("system.reboot.cancel"));
            menu.move_sel(1);
            assert_eq!(menu.activate().as_deref(), Some("system.reboot.confirm"));
            assert!(menu.back());
            assert_eq!(menu.path, path);
        }
        let mut nested = MenuModel::default();
        nested.open_at("system.reboot", MenuSkin::Menu);
        assert!(nested.rows.is_empty());
    }

    #[test]
    fn checked_rows_get_the_tick_and_disabled_rows_are_skipped() {
        let mut m = MenuModel::default();
        m.open_at("system", MenuSkin::Menu);
        assert!(m.rows.iter().all(|r| r.disabled));
        // Every row disabled: the cursor stays put rather than landing on one.
        let before = m.sel;
        m.move_sel(1);
        assert_eq!(m.sel, before);

        let mut item = MenuItem::new("style.theme.nord", "nord", MenuKind::Action);
        item.checked = true;
        let row = m.row_for(&item, String::new(), false);
        assert_eq!(row.label, "nord \u{2713}");
    }

    #[test]
    fn the_pointer_gate_ignores_a_still_pointer() {
        let mut gate = PointerGate::default();
        assert!(gate.moved(dvec2(10.0, 10.0)));
        // The list moved, not the pointer.
        assert!(!gate.moved(dvec2(10.0, 10.0)));
        assert!(gate.moved(dvec2(10.0, 12.0)));
        assert!(!gate.moved(dvec2(10.0, 12.4)));
        assert!(!gate.moved(dvec2(10.0, 12.8)));
        assert!(gate.moved(dvec2(10.0, 13.2)));
        gate.reset();
        assert!(gate.moved(dvec2(10.0, 12.0)));
    }

    /// The header search glyph is `iconLarge` (18px), inline with the
    /// filter text inside the 34px header row — never the oversized glyph
    /// centered over the whole card this used to draw.
    #[test]
    fn header_icon_is_inline_and_never_bigger_than_the_row() {
        let header_rect = rect(18.0, 18.0, CARD_WIDTH - 36.0, HEADER_HEIGHT);
        let icon_size = 18.0;
        let (icon_slot, text_rect) = header_icon_and_text_rects(header_rect, icon_size);
        // The glyph is exactly icon_size square, not the header's height or
        // the card's width, and it never grows past the header row.
        assert_eq!(icon_slot.size.x, icon_size);
        assert_eq!(icon_slot.size.y, header_rect.size.y);
        assert!(icon_slot.size.x <= HEADER_HEIGHT);
        // The text starts after the icon plus its gap, and both rects stay
        // fully inside the header row — nothing overlaps, nothing spills.
        assert_eq!(text_rect.pos.x, header_rect.pos.x + icon_size + ICON_GAP);
        assert_eq!(icon_slot.pos.x + icon_slot.size.x, header_rect.pos.x + icon_size);
        assert!(text_rect.pos.x + text_rect.size.x <= header_rect.pos.x + header_rect.size.x);
        assert_eq!(icon_slot.pos.y, header_rect.pos.y);
        assert_eq!(text_rect.pos.y, header_rect.pos.y);
    }
}
