use super::manager::{explain, Host, Manager, System, UsbHost};
use super::port::Port;
use super::profiles::{Passphrase, Profiles};
use super::station::{Heard, Radio, Request, Station, Traffic};
use super::status::{Adapter, Connection, NetworkStatus, State, Status};
use super::{answer, connect_request, gadget, guard, FrontDeviceInfo, Protection, EINVAL, ENODEV, ENOSPC};
use makepad_os_core::abi::UsbDeviceSummary;
use makepad_os_core::drv::{Clock, UsbDeviceCap, UsbError};
use makepad_os_core::usb::{DeviceDesc, SetupPacket, UsbSpeed};
use makepad_os_net::crypto::Aes128;
use makepad_os_net::wifi_ccmp::{ccmp_decrypt, ccmp_encrypt, derive_ptk_sha1, hmac_sha1, wpa2_pmk};
use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use usb_wifi_rtl8822bu::{Channel, Error, PhyError};

const STA: [u8; 6] = [2, 0, 0, 0, 0, 1];
const HOST: [u8; 6] = [2, 0, 0, 0, 0, 0xee];
const GTK: [u8; 16] = [0x5a; 16];
const ANONCE: [u8; 32] = [0x22; 32];
const RSNE: [u8; 22] = [48, 20, 1, 0, 0, 15, 172, 4, 1, 0, 0, 15, 172, 4, 1, 0, 0, 15, 172, 2, 0, 0];
const SECRET: &str = "correct horse";

/// An access point that checks what a station sends as strictly as WPA2 asks for.
struct AccessPoint {
    bssid: [u8; 6],
    ssid: &'static [u8],
    channel: u8,
    rssi: i8,
    passphrase: Option<&'static str>,
    /// Of the passphrase it names: slow to derive.
    pmk: Option<(&'static str, [u8; 32])>,
    ptk: Option<([u8; 16], [u8; 16], [u8; 16])>,
    /// Packets of the pairwise key, in and out.
    received: u64,
    sent: u64,
    ethernet: Vec<Vec<u8>>,
    log: Vec<u8>,
    asleep: bool,
    /// Protects its management frames, and answers with them.
    pmf: bool,
    /// Its beacons arrive, and nothing reaches it.
    deaf: bool,
}

struct Air {
    now: u64,
    channel: Option<u8>,
    aps: Vec<AccessPoint>,
    to_station: VecDeque<(Vec<u8>, i8)>,
    ports: Vec<String>,
    unplugged: bool,
    traffic: Traffic,
}

fn header(kind: u8, flags: u8, a1: [u8; 6], a2: [u8; 6], a3: [u8; 6]) -> Vec<u8> {
    [&[kind, flags, 0, 0][..], &a1, &a2, &a3, &[0, 0]].concat()
}

/// RFC 3394, the direction no station needs.
fn wrap(kek: &[u8; 16], mut data: Vec<u8>) -> Vec<u8> {
    data.push(0xdd);
    data.resize(data.len().next_multiple_of(8), 0);
    let aes = Aes128::new(kek);
    let mut iv = [0xa6; 8];
    let n = data.len() / 8;
    for j in 0..6 {
        for (i, slot) in data.chunks_exact_mut(8).enumerate() {
            let out = aes.encrypt_block(&[&iv[..], slot].concat().try_into().unwrap());
            iv = (u64::from_be_bytes(out[..8].try_into().unwrap()) ^ (j * n + i + 1) as u64).to_be_bytes();
            slot.copy_from_slice(&out[8..]);
        }
    }
    [&iv[..], &data].concat()
}

impl AccessPoint {
    fn new(n: u8, ssid: &'static str, channel: u8, rssi: i8, passphrase: Option<&'static str>) -> Self {
        let bssid = [2, 0, 0, 0, 1, n];
        Self {
            bssid, ssid: ssid.as_bytes(), channel, rssi, passphrase, pmk: None, ptk: None, received: 0, sent: 0,
            ethernet: Vec::new(), log: Vec::new(), asleep: false, pmf: false, deaf: false,
        }
    }

    fn rsne(&self) -> Vec<u8> {
        let mut out = RSNE.to_vec();
        if self.pmf {
            out[1] = 26;
            out[20] = 0x80;
            out.extend([0, 0, 0, 15, 172, 6]);
        }
        out
    }

    fn seal(&mut self, hdr: &[u8], clear: &[u8]) -> Vec<u8> {
        self.sent += 1;
        [hdr, &ccmp_encrypt(&self.ptk.unwrap().2, 0, self.sent, hdr, clear)].concat()
    }

    fn announce(&self, kind: u8, to: [u8; 6]) -> Vec<u8> {
        let mut out = header(kind, 0, to, self.bssid, self.bssid);
        out.extend([0, 0, 0, 0, 0, 0, 0, 0, 100, 0, if self.passphrase.is_some() { 0x11 } else { 1 }, 0]);
        out.extend([0, self.ssid.len() as u8]);
        out.extend(self.ssid);
        out.extend([1, 1, 0x8c, 3, 1, self.channel]);
        if self.passphrase.is_some() { out.extend(self.rsne()); }
        out
    }

    fn key(&self, info: u16, replay: u8, nonce: [u8; 32], data: &[u8]) -> Vec<u8> {
        let mut p = vec![0; 99];
        p[..2].copy_from_slice(&[2, 3]);
        p[2..4].copy_from_slice(&((95 + data.len()) as u16).to_be_bytes());
        p[4] = 2;
        p[5..7].copy_from_slice(&info.to_be_bytes());
        (p[8], p[16]) = (16, replay);
        p[17..49].copy_from_slice(&nonce);
        p[97..99].copy_from_slice(&(data.len() as u16).to_be_bytes());
        p.extend(data);
        if let (true, Some(ptk)) = (info & 0x100 != 0, self.ptk) {
            let mic = hmac_sha1(&ptk.0, &[&p]);
            p[81..97].copy_from_slice(&mic[..16]);
        }
        let mut out = header(8, 2, STA, self.bssid, self.bssid);
        out.extend([0xaa, 0xaa, 3, 0, 0, 0, 0x88, 0x8e]);
        out.extend(p);
        out
    }

    /// Answers one frame of the station.
    fn hear(&mut self, frame: &[u8]) -> Vec<Vec<u8>> {
        self.log.push(frame[0]);
        self.asleep = frame[1] & 0x10 != 0;
        let mut auth = header(0xb0, 0, STA, self.bssid, self.bssid);
        let mut associated = header(0x10, 0, STA, self.bssid, self.bssid);
        match frame[0] {
            0xb0 => {
                assert_eq!(frame[24..30], [0, 0, 1, 0, 0, 0]);
                auth.extend([0, 0, 2, 0, 0, 0]);
                vec![auth]
            }
            0x00 => {
                assert_eq!(frame.windows(RSNE.len() + if self.pmf { 6 } else { 0 }).any(|w| w == self.rsne()), self.passphrase.is_some());
                associated.extend([1, 0, 0, 0, 3, 0xc0]);
                let first = self.passphrase.map(|_| self.key(0x8a, 1, ANONCE, &[]));
                [associated].into_iter().chain(first).collect()
            }
            0xc0 => {
                self.ptk = None;
                vec![]
            }
            0x08 if frame.get(30..32) == Some(&[0x88, 0x8e]) => {
                let packet = &frame[32..];
                if packet[16] == 2 { return vec![]; }
                let passphrase = self.passphrase.unwrap();
                if self.pmk.is_none_or(|(of, _)| of != passphrase) {
                    self.pmk = Some((passphrase, wpa2_pmk(passphrase.as_bytes(), self.ssid)));
                }
                let pmk = self.pmk.unwrap().1;
                let ptk = derive_ptk_sha1(&pmk, self.bssid, STA, &ANONCE, packet[17..49].try_into().unwrap());
                let mut clear = packet.to_vec();
                clear[81..97].fill(0);
                if hmac_sha1(&ptk.0, &[&clear])[..16] != packet[81..97] { return vec![]; }
                self.ptk = Some(ptk);
                (self.received, self.sent) = (0, 0);
                let mut keys = [&self.rsne()[..], &[221, 22, 0, 15, 172, 1, 1, 0], &GTK].concat();
                if self.pmf { keys.extend([&[221, 28, 0, 15, 172, 9, 4, 0, 0, 0, 0, 0, 0, 0][..], &GTK].concat()); }
                vec![self.key(0x13ca, 2, ANONCE, &wrap(&ptk.1, keys))]
            }
            0xd0 => {
                let Some(ptk) = self.ptk else { return vec![] };
                let (pn, query) = ccmp_decrypt(&ptk.2, &frame[..24], &frame[24..], self.received).unwrap();
                self.received = pn;
                assert_eq!(query[..2], [8, 0]);
                let hdr = header(0xd0, 0x40, STA, self.bssid, self.bssid);
                vec![self.seal(&hdr, &[8, 1, query[2], query[3]])]
            }
            0x08 => {
                let body = match self.ptk {
                    Some(ptk) => {
                        let (pn, body) = ccmp_decrypt(&ptk.2, &frame[..24], &frame[24..], self.received).unwrap();
                        self.received = pn;
                        body
                    }
                    None => frame[24..].to_vec(),
                };
                self.ethernet.push([&frame[16..22], &frame[10..16], &body[6..]].concat());
                vec![]
            }
            _ => vec![],
        }
    }

    fn data(&mut self, payload: &[u8]) -> Vec<u8> {
        let hdr = header(8, 0x42, STA, self.bssid, HOST);
        self.seal(&hdr, &[&[0xaa, 0xaa, 3, 0, 0, 0, 8, 0][..], payload].concat())
    }
}

impl Radio for Air {
    fn now_ms(&self) -> u64 { self.now }
    fn mac(&self) -> [u8; 6] { STA }
    fn traffic(&self) -> Traffic { self.traffic }
    fn tune(&mut self, channel: u8) -> Result<(), Error> {
        self.channel = None;
        // This board's profile has no 5 GHz channel above 48.
        if channel > 48 { return Err(Error::Phy(PhyError::NoChannelData)); }
        self.channel = Some(channel);
        Ok(())
    }
    fn calibrate(&mut self) -> Result<(), Error> { self.channel.map(|_| ()).ok_or(Error::NotTuned) }
    fn enter_scan(&mut self) -> Result<(), Error> { self.ports.push("scan".into()); Ok(()) }
    fn enter_join(&mut self, bssid: [u8; 6]) -> Result<(), Error> { self.ports.push(format!("join {}", bssid[5])); Ok(()) }
    fn enter_connected(&mut self, aid: u16) -> Result<(), Error> { self.ports.push(format!("connected {aid}")); Ok(()) }
    fn resume_connected(&mut self) -> Result<(), Error> { Ok(()) }
    fn enter_idle(&mut self) -> Result<(), Error> { self.ports.push("idle".into()); self.channel = None; Ok(()) }
    fn transmit(&mut self, frame: &[u8]) -> Result<(), Error> {
        let channel = self.channel.ok_or(Error::NotTuned)?;
        if frame[0] == 0x40 {
            if Channel::twenty(channel).unwrap().passive() { return Err(Error::PassiveChannel); }
            for ap in self.aps.iter().filter(|ap| ap.channel == channel && !ap.deaf) {
                self.to_station.push_back((ap.announce(0x50, STA), ap.rssi));
            }
        }
        if frame[0] == 8 && frame.get(30..32) == Some(&[0x88, 0x8e]) {
            assert!(self.ports.last().unwrap().starts_with("connected"), "the chip knows the association before the handshake");
        }
        self.traffic.sent += 1;
        for ap in self.aps.iter_mut().filter(|ap| ap.channel == channel && !ap.deaf && ap.bssid == frame[4..10]) {
            self.to_station.extend(ap.hear(frame).into_iter().map(|f| (f, ap.rssi)));
        }
        Ok(())
    }
    fn receive(&mut self, timeout_ms: u32, frame: &mut dyn FnMut(&[u8], Option<i8>)) -> Result<(), Error> {
        if self.unplugged { return Err(Error::Usb(UsbError::Disconnected)); }
        let before = self.now;
        self.now += u64::from(timeout_ms);
        if before / 100 != self.now / 100 {
            for ap in self.aps.iter().filter(|ap| Some(ap.channel) == self.channel) {
                self.to_station.push_back((ap.announce(0x80, [0xff; 6]), ap.rssi));
            }
        }
        for (f, rssi) in self.to_station.drain(..) { frame(&f, Some(rssi)); }
        Ok(())
    }
}

struct Bench {
    air: Air,
    port: Port,
    station: Station,
    stack: Receiver<Vec<u8>>,
}

fn bench(aps: Vec<AccessPoint>, profiles: &str) -> Bench {
    let port = Port::new();
    let (profiles, bad) = Profiles::parse(profiles.as_bytes());
    assert!(bad.is_empty());
    let mut next = 0;
    let random = Box::new(move |out: &mut [u8; 32]| {
        next += 1;
        out.fill(next);
    });
    let station = Station::new(STA, 0, profiles, port.radio_end().unwrap(), random);
    let stack = port.stack_end().unwrap();
    let air = Air { now: 0, channel: None, aps, to_station: VecDeque::new(), ports: Vec::new(), unplugged: false, traffic: Traffic::default() };
    Bench { air, port, station, stack }
}

impl Bench {
    fn ask(&mut self, request: Request) {
        self.station.request(&mut self.air, &self.port, request).unwrap();
    }

    /// Steps until `done`, for at most `ms` of the mock's time.
    fn run(&mut self, ms: u64, done: impl Fn(&Self) -> bool) {
        let end = self.air.now + ms;
        while !done(self) {
            assert!(self.air.now < end, "still {:?}, {:?}", self.station.state(), self.station.error);
            self.station.step(&mut self.air, &self.port).unwrap();
            if let Some(until) = self.station.idle_until() { self.air.now = until.min(end); }
        }
    }

    fn settle(&mut self) {
        self.run(20_000, |b| b.station.state() == State::Ready);
    }
}

fn connect(ssid: &str, passphrase: &str, save: bool) -> Request {
    connect_request(ssid.as_bytes(), passphrase.as_bytes(), save).unwrap()
}

#[test]
fn a_scan_lists_what_answers_strongest_first() {
    let mut b = bench(
        vec![
            AccessPoint::new(1, "Weak", 11, -80, Some(SECRET)),
            AccessPoint::new(2, "Cafe", 36, -40, None),
            AccessPoint::new(3, "Coast", 13, -60, Some(SECRET)),
            AccessPoint::new(4, "", 6, -30, Some(SECRET)),
        ],
        "",
    );
    assert_eq!(b.station.state(), State::Ready);
    b.station.step(&mut b.air, &b.port).unwrap();
    assert_eq!(b.station.state(), State::Scanning);
    b.settle();
    let seen: Vec<_> = b.station.networks().iter().map(|n| (n.ssid.clone(), n.channel, n.rssi_dbm, n.security)).collect();
    let row = |ssid: &str, channel, rssi, security| (ssid.to_string(), channel, Some(rssi), security);
    assert_eq!(seen, [row("Cafe", 36, -40, "Open"), row("Coast", 13, -60, "WPA2"), row("Weak", 11, -80, "WPA2")]);
    assert_eq!(b.station.idle_until(), Some(u64::MAX), "nothing saved, nothing to look for");
    // Probes went to the active channels only.
    assert!(b.air.aps.iter().all(|ap| ap.log.is_empty()));
    assert_eq!(b.air.ports, ["scan", "idle"]);
}

#[test]
fn a_scan_tells_answers_from_beacons() {
    let mut deaf = AccessPoint::new(3, "Far", 36, -80, None);
    deaf.deaf = true;
    let aps = vec![AccessPoint::new(1, "Home", 6, -50, None), AccessPoint::new(2, "Cafe", 40, -50, None), deaf];
    // An answer to someone else says nothing about this transmitter.
    let elsewhere = aps[2].announce(0x50, HOST);
    let mut b = bench(aps, "");
    // Every beacon arrives, whatever the dwell.
    let mut beacons: Vec<_> = b.air.aps.iter().map(|ap| (ap.announce(0x80, [0xff; 6]), ap.rssi)).collect();
    beacons.push((elsewhere, -80));
    b.station.step(&mut b.air, &b.port).unwrap();
    b.air.to_station.extend(beacons);
    b.settle();
    let heard = b.station.heard.take().unwrap();
    assert_eq!(heard, Heard { beacons: [1, 2], answers: [1, 1] });
    assert_eq!(heard.to_string(), "2.4G: 1 bcn / 1 probe-resp, 5G: 2 bcn / 1 probe-resp");

    // The next scan counts anew.
    b.air.aps.clear();
    b.ask(Request::Scan);
    b.settle();
    assert_eq!((b.station.heard, b.station.networks().len()), (Some(Heard::default()), 3));
}

#[test]
fn a_failed_join_says_where_it_ended_and_names_nobody() {
    let mut b = bench(vec![AccessPoint::new(1, "Home", 40, -35, Some(SECRET))], "");
    b.station.step(&mut b.air, &b.port).unwrap();
    b.settle();
    b.air.aps[0].deaf = true;
    b.ask(connect("Home", SECRET, false));
    b.air.traffic.crc_errors = 2;
    b.run(10_000, |b| b.station.error.is_some());
    let end = b.station.join_end.take().unwrap();
    assert!(end.starts_with("join timed out in Authenticating on ch 40 (-35 dBm): tx="), "{end}");
    assert!(end.ends_with(", rx_probe=0, rx_auth=0, rx_assoc=0, rx_eapol=0, crc_err=2 (the network does not answer)"), "{end}");
    let count = |name: &str| end.split(name).nth(1).unwrap().split(',').next().unwrap().parse::<u32>().unwrap();
    assert!((5..=15).contains(&count("tx=")) && count("rx_bcn=") > 10, "{end}");
    assert!(!end.contains("Home") && !end.contains("02:00"), "{end}");

    // A wrong passphrase gets past the association, to the first key message.
    b.air.aps[0].deaf = false;
    b.ask(connect("Home", "wrong horse", false));
    b.run(10_000, |b| b.station.error.is_some());
    let end = b.station.join_end.take().unwrap();
    assert!(end.starts_with("join timed out in HandshakeMsg3 on ch 40 (-35 dBm): tx="), "{end}");
    assert!(end.contains("rx_auth=1, rx_assoc=1, rx_eapol=1, ") && end.ends_with(" (wrong passphrase)"), "{end}");
}

#[test]
fn a_connection_carries_frames_until_it_is_ended() {
    let mut b = bench(vec![AccessPoint::new(1, "Home", 6, -50, Some(SECRET))], "");
    b.settle();
    b.ask(connect("Home", SECRET, true));
    assert_eq!(b.station.state(), State::Connecting);
    b.run(5_000, |b| b.station.state() == State::Connected);
    assert!(b.air.aps[0].ptk.is_some());
    assert!(b.air.ports.ends_with(&["join 1".into(), "connected 3".into()]));
    assert_eq!(b.port.link().unwrap().0, STA);
    assert!(std::mem::take(&mut b.station.unsaved));
    assert_eq!(b.station.saved_ssids(), ["Home"]);
    let c = b.station.connection();
    assert_eq!((c.ssid.as_str(), c.channel, c.rssi_dbm), ("Home", Some(6), Some(-50)));
    assert!(b.station.networks()[0].connected);

    let out = [&HOST[..], &STA, &[8, 0, 0x45, 1, 2, 3]].concat();
    assert_eq!(b.port.send(&out), 0);
    b.run(100, |b| !b.air.aps[0].ethernet.is_empty());
    assert_eq!(b.air.aps[0].ethernet, [out.clone()]);
    let frame = b.air.aps[0].data(&[0x45, 9]);
    b.air.to_station.push_back((frame.clone(), -50));
    // A replay is no second frame.
    b.air.to_station.push_back((frame, -50));
    b.station.step(&mut b.air, &b.port).unwrap();
    assert_eq!(b.stack.try_iter().collect::<Vec<_>>(), [[&STA[..], &HOST, &[8, 0, 0x45, 9]].concat()]);

    // The buffers of frames that are done with carry the next ones, both ways: as many stay.
    let mut kept = [0; 8];
    for (n, kept) in kept.iter_mut().enumerate() {
        assert_eq!(b.port.send(&out), 0);
        let frame = b.air.aps[0].data(&[0x45, n as u8]);
        b.air.to_station.push_back((frame, -50));
        b.station.step(&mut b.air, &b.port).unwrap();
        let got = b.stack.try_recv().unwrap();
        assert_eq!(got, [&STA[..], &HOST, &[8, 0, 0x45, n as u8]].concat());
        b.port.recycle(got);
        let buffers: Vec<_> = std::iter::repeat_with(|| b.port.buffer()).take_while(|buffer| buffer.capacity() > 0).collect();
        *kept = buffers.len();
        for buffer in buffers { b.port.recycle(buffer); }
    }
    assert!(kept[1] > 0 && kept[1..].iter().all(|&n| n == kept[1]), "{kept:?}");
    assert_eq!(std::mem::take(&mut b.air.aps[0].ethernet), vec![out.clone(); 9]);
    b.air.aps[0].ethernet.push(out.clone());

    // A scan leaves the connection only while the access point holds its frames.
    b.ask(Request::Scan);
    b.run(30_000, |b| b.air.aps[0].asleep);
    b.port.send(&out);
    b.run(30_000, |b| b.air.aps[0].ethernet.len() == 2);
    assert!(!b.air.aps[0].asleep);
    b.run(30_000, |b| b.station.networks().len() == 1 && b.air.channel == Some(6) && !b.air.aps[0].asleep);
    assert_eq!(b.station.state(), State::Connected);

    b.ask(Request::Disconnect);
    assert_eq!((b.air.aps[0].log.last(), b.port.link(), b.station.state()), (Some(&0xc0), None, State::Ready));
    assert_eq!(b.station.idle_until(), Some(u64::MAX), "a requested end stays");
    // The saved passphrase is enough now.
    b.ask(connect("Home", "", false));
    b.run(5_000, |b| b.station.state() == State::Connected);
    b.ask(Request::Forget(b"Home".to_vec()));
    assert_eq!((b.station.state(), b.station.unsaved, b.station.saved_ssids().len()), (State::Ready, true, 0));
}

#[test]
fn a_refusal_says_why_and_is_not_repeated() {
    let mut b = bench(vec![AccessPoint::new(1, "Home", 6, -50, Some(SECRET)), AccessPoint::new(2, "Cafe", 1, -50, None)], "");
    b.settle();
    let error = |b: &Bench| b.station.error.clone().unwrap_or_default();
    b.ask(connect("Home", "wrong horse", true));
    b.run(10_000, |b| b.station.error.is_some());
    assert_eq!((error(&b).as_str(), b.station.state()), ("Home: wrong passphrase", State::Ready));
    assert!(!b.station.unsaved && b.station.saved_ssids().is_empty());
    for (ssid, passphrase, why) in [
        ("Home", "", "the network needs a passphrase"),
        ("Cafe", SECRET, "the network is open, without a passphrase"),
        ("Away", SECRET, "the network is not in range"),
    ] {
        b.ask(connect(ssid, passphrase, true));
        b.run(20_000, |b| b.station.error.is_some());
        assert_eq!(error(&b), why);
        b.settle();
    }
    b.ask(connect("Cafe", "", true));
    b.run(5_000, |b| b.station.state() == State::Connected);
    assert_eq!(error(&b), "");

    // A saved passphrase that turned wrong is tried ever more rarely, not on every scan.
    let mut b = bench(vec![AccessPoint::new(1, "Home", 6, -50, Some("new passphrase"))], "wpa2 Home correct%20horse\n");
    let tries = |b: &Bench| b.air.aps[0].log.iter().filter(|&&kind| kind == 0).count();
    let scans = |b: &Bench| b.air.ports.iter().filter(|&port| port == "scan").count();
    let wait = |b: &mut Bench, ms| {
        let end = b.air.now + ms;
        b.run(ms + 60_000, |b| b.air.now >= end);
    };
    wait(&mut b, 60_000);
    let (first, before) = (tries(&b), scans(&b));
    assert!((2..=4).contains(&first), "{first}");
    wait(&mut b, 1_000_000);
    assert!(tries(&b) - first <= 5 && scans(&b) - before > 8, "{} of {}", tries(&b), scans(&b));
    b.air.aps[0].passphrase = Some(SECRET);
    b.run(700_000, |b| b.station.state() == State::Connected);
    // It worked: whatever anyone claims now, the rests stay at a minute.
    b.air.aps[0].passphrase = Some("new passphrase");
    let end = header(0xc0, 0, STA, b.air.aps[0].bssid, b.air.aps[0].bssid);
    b.air.to_station.push_back(([&end[..], &[7, 0]].concat(), -50));
    b.run(1_000, |b| b.station.state() != State::Connected);
    wait(&mut b, 240_000);
    let before = tries(&b);
    b.run(90_000, |b| tries(b) > before);
}

#[test]
fn only_the_access_point_ends_a_protected_connection() {
    let mut ap = AccessPoint::new(1, "Home", 6, -50, Some(SECRET));
    ap.pmf = true;
    let mut b = bench(vec![ap], "wpa2 Home correct%20horse\n");
    b.run(20_000, |b| b.station.state() == State::Connected);
    let connection = b.port.link();
    let queries = |b: &Bench| b.air.aps[0].log.iter().filter(|&&kind| kind == 0xd0).count();
    let wait = |b: &mut Bench, ms| {
        let end = b.air.now + ms;
        b.run(ms + 1_000, |b| b.air.now >= end);
    };
    let bssid = b.air.aps[0].bssid;
    let goodbye = [&header(0xc0, 0, STA, bssid, bssid)[..], &[7, 0]].concat();
    b.air.to_station.push_back((goodbye.clone(), -50));
    wait(&mut b, 2_000);
    assert_eq!((queries(&b), b.port.link()), (1, connection));
    // An idle connection asks now and then, and lives on the answers.
    wait(&mut b, 60_000);
    assert_eq!(b.port.link(), connection);
    assert!((5..=15).contains(&queries(&b)), "{}", queries(&b));

    // The access point restarted and forgot the key: nobody denies the goodbye.
    b.air.aps[0].ptk = None;
    b.air.to_station.push_back((goodbye, -50));
    b.run(1_500, |b| b.port.link().is_none());
    b.run(20_000, |b| b.station.state() == State::Connected);

    // Beacons alone, which anyone can send, do not keep a dead connection.
    wait(&mut b, 6_000);
    b.air.aps[0].ptk = None;
    b.run(11_000, |b| b.port.link().is_none());
    assert_eq!(b.station.error.as_deref(), Some("connection lost"));
}

#[test]
fn a_full_list_keeps_what_matters() {
    let mut aps: Vec<_> = (0..150).map(|n| AccessPoint::new(n, "Noise", 1, -40, None)).collect();
    aps.push(AccessPoint::new(200, "Loud", 6, -30, None));
    aps.push(AccessPoint::new(201, "Home", 11, -90, Some(SECRET)));
    let mut b = bench(aps, "wpa2 Home correct%20horse\n");
    b.run(20_000, |b| b.station.state() == State::Connected);
    assert_eq!(b.station.connection().ssid, "Home");
    let seen = b.station.networks();
    assert_eq!(seen.len(), 128);
    assert!(["Home", "Loud"].iter().all(|name| seen.iter().any(|n| n.ssid == *name)));
}

#[test]
fn the_strongest_saved_network_connects_by_itself_and_again() {
    let saved = "wpa2 Home correct%20horse\nopen Cafe\nwpa3 Vault correct%20horse\n";
    let aps = || {
        vec![
            AccessPoint::new(1, "Home", 6, -70, Some(SECRET)),
            AccessPoint::new(2, "Home", 36, -55, Some(SECRET)),
            // Both names are saved, with more security than these offer.
            AccessPoint::new(3, "Home", 1, -20, None),
            AccessPoint::new(4, "Vault", 11, -20, Some(SECRET)),
        ]
    };
    let mut b = bench(aps(), saved);
    b.run(20_000, |b| b.station.state() == State::Connected);
    assert_eq!(b.station.connection().bssid, Some([2, 0, 0, 0, 1, 2]));
    assert_eq!(b.port.mbps(), 6);
    let first = b.port.link().unwrap().1;

    // Its access point falls silent: the other one of that name takes over.
    b.air.aps.remove(1);
    b.run(12_000, |b| b.port.link().is_none());
    assert_eq!(b.station.error.as_deref(), Some("connection lost"));
    b.run(20_000, |b| b.station.state() == State::Connected);
    assert_eq!((b.station.connection().bssid, b.port.mbps()), (Some([2, 0, 0, 0, 1, 1]), 1));
    assert_ne!(b.port.link().unwrap().1, first);

    b.air.unplugged = true;
    assert!(b.station.step(&mut b.air, &b.port).is_err());
}

#[test]
fn status_json_has_every_key_and_fits_or_says_so() {
    let host = Host::new();
    let empty = host.status().json(None, None);
    assert_eq!(empty, concat!(
        r#"{"state":"no_adapter","vid":"","pid":"","chip_cut":"","rfe_type":null,"#,
        r#""fw_path":"/firmware/rtw88/rtw8822b_fw.bin","phy_path":"/firmware/rtw88/rtw8822b_phy.bin","#,
        r#""ssid":"","bssid":"","channel":null,"rssi_dbm":null,"ipv4":"","eth_ipv4":"","active_uplink":"none","error":"","#,
        r#""saved_ssids":[],"networks":[]}"#,
    ));
    let status = Status {
        state: State::Connected,
        adapter: Some(Adapter { vendor: 0x2357, product: 0x012d, cut: Some(3), rfe_type: Some(2) }),
        fw_path: "f",
        phy_path: "p",
        connection: Connection { ssid: "a\"\\\n".into(), bssid: Some([2, 0, 0, 0, 0, 0xab]), channel: Some(36), rssi_dbm: Some(-51) },
        error: Some("why".into()),
        saved_ssids: vec!["x".into(), "\u{fffd}".into()],
        networks: vec![NetworkStatus {
            ssid: "x".into(), bssid: [2; 6], channel: 1, rssi_dbm: None, security: "WPA2/WPA3", saved: true, connected: false,
        }],
    };
    let json = status.json(None, Some([192, 0, 2, 7]));
    assert_eq!(json, concat!(
        r#"{"state":"connected","vid":"2357","pid":"012d","chip_cut":"D","rfe_type":2,"fw_path":"f","phy_path":"p","#,
        r#""ssid":"a\"\\\u000a","bssid":"02:00:00:00:00:ab","channel":36,"rssi_dbm":-51,"ipv4":"192.0.2.7","eth_ipv4":"","#,
        r#""active_uplink":"wifi","error":"why","saved_ssids":["x","#, "\"\u{fffd}\"", r#"],"networks":[{"ssid":"x","#,
        r#""bssid":"02:02:02:02:02:02","channel":1,"band":"2.4GHz","rssi_dbm":null,"security":"WPA2/WPA3","saved":true,"#,
        r#""connected":false}]}"#,
    ));
    let none = Some([0; 4]);
    let home = Some([198, 51, 100, 7]);
    let (own, wired) = ("192.0.2.7", "198.51.100.7");
    for (ethernet, wifi, uplink, ipv4, eth_ipv4) in [
        (home, Some([192, 0, 2, 7]), "both", own, wired), (home, none, "ethernet", "", wired), (home, None, "ethernet", "", wired),
        (none, Some([192, 0, 2, 7]), "wifi", own, ""), (none, none, "ethernet", "", ""), (None, none, "wifi", "", ""),
    ] {
        let expected = format!(r#""ipv4":"{ipv4}","eth_ipv4":"{eth_ipv4}","active_uplink":"{uplink}","#);
        assert!(status.json(ethernet, wifi).contains(&expected), "{ethernet:?} {wifi:?}");
    }
    let mut out = vec![0; json.len()];
    // SAFETY: `out` has the length passed.
    unsafe {
        assert_eq!(answer(&json, out.as_mut_ptr(), out.len()), json.len() as isize);
        assert_eq!(out, json.as_bytes());
        assert_eq!(answer(&json, out.as_mut_ptr(), out.len() - 1), -ENOSPC as isize);
        assert_eq!(answer(&json, std::ptr::null_mut(), 0), -EINVAL as isize);
    }
}

#[test]
fn requests_are_checked_queued_and_free_of_secrets() {
    for (ssid, passphrase) in [(&b""[..], &b""[..]), (&[b'a'; 33], b""), (b"x", b"1234567"), (b"x", &[b'a'; 64])] {
        assert_eq!(connect_request(ssid, passphrase, true), Err(-EINVAL));
    }
    let request = connect("Home", SECRET, true);
    assert_eq!(request, Request::Connect { ssid: b"Home".to_vec(), passphrase: Passphrase::new(SECRET.as_bytes()), save: true });
    assert!(!format!("{request:?}").contains("horse"));
    let host = Host::new();
    assert_eq!((host.post(Request::Scan), host.post(request)), (-ENODEV, -ENODEV));
    assert_eq!((0..100).filter(|_| host.post(Request::Forget(vec![1])) == 0).count(), 16, "a full queue refuses, it never waits");
    assert_eq!(explain(Error::Phy(PhyError::NoMatch)), "the PHY profile is for another board");
}

/// A machine as the manager sees it: files, and at most one adapter with its identity word.
#[derive(Clone, Default)]
struct Machine(Arc<Mutex<(HashMap<String, Vec<u8>>, Option<(u32, u32)>)>>);

struct Plugged {
    machine: Machine,
    id: (u32, u32),
    config: Vec<u8>,
}

struct WallClock(Instant);

impl Clock for WallClock {
    fn now_ns(&self) -> u64 { self.0.elapsed().as_nanos() as u64 }
    fn wait(&self, ns: u64) { std::thread::sleep(Duration::from_nanos(ns)); }
}

impl System for Machine {
    fn read(&self, path: &str) -> Option<Vec<u8>> { self.0.lock().unwrap().0.get(path).cloned() }
    fn write(&self, path: &str, bytes: &[u8]) -> Result<(), i32> {
        self.0.lock().unwrap().0.insert(path.into(), bytes.to_vec());
        Ok(())
    }
    /// A thousand times faster than asked.
    fn sleep(&self, ms: u64) { std::thread::park_timeout(Duration::from_micros(ms)); }
}

impl UsbHost for Machine {
    type Device = Plugged;
    fn devices(&self) -> Vec<UsbDeviceSummary> {
        let adapter = self.0.lock().unwrap().1;
        adapter.iter().map(|&(dev_id, _)| UsbDeviceSummary { dev_id, vendor: 0x2357, product: 0x012d, ..Default::default() }).collect()
    }
    fn open(&self, dev_id: u32) -> Result<Plugged, i32> {
        let id = self.0.lock().unwrap().1.filter(|id| id.0 == dev_id).ok_or(-19)?;
        let mut config = vec![9, 2, 39, 0, 1, 1, 0, 0x80, 250, 9, 4, 0, 0, 3, 0xff, 0xff, 0xff, 0];
        for address in [0x84, 5, 6] { config.extend([7, 5, address, 2, 0, 2, 0]); }
        Ok(Plugged { machine: self.clone(), id, config })
    }
}

impl UsbDeviceCap for Plugged {
    fn device_desc(&self) -> DeviceDesc {
        DeviceDesc { usb_bcd: 0x0210, class: 0, max_packet0: 64, vendor: 0x2357, product: 0x012d, configs: 1 }
    }
    fn speed(&self) -> UsbSpeed { UsbSpeed::High }
    fn config_desc(&self) -> &[u8] { &self.config }
    fn control_transfer(&mut self, setup: SetupPacket, data: &mut [u8], _: u32) -> Result<usize, UsbError> {
        if !self.is_connected() { return Err(UsbError::Disconnected); }
        if setup.request_type & 0x80 != 0 { data.fill(0); }
        if setup.request_type == 0xc0 && setup.value == 0x00f0 { data.copy_from_slice(&self.id.1.to_le_bytes()); }
        Ok(data.len())
    }
    fn bulk_in(&mut self, _: u8, _: &mut [u8], _: u32) -> Result<usize, UsbError> { Err(UsbError::Timeout) }
    fn bulk_out(&mut self, _: u8, _: &[u8], _: u32) -> Result<usize, UsbError> { Err(UsbError::Io) }
    fn interrupt_in(&mut self, _: u8, _: &mut [u8], _: u32) -> Result<usize, UsbError> { Err(UsbError::Io) }
    fn reset_endpoint(&mut self, _: u8) -> Result<(), UsbError> { Ok(()) }
    fn is_connected(&self) -> bool { self.machine.0.lock().unwrap().1 == Some(self.id) }
}

#[test]
fn the_device_port_never_gets_the_wifi_adapter() {
    let device = |dev_id, vendor, product, protected| FrontDeviceInfo { dev_id, vendor, product, protected, ..FrontDeviceInfo::parse(&[0; 72]).unwrap() };
    let kernel = [
        device(1, 0x2357, 0x012d, Protection::None),
        device(2, 0x1209, 1, Protection::None),
        device(3, 0x0781, 2, Protection::OsStore),
    ];
    let attached = std::cell::Cell::new(None);
    let call = |op, arg, data: &mut [u8]| match op {
        gadget::OP_FRONT_LIST => {
            for (out, d) in data.chunks_exact_mut(FrontDeviceInfo::BYTES).zip(&kernel) { out.copy_from_slice(&d.bytes()); }
            (kernel.len() * FrontDeviceInfo::BYTES) as i64
        }
        gadget::OP_PASSTHROUGH_ATTACH => { attached.set(Some(arg)); 0 }
        gadget::OP_PROTECT_DEV => panic!("not for an app"),
        _ => 7,
    };
    let ask = |op, arg, data: &mut [u8]| guard(|d| d.dev_id == 1, op, arg, data, call);
    let mut list = vec![0; gadget::CALL_MAX];
    assert_eq!(ask(gadget::OP_FRONT_LIST, 0, &mut list), 3 * 72);
    let seen: Vec<_> = list[..3 * 72].chunks_exact(72).map(|b| FrontDeviceInfo::parse(b.try_into().unwrap()).unwrap()).map(|d| (d.dev_id, d.protected)).collect();
    assert_eq!(seen, [(1, Protection::Wifi), (2, Protection::None), (3, Protection::OsStore)]);
    assert_eq!([1, 3, 4].map(|id| ask(gadget::OP_PASSTHROUGH_ATTACH, id, &mut [])), [gadget::EBUSY, gadget::EBUSY, gadget::ENODEV]);
    assert_eq!(attached.get(), None, "the kernel never heard of it");
    assert_eq!((ask(gadget::OP_PASSTHROUGH_ATTACH, 2, &mut []), attached.get()), (0, Some(2)));
    assert_eq!(ask(gadget::OP_PROTECT_DEV, 1, &mut [0]), gadget::EPERM);
    assert_eq!(ask(gadget::OP_VERSION, 0, &mut []), 7);
}

#[test]
fn the_manager_names_what_an_adapter_lacks() {
    let machine = Machine::default();
    let (host, port): (&'static Host, &'static Port) = (Box::leak(Box::new(Host::new())), Box::leak(Box::new(Port::new())));
    let profiles = "/etc/wifi/profiles.conf";
    machine.write(profiles, b"open Cafe\nwpa2 Home correct%20horse\n").unwrap();
    let clock = || WallClock(Instant::now());
    let manager = Manager::new(host, port, machine.clone(), machine.clone(), clock, Box::new(|b| b.fill(1))).unwrap();
    assert!(Manager::new(host, port, machine.clone(), machine.clone(), clock, Box::new(|_| {})).is_none(), "one thread owns the radio");
    std::thread::spawn(move || manager.run());
    let wait = |what: &str, done: &dyn Fn(&Status) -> bool| {
        let end = Instant::now() + Duration::from_secs(10);
        while !done(&host.status()) {
            assert!(Instant::now() < end, "{what}: {:?}", host.status());
            std::thread::sleep(Duration::from_millis(1));
        }
        host.status()
    };
    let plug = |adapter| machine.0.lock().unwrap().1 = adapter;

    wait("saved", &|s| s.saved_ssids == ["Cafe", "Home"]);
    assert_eq!(host.post(Request::Forget(b"Cafe".to_vec())), 0);
    wait("forgotten", &|s| s.saved_ssids == ["Home"]);
    assert_eq!(Profiles::parse(&machine.read(profiles).unwrap()).0.iter().count(), 1);

    plug(Some((1, 1 << 27 | 3 << 12)));
    let s = wait("no firmware", &|s| s.state == State::MissingFirmware);
    assert_eq!((s.adapter, s.error.clone()), (Some(Adapter { vendor: 0x2357, product: 0x012d, cut: Some(3), rfe_type: None }), None));
    assert!(host.needs(1, 0x2357, 0x012d), "the adapter in use, whatever it lacks");
    assert!(!host.needs(9, 0x2357, 0x012d), "a second one is free");
    machine.write(s.fw_path, &[0; 100]).unwrap();
    let s = wait("bad firmware", &|s| s.error.is_some());
    assert_eq!((s.state, s.error.as_deref()), (State::MissingFirmware, Some("the firmware file is not an RTL8822B image")));
    plug(None);
    wait("unplugged", &|s| s.state == State::NoAdapter && s.adapter.is_none());
    assert!(host.needs(9, 0x2357, 0x012d) && !host.needs(9, 0x1209, 1), "any the system could use, while it has none");
    plug(Some((2, 3 << 12)));
    let s = wait("one antenna", &|s| s.state == State::UnsupportedHw);
    assert_eq!(s.error.as_deref(), Some("this revision is not supported: bcdDevice 0000, identity 00003000"));
    plug(None);
    wait("gone", &|s| s.state == State::NoAdapter);
}
