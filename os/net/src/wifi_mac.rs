//! Infrastructure 802.11 MPDUs, RSN information elements and the Ethernet bridge.
//! All frame slices start with frame control and exclude the radio's FCS.
#![forbid(unsafe_code)]

use crate::wifi_sae::{SaeCommit, SaeConfirm, SAE_GROUP_P256};
use crate::wifi_wpa::{WifiAkm, WifiError};
use alloc::{vec, vec::Vec};

pub type Mac = [u8; 6];
pub(crate) const BROADCAST: Mac = [0xff; 6];
pub(crate) const EAPOL: [u8; 2] = [0x88, 0x8e];
const CCMP: [u8; 4] = [0, 0x0f, 0xac, 4];
const BIP_CMAC: [u8; 4] = [0, 0x0f, 0xac, 6];
const SNAP: [u8; 6] = [0xaa, 0xaa, 3, 0, 0, 0];
const MAX_MSDU: usize = 2304; // Maximum nonaggregated IEEE 802.11 MSDU, including LLC.
const TUNNEL: [u8; 6] = [0xaa, 0xaa, 3, 0, 0, 0xf8];
const RATES: &[u8] = &[0x82, 0x84, 0x8b, 0x96, 12, 18, 24, 36];
const EXTENDED_RATES: &[u8] = &[48, 72, 96, 108];
/// The OFDM rates of the 5 GHz band.
const RATES_5GHZ: &[u8] = &[0x8c, 18, 0x98, 36, 0xb0, 72, 96, 108];

fn take<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8], WifiError> {
    let (head, rest) = input.split_at_checked(len).ok_or(WifiError::BadFrame)?;
    *input = rest;
    Ok(head)
}

fn le16(input: &mut &[u8]) -> Result<u16, WifiError> {
    Ok(u16::from_le_bytes(take(input, 2)?.try_into().unwrap()))
}

#[derive(Clone, Copy)]
pub(crate) struct Header {
    pub kind: u8,
    pub flags: u8,
    pub a1: Mac,
    pub a2: Mac,
    pub a3: Mac,
    pub a4: Option<Mac>,
    pub qos: Option<u8>,
    pub len: usize,
    fragment: u8,
}

impl Header {
    pub fn parse(raw: &[u8]) -> Result<Self, WifiError> {
        let mut input = raw;
        let base = take(&mut input, 24)?;
        let kind = base[0];
        let flags = base[1];
        if !matches!(kind & 15, 0 | 8) || (kind & 15 == 0 && flags & 3 != 0) {
            return Err(WifiError::BadFrame);
        }
        let a4 = if flags & 3 == 3 { Some(take(&mut input, 6)?.try_into().unwrap()) } else { None };
        let qos = if kind & 0x8f == 0x88 { Some(take(&mut input, 2)?[0]) } else { None };
        if flags & 0x80 != 0 && (qos.is_some() || kind & 15 == 0) {
            take(&mut input, 4)?;
        }
        Ok(Self {
            kind,
            flags,
            a1: base[4..10].try_into().unwrap(),
            a2: base[10..16].try_into().unwrap(),
            a3: base[16..22].try_into().unwrap(),
            a4,
            qos,
            len: raw.len() - input.len(),
            fragment: base[22] & 15,
        })
    }

    pub fn is_data(&self) -> bool {
        self.kind & 15 == 8
    }
    pub fn is_qos(&self) -> bool {
        self.qos.is_some()
    }
    pub fn protected(&self) -> bool {
        self.flags & 0x40 != 0
    }
    pub fn has_addr4(&self) -> bool {
        self.a4.is_some()
    }

    pub fn single_msdu(&self) -> bool {
        matches!(self.kind, 0x08 | 0x88) && self.unfragmented() && self.qos.unwrap_or(0) & 0x80 == 0
    }

    pub fn unfragmented(&self) -> bool {
        self.flags & 4 == 0 && self.fragment == 0
    }

    fn destination_source(&self) -> (Mac, Mac) {
        match self.flags & 3 {
            0 => (self.a1, self.a2),
            1 => (self.a3, self.a2),
            2 => (self.a1, self.a3),
            _ => (self.a3, self.a4.unwrap()),
        }
    }
}

pub(crate) fn header(kind: u8, flags: u8, a1: Mac, a2: Mac, a3: Mac, sequence: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(24);
    put_header(&mut out, kind, flags, a1, a2, a3, sequence);
    out
}

fn put_header(out: &mut Vec<u8>, kind: u8, flags: u8, a1: Mac, a2: Mac, a3: Mac, sequence: u16) {
    out.extend_from_slice(&[kind, flags, 0, 0]);
    out.extend_from_slice(&a1);
    out.extend_from_slice(&a2);
    out.extend_from_slice(&a3);
    out.extend_from_slice(&(sequence << 4).to_le_bytes());
}

pub(crate) fn ie<'a>(input: &mut &'a [u8]) -> Result<(u8, &'a [u8]), WifiError> {
    let prefix = take(input, 2)?;
    Ok((prefix[0], take(input, prefix[1] as usize)?))
}

fn put_ie(out: &mut Vec<u8>, id: u8, data: &[u8]) {
    out.extend_from_slice(&[id, u8::try_from(data.len()).unwrap()]);
    out.extend_from_slice(data);
}

fn suite_list<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], WifiError> {
    let n = usize::from(le16(input)?);
    if n == 0 {
        return Err(WifiError::BadFrame);
    }
    take(input, n * 4)
}

#[derive(Debug)]
pub struct Rsn<'a> {
    group: &'a [u8],
    pairwise: &'a [u8],
    akms: &'a [u8],
    pub capabilities: u16,
    group_mgmt: &'a [u8],
}

impl<'a> Rsn<'a> {
    /// Parses the value of element 48 (without its ID and length).
    pub fn parse(mut input: &'a [u8]) -> Result<Self, WifiError> {
        if le16(&mut input)? != 1 {
            return Err(WifiError::BadFrame);
        }
        let group = take(&mut input, 4)?;
        let pairwise = suite_list(&mut input)?;
        let akms = suite_list(&mut input)?;
        let capabilities = if input.is_empty() { 0 } else { le16(&mut input)? };
        if !input.is_empty() {
            let count = usize::from(le16(&mut input)?);
            take(&mut input, count * 16)?;
        }
        let group_mgmt = if input.is_empty() { &BIP_CMAC } else { take(&mut input, 4)? };
        if !input.is_empty() || capabilities & 0xc0 == 0x40 {
            return Err(WifiError::BadFrame);
        }
        Ok(Self { group, pairwise, akms, capabilities, group_mgmt })
    }

    pub fn supports(&self, akm: WifiAkm) -> bool {
        let needs_pmf = self.capabilities & 0x40 != 0 || akm == WifiAkm::Wpa3Sae;
        (!needs_pmf || self.pmf())
            && self.group == CCMP
            && self.pairwise.chunks_exact(4).any(|s| s == CCMP)
            && self.akms.chunks_exact(4).any(|s| s == [0, 0xf, 0xac, akm.selector()])
    }

    pub(crate) fn pmf(&self) -> bool {
        self.capabilities & 0x80 != 0 && self.group_mgmt == BIP_CMAC
    }
}

pub(crate) fn association_rsne(akm: WifiAkm, pmf: bool, pmkid: Option<&[u8; 16]>) -> Vec<u8> {
    let mut value = vec![1, 0, 0, 15, 172, 4, 1, 0, 0, 15, 172, 4, 1, 0, 0, 15, 172, akm.selector()];
    let capabilities = if akm == WifiAkm::Wpa3Sae {
        0xc0u16
    } else if pmf {
        0x80
    } else {
        0
    };
    value.extend_from_slice(&capabilities.to_le_bytes());
    if pmf || pmkid.is_some() {
        value.extend_from_slice(&u16::from(pmkid.is_some()).to_le_bytes());
        if let Some(id) = pmkid {
            value.extend_from_slice(id);
        }
        if pmf {
            value.extend_from_slice(&BIP_CMAC);
        }
    }
    let mut ie = Vec::new();
    put_ie(&mut ie, 48, &value);
    ie
}

pub struct Beacon<'a> {
    pub bssid: Mac,
    /// Empty or all zero for a hidden network.
    pub ssid: &'a [u8],
    /// The channel the access point names. A receiver also hears its neighbours.
    pub channel: Option<u8>,
    /// `None` without the element, and for one this station cannot read.
    pub rsn: Option<Rsn<'a>>,
    pub(crate) rsn_value: &'a [u8],
    pub(crate) rates: &'a [u8],
    pub(crate) extended_rates: &'a [u8],
    pub(crate) wmm: bool,
    pub(crate) capabilities: u16,
    wpa1: bool,
}

impl Beacon<'_> {
    pub fn supports(&self, akm: WifiAkm) -> bool {
        let privacy = self.capabilities & 0x10 != 0;
        match (&self.rsn, akm) {
            (_, WifiAkm::Open) => !privacy && !self.wpa1 && self.rsn_value.is_empty(),
            (Some(rsn), _) => privacy && rsn.supports(akm),
            (None, _) => false,
        }
    }

    /// The strongest method this station shares with the network.
    pub fn best_akm(&self) -> Option<WifiAkm> {
        [WifiAkm::Wpa3Sae, WifiAkm::Wpa2PskSha256, WifiAkm::Wpa2PskSha1, WifiAkm::Open].into_iter().find(|&akm| self.supports(akm))
    }
}

fn wmm_parameter(value: &[u8]) -> bool {
    value.len() == 24 && value.starts_with(&[0, 0x50, 0xf2, 2, 1, 1])
}

/// Beacon and probe response have identical fixed fields and tagged parameters.
pub fn parse_beacon(frame: &[u8]) -> Result<Beacon<'_>, WifiError> {
    let h = Header::parse(frame)?;
    if !matches!(h.kind, 0x80 | 0x50) || !h.unfragmented() || h.a2 != h.a3 {
        return Err(WifiError::BadFrame);
    }
    let mut body = &frame[h.len..];
    let fixed = take(&mut body, 12)?;
    let capabilities = u16::from_le_bytes([fixed[10], fixed[11]]);
    let (mut ssid, mut rsn, mut rates, mut channel) = (None, None, None, None);
    let mut wpa1 = false;
    let mut extended_rates = &[][..];
    let mut wmm = false;
    while !body.is_empty() {
        let (id, value) = ie(&mut body)?;
        match id {
            0 if ssid.is_none() && value.len() <= 32 => ssid = Some(value),
            1 if rates.is_none() && (1..=8).contains(&value.len()) => rates = Some(value),
            // DS parameter set, and the primary channel of HT operation.
            3 | 61 if !value.is_empty() => channel = channel.or(Some(value[0])),
            48 if rsn.is_none() => rsn = Some(value),
            50 => extended_rates = value,
            221 if wmm_parameter(value) || (value.len() == 7 && value.starts_with(&[0, 0x50, 0xf2, 2, 0, 1])) => wmm = true,
            221 if value.starts_with(&[0, 0x50, 0xf2, 1]) => wpa1 = true,
            0 | 1 | 48 => return Err(WifiError::BadFrame),
            _ => {}
        }
    }
    let rsn_value = rsn.unwrap_or(&[]);
    Ok(Beacon {
        bssid: h.a3,
        ssid: ssid.ok_or(WifiError::BadFrame)?,
        channel,
        rsn: Rsn::parse(rsn_value).ok(),
        rsn_value,
        rates: rates.ok_or(WifiError::BadFrame)?,
        extended_rates,
        capabilities,
        wmm,
        wpa1,
    })
}

/// Asks for one network, or with an empty SSID for all of them.
pub fn probe_request(sta: Mac, ssid: &[u8], five_ghz: bool, seq: u16) -> Vec<u8> {
    let mut out = header(0x40, 0, BROADCAST, sta, BROADCAST, seq);
    put_ie(&mut out, 0, ssid);
    if five_ghz {
        put_ie(&mut out, 1, RATES_5GHZ);
    } else {
        put_ie(&mut out, 1, RATES);
        put_ie(&mut out, 50, EXTENDED_RATES);
    }
    out
}

/// A Null frame, whose Power Management bit tells the access point to hold frames back.
pub(crate) fn null(sta: Mac, ap: Mac, seq: u16, sleeping: bool) -> Vec<u8> {
    header(0x48, if sleeping { 0x11 } else { 1 }, ap, sta, ap, seq)
}

pub(crate) fn auth_frame(da: Mac, sa: Mac, ap: Mac, seq: u16, alg: u16, transaction: u16, data: &[u8]) -> Vec<u8> {
    let mut out = header(0xb0, 0, da, sa, ap, seq);
    out.extend_from_slice(&alg.to_le_bytes());
    out.extend_from_slice(&transaction.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(data);
    out
}

pub(crate) fn auth_fields(mut input: &[u8]) -> Result<(u16, u16, u16, &[u8]), WifiError> {
    Ok((le16(&mut input)?, le16(&mut input)?, le16(&mut input)?, input))
}

impl SaeCommit {
    pub(crate) fn encode(&self, token: &[u8]) -> Vec<u8> {
        let mut out = self.group.to_le_bytes().to_vec();
        out.extend_from_slice(token);
        out.extend_from_slice(&self.scalar);
        out.extend_from_slice(&self.element);
        out
    }

    pub(crate) fn decode(mut input: &[u8]) -> Result<Self, WifiError> {
        let group = le16(&mut input)?;
        if group != SAE_GROUP_P256 || input.len() != 96 {
            return Err(WifiError::SaeFailed);
        }
        Ok(Self { group, scalar: input[..32].try_into().unwrap(), element: input[32..].try_into().unwrap() })
    }
}

impl SaeConfirm {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = self.send_confirm.to_le_bytes().to_vec();
        out.extend_from_slice(&self.confirm);
        out
    }

    pub(crate) fn decode(mut input: &[u8]) -> Result<Self, WifiError> {
        Ok(Self { send_confirm: le16(&mut input)?, confirm: input.try_into().map_err(|_| WifiError::BadFrame)? })
    }
}

pub(crate) fn association(sta: Mac, ap: Mac, seq: u16, ssid: &[u8], profile: &Network, rsne: &[u8]) -> Vec<u8> {
    let mut out = header(0, 0, ap, sta, ap, seq);
    // ESS, and the AP's Privacy, short preamble and short slot time.
    out.extend_from_slice(&(1 | (profile.capabilities & 0x0430)).to_le_bytes());
    out.extend_from_slice(&10u16.to_le_bytes());
    put_ie(&mut out, 0, ssid);
    put_ie(&mut out, 1, &profile.rates);
    if !profile.extended_rates.is_empty() {
        put_ie(&mut out, 50, &profile.extended_rates);
    }
    out.extend_from_slice(rsne);
    if profile.wmm {
        put_ie(&mut out, 221, &[0, 0x50, 0xf2, 2, 0, 1, 0]);
    }
    out
}

#[derive(Default)]
pub(crate) struct Network {
    pub rsn_value: Vec<u8>,
    pub pmf: bool,
    pub wmm: bool,
    rates: Vec<u8>,
    extended_rates: Vec<u8>,
    capabilities: u16,
}

/// The AP's association ID, and whether it accepted WMM.
pub(crate) fn association_response(mut input: &[u8]) -> Result<(u16, bool), WifiError> {
    let fixed = take(&mut input, 6)?;
    let status = u16::from_le_bytes([fixed[2], fixed[3]]);
    if status != 0 {
        return Err(WifiError::AssocRejected(status));
    }
    let aid = u16::from_le_bytes([fixed[4], fixed[5]]) & 0x3fff;
    if !(1..=2007).contains(&aid) {
        return Err(WifiError::BadFrame);
    }
    let mut wmm = false;
    while !input.is_empty() {
        let (id, value) = ie(&mut input)?;
        wmm |= id == 221 && wmm_parameter(value);
    }
    Ok((aid, wmm))
}

impl From<&Beacon<'_>> for Network {
    fn from(b: &Beacon<'_>) -> Self {
        Self {
            rsn_value: b.rsn_value.to_vec(),
            pmf: b.rsn.as_ref().is_some_and(Rsn::pmf),
            wmm: b.wmm,
            rates: b.rates.to_vec(),
            extended_rates: b.extended_rates.to_vec(),
            capabilities: b.capabilities,
        }
    }
}

fn tunnel_type(kind: [u8; 2]) -> bool {
    matches!(kind, [0x80, 0xf3] | [0x81, 0x37])
}

/// Encapsulate an Ethernet II frame, or an 802.3 length frame carrying its own LLC: what goes
/// before the payload, and the payload.
pub(crate) fn llc(eth: &[u8]) -> Result<(&'static [u8], &[u8]), WifiError> {
    let kind: [u8; 2] = eth.get(12..14).ok_or(WifiError::BadFrame)?.try_into().unwrap();
    let len = u16::from_be_bytes(kind) as usize;
    if len <= 1500 {
        return Ok((&[], eth.get(14..14 + len).ok_or(WifiError::BadFrame)?));
    }
    if len < 1536 || eth.len() - 6 > MAX_MSDU {
        return Err(WifiError::BadFrame);
    }
    Ok((if tunnel_type(kind) { &TUNNEL } else { &SNAP }, &eth[12..]))
}

/// Writes the Ethernet frame of a data frame into `out`, over what it held.
pub(crate) fn ethernet(h: &Header, payload: &[u8], out: &mut Vec<u8>) -> Result<(), WifiError> {
    if !h.single_msdu() || payload.len() > MAX_MSDU {
        return Err(WifiError::BadFrame);
    }
    let (da, sa) = h.destination_source();
    out.clear();
    out.reserve(14 + payload.len());
    out.extend_from_slice(&da);
    out.extend_from_slice(&sa);
    if payload.len() >= 8 && (payload[..6] == TUNNEL || (payload[..6] == SNAP && !tunnel_type([payload[6], payload[7]]))) {
        if u16::from_be_bytes([payload[6], payload[7]]) < 1536 {
            return Err(WifiError::BadFrame);
        }
        out.extend_from_slice(&payload[6..]);
    } else {
        if payload.len() > 1500 {
            return Err(WifiError::BadFrame);
        }
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        out.extend_from_slice(payload);
    }
    Ok(())
}

pub(crate) fn put_data_header(out: &mut Vec<u8>, sta: Mac, ap: Mac, da: Mac, seq: u16, qos: bool, protected: bool) {
    let flags = if protected { 0x41 } else { 1 };
    put_header(out, if qos { 0x88 } else { 8 }, flags, ap, sta, da, seq);
    if qos {
        out.extend_from_slice(&[0, 0]);
    }
}

pub(crate) fn eapol_data(sta: Mac, ap: Mac, seq: u16, eapol: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(32 + eapol.len());
    put_data_header(&mut frame, sta, ap, ap, seq, false, false);
    frame.extend_from_slice(&SNAP);
    frame.extend_from_slice(&EAPOL);
    frame.extend_from_slice(eapol);
    frame
}

const KEY_HDR: usize = 99;
pub(crate) const MIC: core::ops::Range<usize> = 81..97;

pub(crate) struct KeyFrame<'a> {
    pub packet: &'a [u8],
    pub info: u16,
    pub replay: u64,
    pub nonce: [u8; 32],
    pub key_len: u16,
    pub data: &'a [u8],
}

impl<'a> KeyFrame<'a> {
    pub fn parse(packet: &'a [u8]) -> Result<Self, WifiError> {
        if packet.len() < KEY_HDR || !matches!(packet[0], 1..=3) || packet[1] != 3 || packet[4] != 2 {
            return Err(WifiError::BadFrame);
        }
        let len = |at| u16::from_be_bytes([packet[at], packet[at + 1]]);
        let size = usize::from(len(2)) + 4;
        // An Ethernet transport may pad a short frame; only EAPOL's own length is authenticated.
        let packet = packet.get(..size).ok_or(WifiError::BadFrame)?;
        if size < KEY_HDR || usize::from(len(97)) + KEY_HDR != size {
            return Err(WifiError::BadFrame);
        }
        Ok(Self {
            packet,
            info: len(5),
            key_len: len(7),
            replay: u64::from_be_bytes(packet[9..17].try_into().unwrap()),
            nonce: packet[17..49].try_into().unwrap(),
            data: &packet[KEY_HDR..],
        })
    }

    pub fn verify(&self, akm: WifiAkm, kck: &[u8; 16]) -> Result<(), WifiError> {
        let mut input = self.packet.to_vec();
        input[MIC].fill(0);
        if !crate::crypto::constant_time_eq(&akm.mic(kck, &input), &self.packet[MIC]) {
            return Err(WifiError::MicMismatch);
        }
        Ok(())
    }

    pub fn rsc(&self) -> Result<u64, WifiError> {
        let rsc = u64::from_le_bytes(self.packet[65..73].try_into().unwrap());
        if rsc > crate::wifi_ccmp::MAX_PN {
            return Err(WifiError::BadFrame);
        }
        Ok(rsc)
    }

    pub fn reply(&self, akm: WifiAkm, flags: u16, kck: &[u8; 16], nonce: [u8; 32], data: &[u8]) -> Vec<u8> {
        let mut out = vec![0; KEY_HDR];
        out[0] = self.packet[0];
        out[1] = 3;
        out[2..4].copy_from_slice(&((KEY_HDR + data.len() - 4) as u16).to_be_bytes());
        out[4] = 2;
        out[5..7].copy_from_slice(&(flags | akm.version()).to_be_bytes());
        out[9..17].copy_from_slice(&self.replay.to_be_bytes());
        out[17..49].copy_from_slice(&nonce);
        out[97..99].copy_from_slice(&(data.len() as u16).to_be_bytes());
        out.extend_from_slice(data);
        let tag = akm.mic(kck, &out);
        out[MIC].copy_from_slice(&tag);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wifi_mac_beacon_rsn_parse_and_llc_snap_ethernet_bridge() {
        let ap = [2, 0, 0, 0, 0, 1];
        let sta = [2, 0, 0, 0, 0, 2];
        let mut b = header(0x80, 0, BROADCAST, ap, ap, 0);
        b.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 100, 0, 0x11, 0]);
        put_ie(&mut b, 0, b"IEEE");
        put_ie(&mut b, 1, RATES);
        put_ie(&mut b, 48, &[1, 0, 0, 15, 172, 4, 1, 0, 0, 15, 172, 4, 2, 0, 0, 15, 172, 2, 0, 15, 172, 8, 0x80, 0]);
        let beacon = parse_beacon(&b).unwrap();
        assert_eq!(beacon.ssid, b"IEEE");
        assert_eq!(beacon.bssid, ap);
        assert!(beacon.supports(WifiAkm::Wpa2PskSha1));
        assert_eq!(beacon.best_akm(), Some(WifiAkm::Wpa3Sae));
        assert!(!beacon.supports(WifiAkm::Wpa2PskSha256));
        // Only a cut before the RSNE leaves a whole beacon, of a network this station refuses.
        let bare = b.len() - 26;
        for n in 0..b.len() {
            match parse_beacon(&b[..n]) {
                Ok(beacon) => assert_eq!((n, beacon.best_akm()), (bare, None)),
                Err(_) => assert_ne!(n, bare),
            }
        }
        let mut open = b[..bare].to_vec();
        open[34] = 1;
        put_ie(&mut open, 3, &[11]);
        let beacon = parse_beacon(&open).unwrap();
        assert_eq!((beacon.best_akm(), beacon.channel), (Some(WifiAkm::Open), Some(11)));
        put_ie(&mut open, 221, &[0, 0x50, 0xf2, 1, 1, 0]);
        assert_eq!(parse_beacon(&open).unwrap().best_akm(), None);
        let da = [2, 3, 4, 5, 6, 7];
        let mut eth = [&da[..], &sta, &[8, 0, 0x45, 1, 2, 3]].concat();
        let mut data = Vec::new();
        put_data_header(&mut data, sta, ap, da, 123, true, false);
        assert_eq!(&data[22..], &[0xb0, 7, 0, 0]);
        let parsed = Header::parse(&data).unwrap();
        assert_eq!(llc(&eth).unwrap(), (&[0xaa, 0xaa, 3, 0, 0, 0][..], &[8, 0, 0x45, 1, 2, 3][..]));
        // Ethernet II, a type of the bridge tunnel, and a length with its own LLC.
        let mut back = vec![9; 99];
        for kind in [[8, 0], [0x81, 0x37], [0, 4]] {
            eth[12..14].copy_from_slice(&kind);
            let (prefix, payload) = llc(&eth).unwrap();
            ethernet(&parsed, &[prefix, payload].concat(), &mut back).unwrap();
            assert_eq!(back, eth);
        }
    }
}
