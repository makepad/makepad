//! The station: scans, chooses a network, connects through `WifiSupplicant` and stays connected.
//! One thread steps it. Every wait has a limit, and nothing here blocks but the radio's own calls.
use super::port::Port;
use super::profiles::{Passphrase, Profile, Profiles};
use super::status::{Connection, NetworkStatus, State};
use makepad_os_net::wifi_mac::{parse_beacon, probe_request, Beacon, Mac};
use makepad_os_net::wifi_wpa::{SupplicantAction, SupplicantState, WifiAkm, WifiError, WifiSupplicant};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::mpsc::Receiver;
use usb_wifi_rtl8822bu::{Channel, Error};

/// Totals since the adapter started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Traffic {
    /// Frames the chip took. Nobody says whether they were on the air.
    pub sent: u64,
    pub crc_errors: u64,
}

/// What the station needs of an adapter whose transmitter works.
pub trait Radio {
    fn now_ms(&self) -> u64;
    fn mac(&self) -> Mac;
    fn traffic(&self) -> Traffic;
    fn tune(&mut self, channel: u8) -> Result<(), Error>;
    fn calibrate(&mut self) -> Result<(), Error>;
    fn enter_scan(&mut self) -> Result<(), Error>;
    fn enter_join(&mut self, bssid: Mac) -> Result<(), Error>;
    /// The access point took the association. Its key handshake, if any, comes next.
    fn enter_connected(&mut self, aid: u16) -> Result<(), Error>;
    fn resume_connected(&mut self) -> Result<(), Error>;
    fn enter_idle(&mut self) -> Result<(), Error>;
    fn transmit(&mut self, mpdu: &[u8]) -> Result<(), Error>;
    fn receive(&mut self, timeout_ms: u32, frame: &mut dyn FnMut(&[u8], Option<i8>)) -> Result<(), Error>;
}

/// 2.4 GHz first: more networks are there. Channel 14 is Japan's alone.
const CHANNELS: [u8; 37] = [
    1, 6, 11, 2, 3, 4, 5, 7, 8, 9, 10, 12, 13, 36, 40, 44, 48, 149, 153, 157, 161, 165, 52, 56, 60, 64, 100, 104, 108, 112,
    116, 120, 124, 128, 132, 136, 140,
];
const ACTIVE_DWELL_MS: u64 = 40;
/// Longer than the usual beacon interval of 102 ms.
const PASSIVE_DWELL_MS: u64 = 120;
/// Between two channels of a scan while connected.
const HOME_DWELL_MS: u64 = 100;
const RETRY_MS: u64 = 250;
/// A connection ends after this long without a sign of its access point.
const SILENCE_MS: u64 = 10_000;
/// Between two questions whether the access point still knows this station's key.
const QUERY_MS: u64 = 1_000;
/// How long the access point has to deny a goodbye that nobody signed, asked every `RETRY_MS`.
const DISPUTE_MS: u64 = 1_000;
/// Even a one-way stream has an answer in this time: the stack asks for its neighbour's address
/// again every five minutes.
const UNANSWERED_MS: u64 = 330_000;
/// More than any place has, unless someone invents them.
const MAX_NETWORKS: usize = 128;
/// Access points forget stations silent for minutes.
const KEEP_ALIVE_MS: u64 = 30_000;
const FIRST_RESCAN_MS: u64 = 5_000;
const LAST_RESCAN_MS: u64 = 60_000;
/// The automatic choice leaves a network alone after a failure, twice as long after each
/// further one. Anyone can fake a refusal, so the first rest is short.
const FIRST_REST_MS: u64 = 5_000;
const LAST_REST_MS: u64 = 60_000;
/// For a passphrase that is refused and never worked.
const LAST_REFUSED_REST_MS: u64 = 600_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Scan,
    Connect { ssid: Vec<u8>, passphrase: Option<Passphrase>, save: bool },
    Disconnect,
    Forget(Vec<u8>),
}

#[derive(Clone)]
struct Network {
    ssid: Vec<u8>,
    bssid: Mac,
    channel: u8,
    rssi: Option<i8>,
    akm: Option<WifiAkm>,
    security: &'static str,
    /// The scan that saw it last.
    round: u32,
    /// The scans that last had its beacon, and its answer to this station's own probe.
    beaconed: u32,
    answered: u32,
}

/// The networks one scan heard, by band: an answer to a probe proves both directions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Heard {
    /// 2.4 GHz, then 5 GHz.
    pub beacons: [usize; 2],
    pub answers: [usize; 2],
}

impl fmt::Display for Heard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ([b2, b5], [a2, a5]) = (self.beacons, self.answers);
        write!(f, "2.4G: {b2} bcn / {a2} probe-resp, 5G: {b5} bcn / {a5} probe-resp")
    }
}

/// The frames of the access point during a join.
#[derive(Default)]
struct JoinFrames {
    beacons: u32,
    probes: u32,
    auth: u32,
    assoc: u32,
    eapol: u32,
}

impl JoinFrames {
    fn count(&mut self, raw: &[u8]) {
        let counter = match raw[0] {
            0x80 => &mut self.beacons,
            0x50 => &mut self.probes,
            0xb0 => &mut self.auth,
            0x10 => &mut self.assoc,
            0x08 | 0x88 => {
                let body = if raw[0] == 0x88 { 26 } else { 24 };
                if raw[1] & 0x40 != 0 || raw.get(body + 6..body + 8) != Some(&[0x88, 0x8e]) { return; }
                &mut self.eapol
            }
            _ => return,
        };
        *counter += 1;
    }
}

/// A network to join, from a request or a profile.
#[derive(Clone)]
struct Wanted {
    ssid: Vec<u8>,
    passphrase: Option<Passphrase>,
    wpa3: bool,
    save: bool,
    automatic: bool,
}

struct Scan {
    next: usize,
    until_ms: u64,
    /// Off the connection's channel, whose access point holds frames back.
    away: bool,
    tuned: bool,
    then: Option<Wanted>,
}

struct Join {
    wanted: Wanted,
    network: Network,
    akm: WifiAkm,
    state: SupplicantState,
    give_up_ms: u64,
    retry_ms: u64,
    /// The management frame to repeat until it is answered.
    last: Vec<u8>,
    frames: JoinFrames,
    /// The adapter's totals before it.
    before: Traffic,
}

struct Link {
    network: Network,
    /// The last frame its key opened, which only the access point can have sent.
    heard_ms: u64,
    proofs: u64,
    /// The last frame with its address, which anyone can write.
    seen_ms: u64,
    probed: bool,
    sent_ms: u64,
    /// The first unicast frame of the stack since `heard_ms`.
    waiting_ms: Option<u64>,
    /// The access point answers `sa_query`: its silence means something.
    answers: bool,
    query_ms: u64,
    /// Until when it has to deny that the connection is over.
    dispute_ms: Option<u64>,
}

#[derive(Default)]
struct Rest {
    until_ms: u64,
    failures: u32,
}

/// What one listening brought in, and the storage its frames pass through. It stays from step to
/// step, so a data frame allocates nothing.
#[derive(Default)]
struct Received {
    bytes: Vec<u8>,
    /// Where in `bytes` each frame ends, and its strength.
    frames: Vec<(usize, Option<i8>)>,
    ethernet: Vec<Vec<u8>>,
}

pub struct Station {
    supplicant: WifiSupplicant,
    received: Received,
    /// The next Ethernet frame for the stack is written here.
    spare: Vec<u8>,
    actions: Vec<SupplicantAction>,
    /// The frame being sent.
    mpdu: Vec<u8>,
    random: Box<dyn FnMut(&mut [u8; 32]) + Send>,
    stack: Receiver<Vec<u8>>,
    pub profiles: Profiles,
    /// `profiles` has something its file does not.
    pub unsaved: bool,
    pub error: Option<String>,
    /// What the last scan heard and where the last join ended, until the log has them. Neither
    /// names a network, an address or a passphrase.
    pub heard: Option<Heard>,
    pub join_end: Option<String>,
    networks: Vec<Network>,
    round: u32,
    scan: Option<Scan>,
    join: Option<Join>,
    link: Option<Link>,
    /// After a requested disconnect only a request connects again.
    held: bool,
    resting: HashMap<Vec<u8>, Rest>,
    /// The names whose passphrase worked since the start.
    proven: HashSet<Vec<u8>>,
    next_scan_ms: Option<u64>,
    rescan_ms: u64,
}

fn security(b: &Beacon<'_>) -> &'static str {
    let psk = b.supports(WifiAkm::Wpa2PskSha1) || b.supports(WifiAkm::Wpa2PskSha256);
    match (b.supports(WifiAkm::Wpa3Sae), psk) {
        (true, true) => "WPA2/WPA3",
        (true, false) => "WPA3",
        (false, true) => "WPA2",
        (false, false) if b.supports(WifiAkm::Open) => "Open",
        // WEP, WPA with TKIP, enterprise and Enhanced Open networks.
        _ => "Unsupported",
    }
}

fn passive(channel: u8) -> bool {
    Channel::twenty(channel).is_none_or(Channel::passive)
}

fn shown(ssid: &[u8]) -> String {
    String::from_utf8_lossy(ssid).into_owned()
}

/// The lowest basic rate is the only one so far.
fn mbps(channel: u8) -> u32 {
    if channel > 14 { 6 } else { 1 }
}

/// Sends, and passes on only what the adapter as a whole suffers from. A lost frame is repeated
/// by whoever waits for its answer.
fn send(radio: &mut impl Radio, frame: &[u8]) -> Result<(), Error> {
    match radio.transmit(frame) {
        Err(Error::PassiveChannel | Error::Frame) => Ok(()),
        sent => sent,
    }
}

impl Station {
    pub fn new(mac: Mac, now_ms: u64, profiles: Profiles, stack: Receiver<Vec<u8>>, random: Box<dyn FnMut(&mut [u8; 32]) + Send>) -> Self {
        Self {
            supplicant: WifiSupplicant::new(mac),
            received: Received::default(),
            spare: Vec::new(),
            actions: Vec::new(),
            mpdu: Vec::new(),
            random,
            stack,
            profiles,
            unsaved: false,
            error: None,
            heard: None,
            join_end: None,
            networks: Vec::new(),
            round: 0,
            scan: None,
            join: None,
            link: None,
            held: false,
            resting: HashMap::new(),
            proven: HashSet::new(),
            next_scan_ms: Some(now_ms),
            rescan_ms: FIRST_RESCAN_MS,
        }
    }

    /// Gives back what outlives the adapter.
    pub fn into_parts(self) -> (Profiles, Receiver<Vec<u8>>, Box<dyn FnMut(&mut [u8; 32]) + Send>) {
        (self.profiles, self.stack, self.random)
    }

    pub fn state(&self) -> State {
        match (&self.join, &self.link, &self.scan) {
            (Some(_), ..) => State::Connecting,
            (_, Some(_), _) => State::Connected,
            (_, _, Some(scan)) if scan.then.is_some() => State::Connecting,
            (_, _, Some(_)) => State::Scanning,
            _ => State::Ready,
        }
    }

    pub fn connection(&self) -> Connection {
        let network = self.join.as_ref().map(|j| &j.network).or(self.link.as_ref().map(|l| &l.network));
        if let Some(n) = network {
            return Connection { ssid: shown(&n.ssid), bssid: Some(n.bssid), channel: Some(n.channel), rssi_dbm: n.rssi };
        }
        let wanted = self.scan.as_ref().and_then(|s| s.then.as_ref());
        Connection { ssid: wanted.map_or(String::new(), |w| shown(&w.ssid)), ..Default::default() }
    }

    /// Strongest first. Hidden networks have no name to show.
    pub fn networks(&self) -> Vec<NetworkStatus> {
        let linked = self.link.as_ref().map(|l| l.network.bssid);
        let mut out: Vec<_> = self
            .networks
            .iter()
            .filter(|n| !n.ssid.is_empty())
            .map(|n| NetworkStatus {
                ssid: shown(&n.ssid),
                bssid: n.bssid,
                channel: n.channel,
                rssi_dbm: n.rssi,
                security: n.security,
                saved: self.profiles.get(&n.ssid).is_some(),
                connected: linked == Some(n.bssid),
            })
            .collect();
        out.sort_by_key(|n| (std::cmp::Reverse(n.connected), std::cmp::Reverse(n.rssi_dbm)));
        out
    }

    pub fn saved_ssids(&self) -> Vec<String> {
        self.profiles.iter().map(|p| shown(&p.ssid)).collect()
    }

    /// Until when the thread may sleep. `None`: the radio listens.
    pub fn idle_until(&self) -> Option<u64> {
        (self.scan.is_none() && self.join.is_none() && self.link.is_none()).then(|| self.next_scan_ms.unwrap_or(u64::MAX))
    }

    pub fn request(&mut self, radio: &mut impl Radio, port: &Port, request: Request) -> Result<(), Error> {
        let now = radio.now_ms();
        match request {
            Request::Scan => {
                if self.join.is_none() && self.scan.is_none() { self.start_scan(radio, None)?; }
                Ok(())
            }
            Request::Connect { ssid, passphrase, save } => {
                let ssid = self.known_name(ssid);
                let linked = self.link.as_ref().is_some_and(|l| l.network.ssid == ssid);
                if linked && passphrase.is_none() { return Ok(()); }
                self.leave(radio, port)?;
                self.held = false;
                self.error = None;
                self.resting.remove(&ssid);
                if passphrase.is_some() { self.proven.remove(&ssid); }
                let saved = self.profiles.get(&ssid).filter(|_| passphrase.is_none());
                let wanted = Wanted {
                    passphrase: passphrase.or_else(|| saved.and_then(|p| p.passphrase.clone())),
                    wpa3: saved.is_some_and(|p| p.wpa3),
                    ssid,
                    save,
                    automatic: false,
                };
                match self.choose(&wanted) {
                    Some((network, akm)) => self.start_join(radio, port, wanted, network, akm),
                    None => self.start_scan(radio, Some(wanted)),
                }
            }
            Request::Disconnect => {
                self.leave(radio, port)?;
                self.held = true;
                self.next_scan_ms = None;
                self.error = None;
                Ok(())
            }
            Request::Forget(ssid) => {
                let ssid = self.known_name(ssid);
                self.unsaved |= self.profiles.forget(&ssid);
                self.resting.remove(&ssid);
                self.proven.remove(&ssid);
                let current = self.join.as_ref().map(|j| &j.network).or(self.link.as_ref().map(|l| &l.network));
                if current.is_some_and(|n| n.ssid == ssid) {
                    self.leave(radio, port)?;
                    self.next_scan_ms = (!self.profiles.is_empty()).then_some(now);
                }
                Ok(())
            }
        }
    }

    /// The bytes of a name as it was shown: names need not be UTF-8.
    fn known_name(&self, ssid: Vec<u8>) -> Vec<u8> {
        let names = || self.networks.iter().map(|n| &n.ssid).chain(self.profiles.iter().map(|p| &p.ssid));
        if names().any(|n| *n == ssid) { return ssid; }
        names().find(|n| shown(n).as_bytes() == ssid).cloned().unwrap_or(ssid)
    }

    /// The strongest access point of the wanted name with the security its profile expects: a
    /// passphrase is never dropped for an open network, nor WPA3 for less. The automatic choice
    /// takes only what the last scan heard: the list still has what just fell silent.
    fn choose(&self, wanted: &Wanted) -> Option<(Network, WifiAkm)> {
        self.networks
            .iter()
            .filter(|n| n.ssid == wanted.ssid && (!wanted.automatic || n.round == self.round))
            .filter_map(|n| n.akm.map(|akm| (n, akm)))
            .filter(|&(_, akm)| wanted.passphrase.is_some() == (akm != WifiAkm::Open) && (!wanted.wpa3 || akm == WifiAkm::Wpa3Sae))
            .max_by_key(|(n, _)| n.rssi)
            .map(|(n, akm)| (n.clone(), akm))
    }

    /// Runs the timers, then listens once if the radio is in use.
    pub fn step(&mut self, radio: &mut impl Radio, port: &Port) -> Result<(), Error> {
        self.timers(radio, port)?;
        let now = radio.now_ms();
        let away = self.scan.as_ref().is_some_and(|s| s.away);
        let mut timeout = match (&self.scan, &self.join) {
            (Some(scan), _) => scan.until_ms.saturating_sub(now).clamp(1, 20) as u32,
            (None, Some(_)) => 10,
            (None, None) if self.link.is_some() => 20,
            _ => return Ok(()),
        };
        if self.link.is_some() && !away && self.send_queued(radio, port)? { timeout = 4; }

        let mut received = std::mem::take(&mut self.received);
        let Received { bytes, frames, ethernet } = &mut received;
        bytes.clear();
        frames.clear();
        radio.receive(timeout, &mut |frame, rssi| {
            bytes.extend_from_slice(frame);
            frames.push((bytes.len(), rssi));
        })?;
        let mut start = 0;
        for &(end, rssi) in frames.iter() {
            self.frame(radio, port, &mut bytes[start..end], rssi, ethernet)?;
            start = end;
        }
        port.deliver(ethernet.drain(..));
        self.received = received;
        Ok(())
    }

    /// Ethernet frames of the stack, as many as leave the receive path its turn. Returns whether
    /// there were any.
    fn send_queued(&mut self, radio: &mut impl Radio, port: &Port) -> Result<bool, Error> {
        let (mut any, mut unicast) = (false, false);
        for _ in 0..8 {
            let Ok(frame) = self.stack.try_recv() else { break };
            any = true;
            unicast |= frame.first().is_some_and(|b| b & 1 == 0);
            let wrapped = self.supplicant.wrap_tx_ethernet_into(&frame, &mut self.mpdu);
            port.recycle(frame);
            match wrapped {
                Ok(()) => send(radio, &self.mpdu)?,
                // The packet numbers of this key are used up: only a new one may follow.
                Err(WifiError::ReplayDetected) => return self.lost(radio, port, "the key is used up").map(|()| false),
                Err(_) => {}
            }
        }
        if any {
            let now = radio.now_ms();
            if let Some(link) = &mut self.link {
                link.sent_ms = now;
                if unicast { link.waiting_ms.get_or_insert(now); }
            }
            port.sent();
        }
        Ok(any)
    }

    fn timers(&mut self, radio: &mut impl Radio, port: &Port) -> Result<(), Error> {
        let now = radio.now_ms();
        if let Some(join) = &mut self.join {
            if now >= join.give_up_ms {
                let (state, akm) = (join.state, join.akm);
                let why = match state {
                    SupplicantState::Authenticating if akm == WifiAkm::Wpa3Sae => "no answer to the passphrase",
                    SupplicantState::HandshakeMsg3 => "wrong passphrase",
                    _ => "the network does not answer",
                };
                return self.failed(radio, why, state == SupplicantState::HandshakeMsg3);
            }
            if now >= join.retry_ms && !join.last.is_empty() {
                join.retry_ms = now + RETRY_MS;
                let frame = join.last.clone();
                send(radio, &frame)?;
            }
        }
        if let Some(link) = &mut self.link {
            let since_heard = now.saturating_sub(link.heard_ms);
            // An access point that does not answer questions is there while it is seen.
            let silent = if link.answers { since_heard } else { since_heard.min(now.saturating_sub(link.seen_ms)) };
            if silent >= SILENCE_MS { return self.lost(radio, port, "connection lost"); }
            if link.dispute_ms.is_some_and(|at| now >= at) { return self.lost(radio, port, "the network ended the connection"); }
            let keyed = link.network.akm != Some(WifiAkm::Open);
            if keyed && link.waiting_ms.is_some_and(|at| now.saturating_sub(at) >= UNANSWERED_MS) {
                return self.lost(radio, port, "the network does not answer");
            }
            let doubtful = since_heard >= SILENCE_MS / 2 || link.dispute_ms.is_some();
            let home = self.scan.as_ref().is_none_or(|s| !s.away);
            if home && doubtful && now >= link.query_ms {
                link.query_ms = now
                    + match link.dispute_ms {
                        Some(_) => RETRY_MS,
                        None if since_heard < SILENCE_MS => QUERY_MS,
                        None => KEEP_ALIVE_MS,
                    };
                if let Some(query) = self.supplicant.sa_query() { send(radio, &query)?; }
            }
            if self.scan.is_none() {
                if silent >= SILENCE_MS / 2 && !link.probed {
                    link.probed = true;
                    let probe = probe_request(radio.mac(), &link.network.ssid, link.network.channel > 14, 0);
                    send(radio, &probe)?;
                }
                if now.saturating_sub(link.sent_ms) >= KEEP_ALIVE_MS {
                    link.sent_ms = now;
                    let null = self.supplicant.power_save(false);
                    send(radio, &null)?;
                }
            }
        }
        if self.scan.as_ref().is_some_and(|s| now >= s.until_ms) { return self.advance_scan(radio, port); }
        if self.idle_until().is_some_and(|at| now >= at) { return self.start_scan(radio, None); }
        Ok(())
    }

    fn start_scan(&mut self, radio: &mut impl Radio, then: Option<Wanted>) -> Result<(), Error> {
        self.round += 1;
        self.next_scan_ms = None;
        if self.link.is_none() { radio.enter_scan()?; }
        self.scan = Some(Scan { next: 0, until_ms: 0, away: false, tuned: false, then });
        Ok(())
    }

    fn advance_scan(&mut self, radio: &mut impl Radio, port: &Port) -> Result<(), Error> {
        let now = radio.now_ms();
        let Some(scan) = &mut self.scan else { return Ok(()) };
        if let (Some(link), true) = (&self.link, scan.away) {
            let home = link.network.channel;
            scan.away = false;
            scan.until_ms = now + HOME_DWELL_MS;
            if let Err(e @ Error::Usb(_)) = radio.tune(home).and_then(|()| radio.resume_connected()) { return Err(e); }
            let null = self.supplicant.power_save(false);
            return send(radio, &null);
        }
        let Some(&channel) = CHANNELS.get(scan.next) else { return self.finish_scan(radio, port) };
        scan.next += 1;
        if self.link.is_some() && !scan.away {
            let null = self.supplicant.power_save(true);
            send(radio, &null)?;
            radio.enter_scan()?;
            scan.away = true;
        }
        match radio.tune(channel) {
            Ok(()) => scan.tuned = true,
            Err(e @ Error::Usb(_)) => return Err(e),
            // No calibration for this channel, or its synthesizer did not lock.
            Err(_) => {
                scan.until_ms = now;
                return Ok(());
            }
        }
        scan.until_ms = radio.now_ms() + if passive(channel) { PASSIVE_DWELL_MS } else { ACTIVE_DWELL_MS };
        if !passive(channel) {
            let five_ghz = channel > 14;
            // A hidden network answers to its name alone.
            if let Some(wanted) = &scan.then { send(radio, &probe_request(radio.mac(), &wanted.ssid, five_ghz, 0))?; }
            send(radio, &probe_request(radio.mac(), &[], five_ghz, 0))?;
        }
        Ok(())
    }

    fn finish_scan(&mut self, radio: &mut impl Radio, port: &Port) -> Result<(), Error> {
        let now = radio.now_ms();
        let Some(scan) = self.scan.take() else { return Ok(()) };
        let linked = self.link.as_ref().map(|l| l.network.bssid);
        let mut heard = Heard::default();
        for n in &self.networks {
            let band = usize::from(n.channel > 14);
            heard.beacons[band] += usize::from(n.beaconed == self.round);
            heard.answers[band] += usize::from(n.answered == self.round);
        }
        self.heard = Some(heard);
        // One missed beacon is no reason to leave the list.
        self.networks.retain(|n| n.round + 1 >= self.round || linked == Some(n.bssid));
        if !scan.tuned { self.error = Some("the radio tuned to no channel".into()); }
        if let Some(wanted) = scan.then {
            if let Some((network, akm)) = self.choose(&wanted) { return self.start_join(radio, port, wanted, network, akm); }
            let why = match self.networks.iter().find(|n| n.ssid == wanted.ssid) {
                None => "the network is not in range",
                Some(n) if n.akm.is_none() => "the network's security is not supported",
                Some(n) if n.akm == Some(WifiAkm::Open) => "the network is open, without a passphrase",
                Some(_) if wanted.passphrase.is_none() => "the network needs a passphrase",
                Some(_) => "the network no longer offers WPA3: enter its passphrase to accept that",
            };
            self.error = Some(why.into());
        }
        if self.link.is_some() { return Ok(()); }
        if !self.held {
            let candidates = self.profiles.iter().filter(|p| self.resting.get(&p.ssid).is_none_or(|rest| now >= rest.until_ms));
            let best = candidates
                .map(|p| Wanted { ssid: p.ssid.clone(), passphrase: p.passphrase.clone(), wpa3: p.wpa3, save: true, automatic: true })
                .filter_map(|wanted| self.choose(&wanted).map(|(network, akm)| (wanted, network, akm)))
                .max_by_key(|(_, network, _)| network.rssi);
            if let Some((wanted, network, akm)) = best { return self.start_join(radio, port, wanted, network, akm); }
        }
        self.rest(now);
        radio.enter_idle()
    }

    /// Without a saved network only a request scans again.
    fn rest(&mut self, now: u64) {
        let look = !self.held && !self.profiles.is_empty();
        self.next_scan_ms = look.then_some(now + self.rescan_ms);
        self.rescan_ms = (self.rescan_ms * 2).min(LAST_RESCAN_MS);
    }

    fn start_join(&mut self, radio: &mut impl Radio, port: &Port, wanted: Wanted, network: Network, akm: WifiAkm) -> Result<(), Error> {
        self.scan = None;
        self.next_scan_ms = None;
        port.set_down();
        let passphrase = wanted.passphrase.as_ref().map_or(&[][..], |p| p.bytes());
        // Its probe is for a caller that does not know the band.
        self.supplicant.connect(&network.ssid, passphrase, network.bssid, akm, &mut self.random);
        let state = self.supplicant.state();
        let (channel, bssid) = (network.channel, network.bssid);
        let probe = probe_request(radio.mac(), &network.ssid, channel > 14, 0);
        self.join = Some(Join { wanted, network, akm, state, give_up_ms: 0, retry_ms: 0, last: Vec::new(), frames: JoinFrames::default(), before: radio.traffic() });
        if state != SupplicantState::Scanning { return self.failed(radio, "the network's name or address is not valid", true); }
        match radio.tune(channel).and_then(|()| radio.calibrate()).and_then(|()| radio.enter_join(bssid)) {
            Ok(()) => {}
            Err(e @ Error::Usb(_)) => return Err(e),
            Err(_) => return self.failed(radio, "the radio did not tune to the network's channel", false),
        }
        let now = radio.now_ms();
        if let Some(join) = &mut self.join {
            join.give_up_ms = now + 2_000;
            join.retry_ms = now + RETRY_MS;
            if !passive(channel) { join.last = probe.clone(); }
        }
        if passive(channel) { Ok(()) } else { send(radio, &probe) }
    }

    fn failed(&mut self, radio: &mut impl Radio, why: &str, refused: bool) -> Result<(), Error> {
        let now = radio.now_ms();
        if let Some(join) = self.join.take() {
            let traffic = radio.traffic();
            let f = &join.frames;
            self.join_end = Some(format!(
                "join {} in {:?} on ch {} ({} dBm): tx={}, rx_bcn={}, rx_probe={}, rx_auth={}, rx_assoc={}, rx_eapol={}, crc_err={} ({why})",
                if join.give_up_ms != 0 && now >= join.give_up_ms { "timed out" } else { "failed" }, join.state, join.network.channel,
                join.network.rssi.map_or("?".into(), |d| d.to_string()), traffic.sent - join.before.sent,
                f.beacons, f.probes, f.auth, f.assoc, f.eapol, traffic.crc_errors - join.before.crc_errors,
            ));
            self.error = Some(format!("{}: {why}", shown(&join.wanted.ssid)));
            let last = if refused && !self.proven.contains(&join.wanted.ssid) { LAST_REFUSED_REST_MS } else { LAST_REST_MS };
            let rest = self.resting.entry(join.wanted.ssid).or_default();
            rest.until_ms = now + (FIRST_REST_MS << rest.failures.min(10)).min(last);
            rest.failures += 1;
            if !join.wanted.automatic { self.rescan_ms = FIRST_RESCAN_MS; }
        }
        let goodbye = self.supplicant.disconnect();
        if let Some(frame) = goodbye { let _ = send(radio, &frame); }
        self.rest(now);
        radio.enter_idle()
    }

    fn connected(&mut self, radio: &mut impl Radio, port: &Port) -> Result<(), Error> {
        let Some(Join { wanted, network, akm, .. }) = self.join.take() else { return Ok(()) };
        if akm == WifiAkm::Open { radio.enter_connected(self.supplicant.aid())?; }
        let now = radio.now_ms();
        if wanted.save {
            self.unsaved |= self.profiles.save(Profile { ssid: wanted.ssid, passphrase: wanted.passphrase, wpa3: akm == WifiAkm::Wpa3Sae });
        }
        self.error = None;
        self.rescan_ms = FIRST_RESCAN_MS;
        self.resting.remove(&network.ssid);
        self.proven.insert(network.ssid.clone());
        // Nothing from before this connection leaves on it.
        while self.stack.try_recv().is_ok() {}
        port.sent();
        port.set_up(radio.mac(), mbps(network.channel));
        self.link = Some(Link {
            network,
            heard_ms: now,
            proofs: self.supplicant.heard(),
            seen_ms: now,
            probed: false,
            sent_ms: now,
            waiting_ms: None,
            answers: false,
            query_ms: now,
            dispute_ms: None,
        });
        Ok(())
    }

    fn lost(&mut self, radio: &mut impl Radio, port: &Port, why: &str) -> Result<(), Error> {
        self.leave(radio, port)?;
        self.error = Some(why.into());
        self.rescan_ms = FIRST_RESCAN_MS;
        // This network again first, or a better one.
        self.next_scan_ms = Some(radio.now_ms());
        Ok(())
    }

    /// Ends whatever goes on.
    fn leave(&mut self, radio: &mut impl Radio, port: &Port) -> Result<(), Error> {
        port.set_down();
        let away = self.scan.take().is_some_and(|s| s.away);
        let active = self.join.take().is_some() | self.link.take().is_some();
        let goodbye = self.supplicant.disconnect();
        if let Some(frame) = goodbye.filter(|_| !away) { send(radio, &frame)?; }
        if active { radio.enter_idle()?; }
        Ok(())
    }

    fn frame(&mut self, radio: &mut impl Radio, port: &Port, raw: &mut [u8], rssi: Option<i8>, ethernet: &mut Vec<Vec<u8>>) -> Result<(), Error> {
        if raw.len() < 24 { return Ok(()); }
        if matches!(raw[0], 0x80 | 0x50) { self.beacon(raw, rssi, raw[0] == 0x50 && raw[4..10] == radio.mac()); }
        let now = radio.now_ms();
        if let Some(join) = self.join.as_mut().filter(|j| raw[10..16] == j.network.bssid) { join.frames.count(raw); }
        if let Some(link) = self.link.as_mut().filter(|l| raw[10..16] == l.network.bssid) {
            link.seen_ms = now;
            link.probed = false;
            link.network.rssi = rssi.or(link.network.rssi);
        }
        if self.join.is_none() && self.link.is_none() { return Ok(()); }
        if self.spare.capacity() == 0 { self.spare = port.buffer(); }
        let mut actions = std::mem::take(&mut self.actions);
        match self.supplicant.on_rx_80211_into(raw, &mut self.random, &mut self.spare, &mut actions) {
            Ok(()) => {}
            Err(e) if self.join.is_some() => {
                return match e {
                    WifiError::SaeFailed => self.failed(radio, "wrong passphrase", true),
                    WifiError::UnsupportedAkm => self.failed(radio, "the network's security is not supported", false),
                    // 15 is a failed challenge: what access points answer to a wrong passphrase.
                    WifiError::AuthRejected(15) => self.failed(radio, "wrong passphrase", true),
                    WifiError::AuthRejected(code) | WifiError::AssocRejected(code) => {
                        self.failed(radio, &format!("refused by the network (status {code})"), false)
                    }
                    // A frame for someone else's state, repeated or damaged.
                    _ => Ok(()),
                };
            }
            Err(_) => return Ok(()),
        };
        let proofs = self.supplicant.heard();
        if let Some(link) = self.link.as_mut().filter(|l| l.proofs != proofs) {
            link.proofs = proofs;
            link.heard_ms = now;
            link.waiting_ms = None;
            link.dispute_ms = None;
        }
        for action in actions.drain(..) {
            match action {
                SupplicantAction::TxMgmt(frame) => {
                    send(radio, &frame)?;
                    if let Some(join) = &mut self.join {
                        join.last = frame;
                        join.retry_ms = now + RETRY_MS;
                    }
                }
                SupplicantAction::TxEapol(frame) => send(radio, &frame)?,
                SupplicantAction::RxEthernet(frame) => ethernet.push(frame),
                SupplicantAction::StateChanged(SupplicantState::Connected) => self.connected(radio, port)?,
                SupplicantAction::StateChanged(SupplicantState::Idle) => {
                    if self.link.is_some() { return self.lost(radio, port, "the network ended the connection"); }
                    // Between message 2 and 3 the access point checks the passphrase.
                    let refused = self.join.as_ref().is_some_and(|j| j.state == SupplicantState::HandshakeMsg3);
                    return self.failed(radio, if refused { "wrong passphrase" } else { "refused by the network" }, refused);
                }
                SupplicantAction::StateChanged(state) => {
                    if state == SupplicantState::HandshakeMsg1 { radio.enter_connected(self.supplicant.aid())?; }
                    if let Some(join) = &mut self.join {
                        join.state = state;
                        let handshake = matches!(state, SupplicantState::HandshakeMsg1 | SupplicantState::HandshakeMsg3);
                        // The access point repeats its own messages from here on.
                        if handshake { join.last.clear(); }
                        join.give_up_ms = now + if handshake { 5_000 } else { 2_000 };
                    }
                }
                SupplicantAction::Disputed => {
                    if let Some(link) = self.link.as_mut().filter(|l| l.dispute_ms.is_none()) {
                        link.dispute_ms = Some(now + DISPUTE_MS);
                        link.query_ms = now;
                    }
                }
                SupplicantAction::SaQueryAnswered => {
                    if let Some(link) = &mut self.link { link.answers = true; }
                }
                // This station seals and opens frames itself: the radio holds no keys.
                SupplicantAction::InstallPairwiseKey { .. } | SupplicantAction::InstallGroupKey { .. } => {}
            }
        }
        self.actions = actions;
        Ok(())
    }

    /// Notes an access point. It names its own channel, which need not be the one it was heard on.
    /// `answer`: a probe response to this station.
    fn beacon(&mut self, raw: &[u8], rssi: Option<i8>, answer: bool) {
        let Ok(beacon) = parse_beacon(raw) else { return };
        let tuned = match (&self.scan, &self.join, &self.link) {
            (Some(scan), _, link) if scan.away || link.is_none() => scan.next.checked_sub(1).map(|i| CHANNELS[i]),
            (_, Some(join), _) => Some(join.network.channel),
            (_, _, Some(link)) => Some(link.network.channel),
            _ => None,
        };
        let Some(channel) = beacon.channel.or(tuned).filter(|&c| Channel::twenty(c).is_some()) else { return };
        let named = beacon.ssid.iter().any(|&b| b != 0);
        let found = Network {
            ssid: if named { beacon.ssid.to_vec() } else { Vec::new() },
            bssid: beacon.bssid,
            channel,
            rssi,
            akm: beacon.best_akm(),
            security: security(&beacon),
            round: self.round,
            beaconed: if raw[0] == 0x80 { self.round } else { 0 },
            answered: if answer { self.round } else { 0 },
        };
        let Some(old) = self.networks.iter_mut().find(|n| n.bssid == found.bssid) else { return self.note(found) };
        // The strongest sight of a scan is the one on the network's own channel.
        let rssi = if old.round == found.round { old.rssi.max(found.rssi) } else { found.rssi };
        let ssid = if named { found.ssid } else { std::mem::take(&mut old.ssid) };
        let (beaconed, answered) = (old.beaconed.max(found.beaconed), old.answered.max(found.answered));
        *old = Network { ssid, rssi, beaconed, answered, ..found };
    }

    /// Adds an access point. A full list keeps those of known names, then the strongest.
    fn note(&mut self, found: Network) {
        if self.networks.len() >= MAX_NETWORKS {
            let wanted = self.scan.as_ref().and_then(|s| s.then.as_ref()).map(|w| &w.ssid);
            let used = self.join.as_ref().map(|j| &j.network).or(self.link.as_ref().map(|l| &l.network)).map(|n| n.bssid);
            let worth = |n: &Network| (used == Some(n.bssid), wanted == Some(&n.ssid) || self.profiles.get(&n.ssid).is_some(), n.rssi);
            let Some((at, least)) = self.networks.iter().map(worth).enumerate().min_by_key(|(_, worth)| *worth) else { return };
            if worth(&found) <= least { return; }
            self.networks.swap_remove(at);
        }
        self.networks.push(found);
    }
}
