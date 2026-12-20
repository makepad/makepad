//! Named services in one host. The host authenticates the nonzero domain incarnation
//! on every call and serializes access to the broker. Handles alone convey no rights.
#![forbid(unsafe_code)]

use alloc::{collections::{BTreeMap, VecDeque}, string::String, sync::Arc};

pub type DomainId = u64;
pub type Handle = u64;
pub type SendResult = Result<(), (Error, Arc<[u8]>)>;

/// Each service has one request queue and a separate reply queue for each
/// granted client. Both limits apply independently to each queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub messages: usize,
    pub bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error { Invalid, Exists, NotFound, Denied, Full, Exhausted }

#[derive(Debug)]
pub struct Message {
    pub peer: DomainId,
    /// The grant that carried this request. A reply must use that same route.
    pub route: Handle,
    /// Opaque correlation ID chosen by the client.
    pub id: u64,
    pub payload: Arc<[u8]>,
}

struct Mailbox {
    owner: DomainId,
    /// A service's own handle for requests, its parent service for replies.
    service: Handle,
    limits: Limits,
    bytes: usize,
    queue: VecDeque<Message>,
}

impl Mailbox {
    fn new(owner: DomainId, service: Handle, limits: Limits) -> Self {
        Self { owner, service, limits, bytes: 0, queue: VecDeque::new() }
    }

    fn check(&self, caller: DomainId) -> Result<(), Error> {
        if caller == 0 { return Err(Error::Invalid); }
        if caller != self.owner { return Err(Error::Denied); }
        Ok(())
    }

    fn discard(&mut self, route: Handle) {
        self.queue.retain(|m| {
            if m.route != route { return true; }
            self.bytes -= m.payload.len();
            false
        });
    }
}

#[derive(Default)]
pub struct Broker {
    last: Handle,
    names: BTreeMap<String, Handle>,
    grants: BTreeMap<(Handle, DomainId), Handle>,
    mail: BTreeMap<Handle, Mailbox>,
}

impl Broker {
    pub const fn new() -> Self {
        Self { last: 0, names: BTreeMap::new(), grants: BTreeMap::new(), mail: BTreeMap::new() }
    }

    // Never recycle a service handle or a reply route, even after teardown.
    fn issue(&mut self) -> Result<Handle, Error> {
        self.last = self.last.checked_add(1).ok_or(Error::Exhausted)?;
        Ok(self.last)
    }

    fn service(&self, owner: DomainId, service: Handle) -> Result<&Mailbox, Error> {
        let inbox = self.mail.get(&service).ok_or(Error::NotFound)?;
        inbox.check(owner)?;
        if inbox.service != service { return Err(Error::Denied); }
        Ok(inbox)
    }

    pub fn register(&mut self, owner: DomainId, name: &str, limits: Limits) -> Result<Handle, Error> {
        if owner == 0 || name.is_empty() || name.contains('\0') || limits.messages == 0 || limits.bytes == 0 {
            return Err(Error::Invalid);
        }
        if self.names.contains_key(name) { return Err(Error::Exists); }
        let service = self.issue()?;
        self.mail.insert(service, Mailbox::new(owner, service, limits));
        self.names.insert(name.into(), service);
        Ok(service)
    }

    pub fn unregister(&mut self, owner: DomainId, service: Handle) -> Result<(), Error> {
        self.service(owner, service)?;
        self.names.retain(|_, h| *h != service);
        self.grants.retain(|(s, _), _| *s != service);
        self.mail.retain(|_, inbox| inbox.service != service);
        Ok(())
    }

    pub fn grant(&mut self, owner: DomainId, service: Handle, client: DomainId) -> Result<Handle, Error> {
        if client == 0 { return Err(Error::Invalid); }
        let limits = self.service(owner, service)?.limits;
        if let Some(&route) = self.grants.get(&(service, client)) { return Ok(route); }
        let route = self.issue()?;
        self.mail.insert(route, Mailbox::new(client, service, limits));
        self.grants.insert((service, client), route);
        Ok(route)
    }

    pub fn open(&self, client: DomainId, name: &str) -> Result<Handle, Error> {
        if client == 0 || name.is_empty() || name.contains('\0') { return Err(Error::Invalid); }
        let service = *self.names.get(name).ok_or(Error::NotFound)?;
        self.grants.get(&(service, client)).copied().ok_or(Error::Denied)
    }

    /// Drop both directions. A request already delivered to the owner cannot
    /// be answered on this route, even if the same client is granted access again.
    pub fn revoke(&mut self, owner: DomainId, service: Handle, client: DomainId) -> Result<(), Error> {
        if client == 0 { return Err(Error::Invalid); }
        self.service(owner, service)?;
        let route = self.grants.remove(&(service, client)).ok_or(Error::NotFound)?;
        self.mail.remove(&route);
        self.mail.get_mut(&service).unwrap().discard(route);
        Ok(())
    }

    // Both the owned and borrowed paths validate the route and reserve the
    // queue slot before taking ownership of any payload bytes.
    pub(crate) fn deliver<P: AsRef<[u8]> + Into<Arc<[u8]>>>(
        &mut self, caller: DomainId, service: Option<Handle>, route: Handle, id: u64, payload: P,
    ) -> Result<(), (Error, P)> {
        let destination = self.mail.get(&route).ok_or(Error::NotFound).and_then(|inbox| {
            if route == inbox.service { return Err(Error::Denied); }
            if let Some(service) = service {
                self.service(caller, service)?;
                if inbox.service != service { return Err(Error::Denied); }
                Ok(route)
            } else {
                inbox.check(caller)?;
                Ok(inbox.service)
            }
        });
        let inbox = match destination.and_then(|to| self.mail.get_mut(&to).ok_or(Error::NotFound)) {
            Ok(inbox) => inbox,
            Err(error) => return Err((error, payload)),
        };
        if inbox.queue.len() >= inbox.limits.messages || payload.as_ref().len() > inbox.limits.bytes - inbox.bytes {
            return Err((Error::Full, payload));
        }
        if inbox.queue.try_reserve(1).is_err() { return Err((Error::Exhausted, payload)); }
        let payload = payload.into();
        inbox.bytes += payload.len();
        inbox.queue.push_back(Message { peer: caller, route, id, payload });
        Ok(())
    }

    pub fn send(&mut self, caller: DomainId, handle: Handle, id: u64, payload: Arc<[u8]>) -> SendResult {
        self.deliver(caller, None, handle, id, payload)
    }

    pub fn reply(&mut self, owner: DomainId, service: Handle, route: Handle, id: u64, payload: Arc<[u8]>) -> SendResult {
        self.deliver(owner, Some(service), route, id, payload)
    }

    pub fn peek(&self, caller: DomainId, handle: Handle) -> Result<Option<&Message>, Error> {
        let inbox = self.mail.get(&handle).ok_or(Error::NotFound)?;
        inbox.check(caller)?;
        Ok(inbox.queue.front())
    }

    pub fn recv(&mut self, caller: DomainId, handle: Handle) -> Result<Option<Message>, Error> {
        let inbox = self.mail.get_mut(&handle).ok_or(Error::NotFound)?;
        inbox.check(caller)?;
        let Some(m) = inbox.queue.pop_front() else { return Ok(None) };
        inbox.bytes -= m.payload.len();
        Ok(Some(m))
    }

    /// Called once a domain can no longer make host calls. Remove its owned
    /// services as well as its connections to services that stay alive.
    pub fn exit(&mut self, domain: DomainId) {
        self.grants.retain(|&(service, client), route| {
            if self.mail[&service].owner != domain {
                if client != domain { return true; }
                self.mail.get_mut(&service).unwrap().discard(*route);
            }
            self.mail.remove(route);
            false
        });
        self.names.retain(|_, h| self.mail[h].owner != domain);
        self.mail.retain(|_, inbox| inbox.owner != domain);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: Limits = Limits { messages: 2, bytes: 4 };
    const HOST: DomainId = 41;
    const A: DomainId = 52;
    const B: DomainId = 63;

    fn setup() -> (Broker, Handle, Handle, Handle) {
        let mut b = Broker::new();
        let service = b.register(HOST, "echo", LIMITS).unwrap();
        let a = b.grant(HOST, service, A).unwrap();
        let other = b.grant(HOST, service, B).unwrap();
        (b, service, a, other)
    }

    #[test]
    fn names_need_an_explicit_grant_and_handles_are_bound_to_their_caller() {
        let mut b = Broker::new();
        for name in ["", "a\0b"] {
            assert_eq!(b.register(HOST, name, LIMITS), Err(Error::Invalid));
        }
        assert_eq!(b.register(0, "echo", LIMITS), Err(Error::Invalid));
        assert_eq!(b.register(HOST, "echo", Limits { messages: 0, bytes: 1 }), Err(Error::Invalid));
        assert_eq!(b.register(HOST, "echo", Limits { messages: 1, bytes: 0 }), Err(Error::Invalid));
        let s = b.register(HOST, "echo", LIMITS).unwrap();
        assert_eq!(b.register(A, "echo", LIMITS), Err(Error::Exists));
        assert_eq!(b.open(A, "echo"), Err(Error::Denied));
        assert_eq!(b.grant(A, s, A), Err(Error::Denied));
        assert_eq!(b.grant(HOST, s, 0), Err(Error::Invalid));
        let a = b.grant(HOST, s, A).unwrap();
        assert_eq!(b.grant(HOST, s, A), Ok(a));
        assert_eq!(b.open(A, "echo"), Ok(a));
        assert_eq!(b.open(B, "echo"), Err(Error::Denied));
        assert_eq!(b.grant(A, a, B), Err(Error::Denied));
        assert_eq!(b.revoke(B, s, A), Err(Error::Denied));
        assert_eq!(b.unregister(A, s), Err(Error::Denied));
        assert_eq!(b.send(B, a, 1, Arc::from([])).unwrap_err().0, Error::Denied);
        assert_eq!(b.send(HOST, s, 1, Arc::from([])).unwrap_err().0, Error::Denied);
        assert_eq!(b.peek(B, a).unwrap_err(), Error::Denied);
        assert_eq!(b.recv(A, s).unwrap_err(), Error::Denied);
        assert!(b.recv(HOST, s).unwrap().is_none());
    }

    #[test]
    fn same_id_from_two_clients_routes_independently_without_copying() {
        let (mut b, s, a, other) = setup();
        let buf: Arc<[u8]> = Arc::from([1, 2, 3]);
        b.send(A, a, 7, buf.clone()).unwrap();
        b.send(B, other, 7, Arc::from([4])).unwrap();
        assert!(Arc::ptr_eq(&b.peek(HOST, s).unwrap().unwrap().payload, &buf));
        let first = b.recv(HOST, s).unwrap().unwrap();
        let second = b.recv(HOST, s).unwrap().unwrap();
        assert_eq!((first.peer, first.route, first.id), (A, a, 7));
        assert_eq!((second.peer, second.route, second.id), (B, other, 7));
        let s2 = b.register(HOST, "second", LIMITS).unwrap();
        assert_eq!(b.reply(HOST, s2, a, 7, Arc::from([])).unwrap_err().0, Error::Denied);
        assert_eq!(b.reply(B, s, a, 7, Arc::from([])).unwrap_err().0, Error::Denied);
        assert_eq!(b.reply(HOST, s, s, 7, Arc::from([])).unwrap_err().0, Error::Denied);
        b.reply(HOST, s, first.route, first.id, first.payload).unwrap();
        assert!(b.recv(B, other).unwrap().is_none());
        assert_eq!(b.recv(B, a).unwrap_err(), Error::Denied);
        let response = b.recv(A, a).unwrap().unwrap();
        assert_eq!((response.peer, response.route, response.id), (HOST, a, 7));
        assert!(Arc::ptr_eq(&response.payload, &buf));
    }

    #[test]
    fn bounded_queues_return_the_original_payload_on_full_and_recover_in_order() {
        let (mut b, s, a, other) = setup();
        let buf: Arc<[u8]> = Arc::from([1, 2, 3]);
        b.send(A, a, 1, buf.clone()).unwrap();
        let (e, retry) = b.send(A, a, 2, buf.clone()).unwrap_err();
        assert!(e == Error::Full && Arc::ptr_eq(&buf, &retry));
        let first = b.recv(HOST, s).unwrap().unwrap();
        b.send(A, a, 2, retry).unwrap();
        b.send(A, a, 3, Arc::from([])).unwrap();
        assert_eq!(b.send(B, other, 4, Arc::from([])).unwrap_err().0, Error::Full);
        b.reply(HOST, s, a, first.id, first.payload).unwrap();
        let next = b.recv(HOST, s).unwrap().unwrap();
        let (e, retry) = b.reply(HOST, s, a, next.id, next.payload).unwrap_err();
        assert!(e == Error::Full && Arc::ptr_eq(&buf, &retry));
        assert_eq!(b.recv(HOST, s).unwrap().unwrap().id, 3);
        b.send(B, other, 4, Arc::from([1, 2, 3, 4])).unwrap();
        let req = b.recv(HOST, s).unwrap().unwrap();
        b.reply(HOST, s, req.route, req.id, req.payload).unwrap();
        assert_eq!(b.recv(B, other).unwrap().unwrap().id, 4);
        assert_eq!(b.recv(A, a).unwrap().unwrap().id, 1);
        b.reply(HOST, s, a, next.id, retry).unwrap();
        assert_eq!(b.recv(A, a).unwrap().unwrap().id, 2);
    }

    #[test]
    fn revoke_discards_both_directions_and_regrant_never_resurrects_a_route() {
        let (mut b, s, a, other) = setup();
        let buf: Arc<[u8]> = Arc::from([1, 2, 3]);
        b.send(A, a, 1, buf.clone()).unwrap();
        let first = b.recv(HOST, s).unwrap().unwrap();
        b.reply(HOST, s, first.route, first.id, first.payload).unwrap();
        b.send(A, a, 2, buf.clone()).unwrap();
        b.send(B, other, 3, Arc::from([4])).unwrap();
        b.revoke(HOST, s, A).unwrap();
        assert_eq!(Arc::strong_count(&buf), 1);
        assert_eq!(b.open(A, "echo"), Err(Error::Denied));
        let new = b.grant(HOST, s, A).unwrap();
        assert_ne!(a, new);
        assert_eq!(b.reply(HOST, s, a, 2, Arc::from([])).unwrap_err().0, Error::NotFound);
        assert_eq!(b.send(A, a, 2, Arc::from([])).unwrap_err().0, Error::NotFound);
        assert!(b.recv(A, new).unwrap().is_none());
        b.send(A, new, 4, buf).unwrap();
        assert_eq!(b.recv(HOST, s).unwrap().unwrap().id, 3);
        assert_eq!(b.recv(HOST, s).unwrap().unwrap().id, 4);
    }

    #[test]
    fn exit_removes_owned_services_and_pending_client_messages() {
        let (mut b, s, a, other) = setup();
        let own = b.register(A, "own", LIMITS).unwrap();
        let reverse = b.grant(A, own, HOST).unwrap();
        b.send(A, a, 1, Arc::from([0, 1, 2, 3])).unwrap();
        b.exit(A);
        assert!(b.peek(HOST, s).unwrap().is_none());
        assert_eq!(b.open(HOST, "own"), Err(Error::NotFound));
        assert_eq!(b.open(A, "echo"), Err(Error::Denied));
        assert_eq!(b.recv(HOST, reverse).unwrap_err(), Error::NotFound);
        b.send(B, other, 2, Arc::from([4, 5, 6, 7])).unwrap();
        b.unregister(HOST, s).unwrap();
        let replacement = b.register(HOST, "echo", LIMITS).unwrap();
        assert_ne!(replacement, s);
        assert_eq!(b.open(B, "echo"), Err(Error::Denied));
        assert_eq!(b.recv(B, other).unwrap_err(), Error::NotFound);
        b.exit(HOST);
        let new = b.register(HOST + 1, "echo", LIMITS).unwrap();
        assert_ne!(new, replacement);
        assert_eq!(b.recv(HOST, replacement).unwrap_err(), Error::NotFound);
    }

    #[test]
    fn exhaustion_cannot_alias_an_old_handle() {
        let (mut b, s, a, _) = setup();
        b.last = Handle::MAX;
        assert_eq!(b.grant(HOST, s, 123), Err(Error::Exhausted));
        assert_eq!(b.register(HOST, "another", LIMITS), Err(Error::Exhausted));
        assert_eq!(b.open(A, "echo"), Ok(a));
        assert_eq!(b.open(123, "echo"), Err(Error::Denied));
    }
}
