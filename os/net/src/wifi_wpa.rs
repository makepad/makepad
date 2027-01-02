//! Infrastructure station SME and RSN supplicant. The caller supplies raw MPDUs
//! (without FCS) and a cryptographic RNG. Both Tx variants contain complete MPDUs.
//! This data path owns CCMP encryption and PN allocation. A radio transmitting its
//! protected MPDUs must pass them through with software-provided ciphertext intact.
//! A FullMAC radio associates and encrypts by itself and needs only [`FullMacWpa2Handshake`].
#![forbid(unsafe_code)]

use crate::crypto::constant_time_eq;
use crate::wifi_ccmp::{self as cipher, Ptk, MAX_PN};
use crate::wifi_mac::{self as mac, Header, KeyFrame, Mac, Network, Rsn, BROADCAST, EAPOL};
use alloc::{vec, vec::Vec};
use core::fmt;
use crate::wifi_sae::{SaeCommit, SaeConfirm, SaePeer, SAE_GROUP_P256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiAkm {
    /// No authentication and no encryption.
    Open,
    Wpa2PskSha1,
    Wpa2PskSha256,
    Wpa3Sae,
}

impl WifiAkm {
    pub(crate) fn selector(self) -> u8 {
        match self {
            Self::Open => 0,
            Self::Wpa2PskSha1 => 2,
            Self::Wpa2PskSha256 => 6,
            Self::Wpa3Sae => 8,
        }
    }
    pub(crate) fn version(self) -> u16 {
        match self {
            Self::Wpa2PskSha1 => 2,
            Self::Wpa2PskSha256 => 3,
            Self::Open | Self::Wpa3Sae => 0,
        }
    }
    fn ptk(self, pmk: &[u8; 32], ap: Mac, sta: Mac, anonce: &[u8; 32], snonce: &[u8; 32]) -> Ptk {
        match self {
            Self::Wpa2PskSha1 => cipher::derive_ptk_sha1(pmk, ap, sta, anonce, snonce),
            _ => cipher::derive_ptk_sha256(pmk, ap, sta, anonce, snonce),
        }
    }
    pub(crate) fn mic(self, kck: &[u8; 16], packet: &[u8]) -> [u8; 16] {
        match self {
            Self::Wpa2PskSha1 => cipher::hmac_sha1(kck, &[packet])[..16].try_into().unwrap(),
            _ => cipher::cmac(kck, packet),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SupplicantState {
    Idle,
    Scanning,
    Authenticating,
    Associating,
    HandshakeMsg1,
    HandshakeMsg3,
    Connected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiError {
    BadFrame,
    UnsupportedAkm,
    AuthRejected(u16),
    AssocRejected(u16),
    MicMismatch,
    KeyUnwrapFailed,
    ReplayDetected,
    SaeFailed,
    NotConnected,
    /// The caller's buffer has no room for the answer. The same frame may be given again.
    BufferTooSmall,
}

#[cfg_attr(test, derive(Debug))]
pub enum SupplicantAction {
    TxMgmt(Vec<u8>),
    TxEapol(Vec<u8>),
    InstallPairwiseKey { tk: [u8; 16] },
    InstallGroupKey { key_id: u8, gtk: [u8; 16] },
    RxEthernet(Vec<u8>),
    StateChanged(SupplicantState),
    /// Someone without the key says the connection is over. Only the access point can deny it:
    /// the caller asks with `sa_query`.
    Disputed,
    /// The access point answered `sa_query`.
    SaQueryAnswered,
}

const M1: u16 = 0x0088;
const M2: u16 = 0x0108;
const M3: u16 = 0x13c8;
const M4: u16 = 0x0308;
const GROUP1: u16 = 0x1380;
const GROUP2: u16 = 0x0300;

#[derive(Clone, Copy)]
struct RxKey {
    key: [u8; 16],
    pn: u64,
}

#[derive(Default)]
struct GroupData<'a> {
    rsn: Option<&'a [u8]>,
    gtk: Option<(usize, RxKey)>,
    igtk: Option<(usize, RxKey)>,
}

impl<'a> GroupData<'a> {
    fn parse(mut bytes: &'a [u8], rsc: u64) -> Result<Self, WifiError> {
        let mut keys = Self::default();
        while !bytes.is_empty() {
            // RSN key data padding is DD followed by zero or more zero octets.
            if bytes[0] == 221 && bytes[1..].iter().all(|&b| b == 0) {
                break;
            }
            let (id, value) = mac::ie(&mut bytes)?;
            match id {
                48 => {
                    if keys.rsn.replace(value).is_some() {
                        return Err(WifiError::BadFrame);
                    }
                }
                221 if value.starts_with(&[0, 15, 172, 1]) => {
                    if value.len() != 22 || value[4] & !7 != 0 || value[5] != 0 || keys.gtk.is_some() {
                        return Err(WifiError::BadFrame);
                    }
                    keys.gtk = Some(((value[4] & 3) as usize, RxKey { key: value[6..].try_into().unwrap(), pn: rsc }));
                }
                221 if value.starts_with(&[0, 15, 172, 9]) => {
                    if value.len() != 28 || keys.igtk.is_some() {
                        return Err(WifiError::BadFrame);
                    }
                    let id = u16::from_le_bytes([value[4], value[5]]);
                    if !(4..=5).contains(&id) {
                        return Err(WifiError::BadFrame);
                    }
                    let mut ipn = [0; 8];
                    ipn[..6].copy_from_slice(&value[6..12]);
                    keys.igtk = Some((usize::from(id - 4), RxKey { key: value[12..].try_into().unwrap(), pn: u64::from_le_bytes(ipn) }));
                }
                _ => {}
            }
        }
        Ok(keys)
    }
}


struct Link {
    ptk: Ptk,
    anonce: [u8; 32],
    replay: u64,
    tx_pn: u64,
    rx_pn: u64,
    gtk: [Option<RxKey>; 4],
    igtk: [Option<RxKey>; 2],
    // A lost M4 or group acknowledgement may cause an authenticated retransmission.
    last_flags: u16,
    last_key_data: Vec<u8>,
    /// What `verify_bip` authenticates, kept for its storage.
    bip: Vec<u8>,
}

impl Link {
    /// Protects `plain`, given in parts, behind the MAC header that `frame` holds. A frame that
    /// fails must not be sent.
    fn seal(&mut self, frame: &mut Vec<u8>, plain: &[&[u8]]) -> Result<(), WifiError> {
        if self.tx_pn >= MAX_PN {
            frame.clear();
            return Err(WifiError::ReplayDetected);
        }
        frame[1] |= 0x40;
        let header = frame.len();
        frame.extend_from_slice(&[0; cipher::CCMP_HEADER]);
        for part in plain {
            frame.extend_from_slice(part);
        }
        let pn = self.tx_pn + 1;
        let (hdr, body) = frame.split_at_mut(header);
        let Some(mic) = cipher::ccmp_encrypt_in_place(&self.ptk.2, 0, pn, hdr, body) else {
            frame.clear();
            return Err(WifiError::BadFrame);
        };
        self.tx_pn = pn;
        frame.extend_from_slice(&mic);
        Ok(())
    }

    /// Opens a protected frame in place and returns its plaintext.
    fn open<'a>(&mut self, h: &Header, raw: &'a mut [u8]) -> Result<&'a [u8], WifiError> {
        let (hdr, body) = raw.split_at_mut(h.len);
        let (id, pn) = cipher::ccmp_key_pn(body).ok_or(WifiError::BadFrame)?;
        let group = h.a1[0] & 1 != 0;
        let rx = if group {
            self.gtk[usize::from(id)].ok_or(WifiError::BadFrame)?
        } else {
            if id != 0 {
                return Err(WifiError::BadFrame);
            }
            RxKey { key: self.ptk.2, pn: self.rx_pn }
        };
        if pn <= rx.pn {
            return Err(WifiError::ReplayDetected);
        }
        let (pn, plain) = cipher::ccmp_decrypt_in_place(&rx.key, hdr, body, rx.pn).ok_or(WifiError::MicMismatch)?;
        if group {
            // Key ID is outside the CCMP AAD. Aliases of one GTK share a replay floor.
            for slot in self.gtk.iter_mut().flatten() {
                if constant_time_eq(&slot.key, &rx.key) {
                    slot.pn = pn;
                }
            }
        } else {
            self.rx_pn = pn;
        }
        Ok(plain)
    }

    fn group_keys(&mut self, keys: GroupData<'_>, actions: &mut Vec<SupplicantAction>) {
        fn install(table: &mut [Option<RxKey>], id: usize, mut key: RxKey) -> bool {
            // The AP can re-advertise a GTK (including at pairwise rekey). Keep its receive PN.
            for old in table.iter().flatten() {
                if constant_time_eq(&old.key, &key.key) {
                    key.pn = key.pn.max(old.pn);
                }
            }
            let changed = table[id].is_none_or(|old| !constant_time_eq(&old.key, &key.key));
            for old in table.iter_mut().flatten() {
                if constant_time_eq(&old.key, &key.key) {
                    old.pn = key.pn;
                }
            }
            table[id] = Some(key);
            changed
        }
        if let Some((id, key)) = keys.gtk {
            if install(&mut self.gtk, id, key) {
                actions.push(SupplicantAction::InstallGroupKey { key_id: id as u8, gtk: key.key });
            }
        }
        if let Some((id, key)) = keys.igtk {
            install(&mut self.igtk, id, key);
        }
    }

    /// BIP-CMAC-128 MMIE of a group-addressed robust management frame.
    fn verify_bip<'a>(&mut self, frame: &'a [u8], h: &Header) -> Result<&'a [u8], WifiError> {
        let body = &frame[h.len..];
        if body.len() < 18 {
            return Err(WifiError::BadFrame);
        }
        let (data, mmie) = body.split_at(body.len() - 18);
        let id = u16::from_le_bytes([mmie[2], mmie[3]]);
        if mmie[..2] != [76, 16] || !(4..=5).contains(&id) {
            return Err(WifiError::BadFrame);
        }
        let key = self.igtk[usize::from(id - 4)].as_mut().ok_or(WifiError::BadFrame)?;
        let mut ipn = [0; 8];
        ipn[..6].copy_from_slice(&mmie[4..10]);
        let pn = u64::from_le_bytes(ipn);
        if pn <= key.pn {
            return Err(WifiError::ReplayDetected);
        }
        let input = &mut self.bip;
        input.clear();
        input.extend_from_slice(&[h.kind, h.flags & !0x38]);
        input.extend_from_slice(&frame[4..22]);
        input.extend_from_slice(&body[..body.len() - 8]);
        input.extend_from_slice(&[0; 8]);
        if !constant_time_eq(&cipher::cmac(&key.key, input)[..8], &mmie[10..]) {
            return Err(WifiError::MicMismatch);
        }
        key.pn = pn;
        Ok(data)
    }
}

pub struct WifiSupplicant {
    state: SupplicantState,
    sta: Mac,
    ap: Mac,
    aid: u16,
    seq: u16,
    ssid: Vec<u8>,
    akm: WifiAkm,
    network: Network,
    rsne: Vec<u8>,
    sae: Option<SaePeer>,
    commit: Option<SaeCommit>,
    pmkid: Option<[u8; 16]>,
    pmk: [u8; 32],
    /// The SNonce of the handshake under way. It answers every message 1, which nobody signs:
    /// whatever a forged one claims, the genuine message 3 still finds its key.
    snonce: Option<[u8; 32]>,
    link: Option<Link>,
    query: Option<[u8; 2]>,
    heard: u64,
}

impl WifiSupplicant {
    pub fn new(own_mac: Mac) -> Self {
        Self {
            state: SupplicantState::Idle,
            sta: own_mac,
            ap: [0; 6],
            aid: 0,
            seq: 0,
            ssid: Vec::new(),
            akm: WifiAkm::Wpa2PskSha1,
            network: Network::default(),
            rsne: Vec::new(),
            sae: None,
            commit: None,
            pmkid: None,
            pmk: [0; 32],
            snonce: None,
            link: None,
            query: None,
            heard: 0,
        }
    }

    pub fn state(&self) -> SupplicantState {
        self.state
    }

    /// The association ID, from the association response on.
    pub fn aid(&self) -> u16 {
        self.aid
    }

    /// Whether the access point must answer `sa_query`.
    pub fn protects_management(&self) -> bool {
        self.network.pmf && self.link.is_some()
    }

    /// How many frames to this station alone its pairwise key opened: the proof, which a beacon
    /// is not, that the access point is there.
    pub fn heard(&self) -> u64 {
        self.heard
    }

    /// Asks the access point whether it still knows this station's key.
    pub fn sa_query(&mut self) -> Option<Vec<u8>> {
        if !self.protects_management() {
            return None;
        }
        let id = self.seq().to_le_bytes();
        let mut frame = mac::header(0xd0, 0x40, self.ap, self.sta, self.ap, self.seq());
        self.link.as_mut()?.seal(&mut frame, &[&[8, 0, id[0], id[1]]]).ok()?;
        self.query = Some(id);
        Some(frame)
    }

    /// Opens a protected frame in place and returns its plaintext.
    fn open<'a>(&mut self, h: &Header, raw: &'a mut [u8]) -> Result<&'a [u8], WifiError> {
        let clear = self.link.as_mut().ok_or(WifiError::NotConnected)?.open(h, raw)?;
        self.heard += u64::from(h.a1 == self.sta);
        Ok(clear)
    }

    /// Tells the access point that the station leaves its channel, or is back.
    pub fn power_save(&mut self, sleeping: bool) -> Vec<u8> {
        mac::null(self.sta, self.ap, self.seq(), sleeping)
    }

    /// Ends the connection. The frame to send first tells the access point, if it knows this
    /// station. With management frame protection it is sealed, so it must leave before the reset.
    pub fn disconnect(&mut self) -> Option<Vec<u8>> {
        const LEAVING: [u8; 2] = 3u16.to_le_bytes();
        let known = !matches!(self.state, SupplicantState::Idle | SupplicantState::Scanning);
        let mut frame = mac::header(0xc0, 0, self.ap, self.sta, self.ap, self.seq());
        let frame = match &mut self.link {
            Some(link) if self.network.pmf => link.seal(&mut frame, &[&LEAVING]).ok().map(|()| frame),
            _ => {
                frame.extend_from_slice(&LEAVING);
                Some(frame)
            }
        };
        self.reset();
        frame.filter(|_| known)
    }

    fn seq(&mut self) -> u16 {
        let seq = self.seq;
        self.seq = (seq + 1) & 0x0fff;
        seq
    }

    fn reset(&mut self) {
        let seq = self.seq;
        *self = Self::new(self.sta);
        self.seq = seq;
    }

    /// Starts a directed SSID probe. Invalid credentials leave the station idle.
    pub fn connect(
        &mut self,
        ssid: &[u8],
        passphrase: &[u8],
        bssid: Mac,
        akm: WifiAkm,
        _rng: &mut impl FnMut(&mut [u8; 32]),
    ) -> Vec<SupplicantAction> {
        self.reset();
        if !(1..=32).contains(&ssid.len()) || bssid[0] & 1 != 0 || bssid == [0; 6] || bssid == self.sta {
            return vec![SupplicantAction::StateChanged(self.state)];
        }
        if akm == WifiAkm::Wpa3Sae {
            self.sae = SaePeer::new(self.sta, bssid, passphrase);
            if self.sae.is_none() {
                return vec![SupplicantAction::StateChanged(self.state)];
            }
        } else if akm != WifiAkm::Open {
            if !(8..=63).contains(&passphrase.len()) {
                return vec![SupplicantAction::StateChanged(self.state)];
            }
            self.pmk = cipher::wpa2_pmk(passphrase, ssid);
        }
        self.ap = bssid;
        self.akm = akm;
        self.ssid = ssid.to_vec();
        self.state = SupplicantState::Scanning;
        vec![SupplicantAction::StateChanged(self.state), SupplicantAction::TxMgmt(mac::probe_request(self.sta, ssid, false, self.seq()))]
    }

    fn scanning(&mut self, raw: &[u8], rng: &mut impl FnMut(&mut [u8; 32])) -> Result<Vec<SupplicantAction>, WifiError> {
        let beacon = mac::parse_beacon(raw)?;
        if beacon.ssid != self.ssid || beacon.capabilities & 3 != 1 {
            return Ok(Vec::new());
        }
        if !beacon.supports(self.akm) {
            return Err(WifiError::UnsupportedAkm);
        }
        self.network = Network::from(&beacon);
        let seq = self.seq();
        let frame = if let Some(sae) = &mut self.sae {
            let commit = sae.build_commit(rng);
            let body = commit.encode(&[]);
            self.commit = Some(commit);
            mac::auth_frame(self.ap, self.sta, self.ap, seq, 3, 1, &body)
        } else {
            mac::auth_frame(self.ap, self.sta, self.ap, seq, 0, 1, &[])
        };
        self.state = SupplicantState::Authenticating;
        Ok(vec![SupplicantAction::StateChanged(self.state), SupplicantAction::TxMgmt(frame)])
    }

    fn authenticating(&mut self, body: &[u8]) -> Result<Vec<SupplicantAction>, WifiError> {
        let (alg, tx, status, data) = mac::auth_fields(body)?;
        let is_sae = self.akm == WifiAkm::Wpa3Sae;
        if (!is_sae && (alg, tx) != (0, 2)) || (is_sae && (alg != 3 || !matches!(tx, 1 | 2))) {
            return Err(WifiError::BadFrame);
        }
        if is_sae && tx == 1 && status == 76 && data.len() > 2 && data[..2] == SAE_GROUP_P256.to_le_bytes() {
            let body = self.commit.as_ref().ok_or(WifiError::SaeFailed)?.encode(&data[2..]);
            return Ok(vec![SupplicantAction::TxMgmt(mac::auth_frame(self.ap, self.sta, self.ap, self.seq(), 3, 1, &body))]);
        }
        if status != 0 {
            self.reset();
            return Err(WifiError::AuthRejected(status));
        }
        if let Some(sae) = &mut self.sae {
            if tx == 1 {
                let confirm = sae.handle_peer_commit(&SaeCommit::decode(data)?)?;
                return Ok(vec![SupplicantAction::TxMgmt(mac::auth_frame(
                    self.ap,
                    self.sta,
                    self.ap,
                    self.seq(),
                    3,
                    2,
                    &confirm.encode(),
                ))]);
            }
            let keys = sae.verify_peer_confirm(&SaeConfirm::decode(data)?)?;
            self.pmk = keys.pmk;
            self.pmkid = Some(keys.pmkid);
            self.sae = None;
            self.commit = None;
        }
        if self.akm != WifiAkm::Open {
            self.rsne = mac::association_rsne(self.akm, self.network.pmf, self.pmkid.as_ref());
        }
        let seq = self.seq();
        let out = mac::association(self.sta, self.ap, seq, &self.ssid, &self.network, &self.rsne);
        self.state = SupplicantState::Associating;
        Ok(vec![SupplicantAction::StateChanged(self.state), SupplicantAction::TxMgmt(out)])
    }

    pub fn on_rx_80211(&mut self, frame: &[u8], rng: &mut impl FnMut(&mut [u8; 32])) -> Result<Vec<SupplicantAction>, WifiError> {
        let mut actions = Vec::new();
        self.on_rx_80211_into(&mut frame.to_vec(), rng, &mut Vec::new(), &mut actions)?;
        Ok(actions)
    }

    /// `on_rx_80211` in the caller's storage. `frame` is opened in place, and not to be used
    /// afterwards. An Ethernet frame is written into `spare`, whose storage leaves with the action
    /// in `actions`.
    pub fn on_rx_80211_into(
        &mut self,
        frame: &mut [u8],
        rng: &mut impl FnMut(&mut [u8; 32]),
        spare: &mut Vec<u8>,
        actions: &mut Vec<SupplicantAction>,
    ) -> Result<(), WifiError> {
        let h = Header::parse(frame)?;
        if self.state == SupplicantState::Idle || h.a2 != self.ap || (h.a1 != self.sta && h.a1[0] & 1 == 0) {
            return Ok(());
        }
        if !h.is_data() {
            actions.append(&mut self.management(&h, frame, rng)?);
            return Ok(());
        }
        if h.flags & 3 != 2 || !h.single_msdu() {
            return Err(WifiError::BadFrame);
        }
        let body = if h.protected() { self.open(&h, frame)? } else { &frame[h.len..] };
        mac::ethernet(&h, body, spare)?;
        if self.akm == WifiAkm::Open {
            if self.state != SupplicantState::Connected {
                return Ok(());
            }
        } else if spare[12..14] == EAPOL {
            if h.a1 != self.sta || h.a3 != self.ap {
                return Err(WifiError::BadFrame);
            }
            actions.append(&mut self.eapol(&spare[14..], h.protected(), rng)?);
            return Ok(());
        } else if !h.protected() {
            return Err(WifiError::BadFrame);
        }
        actions.push(SupplicantAction::RxEthernet(core::mem::take(spare)));
        Ok(())
    }

    fn management(&mut self, h: &Header, frame: &mut [u8], rng: &mut impl FnMut(&mut [u8; 32])) -> Result<Vec<SupplicantAction>, WifiError> {
        if h.a3 != self.ap || !h.unfragmented() {
            return Err(WifiError::BadFrame);
        }
        if matches!(h.kind, 0xc0 | 0xa0 | 0xd0) {
            return self.robust_mgmt(h, frame);
        }
        let body = &frame[h.len..];
        if h.protected() {
            return Err(WifiError::BadFrame);
        }
        if h.a1 != self.sta && !(h.kind == 0x80 && h.a1 == BROADCAST) {
            return Ok(Vec::new());
        }
        match (self.state, h.kind) {
            (SupplicantState::Scanning, 0x80 | 0x50) => self.scanning(frame, rng),
            (SupplicantState::Authenticating, 0xb0) => self.authenticating(body),
            (SupplicantState::Associating, 0x10) => {
                match mac::association_response(body) {
                    Ok((aid, wmm)) => {
                        self.aid = aid;
                        self.network.wmm &= wmm;
                    }
                    Err(rejected @ WifiError::AssocRejected(_)) => {
                        self.reset();
                        return Err(rejected);
                    }
                    Err(e) => return Err(e),
                }
                self.state = match self.akm {
                    WifiAkm::Open => SupplicantState::Connected,
                    _ => SupplicantState::HandshakeMsg1,
                };
                Ok(vec![SupplicantAction::StateChanged(self.state)])
            }
            _ => Ok(Vec::new()),
        }
    }

    fn robust_mgmt(&mut self, h: &Header, frame: &mut [u8]) -> Result<Vec<SupplicantAction>, WifiError> {
        let body = if self.protects_management() {
            if h.a1 == self.sta && h.protected() {
                self.open(h, frame)?
            } else if h.a1[0] & 1 != 0 && !h.protected() {
                self.link.as_mut().unwrap().verify_bip(frame, h)?
            } else if h.a1 == self.sta && h.kind != 0xd0 {
                return Ok(vec![SupplicantAction::Disputed]);
            } else {
                return Err(WifiError::BadFrame);
            }
        } else {
            if h.protected() {
                return Err(WifiError::BadFrame);
            }
            &frame[h.len..]
        };
        if body.len() < 2 {
            return Err(WifiError::BadFrame);
        }
        if h.kind == 0xd0 {
            // SA Query Request: echo its transaction ID in a protected response.
            if body.len() == 4 && body[..2] == [8, 0] && h.a1 == self.sta && h.protected() {
                let mut response = mac::header(0xd0, 0x40, self.ap, self.sta, self.ap, self.seq());
                self.link.as_mut().unwrap().seal(&mut response, &[&[8, 1, body[2], body[3]]])?;
                return Ok(vec![SupplicantAction::TxMgmt(response)]);
            }
            let answered = h.protected() && body.len() == 4 && body[..2] == [8, 1] && self.query.is_some_and(|id| id == body[2..]);
            if answered {
                self.query = None;
                return Ok(vec![SupplicantAction::SaQueryAnswered]);
            }
            return Ok(Vec::new());
        }
        self.reset();
        Ok(vec![SupplicantAction::StateChanged(self.state)])
    }

    fn tx_eapol(&mut self, packet: &[u8], protect: bool) -> Result<SupplicantAction, WifiError> {
        let mut frame = mac::eapol_data(self.sta, self.ap, self.seq(), packet);
        if protect {
            let body = frame.split_off(24);
            self.link.as_mut().ok_or(WifiError::NotConnected)?.seal(&mut frame, &[&body])?;
        }
        Ok(SupplicantAction::TxEapol(frame))
    }

    fn eapol(&mut self, bytes: &[u8], protected: bool, rng: &mut impl FnMut(&mut [u8; 32])) -> Result<Vec<SupplicantAction>, WifiError> {
        use SupplicantState::*;
        if !matches!(self.state, HandshakeMsg1 | HandshakeMsg3 | Connected) {
            return Err(WifiError::NotConnected);
        }
        let key = KeyFrame::parse(bytes)?;
        if key.info & 7 != self.akm.version() {
            return Err(WifiError::UnsupportedAkm);
        }
        // An access point that missed message 4 has no key yet and repeats message 3 in the
        // clear. Nothing else comes unprotected once this station has the key.
        if let Some(link) = self.link.as_ref().filter(|_| !protected) {
            if key.info & !7 != M3 || key.nonce != link.anonce || link.rx_pn != 0 {
                return Err(WifiError::BadFrame);
            }
        }
        match key.info & !7 {
            M1 if key.key_len == 16 => self.message1(&key, rng),
            M3 if key.key_len == 16 => self.message3(&key, protected),
            GROUP1 if self.link.is_some() && matches!(key.key_len, 0 | 16) => self.group_message(&key),
            _ => Err(WifiError::BadFrame),
        }
    }

    fn message1(&mut self, key: &KeyFrame<'_>, rng: &mut impl FnMut(&mut [u8; 32])) -> Result<Vec<SupplicantAction>, WifiError> {
        if key.nonce == [0; 32] {
            return Err(WifiError::BadFrame);
        }
        if self.link.as_ref().is_some_and(|l| key.replay <= l.replay || key.nonce == l.anonce) {
            return Err(WifiError::ReplayDetected);
        }
        let snonce = self.snonce.unwrap_or_else(|| {
            let mut fresh = [0; 32];
            rng(&mut fresh);
            fresh
        });
        if snonce == [0; 32] || snonce == key.nonce {
            return Err(WifiError::BadFrame);
        }
        let ptk = self.akm.ptk(&self.pmk, self.ap, self.sta, &key.nonce, &snonce);
        let packet = key.reply(self.akm, M2, &ptk.0, snonce, &self.rsne);
        let mut actions = vec![self.tx_eapol(&packet, self.link.is_some())?];
        self.snonce = Some(snonce);
        if self.state != SupplicantState::HandshakeMsg3 {
            self.state = SupplicantState::HandshakeMsg3;
            actions.push(SupplicantAction::StateChanged(self.state));
        }
        Ok(actions)
    }

    fn message3(&mut self, key: &KeyFrame<'_>, protected: bool) -> Result<Vec<SupplicantAction>, WifiError> {
        if let Some(link) = &self.link {
            if key.replay < link.replay {
                return Err(WifiError::ReplayDetected);
            }
            if key.nonce == link.anonce {
                if link.last_flags != M3 || key.data != link.last_key_data {
                    return Err(WifiError::ReplayDetected);
                }
                key.verify(self.akm, &link.ptk.0)?;
                let packet = key.reply(self.akm, M4, &link.ptk.0, [0; 32], &[]);
                self.link.as_mut().unwrap().replay = key.replay;
                return Ok(vec![self.tx_eapol(&packet, protected)?]);
            }
            if key.replay == link.replay {
                return Err(WifiError::ReplayDetected);
            }
        }
        let snonce = self.snonce.ok_or(WifiError::BadFrame)?;
        let ptk = self.akm.ptk(&self.pmk, self.ap, self.sta, &key.nonce, &snonce);
        key.verify(self.akm, &ptk.0)?;
        let clear = cipher::aes128_key_unwrap(&ptk.1, key.data).ok_or(WifiError::KeyUnwrapFailed)?;
        let keys = GroupData::parse(&clear, key.rsc()?)?;
        if keys.rsn != Some(&self.network.rsn_value) || keys.gtk.is_none() || (self.network.pmf && keys.igtk.is_none()) {
            return Err(WifiError::BadFrame);
        }
        if self.link.as_ref().is_some_and(|l| constant_time_eq(&l.ptk.2, &ptk.2)) {
            return Err(WifiError::ReplayDetected);
        }
        let packet = key.reply(self.akm, M4, &ptk.0, [0; 32], &[]);
        let mut actions = vec![self.tx_eapol(&packet, self.link.is_some())?, SupplicantAction::InstallPairwiseKey { tk: ptk.2 }];
        let old = self.link.take();
        let mut link = Link {
            ptk,
            anonce: key.nonce,
            tx_pn: 0,
            rx_pn: 0,
            replay: key.replay,
            gtk: old.as_ref().map_or([None; 4], |l| l.gtk),
            igtk: old.map_or([None; 2], |l| l.igtk),
            last_flags: M3,
            last_key_data: key.data.to_vec(),
            bip: Vec::new(),
        };
        link.group_keys(keys, &mut actions);
        self.snonce = None;
        self.link = Some(link);
        self.state = SupplicantState::Connected;
        actions.push(SupplicantAction::StateChanged(self.state));
        Ok(actions)
    }

    fn group_message(&mut self, key: &KeyFrame<'_>) -> Result<Vec<SupplicantAction>, WifiError> {
        let link = self.link.as_ref().ok_or(WifiError::NotConnected)?;
        let repeat = key.replay == link.replay;
        if key.replay < link.replay || (repeat && (link.last_flags != GROUP1 || key.data != link.last_key_data)) {
            return Err(WifiError::ReplayDetected);
        }
        key.verify(self.akm, &link.ptk.0)?;
        let clear = cipher::aes128_key_unwrap(&link.ptk.1, key.data).ok_or(WifiError::KeyUnwrapFailed)?;
        let keys = GroupData::parse(&clear, key.rsc()?)?;
        if keys.gtk.is_none() && (!self.network.pmf || keys.igtk.is_none()) {
            return Err(WifiError::BadFrame);
        }
        let packet = key.reply(self.akm, GROUP2, &link.ptk.0, [0; 32], &[]);
        let mut actions = vec![self.tx_eapol(&packet, true)?];
        let link = self.link.as_mut().unwrap();
        if !repeat {
            link.group_keys(keys, &mut actions);
            link.replay = key.replay;
            link.last_flags = GROUP1;
            link.last_key_data = key.data.to_vec();
        }
        Ok(actions)
    }

    pub fn wrap_tx_ethernet(&mut self, eth_frame: &[u8]) -> Result<Vec<u8>, WifiError> {
        let mut mpdu = Vec::new();
        self.wrap_tx_ethernet_into(eth_frame, &mut mpdu)?;
        Ok(mpdu)
    }

    /// Writes the MPDU of an Ethernet frame into `mpdu`, over what it held. After an error there
    /// is nothing in it to send.
    pub fn wrap_tx_ethernet_into(&mut self, eth_frame: &[u8], mpdu: &mut Vec<u8>) -> Result<(), WifiError> {
        mpdu.clear();
        let open = self.akm == WifiAkm::Open && self.state == SupplicantState::Connected;
        if self.link.is_none() && !open {
            return Err(WifiError::NotConnected);
        }
        let (prefix, payload) = mac::llc(eth_frame)?;
        if eth_frame[6..12] != self.sta {
            return Err(WifiError::BadFrame);
        }
        let da = eth_frame[..6].try_into().unwrap();
        let seq = self.seq();
        mac::put_data_header(mpdu, self.sta, self.ap, da, seq, self.network.wmm, !open);
        match &mut self.link {
            Some(link) => link.seal(mpdu, &[prefix, payload])?,
            None => {
                mpdu.extend_from_slice(prefix);
                mpdu.extend_from_slice(payload);
            }
        }
        Ok(())
    }
}

const REDACTED: &str = "<redacted>";

/// What a [`FullMacWpa2Handshake`] asks of its caller. The lengths are those of the Ethernet frame
/// at the start of the caller's buffer.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HandshakeStep {
    SendM2(usize),
    /// Send message 4, then install both keys, once, and open the port.
    Complete { m4_len: usize, ptk: [u8; 16], gtk_key_id: u8, gtk: [u8; 16] },
    /// The access point missed message 4. Only send it again: installing the keys a second time
    /// would start their packet numbers anew.
    RepeatM4(usize),
}

impl fmt::Debug for HandshakeStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SendM2(len) => write!(f, "SendM2({len})"),
            Self::Complete { m4_len, gtk_key_id, .. } => {
                f.debug_struct("Complete").field("m4_len", m4_len).field("ptk", &REDACTED).field("gtk_key_id", gtk_key_id).field("gtk", &REDACTED).finish()
            }
            Self::RepeatM4(len) => write!(f, "RepeatM4({len})"),
        }
    }
}

/// The accepted message 3 of a [`FullMacWpa2Handshake`].
struct Accepted {
    kck: [u8; 16],
    anonce: [u8; 32],
    replay: u64,
}

/// The station's side of one WPA2-PSK 4-way handshake (CCMP, HMAC-SHA1), for a radio that
/// associates by itself and passes EAPOL as Ethernet II frames. For a rekey of the pairwise key
/// the caller makes another one, with a fresh SNonce.
///
/// It has not seen the access point's beacon, so of the RSNE in message 3 it checks only that it
/// offers this cipher and key management, not that it is the one of the beacon.
pub struct FullMacWpa2Handshake<'a> {
    pmk: [u8; 32],
    sta_mac: Mac,
    ap_bssid: Mac,
    snonce: [u8; 32],
    rsn_ie: &'a [u8],
    accepted: Option<Accepted>,
}

impl fmt::Debug for FullMacWpa2Handshake<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FullMacWpa2Handshake").field("keys", &REDACTED).field("addresses", &REDACTED).field("complete", &self.is_complete()).finish()
    }
}

impl<'a> FullMacWpa2Handshake<'a> {
    const AKM: WifiAkm = WifiAkm::Wpa2PskSha1;

    /// `snonce` comes from a cryptographic RNG and serves one handshake. `rsn_ie` is the whole
    /// RSNE of the association request.
    pub const fn new(pmk: [u8; 32], sta_mac: Mac, ap_bssid: Mac, snonce: [u8; 32], rsn_ie: &'a [u8]) -> Self {
        Self { pmk, sta_mac, ap_bssid, snonce, rsn_ie, accepted: None }
    }

    pub const fn is_complete(&self) -> bool {
        self.accepted.is_some()
    }

    /// Takes an EAPOL frame of the access point and writes the answer to the start of
    /// `tx_eth_out`. A frame that fails changes nothing.
    pub fn handle_eapol_eth(&mut self, rx_eth: &[u8], tx_eth_out: &mut [u8]) -> Result<HandshakeStep, WifiError> {
        let (head, packet) = rx_eth.split_first_chunk::<14>().ok_or(WifiError::BadFrame)?;
        if head[..6] != self.sta_mac || head[6..12] != self.ap_bssid || head[12..] != EAPOL {
            return Err(WifiError::BadFrame);
        }
        let key = KeyFrame::parse(packet)?;
        if key.info & 7 != Self::AKM.version() {
            return Err(WifiError::UnsupportedAkm);
        }
        if key.key_len != 16 || key.nonce == [0; 32] || self.snonce == [0; 32] || key.nonce == self.snonce {
            return Err(WifiError::BadFrame);
        }
        match key.info & !7 {
            M1 => self.message1(&key, tx_eth_out),
            M3 => self.message3(&key, tx_eth_out),
            _ => Err(WifiError::BadFrame),
        }
    }

    fn message1(&self, key: &KeyFrame<'_>, out: &mut [u8]) -> Result<HandshakeStep, WifiError> {
        if self.is_complete() {
            return Err(WifiError::ReplayDetected);
        }
        let ptk = self.ptk(key);
        Ok(HandshakeStep::SendM2(self.answer(&key.reply(Self::AKM, M2, &ptk.0, self.snonce, self.rsn_ie), out)?))
    }

    fn message3(&mut self, key: &KeyFrame<'_>, out: &mut [u8]) -> Result<HandshakeStep, WifiError> {
        if let Some(accepted) = &self.accepted {
            if key.replay <= accepted.replay || key.nonce != accepted.anonce {
                return Err(WifiError::ReplayDetected);
            }
            key.verify(Self::AKM, &accepted.kck)?;
            let len = self.answer(&key.reply(Self::AKM, M4, &accepted.kck, [0; 32], &[]), out)?;
            self.accepted = Some(Accepted { replay: key.replay, ..*accepted });
            return Ok(HandshakeStep::RepeatM4(len));
        }
        // Nobody signs message 1, so nothing it said counts here, its replay counter included: the
        // MIC over this station's SNonce proves that this message 3 is new.
        let ptk = self.ptk(key);
        key.verify(Self::AKM, &ptk.0)?;
        let clear = cipher::aes128_key_unwrap(&ptk.1, key.data).ok_or(WifiError::KeyUnwrapFailed)?;
        let keys = GroupData::parse(&clear, key.rsc()?)?;
        let (Some(rsn), Some((gtk_key_id, gtk))) = (keys.rsn, keys.gtk) else { return Err(WifiError::BadFrame) };
        if !Rsn::parse(rsn)?.supports(Self::AKM) {
            return Err(WifiError::UnsupportedAkm);
        }
        let m4_len = self.answer(&key.reply(Self::AKM, M4, &ptk.0, [0; 32], &[]), out)?;
        self.accepted = Some(Accepted { kck: ptk.0, anonce: key.nonce, replay: key.replay });
        Ok(HandshakeStep::Complete { m4_len, ptk: ptk.2, gtk_key_id: gtk_key_id as u8, gtk: gtk.key })
    }

    fn ptk(&self, key: &KeyFrame<'_>) -> Ptk {
        Self::AKM.ptk(&self.pmk, self.ap_bssid, self.sta_mac, &key.nonce, &self.snonce)
    }

    /// Writes `packet` as an Ethernet frame to the access point.
    fn answer(&self, packet: &[u8], out: &mut [u8]) -> Result<usize, WifiError> {
        let len = 14 + packet.len();
        let out = out.get_mut(..len).ok_or(WifiError::BufferTooSmall)?;
        out[..6].copy_from_slice(&self.ap_bssid);
        out[6..12].copy_from_slice(&self.sta_mac);
        out[12..14].copy_from_slice(&EAPOL);
        out[14..].copy_from_slice(packet);
        Ok(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Aes128;
    use alloc::format;
    use cipher::hex;
    use mac::MIC;

    const STA: Mac = [2, 0, 0, 0, 0, 1];
    const AP: Mac = [2, 0, 0, 0, 0, 2];
    const SOURCE: Mac = [2, 0, 0, 0, 0, 3];
    const ANONCE: [u8; 32] = [0x22; 32];
    const SNONCE: [u8; 32] = [0x11; 32];
    const GTK: [u8; 16] = [0xa5; 16];
    const IGTK: [u8; 16] = [0x17; 16];

    fn tx(actions: &[SupplicantAction]) -> &[u8] {
        actions
            .iter()
            .find_map(|action| match action {
                SupplicantAction::TxMgmt(f) | SupplicantAction::TxEapol(f) => Some(f.as_slice()),
                _ => None,
            })
            .expect("station transmitted")
    }

    fn from_ap(da: Mac, data: &[u8]) -> Vec<u8> {
        let mut frame = mac::header(8, 2, da, AP, AP, 0);
        frame.extend_from_slice(&[0xaa, 0xaa, 3, 0, 0, 0, 0x88, 0x8e]);
        frame.extend_from_slice(data);
        frame
    }

    fn ap_key(akm: WifiAkm, flags: u16, replay: u64, nonce: [u8; 32], data: &[u8], kck: Option<&[u8; 16]>) -> Vec<u8> {
        from_ap(STA, &ap_packet(akm, flags, replay, nonce, data, kck))
    }

    fn ap_packet(akm: WifiAkm, flags: u16, replay: u64, nonce: [u8; 32], data: &[u8], kck: Option<&[u8; 16]>) -> Vec<u8> {
        let mut packet = vec![0; 99];
        packet[..2].copy_from_slice(&[2, 3]);
        packet[2..4].copy_from_slice(&((95 + data.len()) as u16).to_be_bytes());
        packet[4] = 2;
        packet[5..7].copy_from_slice(&(akm.version() | flags).to_be_bytes());
        packet[8] = 16;
        packet[9..17].copy_from_slice(&replay.to_be_bytes());
        packet[17..49].copy_from_slice(&nonce);
        packet[65] = 4;
        packet[97..99].copy_from_slice(&(data.len() as u16).to_be_bytes());
        packet.extend_from_slice(data);
        if let Some(kck) = kck {
            let mic = akm.mic(kck, &packet);
            packet[MIC].copy_from_slice(&mic);
        }
        packet
    }

    fn wrap(kek: &[u8; 16], mut data: Vec<u8>) -> Vec<u8> {
        if data.len() % 8 != 0 {
            data.push(0xdd);
            data.resize(data.len().next_multiple_of(8), 0);
        }
        let aes = Aes128::new(kek);
        let mut iv = [0xa6; 8];
        let n = data.len() / 8;
        for j in 0..6 {
            for (i, slot) in data.chunks_exact_mut(8).enumerate() {
                let mut block = [0; 16];
                block[..8].copy_from_slice(&iv);
                block[8..].copy_from_slice(slot);
                let out = aes.encrypt_block(&block);
                let msb = u64::from_be_bytes(out[..8].try_into().unwrap());
                iv = (msb ^ (j * n + i + 1) as u64).to_be_bytes();
                slot.copy_from_slice(&out[8..]);
            }
        }
        [&iv[..], &data].concat()
    }

    fn group_data(mut data: Vec<u8>, gtk: [u8; 16], pmf: bool) -> Vec<u8> {
        data.extend_from_slice(&[221, 22, 0, 15, 172, 1, 1, 0]);
        data.extend_from_slice(&gtk);
        if pmf {
            data.extend_from_slice(&[221, 28, 0, 15, 172, 9, 4, 0, 4, 0, 0, 0, 0, 0]);
            data.extend_from_slice(&IGTK);
        }
        data
    }

    fn associate(akm: WifiAkm, rsne: &[u8]) -> (WifiSupplicant, [u8; 32]) {
        let mut sta = WifiSupplicant::new(STA);
        let mut next = 0u8;
        let mut rng = |out: &mut [u8; 32]| {
            next += 1;
            out.fill(next);
        };
        let probe = sta.connect(b"IEEE", b"password", AP, akm, &mut rng);
        assert_eq!(tx(&probe)[0], 0x40);
        let mut beacon = mac::header(0x80, 0, BROADCAST, AP, AP, 0);
        beacon.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 100, 0, 17, 0, 0, 4, b'I', b'E', b'E', b'E', 1, 1, 0x8c]);
        beacon.extend_from_slice(rsne);
        let mut wmm = vec![221, 24, 0, 0x50, 0xf2, 2, 1, 1];
        wmm.resize(26, 0);
        beacon.extend_from_slice(&wmm);
        let auth = sta.on_rx_80211(&beacon, &mut rng).unwrap();
        assert_eq!(tx(&auth)[0], 0xb0);
        let (assoc, pmk) = if akm == WifiAkm::Wpa3Sae {
            let sta_commit = SaeCommit::decode(&tx(&auth)[30..]).unwrap();
            let mut peer = SaePeer::new(AP, STA, b"password").unwrap();
            let commit = peer.build_commit(&mut rng);
            let confirm = peer.handle_peer_commit(&sta_commit).unwrap();
            let sta_confirm = sta.on_rx_80211(&mac::auth_frame(STA, AP, AP, 0, 3, 1, &commit.encode(&[])), &mut rng).unwrap();
            let keys = peer.verify_peer_confirm(&SaeConfirm::decode(&tx(&sta_confirm)[30..]).unwrap()).unwrap();
            assert_eq!(keys.pmkid, [10; 16]);
            let assoc = sta.on_rx_80211(&mac::auth_frame(STA, AP, AP, 1, 3, 2, &confirm.encode()), &mut rng).unwrap();
            assert!(tx(&assoc).windows(16).any(|w| w == keys.pmkid));
            (assoc, keys.pmk)
        } else {
            (
                sta.on_rx_80211(&mac::auth_frame(STA, AP, AP, 0, 0, 2, &[]), &mut rng).unwrap(),
                hex("f42c6fc52df0ebef9ebb4b90b38a5f902e83fe1b135a70e23aed762e9710a12e"),
            )
        };
        assert_eq!(tx(&assoc)[0], 0);
        assert_eq!(sta.state(), SupplicantState::Associating);
        let mut response = mac::header(0x10, 0, STA, AP, AP, 2);
        response.extend_from_slice(&[17, 0, 0, 0, 1, 0xc0]);
        if akm == WifiAkm::Wpa3Sae {
            response.extend_from_slice(&wmm);
        }
        sta.on_rx_80211(&response, &mut rng).unwrap();
        assert_eq!(sta.state(), SupplicantState::HandshakeMsg1);
        (sta, pmk)
    }

    #[test]
    fn an_open_network_connects_without_keys() {
        let mut rng = |_: &mut [u8; 32]| panic!("unexpected random sample");
        let mut sta = WifiSupplicant::new(STA);
        sta.connect(b"IEEE", b"", AP, WifiAkm::Open, &mut rng);
        assert_eq!(sta.disconnect(), None);
        sta.connect(b"IEEE", b"", AP, WifiAkm::Open, &mut rng);
        let mut beacon = mac::header(0x80, 0, BROADCAST, AP, AP, 0);
        beacon.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 100, 0, 17, 0, 0, 4, b'I', b'E', b'E', b'E', 1, 1, 0x8c]);
        assert_eq!(sta.on_rx_80211(&beacon, &mut rng).unwrap_err(), WifiError::UnsupportedAkm);
        beacon[34] = 1;
        assert_eq!(tx(&sta.on_rx_80211(&beacon, &mut rng).unwrap())[0], 0xb0);
        let assoc = sta.on_rx_80211(&mac::auth_frame(STA, AP, AP, 0, 0, 2, &[]), &mut rng).unwrap();
        // Capabilities without Privacy, no RSNE.
        assert_eq!((tx(&assoc)[0], tx(&assoc)[24], tx(&assoc).len()), (0, 1, 24 + 4 + 6 + 3));
        let mut response = mac::header(0x10, 0, STA, AP, AP, 2);
        response.extend_from_slice(&[1, 0, 0, 0, 7, 0xc0]);
        sta.on_rx_80211(&response, &mut rng).unwrap();
        assert_eq!((sta.state(), sta.aid()), (SupplicantState::Connected, 7));

        let eth = [&SOURCE[..], &STA, &[8, 0, 0x45, 0]].concat();
        let sent = sta.wrap_tx_ethernet(&eth).unwrap();
        assert_eq!((sent[0], sent[1], &sent[24..]), (8, 1, &[0xaa, 0xaa, 3, 0, 0, 0, 8, 0, 0x45, 0][..]));
        let mut data = mac::header(8, 2, STA, AP, SOURCE, 1);
        data.extend_from_slice(&sent[24..]);
        let eth = [&STA[..], &SOURCE, &[8, 0, 0x45, 0]].concat();
        assert!(matches!(&sta.on_rx_80211(&data, &mut rng).unwrap()[..], [SupplicantAction::RxEthernet(f)] if *f == eth));
        data[1] |= 0x40;
        assert!(sta.on_rx_80211(&data, &mut rng).is_err());
        assert_eq!(sta.power_save(true)[..2], [0x48, 0x11]);
        let goodbye = sta.disconnect().unwrap();
        assert_eq!((goodbye[0], &goodbye[24..], sta.state()), (0xc0, &[3, 0][..], SupplicantState::Idle));
    }

    /// A key frame as the access point sends it once both have the pairwise key.
    fn protect(frame: &[u8], ptk: &Ptk, pn: u64) -> Vec<u8> {
        let mut hdr = frame[..24].to_vec();
        hdr[1] |= 0x40;
        let sealed = cipher::ccmp_encrypt(&ptk.2, 0, pn, &hdr, &frame[24..]);
        [hdr, sealed].concat()
    }

    fn check_data(sta: &mut WifiSupplicant, ptk: &Ptk, akm: WifiAkm, m3: &[u8]) {
        let mut rng = |_: &mut [u8; 32]| panic!("unexpected random sample");
        assert!(matches!(&sta.on_rx_80211(m3, &mut rng).unwrap()[..], [SupplicantAction::TxEapol(f)] if f[1] & 0x40 == 0));
        let mut hdr = mac::header(0x88, 0x42, STA, AP, SOURCE, 123);
        hdr.extend_from_slice(&[5, 0]);
        let payload = [0xaa, 0xaa, 3, 0, 0, 0, 8, 0, 0x45, 0, 1, 2];
        let pn = 0x010203040506;
        let seal = |hdr: &[u8], key, id, pn| [hdr, &cipher::ccmp_encrypt(key, id, pn, hdr, &payload)].concat();
        let data = seal(&hdr, &ptk.2, 0, pn);
        if akm == WifiAkm::Wpa2PskSha1 {
            assert_eq!(data[26..], hex::<28>("0605002004030201c7dd88ba2c6f68cfb3442caffc2dc116228183ea"));
        }
        for i in [16, 24, 34, data.len() - 1] {
            let mut bad = data.clone();
            bad[i] ^= 1;
            assert_eq!(sta.on_rx_80211(&bad, &mut rng).unwrap_err(), WifiError::MicMismatch);
        }
        let rx = sta.on_rx_80211(&data, &mut rng).unwrap();
        let eth = [&STA[..], &SOURCE, &payload[6..]].concat();
        assert!(matches!(&rx[..], [SupplicantAction::RxEthernet(f)] if *f == eth));
        let eth = [&SOURCE[..], &STA, &payload[6..]].concat();
        let outbound = sta.wrap_tx_ethernet(&eth).unwrap();
        let h = Header::parse(&outbound).unwrap();
        assert_eq!(h.is_qos(), akm == WifiAkm::Wpa3Sae);
        assert_eq!(cipher::ccmp_decrypt(&ptk.2, &outbound[..h.len], &outbound[h.len..], 0).unwrap(), (1, payload.to_vec()));

        let mut multicast = hdr.clone();
        multicast[4..10].copy_from_slice(&BROADCAST);
        let group = seal(&multicast, &GTK, 1, 5);
        assert_eq!(sta.on_rx_80211(&seal(&multicast, &GTK, 1, 4), &mut rng).unwrap_err(), WifiError::ReplayDetected);
        assert!(matches!(&sta.on_rx_80211(&group, &mut rng).unwrap()[..], [SupplicantAction::RxEthernet(_)]));
        // Retransmission only acknowledges M3. Neither temporal key nor its PN is reset.
        assert_eq!(sta.on_rx_80211(m3, &mut rng).unwrap_err(), WifiError::BadFrame);
        let retry = sta.on_rx_80211(&protect(m3, ptk, pn + 1), &mut rng).unwrap();
        assert!(matches!(&retry[..], [SupplicantAction::TxEapol(f)] if f[1] & 0x40 != 0));
        for old in [&data, &seal(&hdr, &ptk.2, 0, pn - 1), &group] {
            assert_eq!(sta.on_rx_80211(old, &mut rng).unwrap_err(), WifiError::ReplayDetected);
        }
        let outbound = sta.wrap_tx_ethernet(&eth).unwrap();
        assert_eq!(cipher::ccmp_key_pn(&outbound[h.len..]), Some((0, 3)));
        let mut alias = group_data(Vec::new(), GTK, false);
        alias[6] = 2;
        let same_gtk = ap_key(akm, GROUP1, 3, [0; 32], &wrap(&ptk.1, alias), Some(&ptk.0));
        assert_eq!(sta.on_rx_80211(&same_gtk, &mut rng).unwrap_err(), WifiError::BadFrame);
        sta.on_rx_80211(&protect(&same_gtk, ptk, pn + 2), &mut rng).unwrap();
        assert_eq!(sta.on_rx_80211(&seal(&multicast, &GTK, 2, 5), &mut rng).unwrap_err(), WifiError::ReplayDetected);
        sta.on_rx_80211(&seal(&multicast, &GTK, 2, 6), &mut rng).unwrap();
        assert_eq!(sta.on_rx_80211(&seal(&multicast, &GTK, 1, 6), &mut rng).unwrap_err(), WifiError::ReplayDetected);
        let new_gtk = wrap(&ptk.1, group_data(Vec::new(), [0xc5; 16], false));
        let rekey = ap_key(akm, GROUP1, 4, [0; 32], &new_gtk, Some(&ptk.0));
        let actions = sta.on_rx_80211(&protect(&rekey, ptk, pn + 3), &mut rng).unwrap();
        assert!(actions.iter().any(|a| matches!(a, SupplicantAction::InstallGroupKey {key_id:1, gtk} if *gtk == [0xc5;16])));
        assert!(matches!(&sta.on_rx_80211(&protect(&rekey, ptk, pn + 4), &mut rng).unwrap()[..], [SupplicantAction::TxEapol(_)]));
        assert_eq!(sta.on_rx_80211(&protect(m3, ptk, pn + 5), &mut rng).unwrap_err(), WifiError::ReplayDetected);
        assert_eq!(sta.on_rx_80211(&seal(&multicast, &GTK, 1, 6), &mut rng).unwrap_err(), WifiError::MicMismatch);
        assert!(sta.on_rx_80211(&seal(&multicast, &[0xc5; 16], 1, 5), &mut rng).is_ok());
        sta.link.as_mut().unwrap().tx_pn = MAX_PN - 1;
        let last = sta.wrap_tx_ethernet(&eth).unwrap();
        assert_eq!(cipher::ccmp_key_pn(&last[h.len..]), Some((0, MAX_PN)));
        assert_eq!(sta.wrap_tx_ethernet(&eth).unwrap_err(), WifiError::ReplayDetected);
    }

    #[test]
    fn wpa2_4way_handshake_ptk_mic_gtk_and_ccmp_roundtrip() {
        for akm in [WifiAkm::Wpa2PskSha1, WifiAkm::Wpa2PskSha256, WifiAkm::Wpa3Sae] {
            let pmf = akm == WifiAkm::Wpa3Sae;
            let rsne = mac::association_rsne(akm, pmf, None);
            let (mut sta, pmk) = associate(akm, &rsne);
            let mut rng = |bytes: &mut [u8; 32]| *bytes = SNONCE;
            let ptk = akm.ptk(&pmk, AP, STA, &ANONCE, &SNONCE);
            let m1 = ap_key(akm, M1, 1, ANONCE, &[], None);
            let m2 = sta.on_rx_80211(&m1, &mut rng).unwrap();
            let message = KeyFrame::parse(&tx(&m2)[32..]).unwrap();
            assert_eq!((message.info, message.replay, message.nonce), (M2 | akm.version(), 1, SNONCE));
            message.verify(akm, &ptk.0).unwrap();
            if !pmf {
                let expected = if akm == WifiAkm::Wpa2PskSha1 {
                    assert_eq!(&message.packet[MIC], &hex::<16>("953139e8bc3c072a42654739ca3919be"));
                    "e9cdf3afcaced664d70bc43ecc94ba970e89568bd85de99f263ae72134d994685b88694a8268c05bfe4c53de87b97d81"
                } else {
                    "94d5373b64466a28a74214bd2472c2907e3919957b7463704acc5eaa4a082be70a5701c9830b73fbca77025e360984a0"
                };
                assert_eq!([ptk.0, ptk.1, ptk.2].concat(), hex::<48>(expected));
            }
            let retried = sta.on_rx_80211(&m1, &mut |_| panic!("M1 retry changed SNonce")).unwrap();
            assert_eq!(&tx(&retried)[32..], message.packet);
            // Nobody signs message 1: a forged one costs an answer and changes nothing.
            let forged = ap_key(akm, M1, u64::MAX, [0x99; 32], &[], None);
            assert!(matches!(&sta.on_rx_80211(&forged, &mut rng).unwrap()[..], [SupplicantAction::TxEapol(_)]));
            let wrapped = wrap(&ptk.1, group_data(rsne.clone(), GTK, pmf));
            if akm == WifiAkm::Wpa2PskSha1 {
                assert_eq!(
                    wrapped,
                    hex::<56>(
                        "808b24f54b28077b91965ffae3960acdd9ae75f296eaaea7964aa7a6217c4a840990ccb3e4d23585daa962349ae689f6fdf9900e56cf8005"
                    )
                );
            }
            let m3 = ap_key(akm, M3, 2, ANONCE, &wrapped, Some(&ptk.0));
            let mut bad = m3.clone();
            bad[32 + 81] ^= 1;
            assert_eq!(sta.on_rx_80211(&bad, &mut rng).unwrap_err(), WifiError::MicMismatch);
            let mut bad_wrap = wrapped.clone();
            bad_wrap[0] ^= 1;
            let bad = ap_key(akm, M3, 2, ANONCE, &bad_wrap, Some(&ptk.0));
            assert_eq!(sta.on_rx_80211(&bad, &mut rng).unwrap_err(), WifiError::KeyUnwrapFailed);
            let mut wrong_rsne = rsne.clone();
            wrong_rsne[19] = 1;
            let bad = ap_key(akm, M3, 2, ANONCE, &wrap(&ptk.1, group_data(wrong_rsne, GTK, pmf)), Some(&ptk.0));
            assert_eq!(sta.on_rx_80211(&bad, &mut rng).unwrap_err(), WifiError::BadFrame);
            assert_eq!(sta.wrap_tx_ethernet(&[]).unwrap_err(), WifiError::NotConnected);
            let actions = sta.on_rx_80211(&m3, &mut rng).unwrap();
            assert!(actions.iter().any(|a| matches!(a, SupplicantAction::InstallPairwiseKey { tk } if tk == &ptk.2)));
            assert!(actions.iter().any(|a| matches!(a, SupplicantAction::InstallGroupKey { key_id: 1, gtk: GTK })));
            let message = KeyFrame::parse(&tx(&actions)[32..]).unwrap();
            assert_eq!((message.info, message.replay, message.nonce), (M4 | akm.version(), 2, [0; 32]));
            message.verify(akm, &ptk.0).unwrap();
            assert_eq!(sta.state(), SupplicantState::Connected);
            check_data(&mut sta, &ptk, akm, &m3);
            if pmf {
                let mut deauth = mac::header(0xc0, 0, BROADCAST, AP, AP, 3);
                deauth.extend_from_slice(&[3, 0]);
                assert!(sta.on_rx_80211(&deauth, &mut rng).is_err());
                deauth.extend_from_slice(&[76, 16, 4, 0, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
                let mic = cipher::cmac(&IGTK, &[&deauth[..2], &deauth[4..22], &deauth[24..]].concat());
                assert_eq!(sta.on_rx_80211(&deauth, &mut rng).unwrap_err(), WifiError::MicMismatch);
                deauth[36..44].copy_from_slice(&mic[..8]);
                sta.on_rx_80211(&deauth, &mut rng).unwrap();
                assert_eq!(sta.state(), SupplicantState::Idle);

                let (mut sta, pmk) = associate(akm, &rsne);
                let ptk = akm.ptk(&pmk, AP, STA, &ANONCE, &SNONCE);
                sta.on_rx_80211(&m1, &mut rng).unwrap();
                let m3 = ap_key(akm, M3, 2, ANONCE, &wrap(&ptk.1, group_data(rsne.clone(), GTK, pmf)), Some(&ptk.0));
                sta.on_rx_80211(&m3, &mut rng).unwrap();
                let m1 = ap_key(akm, M1, u64::MAX, [0x99; 32], &[], None);
                assert_eq!(sta.on_rx_80211(&m1, &mut rng).unwrap_err(), WifiError::BadFrame);
                for kind in [0xc0, 0xa0] {
                    let mut deauth = mac::header(kind, 0, STA, AP, AP, 3);
                    deauth.extend_from_slice(&[7, 0]);
                    assert!(matches!(&sta.on_rx_80211(&deauth, &mut rng).unwrap()[..], [SupplicantAction::Disputed]));
                    assert_eq!((sta.state(), sta.heard()), (SupplicantState::Connected, 0));
                }
                let query = sta.sa_query().unwrap();
                let (pn, query) = cipher::ccmp_decrypt(&ptk.2, &query[..24], &query[24..], 0).unwrap();
                assert_eq!(query[..2], [8, 0]);
                let mut answer = mac::header(0xd0, 0, STA, AP, AP, 4);
                answer.extend_from_slice(&[8, 1, query[2], query[3]]);
                assert_eq!(sta.on_rx_80211(&answer, &mut rng).unwrap_err(), WifiError::BadFrame);
                let answered = sta.on_rx_80211(&protect(&answer, &ptk, 1), &mut rng).unwrap();
                assert!(matches!(&answered[..], [SupplicantAction::SaQueryAnswered]));
                assert_eq!(sta.heard(), 1);
                let goodbye = sta.disconnect().unwrap();
                assert_eq!(goodbye[..2], [0xc0, 0x40]);
                assert_eq!(cipher::ccmp_decrypt(&ptk.2, &goodbye[..24], &goodbye[24..], pn).unwrap().1, [3, 0]);
            }
        }
    }

    /// The handshake of the station above, as a FullMAC radio passes it on.
    #[test]
    fn a_fullmac_radio_gets_the_whole_handshake_as_ethernet() {
        let akm = WifiAkm::Wpa2PskSha1;
        // The pre-shared key of "password" and "IEEE" (IEEE 802.11i, annex H.4).
        let pmk = hex("f42c6fc52df0ebef9ebb4b90b38a5f902e83fe1b135a70e23aed762e9710a12e");
        let rsne = mac::association_rsne(akm, false, None);
        let ptk = akm.ptk(&pmk, AP, STA, &ANONCE, &SNONCE);
        let eth = |packet: Vec<u8>| [&STA[..], &AP, &EAPOL, &packet].concat();
        let wrapped = |rsne: &[u8], gtk| wrap(&ptk.1, group_data(rsne.to_vec(), gtk, false));
        let m3 = |replay, data: &[u8]| eth(ap_packet(akm, M3, replay, ANONCE, data, Some(&ptk.0)));
        let sent = |frame: &[u8], flags, replay, nonce, data: &[u8]| {
            assert_eq!(frame[..14], [&AP[..], &STA, &EAPOL].concat());
            let key = KeyFrame::parse(&frame[14..]).unwrap();
            assert_eq!((key.info, key.replay, key.nonce, key.data), (flags | 2, replay, nonce, data));
            key.verify(akm, &ptk.0).unwrap();
        };
        let mut out = [0; 256];
        let mut station = FullMacWpa2Handshake::new(pmk, STA, AP, SNONCE, &rsne);

        // A radio may pad a short frame. A repeated message 1 gets the same answer.
        let mut m1 = eth(ap_packet(akm, M1, 1, ANONCE, &[], None));
        m1.extend([0; 3]);
        for _ in 0..2 {
            assert_eq!(station.handle_eapol_eth(&m1, &mut out), Ok(HandshakeStep::SendM2(135)));
            sent(&out[..135], M2, 1, SNONCE, &rsne);
            assert_eq!(out[14..][MIC], hex::<16>("953139e8bc3c072a42654739ca3919be"));
        }
        // A forged one costs an answer and changes nothing.
        let forged = eth(ap_packet(akm, M1, u64::MAX, [0x99; 32], &[], None));
        assert_eq!(station.handle_eapol_eth(&forged, &mut out), Ok(HandshakeStep::SendM2(135)));

        let good = wrapped(&rsne, GTK);
        let mut bad_mic = m3(2, &good);
        bad_mic[14 + 81] ^= 1;
        let mut bad_wrap = good.clone();
        bad_wrap[0] ^= 1;
        let mut tkip = rsne.clone();
        tkip[7] = 2;
        let (mut other_station, mut other_ap, mut other_type) = (m3(2, &good), m3(2, &good), m3(2, &good));
        (other_station[5], other_ap[11], other_type[13]) = (9, 9, 0);
        for (frame, error) in [
            (bad_mic, WifiError::MicMismatch),
            (m3(2, &bad_wrap), WifiError::KeyUnwrapFailed),
            (m3(2, &wrapped(&tkip, GTK)), WifiError::UnsupportedAkm),
            (m3(2, &wrapped(&[], GTK)), WifiError::BadFrame),
            (m3(2, &wrap(&ptk.1, [&rsne[..], &[0xdd, 0]].concat())), WifiError::BadFrame),
            (eth(ap_packet(WifiAkm::Wpa2PskSha256, M3, 2, ANONCE, &good, Some(&ptk.0))), WifiError::UnsupportedAkm),
            (eth(ap_packet(akm, M1, 2, [0; 32], &[], None)), WifiError::BadFrame),
            (eth(ap_packet(akm, M2, 2, ANONCE, &[], Some(&ptk.0))), WifiError::BadFrame),
            (other_station, WifiError::BadFrame),
            (other_ap, WifiError::BadFrame),
            (other_type, WifiError::BadFrame),
        ] {
            assert_eq!(station.handle_eapol_eth(&frame, &mut out), Err(error));
        }
        for len in 0..m3(2, &good).len() {
            assert_eq!(station.handle_eapol_eth(&m3(2, &good)[..len], &mut out), Err(WifiError::BadFrame), "{len}");
        }
        assert_eq!(station.handle_eapol_eth(&m3(2, &good), &mut out[..112]), Err(WifiError::BufferTooSmall));
        assert!(!station.is_complete());

        let complete = HandshakeStep::Complete { m4_len: 113, ptk: ptk.2, gtk_key_id: 1, gtk: GTK };
        assert_eq!(station.handle_eapol_eth(&m3(2, &good), &mut out), Ok(complete));
        sent(&out[..113], M4, 2, [0; 32], &[]);

        // From now on the keys are in use: a repeated message 3 is only answered, a replayed one not.
        assert_eq!(station.handle_eapol_eth(&m3(3, &good), &mut out), Ok(HandshakeStep::RepeatM4(113)));
        sent(&out[..113], M4, 3, [0; 32], &[]);
        for replay in [1, 2, 3] {
            assert_eq!(station.handle_eapol_eth(&m3(replay, &good), &mut out), Err(WifiError::ReplayDetected));
        }
        let mut forged = m3(9, &good);
        forged[14 + 81] ^= 1;
        assert_eq!(station.handle_eapol_eth(&forged, &mut out), Err(WifiError::MicMismatch));
        assert_eq!(station.handle_eapol_eth(&m1, &mut out), Err(WifiError::ReplayDetected));
        assert_eq!(station.handle_eapol_eth(&m3(4, &good), &mut out), Ok(HandshakeStep::RepeatM4(113)));

        assert_eq!(format!("{complete:?}"), r#"Complete { m4_len: 113, ptk: "<redacted>", gtk_key_id: 1, gtk: "<redacted>" }"#);
        assert_eq!(format!("{station:?}"), r#"FullMacWpa2Handshake { keys: "<redacted>", addresses: "<redacted>", complete: true }"#);
    }
}
