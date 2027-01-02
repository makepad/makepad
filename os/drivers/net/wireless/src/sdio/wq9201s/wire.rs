//! The layouts on the chip's data lines: lengths of a CMD53, the status block, the loader's messages
//! on function 1, the control messages on function 2 and the frames of data there. Plain bytes in, plain values out.
//!
//! From `os/docs/hw/rk3566/wq9201s-sdio-protocol.md`, sections 1.3 to 3.2, 5.3
//! and 5.4.
#![forbid(unsafe_code)]

use super::{StatusBytes, TransferMode};

/// The block size of functions 1 and 2.
pub const WIRE_BLOCK: usize = 256;

/// The two functions that carry everything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoFn {
    /// Boot ROM and DTOP: the firmware load.
    Loader = 1,
    /// Messages and frames of the Wi-Fi firmware.
    Wlan = 2,
}

impl IoFn {
    pub const fn number(self) -> u8 {
        self as u8
    }

    /// Its bit in the function masks of the CCCR.
    pub const fn bit(self) -> u8 {
        1 << self.number()
    }

    const fn index(self) -> usize {
        self.number() as usize - 1
    }
}

/// How many frames the chip takes from the host on one function.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Credits {
    /// Frames it takes without an answer. 0 until the firmware behind the function runs.
    pub window: u8,
    /// Frames it has consumed. Wraps.
    pub tx_done_seq: u8,
    /// `window` + `tx_done_seq`.
    pub tx_credit_head: u8,
    pub active_mask: u8,
}

/// What the chip reports at 0x09000 of function 0, and again behind every read of function 1 or 2.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatusBlock {
    /// Bytes the chip has produced, by function. Wraps.
    rx_wr_ptr: [u32; 2],
    /// Bytes the host has drained, by function. Wraps.
    rx_rd_ptr: [u32; 2],
    credits: [Credits; 2],
}

const _: () = assert!(core::mem::size_of::<StatusBlock>() <= 24 && !core::mem::needs_drop::<StatusBlock>());

impl StatusBlock {
    pub fn parse(bytes: &StatusBytes) -> StatusBlock {
        let credits = |at: usize| Credits { window: bytes[at], tx_done_seq: bytes[at + 1], tx_credit_head: bytes[at + 2], active_mask: bytes[at + 3] };
        StatusBlock {
            rx_wr_ptr: [le32(bytes, 0x00), le32(bytes, 0x04)],
            rx_rd_ptr: [le32(bytes, 0x1C), le32(bytes, 0x20)],
            credits: [credits(0x38), credits(0x3C)],
        }
    }

    pub const fn rx_wr_ptr(&self, function: IoFn) -> u32 {
        self.rx_wr_ptr[function.index()]
    }

    pub const fn rx_rd_ptr(&self, function: IoFn) -> u32 {
        self.rx_rd_ptr[function.index()]
    }

    /// Bytes that wait for the host: the address of the CMD53 that reads them.
    pub const fn pending(&self, function: IoFn) -> u32 {
        self.rx_wr_ptr(function).wrapping_sub(self.rx_rd_ptr(function))
    }

    pub const fn credits(&self, function: IoFn) -> Credits {
        self.credits[function.index()]
    }
}

/// A frame that does not have the documented layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameError {
    /// A marker or a fixed field differs.
    Marker,
    /// Two lengths disagree, or one exceeds what came.
    Length,
    /// The answer to another command.
    Command(u8),
}

/// How a frame of `frame_len` bytes goes out: always with at least one byte of padding.
pub const fn tx_wire(frame_len: usize) -> (TransferMode, usize) {
    if frame_len < WIRE_BLOCK {
        (TransferMode::Bytes, WIRE_BLOCK)
    } else {
        (TransferMode::Blocks, (frame_len / WIRE_BLOCK + 1) * WIRE_BLOCK)
    }
}

/// The bytes on the wire for `pending` ones: whole blocks, and one more for the status block.
pub const fn rx_wire(pending: usize) -> usize {
    (pending.div_ceil(WIRE_BLOCK) + 1) * WIRE_BLOCK
}

pub(super) fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub(super) fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

pub(super) fn put32(b: &mut [u8], at: usize, value: u32) {
    b[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

const MESSAGE: [u8; 4] = *b"WQMG";
const REPLY: [u8; 4] = *b"wqWQ";
const DTOP_CHANNEL: u32 = 7;
/// Ahead of the payload of a DTOP command.
const DTOP_TX_HEADER: usize = 0x1C;
/// Ahead of the body of a DTOP reply.
const DTOP_RX_HEADER: usize = 0x18;

/// The length field of a DTOP command, 4 less than its bytes.
const fn dtop_frame_len(payload: usize) -> usize {
    DTOP_TX_HEADER - 4 + payload
}

/// Whether the padding on the wire has room for the 4 bytes that the length field leaves out. It has for
/// every payload of whole words.
pub const fn dtop_payload_fits(payload: usize) -> bool {
    DTOP_TX_HEADER + payload <= tx_wire(dtop_frame_len(payload)).1
}

/// Writes a DTOP command to the start of `buf` and zeroes its padding. Returns the length field.
/// The payload has to pass [`dtop_payload_fits`] and fit `buf`.
pub(super) fn put_dtop_command(buf: &mut [u8], command: u8, payload: &[u8]) -> usize {
    let frame_len = dtop_frame_len(payload.len());
    let end = DTOP_TX_HEADER + payload.len();
    let wire = &mut buf[..tx_wire(frame_len).1];
    put32(wire, 0x00, frame_len as u32);
    put32(wire, 0x04, DTOP_CHANNEL);
    wire[0x08..0x0C].copy_from_slice(&(16 + payload.len() as u32).to_be_bytes());
    wire[0x0C..0x10].copy_from_slice(&MESSAGE);
    put32(wire, 0x10, command.into());
    put32(wire, 0x14, payload.len() as u32);
    put32(wire, 0x18, 0);
    wire[DTOP_TX_HEADER..end].copy_from_slice(payload);
    wire[end..].fill(0);
    frame_len
}

/// The answer to one DTOP command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DtopReply<'a> {
    /// Always the same after a success. What it says otherwise is unknown.
    pub stamp: u32,
    pub body: &'a [u8],
}

impl DtopReply<'_> {
    /// Takes `frame` as the whole answer to `command`.
    pub fn parse(frame: &[u8], command: u8) -> Result<DtopReply<'_>, FrameError> {
        let Some((head, body)) = frame.split_first_chunk::<DTOP_RX_HEADER>() else { return Err(FrameError::Length) };
        if head[..4] != REPLY || head[4..6] != [0, 1] || head[8..12] != MESSAGE {
            return Err(FrameError::Marker);
        }
        if head[12] != command {
            return Err(FrameError::Command(head[12]));
        }
        let inner = u16::from_be_bytes([head[6], head[7]]) as usize;
        if le32(head, 0x10) as usize != body.len() || inner != 16 + body.len() {
            return Err(FrameError::Length);
        }
        Ok(DtopReply { stamp: le32(head, 0x14), body })
    }
}

const CONTROL_CLASS: u32 = 0x2033;
const DATA_CLASS: u32 = 0x0833;
/// Below the length in the first word of a subframe.
const CLASS_MASK: u32 = 0x3FFF;
const CONTROL_CHANNEL: u32 = 2;
const DATA_CHANNEL: u32 = 1;
/// Ahead of the body of a subframe.
const SUBFRAME_HEADER: usize = 24;
/// Behind the body of a received subframe, once padded to whole words.
const SUBFRAME_FOOTER: usize = 4;

/// What a subframe of the control stream is.
pub mod kind {
    /// From the host: a message for the firmware.
    pub const COMMAND: u32 = 1;
    /// The firmware took a command; the body starts with its ID.
    pub const COMMAND_ACK: u32 = 5;
    /// A confirmation or an indication: [`super::RwnxMsgHdr`] and its parameters.
    pub const MESSAGE: u32 = 6;
    /// The Wi-Fi firmware runs.
    pub const BOOT_READY: u32 = 8;
    /// Frames to the firmware are done with, or credits come back. Its body is not understood.
    pub const TX_DONE: u32 = 11;
    /// What became of a frame of the key handshake; the body is one byte.
    pub const TX_STATUS: u32 = 16;
    /// In [`super::DATA_STREAM`]: a received frame behind its descriptor.
    pub const RX_FRAME: u32 = 0x1000;
}

/// The stream of control subframes and events.
pub const CONTROL_STREAM: u16 = 6;
/// The stream of received frames.
pub const DATA_STREAM: u16 = 7;
/// The host as the sender of a message.
pub const HOST_TASK: u16 = 0x001F;

/// The header of a message to or from the Wi-Fi firmware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RwnxMsgHdr {
    /// The task in [15:10], its message in [9:0].
    pub id: u16,
    pub dest_id: u16,
    pub src_id: u16,
    pub param_len: u16,
}

impl RwnxMsgHdr {
    pub const BYTES: usize = 8;

    /// Splits the body of a message into its header and exactly its parameters.
    pub fn split(body: &[u8]) -> Result<(RwnxMsgHdr, &[u8]), FrameError> {
        let Some((head, param)) = body.split_first_chunk::<{ Self::BYTES }>() else { return Err(FrameError::Length) };
        let header = RwnxMsgHdr { id: le16(head, 0), dest_id: le16(head, 2), src_id: le16(head, 4), param_len: le16(head, 6) };
        if header.param_len as usize != param.len() {
            return Err(FrameError::Length);
        }
        Ok((header, param))
    }
}

/// The length of a control frame with `param_len` bytes of parameters.
pub const fn control_frame_len(param_len: usize) -> usize {
    8 + (SUBFRAME_HEADER + RwnxMsgHdr::BYTES + param_len).next_multiple_of(4)
}

/// Where the parameters of a control frame start.
const CONTROL_PARAM: usize = 0x28;

/// Writes a message from the host to the start of `buf`, with parameters and padding of zeros, and
/// returns the parameters to fill in. The frame has to fit `buf`, and `param_len` 16 bits.
pub(super) fn start_control(buf: &mut [u8], seq: u16, id: u16, dest_id: u16, param_len: usize) -> &mut [u8] {
    let frame_len = control_frame_len(param_len);
    let wire = &mut buf[..tx_wire(frame_len).1];
    wire.fill(0);
    put32(wire, 0x00, frame_len as u32);
    put32(wire, 0x04, CONTROL_CHANNEL);
    put32(wire, 0x08, (frame_len as u32 - 8) << 12 | CONTROL_CLASS);
    put32(wire, 0x0C, (seq as u32) << 16 | 0x4001);
    put32(wire, 0x10, kind::COMMAND);
    put32(wire, 0x1C, (RwnxMsgHdr::BYTES + param_len) as u32);
    for (at, field) in (0x20..).step_by(2).zip([id, dest_id, HOST_TASK, param_len as u16]) {
        wire[at..at + 2].copy_from_slice(&field.to_le_bytes());
    }
    &mut wire[CONTROL_PARAM..][..param_len]
}

/// [`start_control`] with its parameters. Returns the length field.
pub(super) fn put_control(buf: &mut [u8], seq: u16, id: u16, dest_id: u16, param: &[u8]) -> usize {
    start_control(buf, seq, id, dest_id, param.len()).copy_from_slice(param);
    control_frame_len(param.len())
}

/// Destination, source and type.
pub const ETH_HEADER: usize = 14;
/// The longest Ethernet frame to send, with a VLAN tag and without its checksum.
pub const ETH_FRAME_MAX: usize = 1518;
/// The type of a frame of the key handshake.
pub const EAPOL: [u8; 2] = [0x88, 0x8E];
/// Ahead of the Ethernet frame in what goes out: the transport's header, then 96 bytes of descriptor.
const DATA_HEADER: usize = 0x80;
/// Ends the descriptor.
const DATA_MARK: u32 = 0xA5A5_A5A5;

const fn data_frame_len(eth_len: usize) -> usize {
    (DATA_HEADER + eth_len).next_multiple_of(4)
}

/// Writes `eth` as a frame of data to the start of `buf` and zeroes its padding. Returns the length
/// field. Its length has to be [`ETH_HEADER`] to [`ETH_FRAME_MAX`], and the frame has to fit `buf`.
pub(super) fn put_ethernet(buf: &mut [u8], seq: u16, vif_idx: u8, eth: &[u8]) -> usize {
    let frame_len = data_frame_len(eth.len());
    let (head, rest) = buf[..tx_wire(frame_len).1].split_at_mut(DATA_HEADER);
    let is_eapol = eth[12..ETH_HEADER] == EAPOL;
    let is_arp_or_bcast = eth[12..ETH_HEADER] == [0x08, 0x06] || eth[..6] == [0xFF; 6];
    head.fill(0);
    put32(head, 0x00, frame_len as u32);
    put32(head, 0x04, DATA_CHANNEL);
    put32(head, 0x08, (frame_len as u32 - 8) << 12 | DATA_CLASS);
    put32(head, 0x0C, (seq as u32) << 16 | 0x1003);
    put32(head, 0x10, is_eapol as u32);
    put32(head, 0x1C, (DATA_HEADER - 0x20 + eth.len()) as u32);
    put32(head, 0x40, eth.len() as u32);
    // One segment.
    put32(head, 0x4C, 1);
    head[0x54..0x62].copy_from_slice(&eth[..ETH_HEADER]);
    // No traffic class of its own.
    head[0x76] = 0xFF;
    head[0x77] = vif_idx;
    head[0x78] = if is_eapol || is_arp_or_bcast { 0x42 } else { 0x02 };
    put32(head, 0x7C, DATA_MARK);
    let (data, padding) = rest.split_at_mut(eth.len());
    data.copy_from_slice(eth);
    padding.fill(0);
    frame_len
}

/// One of the frames that a read of function 2 brings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subframe<'a> {
    /// Control, or else data and management.
    pub is_control: bool,
    /// [`CONTROL_STREAM`] or [`DATA_STREAM`].
    pub stream: u16,
    pub seq: u16,
    /// One of [`kind`].
    pub kind: u32,
    pub body: &'a [u8],
}

/// The subframes of one read, without the status block behind them. It ends at the first bad one.
pub struct Subframes<'a>(&'a [u8]);

impl<'a> Subframes<'a> {
    pub const fn new(received: &'a [u8]) -> Self {
        Subframes(received)
    }

    fn take(&mut self) -> Result<Subframe<'a>, FrameError> {
        let rest = core::mem::take(&mut self.0);
        let Some(head) = rest.first_chunk::<SUBFRAME_HEADER>() else { return Err(FrameError::Length) };
        let word = le32(head, 0);
        let is_control = match word & CLASS_MASK {
            CONTROL_CLASS => true,
            DATA_CLASS => false,
            _ => return Err(FrameError::Marker),
        };
        let len = (word >> 14) as usize * 4;
        let body_len = le32(head, 0x14) as usize;
        // No body longer than what came, so the sum below cannot wrap.
        if body_len > rest.len() || len != (SUBFRAME_HEADER + body_len).next_multiple_of(4) + SUBFRAME_FOOTER {
            return Err(FrameError::Length);
        }
        let Some((frame, rest)) = rest.split_at_checked(len) else { return Err(FrameError::Length) };
        self.0 = rest;
        Ok(Subframe { is_control, stream: le16(head, 4), seq: le16(head, 6), kind: le32(head, 8), body: &frame[SUBFRAME_HEADER..][..body_len] })
    }
}

impl<'a> Iterator for Subframes<'a> {
    type Item = Result<Subframe<'a>, FrameError>;

    fn next(&mut self) -> Option<Self::Item> {
        (!self.0.is_empty()).then(|| self.take())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_on_the_wire_follow_the_frame() {
        for (frame, mode, wire) in [(24, TransferMode::Bytes, 256), (255, TransferMode::Bytes, 256), (256, TransferMode::Blocks, 512), (280, TransferMode::Blocks, 512), (1024, TransferMode::Blocks, 1280)] {
            assert_eq!(tx_wire(frame), (mode, wire), "{frame}");
        }
        for (pending, wire) in [(1, 512), (0x24, 512), (256, 512), (257, 768), (4096, 4352)] {
            assert_eq!(rx_wire(pending), wire, "{pending}");
        }
        // Only odd lengths near the end of a block have no room for the 4 uncounted bytes.
        assert!((0..=1000).step_by(4).all(dtop_payload_fits));
        assert_eq!((0..512).filter(|&n| !dtop_payload_fits(n)).collect::<std::vec::Vec<_>>(), [229, 230, 231, 485, 486, 487]);
    }

    #[test]
    fn the_status_block_gives_pending_bytes_across_a_wrap() {
        let mut bytes = [0xEE; 256];
        for (at, value) in [(0x00, 5u32), (0x04, 0x24), (0x1C, 0xFFFF_FFFB), (0x20, 0)] {
            put32(&mut bytes, at, value);
        }
        bytes[0x38..0x40].copy_from_slice(&[1, 0xFF, 0, 3, 0x77, 2, 0x79, 3]);
        let status = StatusBlock::parse(&bytes);
        assert_eq!((status.pending(IoFn::Loader), status.pending(IoFn::Wlan)), (10, 0x24));
        assert_eq!((status.rx_wr_ptr(IoFn::Loader), status.rx_rd_ptr(IoFn::Loader)), (5, 0xFFFF_FFFB));
        assert_eq!(status.credits(IoFn::Loader), Credits { window: 1, tx_done_seq: 0xFF, tx_credit_head: 0, active_mask: 3 });
        assert_eq!(status.credits(IoFn::Wlan), Credits { window: 119, tx_done_seq: 2, tx_credit_head: 121, active_mask: 3 });
    }

    #[test]
    fn a_dtop_command_has_its_documented_bytes() {
        let mut buf = [0xEE; 512];
        assert_eq!(put_dtop_command(&mut buf, 0x20, &[4, 0, 0, 0, 2, 0, 0, 0]), 32);
        let expected = [32, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 24, b'W', b'Q', b'M', b'G', 0x20, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 2, 0, 0, 0];
        assert_eq!(buf[..36], expected);
        assert!(buf[36..256].iter().all(|&b| b == 0) && buf[256..].iter().all(|&b| b == 0xEE));
    }

    #[test]
    fn a_dtop_reply_is_taken_only_whole() {
        let mut frame = *b"wqWQ\x00\x01\x00\x14WQMG\x02\x7d\x01\x2e\x04\x00\x00\x00\x00\xcf\x35\x58\x08\x00\x00\x00";
        assert_eq!(DtopReply::parse(&frame, 2), Ok(DtopReply { stamp: 0x5835_CF00, body: &[8, 0, 0, 0] }));
        assert_eq!(DtopReply::parse(&frame, 3), Err(FrameError::Command(2)));
        for len in 0..frame.len() {
            assert_eq!(DtopReply::parse(&frame[..len], 2), Err(FrameError::Length), "{len}");
        }
        for (at, error) in [(0, FrameError::Marker), (5, FrameError::Marker), (8, FrameError::Marker), (7, FrameError::Length), (0x10, FrameError::Length), (0x13, FrameError::Length)] {
            frame[at] ^= 0x80;
            assert_eq!(DtopReply::parse(&frame, 2), Err(error), "{at}");
            frame[at] ^= 0x80;
        }
    }

    #[test]
    fn a_control_command_has_its_documented_bytes() {
        let mut buf = [0xEE; 256];
        assert_eq!(put_control(&mut buf, 1, 0x0004, 0, &[]), 40);
        let words = [40, 2, 32 << 12 | 0x2033, 0x0001_4001, 1, 0, 0, 8, 0x0000_0004, 0x0000_001F];
        for (n, word) in words.into_iter().enumerate() {
            assert_eq!(le32(&buf, n * 4), word, "word {n}");
        }
        assert!(buf[40..].iter().all(|&b| b == 0));
        assert_eq!(put_control(&mut buf, 2, 0x0080, 0, &[9; 5]), 48, "padded to whole words");
        assert_eq!((le32(&buf, 0x1C), &buf[0x28..0x30]), (13, &[9, 9, 9, 9, 9, 0, 0, 0][..]));
    }

    #[test]
    fn subframes_end_at_the_first_bad_one() {
        let mut bytes = [0u8; 36 + 32];
        for (at, len, class, body) in [(0, 36, CONTROL_CLASS, 8), (36, 32, DATA_CLASS, 1)] {
            put32(&mut bytes, at, len << 12 | class);
            put32(&mut bytes, at + 4, 0x0003_0006);
            put32(&mut bytes, at + 8, kind::BOOT_READY);
            put32(&mut bytes, at + 0x14, body);
        }
        let all = |bytes: &[u8]| Subframes::new(bytes).map(|f| f.map(|f| (f.is_control, f.stream, f.seq, f.kind, f.body.len()))).collect::<std::vec::Vec<_>>();
        let first = Ok((true, 6, 3, 8, 8));
        assert_eq!(all(&bytes), [first, Ok((false, 6, 3, 8, 1))]);
        assert_eq!(all(&bytes[..67]), [first, Err(FrameError::Length)]);
        assert_eq!(all(&bytes[..40]), [first, Err(FrameError::Length)]);
        for (at, value, error) in [(0, 0x24034, FrameError::Marker), (0, 40 << 12 | CONTROL_CLASS, FrameError::Length), (0x14, 9, FrameError::Length), (0x14, u32::MAX, FrameError::Length)] {
            let mut bad = bytes;
            put32(&mut bad, at, value);
            assert_eq!(all(&bad), [Err(error)]);
        }
    }
}
