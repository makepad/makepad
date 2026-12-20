#![forbid(unsafe_code)]
//! Selection happens at the trusted end of the channel. A failed explicit
//! sandbox request never retries with the host's address space or privileges.
use crate::{
    android_transport::AndroidIsolatedTransport, domain_transport::DomainSiteTransport,
    process_transport::{HostTransportServices, ProcessSiteTransport}, AuthenticatedPeer, CapabilityBroker,
    SiteError, SiteTransport, SiteTransportConfig, TabHandle, ThreadSiteTransport,
};
use makepad_web_net::{CrossOriginOpenerPolicy as Coop, Origin};
use makepad_web_types as wt;
use std::{collections::HashMap, sync::Arc};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IsolationMode {
    #[default]
    Auto,
    Process,
    Domain,
    AndroidIsolated,
    InProcess,
}

impl IsolationMode {
    pub fn from_env() -> Result<Self, SiteError> {
        let Some(value) = std::env::var_os("MAKEPAD_WEB_ISOLATION") else { return Ok(Self::Auto) };
        match value.to_string_lossy().trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "process" => Ok(Self::Process),
            "domain" => Ok(Self::Domain),
            "androidisolated" | "android-isolated" => Ok(Self::AndroidIsolated),
            "inprocess" | "in-process" => Ok(Self::InProcess),
            _ => Err(SiteError::InvalidMessage("unknown MAKEPAD_WEB_ISOLATION mode".into())),
        }
    }

    fn resolved(self) -> Result<Self, SiteError> {
        let mode = if self == Self::Auto { Self::from_env()? } else { self };
        Ok(match mode {
            Self::Auto if std::env::consts::OS == "makepados" => Self::Domain,
            Self::Auto if cfg!(target_os = "android") => Self::AndroidIsolated,
            Self::Auto => Self::Process,
            other => other,
        })
    }

    pub fn standalone(self, config: SiteTransportConfig) -> Result<Box<dyn SiteTransport>, SiteError> {
        Ok(match self.resolved()? {
            Self::Process => Box::new(ProcessSiteTransport::standalone(config)?),
            Self::Domain => Box::new(DomainSiteTransport::standalone(config)?),
            Self::AndroidIsolated => Box::new(AndroidIsolatedTransport::standalone(config)?),
            Self::InProcess => Box::new(ThreadSiteTransport::spawn(config, Box::new(wt::FixedTextMeasurer))?),
            Self::Auto => unreachable!(),
        })
    }

    /// Keep the trusted services on the host side of the selected transport.
    pub fn spawn_with_host(self, mut config: SiteTransportConfig, peer: AuthenticatedPeer,
        broker: Arc<CapabilityBroker>, gpu: Arc<dyn wt::gpu_surface::GpuSurfaceBroker>, host: HostTransportServices)
        -> Result<Box<dyn SiteTransport + Sync>, SiteError> {
        config.services.endpoint = crate::site_wire::ServiceEndpoint::Host(Arc::new(host));
        self.spawn(config, peer, broker, gpu)
    }

    pub(crate) fn spawn(self, config: SiteTransportConfig, peer: AuthenticatedPeer,
        broker: Arc<CapabilityBroker>, gpu: Arc<dyn wt::gpu_surface::GpuSurfaceBroker>)
        -> Result<Box<dyn SiteTransport + Sync>, SiteError> {
        Ok(match self.resolved()? {
            Self::Process => Box::new(ProcessSiteTransport::spawn(config, peer, broker, gpu)?),
            Self::Domain => Box::new(DomainSiteTransport::spawn(config, peer, broker, gpu)?),
            Self::AndroidIsolated => Box::new(AndroidIsolatedTransport::spawn(config, peer, broker, gpu)?),
            Self::InProcess => Box::new(ThreadSiteTransport::spawn(config, Box::new(wt::FixedTextMeasurer))?),
            Self::Auto => unreachable!(),
        })
    }
}

/// Names and opener edges are scoped to a single group. Proxy numbers are
/// local to the opening document, never globally routable tab handles.
#[derive(Default)]
pub struct BrowsingContextGroup {
    pub group_id: u64,
    names: HashMap<String, TabHandle>,
    openers: HashMap<TabHandle, (TabHandle, u64)>,
}

impl BrowsingContextGroup {
    pub fn new(group_id: u64) -> Self { Self { group_id, ..Default::default() } }

    pub fn named(&self, name: &str) -> Option<TabHandle> { self.names.get(name).copied() }

    pub fn register(&mut self, opener: TabHandle, popup: TabHandle, proxy: u64, name: &str) {
        if opener == popup { return; }
        self.openers.insert(popup, (opener, proxy));
        if !name.is_empty() && !name.eq_ignore_ascii_case("_blank") {
            self.names.insert(name.to_owned(), popup);
        }
    }

    pub fn opener(&self, popup: TabHandle) -> Option<(TabHandle, u64)> {
        self.openers.get(&popup).copied()
    }

    pub fn popup(&self, opener: TabHandle, proxy: u64) -> Option<TabHandle> {
        self.openers.iter().find_map(|(&tab, &edge)| (edge == (opener, proxy)).then_some(tab))
    }

    pub fn route(&self, source: TabHandle, proxy: u64) -> Option<(TabHandle, u64)> {
        if proxy == 0 { self.opener(source) } else { self.popup(source, proxy).map(|child| (child, 0)) }
    }

    pub fn remove(&mut self, tab: TabHandle) {
        self.names.retain(|_, id| *id != tab);
        self.openers.retain(|id, (opener, _)| *id != tab && *opener != tab);
    }

    pub fn compatible(opener: (&Origin, Coop), popup: (&Origin, Coop)) -> bool {
        match (opener.1, popup.1) {
            (Coop::UnsafeNone | Coop::SameOriginAllowPopups, Coop::UnsafeNone) => true,
            (Coop::NoopenerAllowPopups, _) | (_, Coop::NoopenerAllowPopups) => false,
            (a, b) => a == b && opener.0.same_origin(popup.0),
        }
    }
}
