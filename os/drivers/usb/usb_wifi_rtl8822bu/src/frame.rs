//! Transmit descriptors and received bulk transfers (`usb.rtl8822bu`, "Transmit descriptor",
//! "Receive descriptor"). Everything here is a function of bytes.
use crate::Error;

pub const TX_DESC_LEN: usize = 48;
pub const RX_DESC_LEN: usize = 24;
const FCS_LEN: usize = 4;

/// Rate codes of the lowest basic rates.
pub const RATE_CCK_1M: u8 = 0x00;
pub const RATE_OFDM_6M: u8 = 0x04;

const QSEL_BEACON: u32 = 16;
const QSEL_MANAGEMENT: u32 = 18;
const QSEL_H2C: u32 = 19;

/// The descriptor's words, all unlisted bits zero. `encode` adds the checksum.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TxDescriptor([u32; TX_DESC_LEN / 4]);

impl TxDescriptor {
    fn whole_frame(len: usize, qsel: u32) -> Self {
        let mut d = Self::default();
        d.0[0] = len as u32 & 0xffff | (TX_DESC_LEN as u32) << 16 | 1 << 26;
        d.0[1] = qsel << 8;
        d
    }

    pub fn reserved_page(len: usize) -> Self {
        Self::whole_frame(len, QSEL_BEACON)
    }

    /// The command queue takes nothing but a size and its selector.
    pub fn h2c_packet(len: usize) -> Self {
        let mut d = Self::default();
        d.0[0] = len as u32 & 0xffff;
        d.0[1] = QSEL_H2C << 8;
        d
    }

    /// Fixed lowest basic rate, without fallback. `SEC_TYPE` stays 0: a protected frame is
    /// software's own ciphertext and passes through as it is.
    fn basic_rate(mut self, five_ghz: bool, multicast: bool) -> Self {
        let (rate, rate_id) = if five_ghz { (RATE_OFDM_6M, 7) } else { (RATE_CCK_1M, 8) };
        self.0[0] |= u32::from(multicast) << 24;
        self.0[1] |= rate_id << 16;
        self.0[3] |= 1 << 8 | 1 << 10;
        self.0[4] |= u32::from(rate);
        self
    }

    fn hardware_sequence(mut self) -> Self {
        self.0[0] |= 1 << 31;
        self.0[8] |= 1 << 15;
        self
    }

    pub fn management(len: usize, five_ghz: bool, multicast: bool) -> Self {
        Self::whole_frame(len, QSEL_MANAGEMENT).basic_rate(five_ghz, multicast).hardware_sequence()
    }

    /// A data frame without data. It leaves on its data queue, numbered like management.
    pub fn null(len: usize, five_ghz: bool, multicast: bool, tid: u8) -> Self {
        Self::whole_frame(len, u32::from(tid & 7)).basic_rate(five_ghz, multicast).hardware_sequence()
    }

    /// Software numbers these: `sequence` is the one in the frame's header.
    pub fn data(len: usize, five_ghz: bool, multicast: bool, tid: u8, sequence: u16) -> Self {
        let mut d = Self::whole_frame(len, u32::from(tid & 7)).basic_rate(five_ghz, multicast);
        d.0[9] |= u32::from(sequence & 0x0fff) << 12;
        d
    }

    pub fn encode(mut self) -> [u8; TX_DESC_LEN] {
        // One frame per transfer: the aggregate count stays 0 and is covered by the checksum.
        self.0[7] &= !0xffff;
        let folded = self.0[..8].iter().fold(0, |sum, word| sum ^ word);
        self.0[7] |= (folded ^ folded >> 16) & 0xffff;
        let mut out = [0; TX_DESC_LEN];
        for (bytes, word) in out.chunks_exact_mut(4).zip(self.0) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        out
    }
}

/// What the transmit path reads of an MPDU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MpduHeader {
    pub management: bool,
    pub probe_request: bool,
    /// Null and QoS-Null.
    pub null: bool,
    pub multicast: bool,
    pub tid: u8,
    pub sequence: u16,
}

impl MpduHeader {
    pub fn parse(mpdu: &[u8]) -> Result<Self, Error> {
        if mpdu.len() < 24 || mpdu.len() > 0x3fff {
            return Err(Error::Frame);
        }
        let management = match mpdu[0] & 0x0f {
            0x00 => true,
            0x08 => false,
            _ => return Err(Error::Frame),
        };
        let qos = !management && mpdu[0] & 0x80 != 0;
        let at = if mpdu[1] & 3 == 3 { 30 } else { 24 };
        let tid = if qos { *mpdu.get(at).ok_or(Error::Frame)? & 7 } else { 0 };
        Ok(Self {
            management,
            probe_request: mpdu[0] == 0x40,
            null: matches!(mpdu[0], 0x48 | 0xc8),
            multicast: mpdu[4] & 1 != 0,
            tid,
            sequence: u16::from_le_bytes([mpdu[22], mpdu[23]]) >> 4,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RxItem<'a> {
    /// A whole MPDU without its FCS. A protected one keeps its CCMP header, ciphertext and MIC.
    Frame { mpdu: &'a [u8], rssi_dbm: Option<i8>, rate: u8 },
    /// A firmware event, its ID unchecked.
    Event { id: u8, sequence: u8, payload: &'a [u8] },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RxCounters {
    pub frames: u64,
    pub events: u64,
    pub crc_errors: u64,
    pub icv_errors: u64,
    /// Transfers cut at a length that cannot be right.
    pub malformed: u64,
}

/// The stronger valid path of a PHY status page, in dBm.
fn signal(status: &[u8]) -> Option<i8> {
    let powers = match status.first()? & 0x0f {
        0 => status.get(1..2)?,
        1 => status.get(1..3)?,
        _ => return None,
    };
    let strongest = powers.iter().copied().filter(|&raw| raw != 0).max()?;
    Some((i16::from(strongest) - 110).clamp(-128, 0) as i8)
}

/// Splits one completed bulk IN transfer. `fcs`: `RCR` keeps the FCS on each frame.
pub fn parse_transfer(mut bytes: &[u8], fcs: bool, counters: &mut RxCounters, mut emit: impl FnMut(RxItem<'_>)) {
    while !bytes.is_empty() {
        let Some(descriptor) = bytes.get(..RX_DESC_LEN) else {
            counters.malformed += 1;
            return;
        };
        let word = |i: usize| u32::from_le_bytes(descriptor[i * 4..i * 4 + 4].try_into().unwrap());
        let w0 = word(0);
        let len = w0 as usize & 0x3fff;
        let info_len = (w0 >> 16) as usize % 16 * 8;
        let start = RX_DESC_LEN + info_len + ((w0 >> 24) as usize & 3);
        let end = start + len;
        // Past a wrong length the next boundary is unknown.
        let Some(payload) = bytes.get(start..end).filter(|_| len != 0) else {
            counters.malformed += 1;
            return;
        };
        if word(2) & 1 << 28 != 0 {
            if let [id, sequence, payload @ ..] = payload {
                counters.events += 1;
                emit(RxItem::Event { id: *id, sequence: *sequence, payload });
            }
        } else if w0 & 1 << 14 != 0 {
            counters.crc_errors += 1;
        } else if w0 & 1 << 15 != 0 {
            counters.icv_errors += 1;
        } else if let Some(mpdu) = payload.get(..len.saturating_sub(if fcs { FCS_LEN } else { 0 })).filter(|m| !m.is_empty()) {
            let status = &bytes[RX_DESC_LEN..RX_DESC_LEN + info_len];
            let rssi_dbm = if w0 & 1 << 26 != 0 { signal(status) } else { None };
            counters.frames += 1;
            emit(RxItem::Frame { mpdu, rssi_dbm, rate: word(3) as u8 & 0x7f });
        }
        // The last packet may come without its padding.
        bytes = bytes.get(end.next_multiple_of(8)..).unwrap_or(&[]);
    }
}
