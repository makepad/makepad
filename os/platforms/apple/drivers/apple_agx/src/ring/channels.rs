//! Firmware channel table, ring pointer blocks, and firmware channel message codecs.
//!
//! G16G MainConfig uses the 32-byte descriptors in `main_channels` (§3.5).
#![forbid(unsafe_code)]

use core::fmt;

use super::{array_prefix, read_u32_le, read_u64_le, RingError};

pub const CHANNEL_INFO_BYTES: usize = 0x10;
pub const FW_CHANNEL_COUNT: usize = 17;

/// One `ChannelInfo` entry: GPU VAs of a channel's pointer block and of its ring buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChannelInfo {
    pub state_addr: u64,
    pub ringbuffer_addr: u64,
}

impl ChannelInfo {
    pub fn encode(&self) -> [u8; CHANNEL_INFO_BYTES] {
        let mut out = [0u8; CHANNEL_INFO_BYTES];
        out[0x00..0x08].copy_from_slice(&self.state_addr.to_le_bytes());
        out[0x08..0x10].copy_from_slice(&self.ringbuffer_addr.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, RingError> {
        let raw = array_prefix::<CHANNEL_INFO_BYTES>(src).ok_or(RingError::BufferTooSmall)?;
        Ok(Self { state_addr: read_u64_le(raw, 0x00), ringbuffer_addr: read_u64_le(raw, 0x08) })
    }
}

/// Firmware channels in `ChannelInfo` table order (`channelNames`, §3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum FwChannelId {
    Ta0,
    ThreeD0,
    Cl0,
    Ta1,
    ThreeD1,
    Cl1,
    Ta2,
    ThreeD2,
    Cl2,
    Ta3,
    ThreeD3,
    Cl3,
    DevCtrl,
    EventAndLogs,
    KTraceAndStats,
    Aux,
    Unused,
}

pub const CHANNEL_NAMES: [&str; FW_CHANNEL_COUNT] = [
    "TA_0", "3D_0", "CL_0", "TA_1", "3D_1", "CL_1", "TA_2", "3D_2", "CL_2", "TA_3", "3D_3", "CL_3",
    "DevCtrl", "Event/FWLog", "KTrace/Stats", "Aux", "Unused",
];

impl FwChannelId {
    pub const ALL: [Self; FW_CHANNEL_COUNT] = [
        Self::Ta0, Self::ThreeD0, Self::Cl0, Self::Ta1, Self::ThreeD1, Self::Cl1, Self::Ta2,
        Self::ThreeD2, Self::Cl2, Self::Ta3, Self::ThreeD3, Self::Cl3, Self::DevCtrl, Self::EventAndLogs,
        Self::KTraceAndStats, Self::Aux, Self::Unused,
    ];

    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn name(self) -> &'static str {
        CHANNEL_NAMES[self as usize]
    }
}

/// Ring pointer block: `read_ptr` at `+0x00` and `write_ptr` at `WRITE_OFF`, zero-padded to
/// the documented block size `BYTES` (`0x30` B for `ChannelStateFields`, `0x20` B for `FWControlStateFields`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RingStateFields<const BYTES: usize, const WRITE_OFF: usize> {
    pub read_ptr: u32,
    pub write_ptr: u32,
}

/// `ChannelStateFields` (`0x30` B): `read_ptr` at `+0x00`, `write_ptr` at `+0x20`.
pub type ChannelStateFields = RingStateFields<0x30, 0x20>;
/// `FWControlStateFields` (`0x20` B): `read_ptr` at `+0x00`, `write_ptr` at `+0x10`.
pub type FwControlStateFields = RingStateFields<0x20, 0x10>;

impl<const BYTES: usize, const WRITE_OFF: usize> RingStateFields<BYTES, WRITE_OFF> {
    pub const READ_PTR_OFF: usize = 0x00;
    pub const WRITE_PTR_OFF: usize = WRITE_OFF;
    const LAYOUT_OK: () = assert!(WRITE_OFF >= 4 && WRITE_OFF + 4 <= BYTES);

    pub fn encode(&self) -> [u8; BYTES] {
        let () = Self::LAYOUT_OK;
        let mut out = [0u8; BYTES];
        out[0x00..0x04].copy_from_slice(&self.read_ptr.to_le_bytes());
        out[WRITE_OFF..WRITE_OFF + 4].copy_from_slice(&self.write_ptr.to_le_bytes());
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, RingError> {
        let () = Self::LAYOUT_OK;
        let raw = array_prefix::<BYTES>(src).ok_or(RingError::BufferTooSmall)?;
        Ok(Self { read_ptr: read_u32_le(raw, 0x00), write_ptr: read_u32_le(raw, WRITE_OFF) })
    }
}

/// Firmware channel message types (`u32 msg_type` at `+0x00`, §3.3).
pub const FW_MSG_TYPE_FAULT: u32 = 0;
pub const FW_MSG_TYPE_FLAG: u32 = 1;
pub const FW_MSG_TYPE_FW_LOG: u32 = 3;
/// Byte size of `FaultMsg` and `FlagMsg`.
pub const EVENT_MSG_BYTES: usize = 0x48;
pub const FW_LOG_MSG_BYTES: usize = 0xd8;
pub const FW_LOG_TEXT_BYTES: usize = 0xc8;

/// `FaultMsg` (`0x48` B, `msg_type = 0`): raw fault payload at `+0x04..+0x48`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultMsg {
    pub payload: [u8; 0x44],
}

impl FaultMsg {
    pub fn encode(&self) -> [u8; EVENT_MSG_BYTES] {
        let mut out = typed_msg_bytes::<EVENT_MSG_BYTES>(FW_MSG_TYPE_FAULT);
        out[0x04..0x48].copy_from_slice(&self.payload);
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, RingError> {
        let raw = typed_msg::<EVENT_MSG_BYTES>(src, FW_MSG_TYPE_FAULT)?;
        let mut payload = [0u8; 0x44];
        payload.copy_from_slice(&raw[0x04..0x48]);
        Ok(Self { payload })
    }
}

/// `FlagMsg` (`0x48` B, `msg_type = 1`): 128-bit event firing bitmap at `+0x04`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlagMsg {
    pub firing: [u64; 2],
    pub unk_14: u16,
    pub tail: [u8; 0x32],
}

impl FlagMsg {
    pub const fn firing_bitmap(&self) -> u128 {
        (self.firing[0] as u128) | ((self.firing[1] as u128) << 64)
    }

    /// Returns `true` when event `bit` fires; `false` when it is clear or `bit >= 128`.
    pub const fn is_firing(&self, bit: u8) -> bool {
        bit < 128 && (self.firing_bitmap() >> bit) & 1 != 0
    }

    pub fn encode(&self) -> [u8; EVENT_MSG_BYTES] {
        let mut out = typed_msg_bytes::<EVENT_MSG_BYTES>(FW_MSG_TYPE_FLAG);
        out[0x04..0x0c].copy_from_slice(&self.firing[0].to_le_bytes());
        out[0x0c..0x14].copy_from_slice(&self.firing[1].to_le_bytes());
        out[0x14..0x16].copy_from_slice(&self.unk_14.to_le_bytes());
        out[0x16..0x48].copy_from_slice(&self.tail);
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, RingError> {
        let raw = typed_msg::<EVENT_MSG_BYTES>(src, FW_MSG_TYPE_FLAG)?;
        let mut tail = [0u8; 0x32];
        tail.copy_from_slice(&raw[0x16..0x48]);
        Ok(Self {
            firing: [read_u64_le(raw, 0x04), read_u64_le(raw, 0x0c)],
            unk_14: u16::from_le_bytes([raw[0x14], raw[0x15]]),
            tail,
        })
    }
}

/// `FWLogMsg` (`0xd8` B, `msg_type = 3`): one firmware log line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FwLogMsg {
    pub seq_no: u32,
    pub timestamp: u64,
    pub msg: [u8; FW_LOG_TEXT_BYTES],
}

impl FwLogMsg {
    /// Log text up to the first NUL.
    pub fn text_bytes(&self) -> &[u8] {
        let end = self.msg.iter().position(|&b| b == 0).unwrap_or(self.msg.len());
        &self.msg[..end]
    }

    /// The log text, or `None` when it is not valid UTF-8 (use `Display` for a printable ASCII view).
    pub fn as_str(&self) -> Option<&str> {
        core::str::from_utf8(self.text_bytes()).ok()
    }

    pub fn encode(&self) -> [u8; FW_LOG_MSG_BYTES] {
        let mut out = typed_msg_bytes::<FW_LOG_MSG_BYTES>(FW_MSG_TYPE_FW_LOG);
        out[0x04..0x08].copy_from_slice(&self.seq_no.to_le_bytes());
        out[0x08..0x10].copy_from_slice(&self.timestamp.to_le_bytes());
        out[0x10..0xd8].copy_from_slice(&self.msg);
        out
    }

    pub fn decode(src: &[u8]) -> Result<Self, RingError> {
        let raw = typed_msg::<FW_LOG_MSG_BYTES>(src, FW_MSG_TYPE_FW_LOG)?;
        let mut msg = [0u8; FW_LOG_TEXT_BYTES];
        msg.copy_from_slice(&raw[0x10..0xd8]);
        Ok(Self { seq_no: read_u32_le(raw, 0x04), timestamp: read_u64_le(raw, 0x08), msg })
    }
}

/// One decoded message from the `Event` or `FWLog` channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FwChannelMsg {
    Fault(FaultMsg),
    Flag(FlagMsg),
    FwLog(FwLogMsg),
    Event(super::G16Event),
}

impl FwChannelMsg {
    /// Decodes one exact-size message, dispatching on its `msg_type` word.
    pub fn decode(src: &[u8]) -> Result<Self, RingError> {
        let Some(head) = array_prefix::<4>(src) else {
            return Err(RingError::InvalidMsgLength(src.len()));
        };
        match u32::from_le_bytes(*head) {
            FW_MSG_TYPE_FAULT => FaultMsg::decode(src).map(Self::Fault),
            FW_MSG_TYPE_FLAG => FlagMsg::decode(src).map(Self::Flag),
            FW_MSG_TYPE_FW_LOG => FwLogMsg::decode(src).map(Self::FwLog),
            4 | 6 | 7 | 13 => {
                let raw = src.try_into().map_err(|_| RingError::InvalidMsgLength(src.len()))?;
                super::G16Event::decode(raw).map(Self::Event)
            }
            other => Err(RingError::UnknownMsgType(other)),
        }
    }
}

impl fmt::Display for FaultMsg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("fault ")?;
        for b in &self.payload {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Display for FlagMsg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "flag firing={:#x} unk_14={:#x}", self.firing_bitmap(), self.unk_14)
    }
}

/// `fwlog #<seq> @<timestamp>: <text>`, with non-printable bytes shown as `\xNN`.
impl fmt::Display for FwLogMsg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "fwlog #{} @{:#x}: ", self.seq_no, self.timestamp)?;
        for &b in self.text_bytes() {
            if b == b' ' || b.is_ascii_graphic() {
                fmt::Write::write_char(f, char::from(b))?;
            } else {
                write!(f, "\\x{b:02x}")?;
            }
        }
        Ok(())
    }
}

impl fmt::Display for FwChannelMsg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fault(msg) => fmt::Display::fmt(msg, f),
            Self::Flag(msg) => fmt::Display::fmt(msg, f),
            Self::FwLog(msg) => fmt::Display::fmt(msg, f),
            Self::Event(event) => write!(f, "{event:?}"),
        }
    }
}

pub const RUN_CMD_QUEUE_MSG_BYTES: usize = 0x30;
pub const RUN_CMD_QUEUE_MSG_G14_BYTES: usize = 0x40;
const RUN_CMD_QUEUE_DATA_OFF: usize = 0x24;

/// `+0x24` payload of a [`RunCmdQueueMsg`]; its variant fixes the message size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunCmdQueueData {
    /// `0x30`-byte baseline message: `0x0c` bytes at `+0x24..+0x30`.
    Base([u8; 0x0c]),
    /// `0x40`-byte `G14+` message: `0x10` bytes at `+0x24..+0x34` plus `0x0c`-byte tail at `+0x34..+0x40`.
    G14Plus { data: [u8; 0x10], tail_pad: [u8; 0x0c] },
}

impl RunCmdQueueData {
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Base(data) => data,
            Self::G14Plus { data, .. } => data,
        }
    }

    pub const fn msg_bytes(&self) -> usize {
        match self {
            Self::Base(_) => RUN_CMD_QUEUE_MSG_BYTES,
            Self::G14Plus { .. } => RUN_CMD_QUEUE_MSG_G14_BYTES,
        }
    }
}

/// `RunCmdQueueMsg` (`0x30` B baseline, `0x40` B on `G14+`, §3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunCmdQueueMsg {
    pub queue_type: u32,
    pub cmdqueue_addr: u64,
    /// `+0x0c`: lazily resolved `cmdqueue` (`CommandQueueInfo`) word.
    pub cmdqueue_word: u32,
    pub head: u32,
    pub event_number: u32,
    pub new_queue: u32,
    pub timestamp: u64,
    pub data: RunCmdQueueData,
}

impl RunCmdQueueMsg {
    pub const fn is_g14_plus(&self) -> bool {
        matches!(self.data, RunCmdQueueData::G14Plus { .. })
    }

    pub const fn byte_size(&self) -> usize {
        self.data.msg_bytes()
    }

    /// Writes the message to `dst[..byte_size()]` and returns that size.
    pub fn encode(&self, dst: &mut [u8]) -> Result<usize, RingError> {
        let size = self.byte_size();
        let out = dst.get_mut(..size).ok_or(RingError::BufferTooSmall)?;
        out.fill(0);
        out[0x00..0x04].copy_from_slice(&self.queue_type.to_le_bytes());
        out[0x04..0x0c].copy_from_slice(&self.cmdqueue_addr.to_le_bytes());
        out[0x0c..0x10].copy_from_slice(&self.cmdqueue_word.to_le_bytes());
        out[0x10..0x14].copy_from_slice(&self.head.to_le_bytes());
        out[0x14..0x18].copy_from_slice(&self.event_number.to_le_bytes());
        out[0x18..0x1c].copy_from_slice(&self.new_queue.to_le_bytes());
        out[0x1c..0x24].copy_from_slice(&self.timestamp.to_le_bytes());
        match &self.data {
            RunCmdQueueData::Base(data) => {
                out[RUN_CMD_QUEUE_DATA_OFF..RUN_CMD_QUEUE_DATA_OFF + 0x0c].copy_from_slice(data);
            }
            RunCmdQueueData::G14Plus { data, tail_pad } => {
                out[RUN_CMD_QUEUE_DATA_OFF..RUN_CMD_QUEUE_DATA_OFF + 0x10].copy_from_slice(data);
                out[RUN_CMD_QUEUE_DATA_OFF + 0x10..RUN_CMD_QUEUE_MSG_G14_BYTES]
                    .copy_from_slice(tail_pad);
            }
        }
        Ok(size)
    }

    /// Decodes an exactly `0x30`- or `0x40`-byte message; other lengths are rejected.
    pub fn decode(src: &[u8]) -> Result<Self, RingError> {
        let data = match src.len() {
            RUN_CMD_QUEUE_MSG_BYTES => {
                let mut data = [0u8; 0x0c];
                data.copy_from_slice(&src[RUN_CMD_QUEUE_DATA_OFF..RUN_CMD_QUEUE_DATA_OFF + 0x0c]);
                RunCmdQueueData::Base(data)
            }
            RUN_CMD_QUEUE_MSG_G14_BYTES => {
                let mut data = [0u8; 0x10];
                let mut tail_pad = [0u8; 0x0c];
                data.copy_from_slice(&src[RUN_CMD_QUEUE_DATA_OFF..RUN_CMD_QUEUE_DATA_OFF + 0x10]);
                tail_pad.copy_from_slice(
                    &src[RUN_CMD_QUEUE_DATA_OFF + 0x10..RUN_CMD_QUEUE_MSG_G14_BYTES],
                );
                RunCmdQueueData::G14Plus { data, tail_pad }
            }
            other => return Err(RingError::InvalidMsgLength(other)),
        };
        Ok(Self {
            queue_type: read_u32_le(src, 0x00),
            cmdqueue_addr: read_u64_le(src, 0x04),
            cmdqueue_word: read_u32_le(src, 0x0c),
            head: read_u32_le(src, 0x10),
            event_number: read_u32_le(src, 0x14),
            new_queue: read_u32_le(src, 0x18),
            timestamp: read_u64_le(src, 0x1c),
            data,
        })
    }
}

/// Zeroed `N`-byte message carrying `msg_type` at `+0x00`.
fn typed_msg_bytes<const N: usize>(msg_type: u32) -> [u8; N] {
    let mut out = [0u8; N];
    out[0x00..0x04].copy_from_slice(&msg_type.to_le_bytes());
    out
}

/// Checks an exactly `N`-byte message and its `msg_type` word.
fn typed_msg<const N: usize>(src: &[u8], msg_type: u32) -> Result<&[u8; N], RingError> {
    let raw = <&[u8; N]>::try_from(src).map_err(|_| RingError::InvalidMsgLength(src.len()))?;
    let got = read_u32_le(raw, 0x00);
    if got != msg_type {
        return Err(RingError::MsgTypeMismatch { expected: msg_type, got });
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    #[test]
    fn channel_table_and_ring_state_layouts() {
        assert_eq!(FwChannelId::ALL.len(), FW_CHANNEL_COUNT);
        for (i, id) in FwChannelId::ALL.iter().enumerate() {
            assert_eq!(id.index(), i);
            assert_eq!(id.name(), CHANNEL_NAMES[i]);
        }
        assert_eq!(FwChannelId::ThreeD2.name(), "3D_2");
        assert_eq!(FwChannelId::DevCtrl.index(), 12);
        assert_eq!(FwChannelId::Unused.index(), 16);

        let info = ChannelInfo { state_addr: 0xffff_fc00_0020_0000, ringbuffer_addr: 0xffff_fc00_0021_0000 };
        let raw = info.encode();
        assert_eq!(raw[0x08..0x10], 0xffff_fc00_0021_0000u64.to_le_bytes());
        assert_eq!(ChannelInfo::decode(&raw), Ok(info));
        assert_eq!(ChannelInfo::decode(&raw[..15]), Err(RingError::BufferTooSmall));

        let state = ChannelStateFields { read_ptr: 7, write_ptr: 0x1234_5678 };
        let raw = state.encode();
        assert_eq!(raw.len(), 0x30);
        assert_eq!(raw[0x00..0x04], [7, 0, 0, 0]);
        assert_eq!(raw[0x20..0x24], [0x78, 0x56, 0x34, 0x12]);
        assert!(raw[0x04..0x20].iter().chain(&raw[0x24..]).all(|&b| b == 0));
        assert_eq!(ChannelStateFields::decode(&raw), Ok(state));
        assert_eq!(ChannelStateFields::WRITE_PTR_OFF, 0x20);

        let ctl = FwControlStateFields { read_ptr: 3, write_ptr: 9 };
        let raw = ctl.encode();
        assert_eq!(raw.len(), 0x20);
        assert_eq!(raw[0x10], 9);
        assert_eq!(FwControlStateFields::decode(&raw), Ok(ctl));
        assert_eq!(FwControlStateFields::decode(&raw[..0x13]), Err(RingError::BufferTooSmall));
    }

    #[test]
    fn event_and_log_messages_roundtrip_and_format() {
        let mut payload = [0u8; 0x44];
        payload[0] = 0xab;
        payload[0x43] = 0x01;
        let fault = FaultMsg { payload };
        let raw = fault.encode();
        assert_eq!(raw[0..4], [0, 0, 0, 0]);
        assert_eq!(FwChannelMsg::decode(&raw), Ok(FwChannelMsg::Fault(fault)));
        assert!(format!("{fault}").starts_with("fault ab00"));
        assert!(format!("{fault}").ends_with("01"));

        let flag = FlagMsg { firing: [1 << 3, 1 << 63], unk_14: 0xbeef, tail: [0x5a; 0x32] };
        let raw = flag.encode();
        assert_eq!(raw[0x14..0x16], [0xef, 0xbe]);
        assert_eq!(FwChannelMsg::decode(&raw), Ok(FwChannelMsg::Flag(flag)));
        assert_eq!(flag.firing_bitmap(), (1u128 << 127) | (1 << 3));
        assert!(flag.is_firing(3) && flag.is_firing(127));
        assert!(!flag.is_firing(4) && !flag.is_firing(64) && !flag.is_firing(128));
        assert_eq!(
            format!("{}", FwChannelMsg::Flag(flag)),
            "flag firing=0x80000000000000000000000000000008 unk_14=0xbeef"
        );

        let mut msg = [0u8; FW_LOG_TEXT_BYTES];
        msg[..9].copy_from_slice(b"boot ok\x01\n");
        let log = FwLogMsg { seq_no: 7, timestamp: 0x1234, msg };
        let raw = log.encode();
        assert_eq!(raw.len(), 0xd8);
        assert_eq!(raw[0x10..0x17], *b"boot ok");
        assert_eq!(FwChannelMsg::decode(&raw), Ok(FwChannelMsg::FwLog(log)));
        assert_eq!(log.text_bytes(), b"boot ok\x01\n");
        assert_eq!(log.as_str(), Some("boot ok\u{1}\n"));
        assert_eq!(format!("{log}"), "fwlog #7 @0x1234: boot ok\\x01\\x0a");
        let mut bad = log;
        bad.msg[0] = 0xff;
        assert_eq!(bad.as_str(), None);

        // Exact sizes and matching types only.
        assert_eq!(FwChannelMsg::decode(&raw[..0x38]), Err(RingError::InvalidMsgLength(0x38)));
        assert_eq!(FwChannelMsg::decode(&[1, 0]), Err(RingError::InvalidMsgLength(2)));
        assert_eq!(FaultMsg::decode(&flag.encode()), Err(RingError::MsgTypeMismatch { expected: 0, got: 1 }));
        let mut unknown = fault.encode();
        unknown[0] = 2;
        assert_eq!(FwChannelMsg::decode(&unknown), Err(RingError::UnknownMsgType(2)));
    }

    #[test]
    fn run_cmd_queue_baseline_and_g14_layouts() {
        let base = RunCmdQueueMsg {
            queue_type: 1,
            cmdqueue_addr: 0xffff_fc00_0040_0000,
            cmdqueue_word: 0x55,
            head: 3,
            event_number: 9,
            new_queue: 1,
            timestamp: 0x1122_3344_5566_7788,
            data: RunCmdQueueData::Base([0xa5; 0x0c]),
        };
        let mut buf = [0xffu8; RUN_CMD_QUEUE_MSG_G14_BYTES];
        assert_eq!(base.encode(&mut buf), Ok(0x30));
        assert_eq!(buf[0x1c..0x24], 0x1122_3344_5566_7788u64.to_le_bytes());
        assert_eq!(buf[0x2f], 0xa5);
        assert_eq!(buf[0x30], 0xff, "bytes past a 0x30 message are untouched");
        assert_eq!(RunCmdQueueMsg::decode(&buf[..0x30]), Ok(base));
        assert!(!base.is_g14_plus());

        let g14 = RunCmdQueueMsg {
            data: RunCmdQueueData::G14Plus { data: [0x3c; 0x10], tail_pad: [0x7e; 0x0c] },
            ..base
        };
        assert_eq!(g14.encode(&mut buf), Ok(0x40));
        assert_eq!(buf[0x33], 0x3c);
        assert!(buf[0x34..0x40].iter().all(|&b| b == 0x7e));
        assert_eq!(RunCmdQueueMsg::decode(&buf), Ok(g14));
        assert!(g14.is_g14_plus());

        assert_eq!(RunCmdQueueMsg::decode(&buf[..0x34]), Err(RingError::InvalidMsgLength(0x34)));
        assert_eq!(g14.encode(&mut [0u8; 0x30]), Err(RingError::BufferTooSmall));
    }
}
