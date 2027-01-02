//! Where the desktop's settings live: the reducer that changes them, the
//! atomic write that keeps them, and the one-value state files they grew from.
//!
//! Those state files (`current-theme` and friends) stay the record of the
//! choices they hold: the desk writes them as it applies a choice, and one
//! written after the settings file wins on the next load.

use crate::desktop::Accessibility;
use makepad_wm_api::os_settings::*;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub struct OsSettingsStore {
    /// `None` keeps the settings in memory only.
    file: Option<PathBuf>,
    pub settings: OsSettings,
}

/// The settings file of this build.
pub fn settings_path() -> Option<PathBuf> {
    if cfg!(target_arch = "wasm32") {
        return None;
    }
    if cfg!(makepad_os) {
        return Some(PathBuf::from("/home/.config/makepad/os_settings.json"));
    }
    Some(crate::theme::makepad_home().join("os_settings.json"))
}

/// Applies `command`; true when it changed something.
pub fn apply_command(settings: &mut OsSettings, command: OsSettingsCommand) -> bool {
    fn set<T: PartialEq>(slot: &mut T, value: T) -> bool {
        let changed = *slot != value;
        *slot = value;
        changed
    }
    use OsSettingsCommand as C;
    match command {
        C::SetMenuBar { module, visibility } => {
            let changed = settings.menu_bar.visibility(module) != visibility;
            settings.menu_bar.set_visibility(module, visibility);
            changed
        }
        C::SetBatteryPercentage(on) => set(&mut settings.menu_bar.battery_percentage, on),
        C::SetClock(clock) => set(&mut settings.menu_bar.clock, clock),
        C::SetDesktopSheet(sheet) => set(&mut settings.appearance.desktop_sheet, sheet),
        C::SetThemeMode(mode) => set(&mut settings.appearance.theme_mode, mode),
        C::SetAccent(accent) => set(&mut settings.appearance.accent_color, accent),
        C::SetOmarchyTheme(theme) => set(&mut settings.appearance.omarchy_theme, theme),
        C::SetReduceTransparency(on) => set(&mut settings.appearance.reduce_transparency, on),
        C::SetReduceMotion(on) => set(&mut settings.appearance.reduce_motion, on),
        C::SetDockAutoHide(on) => set(&mut settings.desktop_dock.dock_auto_hide, on),
        C::SetWallpaperSource(source) => set(&mut settings.wallpaper.source, source),
        C::SetNaturalScroll { touchpad: true, on } => set(&mut settings.input.natural_scroll_touchpad, on),
        C::SetNaturalScroll { touchpad: false, on } => set(&mut settings.input.natural_scroll_mouse, on),
        C::SetTapToClick(on) => set(&mut settings.input.tap_to_click, on),
        C::Patch(patch) => {
            let mut changed = false;
            if let Some(v) = patch.appearance { changed |= set(&mut settings.appearance, v); }
            if let Some(v) = patch.wallpaper { changed |= set(&mut settings.wallpaper, v); }
            if let Some(v) = patch.menu_bar { changed |= set(&mut settings.menu_bar, v); }
            if let Some(v) = patch.desktop_dock { changed |= set(&mut settings.desktop_dock, v); }
            if let Some(v) = patch.input { changed |= set(&mut settings.input, v); }
            if let Some(v) = patch.privacy_ai { changed |= set(&mut settings.privacy_ai, v); }
            if let Some(v) = patch.updates { changed |= set(&mut settings.updates, v); }
            changed
        }
    }
}

impl OsSettingsStore {
    /// Reads `file`, taking from the state files in `wm_dir` what the file
    /// does not have yet: everything when there is no file.
    pub fn load(file: Option<PathBuf>, wm_dir: &Path, startup_dark: bool) -> Self {
        let read = file.as_deref().and_then(|path| {
            let text = std::fs::read_to_string(path).ok()?;
            Some((OsSettings::from_json(&text)?, modified(path)))
        });
        let migrating = read.is_none();
        let (mut settings, written) = read.unwrap_or_default();
        // On first launch the Settings picker follows the desktop's startup look.
        if migrating && startup_dark {
            settings.appearance.theme_mode = ThemeMode::Dark;
        }
        // The dock hides itself until its state file records a choice (every choice writes it).
        if !wm_dir.join("current-dock-autohide").exists() {
            settings.desktop_dock.dock_auto_hide = true;
        }
        // the text of a state file that says something the settings file may not
        let newer = |name: &str| {
            let path = wm_dir.join(name);
            if !migrating && modified(&path) <= written {
                return None;
            }
            std::fs::read_to_string(path).ok().map(|text| text.trim().to_string())
        };
        let mut migrated = false;
        if let Some(theme) = newer("current-theme").filter(|t| !t.is_empty()) {
            migrated |= apply_command(&mut settings, OsSettingsCommand::SetOmarchyTheme(theme));
        }
        if let Some((sheet, look)) = newer("current-desktop-look").as_deref().and_then(|t| t.split_once(' ')) {
            migrated |= apply_command(&mut settings, OsSettingsCommand::SetDesktopSheet(sheet.to_string()));
            if settings.appearance.theme_mode != ThemeMode::Auto {
                let mode = if look == "dark" { ThemeMode::Dark } else { ThemeMode::Light };
                migrated |= apply_command(&mut settings, OsSettingsCommand::SetThemeMode(mode));
            }
        }
        if let Some(text) = newer("current-dock-autohide") {
            migrated |= apply_command(&mut settings, OsSettingsCommand::SetDockAutoHide(text == "on"));
        }
        for (touchpad, name) in [(true, "current-natural-scroll-touchpad"), (false, "current-natural-scroll-mouse")] {
            if let Some(text) = newer(name) {
                migrated |= apply_command(&mut settings, OsSettingsCommand::SetNaturalScroll { touchpad, on: text != "off" });
            }
        }
        if let Some(text) = newer("current-tap-to-click") {
            migrated |= apply_command(&mut settings, OsSettingsCommand::SetTapToClick(text == "on"));
        }
        if let Some(text) = newer("accessibility.splash") {
            let a = Accessibility::parse(&text);
            migrated |= apply_command(&mut settings, OsSettingsCommand::SetReduceTransparency(a.reduce_transparency));
            migrated |= apply_command(&mut settings, OsSettingsCommand::SetReduceMotion(a.reduce_motion));
        }
        let store = Self { file, settings };
        if migrated {
            store.save();
        }
        store
    }

    /// Applies `command` and keeps the result; true when something changed.
    pub fn apply(&mut self, command: OsSettingsCommand) -> bool {
        let changed = apply_command(&mut self.settings, command);
        if changed {
            self.save();
        }
        changed
    }

    fn save(&self) {
        let Some(path) = self.file.as_deref() else { return };
        if let Err(e) = write_atomic(path, self.settings.to_json().as_bytes()) {
            makepad_widgets::log!("os settings not saved: {e}");
        }
    }
}

fn modified(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Writes beside `path` and renames over it: a reader sees the old file or
/// the new one, never part of either.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(format!(".tmp.{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let written = std::fs::File::create(&tmp)
        .and_then(|mut file| file.write_all(bytes).and_then(|()| file.sync_all()))
        .and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_appearance_seeds_only_fresh_settings() {
        let dir = std::env::temp_dir().join(format!("makepad-wm-startup-look-{}", std::process::id()));
        let file = dir.join("os_settings.json");
        let load = |dark| OsSettingsStore::load(Some(file.clone()), &dir, dark);
        assert_eq!(load(false).settings.appearance.theme_mode, ThemeMode::Light);
        let mut store = load(true);
        assert_eq!(store.settings.appearance.theme_mode, ThemeMode::Dark);
        for mode in [ThemeMode::Light, ThemeMode::Auto] {
            assert!(store.apply(OsSettingsCommand::SetThemeMode(mode)));
            assert_eq!(load(true).settings.appearance.theme_mode, mode);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn legacy_state_files_migrate_and_a_later_write_wins() {
        let dir = std::env::temp_dir().join(format!("makepad-wm-os-settings-{}", std::process::id()));
        let wm = dir.join("wm");
        std::fs::create_dir_all(&wm).unwrap();
        for (name, text) in [
            ("current-theme", "nord\n"),
            ("current-desktop-look", "macos dark"),
            ("current-dock-autohide", "on"),
            ("current-natural-scroll-mouse", "off"),
            ("current-tap-to-click", "on"),
            ("accessibility.splash", "reduce_motion: true"),
        ] {
            std::fs::write(wm.join(name), text).unwrap();
        }
        let file = dir.join("os_settings.json");
        let store = OsSettingsStore::load(Some(file.clone()), &wm, false);
        let s = &store.settings;
        assert_eq!((s.appearance.omarchy_theme.as_str(), s.appearance.desktop_sheet.as_str()), ("nord", "macos"));
        assert_eq!(s.appearance.theme_mode, ThemeMode::Dark);
        assert!(s.desktop_dock.dock_auto_hide && s.input.tap_to_click && s.appearance.reduce_motion);
        assert!(!s.input.natural_scroll_mouse && s.input.natural_scroll_touchpad);
        assert_eq!(OsSettings::from_json(&std::fs::read_to_string(&file).unwrap()).as_ref(), Some(s));

        // Older state files no longer speak; one written since does.
        let mut store = OsSettingsStore::load(Some(file.clone()), &wm, false);
        assert!(store.apply(OsSettingsCommand::SetTapToClick(false)));
        assert!(!store.apply(OsSettingsCommand::SetTapToClick(false)));
        assert!(!OsSettingsStore::load(Some(file.clone()), &wm, false).settings.input.tap_to_click);
        std::fs::write(wm.join("current-dock-autohide"), "off").unwrap();
        std::fs::File::options().write(true).open(wm.join("current-dock-autohide")).unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60)).unwrap();
        assert!(!OsSettingsStore::load(Some(file.clone()), &wm, false).settings.desktop_dock.dock_auto_hide);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "no temporary file is left");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_dock_hides_itself_until_the_person_says_otherwise() {
        let dir = std::env::temp_dir().join(format!("makepad-wm-dock-default-{}", std::process::id()));
        let file = dir.join("os_settings.json");
        let load = || OsSettingsStore::load(Some(file.clone()), &dir, false);
        let hides = || load().settings.desktop_dock.dock_auto_hide;
        assert!(hides(), "a fresh desktop");
        // settings written for another reason hold the old default, which nobody chose
        std::fs::create_dir_all(&dir).unwrap();
        let mut old = OsSettings::default();
        old.desktop_dock.dock_auto_hide = false;
        std::fs::write(&file, old.to_json()).unwrap();
        assert!(hides());
        for on in [false, true] {
            // what `App::set_dock_autohide` does
            std::fs::write(dir.join("current-dock-autohide"), if on { "on" } else { "off" }).unwrap();
            load().apply(OsSettingsCommand::SetDockAutoHide(on));
            assert_eq!(hides(), on);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_reducer_is_idempotent() {
        let mut s = OsSettings::default();
        let patch = OsSettingsPatch { input: Some(InputSettings { tap_to_click: true, ..Default::default() }), ..Default::default() };
        for command in [
            OsSettingsCommand::SetMenuBar { module: MenuBarModule::Bluetooth, visibility: MenuBarVisibility::Always },
            OsSettingsCommand::SetThemeMode(ThemeMode::Dark),
            OsSettingsCommand::SetWallpaperSource(WallpaperSource::StyleGradient),
            OsSettingsCommand::SetNaturalScroll { touchpad: false, on: false },
            OsSettingsCommand::Patch(patch),
        ] {
            let sent = OsSettingsCommand::from_json(&command.to_json()).unwrap();
            assert_eq!(sent, command);
            assert!(apply_command(&mut s, sent), "{command:?}");
            assert!(!apply_command(&mut s, command));
        }
    }
}
