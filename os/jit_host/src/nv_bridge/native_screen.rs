//! Physical desktop admission and direct presentation.
#![forbid(unsafe_code)]

use makepad_os_core::{abi::{FramebufferInfo, PciBar, PixelFormat}, pci::framebuffer_offset};
use makepad_os_nv::{
    regs::{FirmwareAbiKind, GspAbiProfile},
    surface::{Surface3d, SurfaceFormat, MAX_SURFACE_DIM},
    FirmwareMode, NvError, ScanoutState,
};

/// A firmware profile can support compute while display commands remain unverified.
pub fn require_display_profile(kind: FirmwareAbiKind, profiles: &[GspAbiProfile]) -> Result<(), &'static str> {
    if matches!(kind, FirmwareAbiKind::SignedRelease { .. })
        && profiles.iter().find(|p| p.kind == kind && p.silicon_headers_locked).is_some_and(|p| p.disp_layout_locked)
    {
        return Ok(());
    }
    Err("no verified native NVIDIA display layout for this GSP release")
}

pub fn boot_mode(fb: &FramebufferInfo, va: u64, bar: &PciBar) -> Result<FirmwareMode, &'static str> {
    if va == 0 || fb.present != 1 || va.checked_add(fb.size).is_none() || framebuffer_offset(*bar, fb).is_none()
        || fb.width > MAX_SURFACE_DIM || fb.height > MAX_SURFACE_DIM
    {
        return Err("invalid NVIDIA boot framebuffer mapping or extent");
    }
    let format = match PixelFormat::from_u32(fb.format) {
        PixelFormat::Bgrx8888 => SurfaceFormat::Bgra8,
        PixelFormat::Rgbx8888 => SurfaceFormat::Rgba8,
        PixelFormat::Unknown => return Err("unsupported NVIDIA boot framebuffer format"),
    };
    Ok(FirmwareMode { w: fb.width, h: fb.height, format })
}

pub struct Front {
    pub surface: Surface3d,
    pub state: ScanoutState,
    pub submitted: u64,
    pub completed: u64,
}

/// A successful probe or a submitted flip alone leaves the display reader unknown.
pub fn require_latched(mode: FirmwareMode, front: Option<Front>) -> Result<(), &'static str> {
    let Some(front) = front else { return Err("native NVIDIA screen presenter unavailable") };
    if front.state != ScanoutState::Live || front.submitted == 0 || front.completed != front.submitted {
        return Err("native NVIDIA display did not latch its initial front");
    }
    if !mode.matches_surface(&front.surface) {
        return Err("native NVIDIA front does not match the boot display");
    }
    Ok(())
}

impl super::GpuBridgeState {
    /// Losing a presenter must never change the boot policy.
    pub(crate) fn native_display(&self) -> bool {
        self.pal.boot_flags & makepad_os_core::abi::BOOT_FLAG_KVM == 0
    }

    /// The display accepts one outstanding flip. Only enter the shared
    /// presenter once it has latched. While it is pending, the display can
    /// time out into the diagnostic copy path and both readers must stay held.
    pub(super) fn native_latched_sequence(&self) -> Result<Option<u64>, NvError> {
        let s = self.screen.as_ref().ok_or(NvError::NoDevice)?;
        #[cfg(feature = "cpu-gop")]
        if super::cpu_gop_active() { return Err(NvError::InvalidArg("software transport on native display")) }
        if s.firmware_only || s.gop_ready || s.gop_queued || s.copy_fence != 0
            || s.state != ScanoutState::Live || self.dev.scanout_state() != ScanoutState::Live
        {
            return Err(NvError::InvalidArg("native NVIDIA display lost direct scanout"));
        }
        let done = self.dev.flip_completed();
        if done == 0 || done > s.front_sent {
            return Err(NvError::InvalidArg("invalid native NVIDIA display sequence"));
        }
        Ok((done == s.front_sent).then_some(done))
    }

    pub(crate) fn advance_hal_scanout(&mut self, owner: u64) -> Result<(), NvError> {
        if !self.native_display() { return self.advance_window_scanout(owner) }
        self.dev.poll_events()?;
        let selected = self.screen_window_owner();
        if selected.is_some_and(|cur| cur != owner) || self.native_latched_sequence()?.is_none() {
            return Ok(());
        }
        if selected.is_none() && self.screen.as_ref().is_some_and(|s| s.handback.is_none()) {
            return Ok(());
        }
        self.advance_window_scanout(owner)?;
        if selected != self.screen_window_owner() {
            return Err(NvError::InvalidArg("native NVIDIA window lost scanout"));
        }
        self.native_latched_sequence().map(|_| ())
    }

    /// Only a HAL splash can start without a swap. A native handoff waits
    /// for the previous reader before entering selection's immediate poll.
    pub(crate) fn handoff_screen_window(
        &mut self, from: Option<u64>, owner: u64, window: makepad_hal::Id,
        initial: Option<(u32, u64)>, scratch: u32, beat_ns: u64,
    ) -> Result<bool, NvError> {
        let previous = if self.native_display() {
            let Some(sequence) = self.native_latched_sequence()? else { return Ok(false) };
            if self.screen.as_ref().is_some_and(|s| s.handback.is_some()) { return Ok(false) }
            if let Some((swap, completed)) = initial {
                let sw = self.swaps.get_mut(&swap).filter(|sw| sw.owner == owner)
                    .ok_or(NvError::InvalidArg("desktop swap not owned by session"))?;
                sw.chain.poll(completed);
                if sw.chain.flips() == 0 {
                    return Ok(false);
                }
            }
            Some(sequence)
        } else {
            None
        };
        let swap = initial.map(|(handle, _)| handle);
        if let Some(from) = from {
            self.transfer_screen_window_with_scratch(from, owner, window, swap, scratch, beat_ns)?;
        } else {
            self.select_screen_window_with_scratch(owner, window, swap, scratch, beat_ns)?;
        }
        if let Some(previous) = previous {
            let _ = self.native_latched_sequence()?;
            if self.screen_window_owner() != Some(owner)
                || (swap.is_some() && self.screen.as_ref().is_none_or(|s| s.front_sent <= previous))
            {
                return Err(NvError::InvalidArg("native desktop flip was not submitted"));
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_nv::{surface::SurfaceLayout, GpuPtr};

    #[test]
    fn native_latch_requires_the_modes_full_block_geometry() {
        let mode = FirmwareMode { w: 3440, h: 1440, format: SurfaceFormat::Bgra8 };
        let front = Surface3d::color_blocklinear(GpuPtr(0x1000), mode.w, mode.h, mode.format).unwrap();
        let latch = |surface| require_latched(mode, Some(Front { surface, state: ScanoutState::Live, submitted: 7, completed: 7 }));
        assert!(latch(front).is_ok());
        assert!(latch(Surface3d { pitch: front.pitch + 64, ..front }).is_err());
        assert!(latch(Surface3d { layout: SurfaceLayout::BlockLinear { gob_height_log2: 1 }, ..front }).is_err());
    }
}
