use super::{
    invalid,
    wire::{put, put_vec, take, varint, vector, MAX_VARINT},
    Result,
};

/// ACK ranges are inclusive and ordered from the largest to the smallest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frame {
    Padding,
    Ping,
    Ack { delay: u64, ranges: Vec<(u64, u64)>, ecn: Option<[u64; 3]> },
    ResetStream { id: u64, code: u64, size: u64 },
    StopSending { id: u64, code: u64 },
    Crypto { offset: u64, data: Vec<u8> },
    NewToken(Vec<u8>),
    Stream { id: u64, offset: u64, fin: bool, data: Vec<u8> },
    MaxData(u64),
    MaxStreamData(u64, u64),
    MaxStreams { uni: bool, max: u64 },
    DataBlocked(u64),
    StreamDataBlocked(u64, u64),
    StreamsBlocked { uni: bool, max: u64 },
    NewConnectionId { seq: u64, retire: u64, cid: Vec<u8>, token: [u8; 16] },
    RetireConnectionId(u64),
    PathChallenge([u8; 8]),
    PathResponse([u8; 8]),
    Close { code: u64, frame: Option<u64>, reason: Vec<u8> },
    HandshakeDone,
    Datagram(Vec<u8>),
}
impl Frame {
    pub fn ack_eliciting(&self) -> bool {
        !matches!(self, Self::Padding | Self::Ack { .. } | Self::Close { .. })
    }
    pub fn retransmit(&self) -> bool {
        self.ack_eliciting() && !matches!(self, Self::Ping | Self::Datagram(_) | Self::PathResponse(_))
    }
    pub fn decode(b: &mut &[u8]) -> Result<Self> {
        use Frame::*;
        let raw_len = b.len();
        let kind = varint(b)?;
        if kind < 64 && raw_len - b.len() != 1 {
            return Err(invalid("nonminimal QUIC frame type"));
        }
        Ok(match kind {
            0 => Padding,
            1 => Ping,
            2 | 3 => {
                let mut largest = varint(b)?;
                let delay = varint(b)?;
                let count = varint(b)?;
                let mut first = largest.checked_sub(varint(b)?).ok_or_else(|| invalid("ACK underflow"))?;
                let mut ranges = vec![(first, largest)];
                for _ in 0..count {
                    largest = first.checked_sub(varint(b)? + 2).ok_or_else(|| invalid("bad ACK gap"))?;
                    first = largest.checked_sub(varint(b)?).ok_or_else(|| invalid("bad ACK range"))?;
                    ranges.push((first, largest));
                }
                let ecn = if kind == 3 { Some([varint(b)?, varint(b)?, varint(b)?]) } else { None };
                Ack { delay, ranges, ecn }
            }
            4 => ResetStream { id: varint(b)?, code: varint(b)?, size: varint(b)? },
            5 => StopSending { id: varint(b)?, code: varint(b)? },
            6 => Crypto { offset: varint(b)?, data: vector(b)?.to_vec() },
            7 => NewToken(vector(b)?.to_vec()),
            8..=15 => {
                let id = varint(b)?;
                let offset = if kind & 4 != 0 { varint(b)? } else { 0 };
                let data = if kind & 2 != 0 { vector(b)? } else { std::mem::take(b) };
                if data.len() as u64 > MAX_VARINT - offset {
                    return Err(invalid("stream offset overflow"));
                }
                Stream { id, offset, fin: kind & 1 != 0, data: data.to_vec() }
            }
            16 => MaxData(varint(b)?),
            17 => MaxStreamData(varint(b)?, varint(b)?),
            18 | 19 => MaxStreams { uni: kind == 19, max: stream_limit(b)? },
            20 => DataBlocked(varint(b)?),
            21 => StreamDataBlocked(varint(b)?, varint(b)?),
            22 | 23 => StreamsBlocked { uni: kind == 23, max: stream_limit(b)? },
            24 => {
                let seq = varint(b)?;
                let retire = varint(b)?;
                let n = take(b, 1)?[0] as usize;
                if retire > seq || !(1..=20).contains(&n) {
                    return Err(invalid("invalid NEW_CONNECTION_ID"));
                }
                NewConnectionId { seq, retire, cid: take(b, n)?.to_vec(), token: take(b, 16)?.try_into().unwrap() }
            }
            25 => RetireConnectionId(varint(b)?),
            26 => PathChallenge(take(b, 8)?.try_into().unwrap()),
            27 => PathResponse(take(b, 8)?.try_into().unwrap()),
            28 | 29 => Close {
                code: varint(b)?,
                frame: if kind == 28 { Some(varint(b)?) } else { None },
                reason: vector(b)?.to_vec(),
            },
            30 => HandshakeDone,
            48 => Datagram(std::mem::take(b).to_vec()),
            49 => Datagram(vector(b)?.to_vec()),
            _ => return Err(invalid("unknown QUIC frame")),
        })
    }
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<()> {
        use Frame::*;
        let mut nums = |values: &[u64]| -> Result<()> {
            for v in values {
                put(out, *v)?;
            }
            Ok(())
        };
        match self {
            Padding => nums(&[0]),
            Ping => nums(&[1]),
            Ack { delay, ranges, ecn } => {
                let &(lo, hi) = ranges.first().ok_or_else(|| invalid("empty ACK"))?;
                nums(&[
                    if ecn.is_some() { 3 } else { 2 },
                    hi,
                    *delay,
                    ranges.len() as u64 - 1,
                    hi.checked_sub(lo).ok_or_else(|| invalid("bad ACK range"))?,
                ])?;
                let mut prev = lo;
                for &(lo, hi) in &ranges[1..] {
                    nums(&[
                        prev.checked_sub(hi)
                            .and_then(|v| v.checked_sub(2))
                            .ok_or_else(|| invalid("bad ACK gap"))?,
                        hi.checked_sub(lo).ok_or_else(|| invalid("bad ACK range"))?,
                    ])?;
                    prev = lo;
                }
                if let Some(e) = ecn {
                    nums(e)?;
                }
                Ok(())
            }
            ResetStream { id, code, size } => nums(&[4, *id, *code, *size]),
            StopSending { id, code } => nums(&[5, *id, *code]),
            Crypto { offset, data } => {
                nums(&[6, *offset])?;
                put_vec(out, data)
            }
            NewToken(t) => {
                nums(&[7])?;
                put_vec(out, t)
            }
            Stream { id, offset, fin, data } => {
                let off = *offset != 0;
                nums(&[10 + 4 * u64::from(off) + u64::from(*fin), *id])?;
                if off {
                    nums(&[*offset])?;
                }
                put_vec(out, data)
            }
            MaxData(n) => nums(&[16, *n]),
            MaxStreamData(id, n) => nums(&[17, *id, *n]),
            MaxStreams { uni, max } => nums(&[18 + u64::from(*uni), *max]),
            DataBlocked(n) => nums(&[20, *n]),
            StreamDataBlocked(id, n) => nums(&[21, *id, *n]),
            StreamsBlocked { uni, max } => nums(&[22 + u64::from(*uni), *max]),
            NewConnectionId { seq, retire, cid, token } => {
                if !(1..=20).contains(&cid.len()) || retire > seq {
                    return Err(invalid("bad NEW_CONNECTION_ID"));
                }
                nums(&[24, *seq, *retire, cid.len() as u64])?;
                out.extend(cid);
                out.extend(token);
                Ok(())
            }
            RetireConnectionId(n) => nums(&[25, *n]),
            PathChallenge(v) | PathResponse(v) => {
                nums(&[if matches!(self, PathChallenge(_)) { 26 } else { 27 }])?;
                out.extend(v);
                Ok(())
            }
            Close { code, frame, reason } => {
                nums(&[if frame.is_some() { 28 } else { 29 }, *code])?;
                if let Some(f) = frame {
                    nums(&[*f])?;
                }
                put_vec(out, reason)
            }
            HandshakeDone => nums(&[30]),
            Datagram(d) => {
                nums(&[49])?;
                put_vec(out, d)
            }
        }
    }
}
fn stream_limit(b: &mut &[u8]) -> Result<u64> {
    let n = varint(b)?;
    if n > 1 << 60 {
        Err(invalid("stream limit overflow"))
    } else {
        Ok(n)
    }
}
