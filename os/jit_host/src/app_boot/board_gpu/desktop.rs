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

/// Keep explicit settings. The store is available before unlock, the vault afterwards.
fn discover(is_set: impl Fn(&str) -> bool, file: impl Fn(&Path) -> bool) -> [(&'static str, Option<&'static str>); 2] {
    let fleet = if is_set(FLEET) { None } else {
        ["/etc/fleet", "/secrets/fleet"].into_iter().find(|dir| {
            ["id.cred", "id.key", "root.pub"].iter().all(|name| file(&Path::new(dir).join(name)))
        })
    };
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
    assert_eq!(discover(|_| true, |_| panic!("explicit settings must skip discovery")), [(FLEET, None), (CONFIG, None)]);
}
