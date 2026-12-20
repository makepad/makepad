//! W3C `RTCConfiguration`: what is checked when script gives one, and what it may change later.

use super::{IceTransportPolicy, RtcConfiguration, RtcPeerConnection, MAX_TURN_USERNAME};
use crate::{
    peer_state::IceServerConfig,
    privacy::{parse_ice_server_url, IceServerScheme, IceUrlError, ParsedIceServer},
    RtcCertificate, RtcError,
};
use makepad_web_types::rtc::{IcePrivacyPolicy, RtcPolicyConfig};
use makepad_webrtc::ice_full::IceSecurityPolicy;

/// One URL of the configured ICE servers.
#[derive(Clone, Debug)]
pub(crate) struct IceServer {
    /// As error events name it.
    pub url: String,
    /// Where it is, or why it is never asked.
    pub at: Result<ParsedIceServer, &'static str>,
    pub username: Option<String>,
    pub credential: Option<String>,
}

impl IceServer {
    pub fn scheme(&self) -> IceServerScheme {
        let turn = |url: &str| url.get(..4).is_some_and(|s| s.eq_ignore_ascii_case("turn"));
        match &self.at {
            Ok(at) => at.scheme,
            Err(_) if turn(&self.url) => IceServerScheme::Turn,
            Err(_) => IceServerScheme::Stun,
        }
    }
}

/// Reads the servers of a configuration. One that cannot be used is kept: gathering reports it.
fn ice_servers(given: &[IceServerConfig], security: &IceSecurityPolicy, policy: &RtcPolicyConfig) -> Result<Vec<IceServer>, RtcError> {
    let mut servers = Vec::new();
    for g in given {
        if g.urls.is_empty() { return Err(RtcError::SyntaxError("an ICE server without a URL".into())); }
        for url in &g.urls {
            let at = match parse_ice_server_url(url, security) {
                Err(IceUrlError::Syntax(why)) => return Err(RtcError::SyntaxError(format!("ICE server URL {url:?}: {why}"))),
                Err(IceUrlError::Unusable(why)) => Err(why),
                Ok(at) => Ok(at),
            };
            // RFC 7065 section 3.1: `turns` goes over TCP unless the URL names a transport.
            let tls = url.get(..6).is_some_and(|s| s.eq_ignore_ascii_case("turns:"));
            let named = if tls && !url.contains('?') { format!("{url}?transport=tcp") } else { url.clone() };
            let server = IceServer { url: named, at, username: g.username.clone(), credential: g.credential.clone() };
            let has_login = g.credential.as_deref().is_some_and(|c| !c.is_empty())
                && g.username.as_ref().is_some_and(|u| u.len() <= MAX_TURN_USERNAME);
            if server.scheme() == IceServerScheme::Turn && !has_login {
                return Err(RtcError::InvalidAccessError("a TURN server needs a username and a credential".into()));
            }
            servers.push(server);
        }
    }
    if servers.len() > policy.max_ice_servers {
        eprintln!("RTC: {} ICE servers given, the first {} are asked", servers.len(), policy.max_ice_servers);
        servers.truncate(policy.max_ice_servers);
    }
    Ok(servers)
}

/// What gathering goes by.
#[derive(Clone)]
pub(super) struct GatheringPolicy {
    pub servers: Vec<IceServer>,
    pub relay_only: bool,
}

impl GatheringPolicy {
    pub fn new(config: &RtcConfiguration, security: &IceSecurityPolicy, policy: &RtcPolicyConfig) -> Result<Self, RtcError> {
        Ok(Self {
            servers: ice_servers(&config.ice_servers, security, policy)?,
            relay_only: config.ice_transport_policy == IceTransportPolicy::Relay || policy.ice_privacy == IcePrivacyPolicy::RelayOnly,
        })
    }
}

/// The certificate a connection shows: the first one given, or a new one.
pub(super) fn certificate(config: &RtcConfiguration) -> Result<RtcCertificate, RtcError> {
    if config.certificates.iter().any(RtcCertificate::has_expired) {
        return Err(RtcError::InvalidAccessError("a certificate has expired".into()));
    }
    config.certificates.first().map_or_else(|| RtcCertificate::generate(None), |c| Ok(c.clone()))
}

impl RtcPeerConnection {
    /// W3C `pc.getConfiguration()`.
    pub fn configuration(&self) -> &RtcConfiguration { &self.configuration }

    /// W3C `pc.setConfiguration(config)`. Other servers or another transport policy hold from the
    /// next gathering on, which the next offer brings about (RFC 8829 section 5.2.2).
    pub fn set_configuration(&mut self, config: RtcConfiguration) -> Result<(), RtcError> {
        self.ensure_open()?;
        let fixed = |what: &str| Err(RtcError::InvalidModificationError(format!("{what} cannot change")));
        let old = &self.configuration;
        if !config.certificates.is_empty() && config.certificates != old.certificates { return fixed("the certificates"); }
        if config.bundle_policy != old.bundle_policy { return fixed("the bundle policy"); }
        if config.ice_candidate_pool_size != old.ice_candidate_pool_size && self.descriptions.local().is_some() {
            return fixed("after a local description, the size of the candidate pool");
        }
        let gathering = GatheringPolicy::new(&config, &self.ice_security, &self.policy)?;
        self.regather |= config.ice_servers != old.ice_servers || config.ice_transport_policy != old.ice_transport_policy;
        self.gathering = gathering;
        let certificates = std::mem::take(&mut self.configuration.certificates);
        self.configuration = RtcConfiguration { certificates, ..config };
        Ok(())
    }
}
