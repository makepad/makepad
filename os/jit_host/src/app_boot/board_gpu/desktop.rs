//! Configuration locations shared by the resident desktops.
#![forbid(unsafe_code)]

use std::path::Path;

const FLEET: &str = "MAKEPAD_FLEET_DIR";
const CONFIG: &str = "MAKEPAD_WM_DESK_LINK_CONF";

pub fn configure() {
    std::env::set_var("MAKEPAD_WM_ROOT", "/src");
    for (name, value) in discover(|key| std::env::var_os(key).is_some(), Path::is_file) {
        if let Some(value) = value {
            std::env::set_var(name, value);
        }
    }
}

fn complete(dir: &Path, file: impl Fn(&Path) -> bool) -> bool {
    ["id.cred", "id.key", "root.pub"].iter().all(|name| file(&dir.join(name)))
}

fn fleet_dir(file: impl Fn(&Path) -> bool) -> Option<&'static str> {
    ["/etc/fleet", "/secrets/fleet"].into_iter().find(|dir| complete(Path::new(dir), &file))
}

/// Check all files before the fleet library caches either half of the identity.
pub fn require_fleet() -> Result<(), String> {
    if let Some(dir) = std::env::var_os(FLEET) {
        if !dir.is_empty() && complete(Path::new(&dir), Path::is_file) { return Ok(()); }
        return Err(format!("{FLEET} needs id.cred, id.key and root.pub"));
    }
    let dir = fleet_dir(Path::is_file).ok_or("no complete fleet identity available at boot")?;
    std::env::set_var(FLEET, dir);
    Ok(())
}

/// Whether the desktop's Desk Link would serve: its settings (the file `configure` found) say
/// `enabled = on`, and a fleet identity is there for its TLS. The WM reads the same file the same
/// way (`apps/wm/src/desk_link/settings.rs`); without both it opens no socket.
#[cfg(any(test, all(target_arch = "aarch64", feature = "gpu-mali")))]
pub fn desk_link_enabled() -> bool {
    std::env::var_os(FLEET).is_some()
        && std::env::var_os(CONFIG).and_then(|path| std::fs::read_to_string(path).ok()).is_some_and(|text| enabled(&text))
}

/// The `enabled` key of Desk Link's `key = value` settings: the last valid value wins, `#` starts
/// a comment, and anything else leaves it off.
#[cfg(any(test, all(target_arch = "aarch64", feature = "gpu-mali")))]
fn enabled(text: &str) -> bool {
    let mut on = false;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((key, value)) = line.split_once('=') else { continue };
        if key.trim() != "enabled" { continue; }
        match value.trim() {
            "on" | "true" | "yes" | "1" => on = true,
            "off" | "false" | "no" | "0" => on = false,
            _ => {}
        }
    }
    on
}

/// This machine's own settings, `key = value`; a system update leaves the file alone.
#[cfg(any(test, feature = "relax"))]
const WM_CONF: &str = "/etc/wm.conf";

/// The apps the desktop opens at boot: `image`'s list unless [`WM_CONF`] has an `autostart` key
/// (`autostart =` opens none, which a pool node uses to keep the Browser's RAM for builds). A
/// person's own list in the WM's settings still comes first.
#[cfg(any(test, feature = "relax"))]
pub fn autostart(image: &str) -> String {
    match std::fs::read_to_string(WM_CONF).ok().as_deref().and_then(configured_autostart) {
        Some(apps) => {
            eprintln!("[wm] {WM_CONF}: autostart = {}", if apps.is_empty() { "none" } else { &apps });
            apps
        }
        None => image.into(),
    }
}

/// The `autostart` key of `text`: the last one wins, `#` starts a comment, `none` or nothing is
/// an empty list. Without the key, `None`.
#[cfg(any(test, feature = "relax"))]
fn configured_autostart(text: &str) -> Option<String> {
    let value = text.lines().filter_map(|line| line.split('#').next()?.split_once('='))
        .filter(|(key, _)| key.trim() == "autostart").last()?.1.trim();
    Some(if value == "none" { String::new() } else { value.into() })
}

/// Keep explicit settings. The store is available before unlock, the vault afterwards.
fn discover(is_set: impl Fn(&str) -> bool, file: impl Fn(&Path) -> bool) -> [(&'static str, Option<&'static str>); 2] {
    let fleet = if is_set(FLEET) { None } else { fleet_dir(&file) };
    let config = if is_set(CONFIG) { None } else {
        ["/etc/desk-link.conf", "/secrets/desk-link.conf"].into_iter().find(|path| file(Path::new(path)))
    };
    [(FLEET, fleet), (CONFIG, config)]
}

#[test]
fn settings_are_independent_and_only_complete_fleet_directories_qualify() {
    let unset = |_: &str| false;
    assert_eq!(discover(unset, |_| true), [(FLEET, Some("/etc/fleet")), (CONFIG, Some("/etc/desk-link.conf"))]);
    for missing in ["id.cred", "id.key", "root.pub"] {
        let absent = Path::new("/etc/fleet").join(missing);
        assert_eq!(discover(unset, |p| p != absent), [(FLEET, Some("/secrets/fleet")), (CONFIG, Some("/etc/desk-link.conf"))]);
    }
    assert_eq!(discover(|key| key == FLEET, |p| p.starts_with("/secrets")), [(FLEET, None), (CONFIG, Some("/secrets/desk-link.conf"))]);
    assert_eq!(discover(|key| key == CONFIG, |_| true), [(FLEET, Some("/etc/fleet")), (CONFIG, None)]);
    assert_eq!(discover(unset, |_| false), [(FLEET, None), (CONFIG, None)]);
    assert_eq!(fleet_dir(|p| p == Path::new("/etc/fleet/id.cred") ||
        p.starts_with("/secrets") && !p.ends_with("id.cred")), None, "never mix two partial identities");
    assert_eq!(discover(|_| true, |_| panic!("explicit settings must skip discovery")), [(FLEET, None), (CONFIG, None)]);
}

#[test]
fn wm_conf_changes_the_autostart_only_when_it_names_one() {
    for unset in ["", "# autostart = none\n", "theme = dark\nautostart\n", "autostarts = terminal\n"] {
        assert_eq!(configured_autostart(unset), None, "{unset:?}");
    }
    for none in ["autostart =\n", "autostart = none", "autostart = # keep the RAM for builds\n", "autostart = browser\nautostart =\n"] {
        assert_eq!(configured_autostart(none).as_deref(), Some(""), "{none:?}");
    }
    assert_eq!(configured_autostart(" autostart = terminal, browser # both\n").as_deref(), Some("terminal, browser"));
}

#[test]
fn desk_link_is_on_only_where_its_settings_say_so() {
    assert!(!enabled(""));
    assert!(!enabled("port = 8790\nhost = 0.0.0.0\n"));
    for on in ["on", "true", "yes", "1"] {
        assert!(enabled(&format!("enabled = {on}\n")), "{on}");
    }
    assert!(enabled("  enabled=on   # the WM listens on 8790\nport = 8790\n"));
    assert!(!enabled("# enabled = on\n"), "a comment never enables");
    assert!(!enabled("enabled = on\nenabled = off\n"), "the last value wins");
    assert!(enabled("enabled = off\nenabled = typo\nenabled = on\n"));
    assert!(enabled("enabled = on\nenabled = maybe\n"), "an invalid value leaves the previous one");
    assert!(!enabled("enabled_by = on\nenable = on\n"));
}
