#![forbid(unsafe_code)]
//! The Android service receives one ParcelFileDescriptor over Binder. Its
//! connected socket transfers the site pipe, broker pipe and sealed bulk slot.
use crate::{process_transport, AuthenticatedPeer, CapabilityBroker, SiteError, SiteTransportConfig};
use makepad_web_types::gpu_surface::GpuSurfaceBroker;
use std::sync::Arc;

process_transport::transport!(AndroidIsolatedTransport);

#[cfg(target_os = "android")]
pub type BindIsolatedService = fn(std::os::fd::OwnedFd) -> Result<(), SiteError>;

#[cfg(target_os = "android")]
static BIND_SERVICE: std::sync::OnceLock<BindIsolatedService> = std::sync::OnceLock::new();

#[cfg(target_os = "android")]
pub fn install_isolated_service(binder: BindIsolatedService) -> Result<(), BindIsolatedService> {
    BIND_SERVICE.set(binder)
}

/// Only the isolated service's JNI entrypoint may run this.
#[cfg(target_os = "android")]
pub fn run_isolated_service(fd: std::os::fd::OwnedFd) -> Result<(), SiteError> {
    process_transport::run_renderer(process_transport::unix::accept(fd, None)?, true)
}

impl AndroidIsolatedTransport {
    pub fn spawn(config: SiteTransportConfig, peer: AuthenticatedPeer, broker: Arc<CapabilityBroker>,
        gpu: Arc<dyn GpuSurfaceBroker>) -> Result<Self, SiteError> {
        #[cfg(target_os = "android")]
        {
            let bind = BIND_SERVICE.get().ok_or_else(|| SiteError::Crashed("no isolated renderer service".into()))?;
            let (host, fd) = process_transport::unix::prepare(None)?;
            bind(fd)?;
            process_transport::Endpoint::attach(config, peer, broker, gpu,
                Arc::new(makepad_web_net::TcpTransport::default()), host, None).map(Self)
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = (config, peer, broker, gpu);
            Err(SiteError::Crashed("Android renderer requested outside Android".into()))
        }
    }

    /// The receiving end takes ownership through SCM_RIGHTS, even in a host harness.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn loopback(config: SiteTransportConfig, peer: AuthenticatedPeer, broker: Arc<CapabilityBroker>,
        gpu: Arc<dyn GpuSurfaceBroker>) -> Result<Self, SiteError> {
        Self::loopback_with_retirement(config, peer, broker, gpu).map(|(site, _)| site)
    }

    /// The receiver disconnects after both endpoints release all descriptors.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn loopback_with_retirement(config: SiteTransportConfig, peer: AuthenticatedPeer,
        broker: Arc<CapabilityBroker>, gpu: Arc<dyn GpuSurfaceBroker>)
        -> Result<(Self, std::sync::mpsc::Receiver<()>), SiteError> {
        let (lease, retired) = std::sync::mpsc::channel();
        let (host, fd) = process_transport::unix::prepare(Some(lease.clone()))?;
        let renderer = process_transport::unix::accept(fd, Some(lease))?;
        let site = process_transport::loopback(config, peer, broker, gpu, host, renderer)?;
        Ok((Self(site), retired))
    }

    pub fn disconnect(&self) { self.0.disconnect(); }
}
