//! AFKEPV2 packets and their EPIC service framing, as carried in the AFK rings of the DCP's
//! service endpoints (`0x20..0x2d`).
//!
//! Every ring entry holds one packet:
//!
//! * an 8-byte header: `seq: u8`, `flags: u8` (0 on AP->DCP), `channel: u16`, `body_len: u32`
//!   (bytes after the header);
//! * on channel 0, a 4-byte control opcode (`body_len` is always 4): the AP announces itself
//!   with [`CONTROL_AP_READY`] and both sides finish with [`CONTROL_INIT_DONE`];
//! * on a service channel, a 16-byte service header (`token: u64`, `subtype`, `category`,
//!   `flags`, five zero bytes), then for [`SUBTYPE_IPC`] an optional 8-byte command envelope
//!   (commands and responses only) and the `0x40`-byte `'ipcx'` header before the payload.
//!
//! Layouts follow `docs/hw-specs/apple-m4-t8132.md` §6. Encoding and decoding are pure, so the
//! whole wire contract is host-tested. Cost: one allocation and one copy per packet.
#![forbid(unsafe_code)]

use alloc::vec::Vec;

/// The per-packet header: sequence, flags, channel and body length.
pub const HEADER: usize = 8;
/// End of the service header (token, subtype, category, flags).
pub const SERVICE_END: usize = 0x18;
/// End of the command / response envelope.
pub const ENVELOPE_END: usize = 0x20;
/// The `'ipcx'` header in front of every IPC payload.
pub const IPCX_HEADER: usize = 0x40;
/// The `'ipcx'` magic, stored little-endian.
pub const IPCX_MAGIC: u32 = 0x6970_6378;
/// The name field of a publish report: 32 bytes at `+0x18`.
pub const PUBLISH_NAME: usize = 32;

/// Channel-0 control opcodes.
pub const CONTROL_AP_READY: u32 = 4;
pub const CONTROL_INIT_DONE: u32 = 5;

/// Service-header subtypes.
pub const SUBTYPE_PUBLISH: u8 = 0x11;
pub const SUBTYPE_OPEN: u8 = 0x12;
pub const SUBTYPE_CLOSE: u8 = 0x13;
pub const SUBTYPE_IPC: u8 = 0xc0;

/// Service-header categories.
pub const CATEGORY_REPORT: u8 = 0;
pub const CATEGORY_COMMAND: u8 = 1;
pub const CATEGORY_RESPONSE: u8 = 2;

/// Envelope flag: the body is an out-of-line descriptor rather than an inline `'ipcx'`.
pub const ENVELOPE_OUT_OF_LINE: u8 = 1;

/// IOReturn codes seen on the wire.
pub const IO_RETURN_SUCCESS: u32 = 0;
pub const IO_RETURN_BAD_ARGUMENT: u32 = 0xe000_02c2;
pub const IO_RETURN_UNSUPPORTED: u32 = 0xe000_02c7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EpicError {
    /// Shorter than its header, or `body_len` disagrees with the entry size.
    Truncated,
    /// Out-of-line envelope flag is set, but the descriptor body is truncated.
    TruncatedOutOfLine,
    /// An `'ipcx'` header without its magic, or a payload length past the packet.
    BadIpcx,
}

/// The 8-byte packet header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub seq: u8,
    pub flags: u8,
    pub channel: u16,
    pub body_len: u32,
}

impl Header {
    pub fn encode(&self, out: &mut [u8]) {
        out[0] = self.seq;
        out[1] = self.flags;
        out[2..4].copy_from_slice(&self.channel.to_le_bytes());
        out[4..8].copy_from_slice(&self.body_len.to_le_bytes());
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        let b = b.get(..HEADER)?;
        Some(Self { seq: b[0], flags: b[1], channel: u16le(b, 2), body_len: u32le(b, 4) })
    }
}

/// The `'ipcx'` header fields MakepadOS reads or writes; the remaining bytes are zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ipcx {
    pub flags: u16,
    pub cmd: u32,
    pub payload_len: u32,
}

impl Ipcx {
    pub fn encode(&self, out: &mut [u8]) {
        out[..IPCX_HEADER].fill(0);
        out[2..4].copy_from_slice(&self.flags.to_le_bytes());
        out[4..8].copy_from_slice(&self.cmd.to_le_bytes());
        out[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        out[12..16].copy_from_slice(&IPCX_MAGIC.to_le_bytes());
    }

    pub fn decode(b: &[u8]) -> Result<Self, EpicError> {
        let b = b.get(..IPCX_HEADER).ok_or(EpicError::BadIpcx)?;
        if u32le(b, 12) != IPCX_MAGIC {
            return Err(EpicError::BadIpcx);
        }
        Ok(Self { flags: u16le(b, 2), cmd: u32le(b, 4), payload_len: u32le(b, 8) })
    }
}

/// A decoded packet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Packet {
    /// Channel 0 control (`AP_READY`, `INIT_DONE`).
    Control { seq: u8, op: u32 },
    /// A service announced on `channel`.
    Publish { channel: u16, token: u64, name: Vec<u8> },
    /// The peer opened or closed one of its report channels.
    Open { channel: u16, token: u64 },
    Close { channel: u16, token: u64 },
    /// An unsolicited report: the `'ipcx'` header directly follows the service header.
    Report { channel: u16, token: u64, cmd: u32, flags: u16, payload: Vec<u8> },
    /// A request the peer expects a [`encode_response`] for.
    Command { channel: u16, token: u64, correlation: u8, cmd: u32, flags: u16, capacity: u32, payload: Vec<u8> },
    /// The answer to one of our commands; `status` is the envelope's IOReturn.
    Response { channel: u16, token: u64, correlation: u8, status: u32, cmd: u32, payload: Vec<u8> },
    /// A command or response with an out-of-line descriptor instead of an inline `'ipcx'`.
    OutOfLine { channel: u16, token: u64, category: u8, correlation: u8 },
    /// A service packet of a subtype this driver does not interpret.
    Other { channel: u16, subtype: u8, category: u8 },
}

/// Decodes one ring entry.
pub fn parse(pkt: &[u8]) -> Result<Packet, EpicError> {
    let h = Header::decode(pkt).ok_or(EpicError::Truncated)?;
    if h.body_len as usize != pkt.len() - HEADER {
        return Err(EpicError::Truncated);
    }
    if h.channel == 0 {
        if h.body_len != 4 {
            return Err(EpicError::Truncated);
        }
        // The opcode is the low byte; the DCP may fill the other three with 0xff (owned board).
        return Ok(Packet::Control { seq: h.seq, op: u32le(pkt, HEADER) & 0xff });
    }
    if pkt.len() < SERVICE_END {
        return Err(EpicError::Truncated);
    }
    let (channel, token, subtype, category) = (h.channel, u64le(pkt, 8), pkt[0x10], pkt[0x11]);
    Ok(match subtype {
        SUBTYPE_PUBLISH => {
            let raw = pkt.get(SERVICE_END..SERVICE_END + PUBLISH_NAME).ok_or(EpicError::Truncated)?;
            let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
            let mut name = Vec::new();
            name.try_reserve_exact(end).map_err(|_| EpicError::BadIpcx)?;
            name.extend_from_slice(&raw[..end]);
            Packet::Publish { channel, token, name }
        }
        SUBTYPE_OPEN => Packet::Open { channel, token },
        SUBTYPE_CLOSE => Packet::Close { channel, token },
        SUBTYPE_IPC if category == CATEGORY_REPORT => {
            let (ipcx, payload) = ipcx_at(pkt, SERVICE_END)?;
            Packet::Report { channel, token, cmd: ipcx.cmd, flags: ipcx.flags, payload }
        }
        SUBTYPE_IPC if category != CATEGORY_REPORT => {
            let env = pkt.get(SERVICE_END..ENVELOPE_END).ok_or(EpicError::Truncated)?;
            let (env_flags, correlation, word) = (env[0], env[1], u32le(env, 4));
            if env_flags & ENVELOPE_OUT_OF_LINE != 0 {
                if pkt.len() < ENVELOPE_END + 24 {
                    return Err(EpicError::TruncatedOutOfLine);
                }
                return Ok(Packet::OutOfLine { channel, token, category, correlation });
            }
            if category == CATEGORY_COMMAND || category == CATEGORY_RESPONSE {
                let (ipcx, payload) = ipcx_at(pkt, ENVELOPE_END)?;
                if category == CATEGORY_COMMAND {
                    Packet::Command { channel, token, correlation, cmd: ipcx.cmd, flags: ipcx.flags, capacity: word, payload }
                } else {
                    Packet::Response { channel, token, correlation, status: word, cmd: ipcx.cmd, payload }
                }
            } else {
                Packet::Other { channel, subtype, category }
            }
        }
        _ => Packet::Other { channel, subtype, category },
    })
}

/// True if `pkt` carries or signals an AFKEPV2 out-of-line IPC descriptor.
pub fn is_out_of_line(pkt: &[u8]) -> bool {
    match parse(pkt) {
        Ok(Packet::OutOfLine { .. }) | Err(EpicError::TruncatedOutOfLine) => true,
        Ok(_) => false,
        Err(_) => pkt.get(0x10..0x19).is_some_and(|b| {
            b[0] == SUBTYPE_IPC && b[1] != CATEGORY_REPORT && (b[8] & ENVELOPE_OUT_OF_LINE) != 0
        }),
    }
}

fn ipcx_at(pkt: &[u8], at: usize) -> Result<(Ipcx, Vec<u8>), EpicError> {
    let ipcx = Ipcx::decode(pkt.get(at..).ok_or(EpicError::BadIpcx)?)?;
    let start = at + IPCX_HEADER;
    let end = start.checked_add(ipcx.payload_len as usize).ok_or(EpicError::BadIpcx)?;
    if end != pkt.len() {
        return Err(EpicError::BadIpcx);
    }
    let slice = pkt.get(start..end).ok_or(EpicError::BadIpcx)?;
    let mut payload = Vec::new();
    payload.try_reserve_exact(slice.len()).map_err(|_| EpicError::BadIpcx)?;
    payload.extend_from_slice(slice);
    Ok((ipcx, payload))
}

/// Fallible channel-0 control packet (`body_len = 4`).
pub fn try_encode_control(seq: u8, op: u32) -> Option<Vec<u8>> {
    let mut b = Vec::new();
    b.try_reserve_exact(HEADER + 4).ok()?;
    b.resize(HEADER + 4, 0);
    Header { seq, flags: 0, channel: 0, body_len: 4 }.encode(&mut b);
    b[HEADER..].copy_from_slice(&op.to_le_bytes());
    Some(b)
}

/// A channel-0 control packet (`body_len = 4`).
pub fn encode_control(seq: u8, op: u32) -> Vec<u8> {
    try_encode_control(seq, op).expect("control packet")
}

fn try_service(seq: u8, channel: u16, token: u64, subtype: u8, category: u8, flags: u8, body_after_service: usize) -> Option<Vec<u8>> {
    let total = SERVICE_END.checked_add(body_after_service)?;
    let body_len = u32::try_from(total - HEADER).ok()?;
    let mut b = Vec::new();
    b.try_reserve_exact(total).ok()?;
    b.resize(total, 0);
    Header { seq, flags: 0, channel, body_len }.encode(&mut b);
    b[8..16].copy_from_slice(&token.to_le_bytes());
    (b[0x10], b[0x11], b[0x12]) = (subtype, category, flags);
    Some(b)
}

fn service(seq: u8, channel: u16, token: u64, subtype: u8, category: u8, flags: u8, body_after_service: usize) -> Vec<u8> {
    try_service(seq, channel, token, subtype, category, flags, body_after_service).expect("epic service packet")
}

/// Fallible [`encode_open`].
pub fn try_encode_open(seq: u8, channel: u16, token: u64, open: bool) -> Option<Vec<u8>> {
    try_service(seq, channel, token, if open { SUBTYPE_OPEN } else { SUBTYPE_CLOSE }, CATEGORY_REPORT, 1, 0)
}

/// Opens (`open = true`) or closes one of the peer's service channels: a 16-byte body with
/// service flags 1.
pub fn encode_open(seq: u8, channel: u16, token: u64, open: bool) -> Vec<u8> {
    try_encode_open(seq, channel, token, open).expect("open packet")
}

/// A publish report announcing `name` on `channel` (what the DCP sends; used by host tests).
pub fn encode_publish(seq: u8, channel: u16, token: u64, name: &[u8]) -> Vec<u8> {
    let mut b = service(seq, channel, token, SUBTYPE_PUBLISH, CATEGORY_REPORT, 0, PUBLISH_NAME);
    let n = name.len().min(PUBLISH_NAME - 1);
    b[SERVICE_END..SERVICE_END + n].copy_from_slice(&name[..n]);
    b
}

/// One AP->DCP (or, in tests, DCP->AP) IPC command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Command<'a> {
    pub channel: u16,
    pub token: u64,
    pub correlation: u8,
    pub cmd: u32,
    pub flags: u16,
    pub payload: &'a [u8],
}

/// Fallible [`encode_command`].
pub fn try_encode_command(seq: u8, c: &Command) -> Option<Vec<u8>> {
    let cap = IPCX_HEADER.checked_add(c.payload.len()).and_then(|v| u32::try_from(v).ok())?;
    let mut b = try_service(seq, c.channel, c.token, SUBTYPE_IPC, CATEGORY_COMMAND, 0, 8 + IPCX_HEADER + c.payload.len())?;
    b[SERVICE_END + 1] = c.correlation;
    b[SERVICE_END + 4..ENVELOPE_END].copy_from_slice(&cap.to_le_bytes());
    Ipcx { flags: c.flags, cmd: c.cmd, payload_len: c.payload.len() as u32 }.encode(&mut b[ENVELOPE_END..]);
    b[ENVELOPE_END + IPCX_HEADER..].copy_from_slice(c.payload);
    Some(b)
}

/// Encodes a command; the envelope advertises room for an equally sized response.
pub fn encode_command(seq: u8, c: &Command) -> Vec<u8> {
    try_encode_command(seq, c).expect("command packet")
}

/// Fallible [`encode_response`].
pub fn try_encode_response(seq: u8, request: &Command, status: u32, payload: &[u8]) -> Option<Vec<u8>> {
    let plen = u32::try_from(payload.len()).ok()?;
    let mut b = try_service(seq, request.channel, request.token, SUBTYPE_IPC, CATEGORY_RESPONSE, 0, 8 + IPCX_HEADER + payload.len())?;
    b[SERVICE_END + 1] = request.correlation;
    b[SERVICE_END + 4..ENVELOPE_END].copy_from_slice(&status.to_le_bytes());
    Ipcx { flags: request.flags, cmd: request.cmd, payload_len: plen }.encode(&mut b[ENVELOPE_END..]);
    b[ENVELOPE_END + IPCX_HEADER..].copy_from_slice(payload);
    Some(b)
}

/// Encodes the response to a peer's command: same channel, token, correlation, command and
/// flags; the envelope carries `status`, the payload the command's output.
pub fn encode_response(seq: u8, request: &Command, status: u32, payload: &[u8]) -> Vec<u8> {
    try_encode_response(seq, request, status, payload).expect("response packet")
}

/// A report (no envelope: the `'ipcx'` header starts at `+0x18`); used by host tests.
pub fn encode_report(seq: u8, channel: u16, token: u64, cmd: u32, payload: &[u8]) -> Vec<u8> {
    let mut b = service(seq, channel, token, SUBTYPE_IPC, CATEGORY_REPORT, 0, IPCX_HEADER + payload.len());
    Ipcx { flags: 0, cmd, payload_len: payload.len() as u32 }.encode(&mut b[SERVICE_END..]);
    b[SERVICE_END + IPCX_HEADER..].copy_from_slice(payload);
    b
}

pub(crate) fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
pub(crate) fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
pub(crate) fn u64le(b: &[u8], at: usize) -> u64 {
    u64::from(u32le(b, at)) | u64::from(u32le(b, at + 4)) << 32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_packets_carry_a_four_byte_body() {
        let b = encode_control(7, CONTROL_AP_READY);
        assert_eq!(b, [7, 0, 0, 0, 4, 0, 0, 0, 4, 0, 0, 0], "body_len 4, never 0");
        assert_eq!(parse(&b), Ok(Packet::Control { seq: 7, op: CONTROL_AP_READY }));
        let mut padded = encode_control(2, CONTROL_INIT_DONE);
        padded[HEADER + 1..].fill(0xff);
        assert_eq!(parse(&padded), Ok(Packet::Control { seq: 2, op: CONTROL_INIT_DONE }), "opcode is the low byte");
        let mut short = b.clone();
        short[4] = 0;
        assert_eq!(parse(&short), Err(EpicError::Truncated), "body_len must match the entry");
    }

    #[test]
    fn open_close_and_publish_framing() {
        let open = encode_open(3, 9, 0x1122_3344_5566_7788, true);
        assert_eq!(open.len(), HEADER + 16, "token + subtype/category/flags + five zero bytes");
        assert_eq!(&open[..8], &[3, 0, 9, 0, 16, 0, 0, 0]);
        assert_eq!(&open[8..16], &0x1122_3344_5566_7788u64.to_le_bytes());
        assert_eq!(&open[16..24], &[SUBTYPE_OPEN, CATEGORY_REPORT, 1, 0, 0, 0, 0, 0]);
        assert_eq!(parse(&open), Ok(Packet::Open { channel: 9, token: 0x1122_3344_5566_7788 }));
        let close = encode_open(4, 9, 1, false);
        assert_eq!((close[16], close[18]), (SUBTYPE_CLOSE, 1));
        assert_eq!(parse(&close), Ok(Packet::Close { channel: 9, token: 1 }));

        let publish = encode_publish(0, 3, 0, b"dispextE:dcpdptx-port-epic:1");
        assert_eq!(publish.len(), 56);
        assert_eq!(crate::dcp::decode_v2_publish(&publish).map(|(c, n)| (c, n.len())), Some((3, 28)), "agrees with the AFK drain");
        assert_eq!(parse(&publish), Ok(Packet::Publish { channel: 3, token: 0, name: b"dispextE:dcpdptx-port-epic:1".to_vec() }));
    }

    #[test]
    fn command_and_response_envelopes_sit_at_0x18_and_ipcx_at_0x20() {
        let payload = [0xa5u8; 0x20];
        let c = Command { channel: 3, token: 0xfeed, correlation: 2, cmd: 8, flags: 8, payload: &payload };
        let b = encode_command(5, &c);
        assert_eq!(b.len(), 0x60 + 0x20, "payload starts at +0x60");
        assert_eq!(u32le(&b, 4) as usize, b.len() - HEADER);
        assert_eq!((b[0x10], b[0x11], b[0x12]), (SUBTYPE_IPC, CATEGORY_COMMAND, 0));
        assert_eq!((b[0x18], b[0x19]), (0, 2), "inline, correlation");
        assert_eq!(u32le(&b, 0x1c), 0x60, "response capacity >= 0x40 + payload");
        assert_eq!(u16le(&b, 0x22), 8, "ipcx flags");
        assert_eq!(u32le(&b, 0x24), 8, "ipcx cmd");
        assert_eq!(u32le(&b, 0x28), 0x20, "ipcx payload_len");
        assert_eq!(&b[0x2c..0x30], &[0x78, 0x63, 0x70, 0x69], "'ipcx' stored little-endian");
        assert_eq!(&b[0x60..], &payload);
        assert_eq!(
            parse(&b),
            Ok(Packet::Command { channel: 3, token: 0xfeed, correlation: 2, cmd: 8, flags: 8, capacity: 0x60, payload: payload.to_vec() })
        );

        let mut out = [0u8; 0x20];
        out[0x10] = 1;
        let r = encode_response(6, &c, IO_RETURN_SUCCESS, &out);
        assert_eq!((r[0x11], r[0x19], u32le(&r, 0x1c)), (CATEGORY_RESPONSE, 2, 0));
        assert_eq!(
            parse(&r),
            Ok(Packet::Response { channel: 3, token: 0xfeed, correlation: 2, status: 0, cmd: 8, payload: out.to_vec() })
        );
        let err = encode_response(6, &c, IO_RETURN_BAD_ARGUMENT, &[]);
        assert!(matches!(parse(&err), Ok(Packet::Response { status: IO_RETURN_BAD_ARGUMENT, .. })));

        let mut ool = b.clone();
        ool[0x18] = ENVELOPE_OUT_OF_LINE;
        assert_eq!(parse(&ool), Ok(Packet::OutOfLine { channel: 3, token: 0xfeed, category: CATEGORY_COMMAND, correlation: 2 }));
        let mut bad = b.clone();
        bad[0x2c] ^= 1;
        assert_eq!(parse(&bad), Err(EpicError::BadIpcx));
    }

    #[test]
    fn reports_have_no_envelope() {
        // The live 48-byte report on the controller channels: an error word at payload +0x10.
        let mut data = [0u8; 0x20];
        data[0x10..0x14].copy_from_slice(&0xe011_5025u32.to_le_bytes());
        let b = encode_report(1, 9, 0, 0, &data);
        assert_eq!(b.len(), 0x58 + 0x20, "payload starts at +0x58");
        assert_eq!(u32le(&b, 0x18 + 12), IPCX_MAGIC, "'ipcx' directly after the service header");
        assert_eq!(parse(&b), Ok(Packet::Report { channel: 9, token: 0, cmd: 0, flags: 0, payload: data.to_vec() }));
        let mut long = b.clone();
        long[0x18 + 8] = 0x40;
        assert_eq!(parse(&long), Err(EpicError::BadIpcx), "payload_len past the packet");
        assert_eq!(parse(&b[..10]), Err(EpicError::Truncated));

        // ch-0 control body_len != 4, trailing Command bytes, and short OutOfLine are rejected.
        let mut bad_ctrl = encode_control(1, CONTROL_AP_READY);
        bad_ctrl[4] = 8;
        bad_ctrl.extend_from_slice(&[0; 4]);
        assert_eq!(parse(&bad_ctrl), Err(EpicError::Truncated));

        let mut extra_cmd = encode_command(1, &Command { channel: 3, token: 0, correlation: 1, cmd: 1, flags: 0, payload: &[1, 2] });
        extra_cmd[4] += 1;
        extra_cmd.push(0);
        assert_eq!(parse(&extra_cmd), Err(EpicError::BadIpcx));

        let mut short_ool = encode_command(1, &Command { channel: 3, token: 0, correlation: 1, cmd: 1, flags: 0, payload: &[] });
        short_ool[4] = 8;
        short_ool[0x18] = ENVELOPE_OUT_OF_LINE;
        short_ool.truncate(0x19);
        assert_eq!(parse(&short_ool), Err(EpicError::Truncated));

        let mut short_ool_desc = encode_command(1, &Command { channel: 3, token: 0, correlation: 1, cmd: 1, flags: 0, payload: &[] });
        short_ool_desc.truncate(ENVELOPE_END + 16);
        let desc_body_len = (short_ool_desc.len() - HEADER) as u32;
        short_ool_desc[4..8].copy_from_slice(&desc_body_len.to_le_bytes());
        short_ool_desc[0x18] = ENVELOPE_OUT_OF_LINE;
        assert_eq!(parse(&short_ool_desc), Err(EpicError::TruncatedOutOfLine));

        // Unknown nonzero IPC category must still check ENVELOPE_OUT_OF_LINE.
        let mut unknown_ool = encode_command(1, &Command { channel: 3, token: 0, correlation: 7, cmd: 1, flags: 0, payload: &[] });
        unknown_ool[0x11] = 3;
        unknown_ool[0x18] = ENVELOPE_OUT_OF_LINE;
        assert_eq!(parse(&unknown_ool), Ok(Packet::OutOfLine { channel: 3, token: 0, category: 3, correlation: 7 }));
        let mut unknown_short_ool = short_ool_desc;
        unknown_short_ool[0x11] = 3;
        assert_eq!(parse(&unknown_short_ool), Err(EpicError::TruncatedOutOfLine));
    }
}
