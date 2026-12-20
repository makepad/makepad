//! One directory per host. Only its lifecycle hooks can issue a principal.
//! Callers can supply a destination or grant recipient, never a sender identity.
#![forbid(unsafe_code)]

use alloc::collections::{BTreeMap, BTreeSet};
use crate::abi::services::{self as wire, Words};
use crate::services::{Broker, DomainId, Error, Limits};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Principal(DomainId);

#[derive(Default)]
pub struct Directory {
    broker: Broker,
    live: BTreeSet<DomainId>,
    children: BTreeMap<(DomainId, u32), DomainId>,
    last: DomainId,
}

impl Directory {
    pub const fn new() -> Self {
        Self { broker: Broker::new(), live: BTreeSet::new(), children: BTreeMap::new(), last: 0 }
    }

    /// Keep the principal in the host's domain or VM record until teardown.
    pub fn connect(&mut self) -> Result<Principal, Error> {
        self.last = self.last.checked_add(1).ok_or(Error::Exhausted)?;
        self.live.insert(self.last);
        Ok(Principal(self.last))
    }

    /// Only the launching principal can resolve one of its own slots.
    pub fn connect_child(&mut self, parent: Principal, slot: u32) -> Result<Principal, Error> {
        if !self.live.contains(&parent.0) { return Err(Error::Denied); }
        if self.children.contains_key(&(parent.0, slot)) { return Err(Error::Exists); }
        let child = self.connect()?;
        self.children.insert((parent.0, slot), child.0);
        Ok(child)
    }

    pub fn disconnect(&mut self, principal: Principal) {
        if self.live.remove(&principal.0) {
            self.children.retain(|&(parent, _), child| parent != principal.0 && *child != principal.0);
            self.broker.exit(principal.0);
        }
    }

    pub fn dispatch(&mut self, principal: Principal, header: &Words, input: &[u8],
                    output: &mut [u8], response: &mut Words) -> i32 {
        *response = [0; 4];
        if !self.live.contains(&principal.0) { return wire::DENIED; }
        self.call(principal.0, *header, input, output, response).unwrap_or_else(|error| match error {
            Error::Invalid => wire::INVALID,
            Error::Exists => wire::EXISTS,
            Error::NotFound => wire::NOT_FOUND,
            Error::Denied => wire::DENIED,
            Error::Full => wire::FULL,
            Error::Exhausted => wire::EXHAUSTED,
        })
    }

    fn call(&mut self, caller: DomainId, header: Words, input: &[u8],
            output: &mut [u8], response: &mut Words) -> Result<i32, Error> {
        let name = || core::str::from_utf8(input).map_err(|_| Error::Invalid);
        let empty = input.is_empty();
        match header {
            [wire::WHO, 0, 0, 0] if empty => response[0] = caller,
            [wire::CHILD, slot, 0, 0] if empty => {
                let slot = u32::try_from(slot).map_err(|_| Error::Invalid)?;
                response[0] = *self.children.get(&(caller, slot)).ok_or(Error::NotFound)?;
            }
            [wire::REGISTER, count, bytes, 0] => {
                let limits = Limits {
                    messages: count.try_into().map_err(|_| Error::Invalid)?,
                    bytes: bytes.try_into().map_err(|_| Error::Invalid)?,
                };
                response[0] = self.broker.register(caller, name()?, limits)?;
            }
            [wire::UNREGISTER, service, 0, 0] if empty => self.broker.unregister(caller, service)?,
            [wire::GRANT, service, client, 0] if empty => {
                if client == 0 { return Err(Error::Invalid); }
                if !self.live.contains(&client) { return Err(Error::NotFound); }
                response[0] = self.broker.grant(caller, service, client)?;
            }
            [wire::REVOKE, service, client, 0] if empty => self.broker.revoke(caller, service, client)?,
            [wire::OPEN, 0, 0, 0] => response[0] = self.broker.open(caller, name()?)?,
            [wire::SEND, route, id, 0] => {
                self.broker.deliver(caller, None, route, id, input).map_err(|(e, _)| e)?;
            }
            [wire::REPLY, service, route, id] => {
                self.broker.deliver(caller, Some(service), route, id, input).map_err(|(e, _)| e)?;
            }
            [op @ (wire::PEEK | wire::RECV), mailbox, 0, 0] if empty => {
                let Some(m) = self.broker.peek(caller, mailbox)? else { return Ok(wire::EMPTY) };
                *response = [m.peer, m.route, m.id, m.payload.len() as u64];
                if op == wire::RECV {
                    let Some(dst) = output.get_mut(..m.payload.len()) else { return Ok(wire::TOO_SMALL) };
                    dst.copy_from_slice(&m.payload);
                    self.broker.recv(caller, mailbox)?;
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(wire::OK)
    }

    /// A VM monitor supplies validated, host-owned buffers. Both start with
    /// four little-endian words. The status travels in the call result.
    pub fn dispatch_guest(&mut self, principal: Principal, request: &[u8], reply: &mut [u8]) -> i32 {
        const SIZE: usize = core::mem::size_of::<Words>();
        let Some((header, input)) = request.split_at_checked(SIZE) else { return wire::INVALID };
        let Some((result, output)) = reply.split_at_mut_checked(SIZE) else { return wire::INVALID };
        let mut words = [0; 4];
        for (word, bytes) in words.iter_mut().zip(header.as_chunks::<8>().0) {
            *word = u64::from_le_bytes(*bytes);
        }
        let mut response = [0; 4];
        let status = self.dispatch(principal, &words, input, output, &mut response);
        for (bytes, word) in result.as_chunks_mut::<8>().0.iter_mut().zip(response) {
            *bytes = word.to_le_bytes();
        }
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire::{Client, Transport};

    fn native(host: &mut Directory, p: Principal) -> Client<impl Transport + '_> {
        Client::new(move |h: &Words, i: &[u8], o: &mut [u8], r: &mut Words| host.dispatch(p, h, i, o, r))
    }

    fn packet(words: Words) -> [u8; 32] {
        let mut bytes = [0; 32];
        for (dst, word) in bytes.chunks_exact_mut(8).zip(words) {
            dst.copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn guest_and_native_exchange_with_short_receive_and_backpressure() {
        let mut host = Directory::new();
        let server = host.connect().unwrap();
        let guest = host.connect().unwrap();
        let mut reply = [0; 36];
        assert_eq!(host.dispatch_guest(guest, &packet([wire::WHO, 0, 0, 0]), &mut reply), wire::OK);
        let id = wire::DomainId(u64::from_le_bytes(reply[..8].try_into().unwrap()));
        let service = native(&mut host, server).register("echo", 1, 4).unwrap();
        let route = native(&mut host, server).grant(service, id).unwrap();
        let mut send = packet([wire::SEND, route.0, 120, 0]).to_vec();
        send.extend_from_slice(b"ping");
        assert_eq!(host.dispatch_guest(guest, &send, &mut reply), wire::OK);
        assert_eq!(host.dispatch_guest(guest, &send, &mut reply), wire::FULL);
        let mut buf = [0; 4];
        let msg = native(&mut host, server).recv(service, &mut buf).unwrap();
        assert_eq!(msg.metadata.peer, id);
        assert_eq!(msg.metadata.id, 120);
        assert_eq!(msg.payload, b"ping");
        native(&mut host, server).reply(service, route, msg.metadata.id, b"pong").unwrap();
        let receive = packet([wire::RECV, route.0, 0, 0]);
        let peer = native(&mut host, server).who().unwrap();
        let meta = packet([peer.0, route.0, 120, 4]);
        assert_eq!(host.dispatch_guest(guest, &receive, &mut reply[..35]), wire::TOO_SMALL);
        assert_eq!(reply[..32], meta);
        let mut client = native(&mut host, guest);
        assert_eq!(client.peek(route).unwrap().len, 4);
        assert_eq!(client.recv(route, &mut []).unwrap_err(), wire::Error::TooSmall(client.peek(route).unwrap()));
        assert_eq!(client.recv(route, &mut buf).unwrap().payload, b"pong");
        assert_eq!(client.peek(route), Err(wire::Error::Empty));
    }

    #[test]
    fn disconnect_revokes_old_calls_and_future_grants_are_impossible() {
        let mut host = Directory::new();
        let server = host.connect().unwrap();
        let service = native(&mut host, server).register("echo", 1, 4).unwrap();
        let future = wire::DomainId(server.0 + 1);
        assert_eq!(native(&mut host, server).grant(service, future), Err(wire::Error::NotFound));
        let client = host.connect().unwrap();
        let id = native(&mut host, client).who().unwrap();
        let route = native(&mut host, server).grant(service, id).unwrap();
        assert_eq!(native(&mut host, client).open("echo"), Ok(route));
        native(&mut host, client).send(route, 0, b"x").unwrap();
        host.disconnect(client);
        let replacement = host.connect().unwrap();
        assert_eq!(native(&mut host, client).who(), Err(wire::Error::Denied));
        assert_eq!(native(&mut host, server).peek(service), Err(wire::Error::Empty));
        assert_eq!(native(&mut host, replacement).open("echo"), Err(wire::Error::Denied));
        assert_eq!(native(&mut host, server).grant(service, id), Err(wire::Error::NotFound));
        host.disconnect(server);
        assert_eq!(native(&mut host, replacement).open("echo"), Err(wire::Error::NotFound));
    }

    #[test]
    fn launch_slots_are_private_and_relaunch_does_not_inherit_grants() {
        let mut host = Directory::new();
        let root = host.connect().unwrap();
        let child = host.connect_child(root, 7).unwrap();
        assert_eq!(host.connect_child(root, 7), Err(Error::Exists));
        let service = native(&mut host, root).register("echo", 2, 8).unwrap();
        let original = native(&mut host, root).child(7).unwrap();
        assert_eq!(native(&mut host, child).who(), Ok(original));
        assert_eq!(native(&mut host, child).child(7), Err(wire::Error::NotFound));
        native(&mut host, root).grant(service, original).unwrap();
        host.disconnect(child);
        assert_eq!(native(&mut host, root).child(7), Err(wire::Error::NotFound));
        let next = host.connect_child(root, 7).unwrap();
        assert_ne!(native(&mut host, root).child(7).unwrap(), original);
        assert_eq!(native(&mut host, next).open("echo"), Err(wire::Error::Denied));
        host.disconnect(root);
        assert_eq!(host.connect_child(root, 8), Err(Error::Denied));
    }

    #[test]
    fn invalid_guest_envelopes_have_no_side_effects() {
        let mut host = Directory::new();
        let domain = host.connect().unwrap();
        let mut reply = [0; 32];
        let mut register = packet([wire::REGISTER, 2, 8, 0]).to_vec();
        register.extend_from_slice(b"echo");
        assert_eq!(host.dispatch_guest(domain, &register[..31], &mut reply), wire::INVALID);
        assert_eq!(host.dispatch_guest(domain, &register, &mut reply[..31]), wire::INVALID);
        register[24] = 1;
        assert_eq!(host.dispatch_guest(domain, &register, &mut reply), wire::INVALID);
        register[24] = 0;
        register[32] = 0xff;
        assert_eq!(host.dispatch_guest(domain, &register, &mut reply), wire::INVALID);
        assert!(native(&mut host, domain).register("echo", 2, 8).is_ok());
    }
}
