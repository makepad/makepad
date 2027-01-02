//! Which hub a client talks to, when several answer.
//!
//! Every client (chat, speech, generation) ranks the nodes it knows by the same
//! three tiers and keeps that order for the whole conversation:
//!
//! 0. **this machine's own hub**: a loopback address, or one of this host's own
//!    interface addresses (the loopback beacon and the LAN beacon of one node);
//! 1. **a pinned hub**: `MAKEPAD_AI_HUB` (comma-separated `host`, `host:port` or
//!    URLs) or the lines of `<makepad home>/ai-hub/pinned`: the machine the person
//!    paired this app with;
//! 2. **the rest of the LAN**, in a stable (sorted) order, so two runs of one app
//!    never differ because beacons arrived in another order.
//!
//! Ranking only orders: a node a tier above that is down is skipped by the caller's
//! own health probe and the next tier answers, as before.

use std::net::{IpAddr, UdpSocket};

/// The host part of a base URL (`https://192.0.2.73:8123` -> `192.0.2.73`).
pub fn host_of(base: &str) -> &str {
    let rest = base.trim_start_matches("https://").trim_start_matches("http://");
    let rest = rest.split('/').next().unwrap_or(rest);
    if let Some(stripped) = rest.strip_prefix('[') {
        return stripped.split(']').next().unwrap_or(stripped);
    }
    rest.rsplit_once(':').map_or(rest, |(host, port)| if port.chars().all(|c| c.is_ascii_digit()) { host } else { rest })
}

/// This host's primary address (the one a packet off this machine would leave from).
pub fn own_lan_ip() -> Option<IpAddr> {
    if !makepad_network::lan::hub_service("ai-hub interface address") {
        return None;
    }
    static IP: std::sync::OnceLock<Option<IpAddr>> = std::sync::OnceLock::new();
    *IP.get_or_init(|| {
        let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
        // A UDP connect sends nothing; it only picks the outgoing interface. The target is
        // TEST-NET-1 (RFC 5737): routed, never a local-network address, so connecting asks
        // nothing of macOS's Local Network privacy (a 10/8 target can be on-link).
        socket.connect("192.0.2.1:9").ok()?;
        socket.local_addr().ok().map(|a| a.ip())
    })
}

pub fn is_this_machine(base: &str) -> bool {
    is_this_machine_with(base, own_lan_ip())
}

fn is_this_machine_with(base: &str, own_ip: Option<IpAddr>) -> bool {
    let host = host_of(base);
    if host == "localhost" || host.starts_with("127.") || host == "::1" {
        return true;
    }
    own_ip.is_some_and(|ip| host.parse::<IpAddr>() == Ok(ip))
}

/// Whether requests to `base` cannot leave this machine: the host the client connects to is a
/// loopback address in digits. Stricter than [`is_this_machine`], which only orders hubs: a name
/// can resolve elsewhere, and a LAN address can move to another machine.
pub fn is_loopback(base: &str) -> bool {
    crate::http_client::parse_url(base).is_ok_and(|url| url.is_loopback())
}

/// The port a fleet node's hub serves on, and what a pin without a port means.
pub const FLEET_PORT: u16 = 8123;
/// The port the AI Hub desktop app serves on (apps/aihub).
pub const APP_PORT: u16 = 8124;

pub fn pinned_path() -> std::path::PathBuf {
    makepad_network::fleet::makepad_home().join("ai-hub").join("pinned")
}

fn pinned_entries() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Ok(list) = std::env::var("MAKEPAD_AI_HUB") {
        out.extend(list.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string));
    }
    // A browser has no ~/.makepad: on the web only MAKEPAD_AI_HUB pins.
    #[cfg(not(target_arch = "wasm32"))]
    if let Ok(text) = std::fs::read_to_string(pinned_path()) {
        out.extend(text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_string));
    }
    out
}

/// The pinned hubs as base URLs (`host` alone means the fleet port 8123), so a client
/// reaches a paired hub even before (or without) its LAN beacon.
pub fn pinned_bases() -> Vec<String> {
    pins_to_bases(&pinned_entries(), &[])
}

/// [`pinned_bases`] beside the hubs `heard` on the LAN: a pin without a port takes the port its
/// host's beacon names, so a pinned AI Hub app (it serves on [`APP_PORT`]) is not looked for on the
/// fleet port, where nothing answers (11-24).
pub fn pinned_bases_beside(heard: &[String]) -> Vec<String> {
    pins_to_bases(&pinned_entries(), heard)
}

fn has_port(pin: &str) -> bool {
    pin.rsplit_once(':').is_some_and(|(_, p)| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

fn pins_to_bases(pins: &[String], heard: &[String]) -> Vec<String> {
    pins.iter()
        .map(|pin| {
            if pin.starts_with("http://") || pin.starts_with("https://") {
                pin.trim_end_matches('/').to_string()
            } else if has_port(pin) {
                format!("https://{pin}")
            } else if let Some(beacon) = heard.iter().find(|b| host_of(b) == host_of(pin)) {
                beacon.clone()
            } else {
                format!("https://{pin}:{FLEET_PORT}")
            }
        })
        .collect()
}

/// The fleet port, when `base` is where a pin without a port sent a client ([`pinned_bases`]):
/// for an error that names it, since such a hub may serve on another port.
pub fn bare_pin_port(base: &str) -> Option<u16> {
    bare_pin_port_with(base, &pinned_entries())
}

fn bare_pin_port_with(base: &str, pins: &[String]) -> Option<u16> {
    let bare = pins.iter().any(|p| !p.starts_with("http://") && !p.starts_with("https://") && !has_port(p) && host_of(p) == host_of(base));
    (bare && base.trim_end_matches('/').ends_with(&format!(":{FLEET_PORT}"))).then_some(FLEET_PORT)
}

/// Does `base` match a pin (same host, and the same port when the pin names one)?
fn matches_pin(base: &str, pins: &[String]) -> bool {
    let host = host_of(base);
    let port = base.rsplit_once(':').and_then(|(_, p)| p.trim_end_matches('/').parse::<u16>().ok());
    pins.iter().any(|pin| {
        let pin_host = host_of(pin);
        let pin_port = pin.rsplit_once(':').and_then(|(_, p)| p.trim_end_matches('/').parse::<u16>().ok());
        pin_host == host && pin_port.is_none_or(|pp| Some(pp) == port)
    })
}

/// 0 = this machine, 1 = pinned, 2 = the rest.
pub fn tier(base: &str) -> u8 {
    tier_with(base, &pinned_entries())
}

fn tier_with(base: &str, pins: &[String]) -> u8 {
    tier_with_ip(base, pins, own_lan_ip())
}

fn tier_with_ip(base: &str, pins: &[String], own_ip: Option<IpAddr>) -> u8 {
    if is_this_machine_with(base, own_ip) {
        0
    } else if matches_pin(base, pins) {
        1
    } else {
        2
    }
}

/// Order `bases` by tier, then by name; drops duplicates.
pub fn order(bases: &mut Vec<String>) {
    order_with(bases, &pinned_entries());
}

fn order_with(bases: &mut Vec<String>, pins: &[String]) {
    let own_ip = own_lan_ip();
    bases.sort_by(|a, b| tier_with_ip(a, pins, own_ip).cmp(&tier_with_ip(b, pins, own_ip)).then_with(|| a.cmp(b)));
    bases.dedup();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_come_out_of_urls() {
        assert_eq!(host_of("https://192.0.2.73:8123"), "192.0.2.73");
        assert_eq!(host_of("http://127.0.0.1:8123/"), "127.0.0.1");
        assert_eq!(host_of("192.0.2.5:8785"), "192.0.2.5");
        assert_eq!(host_of("https://[::1]:8123"), "::1");
    }

    #[test]
    fn only_a_loopback_address_in_digits_is_loopback() {
        for base in ["http://127.0.0.1:8123", "https://127.0.0.1", "http://127.8.9.1:1/", "http://[::1]:8123", "https://[::1]:8123/"] {
            assert!(is_loopback(base), "{base}");
        }
        for base in [
            "http://192.0.2.9:8123", "https://[2001:db8::1]:8123", "http://0.0.0.0:8123", "http://localhost:8123",
            "http://localhost.evil.test:8123", "http://127.0.0.1.evil.test:8123", "http://127.evil.test",
            "http://127.0.0.1@evil.test:8123", "http://evil.test/127.0.0.1", "http://[::1].evil.test:8123", "127.0.0.1:8123", "",
        ] {
            assert!(!is_loopback(base), "{base}");
        }
    }

    #[test]
    fn this_machine_then_pinned_then_the_rest_sorted() {
        let pins = vec!["192.0.2.73".to_string()];
        let mut bases: Vec<String> = ["https://192.0.2.93:8123", "https://192.0.2.73:8123", "https://127.0.0.1:8123", "https://192.0.2.87:8123", "https://192.0.2.59:8123"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        order_with(&mut bases, &pins);
        assert_eq!(
            bases,
            ["https://127.0.0.1:8123", "https://192.0.2.73:8123", "https://192.0.2.59:8123", "https://192.0.2.87:8123", "https://192.0.2.93:8123"]
        );
    }

    #[test]
    fn a_pin_with_a_port_matches_only_that_port() {
        let pins = vec!["192.0.2.73:8123".to_string()];
        assert_eq!(tier_with("https://192.0.2.73:8123", &pins), 1);
        assert_eq!(tier_with("https://192.0.2.73:8785", &pins), 2);
        assert_eq!(tier_with("http://localhost:1", &pins), 0);
    }

    #[test]
    fn arrival_order_never_changes_the_result() {
        let a = vec!["https://192.0.2.87:8123".to_string(), "https://192.0.2.59:8123".to_string()];
        let mut x = a.clone();
        let mut y: Vec<String> = a.into_iter().rev().collect();
        order_with(&mut x, &[]);
        order_with(&mut y, &[]);
        assert_eq!(x, y);
    }

    #[test]
    fn generation_scheduling_ranks_this_machine_first() {
        // role_standing is the first key of every fleet pick: a loopback hub beats a
        // LAN hub even when the LAN one has the weights on disk (affinity >= 3).
        let local = crate::fleet::standing_for_test("https://127.0.0.1:8123", "music", 1);
        let lan = crate::fleet::standing_for_test("https://192.0.2.87:8123", "music", 3);
        assert!(local > lan);
    }

    #[test]
    fn pins_become_base_urls() {
        std::env::set_var("MAKEPAD_AI_HUB", "192.0.2.73:8123, 192.0.2.9, https://h:1/");
        let b = pinned_bases();
        std::env::remove_var("MAKEPAD_AI_HUB");
        assert_eq!(b, vec!["https://192.0.2.73:8123", "https://192.0.2.9:8123", "https://h:1"]);
        // a pin without a port takes its host's beacon port (the AI Hub app's 8124); a pin that
        // names its port keeps it, and an unheard host keeps the fleet port, said so if unreachable
        let pins = ["192.0.2.9".to_string(), "192.0.2.73:8123".to_string(), "192.0.2.5".to_string()];
        let heard = ["https://192.0.2.9:8124".to_string(), "https://192.0.2.73:8124".to_string()];
        assert_eq!(pins_to_bases(&pins, &heard), ["https://192.0.2.9:8124", "https://192.0.2.73:8123", "https://192.0.2.5:8123"]);
        assert_eq!(bare_pin_port_with("https://192.0.2.5:8123", &pins), Some(FLEET_PORT));
        assert_eq!(bare_pin_port_with("https://192.0.2.73:8123", &pins), None, "a pin with its port named is no bare pin");
        assert_eq!(bare_pin_port_with("https://192.0.2.9:8124", &pins), None);
    }
}
