//! Portable fleet discovery: keep the shared vocabulary while reporting
//! that UDP LAN discovery is unavailable.


pub const DISCOVERY_PORT: u16 = 41830;
pub const DEFAULT_FLEET: &str = "gen";

pub fn normalize_fleet(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        DEFAULT_FLEET.to_string()
    } else {
        trimmed.to_ascii_lowercase()
    }
}

pub fn wanted_fleet() -> String {
    normalize_fleet(&std::env::var("MAKEPAD_AI_FLEET").unwrap_or_default())
}

pub fn fleet_from_env() -> String {
    normalize_fleet(&std::env::var("MAKEPAD_ASSET_AI_FLEET").unwrap_or_default())
}

pub fn mint_node_id() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ ((std::process::id() as u64) << 32)
}


#[derive(Clone, Debug)]
pub struct DiscoveredNode {
    pub base_url: String,
    pub node_id: u64,
    pub fleet: String,
}

#[derive(Clone, Default)]
pub struct Discovered;

#[derive(Clone)]
pub enum Discovery {
    Available(Discovered),
    Unavailable { reason: &'static str },
}

impl Discovery {
    pub fn nodes_with_age(&self) -> Vec<(DiscoveredNode, std::time::Duration)> {
        Vec::new()
    }

    pub fn nodes(&self) -> Vec<DiscoveredNode> {
        Vec::new()
    }

    pub fn node_urls(&self, _node_id: u64) -> Vec<String> {
        Vec::new()
    }

    pub fn promote_url(&self, _node_id: u64, _url: &str) {}
}

pub fn start_listener() -> Discovery {
    Discovery::Unavailable {
        reason: "UDP LAN discovery is unavailable on portable targets",
    }
}

/// How long ago the beacons stop counting as heard; nothing is heard here.
pub const BEACON_EXPIRY: std::time::Duration = std::time::Duration::from_secs(15);

/// No listener runs here.
pub fn listener_age() -> Option<std::time::Duration> {
    None
}

/// Nothing listens here: nothing to stop.
pub fn stop_listener() {
    crate::fleet_report::stop_probe_workers();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_is_explicitly_unavailable() {
        assert!(matches!(start_listener(), Discovery::Unavailable { .. }));
    }

    #[test]
    fn normalize_empty_is_default() {
        assert_eq!(normalize_fleet(""), DEFAULT_FLEET);
        assert_eq!(normalize_fleet(" Game "), "game");
    }
}

pub struct Beacon;

impl Beacon {
    pub fn stop(&mut self) {}
}

pub fn start_fleet_beacon(_node_id: u64, _tls_port: u16, _fleet: String, _node_key: String) -> Option<Beacon> {
    None
}

pub fn start_fleet_beacon_bound(
    _bind: Option<std::net::Ipv4Addr>,
    _node_id: u64,
    _tls_port: u16,
    _fleet: String,
    _node_key: String,
) -> Option<Beacon> {
    None
}

pub const DEFAULT_TLS_PORT: u16 = 8123;

pub fn gateway_nodes(_port: u16, _timeout: std::time::Duration) -> Vec<String> {
    Vec::new()
}

pub fn answers(_host_port: &str, _timeout: std::time::Duration) -> bool {
    false
}

pub fn network_addresses() -> Vec<std::net::Ipv4Addr> {
    Vec::new()
}
