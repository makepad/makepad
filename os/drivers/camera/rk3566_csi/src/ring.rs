//! The two frame buffers that the VICAP fills in turn.

use crate::{
    check_buffers, BufferError, Camera, CameraError, CameraMmio, CaptureConfig, FrameLayout, FrameMap, Phase,
    PhysRange, ReceiverConfig, RetirementEvidence, TableMemory,
};

/// One frame buffer. Each descriptor has a cache line of its own. The VICAP never reads it: its
/// addresses go to registers.
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameDescriptor {
    /// Where the CPU finds the frame.
    pub physical: u64,
    /// Where the VICAP writes it.
    pub iova: u32,
    pub len: u32,
    pub stride: u32,
    pub slot: u8,
}

const _: () = assert!(size_of::<FrameDescriptor>() == 64 && !core::mem::needs_drop::<FrameDescriptor>());

/// A ping-pong pair of buffers behind guard pages, with the page table that confines the VICAP to them.
///
/// The VICAP takes the slots in turn and keeps both until [`Self::reclaim`]: when it lets go of one
/// during a capture is not known. Keep the ring, its tables and its buffers until then, also after an error.
/// Outside a capture, keep the ring and its tables for as long as [`Camera::page_table`] names them.
pub struct FrameRing<'a> {
    map: FrameMap<'a>,
    slots: [FrameDescriptor; 2],
    layout: FrameLayout,
    latest: Option<u8>,
}

impl<'a> FrameRing<'a> {
    /// Maps both buffers. The MMU reads the tables from memory, so the caller must clean them from the
    /// CPU's caches before [`Self::arm`].
    pub fn new(layout: FrameLayout, buffers: [PhysRange; 2], tables: TableMemory<'a>) -> Result<Self, CameraError> {
        let map = FrameMap::build(tables, buffers).map_err(CameraError::Map)?;
        check_buffers(&layout, &map.frames(), map.window()).map_err(CameraError::Buffer)?;
        let slot = |index: u8| {
            let range = map.frames()[usize::from(index)];
            FrameDescriptor {
                physical: buffers[usize::from(index)].start,
                iova: range.start,
                len: range.len,
                stride: layout.stride,
                slot: index,
            }
        };
        let slots = [slot(0), slot(1)];
        Ok(Self { map, slots, layout, latest: None })
    }

    pub fn slots(&self) -> &[FrameDescriptor; 2] {
        &self.slots
    }

    pub fn map(&self) -> &FrameMap<'a> {
        &self.map
    }

    /// Turns on paging with the ring's table and gives both slots to the VICAP. The CPU must have cleaned
    /// and invalidated the buffers. Paging is turned off again if the VICAP never got the slots. If that fails
    /// too, [`Camera::page_table`] still names the ring's table: call [`Camera::disable_paging`] until it succeeds.
    pub fn arm(&mut self, camera: &mut Camera, io: &mut impl CameraMmio, frames: u32) -> Result<(), CameraError> {
        if frames == 0 {
            return Err(CameraError::NoFrames);
        }
        let config = self.config(frames);
        let mut result = camera.enable_paging(io, self.map.directory());
        if result.is_ok() {
            self.latest = None;
            result = camera.arm(io, &config);
        }
        if result.is_err() && camera.phase() == Phase::ReceiverReady {
            // The first error is the one to report. If this fails too, the camera keeps the table.
            let _ = camera.disable_paging(io);
        }
        result
    }

    /// Starts the ring's halted capture again, without taking the slots back from the VICAP: so this needs no
    /// [`RetirementEvidence`]. The sensor must be powered again and not stream. After an error the capture is halted
    /// as before, and this may be tried again unless [`Camera::containment_loss`] has something.
    pub fn rearm(&mut self, camera: &mut Camera, io: &mut impl CameraMmio, receiver: ReceiverConfig, frames: u32) -> Result<(), CameraError> {
        self.check_owner(camera)?;
        self.latest = None;
        camera.rearm(io, receiver, &self.config(frames))
    }

    fn config(&self, frames: u32) -> CaptureConfig {
        CaptureConfig { layout: self.layout, buffers: self.map.frames(), window: self.map.window(), frames }
    }

    /// Rings of one size have the same device addresses. Only the page table tells them apart.
    fn check_owner(&self, camera: &Camera) -> Result<(), CameraError> {
        match camera.hardware_buffers() {
            Some(buffers) if buffers != self.map.frames() || camera.page_table() != Some(self.map.directory()) => {
                Err(CameraError::Buffer(BufferError::OtherRing))
            }
            _ => Ok(()),
        }
    }

    /// Takes both slots back after [`Camera::stop`] or [`Camera::abort`], and returns the newest clean
    /// frame if there is one. Invalidate its cache lines before reading it. No frame is clean if the DMA
    /// may have left its buffers: see [`Camera::containment_loss`].
    pub fn reclaim(
        &mut self,
        camera: &mut Camera,
        io: &mut impl CameraMmio,
        evidence: RetirementEvidence,
    ) -> Result<Option<&FrameDescriptor>, CameraError> {
        self.check_owner(camera)?;
        self.latest = camera.retire_capture(io, evidence)?.latest_clean;
        Ok(self.latest())
    }

    /// The newest clean frame of the last capture. `None` until it is reclaimed.
    pub fn latest(&self) -> Option<&FrameDescriptor> {
        self.latest.map(|slot| &self.slots[usize::from(slot)])
    }
}
