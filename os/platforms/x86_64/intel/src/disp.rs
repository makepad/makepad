//! Clean-room Intel Display Engine (`Gen12` / `Xe_LPD` / `Xe_LPD+` / `Xe2_LPD` / `Xe2_HPD`)
//! UEFI GOP active pipe probe and atomic double-buffered VSync `PLANE_SURF` scanout flips.
//!
//! Reference: `os/docs/hw/intel/display-pipes-and-flips.md`.

use alloc::vec::Vec;
use makepad_os_core::drv::{Clock, Mmio};

use crate::regs::disp;
use crate::{poll, IntelError};

/// Live state read from an active UEFI-initialized Intel Display Pipe (A..D) and Primary Plane 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntelPipeState {
    /// Display pipe index (`0` = Pipe A, `1` = Pipe B, `2` = Pipe C, `3` = Pipe D).
    pub pipe_index: u8,
    pub active: bool,
    pub width: u32,
    pub height: u32,
    pub h_total: u32,
    pub v_total: u32,
    pub stride_bytes: u32,
    /// Current 4 KiB-aligned GGTT scanout offset programmed in `PLANE_SURF_1`.
    pub primary_ggtt_offset: u32,
    /// True if `PLANE_CTL_1` uses RGBX byte order instead of BGRX.
    pub is_rgbx: bool,
    pub frame_count: u32,
}

/// Active Intel Display Engine controller bound to one UEFI-initialized pipe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntelDisplay {
    pub state: IntelPipeState,
    /// Offset submitted but not yet observed as live.
    pending: Option<u32>,
}

impl IntelDisplay {
    /// Probe Intel Display Pipes A..D (`0..=3`) and return the first enabled UEFI GOP pipe + plane.
    pub fn probe_active(mmio: &impl Mmio) -> Option<Self> {
        (0..disp::MAX_PIPES).find_map(|pipe| Self::probe_pipe(mmio, pipe))
    }

    /// Probe all of Pipes A..D and return every enabled one.
    pub fn probe_all_active(mmio: &impl Mmio) -> Vec<Self> {
        (0..disp::MAX_PIPES).filter_map(|pipe| Self::probe_pipe(mmio, pipe)).collect()
    }

    fn probe_pipe(mmio: &impl Mmio, pipe: u8) -> Option<Self> {
        let pipe_conf = mmio.r32(disp::pipe_reg(disp::PIPE_CONF_A, pipe));
        if pipe_conf == u32::MAX || (pipe_conf & disp::PIPECONF_ENABLE) == 0 {
            return None;
        }
        let plane_ctl = mmio.r32(disp::pipe_reg(disp::PLANE_CTL_1_A, pipe));
        if plane_ctl == u32::MAX || (plane_ctl & disp::PLANE_CTL_ENABLE) == 0 {
            return None;
        }

        let plane_size = mmio.r32(disp::pipe_reg(disp::PLANE_SIZE_1_A, pipe));
        let pipe_srcsz = mmio.r32(disp::pipe_reg(disp::PIPE_SRCSZ_A, pipe));

        let (width, height) = if plane_size != 0 && plane_size != u32::MAX {
            let w = (plane_size & 0x1FFF) + 1;
            let h = ((plane_size >> 16) & 0x1FFF) + 1;
            (w, h)
        } else if pipe_srcsz != 0 && pipe_srcsz != u32::MAX {
            let w = ((pipe_srcsz >> 16) & 0x1FFF) + 1;
            let h = (pipe_srcsz & 0x1FFF) + 1;
            (w, h)
        } else {
            return None;
        };

        let htotal_reg = mmio.r32(disp::pipe_reg(disp::PIPE_HTOTAL_A, pipe));
        let vtotal_reg = mmio.r32(disp::pipe_reg(disp::PIPE_VTOTAL_A, pipe));
        let h_total = (((htotal_reg >> 16) & 0x1FFF) + 1).max(width);
        let v_total = (((vtotal_reg >> 16) & 0x1FFF) + 1).max(height);

        // Linear `PLANE_STRIDE_1` is encoded in 64-byte blocks.
        let stride_blocks = mmio.r32(disp::pipe_reg(disp::PLANE_STRIDE_1_A, pipe)) & 0x03FF;
        let stride_bytes = (stride_blocks * 64).max(width * 4);

        let primary_ggtt_offset =
            mmio.r32(disp::pipe_reg(disp::PLANE_SURF_1_A, pipe)) & disp::PLANE_SURF_ADDR_MASK;
        let frame_count = mmio.r32(disp::pipe_reg(disp::PIPE_FRMCOUNT_A, pipe));
        let is_rgbx = (plane_ctl & disp::PLANE_CTL_ORDER_RGBX) != 0;

        Some(Self {
            state: IntelPipeState {
                pipe_index: pipe,
                active: true,
                width,
                height,
                h_total,
                v_total,
                stride_bytes,
                primary_ggtt_offset,
                is_rgbx,
                frame_count,
            },
            pending: None,
        })
    }

    /// Read the pipe's current VBlank frame counter (`PIPE_FRMCOUNT`).
    pub fn frame_count(&self, mmio: &impl Mmio) -> u32 {
        mmio.r32(disp::pipe_reg(disp::PIPE_FRMCOUNT_A, self.state.pipe_index))
    }

    /// Read the pipe's live currently scanning-out GGTT offset (`PLANE_SURFLIVE_1`).
    pub fn live_surface(&self, mmio: &impl Mmio) -> u32 {
        mmio.r32(disp::pipe_reg(disp::PLANE_SURFLIVE_1_A, self.state.pipe_index))
            & disp::PLANE_SURF_ADDR_MASK
    }

    /// Arm a primary plane flip by writing `PLANE_SURF_1` and return without waiting. The
    /// hardware latches it at the next VBlank; a second submission before then replaces it.
    pub fn submit_flip(&mut self, mmio: &impl Mmio, ggtt_offset: u32) -> Result<(), IntelError> {
        if (ggtt_offset & 0xFFF) != 0 {
            return Err(IntelError::InvalidArg(
                "Intel PLANE_SURF GGTT offset must be 4 KiB aligned",
            ));
        }
        // HARDWARE VERIFY: verify `PLANE_STRIDE_1` matches backbuffer stride before first flip.
        mmio.w32(disp::pipe_reg(disp::PLANE_SURF_1_A, self.state.pipe_index), ggtt_offset);
        self.pending = Some(ggtt_offset);
        Ok(())
    }

    /// `Ok(None)` until `PLANE_SURFLIVE_1` shows the submitted offset, then the frame count.
    pub fn poll_flip_done(&mut self, mmio: &impl Mmio) -> Result<Option<u32>, IntelError> {
        let live = mmio.r32(disp::pipe_reg(disp::PLANE_SURFLIVE_1_A, self.state.pipe_index));
        if live == u32::MAX {
            return Err(IntelError::Timeout("display register readback"));
        }
        if let Some(offset) = self.pending {
            if live & disp::PLANE_SURF_ADDR_MASK != offset {
                return Ok(None);
            }
            self.pending = None;
            self.state.primary_ggtt_offset = offset;
        }
        self.state.frame_count = self.frame_count(mmio);
        Ok(Some(self.state.frame_count))
    }

    /// South display hot-plug live status (`SDEISR` DDI and Type-C bits). Compare successive
    /// polls for changes.
    pub fn poll_hpd_status(mmio: &impl Mmio) -> u32 {
        let status = mmio.r32(disp::SDEISR);
        if status == u32::MAX { 0 } else { status & disp::SDE_HOTPLUG_MASK }
    }

    /// Blocking form of [`Self::submit_flip`]: waits for `PLANE_SURFLIVE_1` to latch and
    /// optionally for `PIPE_FRMCOUNT` VBlank advancement.
    pub fn flip_primary(
        &mut self,
        mmio: &impl Mmio,
        clock: &impl Clock,
        new_ggtt_offset: u32,
        wait_vsync: bool,
    ) -> Result<u32, IntelError> {
        let prev_frame = self.frame_count(mmio);
        self.submit_flip(mmio, new_ggtt_offset)?;

        let latched = poll(clock, 50_000_000, 5_000, || {
            matches!(self.poll_flip_done(mmio), Ok(Some(_)))
        });
        if !latched {
            return Err(IntelError::Timeout("Intel PLANE_SURFLIVE flip latch"));
        }

        if wait_vsync {
            let vsync_ok = poll(clock, 50_000_000, 10_000, || {
                self.frame_count(mmio) != prev_frame
            });
            if !vsync_ok {
                return Err(IntelError::Timeout("Intel PIPE_FRMCOUNT VSync"));
            }
        }

        let cur = self.frame_count(mmio);
        self.state.frame_count = cur;
        Ok(cur)
    }
}
