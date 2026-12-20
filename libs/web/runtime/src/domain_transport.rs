#![forbid(unsafe_code)]
//! Domain endpoints transfer owned slots. The receiving domain cannot choose
//! the sender's identity or acquire any authority from a message field.
use crate::process_transport::{self, Channels, Packet, Port, BULK_THRESHOLD};
use crate::site_wire::{codec::MAX_WIRE_MESSAGE_BYTES, SITE_WIRE_VERSION};
use crate::{AuthenticatedPeer, CapabilityBroker, SiteError, SiteTransportConfig};
use makepad_web_types::gpu_surface::GpuSurfaceBroker;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering};

process_transport::transport!(DomainSiteTransport);

pub struct DomainMessage {
    pub version: u8,
    pub kind: u8,
    pub id: u64,
    pub descriptor: Option<Vec<u8>>,
    pub slot: Vec<u8>,
}

/// A connected capability endpoint, with blocking operations confined to IPC
/// workers. Closing the capability must wake both senders and receivers.
pub trait DomainChannel: Send + Sync {
    fn write(&self, message: DomainMessage) -> Result<(), SiteError>;
    fn read(&self) -> Result<DomainMessage, SiteError>;
    fn close(&self);
}

pub type DomainChannels = (Arc<dyn DomainChannel>, Arc<dyn DomainChannel>);
pub type SpawnDomain = fn(AuthenticatedPeer) -> Result<DomainChannels, SiteError>;
static SPAWN: OnceLock<SpawnDomain> = OnceLock::new();

pub fn install_domain_launcher(spawn: SpawnDomain) -> Result<(), SpawnDomain> { SPAWN.set(spawn) }

struct Endpoint {
    io: Arc<dyn DomainChannel>,
    sent: AtomicU64,
    received: AtomicU64,
}

impl Port for Endpoint {
    fn send(&self, packet: Packet) -> Result<(), SiteError> {
        let descriptor = if packet.bytes.len() > BULK_THRESHOLD {
            Some(process_transport::bulk_header(&packet.bytes, self.sent.fetch_add(1, Ordering::Relaxed))?)
        } else { None };
        self.io.write(DomainMessage { version: SITE_WIRE_VERSION, kind: packet.kind, id: packet.id,
            descriptor, slot: packet.bytes })
    }

    fn receive(&self) -> Result<Packet, SiteError> {
        let msg = self.io.read()?;
        if msg.version != SITE_WIRE_VERSION || msg.slot.len() > MAX_WIRE_MESSAGE_BYTES
            || msg.descriptor.is_some() != (msg.slot.len() > BULK_THRESHOLD) {
            return Err(SiteError::InvalidMessage("domain envelope".into()));
        }
        if let Some(header) = msg.descriptor {
            process_transport::check_bulk(&header, &msg.slot, self.received.fetch_add(1, Ordering::Relaxed))?;
        }
        Ok(Packet { kind: msg.kind, id: msg.id, bytes: msg.slot })
    }

    fn shutdown(&self) { self.io.close(); }
}

fn channels((site, service): DomainChannels) -> Channels {
    let port = |io| Arc::new(Endpoint { io, sent: AtomicU64::new(1), received: AtomicU64::new(1) });
    Channels { site: port(site), service: port(service) }
}

pub fn run_site_domain(endpoints: DomainChannels) -> Result<(), SiteError> {
    process_transport::run_renderer(channels(endpoints), true)
}

#[derive(Default)]
struct Slots {
    // One credit in each direction. A ring slot moves to its consumer in
    // constant time even when it contains an entire display list.
    state: Mutex<(bool, [Option<DomainMessage>; 2])>,
    changed: Condvar,
}

struct Loopback(Arc<Slots>, usize);

impl DomainChannel for Loopback {
    fn write(&self, message: DomainMessage) -> Result<(), SiteError> {
        let mut state = self.0.state.lock().unwrap();
        while !state.0 && state.1[self.1].is_some() { state = self.0.changed.wait(state).unwrap(); }
        if state.0 { return Err(SiteError::Disconnected); }
        state.1[self.1] = Some(message);
        self.0.changed.notify_all();
        Ok(())
    }

    fn read(&self) -> Result<DomainMessage, SiteError> {
        let mut state = self.0.state.lock().unwrap();
        while !state.0 {
            if let Some(msg) = state.1[1 - self.1].take() {
                self.0.changed.notify_all();
                return Ok(msg);
            }
            state = self.0.changed.wait(state).unwrap();
        }
        Err(SiteError::Disconnected)
    }

    fn close(&self) {
        self.0.state.lock().unwrap().0 = true;
        self.0.changed.notify_all();
    }
}

impl Drop for Loopback {
    fn drop(&mut self) { self.close(); }
}

impl DomainSiteTransport {
    pub fn spawn(config: SiteTransportConfig, peer: AuthenticatedPeer, broker: Arc<CapabilityBroker>,
        gpu: Arc<dyn GpuSurfaceBroker>) -> Result<Self, SiteError> {
        let spawn = SPAWN.get().ok_or_else(|| SiteError::Crashed("no protected domain launcher".into()))?;
        process_transport::Endpoint::attach(config, peer, broker, gpu,
            Arc::new(makepad_web_net::TcpTransport::default()), channels(spawn(peer)?), None).map(Self)
    }

    pub fn loopback(config: SiteTransportConfig, peer: AuthenticatedPeer, broker: Arc<CapabilityBroker>,
        gpu: Arc<dyn GpuSurfaceBroker>) -> Result<Self, SiteError> {
        let (host, renderer) = loopback_channels();
        process_transport::loopback(config, peer, broker, gpu, host, renderer).map(Self)
    }

    pub fn disconnect(&self) { self.0.disconnect(); }
}

pub(crate) fn loopback_channels() -> (Channels, Channels) {
    let site = Arc::<Slots>::default();
    let service = Arc::<Slots>::default();
    let ports = |id| channels((Arc::new(Loopback(site.clone(), id)), Arc::new(Loopback(service.clone(), id))));
    (ports(0), ports(1))
}
