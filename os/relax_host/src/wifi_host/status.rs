//! What `__mkp_wifi_status` answers.
use std::fmt::Write;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    NoAdapter,
    UnsupportedHw,
    MissingFirmware,
    MissingPhyProfile,
    Ready,
    Scanning,
    Connecting,
    Connected,
    Error,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::NoAdapter => "no_adapter",
            Self::UnsupportedHw => "unsupported_hw",
            Self::MissingFirmware => "missing_firmware",
            Self::MissingPhyProfile => "missing_phy_profile",
            Self::Ready => "ready",
            Self::Scanning => "scanning",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Error => "error",
        }
    }
    /// Whether the radio takes requests.
    pub fn is_operational(self) -> bool {
        matches!(self, Self::Ready | Self::Scanning | Self::Connecting | Self::Connected)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Adapter {
    pub vendor: u16,
    pub product: u16,
    /// 0 is cut A.
    pub cut: Option<u8>,
    pub rfe_type: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkStatus {
    pub ssid: String,
    pub bssid: [u8; 6],
    pub channel: u8,
    pub rssi_dbm: Option<i8>,
    pub security: &'static str,
    pub saved: bool,
    pub connected: bool,
}

/// The connection made, or the one being made.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Connection {
    pub ssid: String,
    pub bssid: Option<[u8; 6]>,
    pub channel: Option<u8>,
    pub rssi_dbm: Option<i8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    pub adapter: Option<Adapter>,
    pub fw_path: &'static str,
    pub phy_path: &'static str,
    pub connection: Connection,
    pub error: Option<String>,
    pub saved_ssids: Vec<String>,
    pub networks: Vec<NetworkStatus>,
}

/// Which links carry traffic. One without an address counts only while none has one.
fn active_uplink(ethernet: Option<[u8; 4]>, wifi: Option<[u8; 4]>) -> &'static str {
    let leased = |link: Option<[u8; 4]>| link.is_some_and(|ip| ip != [0; 4]);
    match (leased(ethernet), leased(wifi)) {
        (true, true) => "both",
        (true, false) => "ethernet",
        (false, true) => "wifi",
        _ if ethernet.is_some() => "ethernet",
        _ if wifi.is_some() => "wifi",
        _ => "none",
    }
}

fn text(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if u32::from(c) < 0x20 || c == '\u{7f}' => { let _ = write!(out, "\\u{:04x}", u32::from(c)); }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn number(value: Option<impl Into<i32>>) -> String {
    value.map_or("null".into(), |v| v.into().to_string())
}

fn address(b: [u8; 6]) -> String {
    b.map(|b| format!("{b:02x}")).join(":")
}

impl Status {
    /// One JSON object. Every key is always there: `null` is a number that is not known, `""` a
    /// text there is none of. `ethernet` and `wifi` are the addresses on the links that are up,
    /// zero while one waits for its lease: `ipv4` is Wi-Fi's, `eth_ipv4` Ethernet's.
    pub fn json(&self, ethernet: Option<[u8; 4]>, wifi: Option<[u8; 4]>) -> String {
        let mut o = String::from("{\"state\":");
        text(&mut o, self.state.name());
        let field = |o: &mut String, key: &str, value: &str| {
            let _ = write!(o, ",\"{key}\":");
            text(o, value);
        };
        let hex = |id: Option<u16>| id.map_or(String::new(), |id| format!("{id:04x}"));
        field(&mut o, "vid", &hex(self.adapter.map(|a| a.vendor)));
        field(&mut o, "pid", &hex(self.adapter.map(|a| a.product)));
        let cut = self.adapter.and_then(|a| a.cut).map_or(String::new(), |cut| char::from(b'A' + cut.min(25)).to_string());
        field(&mut o, "chip_cut", &cut);
        let _ = write!(o, ",\"rfe_type\":{}", number(self.adapter.and_then(|a| a.rfe_type)));
        field(&mut o, "fw_path", self.fw_path);
        field(&mut o, "phy_path", self.phy_path);
        let c = &self.connection;
        field(&mut o, "ssid", &c.ssid);
        field(&mut o, "bssid", &c.bssid.map_or(String::new(), address));
        let _ = write!(o, ",\"channel\":{},\"rssi_dbm\":{}", number(c.channel), number(c.rssi_dbm));
        let ipv4 = |link: Option<[u8; 4]>| link.filter(|&ip| ip != [0; 4]).map_or(String::new(), |ip| std::net::Ipv4Addr::from(ip).to_string());
        field(&mut o, "ipv4", &ipv4(wifi));
        field(&mut o, "eth_ipv4", &ipv4(ethernet));
        field(&mut o, "active_uplink", active_uplink(ethernet, wifi));
        field(&mut o, "error", self.error.as_deref().unwrap_or(""));
        o.push_str(",\"saved_ssids\":[");
        for (i, ssid) in self.saved_ssids.iter().enumerate() {
            if i > 0 { o.push(','); }
            text(&mut o, ssid);
        }
        o.push_str("],\"networks\":[");
        for (i, n) in self.networks.iter().enumerate() {
            o.push_str(if i > 0 { ",{\"ssid\":" } else { "{\"ssid\":" });
            text(&mut o, &n.ssid);
            let _ = write!(
                o,
                ",\"bssid\":\"{}\",\"channel\":{},\"band\":\"{}\",\"rssi_dbm\":{},\"security\":\"{}\",\"saved\":{},\"connected\":{}}}",
                address(n.bssid), n.channel, if n.channel > 14 { "5GHz" } else { "2.4GHz" }, number(n.rssi_dbm), n.security, n.saved, n.connected,
            );
        }
        o.push_str("]}");
        o
    }
}
