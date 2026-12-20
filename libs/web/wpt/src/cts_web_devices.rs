//! The camera and microphone `getUserMedia` finds on a CTS page: moving bars and a 440 Hz tone, in
//! real time.

use makepad_web_rtc::yuv::{make_cpu_nv12_surface, synthetic_nv12};
use makepad_web_types::rtc::{
    ActiveCaptureState, AudioCaptureHandle, AudioCaptureParams, CapturedAudioChunk, CapturedVideoFrame, DisplayCapture, LiveAudioOutputSink,
    MediaDeviceCapabilities, MediaDeviceError, MediaDeviceHost, MediaDeviceKind, PermissionScope, RawMediaDeviceInfo, VideoCaptureHandle,
    VideoCaptureParams,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const FPS: u32 = 30;
const SAMPLE_RATE: u32 = 48_000;
/// 10 ms.
const CHUNK: u64 = 480;

/// Units of `per_second` since `start` that `taken` has not counted yet.
fn due(start: Instant, per_second: u64, taken: &AtomicU64) -> std::ops::Range<u64> {
    let now = (start.elapsed().as_nanos() * u128::from(per_second) / 1_000_000_000) as u64 + 1;
    taken.swap(now, Ordering::Relaxed).min(now)..now
}

struct Camera { start: Instant, frames: AtomicU64, size: Mutex<(u32, u32)>, stopped: AtomicBool }

impl Camera {
    fn new(params: &VideoCaptureParams) -> Self {
        Self { start: Instant::now(), frames: AtomicU64::new(0), size: Mutex::new(Self::size(params)), stopped: AtomicBool::new(false) }
    }

    fn size(p: &VideoCaptureParams) -> (u32, u32) {
        let fit = |ideal: u32, own: u32, min: Option<u32>, max: Option<u32>| ideal.min(own).max(min.unwrap_or(2)).min(max.unwrap_or(u32::MAX)).max(2) & !1;
        (fit(p.ideal_width, 640, p.min_width, p.max_width), fit(p.ideal_height, 480, p.min_height, p.max_height))
    }
}

impl VideoCaptureHandle for Camera {
    fn actual_settings(&self) -> (u32, u32, u32) {
        let (w, h) = *self.size.lock().unwrap_or_else(|e| e.into_inner());
        (w, h, FPS)
    }
    fn poll_latest_frame(&self) -> Option<CapturedVideoFrame> {
        if self.stopped.load(Ordering::Acquire) { return None; }
        let frame = due(self.start, u64::from(FPS), &self.frames).last()?;
        let (w, h, _) = self.actual_settings();
        let us = frame * 1_000_000 / u64::from(FPS);
        Some(CapturedVideoFrame { surface: make_cpu_nv12_surface(frame + 1, us as i64 * 1_000, w, h, synthetic_nv12(w, h, frame as u32)?, None), timestamp_us: us })
    }
    fn apply_constraints(&self, params: &VideoCaptureParams) -> Result<(u32, u32, u32), String> {
        *self.size.lock().unwrap_or_else(|e| e.into_inner()) = Self::size(params);
        Ok(self.actual_settings())
    }
    fn stop(&self) { self.stopped.store(true, Ordering::Release); }
}

struct Microphone { start: Instant, chunks: AtomicU64, stopped: AtomicBool }

impl Microphone {
    fn new() -> Self { Self { start: Instant::now(), chunks: AtomicU64::new(0), stopped: AtomicBool::new(false) } }
}

impl AudioCaptureHandle for Microphone {
    fn actual_settings(&self) -> (u32, u8, bool) { (SAMPLE_RATE, 1, true) }
    fn drain_chunks(&self, out: &mut Vec<CapturedAudioChunk>) {
        if self.stopped.load(Ordering::Acquire) { return; }
        out.extend(due(self.start, u64::from(SAMPLE_RATE) / CHUNK, &self.chunks).map(|chunk| CapturedAudioChunk {
            samples: (chunk * CHUNK..(chunk + 1) * CHUNK)
                .map(|i| ((i * 440 % u64::from(SAMPLE_RATE)) as f32 / SAMPLE_RATE as f32 * std::f32::consts::TAU).sin() * 0.25).collect(),
            sample_rate: SAMPLE_RATE, channels: 1, timestamp_us: chunk * 10_000,
        }));
    }
    fn stop(&self) { self.stopped.store(true, Ordering::Release); }
}

/// The devices, and what the page's `testdriver` decided on their use.
#[derive(Default)]
pub struct FakeDevices { decided: Mutex<HashMap<MediaDeviceKind, bool>> }

impl FakeDevices {
    /// The device a permission name stands for.
    pub fn kind_of(permission: &str) -> Option<MediaDeviceKind> {
        match permission {
            "camera" => Some(MediaDeviceKind::VideoInput),
            "microphone" => Some(MediaDeviceKind::AudioInput),
            _ => None,
        }
    }

    fn decided(&self) -> std::sync::MutexGuard<'_, HashMap<MediaDeviceKind, bool>> { self.decided.lock().unwrap_or_else(|e| e.into_inner()) }

    pub fn decide(&self, kind: MediaDeviceKind, granted: Option<bool>) {
        match granted {
            Some(granted) => { self.decided().insert(kind, granted); }
            None => { self.decided().remove(&kind); }
        }
    }

    pub fn forget_decisions(&self) { self.decided().clear(); }
}

impl MediaDeviceHost for FakeDevices {
    fn enumerate_raw_devices(&self) -> Vec<RawMediaDeviceInfo> {
        let device = |id: &str, kind, label: &str| RawMediaDeviceInfo {
            raw_device_id: id.into(), raw_group_id: "fake".into(), kind, label: label.into(), is_default: true,
            capabilities: MediaDeviceCapabilities {
                min_width: 2, max_width: 1920, min_height: 2, max_height: 1080, max_fps: FPS, sample_rate: SAMPLE_RATE, channel_count: 1, echo_cancellation: true,
            },
        };
        vec![device("camera", MediaDeviceKind::VideoInput, "Fake camera"), device("microphone", MediaDeviceKind::AudioInput, "Fake microphone")]
    }
    fn cached_permission(&self, _: &str, kind: MediaDeviceKind) -> Option<PermissionScope> {
        // Asked for the screen, the user picks one.
        let decided = self.decided().get(&kind).copied().or((kind == MediaDeviceKind::Display).then_some(true));
        decided.map(|granted| if granted { PermissionScope::AllowOrigin } else { PermissionScope::Denied })
    }
    fn set_origin_permission(&self, _: &str, kind: MediaDeviceKind, scope: PermissionScope) {
        if scope != PermissionScope::AllowOnce { self.decide(kind, Some(scope.is_granted())); }
    }
    fn open_video_capture(&self, params: &VideoCaptureParams, _: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn VideoCaptureHandle>, String> {
        Ok(Box::new(Camera::new(params)))
    }
    fn open_audio_capture(&self, _: &AudioCaptureParams, _: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn AudioCaptureHandle>, String> {
        Ok(Box::new(Microphone::new()))
    }
    fn open_display_capture(&self, video: &VideoCaptureParams, audio: Option<&AudioCaptureParams>, _: Arc<dyn Fn() + Send + Sync>)
        -> Result<DisplayCapture, MediaDeviceError> {
        Ok(DisplayCapture { video: Box::new(Camera::new(video)), audio: audio.map(|_| Box::new(Microphone::new()) as Box<dyn AudioCaptureHandle>) })
    }
    fn open_audio_output(&self) -> Option<Box<dyn LiveAudioOutputSink>> { None }
    fn on_capture_state_changed(&self, _: ActiveCaptureState) {}
}
