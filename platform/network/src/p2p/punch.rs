//! The simultaneous open (hole punching), sans-IO: both sides send small probes to the address the
//! other read out, so each firewall sees the other's packets as answers to its own. Bytes and the
//! time in, datagrams and events out; the caller owns the UDP socket (the same one the reflector
//! saw), so the NAT simulator ([`super::natsim`]) drives this exact code.
//!
//! - **Probes** go to every address known for the peer: the one from its words, and any address a
//!   probe of its arrived from (peer-reflexive, as ICE calls it: a symmetric NAT or a router mapping
//!   shows up as a source the words didn't name). Anyone who knows the tag can name such a source,
//!   so only the [`MAX_LEARNED`] newest that have not acknowledged our nonce are kept, and those
//!   heard on an open path are dropped when it goes quiet: a stream of spoofed probes cannot grow
//!   the list or turn the punch into a reflector. A caller with more addresses than it wants to
//!   probe on every tick gives the rest a shared turn ([`Turn::Shared`]): one of them per tick, in
//!   rotation. A burst first, then about one a second. Probing
//!   never gives up by itself: the two people type each other's words at different moments, so the
//!   caller decides when to stop and what to tell them ([`Punch::state`] carries how long).
//! - **A probe proves nothing**: anyone who saw one can send it again, from anywhere, for as long
//!   as its tag is accepted. So it gets one answer where it came from, an ack and, unless it came
//!   from the open path's peer, our own probe, and changes nothing but the bounded learned
//!   sources: no path, no pace, no sign of the peer. Our probe is what lets a peer that moved ack
//!   us from its new address.
//! - **Open** when the peer acknowledges one of our probes with an ack that proves the pairing's
//!   key ([`Config::key`]) over our nonce and its own: both directions work, and the ack names the
//!   peer's nonce ([`Punch::proven`]). Our nonce is fresh per punch, so an ack of an earlier punch
//!   opens nothing. With a preferred address, an ack from another address waits up to
//!   [`Config::prefer_ms`] from the first ack. A peer nonce proven for the first time is acked
//!   back at once, so the peer holds our proof before anything the layers above send on the path
//!   (a stream that opens on the first ack would otherwise reach a peer that cannot place it yet).
//! - **Keepalives** after that keep the NATs' mappings alive; traffic of the layers above counts
//!   ([`Punch::note_sent`], [`Punch::note_heard`]). A peer silent for [`Config::quiet_ms`] makes the
//!   path quiet, never closed: probing resumes, and the path reopens, possibly from a new address
//!   when the peer's NAT rebound it. With a preferred address the open path stays put until quiet.
//!   Otherwise a new source is probed straight back to follow a rebound within one round trip, and
//!   its ack moves the path. Only the peer can make that ack, but one seen on the wire can be sent
//!   again from elsewhere while this punch runs, so the channel on top still checks the traffic of
//!   a new address before trusting it.
//! - **A new nonce**: once the peer's nonce is proven, a probe under another one (the peer started
//!   over, or an old probe sent again) is probed back even on the open path, so a new nonce can
//!   prove itself by acking ours within a round trip.
//!
//! - **Several tags, and a quiet pace.** A caller whose tag rotates (a reconnect, which must not
//!   hand an observer one handle to follow across networks) sends one tag and accepts a short list
//!   ([`Config::accepting`], [`Punch::set_tags`]): an ack echoes the tag of the probe it answers, so
//!   each side's own rotation never matters to the other. A caller that probes for as long as a
//!   device is wanted can add a third pace ([`Config::idle`]): after `idle_after_ms` without any
//!   sign of the peer, one probe every `idle_interval_ms`, which also keeps the NAT mapping alive.
//!   An ack from the peer returns the pace to the fast one. Without it nothing changes.
//!
//! The wire, version [`VERSION`]: `0xE0 | version | type | tag (8)`, then
//! - a probe (type 1, [`PROBE_LEN`] bytes): `nonce (8)`, the prober's;
//! - an ack (type 2, [`ACK_LEN`] bytes): `echo (8) | nonce (8) | mac (16)`: the nonce of the probe
//!   it answers, the acker's own, and `HMAC-SHA256(key, "punch-ack" | echo | nonce)[..16]`.
//!
//! The first byte keeps it apart from STUN (0..=3) and from the layers above ([`KIND`]). Another
//! version is not understood: its datagrams are not punch datagrams here. The tag names this
//! pairing (both sides derive it from both invites), so stray probes of other pairings are
//! ignored; it is not a secret, but the key is: only the two sides hold it. Nothing here
//! authenticates the peer's device: the channel on top does, and a path that fails that check is
//! the caller's to abandon.

use super::seal::hmac_sha256_parts;
use std::net::SocketAddr;

/// The first byte of every punch datagram.
pub const KIND: u8 = 0xE0;
/// The punch wire's version, its second byte. Version 1 had no version byte and an ack anyone who
/// saw a probe could make; it is not understood.
pub const VERSION: u8 = 2;
const PROBE: u8 = 1;
const ACK: u8 = 2;
const MAC_LEN: usize = 16;
pub const PROBE_LEN: usize = 3 + 8 + 8;
pub const ACK_LEN: usize = 3 + 8 + 8 + 8 + MAC_LEN;

/// How many further tags a [`Config`] accepts.
pub const MAX_ACCEPTED: usize = 4;

/// How many sources learned from probes are kept as targets until one acknowledges our nonce.
/// The words give at most two addresses, and a NAT that rewrites ports adds only a few.
pub const MAX_LEARNED: usize = 4;

/// How often a target is probed while punching or quiet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn {
    /// On every probe tick.
    Every,
    /// One shared-turn target per tick, in rotation.
    Shared,
}

/// The pairing's punch key, known to the two sides only. Its `Debug` shows no bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Key(pub [u8; 32]);

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(..)")
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// This pairing's tag, the one the probes carry.
    pub tag: [u8; 8],
    /// This pairing's key: an ack proves it over both nonces.
    pub key: Key,
    /// Tags besides `tag` that a datagram may carry (the first `accepted_len`).
    pub accepted: [[u8; 8]; MAX_ACCEPTED],
    pub accepted_len: usize,
    /// Probes this often for the first `burst_ms` of punching (and of a quiet path).
    pub burst_interval_ms: u64,
    pub burst_ms: u64,
    /// Then this often, for as long as the caller lets it run.
    pub slow_interval_ms: u64,
    /// How long after first hearing the peer to wait for a preferred address to acknowledge.
    pub prefer_ms: u64,
    /// An open path with nothing sent for this long gets a keepalive probe.
    pub keepalive_ms: u64,
    /// An open path with nothing heard for this long is quiet.
    pub quiet_ms: u64,
    /// Punching for this long (since the burst began, or since a sign of the peer) moves to
    /// `idle_interval_ms`. `u64::MAX` never does.
    pub idle_after_ms: u64,
    pub idle_interval_ms: u64,
}

impl Config {
    pub fn new(tag: [u8; 8], key: Key) -> Config {
        Config {
            tag, key, accepted: [[0; 8]; MAX_ACCEPTED], accepted_len: 0,
            burst_interval_ms: 100, burst_ms: 2_000, slow_interval_ms: 1_000, prefer_ms: 1_500, keepalive_ms: 15_000, quiet_ms: 45_000,
            idle_after_ms: u64::MAX, idle_interval_ms: 1_000,
        }
    }

    /// Also accepts datagrams carrying any of `tags` (the first [`MAX_ACCEPTED`]).
    pub fn accepting(mut self, tags: &[[u8; 8]]) -> Config {
        self.set_accepted(tags);
        self
    }

    /// After `after_ms` of punching with no sign of the peer, probes only every `interval_ms`.
    pub fn idle(mut self, after_ms: u64, interval_ms: u64) -> Config {
        (self.idle_after_ms, self.idle_interval_ms) = (after_ms, interval_ms);
        self
    }

    fn set_accepted(&mut self, tags: &[[u8; 8]]) {
        self.accepted_len = tags.len().min(MAX_ACCEPTED);
        self.accepted[..self.accepted_len].copy_from_slice(&tags[..self.accepted_len]);
    }

    /// Whether a datagram carrying `tag` belongs to this pairing.
    pub fn accepts(&self, tag: &[u8]) -> bool {
        tag == self.tag || self.accepted[..self.accepted_len].iter().any(|t| t == tag)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Probing since `since`, still choosing a path.
    Punching { since: u64 },
    /// Both directions work, to and from `peer`.
    Open { peer: SocketAddr, since: u64 },
    /// It was open to `peer`, but nothing has been heard since `since`; probing again.
    Quiet { peer: SocketAddr, since: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Opened(SocketAddr),
    /// Open again after being quiet; `moved` when the peer's address changed.
    Reopened { peer: SocketAddr, moved: bool },
    Quiet(SocketAddr),
}

/// An ack that proved the pairing's key over our nonce: where it came from, and the nonce of the
/// peer's punch it carried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Proven {
    pub from: SocketAddr,
    pub nonce: [u8; 8],
}

/// A punch datagram as read off the wire. An ack's mac is the punch's to check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Packet {
    Probe { tag: [u8; 8], nonce: [u8; 8] },
    Ack { tag: [u8; 8], echo: [u8; 8], nonce: [u8; 8], mac: [u8; MAC_LEN] },
}

impl Packet {
    /// The datagram, if `bytes` is one of this version.
    pub fn read(bytes: &[u8]) -> Option<Packet> {
        if bytes.len() < 3 || bytes[0] != KIND || bytes[1] != VERSION {
            return None;
        }
        let field = |at: usize| -> [u8; 8] { bytes[at..at + 8].try_into().unwrap() };
        match (bytes[2], bytes.len()) {
            (PROBE, PROBE_LEN) => Some(Packet::Probe { tag: field(3), nonce: field(11) }),
            (ACK, ACK_LEN) => Some(Packet::Ack { tag: field(3), echo: field(11), nonce: field(19), mac: bytes[27..].try_into().unwrap() }),
            _ => None,
        }
    }

    /// The pairing's tag it carries.
    pub fn tag(&self) -> [u8; 8] {
        match self {
            Packet::Probe { tag, .. } | Packet::Ack { tag, .. } => *tag,
        }
    }
}

pub struct Punch {
    config: Config,
    nonce: [u8; 8],
    /// Probed on every tick: the caller's, those that acknowledged our nonce, and the learned.
    targets: Vec<SocketAddr>,
    /// The entries of `targets` learned from a probe that have not acknowledged our nonce, oldest
    /// first, at most [`MAX_LEARNED`].
    learned: Vec<SocketAddr>,
    /// Probed one per tick, in rotation.
    shared: Vec<SocketAddr>,
    shared_next: usize,
    preferred: Option<SocketAddr>,
    held: Option<SocketAddr>,
    /// Arrival of the first ack in this round of path selection.
    first_heard: Option<u64>,
    /// The newest ack that proved the key over our nonce.
    proven: Option<Proven>,
    /// The latest tagged datagram that arrived while no path was open. Diagnostics only.
    heard_unopened: Option<u64>,
    state: State,
    /// When the current burst began (punching, or going quiet).
    burst_from: u64,
    next_probe_at: u64,
    last_sent: u64,
    last_heard: u64,
    /// The next keepalive on an open path after [`Punch::local_changed`], at the burst pace, until
    /// the peer is heard again.
    hurry: Option<u64>,
    /// One-off probes to send at the next poll ([`Punch::probe_once`]).
    once: Vec<SocketAddr>,
}

/// Whether `packet` is a punch datagram of this version (for the caller's demultiplexing).
pub fn is_punch(packet: &[u8]) -> bool {
    Packet::read(packet).is_some()
}

/// The probe a punch with `nonce` sends under `tag`.
pub fn probe(tag: &[u8; 8], nonce: &[u8; 8]) -> Vec<u8> {
    [&[KIND, VERSION, PROBE][..], tag, nonce].concat()
}

/// The ack of a probe that carried `echo`, from a punch with `nonce`, under the pairing's `key`.
fn ack(key: &Key, tag: &[u8; 8], echo: &[u8; 8], nonce: &[u8; 8]) -> Vec<u8> {
    [&[KIND, VERSION, ACK][..], tag, echo, nonce, &ack_mac(key, echo, nonce)].concat()
}

fn ack_mac(key: &Key, echo: &[u8; 8], nonce: &[u8; 8]) -> [u8; MAC_LEN] {
    hmac_sha256_parts(&key.0, &[b"punch-ack", echo, nonce])[..MAC_LEN].try_into().unwrap()
}

/// Compares in time that does not depend on where the bytes differ.
fn same_mac(a: &[u8; MAC_LEN], b: &[u8; MAC_LEN]) -> bool {
    a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

impl Punch {
    /// Starts punching toward `peer` (the address from its words) at `now`. `nonce` is random per
    /// punch (the OS's random source in use); the peer's ack must echo it.
    pub fn new(config: Config, peer: SocketAddr, nonce: [u8; 8], now: u64) -> Punch {
        Punch {
            config,
            nonce,
            targets: vec![peer],
            learned: Vec::new(),
            shared: Vec::new(),
            shared_next: 0,
            preferred: None,
            held: None,
            first_heard: None,
            proven: None,
            heard_unopened: None,
            state: State::Punching { since: now },
            burst_from: now,
            next_probe_at: now,
            last_sent: now,
            last_heard: now,
            hurry: None,
            once: Vec::new(),
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// The newest ack that proved the pairing's key over our nonce, and so the peer's nonce.
    pub fn proven(&self) -> Option<Proven> {
        self.proven
    }

    /// When a datagram under one of our tags last arrived while no path was open, from any
    /// source (proven or not: anyone who saw one can send it again). A counter for the caller's
    /// diagnostics; it selects nothing.
    pub fn heard_unopened(&self) -> Option<u64> {
        self.heard_unopened
    }

    /// The open path's peer address.
    pub fn peer(&self) -> Option<SocketAddr> {
        match self.state {
            State::Open { peer, .. } => Some(peer),
            _ => None,
        }
    }

    /// The targets probed on every tick, including addresses learned from the peer.
    pub fn targets(&self) -> &[SocketAddr] {
        &self.targets
    }

    /// Whether `addr` is a target of either turn.
    pub fn knows(&self, addr: SocketAddr) -> bool {
        self.targets.contains(&addr) || self.shared.contains(&addr)
    }

    /// Adds a target. One already known keeps the more frequent turn.
    pub fn add(&mut self, addr: SocketAddr, turn: Turn) {
        // The caller vouches for it, so it is no longer a learned source that can be pushed out.
        self.learned.retain(|a| *a != addr);
        if self.targets.contains(&addr) {
            return;
        }
        match turn {
            Turn::Every => {
                self.shared.retain(|a| *a != addr);
                self.targets.push(addr);
            }
            Turn::Shared if !self.shared.contains(&addr) => self.shared.push(addr),
            Turn::Shared => {}
        }
    }

    /// A probe of the peer's came from `from`. A shared-turn target answered, so it gets every
    /// tick; an unknown source joins the learned ones, pushing out the oldest when they are full.
    fn learn(&mut self, from: SocketAddr) {
        if self.shared.contains(&from) {
            self.add(from, Turn::Every);
        } else if !self.targets.contains(&from) {
            if self.learned.len() == MAX_LEARNED {
                let oldest = self.learned.remove(0);
                self.targets.retain(|a| *a != oldest);
            }
            self.learned.push(from);
            self.targets.push(from);
        }
    }

    /// Stops probing `addr`, a target the caller added and no longer vouches for. The open path's
    /// peer stays: it proved itself with an ack.
    pub fn remove(&mut self, addr: SocketAddr) {
        if self.peer() == Some(addr) {
            return;
        }
        self.targets.retain(|a| *a != addr);
        self.shared.retain(|a| *a != addr);
        self.learned.retain(|a| *a != addr);
        if self.preferred == Some(addr) {
            self.preferred = None;
        }
        if self.held == Some(addr) {
            self.held = None;
            self.first_heard = None;
        }
    }

    /// A punch still looking starts its burst again now: the caller has news of where the peer
    /// may be. An open path is left as it is.
    pub fn hurry(&mut self, now: u64) {
        if !matches!(self.state, State::Open { .. }) {
            self.burst_from = now;
            self.next_probe_at = now;
        }
    }

    /// Sends one probe to `addr` at the next poll, in any state: the caller has news that the
    /// peer may be there. It selects nothing and leaves the open path's pace alone; only a
    /// verified ack, or the channel on top, moves a path.
    pub fn probe_once(&mut self, addr: SocketAddr) {
        if !self.once.contains(&addr) {
            self.once.push(addr);
        }
    }

    /// Probes `addr` alongside the other targets and gives it priority when choosing a path.
    pub fn prefer(&mut self, addr: SocketAddr) {
        self.add(addr, Turn::Every);
        self.preferred = Some(addr);
    }

    /// Opens the path the layer above saw the peer choose.
    pub fn select(&mut self, addr: SocketAddr, now: u64) -> Option<Event> {
        let event = match self.state {
            State::Punching { .. } => Some(Event::Opened(addr)),
            State::Quiet { peer, .. } => Some(Event::Reopened { peer: addr, moved: peer != addr }),
            State::Open { peer, .. } if peer != addr => Some(Event::Reopened { peer: addr, moved: true }),
            State::Open { .. } => None,
        };
        self.add(addr, Turn::Every);
        self.state = State::Open { peer: addr, since: now };
        self.last_heard = now;
        self.hurry = None;
        self.held = None;
        self.heard_unopened = None;
        event
    }

    fn held_candidate(&self) -> Option<(SocketAddr, u64)> {
        Some((self.held?, self.first_heard?.saturating_add(self.config.prefer_ms)))
    }

    fn probe_interval(&self, now: u64) -> u64 {
        let since = now.saturating_sub(self.burst_from);
        if since < self.config.burst_ms {
            self.config.burst_interval_ms
        } else if since < self.config.idle_after_ms {
            self.config.slow_interval_ms
        } else {
            self.config.idle_interval_ms
        }
    }

    /// This side's own address may have changed: its socket was bound again, or its route out
    /// changed. On an open path a probe goes to the peer at once, and the keepalives keep the burst
    /// pace until the peer is heard again, so the way out from the new place opens and the peer
    /// hears it within a round trip. A punch still looking probes every target at once, at the
    /// burst pace. It selects nothing: only a verified ack, or the channel on top, moves a path.
    pub fn local_changed(&mut self, now: u64) {
        if let State::Open { .. } = self.state {
            self.burst_from = now;
            self.hurry = Some(now);
        } else {
            self.hurry(now);
        }
    }

    /// Replaces the tag the probes carry and the others accepted (a rotation).
    pub fn set_tags(&mut self, tag: [u8; 8], accepted: &[[u8; 8]]) {
        self.config.tag = tag;
        self.config.set_accepted(accepted);
    }

    /// Whether a datagram carrying `tag` belongs to this punch.
    pub fn accepts(&self, tag: &[u8]) -> bool {
        self.config.accepts(tag)
    }

    /// The datagrams due at `now`, as (to, bytes), and any transition due.
    pub fn poll(&mut self, now: u64) -> (Vec<(SocketAddr, Vec<u8>)>, Option<Event>) {
        let mut event = None;
        if let State::Open { peer, .. } = self.state {
            if now.saturating_sub(self.last_heard) >= self.config.quiet_ms {
                self.state = State::Quiet { peer, since: self.last_heard };
                // Sources heard while it was open never acknowledged us: they are not probed.
                for addr in self.learned.drain(..) {
                    self.targets.retain(|a| *a != addr);
                }
                self.held = None;
                self.first_heard = None;
                self.hurry = None;
                self.burst_from = now;
                self.next_probe_at = now;
                event = Some(Event::Quiet(peer));
            }
        } else if let Some((addr, deadline)) = self.held_candidate() {
            if now >= deadline {
                event = self.select(addr, now);
            }
        }
        let mut out = Vec::new();
        match self.state {
            State::Open { peer, .. } => {
                if self.hurry.is_some_and(|at| now >= at) {
                    out.push((peer, probe(&self.config.tag, &self.nonce)));
                    self.last_sent = now;
                    self.hurry = Some(now + self.probe_interval(now).min(self.config.keepalive_ms));
                } else if now.saturating_sub(self.last_sent) >= self.config.keepalive_ms {
                    out.push((peer, probe(&self.config.tag, &self.nonce)));
                    self.last_sent = now;
                }
            }
            State::Punching { .. } | State::Quiet { .. } => {
                if now >= self.next_probe_at {
                    for target in &self.targets {
                        out.push((*target, probe(&self.config.tag, &self.nonce)));
                    }
                    if !self.shared.is_empty() {
                        let target = self.shared[self.shared_next % self.shared.len()];
                        self.shared_next = self.shared_next.wrapping_add(1);
                        out.push((target, probe(&self.config.tag, &self.nonce)));
                    }
                    self.last_sent = now;
                    self.next_probe_at = now + self.probe_interval(now);
                }
            }
        }
        for addr in self.once.drain(..) {
            out.push((addr, probe(&self.config.tag, &self.nonce)));
        }
        (out, event)
    }

    /// When [`Punch::poll`] next has something to do.
    pub fn next_wake(&self) -> u64 {
        if !self.once.is_empty() {
            return 0;
        }
        match self.state {
            State::Open { .. } => (self.last_sent + self.config.keepalive_ms).min(self.last_heard + self.config.quiet_ms)
                .min(self.hurry.unwrap_or(u64::MAX)),
            State::Punching { .. } | State::Quiet { .. } => self.held_candidate().map_or(self.next_probe_at, |(_, deadline)| self.next_probe_at.min(deadline)),
        }
    }

    /// Answers a probe at its source, and considers a path open only after an ack that proves the
    /// pairing's key over our nonce.
    pub fn handle(&mut self, from: SocketAddr, packet: &[u8], now: u64) -> (Vec<(SocketAddr, Vec<u8>)>, Option<Event>) {
        let Some(packet) = Packet::read(packet).filter(|p| self.config.accepts(&p.tag())) else {
            return (Vec::new(), None);
        };
        if !matches!(self.state, State::Open { .. }) {
            self.heard_unopened = Some(now);
        }
        match packet {
            Packet::Probe { tag, nonce } => {
                // It proves nothing, so it gets an answer and changes nothing but the learned
                // sources, which stay bounded.
                self.learn(from);
                // The ack echoes the probe's own tag, whatever hour its sender is in.
                let mut out = vec![(from, ack(&self.config.key, &tag, &nonce, &self.nonce))];
                let new_nonce = self.proven.is_some_and(|p| p.nonce != nonce);
                let probe_back = new_nonce || self.peer() != Some(from);
                if probe_back {
                    out.push((from, probe(&self.config.tag, &self.nonce)));
                }
                (out, None)
            }
            Packet::Ack { tag, echo, nonce, mac } => {
                if echo != self.nonce || !same_mac(&mac, &ack_mac(&self.config.key, &echo, &nonce)) {
                    return (Vec::new(), None);
                }
                // A nonce proven for the first time is acked back at once: the peer then holds
                // our proof before anything we send on top of the path, instead of waiting for
                // our ack of its next probe. A nonce already proven gets nothing, so it ends there.
                let out = match self.proven {
                    Some(p) if p.nonce == nonce => Vec::new(),
                    _ => vec![(from, ack(&self.config.key, &tag, &nonce, &self.nonce))],
                };
                self.proven = Some(Proven { from, nonce });
                // It answered our own probe: no longer a learned source that can be pushed out.
                self.learned.retain(|a| *a != from);
                // A peer that returns after a long silence gets the fast pace back at once.
                if !matches!(self.state, State::Open { .. }) && now.saturating_sub(self.burst_from) >= self.config.idle_after_ms {
                    self.burst_from = now;
                    self.next_probe_at = now;
                }
                self.first_heard.get_or_insert(now);
                let event = match self.peer() {
                    Some(peer) if peer == from => {
                        self.last_heard = now;
                        self.hurry = None;
                        None
                    }
                    Some(_) if self.preferred.is_some() => None,
                    None if self.preferred.is_some_and(|addr| addr != from) => {
                        self.held.get_or_insert(from);
                        None
                    }
                    _ => self.select(from, now),
                };
                (out, event)
            }
        }
    }

    /// The layers above sent a datagram on the open path at `now` (it keeps the NAT mapping alive).
    pub fn note_sent(&mut self, now: u64) {
        self.last_sent = self.last_sent.max(now);
    }

    /// The layers above took a datagram from `from` at `now` that the channel on top authenticated.
    pub fn note_heard(&mut self, from: SocketAddr, now: u64) {
        if self.peer() == Some(from) {
            self.last_heard = self.last_heard.max(now);
            self.hurry = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::discover::{self, Assessment, Found, Hint};
    use super::super::natsim::{LinkConfig, NatConfig, NatId, NatKind, Net, PortAlloc};
    use super::super::reflect::{self, Mapping};
    use super::super::words::{Invite, TEST_COMMITMENT};
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    const REFLECTORS: [Ipv4Addr; 2] = [Ipv4Addr::new(203, 0, 113, 9), Ipv4Addr::new(203, 0, 113, 10)];
    const PUBLICS: [Ipv4Addr; 2] = [Ipv4Addr::new(198, 51, 100, 23), Ipv4Addr::new(192, 0, 2, 7)];
    const KEY: Key = Key([0x6b; 32]);

    struct Side {
        nat: NatId,
        local: SocketAddr,
        query: reflect::Query,
        router_grant: Option<SocketAddrV4>,
        /// What the other person reads from this side's words.
        invite: Option<Invite>,
        words_at: u64,
        punch: Option<Punch>,
        opened_at: Option<u64>,
        events: Vec<Event>,
    }

    impl Side {
        fn write_words(&mut self, now: u64) {
            let reflection = self.query.result();
            let reflected = reflection.mapped().map(|addr| {
                let SocketAddr::V4(addr) = addr else { unreachable!("IPv4 simulator") };
                (addr, reflection.mapping())
            });
            let mut choice = discover::choose(&Found { router: None, reflected });
            if let Some(grant) = self.router_grant {
                choice = choice.with_simulated_grant(grant);
            }
            if let Some(addr) = choice.address {
                let invite = Invite { addr, nat: choice.hint, commit: TEST_COMMITMENT, lan: None };
                self.invite = Some(Invite::from_words(&invite.to_words().join(" ")).unwrap().0);
                self.words_at = now;
            }
        }
    }

    struct World {
        net: Net,
        sides: [Side; 2],
    }

    /// Two people behind NATs of `kinds`; `forwards[i]`: side i's router granted a mapping
    /// (outbound too, as PCP's MAP does).
    fn world(seed: u64, link: LinkConfig, kinds: [NatKind; 2], forwards: [bool; 2]) -> World {
        world_with(seed, link, kinds.map(NatConfig::new), forwards)
    }

    fn world_with(seed: u64, link: LinkConfig, configs: [NatConfig; 2], forwards: [bool; 2]) -> World {
        world_with_modems(seed, link, configs, [None, None], forwards)
    }

    fn world_with_modems(seed: u64, link: LinkConfig, routers: [NatConfig; 2], modems: [Option<NatKind>; 2], forwards: [bool; 2]) -> World {
        let mut net = Net::new(seed, link);
        for reflector in REFLECTORS {
            net.add_host(reflector, None);
        }
        let reflectors: Vec<SocketAddr> = REFLECTORS.iter().map(|ip| SocketAddr::new((*ip).into(), 3478)).collect();
        let privates = [Ipv4Addr::new(10, 77, 0, 2), Ipv4Addr::new(192, 168, 77, 20)];
        let router_outsides = [Ipv4Addr::new(192, 168, 77, 2), Ipv4Addr::new(100, 64, 0, 2)];
        let mut seeds = seed.wrapping_mul(977);
        let sides = [0, 1].map(|i| {
            let nat = if let Some(kind) = modems[i] {
                let mut config = NatConfig::new(kind);
                // Even a cone modem may allocate a different port from the router's grant.
                config.ports = PortAlloc::Sequential;
                let modem = net.add_nat(PUBLICS[i], config);
                net.add_nat_behind(router_outsides[i], modem, routers[i].clone())
            } else {
                net.add_nat(PUBLICS[i], routers[i].clone())
            };
            net.add_host(privates[i], Some(nat));
            let local = SocketAddr::V4(SocketAddrV4::new(privates[i], 51820));
            let router_grant = forwards[i].then(|| {
                let port = 41000 + i as u16;
                net.forward(nat, port, local, true);
                SocketAddrV4::new(net.nat_public(nat), port)
            });
            let query = reflect::Query::new(
                &reflectors,
                reflect::Style::Padded,
                &mut |bytes| {
                    for byte in bytes {
                        seeds = seeds.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                        *byte = (seeds >> 56) as u8;
                    }
                },
                0,
            );
            let mut side = Side { nat, local, query, router_grant, invite: None, words_at: 0, punch: None, opened_at: None, events: Vec::new() };
            side.write_words(net.now());
            side
        });
        World { net, sides }
    }

    impl World {
        /// Runs until `until`; side `i` starts punching once its reflection is in and `starts[i]` has come.
        fn run(&mut self, starts: [u64; 2], until: u64) {
            // The raw punch tests also probe pairings that discovery would decline.
            self.drive(starts, until, false);
        }

        fn assessment(&self) -> Option<Assessment> {
            let [a, b] = &self.sides;
            Some(discover::assess(a.invite.as_ref()?.nat, b.invite.as_ref()?.nat))
        }

        fn drive(&mut self, starts: [u64; 2], until: u64, stop_on_outcome: bool) {
            let tag = [0x5a; 8];
            loop {
                let now = self.net.now();
                // Start punching where both words are known and this side's person has typed them.
                if let Some(verdict) = self.assessment() {
                    if stop_on_outcome && (verdict == Assessment::NotPossible || self.sides.iter().all(|s| s.opened_at.is_some())) {
                        return;
                    }
                    for i in 0..2 {
                        if self.sides[i].punch.is_none() && now >= starts[i] {
                            let peer = self.sides[1 - i].invite.as_ref().unwrap().addr.into();
                            self.sides[i].punch = Some(Punch::new(Config::new(tag, KEY), peer, [i as u8 + 1; 8], now));
                        }
                    }
                }
                for side in &mut self.sides {
                    for (to, bytes) in side.query.poll(now) {
                        self.net.send(side.local, to, bytes);
                    }
                    if let Some(punch) = &mut side.punch {
                        let (out, event) = punch.poll(now);
                        side.events.extend(event);
                        for (to, bytes) in out {
                            self.net.send(side.local, to, bytes);
                        }
                    }
                }
                let wakes = self.sides.iter().flat_map(|s| {
                    let start = if s.punch.is_none() { starts.iter().copied().filter(|t| *t > now).min() } else { None };
                    [s.query.next_wake(), s.punch.as_ref().map(Punch::next_wake), start]
                });
                let next = wakes.flatten().chain(self.net.next_at()).filter(|t| *t > now).min().unwrap_or(until).min(until);
                if now >= until {
                    return;
                }
                for delivery in self.net.advance_to(next) {
                    let now = self.net.now();
                    if REFLECTORS.iter().any(|ip| delivery.to.ip() == std::net::IpAddr::V4(*ip)) {
                        if let Some(answer) = reflect::answer(&delivery.bytes, delivery.from) {
                            self.net.send(delivery.to, delivery.from, answer);
                        }
                        continue;
                    }
                    let side = self.sides.iter_mut().find(|s| s.local == delivery.to).expect("a delivery to a side");
                    if side.query.handle(delivery.from, &delivery.bytes) {
                        if side.query.done() && side.invite.is_none() {
                            side.write_words(now);
                        }
                        continue;
                    }
                    if let Some(punch) = &mut side.punch {
                        let (out, event) = punch.handle(delivery.from, &delivery.bytes, now);
                        if let Some(Event::Opened(_)) = event {
                            side.opened_at = Some(now);
                        }
                        side.events.extend(event);
                        for (to, bytes) in out {
                            self.net.send(side.local, to, bytes);
                        }
                    }
                }
            }
        }
    }

    /// RFC 4787's verdict for a direct path: possible unless a symmetric NAT faces a symmetric or a
    /// port-restricted one, and no router mapping helps.
    fn punchable(kinds: [NatKind; 2], forwards: [bool; 2]) -> bool {
        use NatKind::*;
        forwards[0] || forwards[1] || !matches!((kinds[0], kinds[1]), (Symmetric, Symmetric) | (Symmetric, PortRestricted) | (PortRestricted, Symmetric))
    }

    #[test]
    fn every_nat_pairing_opens_or_honestly_does_not() {
        let link = LinkConfig { latency_ms: 40, jitter_ms: 20, loss_per_mille: 100 };
        for (case, (a, b)) in NatKind::ALL.iter().flat_map(|a| NatKind::ALL.iter().map(move |b| (*a, *b))).enumerate() {
            for forwards in [[false, false], [true, false], [false, true]] {
                let mut world = world(case as u64 + 1, link, [a, b], forwards);
                // B types A's words 20 s after A typed B's.
                world.run([0, 20_000], 80_000);
                let expected = punchable([a, b], forwards);
                for (i, side) in world.sides.iter().enumerate() {
                    let what = format!("{a:?} x {b:?}, router mappings {forwards:?}, side {i}");
                    let want_mapping = if !forwards[i] && [a, b][i] == NatKind::Symmetric { Mapping::DestinationDependent } else { Mapping::EndpointIndependent };
                    assert_eq!(side.query.result().mapping(), want_mapping, "{what}: the reflector's mapping hint");
                    assert_eq!(side.opened_at.is_some(), expected, "{what}: opened {:?}, events {:?}", side.opened_at, side.events);
                    if let Some(at) = side.opened_at {
                        assert!(at >= 20_000 && at < 30_000, "{what}: opens soon after the second person starts, at {at}");
                        assert!(matches!(side.punch.as_ref().unwrap().state(), State::Open { .. }), "{what}: still open at the end");
                    } else {
                        assert!(matches!(side.punch.as_ref().unwrap().state(), State::Punching { .. }), "{what}: still punching, never a false open");
                    }
                }
            }
        }
    }

    #[test]
    fn nested_nat_matrix_uses_the_words_to_assess_and_open() {
        use Hint::{ConeUnknownFiltering as ConeHint, Symmetric as SymmetricHint};
        use NatKind::{PortRestricted as Cone, Symmetric};
        // Router, optional modem, router grant, expected discovery hint. A grant pins even a
        // symmetric inner router's port, but the modem still chooses the public port.
        let stacks = [
            (Cone, None, false, ConeHint),
            (Symmetric, None, false, SymmetricHint),
            (Cone, Some(Cone), false, ConeHint),
            (Cone, Some(Symmetric), false, SymmetricHint),
            (Symmetric, Some(Cone), false, SymmetricHint),
            (Symmetric, Some(Symmetric), false, SymmetricHint),
            (Symmetric, Some(Cone), true, ConeHint),
            (Cone, Some(Symmetric), true, SymmetricHint),
        ];
        let link = LinkConfig { latency_ms: 30, jitter_ms: 10, loss_per_mille: 50 };
        for (i, a) in stacks.into_iter().enumerate() {
            for (j, b) in stacks.into_iter().enumerate() {
                for later in [0, 20_000] {
                    let until = later + 30_000;
                    let case = format!("{a:?} facing {b:?}, second start {later} ms");
                    let mut world = world_with_modems(
                        (i * stacks.len() + j) as u64 + 1, link,
                        [NatConfig::new(a.0), NatConfig::new(b.0)], [a.1, b.1], [a.2, b.2],
                    );
                    world.drive([0, later], until, true);
                    for (index, (side, hint)) in world.sides.iter().zip([a.3, b.3]).enumerate() {
                        let invite = side.invite.as_ref().expect("both sides learned an endpoint");
                        assert_eq!(invite.nat, hint, "{case}: the words describe the composite mapping");
                        assert_eq!(*invite.addr.ip(), PUBLICS[index], "{case}: the words name the internet-facing NAT");
                        assert_eq!(Some(SocketAddr::V4(invite.addr)), side.query.result().mapped(), "{case}: the words carry the outer endpoint");
                        if let Some(inner) = side.router_grant {
                            assert_ne!(invite.addr.port(), inner.port(), "{case}: the modem remapped the router's grant");
                        }
                    }
                    let verdict = world.assessment().unwrap();
                    assert_eq!(verdict, discover::assess(a.3, b.3), "{case}: assess the decoded words");
                    if verdict == Assessment::NotPossible {
                        assert!(world.sides.iter().all(|s| s.punch.is_none()), "{case}: declined before either side probed");
                        assert_eq!(world.net.now(), world.sides[0].words_at.max(world.sides[1].words_at),
                            "{case}: declined as soon as both hints were known");
                        continue;
                    }
                    let opened = world.sides.each_ref().map(|side| side.opened_at);
                    assert_eq!(opened[0].is_some(), opened[1].is_some(), "{case}: both sides agree on the open");
                    if let [Some(at_a), Some(at_b)] = opened {
                        assert!([at_a, at_b].iter().all(|at| (later..=until).contains(at)), "{case}: opened at {opened:?}");
                        assert_open_path_carries_data(&mut world, until, &case);
                    } else {
                        assert_eq!(verdict, Assessment::StillTrying, "{case}: a likely pairing must open within 30 s of the later start");
                        assert_eq!(world.net.now(), until, "{case}: reached the caller's deadline");
                        for side in &world.sides {
                            let punch = side.punch.as_ref().unwrap();
                            assert!(matches!(punch.state(), State::Punching { .. }), "{case}: no false open");
                            assert!((until + 1..=until + punch.config.slow_interval_ms).contains(&punch.next_wake()),
                                "{case}: another retry is scheduled within the probe interval");
                        }
                    }
                }
            }
        }
    }

    fn assert_open_path_carries_data(world: &mut World, until: u64, case: &str) {
        let peers = world.sides.each_ref().map(|side| side.punch.as_ref().unwrap().peer().expect("still open"));
        let mut received = [false; 2];
        let mut retry = reflect::FIRST_RETRY_MS;
        while received != [true; 2] && world.net.now() < until {
            for (i, side) in world.sides.iter().enumerate() {
                if !received[1 - i] {
                    world.net.send(side.local, peers[i], vec![i as u8]);
                }
            }
            let deliveries = world.net.advance_to((world.net.now() + retry).min(until));
            for (i, side) in world.sides.iter().enumerate() {
                received[i] |= deliveries.iter().any(|d| d.to == side.local && d.from == peers[i] && d.bytes == [(1 - i) as u8]);
            }
            retry = (retry * 2).min(reflect::MAX_RETRY_MS);
        }
        assert_eq!(received, [true; 2], "{case}: each side receives application data from its open peer by the deadline");
    }

    #[test]
    fn preferred_private_path_stays_open_when_the_public_mapping_also_answers() {
        let link = LinkConfig { latency_ms: 10, jitter_ms: 0, loss_per_mille: 0 };
        let mut net = Net::new(1, link);
        let mut router = NatConfig::new(NatKind::FullCone);
        router.hairpin = true;
        let nat = net.add_nat(PUBLICS[0], router);
        let private = [2, 3].map(|host| {
            let ip = Ipv4Addr::new(10, 77, 0, host);
            net.add_host(ip, Some(nat));
            SocketAddr::new(ip.into(), 51820)
        });
        let public = [0, 1].map(|i| {
            let port = 41000 + i as u16;
            net.forward(nat, port, private[i], true);
            SocketAddr::new(PUBLICS[0].into(), port)
        });
        let mut punches = [0, 1].map(|i| {
            let mut punch = Punch::new(Config::new([0x5a; 8], KEY), public[1 - i], [i as u8 + 1; 8], 0);
            punch.prefer(private[1 - i]);
            punch
        });

        let mut events = [Vec::new(), Vec::new()];
        let mut public_ack = [false; 2];
        let mut keepalive_ack = [false; 2];
        let first_ack_at = 2 * link.latency_ms;
        let until = first_ack_at + 30_000;
        loop {
            let now = net.now();
            for (i, punch) in punches.iter_mut().enumerate() {
                let (out, event) = punch.poll(now);
                events[i].extend(event);
                if now == 0 {
                    for addr in [public[1 - i], private[1 - i]] {
                        assert!(out.iter().any(|(to, bytes)| *to == addr && matches!(Packet::read(bytes), Some(Packet::Probe { .. }))), "side {i} probes {addr} on its first poll");
                    }
                }
                for (to, bytes) in out {
                    net.send(private[i], to, bytes);
                }
            }
            if now == until {
                break;
            }
            let next = punches.iter().map(Punch::next_wake).chain(net.next_at()).min().unwrap().min(until);
            assert!(next > now, "handling the deliveries and polling both punches advances virtual time");
            for delivery in net.advance_to(next) {
                let i = private.iter().position(|addr| *addr == delivery.to).expect("packet reaches one of the two hosts");
                if matches!(Packet::read(&delivery.bytes), Some(Packet::Ack { .. })) {
                    public_ack[i] |= delivery.from == public[1 - i];
                    keepalive_ack[i] |= delivery.from == private[1 - i] && next >= punches[i].config.keepalive_ms;
                }
                let (out, event) = punches[i].handle(delivery.from, &delivery.bytes, next);
                events[i].extend(event);
                for (to, bytes) in out {
                    net.send(private[i], to, bytes);
                }
            }
        }
        for (i, punch) in punches.iter().enumerate() {
            let peer = private[1 - i];
            assert!(public_ack[i], "side {i} also receives an ack through the public mapping");
            assert_eq!(events[i], [Event::Opened(peer)], "side {i} opens only once, on its preferred address");
            assert_eq!(punch.state(), State::Open { peer, since: first_ack_at }, "side {i} stays open for 30 s from the first private ack");
            assert!(keepalive_ack[i], "side {i} receives a keepalive ack on its private path");
        }
    }

    #[test]
    fn keepalives_hold_the_path_and_a_rebound_peer_is_followed() {
        let link = LinkConfig { latency_ms: 30, jitter_ms: 5, loss_per_mille: 0 };
        // A's NAT lets B's address in on any port (so a rebound B can reach it); B's NAT hands out a
        // new port for every new mapping.
        let mut config_b = NatConfig::new(NatKind::FullCone);
        config_b.ports = super::super::natsim::PortAlloc::Sequential;
        let mut world = world_with(42, link, [NatConfig::new(NatKind::Restricted), config_b], [false, false]);
        world.run([0, 0], 10 * 60_000);
        for (i, side) in world.sides.iter().enumerate() {
            assert_eq!(side.events.len(), 1, "side {i}: opened once and never went quiet over 10 minutes: {:?}", side.events);
            assert!(matches!(side.events[0], Event::Opened(_)), "side {i}: {:?}", side.events);
        }
        // Side B's NAT reboots: its next packets leave from a new port.
        world.net.flush_mappings(world.sides[1].nat);
        let before = world.sides[0].punch.as_ref().unwrap().peer().unwrap();
        let flushed_at = world.net.now();
        world.run([0, 0], flushed_at + 3 * 60_000);
        let after = world.sides[0].punch.as_ref().unwrap().peer();
        assert!(after.is_some() && after != Some(before), "side A follows B to its new address: {before} -> {after:?}, events {:?}", world.sides[0].events);
        assert!(
            world.sides[0].events.iter().any(|e| matches!(e, Event::Reopened { moved: true, .. })),
            "side A reports the move: {:?}",
            world.sides[0].events
        );
        assert!(
            !world.sides[0].events.iter().any(|e| matches!(e, Event::Quiet(_))),
            "followed at B's next keepalive, before the path went quiet: {:?}",
            world.sides[0].events
        );
    }

    #[test]
    fn stray_and_malformed_datagrams_change_nothing() {
        let peer: SocketAddr = "198.51.100.23:51820".parse().unwrap();
        let mut punch = Punch::new(Config::new([1; 8], KEY), peer, [9; 8], 0);
        let (sent, _) = punch.poll(0);
        assert_eq!(sent.len(), 1, "a probe to the words' address at once");
        assert!(punch.poll(50).0.is_empty(), "no probe before the burst interval");
        assert_eq!(punch.poll(100).0.len(), 1, "the burst's next probe");
        let mut forged = ack(&KEY, &[1; 8], &[9; 8], &[3; 8]);
        forged[ACK_LEN - 1] ^= 1;
        for (what, packet) in [
            ("another pairing's ack", ack(&KEY, &[2; 8], &[9; 8], &[3; 8])),
            ("an ack of a nonce not ours", ack(&KEY, &[1; 8], &[8; 8], &[3; 8])),
            ("an ack of our nonce with a forged mac", forged),
            ("an ack of our nonce under another pairing's key", ack(&Key([0x6c; 32]), &[1; 8], &[9; 8], &[3; 8])),
            ("the first version's ack, which anyone who saw our probe could make", [&[KIND, ACK][..], &[1; 8], &[9; 8]].concat()),
            ("a short packet", vec![KIND, VERSION, ACK, 1]),
            ("an unknown type", [&[KIND, VERSION, 7][..], &[1; 8], &[9; 8]].concat()),
        ] {
            assert_eq!(punch.handle(peer, &packet, 120), (Vec::new(), None), "{what}");
            assert!(matches!(punch.state(), State::Punching { .. }) && punch.proven().is_none(), "{what}: still punching, nothing proven");
        }
        let elsewhere: SocketAddr = "192.0.2.50:40000".parse().unwrap();
        let (out, event) = punch.handle(elsewhere, &probe(&[1; 8], &[3; 8]), 130);
        assert_eq!(
            out,
            vec![(elsewhere, ack(&KEY, &[1; 8], &[3; 8], &[9; 8])), (elsewhere, probe(&[1; 8], &[9; 8]))],
            "a probe is answered where it came from, echoing its nonce, and probed back"
        );
        assert_eq!(event, None, "a probe alone doesn't open");
        assert_eq!(punch.targets(), &[peer, elsewhere], "the probe's source is learned (peer-reflexive)");
        let (out, event) = punch.handle(elsewhere, &ack(&KEY, &[1; 8], &[9; 8], &[3; 8]), 140);
        assert_eq!(event, Some(Event::Opened(elsewhere)), "its ack of our nonce opens the path to where it came from");
        assert_eq!(out, vec![(elsewhere, ack(&KEY, &[1; 8], &[3; 8], &[9; 8]))], "and its nonce, proven for the first time, is acked back at once");
        assert_eq!(punch.proven(), Some(Proven { from: elsewhere, nonce: [3; 8] }), "and names the peer's nonce");
        let mut t = 140;
        for _ in 0..100 {
            t = punch.next_wake().max(t + 1);
            punch.poll(t);
        }
        assert!(matches!(punch.state(), State::Quiet { .. }), "a silent peer makes the path quiet, never closed");
        let (sent, _) = punch.poll(punch.next_wake());
        assert_eq!(sent.len(), 2, "quiet: probing every known address again");
    }
    #[test]
    fn a_probe_moves_nothing_and_a_new_nonce_is_probed_back_to_prove_itself() {
        let peer: SocketAddr = "198.51.100.23:51820".parse().unwrap();
        let stranger: SocketAddr = "203.0.113.9:5000".parse().unwrap();
        let mut punch = Punch::new(Config::new([1; 8], KEY), peer, [9; 8], 0);
        let ours = punch.poll(0).0.pop().unwrap().1;
        // Our own probe, sent back at us from a stranger: one answer, and nothing else.
        let (out, event) = punch.handle(stranger, &ours, 10);
        assert_eq!(out, vec![(stranger, ack(&KEY, &[1; 8], &[9; 8], &[9; 8])), (stranger, ours.clone())], "an ack and our probe");
        assert_eq!((event, punch.state(), punch.proven()), (None, State::Punching { since: 0 }, None), "no path and no proven nonce");
        assert_eq!(punch.next_wake(), 100, "nor a change of pace");

        assert_eq!(punch.handle(peer, &ack(&KEY, &[1; 8], &[9; 8], &[4; 8]), 20),
            (vec![(peer, ack(&KEY, &[1; 8], &[4; 8], &[9; 8]))], Some(Event::Opened(peer))), "the peer's ack opens, and is acked back");
        assert_eq!(punch.handle(peer, &ack(&KEY, &[1; 8], &[9; 8], &[4; 8]), 21), (Vec::new(), None),
            "an ack of a nonce already proven gets nothing, so the exchange ends");
        // The peer starts over: its probe under a new nonce is probed back on the open path, and its
        // ack of ours proves the new one.
        assert_eq!(punch.handle(peer, &probe(&[1; 8], &[5; 8]), 25).0, vec![(peer, ack(&KEY, &[1; 8], &[5; 8], &[9; 8])), (peer, ours.clone())],
            "a new nonce gets an ack and our probe");
        assert_eq!(punch.proven(), Some(Proven { from: peer, nonce: [4; 8] }), "and is not taken from a probe");
        assert_eq!(punch.handle(peer, &ack(&KEY, &[1; 8], &[9; 8], &[5; 8]), 30), (vec![(peer, ack(&KEY, &[1; 8], &[5; 8], &[9; 8]))], None),
            "its ack proves it, and is acked back");
        assert_eq!(punch.proven(), Some(Proven { from: peer, nonce: [5; 8] }));
        // On the open path, a probe from a source other than the peer gets our probe too: a peer
        // that moved can only ack us from its new address if we probe it there.
        assert_eq!(punch.handle(stranger, &probe(&[1; 8], &[5; 8]), 35).0, vec![(stranger, ack(&KEY, &[1; 8], &[5; 8], &[9; 8])), (stranger, ours.clone())],
            "an ack and our probe");
        assert_eq!(punch.peer(), Some(peer), "and the path stays");
        // A probe from the peer is no sign of life: with no ack heard, the path goes quiet on time.
        let quiet = loop {
            let t = punch.next_wake();
            let (out, _) = punch.handle(peer, &probe(&[1; 8], &[5; 8]), t);
            assert_eq!(out, vec![(peer, ack(&KEY, &[1; 8], &[5; 8], &[9; 8]))], "on the open path, the peer's probe gets an ack only");
            if let (_, Some(event)) = punch.poll(t) {
                break (event, t);
            }
        };
        assert_eq!(quiet, (Event::Quiet(peer), 30 + Config::new([1; 8], KEY).quiet_ms), "quiet a quiet time after the last ack");
    }

    #[test]
    fn shared_turn_targets_take_one_probe_a_tick_in_rotation_and_learned_sources_stay_bounded() {
        let peer: SocketAddr = "198.51.100.23:51820".parse().unwrap();
        let shared: [SocketAddr; 3] = ["198.51.100.24:1", "198.51.100.25:2", "198.51.100.26:3"].map(|a| a.parse().unwrap());
        let mut punch = Punch::new(Config::new([1; 8], KEY), peer, [9; 8], 0);
        for addr in shared {
            punch.add(addr, Turn::Shared);
        }
        punch.add(peer, Turn::Shared);
        let (mut sent, mut t) = (Vec::new(), 0);
        for _ in 0..3 {
            sent.extend(punch.poll(t).0.into_iter().map(|(to, _)| to));
            t = punch.next_wake();
        }
        let count = |sent: &[SocketAddr], addr| sent.iter().filter(|a| **a == addr).count();
        assert_eq!(count(&sent, peer), 3, "the every-tick target keeps its turn on each of 3 ticks: {sent:?}");
        assert!(shared.iter().all(|a| count(&sent, *a) == 1), "each of 3 shared targets gets exactly one of them: {sent:?}");
        assert!(shared.iter().all(|a| punch.knows(*a)) && punch.targets() == [peer], "shared targets are known, but not every-tick ones");
        punch.handle(shared[1], &probe(&[1; 8], &[3; 8]), t);
        assert_eq!(punch.targets(), &[peer, shared[1]], "a shared target that probed us gets every tick");
        let sent: Vec<_> = punch.poll(t).0.into_iter().map(|(to, _)| to).collect();
        assert!(sent.len() == 3 && sent[..2] == [peer, shared[1]] && [shared[0], shared[2]].contains(&sent[2]),
            "the next tick probes both, and the remaining shared targets take turns: {sent:?}");

        // Anyone who knows the tag can name sources (network.md M4): only the newest few are kept.
        let source = |n: u8| SocketAddr::from(([192, 0, 2, n], 9));
        for n in 1..=6 {
            punch.handle(source(n), &probe(&[1; 8], &[4; 8]), t);
        }
        let learned: Vec<_> = (3..=6).map(source).collect();
        assert_eq!(punch.targets(), [&[peer, shared[1]][..], &learned[..]].concat(), "six probe sources leave the {MAX_LEARNED} newest");
        assert_eq!(punch.handle(source(6), &ack(&KEY, &[1; 8], &[9; 8], &[4; 8]), t).1, Some(Event::Opened(source(6))));
        for n in 7..=8 {
            punch.handle(source(n), &probe(&[1; 8], &[4; 8]), t);
        }
        assert!(punch.targets().contains(&source(6)) && !punch.targets().contains(&source(3)),
            "the source that acknowledged our nonce stays while newer ones push out the oldest: {:?}", punch.targets());
        let (sent, event) = punch.poll(t + Config::new([1; 8], KEY).quiet_ms);
        assert_eq!(event, Some(Event::Quiet(source(6))));
        let sent: Vec<_> = sent.into_iter().map(|(to, _)| to).collect();
        assert!(sent.len() == 4 && sent[..3] == [peer, shared[1], source(6)] && [shared[0], shared[2]].contains(&sent[3]),
            "quiet: the caller's targets and the acknowledged path are probed, no source that never acknowledged: {sent:?}");
    }

    #[test]
    fn a_rotating_tag_is_sent_one_way_and_accepted_in_a_list() {
        let peer: SocketAddr = "198.51.100.23:51820".parse().unwrap();
        let (now_tag, old_tag, next_tag, far_tag) = ([2; 8], [1; 8], [3; 8], [4; 8]);
        let mut punch = Punch::new(Config::new(now_tag, KEY).accepting(&[old_tag, next_tag]), peer, [9; 8], 0);
        assert_eq!(punch.poll(0).0, vec![(peer, probe(&now_tag, &[9; 8]))], "probes carry only the current tag");
        for (tag, accepted) in [(now_tag, true), (old_tag, true), (next_tag, true), (far_tag, false)] {
            let (out, _) = punch.handle(peer, &probe(&tag, &[5; 8]), 10);
            assert_eq!(!out.is_empty(), accepted, "a probe with tag {tag:?}: accepted is {accepted}");
            if accepted {
                assert_eq!(out[0], (peer, ack(&KEY, &tag, &[5; 8], &[9; 8])), "the ack echoes the probe's own tag, whatever hour its sender is in");
            }
        }
        // An ack of our nonce under a neighbouring hour's tag opens, one under a far tag doesn't.
        assert_eq!(punch.handle(peer, &ack(&KEY, &far_tag, &[9; 8], &[5; 8]), 20).1, None, "an ack under an unknown tag is ignored");
        assert_eq!(punch.handle(peer, &ack(&KEY, &old_tag, &[9; 8], &[5; 8]), 30).1, Some(Event::Opened(peer)), "an ack under an accepted tag opens");
        punch.set_tags(next_tag, &[now_tag]);
        assert!(punch.accepts(&now_tag) && punch.accepts(&next_tag) && !punch.accepts(&old_tag), "a rotation replaces both the sent and the accepted tags");
    }

    #[test]
    fn the_idle_pace_follows_the_burst_and_an_ack_of_the_peer_ends_it() {
        let peer: SocketAddr = "198.51.100.23:51820".parse().unwrap();
        let lan: SocketAddr = "10.77.0.20:51820".parse().unwrap();
        let mut punch = Punch::new(Config::new([1; 8], KEY).idle(10_000, 17_000), peer, [9; 8], 0);
        // A preferred address keeps the punch probing after an ack from elsewhere.
        punch.prefer(lan);
        let mut times = Vec::new();
        let mut t = 0;
        while t < 60_000 {
            if !punch.poll(t).0.is_empty() {
                times.push(t);
            }
            t = punch.next_wake().max(t + 1);
        }
        assert!(times.iter().filter(|t| **t < 2_000).count() >= 19, "the burst runs first: {times:?}");
        let slow: Vec<u64> = times.iter().copied().filter(|t| (2_000..10_000).contains(t)).collect();
        assert!(slow.windows(2).all(|w| w[1] - w[0] == 1_000), "then the slow pace until the idle time: {slow:?}");
        let idle: Vec<u64> = times.iter().copied().filter(|t| *t >= 10_000).collect();
        assert!(idle.len() >= 3 && idle.windows(2).all(|w| w[1] - w[0] == 17_000), "then one probe every 17 s: {idle:?}");
        // A probe from the peer is answered at once, but anyone could have sent it: the pace stays.
        let last = *times.last().unwrap();
        assert!(punch.handle(peer, &probe(&[2; 8], &[7; 8]), last + 1_000).0.is_empty(), "a probe under an unknown tag gets nothing");
        assert_eq!(punch.heard_unopened(), None, "nor counts as heard");
        assert_eq!(punch.handle(peer, &probe(&[1; 8], &[7; 8]), last + 1_000).0.len(), 2, "the pair's probe gets an ack and our probe");
        assert_eq!(punch.heard_unopened(), Some(last + 1_000), "a tagged probe on no open path is heard");
        assert_eq!(punch.next_wake(), last + 17_000, "and leaves the idle pace");
        // The peer's ack ends it: the preferred address gets fast probes while it may still answer.
        punch.handle(peer, &ack(&KEY, &[1; 8], &[9; 8], &[7; 8]), last + 2_000);
        assert_eq!(punch.next_wake(), last + 2_000, "an ack brings the next probe at once");
        assert_eq!(punch.poll(last + 2_000).0.len(), 2, "to both targets");
        assert_eq!(punch.next_wake(), last + 2_100, "and the fast pace is back");
    }

    #[test]
    fn a_vouched_target_is_probed_every_tick_until_removed_and_a_hurry_restarts_the_burst() {
        let peer: SocketAddr = "198.51.100.23:51820".parse().unwrap();
        let claimed: SocketAddr = "203.0.113.40:41000".parse().unwrap();
        let mut punch = Punch::new(Config::new([1; 8], KEY).idle(10_000, 17_000), peer, [9; 8], 0);
        punch.add(claimed, Turn::Every);
        let mut at = 0;
        while at < 12_000 { punch.poll(at); at = punch.next_wake().max(at + 1); }
        let (sent, _) = punch.poll(at);
        assert_eq!(sent.iter().map(|(to, _)| *to).collect::<Vec<_>>(), [peer, claimed], "a vouched target gets every tick");
        assert_eq!(punch.next_wake(), at + 17_000, "at the idle pace");
        let at = at + 1;
        punch.hurry(at);
        assert_eq!(punch.next_wake(), at, "a hurry probes at once");
        punch.poll(at);
        assert_eq!(punch.next_wake(), at + 100, "and restarts the burst");
        punch.remove(claimed);
        assert!(!punch.knows(claimed), "a removed target is forgotten");
        let (sent, _) = punch.poll(at + 100);
        assert_eq!(sent.iter().map(|(to, _)| *to).collect::<Vec<_>>(), [peer], "and no longer probed");
        // The open path's peer stays, whoever stops vouching for it.
        punch.add(claimed, Turn::Every);
        punch.handle(claimed, &ack(&KEY, &[1; 8], &[9; 8], &[7; 8]), at + 200);
        assert_eq!(punch.peer(), Some(claimed), "the claimed address answered and was selected");
        punch.remove(claimed);
        assert_eq!(punch.peer(), Some(claimed), "removing the open path's peer leaves it");
        let open = punch.next_wake();
        punch.hurry(open);
        assert_eq!(punch.next_wake(), open, "a hurry leaves an open path's pace alone");
        // A one-off probe goes out once, from an open path, and moves nothing.
        let elsewhere: SocketAddr = "203.0.113.41:41000".parse().unwrap();
        punch.probe_once(elsewhere);
        assert_eq!(punch.next_wake(), 0, "a one-off probe is due at once");
        let (sent, _) = punch.poll(at + 300);
        assert_eq!(sent.iter().filter(|(to, _)| *to == elsewhere).count(), 1, "one probe goes to the noted place");
        assert_eq!(punch.next_wake(), open, "and the open path keeps its pace");
        let (sent, _) = punch.poll(open);
        assert!(!sent.iter().any(|(to, _)| *to == elsewhere), "only once");
        assert_eq!(punch.peer(), Some(claimed), "a one-off probe selects nothing");
    }

    #[test]
    fn a_local_change_probes_the_open_peer_at_once_and_hurries_until_it_is_heard() {
        let peer: SocketAddr = "198.51.100.23:51820".parse().unwrap();
        let mut punch = Punch::new(Config::new([1; 8], KEY), peer, [9; 8], 0);
        punch.handle(peer, &ack(&KEY, &[1; 8], &[9; 8], &[7; 8]), 10);
        assert!(matches!(punch.state(), State::Open { .. }), "the peer's ack opens the path");
        let keepalive = punch.config.keepalive_ms;
        assert_eq!(punch.poll(keepalive).0, [(peer, probe(&[1; 8], &[9; 8]))], "an open path keeps alive at its pace");
        // The socket was bound again at 20 s: the peer hears from the new place at once.
        let t = 20_000;
        punch.local_changed(t);
        assert_eq!(punch.next_wake(), t, "a local change wakes the punch at once");
        let (sent, event) = punch.poll(t);
        assert_eq!((sent, event), (vec![(peer, probe(&[1; 8], &[9; 8]))], None), "one probe to the open peer, and no new path");
        assert_eq!(punch.next_wake(), t + 100, "then the burst pace");
        let mut hurried = 0;
        let mut at = t + 100;
        while at < t + 1_000 {
            hurried += punch.poll(at).0.len();
            at = punch.next_wake();
        }
        assert_eq!(hurried, 9, "a probe every 100 ms while the peer is not heard");
        assert_eq!(punch.peer(), Some(peer), "hurrying moves nothing");
        // The peer's answer ends it, and the keepalive pace is back.
        punch.handle(peer, &ack(&KEY, &[1; 8], &[9; 8], &[7; 8]), at);
        assert_eq!(punch.next_wake(), at - 100 + keepalive, "hearing the peer ends the hurry");
        // So does an authenticated datagram from the layer above.
        punch.local_changed(at + 1);
        punch.poll(at + 1);
        punch.note_heard(peer, at + 2);
        assert_eq!(punch.next_wake(), at + 1 + keepalive, "the channel on top hearing the peer ends it too");
        // A punch still looking goes back to its burst.
        let mut looking = Punch::new(Config::new([1; 8], KEY).idle(10_000, 17_000), peer, [9; 8], 0);
        let mut at = 0;
        while at < 12_000 { looking.poll(at); at = looking.next_wake().max(at + 1); }
        looking.poll(at);
        assert_eq!(looking.next_wake(), at + 17_000, "the looking punch reached its idle pace");
        let at = at + 1;
        looking.local_changed(at);
        assert_eq!(looking.next_wake(), at, "a looking punch probes at once after a local change");
        looking.poll(at);
        assert_eq!(looking.next_wake(), at + 100, "at the burst pace");
    }
}

/// Fuzz target `punch`: a `Punch` that is punching toward one address, fed datagrams that carry
/// no valid ack. The input is records `source u8 | len u8 | datagram (len bytes, cut short at the
/// end)`; the source picks one of five addresses (the words' address, others), so a probe can come
/// from where the words said or from a stranger. Seeds are built here with the module's writers;
/// nothing is read from disk.
///
/// The rule, from `handle`, for each datagram in turn (time moves one millisecond per record):
/// - not a punch datagram (`is_punch` false), or one under a tag the config does not accept, or an
///   ack that does not echo our nonce or whose mac is not the pairing's key's over both nonces:
///   no packets, no event; `state()`, `peer()`, `proven()` and `targets()` are unchanged. The one
///   thing a tagged datagram does while no path is open is set `heard_unopened()` to now (a
///   diagnostic), and it is checked: set by a tagged datagram, otherwise unchanged.
/// - a probe under an accepted tag, from anyone: exactly two packets back to its source (an ack
///   echoing the probe's own tag and nonce, and our probe), no event, no change of `state()`,
///   `peer()` or `proven()`; its source is learned as a target at most (kept when already known;
///   no more than `MAX_LEARNED` beyond the words' address; nothing else added or reordered).
/// - an ack that echoes our nonce under the pairing's key (the input cannot make one without the
///   key: the fuzzer never has it, but a seed or a dictionary entry might): the oracle stops, as
///   that ack may open the path.
///
/// `is_punch` and `Packet::read` never panic on any bytes.
#[cfg(test)]
mod fuzz {
    use super::*;
    use makepad_fuzz::Target;

    const KEY: Key = Key([0x6b; 32]);
    const TAG: [u8; 8] = [1; 8];
    const ACCEPTED: [u8; 8] = [2; 8];
    const NONCE: [u8; 8] = [9; 8];

    fn sources() -> [SocketAddr; 5] {
        ["198.51.100.23:51820", "192.0.2.50:40000", "192.0.2.51:40001", "203.0.113.9:5000", "[2001:db8::5]:6000"].map(|a| a.parse().unwrap())
    }

    fn run(bytes: &[u8]) {
        let _ = is_punch(bytes);
        let _ = Packet::read(bytes);
        let sources = sources();
        let config = Config::new(TAG, KEY).accepting(&[ACCEPTED]);
        let mut punch = Punch::new(config, sources[0], NONCE, 0);
        let mut at = 0;
        let mut now = 100;
        while at + 2 <= bytes.len() {
            let from = sources[bytes[at] as usize % sources.len()];
            let end = (at + 2 + bytes[at + 1] as usize).min(bytes.len());
            let datagram = &bytes[at + 2..end];
            at = end;
            now += 1;

            let (state, peer, proven, targets, heard) = (punch.state(), punch.peer(), punch.proven(), punch.targets().to_vec(), punch.heard_unopened());
            let read = Packet::read(datagram);
            assert_eq!(read.is_some(), is_punch(datagram), "is_punch is Packet::read");
            let tagged = read.filter(|p| config.accepts(&p.tag()));
            if let Some(Packet::Ack { echo, nonce, mac, .. }) = tagged {
                if echo == NONCE && mac == ack_mac(&KEY, &echo, &nonce) {
                    return;
                }
            }
            let (out, event) = punch.handle(from, datagram, now);
            assert_eq!(event, None, "no event without an accepted ack");
            assert_eq!((punch.state(), punch.peer(), punch.proven()), (state, peer, proven), "state, peer and proven are unchanged by {datagram:02x?} from {from}");
            assert_eq!(punch.heard_unopened(), if tagged.is_some() { Some(now) } else { heard }, "heard_unopened is set by a tagged datagram only");
            match tagged {
                Some(Packet::Probe { tag, nonce }) => {
                    assert_eq!(out, vec![(from, ack(&KEY, &tag, &nonce, &NONCE)), (from, probe(&TAG, &NONCE))], "a probe is answered where it came from, and probed back");
                    if targets.contains(&from) {
                        assert_eq!(punch.targets(), &targets[..], "a known source changes no target");
                    } else {
                        assert!(punch.targets().contains(&from) && punch.targets()[0] == sources[0], "a new source is learned, the words' address stays first");
                        assert!(punch.targets().len() <= 1 + MAX_LEARNED, "the learned sources stay bounded: {:?}", punch.targets());
                        assert!(punch.targets().iter().all(|t| *t == from || targets.contains(t)), "nothing but the source is added");
                    }
                }
                _ => {
                    assert!(out.is_empty(), "nothing is sent for {datagram:02x?} from {from}: {out:02x?}");
                    assert_eq!(punch.targets(), &targets[..], "no target changes");
                }
            }
        }
    }

    fn record(source: u8, datagram: &[u8], out: &mut Vec<u8>) {
        out.extend_from_slice(&[source, datagram.len() as u8]);
        out.extend_from_slice(datagram);
    }

    fn seeds(seeds: &mut Vec<Vec<u8>>) {
        let mut forged = ack(&KEY, &TAG, &NONCE, &[3; 8]);
        forged[ACK_LEN - 1] ^= 1;
        let mut wrong_version = probe(&TAG, &[3; 8]);
        wrong_version[1] = VERSION + 1;
        let datagrams: Vec<Vec<u8>> = vec![
            probe(&TAG, &[3; 8]),
            probe(&ACCEPTED, &[4; 8]),
            probe(&[7; 8], &[3; 8]),
            ack(&KEY, &[2; 8], &NONCE, &[3; 8]),
            ack(&KEY, &TAG, &[8; 8], &[3; 8]),
            ack(&Key([0x6c; 32]), &TAG, &NONCE, &[3; 8]),
            forged,
            wrong_version,
            [&[KIND, ACK][..], &[1; 8], &[9; 8]].concat(),
            vec![KIND, VERSION, ACK, 1],
            [&[KIND, VERSION, 7][..], &[1; 8], &[9; 8]].concat(),
            vec![KIND],
            vec![0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42],
        ];
        for (n, datagram) in datagrams.iter().enumerate() {
            let mut seed = Vec::new();
            record(n as u8, datagram, &mut seed);
            seeds.push(seed);
        }
        // A run: probes from every source, then forged acks.
        let mut run = Vec::new();
        for (n, datagram) in datagrams.iter().enumerate() {
            record(n as u8 % 5, datagram, &mut run);
        }
        seeds.push(run);
    }

    static TARGET: Target = Target {
        name: "punch",
        run,
        seeds,
        dict: &[&[KIND, VERSION, PROBE], &[KIND, VERSION, ACK], &[KIND, VERSION], &[1; 8], &[2; 8], &[9; 8]],
        max_len: 1200,
        smoke_execs: 2000,
        ..Target::BASE
    };

    #[test]
    fn fuzz_punch() {
        makepad_fuzz::run(&TARGET, &[])
    }
}
