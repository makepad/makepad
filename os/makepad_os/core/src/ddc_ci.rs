//! VESA DDC/CI 1.1 over any I2C-like bus: VCP feature get/set framing (brightness, contrast,
//! input, volume, power) and the E-DDC EDID reader. The bus is a [`DdcBus`]: the NVIDIA
//! driver's I2C-over-DP-AUX, the RK3399 DW-HDMI DDC master, a mock in the tests.
//!
//! Wire format (DDC/CI 1.1): the host writes `[0x51, 0x80 | len, payload.., chk]` to `0x37`
//! (`0x6E` on the wire) with `chk = 0x6E ^ 0x51 ^ (0x80 | len) ^ xor(payload)`; the display
//! answers `[0x6E, 0x80 | len, payload.., chk]` with `chk = 0x50 ^ 0x6E ^ (0x80 | len) ^
//! xor(payload)`. A display that is not ready answers the null message `[0x6E, 0x80, 0xBE]`.
//! The host waits 40 ms after a Get VCP request and 50 ms after a Set VCP before the next
//! transaction, and retries a NACK, a bad checksum or a null reply up to [`DDCCI_RETRIES`]
//! times.
#![forbid(unsafe_code)]

use crate::edid::MAX_EDID_BLOCKS;

pub const DDC_EDID_ADDR: u8 = 0x50;
pub const DDC_SEGMENT_ADDR: u8 = 0x30;
pub const DDCCI_ADDR: u8 = 0x37;
pub const DDCCI_HOST_SRC: u8 = 0x51;
/// The display's source address in a reply (`DDCCI_ADDR << 1`).
pub const DDCCI_DISPLAY_SRC: u8 = 0x6E;

pub const VCP_BRIGHTNESS: u8 = 0x10;
pub const VCP_CONTRAST: u8 = 0x12;
pub const VCP_INPUT_SOURCE: u8 = 0x60;
pub const VCP_AUDIO_VOLUME: u8 = 0x62;
pub const VCP_POWER_MODE: u8 = 0xD6;

pub const DDCCI_GET_VCP_DELAY_MS: u32 = 40;
pub const DDCCI_SET_VCP_DELAY_MS: u32 = 50;
/// Retries after the first attempt.
pub const DDCCI_RETRIES: u32 = 3;

const OP_GET_VCP: u8 = 0x01;
const OP_GET_VCP_REPLY: u8 = 0x02;
const OP_SET_VCP: u8 = 0x03;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DdcError {
    Nack,
    Timeout,
    BadChecksum,
    UnsupportedVcp,
    MalformedReply,
    BusIo,
}

/// A 7-bit-addressed I2C bus to one display.
///
/// E-DDC: a one-byte `i2c_write` to [`DDC_SEGMENT_ADDR`] selects the EDID segment the next
/// `i2c_write_read` at [`DDC_EDID_ADDR`] reads from. A bus that sends the segment pointer on
/// the wire must keep it and the read in one transaction (repeated start); a controller with
/// a hardware segment register latches it for that read.
pub trait DdcBus {
    fn i2c_write(&mut self, addr_7bit: u8, data: &[u8]) -> Result<(), DdcError>;
    fn i2c_read(&mut self, addr_7bit: u8, out: &mut [u8]) -> Result<(), DdcError>;
    fn i2c_write_read(&mut self, addr_7bit: u8, write: &[u8], read: &mut [u8]) -> Result<(), DdcError>;
    fn delay_ms(&mut self, ms: u32);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VcpValue {
    pub code: u8,
    pub current: u16,
    pub maximum: u16,
}

const fn xor(bytes: &[u8]) -> u8 {
    let mut x = 0;
    let mut i = 0;
    while i < bytes.len() {
        x ^= bytes[i];
        i += 1;
    }
    x
}

pub fn ddcci_encode_get_vcp(vcp_code: u8) -> [u8; 5] {
    let mut p = [DDCCI_HOST_SRC, 0x82, OP_GET_VCP, vcp_code, 0];
    p[4] = DDCCI_DISPLAY_SRC ^ xor(&p[..4]);
    p
}

pub fn ddcci_encode_set_vcp(vcp_code: u8, value: u16) -> [u8; 7] {
    let [hi, lo] = value.to_be_bytes();
    let mut p = [DDCCI_HOST_SRC, 0x84, OP_SET_VCP, vcp_code, hi, lo, 0];
    p[6] = DDCCI_DISPLAY_SRC ^ xor(&p[..6]);
    p
}

/// The DDC/CI null message: the display has nothing to say yet.
pub fn ddcci_is_null_reply(raw: &[u8]) -> bool {
    raw.len() >= 3 && raw[0] == DDCCI_DISPLAY_SRC && raw[1] == 0x80 && raw[2] == 0x50 ^ DDCCI_DISPLAY_SRC ^ 0x80
}

/// A Get VCP Feature reply: `[0x6E, 0x88, 0x02, result, code, type, max_hi, max_lo, cur_hi,
/// cur_lo, chk]`.
pub fn ddcci_decode_vcp_reply(raw: &[u8; 11]) -> Result<VcpValue, DdcError> {
    if raw[0] != DDCCI_DISPLAY_SRC || raw[1] != 0x88 {
        return Err(DdcError::MalformedReply);
    }
    if 0x50 ^ xor(&raw[..10]) != raw[10] {
        return Err(DdcError::BadChecksum);
    }
    if raw[2] != OP_GET_VCP_REPLY {
        return Err(DdcError::MalformedReply);
    }
    match raw[3] {
        0 => {}
        1 => return Err(DdcError::UnsupportedVcp),
        _ => return Err(DdcError::MalformedReply),
    }
    Ok(VcpValue { code: raw[4], maximum: u16::from_be_bytes([raw[6], raw[7]]), current: u16::from_be_bytes([raw[8], raw[9]]) })
}

/// One retry decision: transient faults go round again, the rest end the transaction.
fn retryable(e: DdcError) -> bool {
    matches!(e, DdcError::Nack | DdcError::BadChecksum | DdcError::Timeout)
}

pub fn ddcci_get_vcp(bus: &mut impl DdcBus, vcp_code: u8) -> Result<VcpValue, DdcError> {
    let req = ddcci_encode_get_vcp(vcp_code);
    let mut last = DdcError::Timeout;
    for _ in 0..=DDCCI_RETRIES {
        let attempt = (|| {
            bus.i2c_write(DDCCI_ADDR, &req)?;
            bus.delay_ms(DDCCI_GET_VCP_DELAY_MS);
            let mut raw = [0u8; 11];
            bus.i2c_read(DDCCI_ADDR, &mut raw)?;
            if ddcci_is_null_reply(&raw) {
                return Err(DdcError::Timeout);
            }
            let v = ddcci_decode_vcp_reply(&raw)?;
            if v.code != vcp_code {
                return Err(DdcError::MalformedReply);
            }
            Ok(v)
        })();
        match attempt {
            Ok(v) => return Ok(v),
            Err(e) if retryable(e) => last = e,
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

pub fn ddcci_set_vcp(bus: &mut impl DdcBus, vcp_code: u8, value: u16) -> Result<(), DdcError> {
    let req = ddcci_encode_set_vcp(vcp_code, value);
    let mut last = DdcError::Timeout;
    for _ in 0..=DDCCI_RETRIES {
        let r = bus.i2c_write(DDCCI_ADDR, &req);
        bus.delay_ms(DDCCI_SET_VCP_DELAY_MS);
        match r {
            Ok(()) => return Ok(()),
            Err(e) if retryable(e) => last = e,
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

/// Sets brightness to `pct` (0..=100) of the display's own maximum; returns what was set.
pub fn ddcci_set_brightness_pct(bus: &mut impl DdcBus, pct: u8) -> Result<VcpValue, DdcError> {
    let now = ddcci_get_vcp(bus, VCP_BRIGHTNESS)?;
    let value = (u32::from(now.maximum) * u32::from(pct.min(100)) / 100) as u16;
    ddcci_set_vcp(bus, VCP_BRIGHTNESS, value)?;
    Ok(VcpValue { code: VCP_BRIGHTNESS, current: value, maximum: now.maximum })
}

/// Reads the base block and the extensions it announces (at most `MAX_EDID_BLOCKS` in all)
/// over E-DDC; returns how many blocks `out` holds. The blocks are not validated: that is
/// `edid::parse_edid_blocks`'s job.
pub fn read_edid_over_ddc(bus: &mut impl DdcBus, out: &mut [[u8; 128]; MAX_EDID_BLOCKS]) -> Result<usize, DdcError> {
    bus.i2c_write_read(DDC_EDID_ADDR, &[0], &mut out[0])?;
    let n = (1 + usize::from(out[0][126])).min(MAX_EDID_BLOCKS);
    for (b, block) in out.iter_mut().enumerate().take(n).skip(1) {
        let segment = (b / 2) as u8;
        if segment != 0 {
            bus.i2c_write(DDC_SEGMENT_ADDR, &[segment])?;
        }
        bus.i2c_write_read(DDC_EDID_ADDR, &[((b % 2) * 128) as u8], block)?;
    }
    Ok(n)
}

/// A display on a DDC bus for the host tests: an EDID ROM with E-DDC segments and a DDC/CI
/// VCP table, with scripted NACKs and null replies.
#[cfg(test)]
pub mod mock {
    use super::*;

    pub struct MockDdcSink {
        pub edid: [[u8; 128]; MAX_EDID_BLOCKS],
        /// (code, current, maximum).
        pub vcp: [(u8, u16, u16); 4],
        /// The next N transactions to 0x37 are NACKed.
        pub nacks: u32,
        /// The next N DDC/CI reads answer the null message.
        pub nulls: u32,
        pub slept_ms: u32,
        pub writes: u32,
        segment: u8,
        reply: [u8; 11],
    }

    impl MockDdcSink {
        pub fn new(edid: &[[u8; 128]]) -> Self {
            let mut e = [[0u8; 128]; MAX_EDID_BLOCKS];
            e[..edid.len()].copy_from_slice(edid);
            Self { edid: e, vcp: [(VCP_BRIGHTNESS, 30, 100), (VCP_CONTRAST, 50, 100), (VCP_POWER_MODE, 1, 5), (0, 0, 0)], nacks: 0, nulls: 0, slept_ms: 0, writes: 0, segment: 0, reply: [0; 11] }
        }

        pub fn vcp(&self, code: u8) -> Option<(u16, u16)> {
            self.vcp.iter().find(|v| v.0 == code && code != 0).map(|v| (v.1, v.2))
        }

        fn ddcci(&mut self, data: &[u8]) -> Result<(), DdcError> {
            if self.nacks > 0 {
                self.nacks -= 1;
                return Err(DdcError::Nack);
            }
            if data.len() < 3 || data[0] != DDCCI_HOST_SRC || usize::from(data[1] & 0x7f) + 3 != data.len() || DDCCI_DISPLAY_SRC ^ xor(&data[..data.len() - 1]) != data[data.len() - 1] {
                return Err(DdcError::Nack);
            }
            self.writes += 1;
            match (data[2], data.len()) {
                (OP_GET_VCP, 5) => {
                    let (result, cur, max) = match self.vcp(data[3]) {
                        Some((c, m)) => (0, c, m),
                        None => (1, 0, 0),
                    };
                    let [mh, ml] = max.to_be_bytes();
                    let [ch, cl] = cur.to_be_bytes();
                    let mut r = [DDCCI_DISPLAY_SRC, 0x88, OP_GET_VCP_REPLY, result, data[3], 0, mh, ml, ch, cl, 0];
                    r[10] = 0x50 ^ xor(&r[..10]);
                    self.reply = r;
                }
                (OP_SET_VCP, 7) => {
                    let value = u16::from_be_bytes([data[4], data[5]]);
                    if let Some(v) = self.vcp.iter_mut().find(|v| v.0 == data[3] && data[3] != 0) {
                        v.1 = value.min(v.2);
                    }
                }
                _ => return Err(DdcError::Nack),
            }
            Ok(())
        }
    }

    impl DdcBus for MockDdcSink {
        fn i2c_write(&mut self, addr: u8, data: &[u8]) -> Result<(), DdcError> {
            match addr {
                DDC_SEGMENT_ADDR if data.len() == 1 => {
                    self.segment = data[0];
                    Ok(())
                }
                DDCCI_ADDR => self.ddcci(data),
                _ => Err(DdcError::Nack),
            }
        }
        fn i2c_read(&mut self, addr: u8, out: &mut [u8]) -> Result<(), DdcError> {
            if addr != DDCCI_ADDR {
                return Err(DdcError::Nack);
            }
            if self.nulls > 0 {
                self.nulls -= 1;
                out.fill(0);
                out[..3].copy_from_slice(&[DDCCI_DISPLAY_SRC, 0x80, 0xBE]);
                return Ok(());
            }
            let n = out.len().min(11);
            out[..n].copy_from_slice(&self.reply[..n]);
            Ok(())
        }
        fn i2c_write_read(&mut self, addr: u8, write: &[u8], read: &mut [u8]) -> Result<(), DdcError> {
            if addr != DDC_EDID_ADDR || write.len() != 1 {
                return Err(DdcError::Nack);
            }
            let seg = core::mem::take(&mut self.segment);
            let start = usize::from(seg) * 256 + usize::from(write[0]);
            for (i, b) in read.iter_mut().enumerate() {
                let at = start + i;
                *b = *self.edid.get(at / 128).and_then(|blk| blk.get(at % 128)).ok_or(DdcError::Nack)?;
            }
            Ok(())
        }
        fn delay_ms(&mut self, ms: u32) {
            self.slept_ms += ms;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mock::MockDdcSink;
    use super::*;
    use crate::edid::{parse_edid_blocks, test_vectors};

    #[test]
    fn ddcci_vcp_brightness_contrast_wire_vectors_and_retry() {
        assert_eq!(ddcci_encode_get_vcp(0x10), [0x51, 0x82, 0x01, 0x10, 0xAC]);
        assert_eq!(ddcci_encode_set_vcp(0x10, 75), [0x51, 0x84, 0x03, 0x10, 0x00, 0x4B, 0xE3]);
        let reply = [0x6E, 0x88, 0x02, 0x00, 0x10, 0x00, 0x00, 0x64, 0x00, 0x4B, 0x8B];
        assert_eq!(ddcci_decode_vcp_reply(&reply), Ok(VcpValue { code: 0x10, current: 75, maximum: 100 }));
        let mut bad = reply;
        bad[9] = 0x4C;
        assert_eq!(ddcci_decode_vcp_reply(&bad), Err(DdcError::BadChecksum));
        let mut unsupported = [0x6E, 0x88, 0x02, 0x01, 0x99, 0, 0, 0, 0, 0, 0];
        unsupported[10] = 0x50 ^ xor(&unsupported[..10]);
        assert_eq!(ddcci_decode_vcp_reply(&unsupported), Err(DdcError::UnsupportedVcp));
        assert!(ddcci_is_null_reply(&[0x6E, 0x80, 0xBE]));

        let mut sink = MockDdcSink::new(&[test_vectors::edid_1080p60()]);
        // Brightness to 75 % of 100, contrast read back.
        assert_eq!(ddcci_set_brightness_pct(&mut sink, 75), Ok(VcpValue { code: VCP_BRIGHTNESS, current: 75, maximum: 100 }));
        assert_eq!(ddcci_get_vcp(&mut sink, VCP_BRIGHTNESS), Ok(VcpValue { code: VCP_BRIGHTNESS, current: 75, maximum: 100 }));
        assert_eq!(sink.slept_ms, 2 * DDCCI_GET_VCP_DELAY_MS + DDCCI_SET_VCP_DELAY_MS, "inter-packet delays");
        assert_eq!(ddcci_get_vcp(&mut sink, VCP_CONTRAST).map(|v| v.current), Ok(50));
        assert_eq!(ddcci_get_vcp(&mut sink, VCP_INPUT_SOURCE), Err(DdcError::UnsupportedVcp), "not retried");

        // One NACK and one null reply: recovered on the third attempt.
        (sink.nacks, sink.nulls, sink.writes) = (1, 1, 0);
        assert_eq!(ddcci_get_vcp(&mut sink, VCP_BRIGHTNESS).map(|v| v.current), Ok(75));
        assert_eq!(sink.writes, 2, "NACKed request, null reply, good reply");
        // A set survives one NACK; more than the retry budget fails with the last error.
        sink.nacks = 1;
        assert_eq!(ddcci_set_vcp(&mut sink, VCP_CONTRAST, 70), Ok(()));
        assert_eq!(sink.vcp(VCP_CONTRAST), Some((70, 100)));
        sink.nacks = DDCCI_RETRIES + 1;
        assert_eq!(ddcci_set_vcp(&mut sink, VCP_CONTRAST, 10), Err(DdcError::Nack));
        sink.nulls = DDCCI_RETRIES + 1;
        assert_eq!(ddcci_get_vcp(&mut sink, VCP_BRIGHTNESS), Err(DdcError::Timeout));
        assert_eq!(sink.vcp(VCP_CONTRAST), Some((70, 100)));
    }

    #[test]
    fn eddc_reads_base_and_segmented_extensions() {
        let mut blocks = [[0u8; 128]; 3];
        blocks[0] = test_vectors::edid_1080p60();
        blocks[0][126] = 2;
        test_vectors::seal(&mut blocks[0]);
        for (i, b) in blocks.iter_mut().enumerate().skip(1) {
            b[0] = 0x10; // an extension tag the parser skips
            b[1] = i as u8;
            test_vectors::seal(b);
        }
        let mut sink = MockDdcSink::new(&blocks);
        let mut out = [[0u8; 128]; MAX_EDID_BLOCKS];
        assert_eq!(read_edid_over_ddc(&mut sink, &mut out), Ok(3));
        assert_eq!(&out[..3], &blocks[..], "block 2 came from segment 1");
        assert_eq!(parse_edid_blocks(&out[..3]).map(|e| e.preferred_mode.hactive), Ok(1920));
    }
}
