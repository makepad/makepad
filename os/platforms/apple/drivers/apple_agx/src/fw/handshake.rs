// SPDX-License-Identifier: MIT OR Apache-2.0
//! GFX management messages interleaved with system endpoint traffic (§3.1).
use super::{FwError, GfxRtkitTransport};

pub struct FirmwareWindow {
    pub iova: u64,
    pub phys: u64,
    pub bytes: u64,
}

pub trait SystemBuffers {
    fn map_firmware_wb(&mut self, pa: u64, bytes: u64) -> Result<(), FwError>;
    fn buffer_iova(&mut self, ep: u8, offered: u64, bytes: u64) -> Result<u64, FwError>;
}

#[derive(Default)]
pub struct GfxHandshake {
    system_map: u32,
    app_map: u32,
    hello: bool,
    map_complete: bool,
    crash_started: bool,
    crash_ready: bool,
    iop_on: bool,
    ap_requested: bool,
    ready: bool,
}

impl GfxHandshake {
    pub fn ready(&self) -> bool { self.ready }

    pub fn receive(&mut self, transport: &mut impl GfxRtkitTransport, buffers: &mut impl SystemBuffers,
        firmware: &FirmwareWindow, ep: u8, msg: u64) -> Result<(), FwError>
    {
        const TYPE: u64 = 0xff << 52;
        const ADDRESS: u64 = (1 << 44) - 1;
        const LAST: u64 = 1 << 51;
        let kind = (msg & TYPE) >> 52;
        let bytes = ((msg >> 44) & 255) << 12;
        let iova = msg & ADDRESS;
        match (ep, kind) {
            (0, 1) if !self.hello => {
                if msg as u16 > 12 || ((msg >> 16) as u16) < 12 { return Err(FwError::InvalidState); }
                transport.send_ep(0, (2 << 52) | 0x000c_000c)?;
                self.hello = true;
            }
            (0, 8) if self.hello && !self.map_complete => {
                let base = (msg >> 32) & 7;
                if base == 0 { self.system_map |= msg as u32; }
                if base == 1 { self.app_map |= msg as u32; }
                let last = msg & LAST != 0;
                transport.send_ep(0,(8 << 52) | (base << 32) | if last { LAST } else { 1 })?;
                if !self.crash_started && self.system_map & 2 != 0 {
                    transport.start_endpoint(1)?;
                    self.crash_started = true;
                }
                if last {
                    if !self.crash_started || self.app_map & 3 != 3 { return Err(FwError::InvalidState); }
                    for system in [2,3,4,7,8] {
                        if self.system_map & (1 << system) != 0 { transport.start_endpoint(system)?; }
                    }
                    if !self.iop_on { transport.send_ep(0,(6 << 52) | 0x20)?; }
                    self.map_complete = true;
                }
            }
            (0, 7) => self.iop_on = msg as u16 == 0x20,
            (0, 0xb) if self.ap_requested && msg as u16 == 0x20 => self.ready = true,
            (1, 1) if self.crash_started && !self.crash_ready => {
                let offset = iova.checked_sub(firmware.iova).ok_or(FwError::InvalidGpuVa(iova))?;
                if bytes == 0 || offset.checked_add(bytes).is_none_or(|end| end > firmware.bytes) {
                    return Err(FwError::InvalidGpuVa(iova));
                }
                let pa = firmware.phys.checked_add(offset).filter(|pa| pa.checked_add(bytes).is_some_and(|end| end <= 1 << 42))
                    .ok_or(FwError::InvalidGpuVa(iova))?;
                buffers.map_firmware_wb(pa, bytes)?;
                transport.send_ep(1, msg)?;
                self.crash_ready = true;
            }
            (1, 1) => return Err(FwError::InvalidState),
            (2 | 4 | 7, 1) => {
                let assigned = buffers.buffer_iova(ep,iova,bytes)?;
                if assigned > ADDRESS { return Err(FwError::InvalidGpuVa(assigned)); }
                if ep == 7 || iova == 0 {
                    let ty = if ep == 7 { 5 } else { 1 };
                    transport.send_ep(ep,(msg & !(TYPE | ADDRESS)) | (ty << 52) | assigned)?;
                }
            }
            (2, 5) | (4, 8) | (7, 8 | 12) => transport.send_ep(ep,msg)?,
            (8, _) if msg >> 56 == 1 => {
                let offered = msg & ((1 << 36) - 1);
                let length = (msg >> 36) & 0xfffff;
                let assigned = buffers.buffer_iova(ep,offered,length)?;
                if assigned >= 1 << 36 { return Err(FwError::InvalidGpuVa(assigned)); }
                if offered == 0 { transport.send_ep(ep,(3 << 56) | (length << 36) | assigned)?; }
            }
            _ => {}
        }
        if self.iop_on && self.map_complete && self.crash_ready && !self.ap_requested {
            transport.send_ep(0,(0xb << 52) | 0x20)?;
            self.ap_requested = true;
        }
        Ok(())
    }
}
