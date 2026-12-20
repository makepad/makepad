//! The display's sinks through GSP-RM's `NV04_DISPLAY_COMMON` controls (Slice 2B-NV): which
//! displays have a monitor, the hot-plug latches, each monitor's EDID, and I2C over the DP AUX
//! channel, which carries DDC/CI (brightness, contrast) and E-DDC to the monitor.
//!
//! The four controls' numbers and parameter layouts are this driver's working layout ([W]),
//! agreed with the display mock through `GspAbiProfile`; Layer B confirms command ID + param
//! layout against `ctrl0073{system,specific,dp}.h`. No profile sends them before
//! `GspAbiProfile::display_aux_confirmed` (the mock, or `disp_aux_locked`). The layouts, in
//! little-endian words:
//! - `GET_CONNECT_STATE` (12 B): `[subdev, flags, display_mask]`. The request names the
//!   displays to look at, the reply those of them with a sink.
//! - `GET_HOTPLUG_UNPLUG_STATE` (12 B): `[subdev, plugged_mask, unplugged_mask]`: the
//!   displays plugged and unplugged since the last read, which clears them.
//! - `GET_EDID_V2` (2064 B): `[subdev, display_id, buffer_size, flags, edid_buf[2048]]`; the
//!   reply's `buffer_size` is the EDID's length.
//! - `DP_AUXCH_CTRL` (44 B): `[subdev, display_id, cmd, addr, data[16], size, reply_type,
//!   retry_time_ms]`. `cmd` is the DP 1.4 request code (I2C-over-AUX: bit 2 MOT, bits 1:0
//!   write 0 / read 1), `addr` the 7-bit I2C address, `size` the bytes in `data` (at most 16)
//!   and `reply_type` the DP reply (`AUX_REPLY_*`).
//!
//! One I2C transaction over AUX is a run of requests of at most 16 bytes each; every request
//! but the last holds the transaction open with MOT (Middle-Of-Transaction), and a write
//! followed by a read keeps MOT across the turn, so the sink sees a repeated start. A sink that
//! is busy answers DEFER: the request goes again after 1 ms, at most `AUX_DEFER_RETRIES`
//! times. DDC/CI's own pacing and retries are `makepad_os_core::ddc_ci`'s.
#![forbid(unsafe_code)]

use crate::disp::H_DISP_COMMON;
use crate::gsp_rpc::{le32, GspRpcChannel};
use crate::transport::NvTransport;
use crate::{NvDevice, NvError, H_CLIENT};
use makepad_os_core::ddc_ci::{self, DdcBus, DdcError, VcpValue, DDC_SEGMENT_ADDR, VCP_BRIGHTNESS};
use makepad_os_core::edid::{parse_edid_blocks, parse_edid_slice, ParsedEdid, MAX_EDID_BLOCKS};

pub const CONNECT_STATE_LEN: usize = 12;
pub const HOTPLUG_STATE_LEN: usize = 12;
pub const EDID_V2_BUF: usize = 2048;
pub const EDID_V2_LEN: usize = 16 + EDID_V2_BUF;
pub const AUX_PARAMS_LEN: usize = 44;
/// The most bytes one AUX request carries.
pub const AUX_MAX_BYTES: usize = 16;

/// DP 1.4 I2C-over-AUX request codes.
pub const AUX_I2C_WRITE: u32 = 0x0;
pub const AUX_I2C_READ: u32 = 0x1;
pub const AUX_I2C_MOT: u32 = 0x4;
/// DP AUX reply codes: the native reply in bits 5:4, the I2C reply in bits 7:6.
pub const AUX_REPLY_ACK: u32 = 0x00;
pub const AUX_REPLY_NACK: u32 = 0x10;
pub const AUX_REPLY_DEFER: u32 = 0x20;
pub const AUX_REPLY_I2C_NACK: u32 = 0x40;
pub const AUX_REPLY_I2C_DEFER: u32 = 0x80;
/// Retries of a deferred request after the first try, and the wait before each.
pub const AUX_DEFER_RETRIES: u32 = 7;
pub const AUX_DEFER_BACKOFF_MS: u32 = 1;

/// A control's parameters: `words` from the start, zero to `len`.
fn params(words: &[u32], len: usize) -> Vec<u8> {
    let mut p = vec![0u8; len];
    for (at, w) in p.chunks_exact_mut(4).zip(words) {
        at.copy_from_slice(&w.to_le_bytes());
    }
    p
}

fn control<T: NvTransport>(rpc: &mut GspRpcChannel<'_, T>, ctrl: u32, p: &[u8]) -> Result<Vec<u8>, NvError> {
    let r = rpc.rm_control(H_CLIENT, H_DISP_COMMON, ctrl, p)?;
    if r.len() < p.len() {
        return Err(NvError::FirmwareBad("a short display control reply"));
    }
    Ok(r)
}

/// Which of the displays in `mask` have a sink now.
pub(crate) fn connect_state<T: NvTransport>(rpc: &mut GspRpcChannel<'_, T>, mask: u32) -> Result<u32, NvError> {
    let ctrl = rpc.abi().disp_ctrl_connect_state;
    Ok(le32(&control(rpc, ctrl, &params(&[0, 0, mask], CONNECT_STATE_LEN))?, 8))
}

/// The displays plugged and unplugged since the last call.
pub(crate) fn hotplug_state<T: NvTransport>(rpc: &mut GspRpcChannel<'_, T>) -> Result<(u32, u32), NvError> {
    let ctrl = rpc.abi().disp_ctrl_hotplug_state;
    let r = control(rpc, ctrl, &params(&[0, 0, 0], HOTPLUG_STATE_LEN))?;
    Ok((le32(&r, 4), le32(&r, 8)))
}

/// The EDID RM read from `display_id`'s sink, as it is (base block and extensions).
pub(crate) fn edid_v2<T: NvTransport>(rpc: &mut GspRpcChannel<'_, T>, display_id: u32) -> Result<Vec<u8>, NvError> {
    let ctrl = rpc.abi().disp_ctrl_get_edid_v2;
    let r = control(rpc, ctrl, &params(&[0, display_id, EDID_V2_BUF as u32, 0], EDID_V2_LEN))?;
    let n = le32(&r, 8) as usize;
    if n > EDID_V2_BUF {
        return Err(NvError::FirmwareBad("an EDID longer than its buffer"));
    }
    Ok(r[16..16 + n].to_vec())
}

/// I2C to one display's sink over its DP AUX channel (`DP_AUXCH_CTRL`). The caller holds
/// `H_DISP_COMMON` and has checked `GspAbiProfile::display_aux_confirmed`.
pub struct NvAuxDdcBus<'a, 'b, T: NvTransport> {
    tx: &'a T,
    rpc: &'b mut GspRpcChannel<'a, T>,
    display_id: u32,
}

impl<'a, 'b, T: NvTransport> NvAuxDdcBus<'a, 'b, T> {
    pub(crate) fn new(tx: &'a T, rpc: &'b mut GspRpcChannel<'a, T>, display_id: u32) -> Self {
        NvAuxDdcBus { tx, rpc, display_id }
    }

    /// One request of `chunk.len() <= 16` bytes: written from `chunk`, or read into it. A
    /// DEFER goes again after the backoff; out of retries it is a `Timeout`.
    fn request(&mut self, cmd: u32, addr: u8, chunk: &mut [u8]) -> Result<(), DdcError> {
        debug_assert!(chunk.len() <= AUX_MAX_BYTES);
        let read = cmd & 3 == AUX_I2C_READ;
        let mut p = params(&[0, self.display_id, cmd, u32::from(addr)], AUX_PARAMS_LEN);
        if !read {
            p[16..16 + chunk.len()].copy_from_slice(chunk);
        }
        p[32..36].copy_from_slice(&(chunk.len() as u32).to_le_bytes());
        let ctrl = self.rpc.abi().disp_ctrl_dp_auxch;
        for attempt in 0..=AUX_DEFER_RETRIES {
            let r = control(self.rpc, ctrl, &p).map_err(|_| DdcError::BusIo)?;
            match le32(&r, 36) {
                AUX_REPLY_ACK if read && le32(&r, 32) as usize != chunk.len() => return Err(DdcError::MalformedReply),
                AUX_REPLY_ACK => {
                    if read {
                        chunk.copy_from_slice(&r[16..16 + chunk.len()]);
                    }
                    return Ok(());
                }
                AUX_REPLY_DEFER | AUX_REPLY_I2C_DEFER => {
                    if attempt < AUX_DEFER_RETRIES {
                        self.delay_ms(AUX_DEFER_BACKOFF_MS);
                    }
                }
                _ => return Err(DdcError::Nack),
            }
        }
        Err(DdcError::Timeout)
    }

    /// `buf` as one transfer of `op` in requests of at most 16 bytes: MOT on all but the last,
    /// and on the last too when `hold` (the transaction goes on). A failure ends the
    /// transaction with an address-only request without MOT (a stop).
    fn transfer(&mut self, op: u32, addr: u8, buf: &mut [u8], hold: bool) -> Result<(), DdcError> {
        let n = buf.len().div_ceil(AUX_MAX_BYTES).max(1);
        let mut chunks = buf.chunks_mut(AUX_MAX_BYTES);
        for i in 0..n {
            let chunk = chunks.next().unwrap_or_default();
            let mot = if i + 1 < n || hold { AUX_I2C_MOT } else { 0 };
            if let Err(e) = self.request(op | mot, addr, chunk) {
                let _ = self.request(op, addr, &mut []);
                return Err(e);
            }
        }
        Ok(())
    }
}

impl<T: NvTransport> DdcBus for NvAuxDdcBus<'_, '_, T> {
    /// An E-DDC segment pointer stays in the transaction with the read that follows it.
    fn i2c_write(&mut self, addr_7bit: u8, data: &[u8]) -> Result<(), DdcError> {
        self.transfer(AUX_I2C_WRITE, addr_7bit, &mut data.to_vec(), addr_7bit == DDC_SEGMENT_ADDR)
    }

    fn i2c_read(&mut self, addr_7bit: u8, out: &mut [u8]) -> Result<(), DdcError> {
        self.transfer(AUX_I2C_READ, addr_7bit, out, false)
    }

    /// MOT is held from the write's first request to the read's last: a repeated start.
    fn i2c_write_read(&mut self, addr_7bit: u8, write: &[u8], read: &mut [u8]) -> Result<(), DdcError> {
        self.transfer(AUX_I2C_WRITE, addr_7bit, &mut write.to_vec(), true)?;
        self.transfer(AUX_I2C_READ, addr_7bit, read, false)
    }

    fn delay_ms(&mut self, ms: u32) {
        self.tx.delay_us(u64::from(ms) * 1000);
    }
}

/// `v.current` in percent of `v.maximum`, rounded.
fn vcp_pct(v: VcpValue) -> u8 {
    if v.maximum == 0 {
        return 0;
    }
    ((u32::from(v.current) * 100 + u32::from(v.maximum) / 2) / u32::from(v.maximum)).min(100) as u8
}

impl<T: NvTransport> NvDevice<'_, T> {
    /// What every display query starts with: refused before any RPC on a profile whose
    /// `0x0073` controls are not confirmed; else the shared display roots.
    pub(crate) fn display_queries(&mut self) -> Result<(), NvError> {
        if !self.abi.display_aux_confirmed() {
            return Err(NvError::InvalidArg("unconfirmed firmware display AUX layout"));
        }
        self.acquire_disp_roots().map(|_| ())
    }

    /// The EDID of `display_id`'s sink, parsed: the one RM holds (`GET_EDID_V2`), or when RM
    /// has none, read from the sink over E-DDC on its AUX channel.
    pub fn read_display_edid(&mut self, display_id: u32) -> Result<ParsedEdid, NvError> {
        self.display_queries()?;
        let tx = self.tx;
        let m = self.mock_mut()?;
        match edid_v2(&mut m.rpc, display_id) {
            Ok(raw) => parse_edid_slice(&raw).map_err(NvError::Edid),
            Err(NvError::GspRpc { .. }) => {
                let mut blocks = [[0u8; 128]; MAX_EDID_BLOCKS];
                let n = ddc_ci::read_edid_over_ddc(&mut NvAuxDdcBus::new(tx, &mut m.rpc, display_id), &mut blocks).map_err(NvError::Ddc)?;
                parse_edid_blocks(&blocks[..n]).map_err(NvError::Edid)
            }
            Err(e) => Err(e),
        }
    }

    /// The monitor's brightness in percent of its own maximum (DDC/CI VCP 0x10 over AUX).
    pub fn get_display_brightness(&mut self, display_id: u32) -> Result<u8, NvError> {
        self.display_queries()?;
        let tx = self.tx;
        let v = ddc_ci::ddcci_get_vcp(&mut NvAuxDdcBus::new(tx, &mut self.mock_mut()?.rpc, display_id), VCP_BRIGHTNESS).map_err(NvError::Ddc)?;
        Ok(self.note_brightness(display_id, v))
    }

    /// Sets the monitor's brightness to `pct` (0..=100) of its maximum; what it was set to.
    /// About 100 ms: DDC/CI's pauses after the get and the set.
    pub fn set_display_brightness(&mut self, display_id: u32, pct: u8) -> Result<u8, NvError> {
        self.display_queries()?;
        let tx = self.tx;
        let v = ddc_ci::ddcci_set_brightness_pct(&mut NvAuxDdcBus::new(tx, &mut self.mock_mut()?.rpc, display_id), pct).map_err(NvError::Ddc)?;
        Ok(self.note_brightness(display_id, v))
    }

    fn note_brightness(&mut self, display_id: u32, v: VcpValue) -> u8 {
        let pct = vcp_pct(v);
        if let Ok(m) = self.mock_mut() {
            if let Some(h) = m.multi.layout.heads.iter_mut().flatten().find(|h| h.display_id == display_id) {
                h.brightness_pct = Some(pct);
            }
        }
        pct
    }
}
