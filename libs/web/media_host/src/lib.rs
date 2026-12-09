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

pub mod audio_dec;
pub mod audio_mixer;
pub mod session;
#[cfg(test)]
mod tests;

use crate::audio_mixer::BrowserAudioMixer;
use crate::session::HostDecoderSession;
use makepad_platform::{Cx, CxMediaApi};
use makepad_video::{AudioStreamDecoder, StreamVideoCodec, VideoStreamDecoder};
use makepad_web_types::media::{
    AudioOutputHandle, AudioRenderSource, CodecCapability, FrameLease, FrameRelease, MediaCodecSupport, MediaDecodeBackend,
    MediaDecodeError, MediaDecoderSession, VideoColorSpace, VideoFrameBacking, VideoFrameSurface,
    VideoHandle, VideoPixelLayout,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// Native hardware surface family exported across [`VideoFrameBacking::GpuHandle`].
///
/// Mirrors the MakepadOS zero-copy decode seam so future NVDEC (`os/makepad_os/nv`) and
/// Rockchip RK3399 RKVDEC (`os/makepad_os/drivers/rk3399_vdec`) decoders plug into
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
    on_release: std::sync::Mutex<Option<F>>,
}

impl<F: FnOnce(u64, u64) + Send + Sync> NativeHwFrameLease<F> {
    pub fn new(slot_token: u64, on_release: F) -> Self {
        Self {
            slot_token,
            last_gpu_read_fence: AtomicU64::new(0),
            on_release: std::sync::Mutex::new(Some(on_release)),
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
        if let Ok(mut guard) = self.on_release.lock() {
            if let Some(cb) = guard.take() {
                cb(self.slot_token, fence);
            }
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
    let h264_ok = VideoStreamDecoder::decodes(StreamVideoCodec::H264);
    let hevc_ok = VideoStreamDecoder::decodes(StreamVideoCodec::Hevc);
    let vp9_ok = VideoStreamDecoder::decodes(StreamVideoCodec::Vp9);
    let av1_ok = VideoStreamDecoder::decodes(StreamVideoCodec::Av1);
    let hw_default = cfg!(any(target_vendor = "apple", target_os = "android"));
    let probe_hw = |codec: StreamVideoCodec, ok: bool| -> bool {
        if !ok {
            return false;
        }
        VideoStreamDecoder::new(codec)
            .ok()
            .and_then(|d| d.hardware())
            .unwrap_or(hw_default)
    };
    let cap = |codec: StreamVideoCodec, ok: bool, ten_bit: bool| CodecCapability {
        supported: ok,
        hardware: probe_hw(codec, ok),
        max_width: if ok { 4096 } else { 0 },
        max_height: if ok { 2160 } else { 0 },
        ten_bit: ok && ten_bit,
    };
    MediaCodecSupport {
        h264: cap(StreamVideoCodec::H264, h264_ok, false),
        hevc: cap(StreamVideoCodec::Hevc, hevc_ok, cfg!(target_vendor = "apple")),
        vp9: cap(StreamVideoCodec::Vp9, vp9_ok, false),
        av1: cap(StreamVideoCodec::Av1, av1_ok, false),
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
    options: HostMediaOptions,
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
        Self {
            mixer: Arc::new(BrowserAudioMixer::new()),
            capabilities: OnceLock::new(),
            options,
        }
    }

    pub fn with_capabilities(caps: MediaCodecSupport, options: HostMediaOptions) -> Self {
        let cell = OnceLock::new();
        let _ = cell.set(caps);
        Self {
            mixer: Arc::new(BrowserAudioMixer::new()),
            capabilities: cell,
            options,
        }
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
