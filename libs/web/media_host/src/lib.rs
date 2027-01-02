#![forbid(unsafe_code)]

//! Host implementation of [`makepad_web_types::media::MediaDecodeBackend`].
//!
//! Bridges the browser engine's `#![forbid(unsafe_code)]` media seam to:
//! - `makepad-platform-video` (`VideoStreamDecoder`, `AudioStreamDecoder`) for HW H.264/HEVC
//!   (zero-copy `IOSurface` on macOS, HAL GPU tickets on Android, NV12 with buffer recycling on
//!   Linux/Windows) and platform AAC;
//! - `makepad-opus` (100% pure-Rust RFC 6716 Opus) on every platform including bare-metal MakepadOS;
//! - `makepad-audio-decode` (100% pure-Rust Vorbis, MP3, FLAC, WAV);
//! - A lock-free, allocation-free realtime [`BrowserAudioMixer`] wired to `Cx::audio_output`.
//!
//! Also defines the [`NativeHwFrameLease`] / [`NativeSurfaceKind`] fence contract for
//! bare-metal MakepadOS hardware decoders (NVIDIA NVDEC Block-Linear VRAM surfaces and
//! Rockchip RK3399 RKVDEC DMA32 NV12 surfaces with optional VOPL `WIN0` scanout overlay).

pub mod ai_taps;
pub mod audio_dec;
pub mod audio_mixer;
pub mod feeder;
pub mod reorder;
pub mod session;
pub mod sink;
pub mod stream_playback;
#[cfg(test)]
mod tests;

use crate::audio_mixer::BrowserAudioMixer;
use crate::session::{HostDecoderSession, WorkerOptions};
use makepad_platform::{Cx, CxMediaApi};
use makepad_video::{AudioStreamDecoder, StreamVideoCodec, VideoStreamDecoder};
use makepad_web_audio::nodes_source::AudioBufferHost;
use makepad_web_types::media::{
    AudioOutputHandle, AudioRenderSource, CodecCapability, FrameLease, FrameRelease, MediaCodecSupport, MediaDecodeBackend,
    MediaDecodeError, MediaDecoderSession, VideoColorSpace, VideoFrameBacking, VideoFrameSurface,
    VideoHandle, VideoOrientation, VideoPixelLayout,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// Native hardware surface family exported across [`VideoFrameBacking::GpuHandle`].
///
/// Mirrors the MakepadOS zero-copy decode seam so future NVDEC (`os/platforms/x86_64/nv`) and
/// Rockchip RK3399 RKVDEC decoders plug into
/// `MediaDecodeBackend` without touching `libs/web/**`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NativeSurfaceKind {
    /// macOS `IOSurfaceID` backed by VideoToolbox `CVPixelBuffer`.
    AppleIoSurface,
    /// Android MediaCodec external OES/AHardwareBuffer texture ticket.
    AndroidExternalVideo,
    /// MakepadOS NVIDIA NVDEC VRAM Block-Linear surface (`SurfaceLayout::BlockLinear`),
    /// imported as R8/RG8 (NV12) or R16/RG16 (P010) TIC descriptors with GPFIFO semaphore sync.
    MakepadOsNvdecBlockLinear { ten_bit: bool },
    /// MakepadOS Rockchip RK3399 RKVDEC contiguous DMA32 pitch-linear NV12 surface,
    /// eligible for Mali-T860 texture import OR direct VOPL `WIN0` hardware underlay scanout.
    MakepadOsRk3399Dma32 { scanout_capable: bool },
}

/// Generic fence-tracked lease for native hardware DPB slots (MakepadOS NVDEC & RK3399 RKVDEC).
///
/// When the renderer submits a 3D draw or VOP scanout reading the frame, it calls
/// [`FrameLease::record_gpu_read_fence`]. When the last `FrameLease` clone drops, `on_release`
/// receives `(slot_token, last_gpu_read_fence)` so the hardware decoder waits for GPU/VOP
/// completion before recycling the DPB slot.
pub struct NativeHwFrameLease<F: FnOnce(u64, u64) + Send + Sync> {
    slot_token: u64,
    last_gpu_read_fence: AtomicU64,
    on_release: Option<F>,
}

impl<F: FnOnce(u64, u64) + Send + Sync> NativeHwFrameLease<F> {
    pub fn new(slot_token: u64, on_release: F) -> Self {
        Self {
            slot_token,
            last_gpu_read_fence: AtomicU64::new(0),
            on_release: Some(on_release),
        }
    }

    pub fn last_gpu_read_fence(&self) -> u64 {
        self.last_gpu_read_fence.load(Ordering::Acquire)
    }
}

impl<F: FnOnce(u64, u64) + Send + Sync> FrameRelease for NativeHwFrameLease<F> {
    fn record_gpu_read_fence(&self, fence: u64) {
        self.last_gpu_read_fence.fetch_max(fence, Ordering::AcqRel);
    }
}

impl<F: FnOnce(u64, u64) + Send + Sync> Drop for NativeHwFrameLease<F> {
    fn drop(&mut self) {
        let fence = self.last_gpu_read_fence.load(Ordering::Acquire);
        if let Some(cb) = self.on_release.take() {
            cb(self.slot_token, fence);
        }
    }
}

/// Construct a zero-copy GPU [`VideoFrameSurface`] from a native surface handle and fence lease.
#[allow(clippy::too_many_arguments)]
pub fn make_native_gpu_surface(
    frame_id: u64,
    pts_ns: i64,
    duration_ns: i64,
    width: u32,
    height: u32,
    color: VideoColorSpace,
    kind: NativeSurfaceKind,
    handle: u64,
    full_chroma: bool,
    lease: FrameLease,
) -> VideoFrameSurface {
    let (layout, scanout_capable) = match kind {
        NativeSurfaceKind::AppleIoSurface => (VideoPixelLayout::GpuBiplanarNv12, false),
        NativeSurfaceKind::AndroidExternalVideo => (VideoPixelLayout::GpuExternalVideo, false),
        NativeSurfaceKind::MakepadOsNvdecBlockLinear { ten_bit } => (
            if ten_bit {
                VideoPixelLayout::GpuBiplanarP010
            } else {
                VideoPixelLayout::GpuBiplanarNv12
            },
            false,
        ),
        NativeSurfaceKind::MakepadOsRk3399Dma32 { scanout_capable } => {
            (VideoPixelLayout::GpuBiplanarNv12, scanout_capable)
        }
    };
    VideoFrameSurface {
        frame_id,
        pts_ns,
        duration_ns,
        width,
        height,
        orientation: VideoOrientation::default(),
        layout,
        color,
        backing: VideoFrameBacking::GpuHandle {
            handle,
            full_chroma,
            scanout_capable,
        },
        lease: Some(lease),
    }
}

/// Configuration knobs for [`HostMediaBackend`].
#[derive(Clone, Copy, Debug, Default)]
pub struct HostMediaOptions {
    /// Force CPU NV12 decode output even on platforms with zero-copy GPU output (useful for
    /// software rasterizer pipelines and CPU buffer-recycling tests).
    pub prefer_cpu_video: bool,
}

/// Probe host codec capabilities once (may initialize platform media libraries; call off UI thread).
pub fn probe_capabilities() -> MediaCodecSupport {
    let cap = |codec| {
        let supported = VideoStreamDecoder::decodes(codec);
        CodecCapability {
            supported,
            hardware: supported && VideoStreamDecoder::decodes_hardware(codec),
            max_width: if supported { 4096 } else { 0 },
            max_height: if supported { 2160 } else { 0 },
            ten_bit: supported && VideoStreamDecoder::decodes_p010(codec),
        }
    };
    MediaCodecSupport {
        h264: cap(StreamVideoCodec::H264),
        hevc: cap(StreamVideoCodec::Hevc),
        vp8: if makepad_video::vp8_available() {
            CodecCapability { supported: true, hardware: false, max_width: 4096, max_height: 2160, ten_bit: false }
        } else {
            CodecCapability::default()
        },
        vp9: cap(StreamVideoCodec::Vp9),
        av1: cap(StreamVideoCodec::Av1),
        aac: AudioStreamDecoder::decodes_aac(),
        // 100% pure-Rust decoders compiled into every target including MakepadOS:
        opus: true,
        vorbis: true,
        mp3: true,
        flac: true,
    }
}

/// Host media backend shared across all browser tabs/elements.
pub struct HostMediaBackend {
    mixer: Arc<BrowserAudioMixer>,
    capabilities: OnceLock<MediaCodecSupport>,
    options: WorkerOptions,
}

impl Default for HostMediaBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl HostMediaBackend {
    pub fn new() -> Self {
        Self::with_options(HostMediaOptions::default())
    }

    pub fn with_options(options: HostMediaOptions) -> Self {
        AudioBufferHost::install(|| AudioBufferHost {
            physical_memory_bytes: makepad_platform::system_info::physical_memory_bytes(),
            aac_decoder: |max| Box::new(audio_dec::WebAudioAacDecoder::new(max)),
        });
        Self {
            mixer: Arc::new(BrowserAudioMixer::new()),
            capabilities: OnceLock::new(),
            options: options.into(),
        }
    }

    /// Hands 10-bit pictures to composition as zero-copy P010 GPU surfaces, for a compositor
    /// whose importer samples R16/RG16 planes. Without it they are read back to NV12.
    pub fn with_zero_copy_p010(mut self) -> Self {
        self.options.zero_copy_p010 = true;
        self
    }

    pub fn with_capabilities(caps: MediaCodecSupport, options: HostMediaOptions) -> Self {
        let host = Self::with_options(options);
        let _ = host.capabilities.set(caps);
        host
    }

    /// Access the shared lock-free realtime audio mixer (used by host audio output and tests).
    pub fn mixer(&self) -> &Arc<BrowserAudioMixer> {
        &self.mixer
    }

    /// Register the single shared audio output callback on `cx` driving [`BrowserAudioMixer`].
    pub fn install_audio_output(&self, cx: &mut Cx) {
        let mixer = Arc::clone(&self.mixer);
        cx.audio_output(0, move |info, output| {
            mixer.render_audio_buffer(info, output);
        });
    }

    /// Create a concrete [`HostDecoderSession`] (exposing diagnostics like CPU buffer counts).
    pub fn create_host_session(
        &self,
        video_handle: VideoHandle,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<HostDecoderSession, MediaDecodeError> {
        HostDecoderSession::new(video_handle, Arc::clone(&self.mixer), wake, self.options)
    }
}

impl MediaDecodeBackend for HostMediaBackend {
    fn capabilities(&self) -> MediaCodecSupport {
        self.capabilities.get_or_init(probe_capabilities).clone()
    }

    fn create_session(
        &self,
        video_handle: VideoHandle,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Box<dyn MediaDecoderSession>, MediaDecodeError> {
        Ok(Box::new(self.create_host_session(video_handle, wake)?))
    }
    fn attach_audio_render(&self, source: Box<dyn AudioRenderSource>) -> Option<AudioOutputHandle> {
        self.mixer.attach_webaudio(source)
    }
}
