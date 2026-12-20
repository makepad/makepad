//! Camera peers use the same fingerprint-pinned DTLS endpoint as data peers.
//! Keep the call API's relative deadlines and single SRTP key delivery.
#![forbid(unsafe_code)]

use super::{Client, DtlsClose, DtlsEvent, DtlsServer, ServerIdentity, Session};
pub use super::MTU;
pub use crate::srtp::SrtpKeys;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DtlsError {
    Ssl(String),
    Fingerprint,
    NoSrtp,
    Closed,
}

impl From<std::io::Error> for DtlsError {
    fn from(error: std::io::Error) -> Self { Self::Ssl(error.to_string()) }
}

impl From<DtlsClose> for DtlsError {
    fn from(reason: DtlsClose) -> Self {
        match reason {
            DtlsClose::BadPin => Self::Fingerprint,
            DtlsClose::PeerClosed | DtlsClose::Local => Self::Closed,
            other => Self::Ssl(format!("{other:?}")),
        }
    }
}

pub struct Certificate {
    pub der: Vec<u8>,
    pub fingerprint: [u8; 32],
    key: crate::Secret<{ makepad_network::tls::X963_KEY_LEN }>,
}

impl Certificate {
    pub fn generate() -> Result<Self, DtlsError> {
        let mut identity = ServerIdentity::generate()?;
        Ok(Self {
            fingerprint: identity.fingerprint(),
            der: std::mem::take(&mut identity.cert_der),
            key: crate::Secret(identity.key),
        })
    }

    fn identity(&self) -> ServerIdentity {
        ServerIdentity { cert_der: self.der.clone(), key: self.key.0 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Handshaking,
    Connected,
    Closed,
    Failed,
}

pub struct Dtls {
    session: Session,
    started: Instant,
}

impl Dtls {
    pub fn server(cert: &Certificate, remote: [u8; 32]) -> Result<Self, DtlsError> {
        let session = DtlsServer::with_remote_fingerprint(&cert.identity(), remote, 0)?.0;
        Ok(Self { session, started: Instant::now() })
    }

    pub fn client(cert: &Certificate, remote: [u8; 32]) -> Result<Self, DtlsError> {
        let session = Client::with_identity(remote, &cert.identity(), true, 0)?.0;
        Ok(Self { session, started: Instant::now() })
    }

    pub fn state(&self) -> State {
        match self.session.state {
            DtlsEvent::Handshaking => State::Handshaking,
            DtlsEvent::Open => State::Connected,
            DtlsEvent::Closed(DtlsClose::Local | DtlsClose::PeerClosed) => State::Closed,
            DtlsEvent::Closed(_) => State::Failed,
        }
    }

    pub fn receive(&mut self, datagram: &[u8]) -> Result<Option<SrtpKeys>, DtlsError> {
        self.session.receive(datagram, self.started.elapsed().as_millis() as u64)?;
        // Camera peers only exchange SRTP. Retain no DTLS application data.
        self.session.input.clear();
        match self.session.state {
            DtlsEvent::Closed(reason) => Err(reason.into()),
            DtlsEvent::Open if !self.session.srtp => {
                self.session.close();
                Err(DtlsError::NoSrtp)
            }
            DtlsEvent::Open => Ok(self.session.srtp_keys.take()),
            DtlsEvent::Handshaking => Ok(None),
        }
    }

    pub fn transmit(&mut self) -> Vec<Vec<u8>> { self.session.output.drain(..).collect() }

    pub fn next_timeout(&self) -> Option<Duration> {
        self.session.flight.next_timeout().map(|ms| Duration::from_millis(ms).saturating_sub(self.started.elapsed()))
    }

    pub fn timeout(&mut self) -> Result<(), DtlsError> {
        self.session.timeout(self.started.elapsed().as_millis() as u64)?;
        Ok(())
    }

    pub fn close(&mut self) { self.session.close(); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_keys_are_pinned_and_delivered_once() {
        let a = Certificate::generate().unwrap();
        let b = Certificate::generate().unwrap();
        for good in [true, false] {
            let mut client = Dtls::client(&a, b.fingerprint).unwrap();
            let mut server = Dtls::server(&b, if good { a.fingerprint } else { b.fingerprint }).unwrap();
            let mut local = None;
            let mut remote = None;
            let mut refused = false;
            for _ in 0..3 {
                for packet in client.transmit() {
                    match server.receive(&packet) {
                        Ok(Some(keys)) => assert!(remote.replace(keys).is_none()),
                        Ok(None) => (),
                        Err(DtlsError::Fingerprint) => refused = true,
                        Err(other) => panic!("{other:?}"),
                    }
                }
                if refused { break; }
                for packet in server.transmit() {
                    if let Some(keys) = client.receive(&packet).unwrap() { assert!(local.replace(keys).is_none()); }
                }
            }
            if good {
                assert!(local.unwrap().local() == remote.unwrap().remote());
                assert_eq!(server.state(), State::Connected);
                client.close();
                assert_eq!(server.receive(&client.transmit()[0]), Err(DtlsError::Closed));
            } else {
                assert!(refused && remote.is_none() && local.is_none());
            }
        }
    }
}
