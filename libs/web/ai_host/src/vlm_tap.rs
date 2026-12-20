#![forbid(unsafe_code)]

//! A GPU ticket is never interpreted as an accelerator tensor. The host
//! imports the picture planes and submits a conversion into its own storage.

use makepad_web_media_host::ai_taps::{AiTapGate, AiVideoTapReceiver};
use makepad_web_media_host::session::cpu_frame_rgb8;
use makepad_web_types::ai::TapLeaseStamp;
use makepad_web_types::media::{
    VideoColorSpace, VideoFrameBacking, VideoOrientation, VideoPixelLayout,
};
use std::sync::Arc;

/// Only the native plane ticket is exposed to the GPU importer. No readback API.
pub struct GpuFrame {
    pub handle: u64,
    pub full_chroma: bool,
    pub width: u32,
    pub height: u32,
    pub layout: VideoPixelLayout,
    pub color: VideoColorSpace,
    pub orientation: VideoOrientation,
}

/// Implemented by the host owning the GPU queue and the VLM input buffer.
/// The submitted operation must import and resize/convert the image on GPU.
/// Completion waits only on the inference worker, never on a UI thread.
pub trait GpuVision {
    type Output;
    fn submit(&mut self, frame: GpuFrame) -> Option<(Self::Output, u64)>;
    fn wait_complete(&mut self, fence: u64) -> bool;
}

#[derive(Default, Debug)]
pub struct FrameStats {
    pub gpu_zero_copy_frames: u64,
    pub cpu_copy_bytes: u64,
}

pub enum Prepared<C, G> {
    Cpu(C),
    Gpu(G),
}

/// A later subscriber must check the same live capability on delivery.
pub struct VisionResult<C, G> {
    gate: Arc<AiTapGate>,
    payload: Prepared<C, G>,
    pub frame_id: u64,
    pub pts_ns: i64,
}

impl<C, G> VisionResult<C, G> {
    pub fn stamp(&self) -> &TapLeaseStamp { self.gate.stamp() }
    pub fn into_live(self) -> Option<Prepared<C, G>> {
        self.gate.is_live().then_some(self.payload)
    }
}

pub struct VlmTap {
    receiver: AiVideoTapReceiver,
    rgb: Vec<u8>,
    stats: FrameStats,
}

impl VlmTap {
    pub fn new(receiver: AiVideoTapReceiver) -> Self {
        Self { receiver, rgb: Vec::new(), stats: FrameStats::default() }
    }

    pub fn stats(&self) -> &FrameStats { &self.stats }

    pub fn process<C, G: GpuVision>(&mut self, gpu: &mut G, preprocess_rgb: impl FnOnce(&[u8], usize, usize) -> Option<C>)
        -> Option<VisionResult<C, G::Output>>
    {
        let packet = self.receiver.try_recv()?;
        let gate = self.receiver.gate();
        if packet.stamp != *gate.stamp() || !gate.is_live() { return None; }
        let frame = packet.frame;
        let payload = match &frame.backing {
            VideoFrameBacking::GpuHandle { handle, full_chroma, .. } => {
                let lease = frame.lease.as_ref()?;
                let (buffer, fence) = gpu.submit(GpuFrame {
                    handle: *handle, full_chroma: *full_chroma, width: frame.width, height: frame.height,
                    layout: frame.layout, color: frame.color, orientation: frame.orientation,
                })?;
                lease.record_gpu_read_fence(fence);
                if !gpu.wait_complete(fence) { return None; }
                self.stats.gpu_zero_copy_frames += 1;
                Prepared::Gpu(buffer)
            }
            VideoFrameBacking::CpuBytes(_) => {
                if !cpu_frame_rgb8(&frame, &mut self.rgb) { return None; }
                self.stats.cpu_copy_bytes += self.rgb.len() as u64;
                if !gate.is_live() { return None; }
                Prepared::Cpu(preprocess_rgb(&self.rgb, frame.width as usize, frame.height as usize)?)
            }
            VideoFrameBacking::HostRef(_) => return None,
        };
        let (frame_id, pts_ns) = (frame.frame_id, frame.pts_ns);
        drop(frame);
        if !gate.is_live() { return None; }
        Some(VisionResult { gate: gate.clone(), frame_id, pts_ns, payload })
    }

    #[cfg(feature = "llm")]
    pub fn process_vision<G: GpuVision>(&mut self, gpu: &mut G, config: &makepad_ai_llm::vision::VisionConfig)
        -> Option<VisionResult<makepad_ai_llm::vision::PreparedImage, G::Output>>
    {
        self.process(gpu, |rgb, width, height| makepad_ai_llm::vision::preprocess_rgb8(rgb, width, height, config).ok())
    }
}

impl<C, G> makepad_web_types::ai::PreparedVideo for VisionResult<C, G> {
    type Payload = Prepared<C, G>;

    fn stamp(&self) -> &TapLeaseStamp { self.gate.stamp() }

    fn gpu_zero_copy(&self) -> bool { matches!(self.payload, Prepared::Gpu(_)) }

    fn into_live(self) -> Option<Self::Payload> { VisionResult::into_live(self) }
}
