//! RTP in, H.264 and VP8 access units out (RFC 3550, RFC 6184, RFC 7741).
//!
//! Packets go into a reorder buffer by their extended sequence number and
//! come out in order; the stream's first packet sets where it starts. A missing packet is asked for again (a NACK) at once;
//! when it has not come by the time the hole is `reorder_wait` old, it is
//! given up: the access unit it was part of cannot be decoded, and neither
//! can anything after it until the next keyframe, so those are dropped and a
//! keyframe is asked for (a PLI). A decoder never sees a broken picture.
//! At most [`MAX_HOLES`] holes are waited for at once: a wider loss burst,
//! or a sender jumping far ahead, gives them all up at once with one PLI
//! instead of a NACK per hole. An access unit past [`MAX_ACCESS_UNIT`]
//! bytes (a sender that never ends one) is dropped the same way.
//!
//! Depacketizing: single NAL unit packets, STAP-A and FU-A
//! (packetization-mode 1). Each access unit is Annex-B (00 00 00 01 before
//! every NAL unit), complete at the packet with the marker bit, or at the
//! first packet of the next timestamp when the marker was lost.

use std::collections::BTreeMap;

/// What the receiver needs of an RTP packet's header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RtpHeader {
    pub marker: bool,
    pub payload_type: u8,
    pub seq: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    /// The payload is `packet[payload.0..payload.1]` (padding removed).
    pub payload: (usize, usize),
}

/// The header of an RTP version 2 packet; None when it is not one.
pub fn parse(packet: &[u8]) -> Option<RtpHeader> {
    if packet.len() < 12 || packet[0] >> 6 != 2 {
        return None;
    }
    let csrcs = (packet[0] & 0x0f) as usize;
    let mut start = 12 + 4 * csrcs;
    if packet[0] & 0x10 != 0 {
        let words = u16::from_be_bytes([*packet.get(start + 2)?, *packet.get(start + 3)?]) as usize;
        start += 4 + 4 * words;
    }
    let mut end = packet.len();
    if packet[0] & 0x20 != 0 {
        end = end.checked_sub(*packet.last()? as usize)?;
    }
    if start > end {
        return None;
    }
    Some(RtpHeader {
        marker: packet[1] & 0x80 != 0,
        payload_type: packet[1] & 0x7f,
        seq: u16::from_be_bytes([packet[2], packet[3]]),
        timestamp: u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]),
        ssrc: u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]),
        payload: (start, end),
    })
}

/// A header extension of a packet: its negotiated ID and its value.
pub type Extension<'a> = (u8, &'a [u8]);

/// Write an RTP header into reusable storage, with the header extensions asked for.
/// RFC 8285 uses the two-byte form for IDs or lengths outside the one-byte form's range.
fn write_header(out: &mut Vec<u8>, pt: u8, seq: u16, timestamp: u32, ssrc: u32, marker: bool, extensions: &[Extension]) -> bool {
    if pt > 127 || extensions.iter().any(|(id, value)| *id == 0 || value.is_empty() || value.len() > 255) {
        return false;
    }
    out.clear();
    out.extend_from_slice(&[if extensions.is_empty() { 0x80 } else { 0x90 }, pt | ((marker as u8) << 7)]);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&timestamp.to_be_bytes());
    out.extend_from_slice(&ssrc.to_be_bytes());
    if extensions.is_empty() {
        return true;
    }
    let short = extensions.iter().all(|(id, value)| *id < 15 && value.len() <= 16);
    let bytes: usize = extensions.iter().map(|(_, value)| value.len() + if short { 1 } else { 2 }).sum();
    let words = bytes.div_ceil(4);
    out.extend_from_slice(if short { &[0xbe, 0xde] } else { &[0x10, 0x00] });
    out.extend_from_slice(&(words as u16).to_be_bytes());
    for (id, value) in extensions {
        if short {
            out.push(id << 4 | (value.len() as u8 - 1));
        } else {
            out.extend_from_slice(&[*id, value.len() as u8]);
        }
        out.extend_from_slice(value);
    }
    out.resize(16 + words * 4, 0);
    true
}

/// A whole RTP packet with any header extensions. None when the header cannot be written.
pub fn packet(pt: u8, seq: u16, timestamp: u32, ssrc: u32, marker: bool, extensions: &[Extension], payload: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(48 + payload.len());
    write_header(&mut out, pt, seq, timestamp, ssrc, marker, extensions).then(|| {
        out.extend_from_slice(payload);
        out
    })
}

/// Write an audio packet into reusable storage.
pub fn audio_packet(out: &mut Vec<u8>, pt: u8, seq: u16, timestamp: u32, ssrc: u32,
                    marker: bool, mid: Option<(u8, &[u8])>, payload: &[u8]) -> bool {
    if !write_header(out, pt, seq, timestamp, ssrc, marker, mid.as_slice()) {
        return false;
    }
    out.extend_from_slice(payload);
    true
}

/// The value of the MID header extension (RFC 9143) with the negotiated ID `mid_ext_id`.
pub fn parse_mid(packet: &[u8], mid_ext_id: u8) -> Option<&[u8]> {
    parse_extension(packet, mid_ext_id)
}

/// The value of the header extension with the negotiated ID `ext_id` (RFC 8285), in the one-byte
/// (`0xBEDE`) or the two-byte (`0x100x`) form. The header and its extensions are in the clear in
/// an SRTP packet too, so this reads either.
pub fn parse_extension(packet: &[u8], ext_id: u8) -> Option<&[u8]> {
    packet.get(extension_range(packet, ext_id)?)
}

pub(crate) fn extension_range(packet: &[u8], ext_id: u8) -> Option<std::ops::Range<usize>> {
    if ext_id == 0 || packet.len() < 12 || packet[0] >> 6 != 2 || packet[0] & 0x10 == 0 {
        return None;
    }
    let start = 12 + 4 * (packet[0] & 0x0f) as usize;
    let head = packet.get(start..start + 4)?;
    let profile = u16::from_be_bytes([head[0], head[1]]);
    let words = u16::from_be_bytes([head[2], head[3]]) as usize;
    let body = packet.get(start + 4..start + 4 + 4 * words)?;
    let two_byte = profile & 0xfff0 == 0x1000;
    if profile != 0xbede && !two_byte {
        return None;
    }
    let mut at = 0;
    while at < body.len() {
        if body[at] == 0 {
            at += 1; // padding
            continue;
        }
        let (id, len, data) = if two_byte {
            (body[at], *body.get(at + 1)? as usize, at + 2)
        } else {
            if body[at] >> 4 == 15 {
                return None; // reserved: the rest is not read
            }
            (body[at] >> 4, (body[at] & 0x0f) as usize + 1, at + 1)
        };
        let value = body.get(data..data + len)?;
        if id == ext_id {
            let from = start + 4 + data;
            return (!value.is_empty()).then_some(from..from + len);
        }
        at = data + len;
    }
    None
}

/// RFC 5761: an RTCP packet on the shared port has a packet type of 192..=223.
pub fn is_rtcp(packet: &[u8]) -> bool {
    packet.len() >= 8 && packet[0] >> 6 == 2 && (192..=223).contains(&packet[1])
}

/// One encoded picture, Annex-B for H.264 or an RFC 7741 VP8 frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessUnit {
    pub data: Vec<u8>,
    pub timestamp: u32,
    /// Decoding can start with this picture.
    pub keyframe: bool,
}

impl AccessUnit {
    /// The picture size (width, height) the access unit's sequence
    /// parameter set declares, when it carries one (a keyframe does): the
    /// stream's real size, which changes when the sender's camera turns.
    pub fn picture_size(&self) -> Option<(u32, u32)> {
        split_annex_b(&self.data).into_iter().find(|nal| nal.first().is_some_and(|b| b & 0x1f == 7)).and_then(sps_size)
    }
}

/// The picture size (width, height, after the frame cropping) an H.264
/// sequence parameter set NAL unit (header byte first) declares: ITU-T
/// H.264 7.3.2.1.1 read up to `frame_cropping`, sizes per 7.4.2.1.1.
/// `None` for another NAL unit, or a set cut short or out of range.
pub fn sps_size(nal: &[u8]) -> Option<(u32, u32)> {
    if nal.first()? & 0x1f != 7 {
        return None;
    }
    // The RBSP: emulation prevention bytes (00 00 03) dropped.
    let mut rbsp = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in &nal[1..] {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        rbsp.push(b);
    }
    let mut r = Bits { data: &rbsp, at: 0 };
    let profile = r.u(8)?;
    r.u(16)?; // constraint flags and level
    r.ue()?; // seq_parameter_set_id
    let (mut chroma, mut separate) = (1, false);
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma = r.ue()?;
        if chroma > 3 {
            return None;
        }
        if chroma == 3 {
            separate = r.u(1)? == 1;
        }
        r.ue()?; // bit_depth_luma_minus8
        r.ue()?; // bit_depth_chroma_minus8
        r.u(1)?; // qpprime_y_zero_transform_bypass_flag
        if r.u(1)? == 1 {
            for i in 0..if chroma == 3 { 12 } else { 8 } {
                if r.u(1)? == 1 {
                    // scaling_list(): deltas until the next scale is 0 (7.3.2.1.1.1).
                    let (mut last, mut next) = (8i64, 8i64);
                    for _ in 0..if i < 6 { 16 } else { 64 } {
                        if next != 0 {
                            next = (last + r.se()? + 256).rem_euclid(256);
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
    match r.ue()? {
        0 => {
            r.ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            r.u(1)?; // delta_pic_order_always_zero_flag
            r.se()?; // offset_for_non_ref_pic
            r.se()?; // offset_for_top_to_bottom_field
            let cycle = r.ue()?;
            if cycle > 255 {
                return None;
            }
            for _ in 0..cycle {
                r.se()?;
            }
        }
        _ => {}
    }
    r.ue()?; // max_num_ref_frames
    r.u(1)?; // gaps_in_frame_num_value_allowed_flag
    let width_mbs = r.ue()? as u64 + 1;
    let height_units = r.ue()? as u64 + 1;
    let frame_mbs_only = r.u(1)? as u64;
    if frame_mbs_only == 0 {
        r.u(1)?; // mb_adaptive_frame_field_flag
    }
    r.u(1)?; // direct_8x8_inference_flag
    let mut crop = [0u64; 4];
    if r.u(1)? == 1 {
        for side in &mut crop {
            *side = r.ue()? as u64;
        }
    }
    let fields = 2 - frame_mbs_only;
    // Crop units: a 4:2:0 or 4:2:2 picture crops by its chroma samples.
    let (unit_x, unit_y) = match (chroma, separate) {
        (1, _) => (2, 2 * fields),
        (2, _) => (2, fields),
        _ => (1, fields),
    };
    let width = (width_mbs * 16).checked_sub(unit_x * (crop[0] + crop[1]))?;
    let height = (fields * height_units * 16).checked_sub(unit_y * (crop[2] + crop[3]))?;
    if width == 0 || height == 0 {
        return None;
    }
    Some((u32::try_from(width).ok()?, u32::try_from(height).ok()?))
}

/// A big-endian bit reader for RBSP syntax (u(n), ue(v), se(v)).
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = self.data.get(self.at / 8)?;
            v = v << 1 | ((byte >> (7 - self.at % 8)) & 1) as u32;
            self.at += 1;
        }
        Some(v)
    }

    /// ue(v): unsigned Exp-Golomb (9.1).
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.u(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        u32::try_from((1u64 << zeros) - 1 + self.u(zeros)? as u64).ok()
    }

    /// se(v): signed Exp-Golomb (9.1.1).
    fn se(&mut self) -> Option<i64> {
        let k = self.ue()? as i64;
        Some(if k % 2 == 1 { (k + 1) / 2 } else { -k / 2 })
    }
}

/// What the receiver asks the sender for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Feedback {
    /// These sequence numbers again.
    Nack(Vec<u16>),
    /// A keyframe.
    Pli,
}

struct Held {
    marker: bool,
    timestamp: u32,
    payload: Vec<u8>,
}

/// Encoding of an RTP video payload type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VideoCodec {
    #[default]
    H264,
    Vp8,
}

/// The H.264-only API starts with the default codec.
pub type H264Receiver = VideoReceiver;

/// One video stream (one SSRC) from packets to access units.
pub struct VideoReceiver {
    /// Seconds a hole is waited for before it is given up.
    pub reorder_wait: f64,
    /// Seconds between keyframe requests while one is awaited.
    pub pli_every: f64,
    held: BTreeMap<u64, Held>,
    highest: Option<u64>,
    next: Option<u64>,
    /// When each missing sequence number was first missed.
    missing: BTreeMap<u64, f64>,
    nack: Vec<u16>,
    au: Vec<u8>,
    au_timestamp: Option<u32>,
    au_keyframe: bool,
    pub(crate) codec: VideoCodec,
    au_broken: bool,
    fragment: Option<Vec<u8>>,
    want_keyframe: bool,
    last_pli: Option<f64>,
    /// The newest parameter sets seen, for an IDR picture that comes without them.
    last_sps: Option<Vec<u8>>,
    last_pps: Option<Vec<u8>>,
    /// The picture under way carries its own sequence / picture parameter set.
    au_sps: bool,
    au_pps: bool,
    /// Packets taken, packets given up (for receiver reports).
    pub received: u64,
    pub lost: u64,
}

impl Default for VideoReceiver {
    fn default() -> Self {
        VideoReceiver {
            reorder_wait: 0.15,
            pli_every: 0.5,
            held: BTreeMap::new(),
            highest: None,
            next: None,
            missing: BTreeMap::new(),
            nack: Vec::new(),
            au: Vec::new(),
            au_timestamp: None,
            au_keyframe: false,
            codec: VideoCodec::H264,
            au_broken: false,
            fragment: None,
            want_keyframe: true,
            last_pli: None,
            last_sps: None,
            last_pps: None,
            au_sps: false,
            au_pps: false,
            received: 0,
            lost: 0,
        }
    }
}

const START: [u8; 4] = [0, 0, 0, 1];

/// Holes waited for at once. A keyframe at our bitrate is a few hundred
/// packets at most; past this, asking packet by packet costs more than a
/// keyframe.
pub const MAX_HOLES: u64 = 256;

/// The most bytes of one access unit (and of a fragmented NAL unit in it):
/// far over any phone camera's keyframe.
pub const MAX_ACCESS_UNIT: usize = 4 << 20;

/// The most bytes of a parameter set kept for later IDR pictures; a real one is tens of bytes.
pub const MAX_PARAMETER_SET: usize = 4 << 10;

/// The size of a whole plain RTP packet [`packetize_h264`] is given for a call: with the SRTP
/// tag and the UDP, IP and TURN headers it stays under the 1280 bytes every IPv6 path carries.
pub const H264_MTU: usize = 1180;

/// RFC 7741 section 4.2. Skip optional picture ID, TL0PICIDX and temporal
/// layer/key index fields. Only the start of partition zero begins a frame.
fn vp8_payload(p: &[u8]) -> Option<(bool, &[u8])> {
    let (&flags, mut body) = p.split_first()?;
    if flags & 0x80 != 0 {
        let (&ext, rest) = body.split_first()?;
        body = rest;
        if ext & 0x80 != 0 { body = body.get(if body.first()? & 0x80 != 0 { 2.. } else { 1.. })?; }
        if ext & 0x40 != 0 { body = body.get(1..)?; }
        if ext & 0x30 != 0 { body = body.get(1..)?; }
    }
    (!body.is_empty()).then_some((flags & 0x17 == 0x10, body))
}

impl VideoReceiver {
    /// Retire the reference chain when the active payload format changes.
    /// A delayed retransmission cannot switch the receiver back.
    pub(crate) fn select_codec(&mut self, codec: VideoCodec, seq: u16) -> bool {
        if self.codec == codec { return true; }
        if self.highest.is_some_and(|last| self.extend(seq) <= last) { return false; }
        *self = Self { codec, reorder_wait: self.reorder_wait, pli_every: self.pli_every, ..Self::default() };
        true
    }

    /// The highest extended sequence number seen (for receiver reports).
    pub fn highest(&self) -> Option<u64> {
        self.highest
    }

    /// Takes one plain RTP packet of this stream; answers the access units
    /// it completes.
    pub fn push(&mut self, packet: &[u8], now: f64) -> Vec<AccessUnit> {
        let Some(header) = parse(packet) else { return Vec::new() };
        let ext = self.extend(header.seq);
        if self.next.is_some_and(|next| ext < next) || self.held.contains_key(&ext) {
            // Late (already given up) or a duplicate.
            return Vec::new();
        }
        self.received += 1;
        self.missing.remove(&ext);
        if self.highest.is_none_or(|h| ext > h) {
            let from = self.highest.map_or(ext, |h| h + 1);
            if self.missing.len() as u64 + (ext - from) > MAX_HOLES {
                self.resync(ext, ext - from);
            } else {
                for gap in from..ext {
                    self.missing.insert(gap, now);
                    self.nack.push(gap as u16);
                }
            }
            self.highest = Some(ext);
        }
        if self.next.is_none() {
            // The stream begins: its first keyframe is on its way, so the
            // first keyframe request waits one `pli_every`.
            self.next = Some(ext);
            self.last_pli = Some(now);
        }
        let payload = packet[header.payload.0..header.payload.1].to_vec();
        self.held.insert(ext, Held { marker: header.marker, timestamp: header.timestamp, payload });
        self.drain(now)
    }

    /// Gives up holes older than `reorder_wait`; answers what that frees.
    pub fn poll(&mut self, now: f64) -> Vec<AccessUnit> {
        self.drain(now)
    }

    /// NACKs for new holes, and a PLI while a keyframe is awaited.
    pub fn feedback(&mut self, now: f64) -> Vec<Feedback> {
        let mut out = Vec::new();
        if !self.nack.is_empty() {
            out.push(Feedback::Nack(std::mem::take(&mut self.nack)));
        }
        if self.want_keyframe && self.next.is_some() && self.last_pli.is_none_or(|t| now - t >= self.pli_every) {
            self.last_pli = Some(now);
            out.push(Feedback::Pli);
        }
        out
    }

    /// When [`H264Receiver::poll`] or [`H264Receiver::feedback`] next has
    /// something to do: a hole to give up, or a keyframe to ask for again.
    pub fn next_deadline(&self) -> Option<f64> {
        // Holes are missed in sequence order: the first is the oldest.
        let hole = self.missing.first_key_value().map(|(_, since)| since + self.reorder_wait);
        let pli = if self.want_keyframe && self.next.is_some() { Some(self.last_pli.map_or(0.0, |t| t + self.pli_every)) } else { None };
        [hole, pli].into_iter().flatten().reduce(f64::min)
    }

    /// Too many holes to wait for: every one given up, and with them all
    /// held and every picture under way; decoding starts again at the next
    /// keyframe, asked for once `pli_every` allows.
    fn resync(&mut self, at: u64, skipped: u64) {
        self.lost += self.missing.len() as u64 + skipped;
        self.missing.clear();
        self.held.clear();
        self.nack.clear();
        self.next = Some(at);
        self.au = Vec::new();
        self.au_timestamp = None;
        self.au_keyframe = false;
        self.fragment = None;
        self.au_broken = true;
        self.want_keyframe = true;
    }

    /// An access unit (or a fragment) past [`MAX_ACCESS_UNIT`]: a sender
    /// that never ends it. Dropped, and a keyframe asked for.
    fn oversize(&mut self) {
        self.au = Vec::new();
        self.fragment = None;
        self.au_broken = true;
        self.want_keyframe = true;
    }

    fn extend(&self, seq: u16) -> u64 {
        let Some(highest) = self.highest else { return (1 << 16) | seq as u64 };
        let base = highest & !0xffff;
        // The candidate nearest the highest seen, across a wrap either way.
        [base.wrapping_sub(1 << 16), base, base + (1 << 16)]
            .into_iter()
            .map(|b| b | seq as u64)
            .min_by_key(|c| c.abs_diff(highest))
            .unwrap_or(base | seq as u64)
    }

    fn drain(&mut self, now: f64) -> Vec<AccessUnit> {
        let mut out = Vec::new();
        while let Some(next) = self.next {
            if let Some(held) = self.held.remove(&next) {
                self.next = Some(next + 1);
                self.depacketize(held, &mut out);
                continue;
            }
            let given_up = match self.missing.get(&next) {
                Some(&since) => now - since >= self.reorder_wait,
                None => false,
            };
            if !given_up || self.held.is_empty() {
                break;
            }
            // The hole is not coming: skip it, and with it the picture it
            // was part of.
            self.missing.remove(&next);
            self.lost += 1;
            self.next = Some(next + 1);
            self.au_broken = true;
            self.fragment = None;
        }
        out
    }

    fn depacketize(&mut self, held: Held, out: &mut Vec<AccessUnit>) {
        if self.au_timestamp.is_some_and(|t| t != held.timestamp) {
            // The marker of the last picture was lost: it ends here.
            self.au_broken = true;
            self.finish(out);
        }
        self.au_timestamp = Some(held.timestamp);
        let p = &held.payload;
        if self.codec == VideoCodec::Vp8 {
            match vp8_payload(p) {
                Some((start, body)) if start == self.au.is_empty() => {
                    if start { self.au_keyframe = body[0] & 1 == 0; }
                    if self.au.len() + body.len() > MAX_ACCESS_UNIT { self.oversize(); }
                    else if !self.au_broken { self.au.extend_from_slice(body); }
                }
                _ => self.au_broken = true,
            }
            if held.marker { self.finish(out); }
            return;
        }
        match p.first().map(|b| b & 0x1f) {
            Some(1..=23) => self.nal(p),
            Some(24) => {
                // STAP-A: (16-bit size, NAL unit) repeated.
                let mut at = 1;
                while at + 2 <= p.len() {
                    let size = u16::from_be_bytes([p[at], p[at + 1]]) as usize;
                    let Some(nal) = p.get(at + 2..at + 2 + size) else {
                        self.au_broken = true;
                        break;
                    };
                    self.nal(nal);
                    at += 2 + size;
                }
            }
            Some(28) if p.len() >= 2 => {
                let (start, end) = (p[1] & 0x80 != 0, p[1] & 0x40 != 0);
                if self.au_broken {
                    // The picture is lost already: nothing more of it is kept.
                } else if start {
                    let mut nal = vec![(p[0] & 0xe0) | (p[1] & 0x1f)];
                    nal.extend_from_slice(&p[2..]);
                    self.fragment = Some(nal);
                } else if let Some(fragment) = &mut self.fragment {
                    fragment.extend_from_slice(&p[2..]);
                } else {
                    // A middle or end without its start: its start was lost.
                    self.au_broken = true;
                }
                if self.fragment.as_ref().is_some_and(|f| self.au.len() + START.len() + f.len() > MAX_ACCESS_UNIT) {
                    self.oversize();
                }
                if end {
                    if let Some(nal) = self.fragment.take() {
                        self.nal(&nal);
                    }
                }
            }
            _ => self.au_broken = true,
        }
        if held.marker {
            self.finish(out);
        }
    }

    fn nal(&mut self, nal: &[u8]) {
        if self.au_broken {
            return;
        }
        if self.au.len() + START.len() + nal.len() > MAX_ACCESS_UNIT {
            self.oversize();
            return;
        }
        match nal.first().map(|b| b & 0x1f) {
            Some(5) => self.au_keyframe = true,
            Some(7) if nal.len() <= MAX_PARAMETER_SET => {
                self.last_sps = Some(nal.to_vec());
                self.au_sps = true;
            }
            Some(8) if nal.len() <= MAX_PARAMETER_SET => {
                self.last_pps = Some(nal.to_vec());
                self.au_pps = true;
            }
            _ => {}
        }
        self.au.extend_from_slice(&START);
        self.au.extend_from_slice(nal);
    }

    fn finish(&mut self, out: &mut Vec<AccessUnit>) {
        let broken = self.au_broken || self.fragment.is_some();
        let mut au = AccessUnit { data: std::mem::take(&mut self.au), timestamp: self.au_timestamp.unwrap_or(0), keyframe: self.au_keyframe };
        let own_sets = self.au_sps && self.au_pps;
        self.au_timestamp = None;
        self.au_keyframe = false;
        self.au_broken = false;
        self.au_sps = false;
        self.au_pps = false;
        self.fragment = None;
        if broken || au.data.is_empty() {
            self.want_keyframe = true;
            return;
        }
        if self.codec == VideoCodec::H264 && au.keyframe && !own_sets {
            // An IDR picture without its parameter sets: a decoder starting here needs them, so
            // the newest ones seen go first. Without them it cannot start: the picture is
            // dropped and a keyframe stays asked for.
            let (Some(sps), Some(pps)) = (&self.last_sps, &self.last_pps) else {
                self.want_keyframe = true;
                return;
            };
            let mut data = Vec::with_capacity(2 * START.len() + sps.len() + pps.len() + au.data.len());
            for part in [&START[..], sps, &START[..], pps, &au.data] {
                data.extend_from_slice(part);
            }
            au.data = data;
        }
        if au.keyframe || !self.want_keyframe {
            self.want_keyframe = false;
            out.push(au);
        }
    }
}

/// RFC 7741 non-partition-aware sender. The first descriptor has S=1,
/// PartID=0 and the marker bit terminates the frame.
pub fn packetize_vp8(frame: &[u8], pt: u8, timestamp: u32, seq: &mut u16, ssrc: u32, extensions: &[Extension], mtu: usize) -> Vec<Vec<u8>> {
    let mut header = Vec::new();
    if !write_header(&mut header, pt, 0, timestamp, ssrc, false, extensions) { return vec![]; }
    let Some(room) = mtu.checked_sub(header.len() + 1).filter(|r| *r > 0) else { return vec![] };
    let chunks = frame.chunks(room);
    let count = chunks.len();
    chunks.enumerate().map(|(i, part)| {
        let mut bytes = header.clone();
        if i + 1 == count { bytes[1] |= 0x80; }
        bytes[2..4].copy_from_slice(&seq.to_be_bytes());
        *seq = seq.wrapping_add(1);
        bytes.push(if i == 0 { 0x10 } else { 0 });
        bytes.extend_from_slice(part);
        bytes
    }).collect()
}

/// The sender's side: the plain RTP packets of an Annex-B access unit (start codes of three or
/// four bytes), the last with the marker bit. A NAL unit goes as one packet when it fits, as
/// FU-A fragments when not, and runs of small ones together as a STAP-A (RFC 6184,
/// packetization-mode 1). `mtu` is the most bytes of a whole packet, header and MID extension
/// included ([`H264_MTU`] for a call). `seq` moves on by the packets made. Nothing is made of
/// an access unit without NAL units, a payload type over 127, a MID RFC 8285 cannot carry, or
/// an `mtu` with no room for a fragment.
pub fn packetize_h264(au: &[u8], pt: u8, timestamp: u32, seq: &mut u16, ssrc: u32, mid: Option<(u8, &[u8])>, mtu: usize) -> Vec<Vec<u8>> {
    packetize_h264_with(au, pt, timestamp, seq, ssrc, mid.as_slice(), mtu)
}

/// [`packetize_h264`] with any header extensions on every packet.
pub fn packetize_h264_with(au: &[u8], pt: u8, timestamp: u32, seq: &mut u16, ssrc: u32, extensions: &[Extension], mtu: usize) -> Vec<Vec<u8>> {
    let mut header = Vec::new();
    if !write_header(&mut header, pt, 0, timestamp, ssrc, false, extensions) {
        return Vec::new();
    }
    // A fragment needs its two header bytes and at least one byte of the NAL unit.
    let Some(room) = mtu.checked_sub(header.len()).filter(|room| *room >= 3) else { return Vec::new() };
    let mut payloads: Vec<Vec<u8>> = Vec::new();
    // The NAL units of the aggregate under way, and its size as a STAP-A payload.
    let mut small: Vec<&[u8]> = Vec::new();
    let mut small_len = 1;
    fn flush(small: &mut Vec<&[u8]>, small_len: &mut usize, payloads: &mut Vec<Vec<u8>>) {
        match small.as_slice() {
            [] => {}
            [one] => payloads.push(one.to_vec()),
            many => {
                // The aggregate's header: the highest NRI of its NAL units, type 24.
                let nri = many.iter().map(|nal| nal[0] & 0x60).max().unwrap_or(0);
                let mut stap = Vec::with_capacity(*small_len);
                stap.push(nri | 24);
                for nal in many {
                    stap.extend_from_slice(&(nal.len() as u16).to_be_bytes());
                    stap.extend_from_slice(nal);
                }
                payloads.push(stap);
            }
        }
        small.clear();
        *small_len = 1;
    }
    for nal in split_annex_b(au) {
        if nal.len() + 3 <= room / 4 {
            if small_len + 2 + nal.len() > room {
                flush(&mut small, &mut small_len, &mut payloads);
            }
            small_len += 2 + nal.len();
            small.push(nal);
            continue;
        }
        flush(&mut small, &mut small_len, &mut payloads);
        if nal.len() <= room {
            payloads.push(nal.to_vec());
            continue;
        }
        let chunks: Vec<&[u8]> = nal[1..].chunks(room - 2).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let mut fu = vec![(nal[0] & 0xe0) | 28, nal[0] & 0x1f];
            if i == 0 {
                fu[1] |= 0x80;
            }
            if i == chunks.len() - 1 {
                fu[1] |= 0x40;
            }
            fu.extend_from_slice(chunk);
            payloads.push(fu);
        }
    }
    flush(&mut small, &mut small_len, &mut payloads);
    let count = payloads.len();
    payloads
        .into_iter()
        .enumerate()
        .map(|(i, payload)| {
            let mut packet = Vec::with_capacity(header.len() + payload.len());
            write_header(&mut packet, pt, *seq, timestamp, ssrc, i + 1 == count, extensions);
            packet.extend_from_slice(&payload);
            *seq = seq.wrapping_add(1);
            packet
        })
        .collect()
}

/// The test browser's packets: payload type 102, no MID, `mtu` bytes of payload.
#[cfg(any(test, feature = "browser"))]
pub fn packetize(au: &[u8], timestamp: u32, seq: &mut u16, ssrc: u32, mtu: usize) -> Vec<Vec<u8>> {
    packetize_h264(au, 102, timestamp, seq, ssrc, None, mtu + 12)
}

/// The NAL units of an Annex-B stream, between start codes of three (`00 00 01`) or four
/// (`00 00 00 01`) bytes. Zero bytes before a start code belong to it, not to the NAL unit
/// before (a NAL unit never ends in one); empty ones are left out.
pub(crate) fn split_annex_b(au: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut start = None;
    let mut i = 0;
    while i + 3 <= au.len() {
        if au[i..i + 3] != [0, 0, 1] {
            i += 1;
            continue;
        }
        if let Some(from) = start {
            let mut end = i;
            while end > from && au[end - 1] == 0 {
                end -= 1;
            }
            if end > from {
                nals.push(&au[from..end]);
            }
        }
        start = Some(i + 3);
        i += 3;
    }
    if let Some(from) = start.filter(|from| *from < au.len()) {
        nals.push(&au[from..]);
    }
    nals
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in access unit: NAL units of the given types and sizes,
    /// filled so that no start code appears inside.
    fn au(nals: &[(u8, usize)], salt: u8) -> Vec<u8> {
        let mut out = Vec::new();
        for (k, &(kind, size)) in nals.iter().enumerate() {
            out.extend_from_slice(&START);
            out.push(0x60 | kind);
            out.extend((1..size).map(|i| ((i * 7 + k * 13 + salt as usize) % 251 + 2) as u8));
        }
        out
    }

    fn stream() -> Vec<AccessUnit> {
        let mut aus = Vec::new();
        for i in 0..12u32 {
            let keyframe = i % 6 == 0;
            let nals: Vec<(u8, usize)> = if keyframe { vec![(7, 12), (8, 5), (5, 4000)] } else { vec![(1, 300 + 200 * (i as usize % 4))] };
            aus.push(AccessUnit { data: au(&nals, i as u8), timestamp: 90_000 / 8 * i, keyframe });
        }
        aus
    }

    #[test]
    fn packets_become_the_pictures_they_were_made_of() {
        let aus = stream();
        // Across a sequence number wrap, every packet after the first (which
        // sets where the stream starts) reordered with its neighbour: the
        // same pictures come out, in order.
        let mut seq = 65530u16;
        let mut packets: Vec<Vec<u8>> = aus.iter().flat_map(|a| packetize(&a.data, a.timestamp, &mut seq, 7, 1200)).collect();
        let fragments = packets.iter().filter(|p| p[12] & 0x1f == 28).count();
        assert!(fragments >= 6, "each keyframe split into FU-A fragments ({fragments})");
        assert!(packets.iter().any(|p| p[12] & 0x1f == 24), "parameter sets aggregated in a STAP-A");
        for pair in packets[1..].chunks_mut(2) {
            pair.reverse();
        }
        let mut rx = H264Receiver::default();
        let mut got = Vec::new();
        for (i, p) in packets.iter().enumerate() {
            got.extend(rx.push(p, i as f64 * 0.001));
        }
        assert_eq!(got, aus, "reordered packets across the wrap give back every picture");
        assert_eq!(rx.lost, 0);
        let fb = rx.feedback(1.0);
        assert!(!fb.contains(&Feedback::Pli), "no keyframe asked for: the stream began with one");

        // One FU-A fragment of the second keyframe lost: the pictures from
        // there to the next keyframe are dropped, the hole NACKed at once,
        // a keyframe asked for once it is given up.
        let mut seq = 100u16;
        let per_au: Vec<Vec<Vec<u8>>> = aus.iter().map(|a| packetize(&a.data, a.timestamp, &mut seq, 7, 1200)).collect();
        let mut rx = H264Receiver::default();
        let mut got = Vec::new();
        let mut now = 0.0;
        let lost_seq = parse(&per_au[6][2]).unwrap().seq;
        for (k, packets) in per_au.iter().enumerate() {
            for (j, p) in packets.iter().enumerate() {
                if k == 6 && j == 2 {
                    continue;
                }
                now += 0.01;
                got.extend(rx.push(p, now));
            }
            if k == 6 {
                assert_eq!(rx.feedback(now), vec![Feedback::Nack(vec![lost_seq])], "the hole is asked for at once");
            }
            now += 0.1;
            got.extend(rx.poll(now));
        }
        assert!(rx.feedback(now).contains(&Feedback::Pli), "a keyframe is asked for after the loss");
        assert_eq!(got, aus[..6].to_vec(), "nothing from the broken keyframe on is handed out (its P frames depend on it)");
        assert_eq!(rx.lost, 1);

        // The keyframe that answers the PLI starts the pictures again.
        let next = AccessUnit { data: au(&[(7, 12), (8, 5), (5, 3000)], 99), timestamp: 999_000, keyframe: true };
        let mut got = Vec::new();
        for p in packetize(&next.data, next.timestamp, &mut seq, 7, 1200) {
            got.extend(rx.push(&p, now + 0.2));
        }
        assert_eq!(got, vec![next]);
    }

    #[test]
    fn headers_and_demultiplexing() {
        // Version 2, padding, one CSRC, an extension of one word, marker, PT 102.
        let mut p = vec![0xb1, 0x80 | 102, 0x12, 0x34, 0, 0, 0, 9, 0, 0, 0, 7, 0, 0, 0, 5, 0xbe, 0xde, 0, 1, 1, 2, 3, 4];
        p.extend_from_slice(&[0x41, 0xaa, 0, 0, 3]);
        let h = parse(&p).unwrap();
        assert_eq!((h.marker, h.payload_type, h.seq, h.timestamp, h.ssrc), (true, 102, 0x1234, 9, 7));
        assert_eq!(&p[h.payload.0..h.payload.1], &[0x41, 0xaa], "CSRCs, the extension and the padding skipped");
        assert!(parse(&p[..10]).is_none() && parse(&[0x40; 20]).is_none(), "short packets and other versions refused");
        assert!(is_rtcp(&[0x81, 201, 0, 7, 0, 0, 0, 1]) && !is_rtcp(&p), "RTCP packet types 192..=223");

        // The stream's real size from its sequence parameter set: a phone
        // held upright (constrained baseline, 720x1280), and a High profile
        // 1920x1080 (coded 1088, cropped 8 rows) with scaling lists to skip.
        let upright = [0x67, 0x42, 0xc0, 0x1f, 0xda, 0x02, 0xd0, 0x28, 0x64];
        let high = [
            0x67, 0x64, 0x00, 0x28, 0xad, 0x98, 0xa2, 0x83, 0xa0, 0xa4, 0x92, 0x49, 0x24, 0x92, 0x49, 0x24, 0x92, 0x49, 0x24, 0x92,
            0x49, 0x24, 0x92, 0x49, 0x24, 0x92, 0x49, 0x24, 0x92, 0x49, 0x24, 0x92, 0x49, 0x36, 0x80, 0x78, 0x02, 0x27, 0xe5, 0x40,
        ];
        assert_eq!((sps_size(&upright), sps_size(&high)), (Some((720, 1280)), Some((1920, 1080))), "the SPS sizes, cropped");
        assert_eq!((sps_size(&upright[..5]), sps_size(&[0x68, 0xce, 0x38, 0x80])), (None, None), "a set cut short, and a PPS, have none");
        let mut keyframe = START.to_vec();
        keyframe.extend_from_slice(&upright);
        keyframe.extend_from_slice(&START);
        keyframe.extend_from_slice(&[0x65, 0x88, 0x84]);
        let au = AccessUnit { data: keyframe, timestamp: 0, keyframe: true };
        assert_eq!(au.picture_size(), Some((720, 1280)), "a keyframe's access unit carries its size");
        assert_eq!(AccessUnit { data: au.data[upright.len() + 4..].to_vec(), timestamp: 0, keyframe: true }.picture_size(), None, "a picture without its SPS does not");
    }

    /// Hostile senders cost bounded memory and feedback: a jump far ahead
    /// gives the holes up with one PLI and no NACKs, holes waited for never
    /// pass [`MAX_HOLES`], and an access unit that never ends is dropped at
    /// [`MAX_ACCESS_UNIT`]. Decoding picks up at the next keyframe.
    #[test]
    fn hostile_senders_cost_bounded_memory_and_feedback() {
        let aus = stream();
        let raw = |seq: u16, timestamp: u32, marker: bool, payload: &[u8]| -> Vec<u8> {
            let mut p = vec![0x80, (marker as u8) << 7 | 102];
            p.extend_from_slice(&seq.to_be_bytes());
            p.extend_from_slice(&timestamp.to_be_bytes());
            p.extend_from_slice(&7u32.to_be_bytes());
            p.extend_from_slice(payload);
            p
        };
        let mut rx = H264Receiver::default();
        let mut seq = 100u16;
        let mut got = Vec::new();
        for p in packetize(&aus[0].data, aus[0].timestamp, &mut seq, 7, 1200) {
            got.extend(rx.push(&p, 0.0));
        }
        assert_eq!(got, vec![aus[0].clone()], "the stream starts with its keyframe");

        // Far ahead: no hole is waited for, nothing is NACKed, one PLI.
        rx.push(&raw(seq.wrapping_add(30_000), 9_000, true, &[0x41, 1, 2, 3]), 0.01);
        assert!(rx.missing.is_empty() && rx.held.is_empty(), "the holes given up at once");
        assert!(rx.feedback(0.02).is_empty(), "no NACK for them");
        assert_eq!(rx.feedback(0.6), vec![Feedback::Pli], "a keyframe asked for instead");
        // Steps just short of the bound, then over it: never more holes than that.
        let mut seq = seq.wrapping_add(30_001);
        for (k, step) in [200u16, 50, 200, 255, 300].into_iter().enumerate() {
            seq = seq.wrapping_add(step);
            rx.push(&raw(seq, 9_000 + k as u32, true, &[0x41, 1]), 1.0);
            assert!(rx.missing.len() as u64 <= MAX_HOLES, "{} holes waited for", rx.missing.len());
            let nacked: usize = rx.feedback(1.0).iter().map(|f| if let Feedback::Nack(n) = f { n.len() } else { 0 }).sum();
            assert!(nacked as u64 <= MAX_HOLES, "{nacked} NACKed at once");
        }

        // An access unit that never ends, as fragments and as whole NAL units.
        let mut fu = vec![0x7c, 0x85];
        fu.extend_from_slice(&[9; 1000]);
        let middle = [&[0x7c, 0x05][..], &[9; 1000]].concat();
        let whole = [&[0x41][..], &[9; 1000]].concat();
        for (timestamp, first, rest) in [(20_000, &fu, &middle), (21_000, &whole, &whole)] {
            seq = seq.wrapping_add(1);
            rx.push(&raw(seq, timestamp, false, first), 2.0);
            for _ in 0..(MAX_ACCESS_UNIT / 1000 + 100) {
                seq = seq.wrapping_add(1);
                assert!(rx.push(&raw(seq, timestamp, false, rest), 2.0).is_empty());
            }
            let held = rx.au.len() + rx.fragment.as_ref().map_or(0, Vec::len);
            assert!(held <= MAX_ACCESS_UNIT && rx.want_keyframe, "dropped at the bound ({held} bytes held), a keyframe wanted");
        }
        let mut got = Vec::new();
        seq = seq.wrapping_add(1);
        for p in packetize(&aus[6].data, 30_000, &mut seq, 7, 1200) {
            got.extend(rx.push(&p, 3.0));
        }
        assert_eq!(got.len(), 1, "decoding picks up at the keyframe");
        assert!(got[0].keyframe && got[0].data == aus[6].data);
    }
}
