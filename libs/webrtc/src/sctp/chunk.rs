//! SCTP wire format (RFC 9260 sections 3 and 6.8). Views borrow the datagram.

pub(super) const PATH_MTU: usize = 1150;
pub(super) const DATA_PAYLOAD: usize = (PATH_MTU - 12 - 16) & !3;

const fn crc_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut r = i as u32;
        let mut bit = 0;
        while bit < 8 {
            r = (r >> 1) ^ (0x82f6_3b78 & 0u32.wrapping_sub(r & 1));
            bit += 1;
        }
        table[i] = r;
        i += 1;
    }
    table
}

const CRC_TABLE: [u32; 256] = crc_table();

fn crc_part(mut r: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        r = (r >> 8) ^ CRC_TABLE[((r as u8) ^ b) as usize];
    }
    r
}

fn packet_crc(bytes: &[u8]) -> u32 {
    !crc_part(crc_part(crc_part(!0, &bytes[..8]), &[0; 4]), &bytes[12..])
}

pub(super) fn u16_at(b: &[u8], pos: usize) -> u16 {
    u16::from_be_bytes([b[pos], b[pos + 1]])
}

pub(super) fn u32_at(b: &[u8], pos: usize) -> u32 {
    u32::from_be_bytes([b[pos], b[pos + 1], b[pos + 2], b[pos + 3]])
}

// Chunks, parameters, and error causes all use this length and padding format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Tlv<'a> {
    pub kind: u16,
    pub value: &'a [u8],
    pub raw: &'a [u8], // Length field included, padding excluded.
}

#[derive(Clone, Copy)]
pub(super) struct Records<'a>(pub &'a [u8]);

impl<'a> Iterator for Records<'a> {
    type Item = Result<Tlv<'a>, ()>;

    fn next(&mut self) -> Option<Self::Item> {
        let rest = std::mem::take(&mut self.0);
        if rest.is_empty() {
            return None;
        }
        let read = || {
            if rest.len() < 4 {
                return Err(());
            }
            let len = usize::from(u16_at(rest, 2));
            let value = rest.get(4..len).ok_or(())?;
            Ok(Tlv {
                kind: u16_at(rest, 0),
                value,
                raw: &rest[..len],
            })
        };
        let record = read();
        if let Ok(tlv) = record {
            let padded = (tlv.raw.len() + 3) & !3;
            self.0 = rest.get(padded..).unwrap_or_default();
        }
        Some(record)
    }
}

pub(super) fn put_tlv(out: &mut Vec<u8>, kind: u16, value: &[u8]) {
    out.resize((out.len() + 3) & !3, 0);
    let len = u16::try_from(value.len().saturating_add(4)).unwrap_or(u16::MAX);
    let body_len = usize::from(len).saturating_sub(4).min(value.len());
    out.extend_from_slice(&kind.to_be_bytes());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&value[..body_len]);
    // The next parameter or the containing chunk supplies the trailing padding.
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Init<'a> {
    pub tag: u32,
    pub window: u32,
    pub outbound: u16,
    pub inbound: u16,
    pub tsn: u32,
    pub params: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Data<'a> {
    pub flags: u8,
    pub tsn: u32,
    pub stream: u16,
    pub ssn: u16,
    pub ppid: u32,
    pub bytes: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Sack<'a> {
    pub cum: u32,
    pub window: u32,
    pub gaps: &'a [u8],
    pub duplicates: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Chunk<'a> {
    Data(Data<'a>),
    Init(Init<'a>),
    InitAck(Init<'a>),
    Sack(Sack<'a>),
    Heartbeat(&'a [u8]),
    HeartbeatAck(&'a [u8]),
    Abort(u8, &'a [u8]),
    Shutdown(u32),
    ShutdownAck,
    Error(&'a [u8]),
    CookieEcho(&'a [u8]),
    CookieAck,
    ShutdownComplete(u8),
    ReConfig(&'a [u8]),
    ForwardTsn(&'a [u8]),
    Unknown(Tlv<'a>),
}

impl<'a> Chunk<'a> {
    fn parse(tlv: Tlv<'a>) -> Result<Self, ()> {
        let [kind, flags] = tlv.kind.to_be_bytes();
        let v = tlv.value;
        let valid_tlvs = |b: &[u8]| Records(b).all(|r| r.is_ok());
        Ok(match kind {
            0 if v.len() >= 12 => Self::Data(Data {
                flags,
                tsn: u32_at(v, 0),
                stream: u16_at(v, 4),
                ssn: u16_at(v, 6),
                ppid: u32_at(v, 8),
                bytes: &v[12..],
            }),
            1 | 2 if v.len() >= 16 && valid_tlvs(&v[16..]) => {
                let init = Init {
                    tag: u32_at(v, 0),
                    window: u32_at(v, 4),
                    outbound: u16_at(v, 8),
                    inbound: u16_at(v, 10),
                    tsn: u32_at(v, 12),
                    params: &v[16..],
                };
                if kind == 1 {
                    Self::Init(init)
                } else {
                    Self::InitAck(init)
                }
            }
            3 if v.len() >= 12 => {
                let end = 12 + usize::from(u16_at(v, 8)) * 4;
                if v.len() != end + usize::from(u16_at(v, 10)) * 4 {
                    return Err(());
                }
                let gaps = &v[12..end];
                let mut last = 0;
                for gap in gaps.chunks_exact(4) {
                    let start = u16_at(gap, 0);
                    let stop = u16_at(gap, 2);
                    if start <= last || stop < start {
                        return Err(());
                    }
                    last = stop;
                }
                Self::Sack(Sack {
                    cum: u32_at(v, 0),
                    window: u32_at(v, 4),
                    gaps,
                    duplicates: &v[end..],
                })
            }
            4 | 5 => {
                let mut params = Records(v);
                let info = params.next().ok_or(())??;
                if info.kind != 1 || params.next().is_some() {
                    return Err(());
                }
                if kind == 4 {
                    Self::Heartbeat(info.value)
                } else {
                    Self::HeartbeatAck(info.value)
                }
            }
            6 if valid_tlvs(v) => Self::Abort(flags, v),
            7 if v.len() == 4 => Self::Shutdown(u32_at(v, 0)),
            8 if v.is_empty() => Self::ShutdownAck,
            9 if valid_tlvs(v) => Self::Error(v),
            10 => Self::CookieEcho(v),
            11 if v.is_empty() => Self::CookieAck,
            14 if v.is_empty() => Self::ShutdownComplete(flags),
            130 if flags == 0 && valid_tlvs(v) => Self::ReConfig(v),
            192 if flags == 0 && v.len() >= 4 && (v.len() - 4) % 4 == 0 => Self::ForwardTsn(v),
            0..=11 | 14 => return Err(()),
            _ => Self::Unknown(tlv),
        })
    }

    fn write(self, out: &mut Vec<u8>) {
        let start = out.len();
        out.extend_from_slice(&[0; 4]);
        let (kind, flags) = match self {
            Self::Data(d) => {
                out.extend_from_slice(&d.tsn.to_be_bytes());
                out.extend_from_slice(&d.stream.to_be_bytes());
                out.extend_from_slice(&d.ssn.to_be_bytes());
                out.extend_from_slice(&d.ppid.to_be_bytes());
                out.extend_from_slice(d.bytes);
                (0, d.flags)
            }
            Self::Init(i) | Self::InitAck(i) => {
                out.extend_from_slice(&i.tag.to_be_bytes());
                out.extend_from_slice(&i.window.to_be_bytes());
                out.extend_from_slice(&i.outbound.to_be_bytes());
                out.extend_from_slice(&i.inbound.to_be_bytes());
                out.extend_from_slice(&i.tsn.to_be_bytes());
                out.extend_from_slice(i.params);
                (if matches!(self, Self::Init(_)) { 1 } else { 2 }, 0)
            }
            Self::Sack(s) => {
                out.extend_from_slice(&s.cum.to_be_bytes());
                out.extend_from_slice(&s.window.to_be_bytes());
                out.extend_from_slice(&((s.gaps.len() / 4) as u16).to_be_bytes());
                out.extend_from_slice(&((s.duplicates.len() / 4) as u16).to_be_bytes());
                out.extend_from_slice(s.gaps);
                out.extend_from_slice(s.duplicates);
                (3, 0)
            }
            Self::Heartbeat(info) | Self::HeartbeatAck(info) => {
                out.extend_from_slice(&1u16.to_be_bytes());
                out.extend_from_slice(&((info.len() + 4) as u16).to_be_bytes());
                out.extend_from_slice(info);
                (
                    if matches!(self, Self::Heartbeat(_)) {
                        4
                    } else {
                        5
                    },
                    0,
                )
            }
            Self::Abort(flags, causes) => {
                out.extend_from_slice(causes);
                (6, flags)
            }
            Self::Shutdown(cum) => {
                out.extend_from_slice(&cum.to_be_bytes());
                (7, 0)
            }
            Self::ShutdownAck => (8, 0),
            Self::Error(causes) => {
                out.extend_from_slice(causes);
                (9, 0)
            }
            Self::CookieEcho(cookie) => {
                out.extend_from_slice(cookie);
                (10, 0)
            }
            Self::CookieAck => (11, 0),
            Self::ShutdownComplete(flags) => (14, flags),
            Self::ReConfig(body) => {
                out.extend_from_slice(body);
                (130, 0)
            }
            Self::ForwardTsn(body) => {
                out.extend_from_slice(body);
                (192, 0)
            }
            Self::Unknown(tlv) => {
                out.extend_from_slice(tlv.value);
                let [kind, flags] = tlv.kind.to_be_bytes();
                (kind, flags)
            }
        };
        let len = u16::try_from(out.len().saturating_sub(start)).unwrap_or(u16::MAX);
        out[start] = kind;
        out[start + 1] = flags;
        out[start + 2..start + 4].copy_from_slice(&len.to_be_bytes());
        out.resize((out.len() + 3) & !3, 0);
    }
}

pub(super) struct Packet<'a> {
    pub src: u16,
    pub dst: u16,
    pub tag: u32,
    chunks: &'a [u8],
}

impl<'a> Packet<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, ()> {
        if bytes.len() < 16 || packet_crc(bytes).to_le_bytes() != bytes[8..12] {
            return Err(());
        }
        let chunks = &bytes[12..];
        // Validate every chunk before any has side effects on the association.
        for record in Records(chunks) {
            Chunk::parse(record?)?;
        }
        Ok(Self {
            src: u16_at(bytes, 0),
            dst: u16_at(bytes, 2),
            tag: u32_at(bytes, 4),
            chunks,
        })
    }

    pub fn chunks(&self) -> impl Iterator<Item = Chunk<'a>> + '_ {
        Records(self.chunks).filter_map(|tlv| Chunk::parse(tlv.ok()?).ok())
    }
}

pub(super) fn packet(src: u16, dst: u16, tag: u32, chunks: &[Chunk<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&src.to_be_bytes());
    out.extend_from_slice(&dst.to_be_bytes());
    out.extend_from_slice(&tag.to_be_bytes());
    out.extend_from_slice(&[0; 4]);
    for chunk in chunks {
        chunk.write(&mut out);
    }
    let crc = packet_crc(&out);
    out[8..12].copy_from_slice(&crc.to_le_bytes());
    out
}

#[cfg(test)]
pub(super) fn fix_crc(bytes: &mut [u8]) {
    if bytes.len() >= 12 {
        let crc = packet_crc(bytes);
        bytes[8..12].copy_from_slice(&crc.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sctp_crc32c_vectors() {
        let sequence: Vec<u8> = (0..32).collect();
        let reverse: Vec<u8> = (0..32).rev().collect();
        for (input, expected) in [
            (&b"123456789"[..], 0xe3069283),
            (&[0; 32], 0x8a9136aa),
            (&[255; 32], 0x62a8ab43),
            (&sequence, 0x46dd794e),
            (&reverse, 0x113fdb5c),
        ] {
            assert_eq!(!crc_part(!0, input), expected);
        }
    }

    #[test]
    fn sctp_chunk_codec() {
        let full = Data {
            flags: 3,
            tsn: 7,
            stream: 0,
            ssn: 0,
            ppid: 53,
            bytes: &[0; DATA_PAYLOAD],
        };
        let last = packet(5001, 5000, 1, &[Chunk::Data(full)]);
        assert!(
            last.len() <= PATH_MTU && last.len() + 4 > PATH_MTU,
            "largest padded DATA packet fits"
        );
        let mut params = Vec::new();
        put_tlv(&mut params, 7, b"cookie");
        let init = Init {
            tag: 123,
            window: 1234,
            outbound: 7,
            inbound: 9,
            tsn: u32::MAX,
            params: &params,
        };
        let mut raw = Vec::new();
        put_tlv(&mut raw, 0xc009, b"other");
        let chunks = [
            Chunk::Data(Data {
                flags: 3,
                tsn: 42,
                stream: 1,
                ssn: 2,
                ppid: 53,
                bytes: b"d",
            }),
            Chunk::Init(init),
            Chunk::InitAck(init),
            Chunk::Sack(Sack {
                cum: 43,
                window: 999,
                gaps: &[0, 2, 0, 4],
                duplicates: &[1, 2, 3, 4],
            }),
            Chunk::Heartbeat(b"abc"),
            Chunk::HeartbeatAck(b"abc"),
            Chunk::Abort(1, &params),
            Chunk::Shutdown(43),
            Chunk::ShutdownAck,
            Chunk::Error(&params),
            Chunk::CookieEcho(b"cookie"),
            Chunk::CookieAck,
            Chunk::ShutdownComplete(1),
            Chunk::Unknown(Records(&raw).next().unwrap().unwrap()),
        ];
        let mut wire = packet(5001, 5000, 1234, &chunks);
        let decoded = Packet::parse(&wire).unwrap();
        assert_eq!(
            (decoded.src, decoded.dst, decoded.tag),
            (5001, 5000, 1234),
            "common header"
        );
        assert_eq!(
            decoded.chunks().collect::<Vec<_>>(),
            chunks,
            "every chunk round-trips"
        );
        let idx = wire.len() - ((raw.len() + 3) & !3) + 2;
        wire.truncate(idx - 2 + 9);
        for len in [9u16, 3, 10] {
            wire[idx..idx + 2].copy_from_slice(&len.to_be_bytes());
            let crc = packet_crc(&wire);
            wire[8..12].copy_from_slice(&crc.to_le_bytes());
            assert_eq!(
                Packet::parse(&wire).is_ok(),
                len == 9,
                "missing final padding accepted, short or overlong chunk refused: {len}"
            );
        }
        wire.truncate(15);
        assert!(Packet::parse(&wire).is_err(), "truncated chunk header");
    }
}
