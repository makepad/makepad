//! Allocation-free client for MakepadOS named services. The host supplies the
//! caller identity. Supplying another domain's handle never impersonates it.

pub const WHO: u64 = 1;
pub const REGISTER: u64 = 2;
pub const UNREGISTER: u64 = 3;
pub const GRANT: u64 = 4;
pub const REVOKE: u64 = 5;
pub const OPEN: u64 = 6;
pub const SEND: u64 = 7;
pub const REPLY: u64 = 8;
pub const RECV: u64 = 9;
pub const PEEK: u64 = 10;
pub const CHILD: u64 = 11;

pub const OK: i32 = 0;
pub const INVALID: i32 = -1;
pub const EXISTS: i32 = -2;
pub const NOT_FOUND: i32 = -3;
pub const DENIED: i32 = -4;
pub const FULL: i32 = -5;
pub const EXHAUSTED: i32 = -6;
pub const BUSY: i32 = -7;
pub const EMPTY: i32 = -8;
pub const TOO_SMALL: i32 = -9;

pub type Words = [u64; 4];

/// Signature of the native `mkp_service_call` host export.
///
/// # Safety
/// The trusted embedding must provide aligned four-word header and response
/// buffers, readable input and initialized, writable output of the advertised lengths.
/// Writes must be exclusive. The host must respect those bounds, ignore pointers
/// for zero-length byte buffers, and retain no pointer after returning.
pub type RawCall = unsafe extern "C" fn(
    header: *const u64, input: *const u8, len: usize, output: *mut u8,
    capacity: usize, response: *mut u64,
) -> i32;

/// One synchronous, nonblocking call. A native embedding adapts its trusted
/// [`RawCall`] here. A guest transport can marshal the same words and bytes.
pub trait Transport {
    fn call(&mut self, header: &Words, input: &[u8], output: &mut [u8], response: &mut Words) -> i32;
}

impl<F: FnMut(&Words, &[u8], &mut [u8], &mut Words) -> i32> Transport for F {
    fn call(&mut self, header: &Words, input: &[u8], output: &mut [u8], response: &mut Words) -> i32 {
        self(header, input, output, response)
    }
}

/// Identifies one incarnation of a domain. A relaunch has a new identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DomainId(pub u64);

/// Owner's request mailbox, returned by [`Client::register`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Service(pub u64);

/// Per-client grant and reply mailbox, invalid after revocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Route(pub u64);

/// Either endpoint can receive, but only its owner can read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mailbox(u64);

impl From<Service> for Mailbox {
    fn from(service: Service) -> Self { Self(service.0) }
}

impl From<Route> for Mailbox {
    fn from(route: Route) -> Self { Self(route.0) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Metadata {
    pub peer: DomainId,
    pub route: Route,
    pub id: u64,
    pub len: usize,
}

impl Metadata {
    fn decode([peer, route, id, len]: Words) -> Result<Self, Error> {
        if peer == 0 || route == 0 { return Err(Error::Invalid); }
        let len = usize::try_from(len).map_err(|_| Error::Invalid)?;
        Ok(Self { peer: DomainId(peer), route: Route(route), id, len })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Message<'a> {
    pub metadata: Metadata,
    pub payload: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Exists,
    NotFound,
    Denied,
    Full,
    Exhausted,
    Busy,
    Empty,
    /// The head of the queue remains available. Retry with at least `len` bytes.
    TooSmall(Metadata),
}

pub struct Client<T>(T);

impl<T: Transport> Client<T> {
    pub const fn new(transport: T) -> Self { Self(transport) }

    fn call(&mut self, header: Words, input: &[u8], output: &mut [u8]) -> Result<Words, Error> {
        let mut response = [0; 4];
        match self.0.call(&header, input, output, &mut response) {
            OK => Ok(response),
            EXISTS => Err(Error::Exists),
            NOT_FOUND => Err(Error::NotFound),
            DENIED => Err(Error::Denied),
            FULL => Err(Error::Full),
            EXHAUSTED => Err(Error::Exhausted),
            BUSY => Err(Error::Busy),
            EMPTY => Err(Error::Empty),
            TOO_SMALL if header[0] == RECV => Err(Error::TooSmall(Metadata::decode(response)?)),
            _ => Err(Error::Invalid),
        }
    }

    fn identifier(&mut self, header: Words, input: &[u8]) -> Result<u64, Error> {
        let value = self.call(header, input, &mut [])?[0];
        if value == 0 { return Err(Error::Invalid); }
        Ok(value)
    }

    pub fn who(&mut self) -> Result<DomainId, Error> {
        self.identifier([WHO, 0, 0, 0], &[]).map(DomainId)
    }

    /// Resolve a live child of this launcher by its host launch slot.
    /// A slot can be reused. Only this incarnation can receive a grant.
    pub fn child(&mut self, slot: u32) -> Result<DomainId, Error> {
        self.identifier([CHILD, u64::from(slot), 0, 0], &[]).map(DomainId)
    }

    /// Set message and payload byte limits independently for the request queue
    /// and for each granted client's reply queue.
    pub fn register(&mut self, name: &str, messages: usize, bytes: usize) -> Result<Service, Error> {
        self.identifier([REGISTER, messages as u64, bytes as u64, 0], name.as_bytes()).map(Service)
    }

    pub fn unregister(&mut self, service: Service) -> Result<(), Error> {
        self.call([UNREGISTER, service.0, 0, 0], &[], &mut []).map(|_| ())
    }

    pub fn grant(&mut self, service: Service, client: DomainId) -> Result<Route, Error> {
        self.identifier([GRANT, service.0, client.0, 0], &[]).map(Route)
    }

    pub fn revoke(&mut self, service: Service, client: DomainId) -> Result<(), Error> {
        self.call([REVOKE, service.0, client.0, 0], &[], &mut []).map(|_| ())
    }

    /// Resolve a grant for this caller. The service owner must have granted it first.
    pub fn open(&mut self, name: &str) -> Result<Route, Error> {
        self.identifier([OPEN, 0, 0, 0], name.as_bytes()).map(Route)
    }

    /// The application chooses the correlation ID. On Busy or Full the payload
    /// stays with the caller for a later retry.
    pub fn send(&mut self, route: Route, id: u64, payload: &[u8]) -> Result<(), Error> {
        self.call([SEND, route.0, id, 0], payload, &mut []).map(|_| ())
    }

    /// Echo the route and correlation ID of the request, even for deferred replies.
    pub fn reply(&mut self, service: Service, route: Route, id: u64, payload: &[u8]) -> Result<(), Error> {
        self.call([REPLY, service.0, route.0, id], payload, &mut []).map(|_| ())
    }

    /// Observe the front message without reserving or removing it.
    pub fn peek(&mut self, mailbox: impl Into<Mailbox>) -> Result<Metadata, Error> {
        Metadata::decode(self.call([PEEK, mailbox.into().0, 0, 0], &[], &mut [])?)
    }

    /// On success the message borrows only the filled part of the caller's buffer.
    pub fn recv<'a>(&mut self, mailbox: impl Into<Mailbox>, output: &'a mut [u8]) -> Result<Message<'a>, Error> {
        let metadata = Metadata::decode(self.call([RECV, mailbox.into().0, 0, 0], &[], output)?)?;
        let payload = output.get(..metadata.len).ok_or(Error::Invalid)?;
        Ok(Message { metadata, payload })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Mock {
        step: usize,
    }

    impl Transport for Mock {
        fn call(&mut self, header: &Words, input: &[u8], output: &mut [u8], response: &mut Words) -> i32 {
            let (words, payload, result): (Words, &[u8], u64) = match self.step {
                0 => ([1, 0, 0, 0], b"", 17),
                1 => ([2, 8, 4096, 0], "café".as_bytes(), 5),
                2 => ([4, 5, 17, 0], b"", 9),
                3 => ([6, 0, 0, 0], "café".as_bytes(), 9),
                4 => ([7, 9, u64::MAX, 0], b"abc", 0),
                5 => ([10, 5, 0, 0], b"", 0),
                6 | 7 => ([9, 5, 0, 0], b"", 0),
                8 => ([8, 5, 9, u64::MAX], b"abc", 0),
                9 => ([9, 9, 0, 0], b"", 0),
                10 => ([5, 5, 17, 0], b"", 0),
                11 => ([3, 5, 0, 0], b"", 0),
                _ => panic!("unexpected transport call"),
            };
            self.step += 1;
            assert_eq!((*header, input), (words, payload));
            assert_eq!(*response, [0; 4]);
            if matches!(words[0], PEEK | RECV) {
                *response = [17, 9, u64::MAX, 3];
                if words[0] == RECV {
                    if output.len() < 3 { return TOO_SMALL; }
                    output[..3].copy_from_slice(b"abc");
                    return OK;
                }
            } else {
                response[0] = result;
            }
            assert!(output.is_empty());
            OK
        }
    }

    #[test]
    fn wire_round_trip_and_receive_retry() {
        let mut client = Client::new(Mock { step: 0 });
        let me = client.who().unwrap();
        let service = client.register("café", 8, 4096).unwrap();
        let route = client.grant(service, me).unwrap();
        assert_eq!(client.open("café"), Ok(route));
        client.send(route, u64::MAX, b"abc").unwrap();
        let metadata = Metadata { peer: me, route, id: u64::MAX, len: 3 };
        assert_eq!(client.peek(service), Ok(metadata));
        assert_eq!(client.recv(service, &mut [0; 2]), Err(Error::TooSmall(metadata)));
        let mut out = [0xff; 8];
        let request = client.recv(service, &mut out).unwrap();
        assert_eq!(request, Message { metadata, payload: b"abc" });
        client.reply(service, request.metadata.route, request.metadata.id, request.payload).unwrap();
        assert_eq!(out[3..], [0xff; 5]);
        assert_eq!(client.recv(route, &mut out).unwrap().payload, b"abc");
        client.revoke(service, me).unwrap();
        client.unregister(service).unwrap();
        assert_eq!(client.0.step, 12);
    }

    #[test]
    fn errors_are_returned_without_retrying() {
        for (code, error) in [
            (-1, Error::Invalid), (-2, Error::Exists), (-3, Error::NotFound), (-4, Error::Denied),
            (-5, Error::Full), (-6, Error::Exhausted), (-7, Error::Busy), (-8, Error::Empty),
            (100, Error::Invalid),
        ] {
            let mut calls = 0;
            let mut client = Client::new(|_: &Words, _: &[u8], _: &mut [u8], _: &mut Words| {
                calls += 1;
                code
            });
            assert_eq!(client.recv(Route(8), &mut []), Err(error));
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn validates_lengths_and_identities_even_from_a_faulty_transport() {
        for words in [[1, 2, 0, 5], [0, 2, 0, 1], [1, 0, 0, 1], [1, 2, 0, u64::MAX]] {
            let mut client = Client::new(|_: &Words, _: &[u8], _: &mut [u8], response: &mut Words| {
                *response = words;
                OK
            });
            assert_eq!(client.recv(Service(3), &mut [0; 4]), Err(Error::Invalid));
        }
        let mut client = Client::new(|_: &Words, _: &[u8], _: &mut [u8], _: &mut Words| OK);
        assert_eq!(client.who(), Err(Error::Invalid));
        assert_eq!(client.open("echo"), Err(Error::Invalid));
    }
}
