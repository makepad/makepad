//! Infrastructure station SME and RSN supplicant. The caller supplies raw MPDUs
//! (without FCS) and a cryptographic RNG. Both Tx variants contain complete MPDUs.
//! This data path owns CCMP encryption and PN allocation. A radio transmitting its
//! protected MPDUs must pass them through with software-provided ciphertext intact.
#![forbid(unsafe_code)]

use crate::crypto::constant_time_eq;
use crate::wifi_ccmp::{self as cipher, Ptk, MAX_PN};
use crate::wifi_mac::{self as mac, Header, KeyFrame, Mac, Network, BROADCAST, EAPOL};
use crate::wifi_sae::{SaeCommit, SaeConfirm, SaePeer, SAE_GROUP_P256};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiAkm {
    Wpa2PskSha1,
    Wpa2PskSha256,
    Wpa3Sae,
}

impl WifiAkm {
    pub(crate) fn selector(self) -> u8 {
        match self {
            Self::Wpa2PskSha1 => 2,
            Self::Wpa2PskSha256 => 6,
            Self::Wpa3Sae => 8,
        }
    }
    pub(crate) fn version(self) -> u16 {
        match self {
            Self::Wpa2PskSha1 => 2,
            Self::Wpa2PskSha256 => 3,
            Self::Wpa3Sae => 0,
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
}

#[cfg_attr(test, derive(Debug))]
pub enum SupplicantAction {
    TxMgmt(Vec<u8>),
    TxEapol(Vec<u8>),
    InstallPairwiseKey { tk: [u8; 16] },
    InstallGroupKey { key_id: u8, gtk: [u8; 16] },
    RxEthernet(Vec<u8>),
    StateChanged(SupplicantState),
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

struct Pending {
    anonce: [u8; 32],
    snonce: [u8; 32],
    ptk: Ptk,
    m1_replay: u64,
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
}

impl Link {
    fn seal(&mut self, mut header: Vec<u8>, plain: &[u8]) -> Result<Vec<u8>, WifiError> {
        if self.tx_pn >= MAX_PN {
            return Err(WifiError::ReplayDetected);
        }
        header[1] |= 0x40;
        let pn = self.tx_pn + 1;
        let sealed = cipher::ccmp_encrypt(&self.ptk.2, 0, pn, &header, plain);
        if sealed.is_empty() {
            return Err(WifiError::BadFrame);
        }
        self.tx_pn = pn;
        header.extend_from_slice(&sealed);
        Ok(header)
    }

    fn open(&mut self, h: &Header, raw: &[u8]) -> Result<Vec<u8>, WifiError> {
        let (hdr, body) = raw.split_at(h.len);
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
        let (pn, plain) = cipher::ccmp_decrypt(&rx.key, hdr, body, rx.pn).ok_or(WifiError::MicMismatch)?;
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
        let mut input = vec![h.kind, h.flags & !0x38];
        input.extend_from_slice(&frame[4..22]);
        input.extend_from_slice(&body[..body.len() - 8]);
        input.extend_from_slice(&[0; 8]);
        if !constant_time_eq(&cipher::cmac(&key.key, &input)[..8], &mmie[10..]) {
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
    seq: u16,
    ssid: Vec<u8>,
    akm: WifiAkm,
    network: Network,
    rsne: Vec<u8>,
    sae: Option<SaePeer>,
    commit: Option<SaeCommit>,
    pmkid: Option<[u8; 16]>,
    pmk: [u8; 32],
    pending: Option<Pending>,
    link: Option<Link>,
}

impl WifiSupplicant {
    pub fn new(own_mac: Mac) -> Self {
        Self {
            state: SupplicantState::Idle,
            sta: own_mac,
            ap: [0; 6],
            seq: 0,
            ssid: Vec::new(),
            akm: WifiAkm::Wpa2PskSha1,
            network: Network::default(),
            rsne: Vec::new(),
            sae: None,
            commit: None,
            pmkid: None,
            pmk: [0; 32],
            pending: None,
            link: None,
        }
    }

    pub fn state(&self) -> SupplicantState {
        self.state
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
        } else {
            if !(8..=63).contains(&passphrase.len()) {
                return vec![SupplicantAction::StateChanged(self.state)];
            }
            self.pmk = cipher::wpa2_pmk(passphrase, ssid);
        }
        self.ap = bssid;
        self.akm = akm;
        self.ssid = ssid.to_vec();
        self.state = SupplicantState::Scanning;
        vec![SupplicantAction::StateChanged(self.state), SupplicantAction::TxMgmt(mac::probe_request(self.sta, ssid, self.seq()))]
    }

    fn scanning(&mut self, raw: &[u8], rng: &mut impl FnMut(&mut [u8; 32])) -> Result<Vec<SupplicantAction>, WifiError> {
        let beacon = mac::parse_beacon(raw)?;
        if beacon.ssid != self.ssid || beacon.capabilities & 0x13 != 0x11 {
            return Ok(Vec::new());
        }
        if !beacon.rsn.supports(self.akm) {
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
        self.rsne = mac::association_rsne(self.akm, self.network.pmf, self.pmkid.as_ref());
        let seq = self.seq();
        let out = mac::association(self.sta, self.ap, seq, &self.ssid, &self.network, &self.rsne);
        self.state = SupplicantState::Associating;
        Ok(vec![SupplicantAction::StateChanged(self.state), SupplicantAction::TxMgmt(out)])
    }

    pub fn on_rx_80211(&mut self, frame: &[u8], rng: &mut impl FnMut(&mut [u8; 32])) -> Result<Vec<SupplicantAction>, WifiError> {
        let h = Header::parse(frame)?;
        if self.state == SupplicantState::Idle || h.a2 != self.ap || (h.a1 != self.sta && h.a1[0] & 1 == 0) {
            return Ok(Vec::new());
        }
        if h.is_data() {
            if h.flags & 3 != 2 || !h.single_msdu() {
                return Err(WifiError::BadFrame);
            }
            let clear;
            let body = if h.protected() {
                clear = self.link.as_mut().ok_or(WifiError::NotConnected)?.open(&h, frame)?;
                &clear[..]
            } else {
                &frame[h.len..]
            };
            let eth = mac::ethernet(&h, body)?;
            if eth[12..14] == EAPOL {
                if h.a1 != self.sta || h.a3 != self.ap {
                    return Err(WifiError::BadFrame);
                }
                return self.eapol(&eth[14..], rng);
            }
            if !h.protected() {
                return Err(WifiError::BadFrame);
            }
            return Ok(vec![SupplicantAction::RxEthernet(eth)]);
        }
        if h.a3 != self.ap || !h.unfragmented() {
            return Err(WifiError::BadFrame);
        }
        let body = &frame[h.len..];
        if matches!(h.kind, 0xc0 | 0xa0 | 0xd0) {
            return self.robust_mgmt(&h, frame);
        }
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
                    Ok(wmm) => self.network.wmm &= wmm,
                    Err(rejected @ WifiError::AssocRejected(_)) => {
                        self.reset();
                        return Err(rejected);
                    }
                    Err(e) => return Err(e),
                }
                self.state = SupplicantState::HandshakeMsg1;
                Ok(vec![SupplicantAction::StateChanged(self.state)])
            }
            _ => Ok(Vec::new()),
        }
    }

    fn robust_mgmt(&mut self, h: &Header, frame: &[u8]) -> Result<Vec<SupplicantAction>, WifiError> {
        let clear;
        let body = if self.network.pmf && self.link.is_some() {
            let link = self.link.as_mut().unwrap();
            if h.a1 == self.sta && h.protected() {
                clear = link.open(h, frame)?;
                &clear[..]
            } else if h.a1[0] & 1 != 0 && !h.protected() {
                link.verify_bip(frame, h)?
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
                let hdr = mac::header(0xd0, 0x40, self.ap, self.sta, self.ap, self.seq());
                let response = self.link.as_mut().unwrap().seal(hdr, &[8, 1, body[2], body[3]])?;
                return Ok(vec![SupplicantAction::TxMgmt(response)]);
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
            frame = self.link.as_mut().ok_or(WifiError::NotConnected)?.seal(frame, &body)?;
        }
        Ok(SupplicantAction::TxEapol(frame))
    }

    fn eapol(&mut self, bytes: &[u8], rng: &mut impl FnMut(&mut [u8; 32])) -> Result<Vec<SupplicantAction>, WifiError> {
        use SupplicantState::*;
        if !matches!(self.state, HandshakeMsg1 | HandshakeMsg3 | Connected) {
            return Err(WifiError::NotConnected);
        }
        let key = KeyFrame::parse(bytes)?;
        if key.info & 7 != self.akm.version() {
            return Err(WifiError::UnsupportedAkm);
        }
        match key.info & !7 {
            M1 if key.key_len == 16 => self.message1(&key, rng),
            M3 if key.key_len == 16 => self.message3(&key),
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
        if let Some(p) = &self.pending {
            if key.replay < p.m1_replay || (key.replay == p.m1_replay && key.nonce != p.anonce) {
                return Err(WifiError::ReplayDetected);
            }
        }
        let (snonce, ptk) = if let Some(p) = self.pending.as_ref().filter(|p| p.anonce == key.nonce) {
            (p.snonce, p.ptk)
        } else {
            let mut snonce = [0; 32];
            rng(&mut snonce);
            if snonce == [0; 32] || snonce == key.nonce {
                return Err(WifiError::BadFrame);
            }
            let ptk = self.akm.ptk(&self.pmk, self.ap, self.sta, &key.nonce, &snonce);
            (snonce, ptk)
        };
        let packet = key.reply(self.akm, M2, &ptk.0, snonce, &self.rsne);
        let tx = self.tx_eapol(&packet, self.link.is_some())?;
        self.pending = Some(Pending { snonce, anonce: key.nonce, ptk, m1_replay: key.replay });
        self.state = SupplicantState::HandshakeMsg3;
        Ok(vec![tx, SupplicantAction::StateChanged(self.state)])
    }

    fn message3(&mut self, key: &KeyFrame<'_>) -> Result<Vec<SupplicantAction>, WifiError> {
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
                return Ok(vec![self.tx_eapol(&packet, false)?]);
            }
            if key.replay == link.replay {
                return Err(WifiError::ReplayDetected);
            }
        }
        let pending = self.pending.as_ref().ok_or(WifiError::BadFrame)?;
        if key.replay <= pending.m1_replay {
            return Err(WifiError::ReplayDetected);
        }
        if key.nonce != pending.anonce {
            return Err(WifiError::BadFrame);
        }
        let ptk = pending.ptk;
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
        };
        link.group_keys(keys, &mut actions);
        self.pending = None;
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
        if self.link.is_none() {
            return Err(WifiError::NotConnected);
        }
        let data = mac::llc(eth_frame)?;
        if eth_frame[6..12] != self.sta {
            return Err(WifiError::BadFrame);
        }
        let da = eth_frame[..6].try_into().unwrap();
        let hdr = mac::data_header(self.sta, self.ap, da, self.seq(), self.network.wmm, true);
        self.link.as_mut().unwrap().seal(hdr, &data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Aes128;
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
        from_ap(STA, &packet)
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

    fn check_data(sta: &mut WifiSupplicant, ptk: &Ptk, akm: WifiAkm, m3: &[u8]) {
        let mut rng = |_: &mut [u8; 32]| panic!("unexpected random sample");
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
        let retry = sta.on_rx_80211(m3, &mut rng).unwrap();
        assert!(matches!(&retry[..], [SupplicantAction::TxEapol(_)]));
        for old in [&data, &seal(&hdr, &ptk.2, 0, pn - 1), &group] {
            assert_eq!(sta.on_rx_80211(old, &mut rng).unwrap_err(), WifiError::ReplayDetected);
        }
        let outbound = sta.wrap_tx_ethernet(&eth).unwrap();
        assert_eq!(cipher::ccmp_key_pn(&outbound[h.len..]), Some((0, 2)));
        let mut alias = group_data(Vec::new(), GTK, false);
        alias[6] = 2;
        let same_gtk = ap_key(akm, GROUP1, 3, [0; 32], &wrap(&ptk.1, alias), Some(&ptk.0));
        sta.on_rx_80211(&same_gtk, &mut rng).unwrap();
        assert_eq!(sta.on_rx_80211(&seal(&multicast, &GTK, 2, 5), &mut rng).unwrap_err(), WifiError::ReplayDetected);
        sta.on_rx_80211(&seal(&multicast, &GTK, 2, 6), &mut rng).unwrap();
        assert_eq!(sta.on_rx_80211(&seal(&multicast, &GTK, 1, 6), &mut rng).unwrap_err(), WifiError::ReplayDetected);
        let new_gtk = wrap(&ptk.1, group_data(Vec::new(), [0xc5; 16], false));
        let rekey = ap_key(akm, GROUP1, 4, [0; 32], &new_gtk, Some(&ptk.0));
        let actions = sta.on_rx_80211(&rekey, &mut rng).unwrap();
        assert!(actions.iter().any(|a| matches!(a, SupplicantAction::InstallGroupKey {key_id:1, gtk} if *gtk == [0xc5;16])));
        assert!(matches!(&sta.on_rx_80211(&rekey, &mut rng).unwrap()[..], [SupplicantAction::TxEapol(_)]));
        assert_eq!(sta.on_rx_80211(m3, &mut rng).unwrap_err(), WifiError::ReplayDetected);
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
            }
        }
    }
}
