//! The little networking the safe-mode responder and the monitor's bridge share: Ethernet, ARP,
//! IPv4 without options or fragments, ICMP echo, UDP, TCP segments (the header and its
//! checksum; the connection state is the bridge's or the network domain's), and the `MKPU`
//! chunk stream that carries an OTA frame larger than one datagram.
//!
//! Allocation-free: parsing borrows from the frame, building writes into the caller's buffer.

use crate::abi::OTA_CHUNK_MAGIC;
use crate::ota::{OtaStatus, OTA_HEADER_LEN};

pub const ETH_HDR_LEN: usize = 14;
pub const ETH_MIN_FRAME: usize = 60; // without the frame check sequence
pub const ETH_MAX_FRAME: usize = 1514;
pub const ETHERTYPE_IPV4: u16 = 0x0800;
pub const ETHERTYPE_ARP: u16 = 0x0806;
pub const ARP_LEN: usize = 28;
pub const ARP_OP_REQUEST: u16 = 1;
pub const ARP_OP_REPLY: u16 = 2;
pub const IPV4_HDR_LEN: usize = 20;
pub const IP_PROTO_ICMP: u8 = 1;
pub const IP_PROTO_TCP: u8 = 6;
pub const IP_PROTO_UDP: u8 = 17;
pub const ICMP_ECHO_REPLY: u8 = 0;
pub const ICMP_ECHO_REQUEST: u8 = 8;
pub const UDP_HDR_LEN: usize = 8;
pub const UDP_MAX_PAYLOAD: usize = ETH_MAX_FRAME - ETH_HDR_LEN - IPV4_HDR_LEN - UDP_HDR_LEN;
pub const TCP_HDR_LEN: usize = 20;
/// The largest TCP payload of one frame: what a SYN's MSS option announces.
pub const TCP_MAX_PAYLOAD: usize = ETH_MAX_FRAME - ETH_HDR_LEN - IPV4_HDR_LEN - TCP_HDR_LEN;
pub const TCP_FIN: u8 = 0x01;
pub const TCP_SYN: u8 = 0x02;
pub const TCP_RST: u8 = 0x04;
pub const TCP_PSH: u8 = 0x08;
pub const TCP_ACK: u8 = 0x10;
pub const MAC_BROADCAST: [u8; 6] = [0xFF; 6];

/// Adds `data` as big-endian 16-bit words to a running RFC 1071 sum (an odd tail is padded).
pub fn checksum_add(mut sum: u32, data: &[u8]) -> u32 {
    let mut words = data.chunks_exact(2);
    for w in &mut words {
        sum += u32::from(u16::from_be_bytes([w[0], w[1]]));
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    if let [last] = words.remainder() {
        sum += u32::from(*last) << 8;
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    sum
}

/// The one's complement of a folded sum: the value that goes in the checksum field.
pub fn checksum_finish(sum: u32) -> u16 {
    let folded = (sum & 0xFFFF) + (sum >> 16);
    !((folded & 0xFFFF) + (folded >> 16)) as u16
}

/// RFC 1071 Internet checksum of `data`. Over data that includes its own correct checksum the
/// result is 0.
pub fn internet_checksum(data: &[u8]) -> u16 {
    checksum_finish(checksum_add(0, data))
}

fn udp_checksum(src_ip: [u8; 4], dst_ip: [u8; 4], udp: &[u8]) -> u16 {
    let mut sum = checksum_add(0, &src_ip);
    sum = checksum_add(sum, &dst_ip);
    sum = checksum_add(sum, &[0, IP_PROTO_UDP]);
    sum = checksum_add(sum, &(udp.len() as u16).to_be_bytes());
    checksum_finish(checksum_add(sum, udp))
}

/// The checksum of a TCP segment (header, options and payload) under its IPv4 pseudo-header.
/// Over a segment that carries its own correct checksum the result is 0.
pub fn tcp_checksum(src_ip: [u8; 4], dst_ip: [u8; 4], tcp: &[u8]) -> u16 {
    let mut sum = checksum_add(0, &src_ip);
    sum = checksum_add(sum, &dst_ip);
    sum = checksum_add(sum, &[0, IP_PROTO_TCP]);
    sum = checksum_add(sum, &(tcp.len() as u16).to_be_bytes());
    checksum_finish(checksum_add(sum, tcp))
}

/// What a TCP segment says besides its ports and payload. `mss` is the one option spoken
/// here: read from and written to a SYN, `None` everywhere else. Other options are skipped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TcpHeader {
    pub seq: u32,
    pub ack: u32,
    pub flags: u8, // TCP_*
    pub window: u16,
    pub mss: Option<u16>,
}

/// One side of a conversation. `port` is 0 where the protocol has none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Endpoint {
    pub mac: [u8; 6],
    pub ip: [u8; 4],
    pub port: u16,
}

impl Endpoint {
    pub const fn new(mac: [u8; 6], ip: [u8; 4], port: u16) -> Self {
        Self { mac, ip, port }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Packet<'a> {
    Arp { op: u16, sender_mac: [u8; 6], sender_ip: [u8; 4], target_ip: [u8; 4] },
    /// `body` is everything after the ICMP checksum: identifier, sequence number, data.
    Icmp { src: Endpoint, dst: Endpoint, kind: u8, body: &'a [u8] },
    Udp { src: Endpoint, dst: Endpoint, payload: &'a [u8] },
    Tcp { src: Endpoint, dst: Endpoint, header: TcpHeader, payload: &'a [u8] },
    /// A well-formed frame of a kind nobody here speaks (another ethertype, a fragment).
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetError {
    Truncated,
    BadChecksum,
}

fn arr<const N: usize>(b: &[u8]) -> [u8; N] {
    let mut a = [0u8; N];
    a.copy_from_slice(&b[..N]);
    a
}

/// Parses one Ethernet frame. Every checksum present is verified (a UDP checksum of 0 means
/// "not computed" and passes); trailing padding is ignored.
pub fn parse_frame(frame: &[u8]) -> Result<Packet<'_>, NetError> {
    if frame.len() < ETH_HDR_LEN {
        return Err(NetError::Truncated);
    }
    let (dst_mac, src_mac) = (arr::<6>(&frame[0..]), arr::<6>(&frame[6..]));
    let body = &frame[ETH_HDR_LEN..];
    match u16::from_be_bytes([frame[12], frame[13]]) {
        ETHERTYPE_ARP => {
            if body.len() < ARP_LEN {
                return Err(NetError::Truncated);
            }
            // Ethernet (1) carrying IPv4 (0x0800), 6-byte and 4-byte addresses.
            if body[0..6] != [0, 1, 8, 0, 6, 4] {
                return Ok(Packet::Other);
            }
            Ok(Packet::Arp { op: u16::from_be_bytes([body[6], body[7]]), sender_mac: arr(&body[8..]), sender_ip: arr(&body[14..]), target_ip: arr(&body[24..]) })
        }
        ETHERTYPE_IPV4 => {
            if body.len() < IPV4_HDR_LEN {
                return Err(NetError::Truncated);
            }
            let header_len = usize::from(body[0] & 0x0F) * 4;
            let total_len = usize::from(u16::from_be_bytes([body[2], body[3]]));
            if body[0] >> 4 != 4 || header_len < IPV4_HDR_LEN || total_len < header_len || body.len() < total_len {
                return Err(NetError::Truncated);
            }
            if internet_checksum(&body[..header_len]) != 0 {
                return Err(NetError::BadChecksum);
            }
            // More-fragments set or a fragment offset: reassembly is not done here.
            if u16::from_be_bytes([body[6], body[7]]) & 0x3FFF != 0 {
                return Ok(Packet::Other);
            }
            let (src_ip, dst_ip) = (arr::<4>(&body[12..]), arr::<4>(&body[16..]));
            let data = &body[header_len..total_len];
            match body[9] {
                IP_PROTO_ICMP => {
                    if data.len() < 8 {
                        return Err(NetError::Truncated);
                    }
                    if internet_checksum(data) != 0 {
                        return Err(NetError::BadChecksum);
                    }
                    Ok(Packet::Icmp { src: Endpoint::new(src_mac, src_ip, 0), dst: Endpoint::new(dst_mac, dst_ip, 0), kind: data[0], body: &data[4..] })
                }
                IP_PROTO_UDP => {
                    if data.len() < UDP_HDR_LEN {
                        return Err(NetError::Truncated);
                    }
                    let udp_len = usize::from(u16::from_be_bytes([data[4], data[5]]));
                    if udp_len < UDP_HDR_LEN || udp_len > data.len() {
                        return Err(NetError::Truncated);
                    }
                    let udp = &data[..udp_len];
                    if udp[6..8] != [0, 0] && udp_checksum(src_ip, dst_ip, udp) != 0 {
                        return Err(NetError::BadChecksum);
                    }
                    Ok(Packet::Udp {
                        src: Endpoint::new(src_mac, src_ip, u16::from_be_bytes([udp[0], udp[1]])),
                        dst: Endpoint::new(dst_mac, dst_ip, u16::from_be_bytes([udp[2], udp[3]])),
                        payload: &udp[UDP_HDR_LEN..],
                    })
                }
                IP_PROTO_TCP => {
                    if data.len() < TCP_HDR_LEN {
                        return Err(NetError::Truncated);
                    }
                    let header_len = usize::from(data[12] >> 4) * 4;
                    if header_len < TCP_HDR_LEN || header_len > data.len() {
                        return Err(NetError::Truncated);
                    }
                    if tcp_checksum(src_ip, dst_ip, data) != 0 {
                        return Err(NetError::BadChecksum);
                    }
                    let flags = data[13] & 0x3F;
                    let header = TcpHeader {
                        seq: u32::from_be_bytes(arr(&data[4..])),
                        ack: u32::from_be_bytes(arr(&data[8..])),
                        flags,
                        window: u16::from_be_bytes([data[14], data[15]]),
                        mss: if flags & TCP_SYN != 0 { tcp_mss_option(&data[TCP_HDR_LEN..header_len]) } else { None },
                    };
                    Ok(Packet::Tcp {
                        src: Endpoint::new(src_mac, src_ip, u16::from_be_bytes([data[0], data[1]])),
                        dst: Endpoint::new(dst_mac, dst_ip, u16::from_be_bytes([data[2], data[3]])),
                        header,
                        payload: &data[header_len..],
                    })
                }
                _ => Ok(Packet::Other),
            }
        }
        _ => Ok(Packet::Other),
    }
}

/// The maximum segment size among a SYN's options, if it names one. A malformed option list
/// ends the search: what came before it counts.
fn tcp_mss_option(mut options: &[u8]) -> Option<u16> {
    loop {
        match *options {
            [] | [0, ..] => return None,
            [1, ref rest @ ..] => options = rest,
            [2, 4, hi, lo, ..] => return Some(u16::from_be_bytes([hi, lo])),
            [_, len, ..] if len >= 2 && usize::from(len) <= options.len() => options = &options[usize::from(len)..],
            _ => return None,
        }
    }
}

/// Pads a frame built in `out[..len]` to the Ethernet minimum. `out` must hold that much.
fn pad(out: &mut [u8], len: usize) -> usize {
    if len < ETH_MIN_FRAME {
        out[len..ETH_MIN_FRAME].fill(0);
    }
    len.max(ETH_MIN_FRAME)
}

fn eth_header(out: &mut [u8], dst: [u8; 6], src: [u8; 6], ethertype: u16) {
    out[0..6].copy_from_slice(&dst);
    out[6..12].copy_from_slice(&src);
    out[12..14].copy_from_slice(&ethertype.to_be_bytes());
}

fn ipv4_header(out: &mut [u8], proto: u8, ident: u16, src: [u8; 4], dst: [u8; 4], data_len: usize) {
    out[0] = 0x45;
    out[1] = 0;
    out[2..4].copy_from_slice(&((IPV4_HDR_LEN + data_len) as u16).to_be_bytes());
    out[4..6].copy_from_slice(&ident.to_be_bytes());
    out[6..8].copy_from_slice(&[0x40, 0]); // don't fragment
    out[8] = 64;
    out[9] = proto;
    out[10..12].fill(0);
    out[12..16].copy_from_slice(&src);
    out[16..20].copy_from_slice(&dst);
    let sum = internet_checksum(&out[..IPV4_HDR_LEN]);
    out[10..12].copy_from_slice(&sum.to_be_bytes());
}

/// An ARP request (broadcast, `target.mac` ignored) or reply (to `target.mac`). Returns the
/// frame length, or `None` if `out` is shorter than a minimum frame.
pub fn build_arp(out: &mut [u8], op: u16, sender: &Endpoint, target: &Endpoint) -> Option<usize> {
    if out.len() < ETH_MIN_FRAME {
        return None;
    }
    let request = op == ARP_OP_REQUEST;
    eth_header(out, if request { MAC_BROADCAST } else { target.mac }, sender.mac, ETHERTYPE_ARP);
    let a = &mut out[ETH_HDR_LEN..ETH_HDR_LEN + ARP_LEN];
    a[0..6].copy_from_slice(&[0, 1, 8, 0, 6, 4]);
    a[6..8].copy_from_slice(&op.to_be_bytes());
    a[8..14].copy_from_slice(&sender.mac);
    a[14..18].copy_from_slice(&sender.ip);
    a[18..24].copy_from_slice(&if request { [0; 6] } else { target.mac });
    a[24..28].copy_from_slice(&target.ip);
    Some(pad(out, ETH_HDR_LEN + ARP_LEN))
}

/// An ICMP message; `body` is what follows the checksum (identifier, sequence number, data).
pub fn build_icmp(out: &mut [u8], kind: u8, src: &Endpoint, dst: &Endpoint, ident: u16, body: &[u8]) -> Option<usize> {
    let icmp_len = 4 + body.len();
    let len = ETH_HDR_LEN + IPV4_HDR_LEN + icmp_len;
    if len > ETH_MAX_FRAME || out.len() < len.max(ETH_MIN_FRAME) {
        return None;
    }
    eth_header(out, dst.mac, src.mac, ETHERTYPE_IPV4);
    ipv4_header(&mut out[ETH_HDR_LEN..], IP_PROTO_ICMP, ident, src.ip, dst.ip, icmp_len);
    let icmp = &mut out[ETH_HDR_LEN + IPV4_HDR_LEN..len];
    icmp[0..4].copy_from_slice(&[kind, 0, 0, 0]);
    icmp[4..].copy_from_slice(body);
    let sum = internet_checksum(icmp);
    icmp[2..4].copy_from_slice(&sum.to_be_bytes());
    Some(pad(out, len))
}

/// A UDP datagram with its checksum computed. `None` if the payload does not fit one frame
/// (there is no fragmentation) or `out` is too short.
pub fn build_udp(out: &mut [u8], src: &Endpoint, dst: &Endpoint, ident: u16, payload: &[u8]) -> Option<usize> {
    let udp_len = UDP_HDR_LEN + payload.len();
    let len = ETH_HDR_LEN + IPV4_HDR_LEN + udp_len;
    if payload.len() > UDP_MAX_PAYLOAD || out.len() < len.max(ETH_MIN_FRAME) {
        return None;
    }
    eth_header(out, dst.mac, src.mac, ETHERTYPE_IPV4);
    ipv4_header(&mut out[ETH_HDR_LEN..], IP_PROTO_UDP, ident, src.ip, dst.ip, udp_len);
    let udp = &mut out[ETH_HDR_LEN + IPV4_HDR_LEN..len];
    udp[0..2].copy_from_slice(&src.port.to_be_bytes());
    udp[2..4].copy_from_slice(&dst.port.to_be_bytes());
    udp[4..6].copy_from_slice(&(udp_len as u16).to_be_bytes());
    udp[6..8].fill(0);
    udp[8..].copy_from_slice(payload);
    // A computed checksum of 0 is sent as 0xFFFF: 0 on the wire means "none".
    let sum = match udp_checksum(src.ip, dst.ip, udp) {
        0 => 0xFFFF,
        s => s,
    };
    udp[6..8].copy_from_slice(&sum.to_be_bytes());
    Some(pad(out, len))
}

/// A TCP segment with its checksum computed; `header.mss` goes out as an option when the
/// segment is a SYN. `None` if the payload does not fit one frame or `out` is too short.
pub fn build_tcp(out: &mut [u8], src: &Endpoint, dst: &Endpoint, ident: u16, header: &TcpHeader, payload: &[u8]) -> Option<usize> {
    let mss = header.mss.filter(|_| header.flags & TCP_SYN != 0);
    let header_len = TCP_HDR_LEN + if mss.is_some() { 4 } else { 0 };
    let tcp_len = header_len + payload.len();
    let len = ETH_HDR_LEN + IPV4_HDR_LEN + tcp_len;
    if len > ETH_MAX_FRAME || out.len() < len.max(ETH_MIN_FRAME) {
        return None;
    }
    eth_header(out, dst.mac, src.mac, ETHERTYPE_IPV4);
    ipv4_header(&mut out[ETH_HDR_LEN..], IP_PROTO_TCP, ident, src.ip, dst.ip, tcp_len);
    let tcp = &mut out[ETH_HDR_LEN + IPV4_HDR_LEN..len];
    tcp[0..2].copy_from_slice(&src.port.to_be_bytes());
    tcp[2..4].copy_from_slice(&dst.port.to_be_bytes());
    tcp[4..8].copy_from_slice(&header.seq.to_be_bytes());
    tcp[8..12].copy_from_slice(&header.ack.to_be_bytes());
    tcp[12] = ((header_len / 4) as u8) << 4;
    tcp[13] = header.flags & 0x3F;
    tcp[14..16].copy_from_slice(&header.window.to_be_bytes());
    tcp[16..20].fill(0);
    if let Some(mss) = mss {
        tcp[20..24].copy_from_slice(&[2, 4, (mss >> 8) as u8, mss as u8]);
    }
    tcp[header_len..].copy_from_slice(payload);
    let sum = tcp_checksum(src.ip, dst.ip, tcp);
    tcp[16..18].copy_from_slice(&sum.to_be_bytes());
    Some(pad(out, len))
}

/// What every station answers by itself: an ARP request for its address, and a ping. Writes the
/// reply frame into `out` and returns its length; `None` when `packet` needs no such answer.
pub fn auto_reply(local: &Endpoint, packet: &Packet<'_>, ident: u16, out: &mut [u8]) -> Option<usize> {
    match *packet {
        Packet::Arp { op: ARP_OP_REQUEST, sender_mac, sender_ip, target_ip } if target_ip == local.ip => {
            build_arp(out, ARP_OP_REPLY, local, &Endpoint::new(sender_mac, sender_ip, 0))
        }
        Packet::Icmp { src, dst, kind: ICMP_ECHO_REQUEST, body } if dst.ip == local.ip => build_icmp(out, ICMP_ECHO_REPLY, local, &src, ident, body),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// MKPU: an OTA frame (header + payload) as a numbered, acknowledged chunk stream over UDP
// ---------------------------------------------------------------------------------------------

pub const CHUNK_HDR_LEN: usize = 16;
pub const CHUNK_MAX_DATA: usize = 1200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkHeader {
    pub seq: u32,       // 0, 1, 2, ... within one stream
    pub offset: u32,    // where this chunk's data goes in the stream
    pub total_len: u32, // length of the whole stream
}

/// Writes one chunk datagram: magic, `seq`, `offset`, `total_len`, data. `None` if the data is
/// empty or longer than `CHUNK_MAX_DATA`, or `out` is too short.
pub fn build_chunk(out: &mut [u8], header: ChunkHeader, data: &[u8]) -> Option<usize> {
    let len = CHUNK_HDR_LEN + data.len();
    if data.is_empty() || data.len() > CHUNK_MAX_DATA || out.len() < len {
        return None;
    }
    out[0..4].copy_from_slice(&OTA_CHUNK_MAGIC);
    out[4..8].copy_from_slice(&header.seq.to_le_bytes());
    out[8..12].copy_from_slice(&header.offset.to_le_bytes());
    out[12..16].copy_from_slice(&header.total_len.to_le_bytes());
    out[CHUNK_HDR_LEN..len].copy_from_slice(data);
    Some(len)
}

pub fn parse_chunk(datagram: &[u8]) -> Option<(ChunkHeader, &[u8])> {
    if datagram.len() <= CHUNK_HDR_LEN || datagram[0..4] != OTA_CHUNK_MAGIC || datagram.len() - CHUNK_HDR_LEN > CHUNK_MAX_DATA {
        return None;
    }
    let word = |at: usize| u32::from_le_bytes([datagram[at], datagram[at + 1], datagram[at + 2], datagram[at + 3]]);
    Some((ChunkHeader { seq: word(4), offset: word(8), total_len: word(12) }, &datagram[CHUNK_HDR_LEN..]))
}

/// The number of chunks a stream of `total_len` bytes takes.
pub const fn chunk_count(total_len: usize) -> usize {
    total_len.div_ceil(CHUNK_MAX_DATA)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkStep {
    /// Acknowledge with `OtaStatus::ChunkAck` and `received`: the sender continues from there.
    /// A chunk that was already in, or one that came too early, changes nothing.
    Progress { received: u32 },
    /// The last byte arrived: the first `total` bytes of the buffer are the OTA frame.
    Complete { total: u32 },
    /// The stream cannot be taken; the status goes back to the sender.
    Rejected(OtaStatus),
}

/// Receives one chunk stream at a time, in order (stop-and-wait: the sender moves on when the
/// acknowledged byte count covers its chunk, and repeats a chunk whose acknowledgement is lost).
///
/// Cost: one copy of each chunk into the caller's buffer; no per-stream state but three words.
#[derive(Clone, Copy, Debug, Default)]
pub struct ChunkAssembler {
    total: u32,
    received: u32,
    next_seq: u32,
}

impl ChunkAssembler {
    pub const fn new() -> Self {
        Self { total: 0, received: 0, next_seq: 0 }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Bytes of the current stream that are in.
    pub fn received(&self) -> u32 {
        self.received
    }

    /// The whole stream is in (and stays so until another one starts).
    pub fn is_complete(&self) -> bool {
        self.total != 0 && self.received == self.total
    }

    /// Would `push` start a new stream with this chunk (and forget the one in progress)? True
    /// for chunk 0 at offset 0, unless it is the repeat of a first chunk that is already in.
    pub fn starts_stream(&self, header: ChunkHeader, data_len: usize) -> bool {
        header.seq == 0 && header.offset == 0 && (self.received != data_len as u32 || self.total != header.total_len)
    }

    /// Takes one chunk into `buf`. Chunk 0 at offset 0 always starts a new stream, so a sender
    /// that gave up and starts over is never stuck behind its abandoned stream.
    pub fn push(&mut self, header: ChunkHeader, data: &[u8], buf: &mut [u8]) -> ChunkStep {
        let end = u64::from(header.offset) + data.len() as u64;
        if data.is_empty() || data.len() > CHUNK_MAX_DATA || (header.total_len as usize) < OTA_HEADER_LEN || end > u64::from(header.total_len) {
            return ChunkStep::Rejected(OtaStatus::BadMagicOrVersion);
        }
        if self.starts_stream(header, data.len()) {
            if header.total_len as usize > buf.len() {
                self.reset();
                return ChunkStep::Rejected(OtaStatus::PayloadTooLarge);
            }
            *self = Self { total: header.total_len, received: 0, next_seq: 0 };
        }
        if header.total_len != self.total || header.seq != self.next_seq || header.offset != self.received {
            return ChunkStep::Progress { received: self.received };
        }
        buf[header.offset as usize..end as usize].copy_from_slice(data);
        self.received = end as u32;
        self.next_seq += 1;
        if self.received == self.total {
            ChunkStep::Complete { total: self.total }
        } else {
            ChunkStep::Progress { received: self.received }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::{NET_GUEST_IP, NET_GUEST_MAC, NET_HOST_IP, NET_HOST_MAC, NET_SAFE_UDP_PORT};
    use crate::ota::{verify_frame, OtaHeader, PushKind};
    use std::vec;
    use std::vec::Vec;

    #[test]
    fn net_proto_arp_ipv4_icmp_udp_checksum_roundtrip() {
        // RFC 1071's own example, an odd length, and the self-check property.
        assert_eq!(checksum_add(0, &[0x00, 0x01, 0xF2, 0x03, 0xF4, 0xF5, 0xF6, 0xF7]), 0xDDF2, "RFC 1071 section 3 sum");
        assert_eq!(internet_checksum(&[0x00, 0x01, 0xF2, 0x03, 0xF4, 0xF5, 0xF6, 0xF7]), 0x220D);
        assert_eq!(internet_checksum(&[0x12, 0x34, 0x56]), !(0x1234u16 + 0x5600));
        // A well-known IPv4 header and its checksum 0xB861.
        let known = [0x45, 0x00, 0x00, 0x73, 0x00, 0x00, 0x40, 0x00, 0x40, 0x11, 0xB8, 0x61, 0xC0, 0xA8, 0x00, 0x01, 0xC0, 0xA8, 0x00, 0xC7];
        assert_eq!(internet_checksum(&known), 0, "a header with its checksum in place sums to 0");
        let mut zeroed = known;
        zeroed[10..12].fill(0);
        assert_eq!(internet_checksum(&zeroed), 0xB861);

        let guest = Endpoint::new(NET_GUEST_MAC, NET_GUEST_IP, NET_SAFE_UDP_PORT);
        let host = Endpoint::new(NET_HOST_MAC, NET_HOST_IP, 40000);
        let mut frame = [0u8; ETH_MAX_FRAME];
        let mut reply = [0u8; ETH_MAX_FRAME];

        // ARP: the guest asks who has the host's address; the host's reply is synthesised.
        let n = build_arp(&mut frame, ARP_OP_REQUEST, &guest, &Endpoint::new([0; 6], NET_HOST_IP, 0)).unwrap();
        assert_eq!((n, &frame[0..6], &frame[12..14]), (ETH_MIN_FRAME, &MAC_BROADCAST[..], &[0x08, 0x06][..]), "a padded broadcast");
        let request = parse_frame(&frame[..n]).unwrap();
        assert_eq!(request, Packet::Arp { op: ARP_OP_REQUEST, sender_mac: NET_GUEST_MAC, sender_ip: NET_GUEST_IP, target_ip: NET_HOST_IP });
        let n = auto_reply(&host, &request, 1, &mut reply).expect("the owner of the address answers");
        assert_eq!(&reply[0..6], &NET_GUEST_MAC, "the reply goes to the asker, not to everyone");
        assert_eq!(parse_frame(&reply[..n]).unwrap(), Packet::Arp { op: ARP_OP_REPLY, sender_mac: NET_HOST_MAC, sender_ip: NET_HOST_IP, target_ip: NET_GUEST_IP });
        assert_eq!(auto_reply(&guest, &request, 1, &mut reply), None, "a request for someone else's address is not answered");
        assert_eq!(auto_reply(&host, &parse_frame(&reply[..n]).unwrap(), 1, &mut frame), None, "a reply is not answered");

        // ICMP echo: request, reply with the same identifier, sequence and data.
        let echo = [0xBE, 0xEF, 0x00, 0x07, b'm', b'a', b'k', b'e', b'p', b'a', b'd'];
        let n = build_icmp(&mut frame, ICMP_ECHO_REQUEST, &guest, &host, 9, &echo).unwrap();
        assert_eq!(internet_checksum(&frame[ETH_HDR_LEN..ETH_HDR_LEN + IPV4_HDR_LEN]), 0, "IPv4 header checksum");
        let ping = parse_frame(&frame[..n]).unwrap();
        assert!(matches!(ping, Packet::Icmp { kind: ICMP_ECHO_REQUEST, body, src, .. } if body == echo && src.ip == NET_GUEST_IP));
        let n = auto_reply(&host, &ping, 2, &mut reply).expect("a ping is answered");
        assert!(matches!(parse_frame(&reply[..n]).unwrap(), Packet::Icmp { kind: ICMP_ECHO_REPLY, body, src, dst } if body == echo && src.ip == NET_HOST_IP && dst.mac == NET_GUEST_MAC));
        assert_eq!(auto_reply(&guest, &ping, 2, &mut reply), None, "a ping for another address is not answered");

        // UDP: odd and even payloads round trip; one flipped bit anywhere is caught.
        let payloads: [&[u8]; 4] = [b"x", b"ping", &[0xA5; 1001], &[0u8; UDP_MAX_PAYLOAD]];
        for payload in payloads {
            let n = build_udp(&mut frame, &host, &guest, 77, payload).unwrap();
            assert_eq!(n, (ETH_HDR_LEN + IPV4_HDR_LEN + UDP_HDR_LEN + payload.len()).max(ETH_MIN_FRAME));
            assert_eq!(parse_frame(&frame[..n]).unwrap(), Packet::Udp { src: host, dst: guest, payload }, "{} bytes", payload.len());
        }
        let n = build_udp(&mut frame, &host, &guest, 77, b"checksum").unwrap();
        assert_ne!(&frame[40..42], &[0, 0], "the UDP checksum is computed");
        let last_payload_byte = ETH_HDR_LEN + IPV4_HDR_LEN + UDP_HDR_LEN + 7;
        for bit in [(ETH_HDR_LEN + 8) * 8, (ETH_HDR_LEN + 12) * 8, (ETH_HDR_LEN + IPV4_HDR_LEN + 1) * 8, last_payload_byte * 8 + 7] {
            frame[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(parse_frame(&frame[..n]), Err(NetError::BadChecksum), "bit {bit}");
            frame[bit / 8] ^= 1 << (bit % 8);
        }
        frame[40..42].fill(0);
        assert!(matches!(parse_frame(&frame[..n]), Ok(Packet::Udp { payload: b"checksum", .. })), "checksum 0 means none");
        assert_eq!(build_udp(&mut frame, &host, &guest, 1, &[0; UDP_MAX_PAYLOAD + 1]), None, "no fragmentation: too long is refused");
        assert_eq!(parse_frame(&frame[..10]), Err(NetError::Truncated));
        assert_eq!(parse_frame(&frame[..ETH_HDR_LEN + 12]), Err(NetError::Truncated));
        frame[12..14].copy_from_slice(&[0x86, 0xDD]);
        assert_eq!(parse_frame(&frame[..n]), Ok(Packet::Other), "IPv6 is somebody else's");

        // MKPU: an OTA frame of 5000 bytes in 5 chunks, with a lost acknowledgement (a repeated
        // chunk), a chunk that arrives early, and a sender that starts over.
        let payload: Vec<u8> = (0..5000 - OTA_HEADER_LEN).map(|i| (i * 31 + 7) as u8).collect();
        let header = OtaHeader::for_payload(PushKind::JitSourcePatch, 0, 42, &payload);
        let stream = [&header.to_bytes()[..], &payload].concat();
        assert_eq!((stream.len(), chunk_count(stream.len())), (5000, 5));
        let chunks: Vec<Vec<u8>> = stream
            .chunks(CHUNK_MAX_DATA)
            .enumerate()
            .map(|(i, data)| {
                let mut out = vec![0u8; CHUNK_HDR_LEN + CHUNK_MAX_DATA];
                let n = build_chunk(&mut out, ChunkHeader { seq: i as u32, offset: (i * CHUNK_MAX_DATA) as u32, total_len: stream.len() as u32 }, data).unwrap();
                out.truncate(n);
                out
            })
            .collect();
        assert_eq!(&chunks[0][0..4], b"MKPU");
        assert_eq!(chunks[4].len(), CHUNK_HDR_LEN + 200, "the last chunk carries the remainder");
        let mut buf = vec![0u8; 8192];
        let mut asm = ChunkAssembler::new();
        let feed = |asm: &mut ChunkAssembler, buf: &mut [u8], i: usize| {
            let (h, data) = parse_chunk(&chunks[i]).unwrap();
            asm.push(h, data, buf)
        };
        assert_eq!(feed(&mut asm, &mut buf, 0), ChunkStep::Progress { received: 1200 });
        assert_eq!(feed(&mut asm, &mut buf, 0), ChunkStep::Progress { received: 1200 }, "a repeated first chunk is acknowledged again");
        assert_eq!(feed(&mut asm, &mut buf, 2), ChunkStep::Progress { received: 1200 }, "an early chunk is not taken");
        assert_eq!(feed(&mut asm, &mut buf, 1), ChunkStep::Progress { received: 2400 });
        assert_eq!(feed(&mut asm, &mut buf, 1), ChunkStep::Progress { received: 2400 }, "a repeated chunk changes nothing");
        // The sender starts over: chunk 0 again restarts the stream.
        assert_eq!(feed(&mut asm, &mut buf, 0), ChunkStep::Progress { received: 1200 });
        assert_eq!(feed(&mut asm, &mut buf, 1), ChunkStep::Progress { received: 2400 });
        assert_eq!(feed(&mut asm, &mut buf, 2), ChunkStep::Progress { received: 3600 });
        assert_eq!(feed(&mut asm, &mut buf, 3), ChunkStep::Progress { received: 4800 });
        assert_eq!(feed(&mut asm, &mut buf, 4), ChunkStep::Complete { total: 5000 });
        assert_eq!(feed(&mut asm, &mut buf, 4), ChunkStep::Progress { received: 5000 }, "a repeated last chunk does not run the frame twice");
        let (got, body) = verify_frame(&buf[..5000]).expect("the reassembled frame passes CRC-32 and SHA-256");
        assert_eq!((got, body), (header, &payload[..]));
        buf[3000] ^= 1;
        assert_eq!(verify_frame(&buf[..5000]).err(), Some(OtaStatus::BadDigest), "a corrupted stream fails its digest");

        // Refusals: larger than the buffer, shorter than an OTA header, data past the end.
        let mut small = [0u8; 4096];
        let (h0, d0) = parse_chunk(&chunks[0]).unwrap();
        assert_eq!(ChunkAssembler::new().push(h0, d0, &mut small), ChunkStep::Rejected(OtaStatus::PayloadTooLarge));
        assert_eq!(asm.push(ChunkHeader { seq: 0, offset: 0, total_len: 64 }, &[1; 64], &mut buf), ChunkStep::Rejected(OtaStatus::BadMagicOrVersion));
        assert_eq!(asm.push(ChunkHeader { seq: 3, offset: 4800, total_len: 5000 }, &[1; 201], &mut buf), ChunkStep::Rejected(OtaStatus::BadMagicOrVersion));
        assert_eq!(parse_chunk(b"MKPU"), None);
        assert_eq!(parse_chunk(&[0u8; 64]), None, "not a chunk without the magic");
        assert_eq!(build_chunk(&mut small, ChunkHeader { seq: 0, offset: 0, total_len: 9999 }, &[0; CHUNK_MAX_DATA + 1]), None);
    }

    #[test]
    fn tcp_header_and_checksum_roundtrip() {
        let guest = Endpoint::new(NET_GUEST_MAC, NET_GUEST_IP, 49152);
        let host = Endpoint::new(NET_HOST_MAC, NET_HOST_IP, 8080);
        let mut frame = [0u8; ETH_MAX_FRAME];
        let at = ETH_HDR_LEN + IPV4_HDR_LEN;
        assert_eq!(TCP_MAX_PAYLOAD, 1460);

        // A data segment, against a checksum worked out by hand over the pseudo-header.
        let data = TcpHeader { seq: 0x0102_0304, ack: 0xA0B0_C0D0, flags: TCP_PSH | TCP_ACK, window: 4096, mss: None };
        let n = build_tcp(&mut frame, &guest, &host, 7, &data, b"makepad").unwrap();
        assert_eq!(n, at + TCP_HDR_LEN + 7);
        assert_eq!(frame[at + 16..at + 18], [0x95, 0x74], "the checksum of a known segment (odd payload length)");
        assert_eq!(frame[at + 12], 5 << 4, "no options: a 20-byte header");
        assert_eq!(parse_frame(&frame[..n]), Ok(Packet::Tcp { src: guest, dst: host, header: data, payload: b"makepad" }));
        assert_eq!(tcp_checksum(guest.ip, host.ip, &frame[at..at + TCP_HDR_LEN + 7]), 0, "a correct segment sums to 0");

        // A SYN carries the MSS option; any other segment does not, whatever the header says.
        let syn = TcpHeader { seq: 0x0102_0304, ack: 0, flags: TCP_SYN, window: 65535, mss: Some(1460) };
        let n = build_tcp(&mut frame, &guest, &host, 8, &syn, &[]).unwrap();
        assert_eq!((frame[at + 12], &frame[at + 20..at + 24]), (6 << 4, &[2, 4, 0x05, 0xB4][..]), "MSS 1460 as option 2");
        assert_eq!(frame[at + 16..at + 18], [0x9C, 0x7F], "the checksum covers the option");
        assert_eq!(parse_frame(&frame[..n]), Ok(Packet::Tcp { src: guest, dst: host, header: syn, payload: &[] }));
        let ack = TcpHeader { flags: TCP_ACK, ..syn };
        let n = build_tcp(&mut frame, &guest, &host, 9, &ack, &[]).unwrap();
        assert_eq!(n, ETH_MIN_FRAME, "a bare 54-byte ACK is padded to the Ethernet minimum");
        assert_eq!(parse_frame(&frame[..n]), Ok(Packet::Tcp { src: guest, dst: host, header: TcpHeader { mss: None, ..ack }, payload: &[] }), "no MSS outside a SYN, and the padding is not payload");

        // Options this code does not speak are skipped: NOP, window scale, then the MSS.
        let n = build_tcp(&mut frame, &guest, &host, 10, &TcpHeader { mss: None, ..syn }, &[1, 3, 3, 7, 2, 4, 0x02, 0x18]).unwrap();
        frame[at + 12] = 7 << 4; // the 8 bytes are options now, not payload
        frame[at + 16..at + 18].fill(0);
        let sum = tcp_checksum(guest.ip, host.ip, &frame[at..at + 28]);
        frame[at + 16..at + 18].copy_from_slice(&sum.to_be_bytes());
        assert_eq!(parse_frame(&frame[..n]), Ok(Packet::Tcp { src: guest, dst: host, header: TcpHeader { mss: Some(536), ..syn }, payload: &[] }));

        // The largest segment fits one frame exactly; one byte more does not.
        let big = vec![0x5Au8; TCP_MAX_PAYLOAD];
        let n = build_tcp(&mut frame, &host, &guest, 11, &data, &big).unwrap();
        assert_eq!(n, ETH_MAX_FRAME);
        assert!(matches!(parse_frame(&frame[..n]), Ok(Packet::Tcp { payload, .. }) if payload == &big[..]));
        assert_eq!(build_tcp(&mut frame, &host, &guest, 11, &data, &vec![0u8; TCP_MAX_PAYLOAD + 1]), None);
        assert_eq!(build_tcp(&mut [0u8; 40], &host, &guest, 11, &data, &[]), None, "a buffer below the minimum frame");

        // Damage is caught: any payload or header bit, a header length that lies, a cut segment.
        let n = build_tcp(&mut frame, &guest, &host, 12, &data, b"makepad").unwrap();
        for at_byte in [at + 4, at + 13, at + TCP_HDR_LEN + 3] {
            let mut bad = frame;
            bad[at_byte] ^= 0x04;
            assert_eq!(parse_frame(&bad[..n]), Err(NetError::BadChecksum), "a flipped bit at byte {at_byte}");
        }
        let mut bad = frame;
        bad[at + 12] = 4 << 4;
        assert_eq!(parse_frame(&bad[..n]), Err(NetError::Truncated), "a header shorter than 20 bytes");
        bad[at + 12] = 15 << 4;
        assert_eq!(parse_frame(&bad[..n]), Err(NetError::Truncated), "a header longer than the segment");
        let mut short = frame;
        short[ETH_HDR_LEN + 2..ETH_HDR_LEN + 4].copy_from_slice(&((IPV4_HDR_LEN + 12) as u16).to_be_bytes());
        short[ETH_HDR_LEN + 10..ETH_HDR_LEN + 12].fill(0);
        let sum = internet_checksum(&short[ETH_HDR_LEN..ETH_HDR_LEN + IPV4_HDR_LEN]);
        short[ETH_HDR_LEN + 10..ETH_HDR_LEN + 12].copy_from_slice(&sum.to_be_bytes());
        assert_eq!(parse_frame(&short[..n]), Err(NetError::Truncated), "12 bytes are no TCP header");
    }
}
