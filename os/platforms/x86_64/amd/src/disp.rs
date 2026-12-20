//! Clean-room AMD DCN 2.x/3.x/3.5 display scanout engine (`HUBP` + `OTG`).
//!
//! Preserves UEFI GOP's live trained HDMI/eDP/DP pipeline and performs tear-free double-buffered
//! VSync page-flips via `HUBP_DCSURF_SURFACE_UPDATE_LOCK` + `PRIMARY_SURFACE_ADDRESS` +
//! `OTG_STATUS_FRAME_COUNT`.
//!
//! Reference: `os/docs/hw/amd/dcn-display-engine.md` (`amd.dcn-display-engine r1`).

use alloc::vec::Vec;
use makepad_os_core::drv::{Clock, Mmio};

use crate::regs::{dcn, RegBases};
use crate::{poll, AmdError};

/// Live state read from an active UEFI-initialized DCN `HUBP` + `OTG` display pipe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DcnPipeState {
    pub pipe_index: u8,
    pub active: bool,
    pub width: u32,
    pub height: u32,
    pub h_total: u32,
    pub v_total: u32,
    pub pitch_pixels: u32,
    pub primary_addr: u64,
    pub frame_count: u32,
}

/// Active DCN scanout controller bound to one UEFI-initialized pipe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DcnDisplay {
    pub state: DcnPipeState,
    /// Address submitted but not yet observed as latched.
    pending: Option<u64>,
}

impl DcnDisplay {
    /// Probe DCN pipes `0..MAX_PIPES` and return the first UEFI-initialized active pipe.
    pub fn probe_active(mmio: &impl Mmio, bases: &RegBases) -> Option<Self> {
        (0..dcn::MAX_PIPES as u8).find_map(|pipe| Self::probe_pipe(mmio, bases, pipe))
    }

    /// Probe all of pipes `0..MAX_PIPES` and return every active one.
    pub fn probe_all_active(mmio: &impl Mmio, bases: &RegBases) -> Vec<Self> {
        (0..dcn::MAX_PIPES as u8).filter_map(|pipe| Self::probe_pipe(mmio, bases, pipe)).collect()
    }

    fn probe_pipe(mmio: &impl Mmio, bases: &RegBases, pipe: u8) -> Option<Self> {
        let base = bases.dcn_seg0;
        let otg_cntl = mmio.r32(RegBases::reg(base, dcn::pipe_dw(pipe, dcn::OTG0_CONTROL_DW)));
        if otg_cntl == u32::MAX || (otg_cntl & dcn::OTG_MASTER_EN) == 0 {
            return None;
        }
        let h_total =
            mmio.r32(RegBases::reg(base, dcn::pipe_dw(pipe, dcn::OTG0_H_TOTAL_DW))) & 0xFFFF;
        let v_total =
            mmio.r32(RegBases::reg(base, dcn::pipe_dw(pipe, dcn::OTG0_V_TOTAL_DW))) & 0xFFFF;
        let h_blank = mmio.r32(RegBases::reg(
            base,
            dcn::pipe_dw(pipe, dcn::OTG0_H_BLANK_START_END_DW),
        ));
        let v_blank = mmio.r32(RegBases::reg(
            base,
            dcn::pipe_dw(pipe, dcn::OTG0_V_BLANK_START_END_DW),
        ));

        // Active pixels = blank_start - blank_end (when blank_start > blank_end), else h_total.
        let h_blank_start = h_blank & 0xFFFF;
        let h_blank_end = (h_blank >> 16) & 0xFFFF;
        let v_blank_start = v_blank & 0xFFFF;
        let v_blank_end = (v_blank >> 16) & 0xFFFF;
        let width = if h_blank_start > h_blank_end {
            h_blank_start - h_blank_end
        } else {
            h_total
        };
        let height = if v_blank_start > v_blank_end {
            v_blank_start - v_blank_end
        } else {
            v_total
        };
        if width == 0 || height == 0 {
            return None;
        }

        let pitch_pixels = mmio.r32(RegBases::reg(
            base,
            dcn::pipe_dw(pipe, dcn::HUBP0_DCSURF_SURFACE_PITCH_DW),
        )) & 0xFFFF;
        let addr_lo = mmio.r32(RegBases::reg(
            base,
            dcn::pipe_dw(pipe, dcn::HUBP0_DCSURF_PRIMARY_SURFACE_ADDRESS_DW),
        ));
        let addr_hi = mmio.r32(RegBases::reg(
            base,
            dcn::pipe_dw(pipe, dcn::HUBP0_DCSURF_PRIMARY_SURFACE_ADDRESS_HIGH_DW),
        ));
        let frame_count = mmio.r32(RegBases::reg(
            base,
            dcn::pipe_dw(pipe, dcn::OTG0_STATUS_FRAME_COUNT_DW),
        ));
        let primary_addr = u64::from(addr_lo) | (u64::from(addr_hi) << 32);

        Some(Self {
            state: DcnPipeState {
                pipe_index: pipe,
                active: true,
                width,
                height,
                h_total: h_total.max(width),
                v_total: v_total.max(height),
                pitch_pixels: pitch_pixels.max(width),
                primary_addr,
                frame_count,
            },
            pending: None,
        })
    }

    /// Read the pipe's current OTG VSync frame counter.
    pub fn frame_count(&self, mmio: &impl Mmio, bases: &RegBases) -> u32 {
        mmio.r32(RegBases::reg(
            bases.dcn_seg0,
            dcn::pipe_dw(self.state.pipe_index, dcn::OTG0_STATUS_FRAME_COUNT_DW),
        ))
    }

    /// Arm a double-buffered primary surface flip to `new_addr` and return without waiting.
    /// A second submission before the latch replaces the first.
    pub fn submit_flip(
        &mut self,
        mmio: &impl Mmio,
        bases: &RegBases,
        new_addr: u64,
    ) -> Result<(), AmdError> {
        if (new_addr & 0xFF) != 0 {
            return Err(AmdError::InvalidArg("DCN scanout address must be 256-byte aligned"));
        }
        let base = bases.dcn_seg0;
        let pipe = self.state.pipe_index;
        let reg = |dw| RegBases::reg(base, dcn::pipe_dw(pipe, dw));

        // Lock atomic surface update.
        mmio.w32(reg(dcn::HUBP0_DCSURF_SURFACE_UPDATE_LOCK_DW), dcn::SURFACE_UPDATE_LOCK);
        mmio.w32(reg(dcn::HUBP0_DCSURF_PRIMARY_SURFACE_ADDRESS_HIGH_DW), (new_addr >> 32) as u32);
        mmio.w32(reg(dcn::HUBP0_DCSURF_PRIMARY_SURFACE_ADDRESS_DW), new_addr as u32);
        // Unlock triggers double-buffered commit at next VBlank.
        mmio.w32(reg(dcn::HUBP0_DCSURF_SURFACE_UPDATE_LOCK_DW), 0);
        self.pending = Some(new_addr);
        Ok(())
    }

    /// `Ok(None)` while the submitted flip waits for VBlank, else the current OTG frame count.
    pub fn poll_flip_done(
        &mut self,
        mmio: &impl Mmio,
        bases: &RegBases,
    ) -> Result<Option<u32>, AmdError> {
        let status = mmio.r32(RegBases::reg(
            bases.dcn_seg0,
            dcn::pipe_dw(self.state.pipe_index, dcn::HUBP0_DCSURF_SURFACE_FLIP_PENDING_DW),
        ));
        if status == u32::MAX {
            return Err(AmdError::Timeout("DCN register readback"));
        }
        if status & dcn::SURFACE_FLIP_PENDING != 0 {
            return Ok(None);
        }
        let frame = self.frame_count(mmio, bases);
        if let Some(addr) = self.pending.take() {
            self.state.primary_addr = addr;
        }
        self.state.frame_count = frame;
        Ok(Some(frame))
    }

    /// Bit mask of hot-plug pins with a connected sink. Compare successive polls for changes.
    pub fn poll_hpd_status(mmio: &impl Mmio, bases: &RegBases) -> u8 {
        (0..dcn::MAX_HPD_PINS).fold(0, |mask, pin| {
            let dw = dcn::HPD0_INT_STATUS_DW + u32::from(pin) * dcn::HPD_STRIDE_DW;
            let status = mmio.r32(RegBases::reg(bases.dcn_seg0, dw));
            let connected = status != u32::MAX && status & dcn::HPD_SENSE != 0;
            mask | (u8::from(connected) << pin)
        })
    }

    /// Blocking form of [`Self::submit_flip`]: waits for the latch and optionally the next
    /// VSync. Returns the observed OTG frame counter after the flip commits.
    pub fn flip_primary(
        &mut self,
        mmio: &impl Mmio,
        clock: &impl Clock,
        bases: &RegBases,
        new_addr: u64,
        wait_vsync: bool,
    ) -> Result<u32, AmdError> {
        let prev_frame = self.frame_count(mmio, bases);
        self.submit_flip(mmio, bases, new_addr)?;

        let flip_ok = poll(clock, 50_000_000, 5_000, || {
            matches!(self.poll_flip_done(mmio, bases), Ok(Some(_)))
        });
        if !flip_ok {
            return Err(AmdError::Timeout("DCN HUBP surface flip pending"));
        }

        if wait_vsync {
            let vsync_ok = poll(clock, 50_000_000, 10_000, || {
                self.frame_count(mmio, bases) != prev_frame
            });
            if !vsync_ok {
                return Err(AmdError::Timeout("DCN OTG VSync frame count"));
            }
        }

        let cur = self.frame_count(mmio, bases);
        self.state.frame_count = cur;
        Ok(cur)
    }
}
