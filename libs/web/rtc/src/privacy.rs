//! Privacy & SSRF security guards for browser MediaDevices and WebRTC:
//! - W3C §10.2 anti-fingerprinting `enumerateDevices()` with OS-CSPRNG per-origin salted opaque IDs
//! - Secure-context enforcement
//! - `IcePrivacyPolicy` local-IP leak filter (mDNS / relay-only / host suppression)
//! - SSRF / internal port-scan target validation for `iceServers` URLs and ICE candidates.

use makepad_network::{digest::Sha256, lan, os_random};
use makepad_web_types::rtc::{
    IcePrivacyPolicy, MediaDeviceKind, PermissionScope, RawMediaDeviceInfo, RtcPolicyConfig,
};
use makepad_webrtc::ice_full::{
    is_blocked_ice_port, is_ip_allowed, is_private_ip, is_target_allowed, CandidateKind,
    IceCandidate, IceSecurityPolicy,
};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
};

/// Filtered `MediaDeviceInfo` safe to expose to JavaScript (`navigator.mediaDevices.enumerateDevices()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilteredMediaDeviceInfo {
    pub device_id: String,
    pub group_id: String,
    pub kind: MediaDeviceKind,
    pub label: String,
}

/// Per-runtime origin permission ledger and salted opaque device ID mapper.
pub struct DevicePrivacyGuard {
    session_salt: [u8; 32],
    grants: HashMap<(String, MediaDeviceKind), PermissionScope>,
    opaque_to_raw: HashMap<(String, String), String>,
}

impl DevicePrivacyGuard {
    pub fn new() -> Self {
        let mut salt = [0u8; 32];
        let _ = os_random(&mut salt);
        Self {
            session_salt: salt,
            grants: HashMap::new(),
            opaque_to_raw: HashMap::new(),
        }
    }

    /// Rotates the per-session salt (e.g. on Clear Site Data), invalidating prior opaque IDs.
    pub fn rotate_salt(&mut self) {
        let _ = os_random(&mut self.session_salt);
        self.opaque_to_raw.clear();
    }

    pub fn record_grant(&mut self, origin: &str, kind: MediaDeviceKind, scope: PermissionScope) {
        if scope.is_granted() {
            self.grants.insert((origin.to_string(), kind), scope);
        } else {
            self.grants.remove(&(origin.to_string(), kind));
        }
    }

    pub fn revoke_origin(&mut self, origin: &str, camera: bool, mic: bool) {
        if camera {
            self.grants.remove(&(origin.to_string(), MediaDeviceKind::VideoInput));
            self.grants.remove(&(origin.to_string(), MediaDeviceKind::Display));
        }
        if mic {
            self.grants.remove(&(origin.to_string(), MediaDeviceKind::AudioInput));
        }
    }

    /// A forgotten persistent decision must also disappear from a live document.
    /// Only a document-scoped grant is independent of the host's decision store.
    pub fn sync_permission(&mut self, origin: &str, kind: MediaDeviceKind, scope: Option<PermissionScope>) {
        match scope {
            Some(scope) => self.record_grant(origin, kind, scope),
            None => {
                let key = (origin.to_string(), kind);
                if self.grants.get(&key) == Some(&PermissionScope::AllowOrigin) { self.grants.remove(&key); }
            }
        }
    }

    pub fn has_grant(&self, origin: &str, kind: MediaDeviceKind) -> bool {
        self.grants
            .get(&(origin.to_string(), kind))
            .is_some_and(|s| s.is_granted())
    }

    pub fn has_any_grant(&self, origin: &str) -> bool {
        self.has_grant(origin, MediaDeviceKind::AudioInput)
            || self.has_grant(origin, MediaDeviceKind::VideoInput)
    }

    fn hash_opaque(&self, origin: &str, tag: &[u8], raw: &str) -> String {
        let mut h = Sha256::new();
        h.update(&self.session_salt);
        h.update(origin.as_bytes());
        h.update(tag);
        h.update(raw.as_bytes());
        let digest = h.finalise();
        let mut hex = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex
    }

    /// W3C Media Capture & Streams §10.2 anti-fingerprinting `enumerateDevices()`.
    /// - Before any grant for `origin`: returns at most 1 `AudioInput` and 1 `VideoInput`
    ///   with blank `device_id`, `group_id`, and `label`, and ZERO `AudioOutput` entries.
    /// - After grant: exposes salted per-origin opaque `device_id`/`group_id` + labels,
    ///   storing reverse lookup `(origin, opaque_id) -> raw_device_id`.
    pub fn enumerate_devices_filtered(
        &mut self,
        origin: &str,
        raw_devices: &[RawMediaDeviceInfo],
    ) -> Vec<FilteredMediaDeviceInfo> {
        if !self.has_any_grant(origin) {
            let mut out = Vec::new();
            if raw_devices.iter().any(|d| d.kind == MediaDeviceKind::AudioInput) {
                out.push(FilteredMediaDeviceInfo {
                    device_id: String::new(),
                    group_id: String::new(),
                    kind: MediaDeviceKind::AudioInput,
                    label: String::new(),
                });
            }
            if raw_devices.iter().any(|d| d.kind == MediaDeviceKind::VideoInput) {
                out.push(FilteredMediaDeviceInfo {
                    device_id: String::new(),
                    group_id: String::new(),
                    kind: MediaDeviceKind::VideoInput,
                    label: String::new(),
                });
            }
            return out;
        }

        let mut out = Vec::with_capacity(raw_devices.len());
        for d in raw_devices {
            let device_id = self.hash_opaque(origin, b"\0dev\0", &d.raw_device_id);
            let group_id = self.hash_opaque(origin, b"\0grp\0", &d.raw_group_id);
            self.opaque_to_raw
                .insert((origin.to_string(), device_id.clone()), d.raw_device_id.clone());
            out.push(FilteredMediaDeviceInfo {
                device_id,
                group_id,
                kind: d.kind,
                label: d.label.clone(),
            });
        }
        out
    }

    pub fn resolve_raw_device_id(&self, origin: &str, opaque_id: &str) -> Option<&str> {
        self.opaque_to_raw
            .get(&(origin.to_string(), opaque_id.to_string()))
            .map(String::as_str)
    }
}

impl Default for DevicePrivacyGuard {
    fn default() -> Self {
        Self::new()
    }
}

/// Returns true iff `origin` is a W3C Secure Context (`https:`, `http://localhost`, `http://127.0.0.1`, `http://[::1]`).
pub fn is_secure_context(origin: &str) -> bool {
    let lower = origin.trim().to_ascii_lowercase();
    if lower.starts_with("https://") {
        return lower.len() > "https://".len();
    }
    is_loopback_origin(&lower)
}

/// Returns true iff `origin` targets localhost / loopback (`http://localhost`, `127.0.0.1`, `[::1]`).
pub fn is_loopback_origin(origin: &str) -> bool {
    let lower = origin.trim().to_ascii_lowercase();
    let rest = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"));
    let Some(host_port) = rest else {
        return false;
    };
    let host_port = host_port.split('/').next().unwrap_or("");
    if host_port.starts_with("[::1]") {
        return host_port == "[::1]" || host_port.starts_with("[::1]:");
    }
    let host = host_port.split(':').next().unwrap_or("");
    host == "localhost" || host == "127.0.0.1"
}

/// Derives the strict `IceSecurityPolicy` enforced on every outbound STUN/TURN/ICE packet.
pub fn derive_ice_security_policy(
    config: &RtcPolicyConfig,
    origin: &str,
    has_media_grant: bool,
) -> IceSecurityPolicy {
    let allow_loopback = config.allow_loopback_ice || is_loopback_origin(origin);
    let allow_private = config.allow_private_ice
        && (has_media_grant || config.ice_privacy == IcePrivacyPolicy::Full);
    IceSecurityPolicy {
        allow_loopback_ice: allow_loopback,
        allow_private_ice: allow_private,
        enforce_lan_guard: true,
    }
}

/// Filters a local `IceCandidate` according to `IcePrivacyPolicy` to prevent LAN IP leaks.
pub fn filter_local_candidate(
    cand: &IceCandidate,
    policy: IcePrivacyPolicy,
    has_media_grant: bool,
    mdns_hostname: Option<String>,
    allow_loopback: bool,
) -> Option<IceCandidate> {
    if cand.addr.ip().is_unspecified() {
        return None;
    }
    let mut out = cand.clone();
    // Strip private related addresses before grant.
    if !has_media_grant && policy != IcePrivacyPolicy::Full {
        if let Some(rel) = out.related_addr {
            if is_private_ip(rel.ip()) || rel.ip().is_loopback() {
                out.related_addr = None;
            }
        }
    }
    match policy {
        IcePrivacyPolicy::RelayOnly => (out.kind == CandidateKind::Relay).then_some(out),
        IcePrivacyPolicy::MdnsOrRelayUntilPermission if !has_media_grant => {
            if out.kind == CandidateKind::Host {
                if out.addr.ip().is_loopback() {
                    return allow_loopback.then_some(out);
                }
                // A random name says nothing, also where no peer can resolve it.
                out.mdns_host = Some(mdns_hostname?);
                return Some(out);
            }
            if is_private_ip(out.addr.ip()) || lan::is_local_network(out.addr.ip()) {
                return None;
            }
            Some(out)
        }
        _ => {
            if out.addr.ip().is_loopback() && !allow_loopback {
                return None;
            }
            Some(out)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IceServerScheme {
    Stun,
    Turn,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedIceServer {
    pub scheme: IceServerScheme,
    pub tcp: bool,
    pub host: String,
    pub port: u16,
}

/// Why an `iceServers` URL cannot be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IceUrlError {
    /// Not an RFC 7064 / RFC 7065 URI: the `RTCPeerConnection` constructor throws a `SyntaxError`.
    Syntax(&'static str),
    /// A well-formed server this engine never contacts: TLS transport, or an address the
    /// SSRF policy blocks. The connection works without it.
    Unusable(&'static str),
}

/// Parses an `iceServers` URL: `("stun" / "stuns") ":" host [":" port]` or
/// `("turn" / "turns") ":" host [":" port] ["?transport=" ("udp" / "tcp")]`.
pub fn parse_ice_server_url(url: &str, policy: &IceSecurityPolicy) -> Result<ParsedIceServer, IceUrlError> {
    use IceUrlError::{Syntax, Unusable};
    let (name, rest) = url.split_once(':').ok_or(Syntax("not an ICE server URL"))?;
    let (scheme, tls) = match name.to_ascii_lowercase().as_str() {
        "stun" => (IceServerScheme::Stun, false),
        "stuns" => (IceServerScheme::Stun, true),
        "turn" => (IceServerScheme::Turn, false),
        "turns" => (IceServerScheme::Turn, true),
        _ => return Err(Syntax("the scheme must be stun, stuns, turn or turns")),
    };
    let (authority, tcp) = match rest.split_once('?') {
        None => (rest, false),
        Some((a, q)) if scheme == IceServerScheme::Turn => match q {
            "transport=udp" => (a, false),
            "transport=tcp" => (a, true),
            _ => return Err(Syntax("the query must be transport=udp or transport=tcp")),
        },
        Some(_) => return Err(Syntax("a STUN URL has no query")),
    };
    let default_port = if tls { 5349 } else { 3478 };
    let port_of = |s: &str| match s.strip_prefix(':') {
        None if s.is_empty() => Ok(default_port),
        Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => p.parse::<u16>().map_err(|_| Syntax("port out of range")),
        _ => Err(Syntax("malformed port")),
    };
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let (h, tail) = after_open.split_once(']').ok_or(Syntax("malformed IPv6 host"))?;
        h.parse::<std::net::Ipv6Addr>().map_err(|_| Syntax("malformed IPv6 host"))?;
        (h, port_of(tail)?)
    } else {
        let end = authority.find(':').unwrap_or(authority.len());
        (&authority[..end], port_of(&authority[end..])?)
    };
    if host.is_empty() {
        return Err(Syntax("empty ICE server host"));
    }
    if host.bytes().any(|b| b.is_ascii_control() || matches!(b, b' ' | b'/' | b'\\' | b'@' | b'#' | b'?' | b'%' | b'[' | b']')) && !authority.starts_with('[') {
        return Err(Syntax("invalid character in the ICE server host"));
    }
    if tls {
        return Err(Unusable("encrypted ICE server transport unavailable"));
    }
    if is_blocked_ice_port(port) {
        return Err(Unusable("ICE server port blocked by SSRF policy"));
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !is_target_allowed(SocketAddr::new(ip, port), policy) {
            return Err(Unusable("ICE server IP blocked by SSRF policy"));
        }
    } else if host.eq_ignore_ascii_case("localhost") && !policy.allow_loopback_ice {
        return Err(Unusable("localhost ICE server blocked by SSRF policy"));
    }
    Ok(ParsedIceServer { scheme, tcp, host: host.to_string(), port })
}

/// [`parse_ice_server_url`] for callers that only need to know whether the server may be contacted.
/// Immediately blocks restricted ports (port 0, DNS 53, SMTP 25, HTTP 80, etc.) and
/// disallowed IP literals (loopback, 169.254.0.0/16 cloud metadata, multicast, 0.0.0.0/8, RFC1918/ULA).
pub fn parse_and_validate_ice_server_url(
    url: &str,
    policy: &IceSecurityPolicy,
) -> Result<ParsedIceServer, &'static str> {
    parse_ice_server_url(url, policy).map_err(|e| match e {
        IceUrlError::Syntax(why) | IceUrlError::Unusable(why) => why,
    })
}

/// Checks whether a candidate IP literal is permissible to emit or target under `policy`.
pub fn validate_candidate_target(addr: SocketAddr, policy: &IceSecurityPolicy) -> bool {
    is_target_allowed(addr, policy)
}

/// Checks whether an SDP string contains any raw RFC1918 / ULA / link-local IP literal in candidate lines.
pub fn sdp_contains_private_candidate_ip(sdp: &str) -> bool {
    for line in sdp.lines() {
        let l = line.trim();
        if let Some(cand) = IceCandidate::parse_sdp(l) {
            if cand.mdns_host.is_none()
                && (is_private_ip(cand.addr.ip()) || lan::is_local_network(cand.addr.ip()))
            {
                return true;
            }
        }
    }
    false
}

/// Validates a resolved IP address against `IceSecurityPolicy` (for DNS-resolved ICE servers).
pub fn is_resolved_server_ip_allowed(ip: IpAddr, port: u16, policy: &IceSecurityPolicy) -> bool {
    !is_blocked_ice_port(port) && is_ip_allowed(ip, policy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_types::rtc::MediaDeviceCapabilities;
    use makepad_webrtc::{
        dtls12::ServerIdentity,
        ice_full::{IceFull, IceRole},
        sdp_jsep::{create_offer, OfferParams},
    };
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn rtc_privacy_enumerate_devices_and_ip_leak_guard() {
        let mut guard = DevicePrivacyGuard::new();
        let raw = vec![
            RawMediaDeviceInfo {
                raw_device_id: "apple-cam-serial-XYZ999".into(),
                raw_group_id: "usb-bus-01".into(),
                kind: MediaDeviceKind::VideoInput,
                label: "FaceTime HD Camera".into(),
                is_default: true,
                capabilities: MediaDeviceCapabilities::default(),
            },
            RawMediaDeviceInfo {
                raw_device_id: "apple-cam-serial-SECOND".into(),
                raw_group_id: "usb-bus-02".into(),
                kind: MediaDeviceKind::VideoInput,
                label: "External 4K Webcam".into(),
                is_default: false,
                capabilities: MediaDeviceCapabilities::default(),
            },
            RawMediaDeviceInfo {
                raw_device_id: "coreaudio-mic-123".into(),
                raw_group_id: "usb-bus-01".into(),
                kind: MediaDeviceKind::AudioInput,
                label: "MacBook Pro Microphone".into(),
                is_default: true,
                capabilities: MediaDeviceCapabilities::default(),
            },
            RawMediaDeviceInfo {
                raw_device_id: "coreaudio-spk-456".into(),
                raw_group_id: "usb-bus-01".into(),
                kind: MediaDeviceKind::AudioOutput,
                label: "MacBook Pro Speakers".into(),
                is_default: true,
                capabilities: MediaDeviceCapabilities::default(),
            },
        ];

        // 1. Before grant: blank labels/IDs, at most 1 audioinput & 1 videoinput, 0 audiooutput.
        let pre = guard.enumerate_devices_filtered("https://meet.example.com", &raw);
        assert_eq!(pre.len(), 2);
        assert_eq!(pre.iter().filter(|d| d.kind == MediaDeviceKind::AudioInput).count(), 1);
        assert_eq!(pre.iter().filter(|d| d.kind == MediaDeviceKind::VideoInput).count(), 1);
        assert_eq!(pre.iter().filter(|d| d.kind == MediaDeviceKind::AudioOutput).count(), 0);
        for d in &pre {
            assert!(d.label.is_empty() && d.device_id.is_empty() && d.group_id.is_empty());
        }

        // 2. Grant origin A and origin B -> different opaque IDs, neither leaks raw hardware ID.
        guard.record_grant("https://a.example", MediaDeviceKind::VideoInput, PermissionScope::AllowOnce);
        guard.record_grant("https://b.example", MediaDeviceKind::VideoInput, PermissionScope::AllowOnce);
        let a_devs = guard.enumerate_devices_filtered("https://a.example", &raw);
        let b_devs = guard.enumerate_devices_filtered("https://b.example", &raw);
        assert_eq!(a_devs.len(), 4);
        assert_eq!(a_devs[0].label, "FaceTime HD Camera");
        assert!(!a_devs[0].device_id.is_empty());
        assert!(!a_devs[0].device_id.contains("apple-cam-serial"));
        assert_ne!(a_devs[0].device_id, b_devs[0].device_id);
        assert_eq!(
            guard.resolve_raw_device_id("https://a.example", &a_devs[0].device_id),
            Some("apple-cam-serial-XYZ999")
        );

        // 3. Offer with MdnsOrRelayUntilPermission & no grant leaks zero RFC1918/LAN IP literals.
        let rfc1918_v4 = IpAddr::V4(Ipv4Addr::from(0xC0A8_0137u32));
        let lan_cand_v4 = IceCandidate::new(
            CandidateKind::Host,
            SocketAddr::new(rfc1918_v4, 50000),
            65535,
        );
        let lan_cand_v6 = IceCandidate::new(
            CandidateKind::Host,
            SocketAddr::new(IpAddr::V6("fd12:3456:789a::1".parse::<Ipv6Addr>().unwrap()), 50001),
            65534,
        );
        let mut filtered_cands = Vec::new();
        for c in [&lan_cand_v4, &lan_cand_v6] {
            if let Some(fc) = filter_local_candidate(
                c,
                IcePrivacyPolicy::MdnsOrRelayUntilPermission,
                false,
                Some("11111111-2222-4333-8444-555555555555.local".into()),
                false,
            ) {
                filtered_cands.push(fc);
            }
        }
        let id = ServerIdentity::generate().unwrap();
        let offer = create_offer(&OfferParams {
            session_id: 1,
            session_version: 2,
            ice_ufrag: "u1234".into(),
            ice_pwd: "p12345678901234567890123".into(),
            fingerprint_sha256: id.fingerprint(),
            cname: "test".into(),
            transceivers: Vec::new(),
            include_datachannel: true,
            datachannel_mid: "0".into(),
            candidates: filtered_cands,
            end_of_candidates: true,
        });
        let sdp = offer.serialize();
        assert!(!sdp.contains(&rfc1918_v4.to_string()), "RFC1918 IPv4 leaked into SDP");
        assert!(!sdp.contains("fd12:3456"), "ULA IPv6 leaked into SDP");
        assert!(!sdp_contains_private_candidate_ip(&sdp));
    }

    #[test]
    fn rtc_ssrf_blocks_loopback_metadata_and_restricted_ports() {
        let public_policy = IceSecurityPolicy::default();
        assert!(!public_policy.allow_loopback_ice);
        assert!(!public_policy.allow_private_ice);

        // Hard-blocked IPs (loopback, cloud metadata, link-local, multicast, 0.0.0.0/8, RFC1918, ULA, IPv4-mapped bypasses).
        let blocked_addrs: Vec<SocketAddr> = vec![
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3478),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::from([127, 0, 0, 53])), 3478),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 3478),
            SocketAddr::new(IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped()), 3478),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::from([169, 254, 169, 254])), 3478),
            SocketAddr::new(IpAddr::V6(Ipv4Addr::from([169, 254, 169, 254]).to_ipv6_mapped()), 3478),
            "[fe80::1]:3478".parse().unwrap(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::from([224, 0, 0, 251])), 3478),
            "[ff02::1]:3478".parse().unwrap(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 3478),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::from([0, 1, 2, 3])), 3478),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 3478),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::from(0x0A00_0001u32)), 3478),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::from(0xAC10_0001u32)), 3478),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::from(0xC0A8_0101u32)), 3478),
            "[fc00::1]:3478".parse().unwrap(),
            "[fd12::1]:3478".parse().unwrap(),
        ];
        for addr in blocked_addrs {
            assert!(!validate_candidate_target(addr, &public_policy), "must block {addr}");
        }

        // Restricted ports blocked even on public routable IPs!
        for port in [0u16, 22, 25, 53, 80, 110, 143, 465, 587, 3659, 5060, 5353, 6379, 10080, 11211] {
            let addr: SocketAddr = format!("203.0.113.10:{port}").parse().unwrap();
            assert!(!validate_candidate_target(addr, &public_policy), "must block port {port}");
            let url = format!("stun:203.0.113.10:{port}");
            assert!(parse_and_validate_ice_server_url(&url, &public_policy).is_err(), "must block URL {url}");
        }

        // Legitimate public STUN/TURN ports (3478, 5349, 443, ephemeral) pass!
        for url in [
            "stun:203.0.113.10:3478",
            "turn:203.0.113.10:443?transport=udp",
            "stun:stun.example.org:19302",
        ] {
            assert!(parse_and_validate_ice_server_url(url, &public_policy).is_ok(), "must allow {url}");
        }

        // Verify IceFull refuses to enqueue or emit packets to blocked targets, and blocks metadata even when loopback is allowed.
        let loopback_policy = IceSecurityPolicy {
            allow_loopback_ice: true,
            allow_private_ice: false,
            enforce_lan_guard: false,
        };
        let mut ice = IceFull::new(IceRole::Controlling, "u".into(), "p".into(), 1, loopback_policy);
        ice.set_remote_credentials("r".into(), "rp".into());
        assert!(!ice.add_remote_candidate(IceCandidate::new(CandidateKind::Host, "169.254.169.254:3478".parse().unwrap(), 100)));
        assert!(!ice.add_remote_candidate(IceCandidate::new(CandidateKind::Host, "127.0.0.1:80".parse().unwrap(), 100)));
        assert!(!ice.add_remote_candidate(IceCandidate::new(CandidateKind::Host, "127.0.0.1:53".parse().unwrap(), 100)));
        assert!(!ice.add_remote_candidate(IceCandidate::new(CandidateKind::Host, "127.0.0.1:0".parse().unwrap(), 100)));
        assert!(ice.poll_transmit(1000).is_none(), "no packet may ever be emitted to blocked targets");
        assert!(ice.stats().blocked_targets >= 4);
    }

    #[test]
    fn ice_server_urls_separate_bad_syntax_from_servers_we_do_not_contact() {
        let policy = IceSecurityPolicy::default();
        for bad in [
            "", "relative-url", "http://example.com", "turn://example.org/foo?x=y", "stun://example.org/foo?x=y",
            "stun:", "stun::8191", "turn:", "turn::8191", "stun:example.org:131071", "turn:example.org:131071",
            "stun:example.org:", "stun:example.org:+3478", "stun:2001:4860:4860::8888", "turn:::ffff:192.0.2.128",
            "stun:example.org#frag", "turn:user@example.org", "stun:example.org/", "turn:example.org\\path",
            "stun:example.org?foo=bar", "stun:example.org?transport=udp", "turn:example.org?transport=sctp",
            "turn:example.org?transport=", "stun:[2001:db8::1", "stun:[example.org]", "stun:[2001:db8::1]3478",
        ] {
            assert!(matches!(parse_ice_server_url(bad, &policy), Err(IceUrlError::Syntax(_))), "{bad:?}");
        }
        for skipped in [
            "stuns:example.org", "turns:example.org:443?transport=tcp", "turn:127.0.0.1?transport=tcp",
            "stun:127.0.0.1", "stun:localhost", "turn:203.0.113.10:53",
        ] {
            assert!(matches!(parse_ice_server_url(skipped, &policy), Err(IceUrlError::Unusable(_))), "{skipped:?}");
        }
        for (url, scheme, host, port) in [
            ("stun:stun.example.org", IceServerScheme::Stun, "stun.example.org", 3478),
            ("STUN:stun.example.org:19302", IceServerScheme::Stun, "stun.example.org", 19302),
            ("turn:turn.example.org?transport=tcp", IceServerScheme::Turn, "turn.example.org", 3478),
            ("turn:[2001:db8::1]:3478?transport=tcp", IceServerScheme::Turn, "2001:db8::1", 3478),
            ("turn:turn.example.org:443?transport=udp", IceServerScheme::Turn, "turn.example.org", 443),
            ("stun:[2001:db8::1]:3479", IceServerScheme::Stun, "2001:db8::1", 3479),
        ] {
            assert_eq!(parse_ice_server_url(url, &policy), Ok(ParsedIceServer { scheme, tcp: url.ends_with("=tcp"), host: host.into(), port }), "{url}");
        }
    }
}
