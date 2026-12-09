//! The cameras and microphones pages reach through `navigator.mediaDevices` (the runtime's
//! [`MediaDeviceHost`]), behind the per-site grant of [`crate::media_perm`].
//!
//! The OS devices are only ever opened or closed on the UI thread: a capture handle the runtime
//! opens or drops (from any thread) counts the device's users and, when the count leaves or
//! reaches zero, queues a [`CxMediaOp`] and signals the UI, whose next `Event::Signal` runs
//! [`BrowserMediaDeviceHost::apply_pending_cx_ops`]. The last user's drop therefore closes the
//! camera (its light goes off) and the microphone at once; the first opener's request picks the
//! device and format, later openers share it.
//!
//! Camera frames are packed into tight NV12 on the camera thread, into a 4-buffer pool the
//! renderer hands back, so a steady stream allocates nothing. Microphone audio becomes 48 kHz mono
//! in 20 ms chunks on the audio thread (allocation-free, through a bounded ring the UI side reads).
//! Where the OS has no voice processing (everything but Apple's), echo of what the browser plays is
//! removed in software: the mixer's render tap feeds `makepad_call`'s canceller at 16 kHz.
#![forbid(unsafe_code)]

use crate::media_perm::MediaPermStore;
use makepad_call::aec::{AecProcessor, RenderRefRing, AEC_BLOCK, AEC_SAMPLE_RATE};
use makepad_call::spsc::{spsc_ring, SpscConsumer, SpscProducer};
use makepad_web_media_host::audio_mixer::{AecRenderTap, BrowserAudioMixer, VoiceHandle};
use makepad_web_renderer::wt::rtc::{
    ActiveCaptureState, AudioCaptureHandle, AudioCaptureParams, CapturedAudioChunk, CapturedVideoFrame, LiveAudioOutputSink,
    MediaDeviceCapabilities, MediaDeviceHost, MediaDeviceKind, PermissionScope, RawMediaDeviceInfo, VideoCaptureHandle,
    VideoCaptureParams,
};
use makepad_web_rtc::yuv::{i420_to_nv12, make_cpu_nv12_surface, nv12_byte_len, pack_nv12_strided, yuy2_to_nv12, FramePool};
use makepad_widgets::makepad_platform::audio::{AudioBuffer, AudioDeviceDesc, AudioDeviceId, AudioDeviceType, AudioDevicesEvent, AudioInputOptions};
use makepad_widgets::makepad_platform::permission::{Permission, PermissionResult, PermissionStatus};
use makepad_widgets::makepad_platform::video::{CameraFrameLayout, CameraFrameRef, VideoFormat, VideoFormatId, VideoInputDesc, VideoInputId, VideoInputsEvent, VideoPixelFormat};
use makepad_widgets::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

/// 20 ms at 48 kHz: one Opus frame.
pub const MIC_CHUNK: usize = 960;
const MIC_RATE: u32 = 48_000;
/// The ring from the audio thread holds 1.28 s; a UI stall longer than that drops the oldest audio.
const MIC_RING_CHUNKS: usize = 64;
/// Chunks kept for capture handles that read late (another 1.28 s).
const MIC_KEEP_CHUNKS: usize = 64;
/// Apple's input unit cancels echo itself (VoiceProcessingIO); elsewhere the browser does it.
const OS_AEC: bool = cfg!(target_vendor = "apple");

/// What the UI thread must do to the OS devices. Each is a wake-up: the UI thread reconciles the
/// devices with the users' counts, whatever order the ops arrive in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CxMediaOp { StartVideo, StopVideo, StartAudio, StopAudio }

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

fn now_us() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

fn next_frame_id() -> u64 {
    // Apart from the media decoders' ids, which count from 1.
    static NEXT: AtomicU64 = AtomicU64::new(1 << 56);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The op queue and the UI wake-up, shared by the host and every handle.
struct Signals { ops: Sender<CxMediaOp>, wake: Arc<dyn Fn() + Send + Sync> }

impl Signals {
    fn send(&self, op: CxMediaOp) {
        let _ = self.ops.send(op);
        (self.wake)();
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum OsPermission { #[default] Unknown, Asked, Granted, Denied }

/// What the UI thread has opened, and what the OS said.
#[derive(Default)]
struct CxState {
    camera: Option<(VideoInputId, VideoFormatId)>,
    mic: Option<AudioDeviceId>,
    camera_permission: OsPermission,
    mic_permission: OsPermission,
}

#[derive(Default)]
struct Devices { video: Vec<VideoInputDesc>, video_listed: bool, audio: Vec<AudioDeviceDesc> }

/// The camera's users and its latest frame.
struct CameraHub {
    users: AtomicU32,
    seq: AtomicU64,
    latest: Mutex<Option<CapturedVideoFrame>>,
    want: Mutex<VideoCaptureParams>,
    /// Width, height and frame rate of the running format.
    settings: Mutex<(u32, u32, u32)>,
    pool: Arc<FramePool>,
    signals: Arc<Signals>,
}

impl CameraHub {
    /// Packs one camera frame into a pooled NV12 buffer; whether it became the latest.
    fn publish(&self, f: &CameraFrameRef<'_>) -> bool {
        let (w, h) = (f.width as u32 & !1, f.height as u32 & !1);
        let Some(len) = nv12_byte_len(w, h) else { return false };
        let mut buf = self.pool.take(len);
        let p = &f.planes;
        let packed = match f.layout {
            CameraFrameLayout::NV12 => pack_nv12_strided(p[0].bytes, p[0].row_stride, p[1].bytes, p[1].row_stride, w, h, &mut buf),
            CameraFrameLayout::I420 => i420_to_nv12(p[0].bytes, p[0].row_stride, p[1].bytes, p[1].row_stride, p[2].bytes, p[2].row_stride, w, h, &mut buf),
            CameraFrameLayout::YUY2 => yuy2_to_nv12(p[0].bytes, p[0].row_stride, w, h, &mut buf),
            CameraFrameLayout::Mjpeg | CameraFrameLayout::Unknown => false,
        };
        if !packed {
            self.pool.recycle(buf);
            return false;
        }
        let surface = make_cpu_nv12_surface(next_frame_id(), f.timestamp_ns as i64, w, h, buf, Some(self.pool.clone()));
        let old = lock(&self.latest).replace(CapturedVideoFrame { surface, timestamp_us: f.timestamp_ns / 1000 });
        self.seq.fetch_add(1, Ordering::AcqRel);
        drop(old);
        true
    }
}

/// One `getUserMedia` video track's hold on the camera.
struct CameraHandle { hub: Arc<CameraHub>, seen: AtomicU64, released: AtomicBool }

impl CameraHandle {
    fn release(&self) {
        if self.released.swap(true, Ordering::AcqRel) { return; }
        if self.hub.users.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.hub.signals.send(CxMediaOp::StopVideo);
        }
    }
}

impl VideoCaptureHandle for CameraHandle {
    fn actual_settings(&self) -> (u32, u32, u32) { *lock(&self.hub.settings) }
    fn poll_latest_frame(&self) -> Option<CapturedVideoFrame> {
        if self.released.load(Ordering::Acquire) { return None; }
        let seq = self.hub.seq.load(Ordering::Acquire);
        if self.seen.swap(seq, Ordering::AcqRel) == seq { return None; }
        lock(&self.hub.latest).clone()
    }
    /// The camera is shared by the page's tracks: constraints keep the running format.
    fn apply_constraints(&self, _params: &VideoCaptureParams) -> Result<(u32, u32, u32), String> { Ok(self.actual_settings()) }
    fn stop(&self) { self.release() }
}

impl Drop for CameraHandle {
    fn drop(&mut self) { self.release() }
}

#[derive(Clone, Copy)]
struct MicChunk { samples: [f32; MIC_CHUNK], t_us: u64 }

/// The UI side of the microphone: the ring from the audio thread and the recent chunks.
#[derive(Default)]
struct MicReader { ring: Option<SpscConsumer<MicChunk>>, recent: VecDeque<MicChunk>, base: u64 }

impl MicReader {
    fn pump(&mut self) {
        let Some(ring) = self.ring.as_mut() else { return };
        while let Some(c) = ring.pop() {
            self.recent.push_back(c);
            if self.recent.len() > MIC_KEEP_CHUNKS {
                self.recent.pop_front();
                self.base += 1;
            }
        }
    }
    fn end(&self) -> u64 { self.base + self.recent.len() as u64 }
}

struct MicHub {
    users: AtomicU32,
    want: Mutex<AudioCaptureParams>,
    reader: Mutex<MicReader>,
    /// The running capture cancels echo (in the OS or here).
    aec: AtomicBool,
    signals: Arc<Signals>,
}

/// One `getUserMedia` audio track's hold on the microphone; it reads every chunk from its open on.
struct MicHandle { hub: Arc<MicHub>, next: AtomicU64, released: AtomicBool }

impl MicHandle {
    fn release(&self) {
        if self.released.swap(true, Ordering::AcqRel) { return; }
        if self.hub.users.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.hub.signals.send(CxMediaOp::StopAudio);
        }
    }
}

impl AudioCaptureHandle for MicHandle {
    fn actual_settings(&self) -> (u32, u8, bool) { (MIC_RATE, 1, self.hub.aec.load(Ordering::Acquire)) }
    fn drain_chunks(&self, out: &mut Vec<CapturedAudioChunk>) {
        if self.released.load(Ordering::Acquire) { return; }
        let mut r = lock(&self.hub.reader);
        r.pump();
        let from = self.next.load(Ordering::Acquire).max(r.base);
        for c in r.recent.iter().skip((from - r.base) as usize) {
            out.push(CapturedAudioChunk { samples: c.samples.to_vec(), sample_rate: MIC_RATE, channels: 1, timestamp_us: c.t_us });
        }
        self.next.store(r.end(), Ordering::Release);
    }
    fn stop(&self) { self.release() }
}

impl Drop for MicHandle {
    fn drop(&mut self) { self.release() }
}

/// Box-filter decimation to a lower rate (the AEC's 16 kHz): averages the input samples behind
/// each output sample.
#[derive(Default)]
struct Decimator { phase: f64, acc: f32, n: u32 }

impl Decimator {
    fn push(&mut self, ratio: f64, x: f32, mut out: impl FnMut(f32)) {
        self.acc += x;
        self.n += 1;
        self.phase += ratio;
        if self.phase >= 1.0 {
            self.phase -= 1.0;
            out(self.acc / self.n as f32);
            (self.acc, self.n) = (0.0, 0);
        }
    }
}

/// Linear-interpolation resampling: `step` input samples per output sample.
#[derive(Default)]
struct Linear { t: f64, prev: f32 }

impl Linear {
    fn push(&mut self, step: f64, x: f32, mut out: impl FnMut(f32)) {
        while self.t < 1.0 {
            out(self.prev + (x - self.prev) * self.t as f32);
            self.t += step;
        }
        self.t -= 1.0;
        self.prev = x;
    }
}

/// The mixer's render tap: what the speakers play, as 16 kHz mono for the echo canceller.
struct AecTap { ring: Arc<RenderRefRing>, state: Mutex<Decimator> }

impl AecRenderTap for AecTap {
    fn push_render_stereo(&self, sample_rate: f64, left: &[f32], right: &[f32]) {
        let Ok(mut d) = self.state.try_lock() else { return };
        let ratio = AEC_SAMPLE_RATE as f64 / sample_rate.max(1000.0);
        let (mut buf, mut n) = ([0.0f32; 256], 0);
        for (l, r) in left.iter().zip(right) {
            d.push(ratio, (l + r) * 0.5, |y| { buf[n] = y; n += 1; });
            if n == buf.len() { self.ring.push_mono(&buf); n = 0; }
        }
        self.ring.push_mono(&buf[..n]);
    }
}

/// The echo canceller on the capture side.
struct MicAec { ring: Arc<RenderRefRing>, processor: Box<AecProcessor>, far: [f32; AEC_BLOCK], far_fill: usize, near: [f32; AEC_BLOCK], near_fill: usize, epoch: u64 }

impl MicAec {
    fn feed_render(&mut self) {
        // A backlog past the canceller's reach (or a reset) starts its echo path over.
        if self.ring.reset_epoch() != self.epoch || self.ring.available() > AEC_SAMPLE_RATE / 4 {
            self.epoch = self.ring.reset_epoch();
            self.ring.discard();
            self.processor.reset();
            self.far_fill = 0;
        }
        let mut scratch = [0.0f32; 256];
        loop {
            let n = self.ring.pop_into(&mut scratch);
            for &x in &scratch[..n] {
                self.far[self.far_fill] = x;
                self.far_fill += 1;
                if self.far_fill == AEC_BLOCK {
                    self.processor.feed_render(&self.far);
                    self.far_fill = 0;
                }
            }
            if n < scratch.len() { break; }
        }
    }
}

/// The audio thread's half of the microphone: to 48 kHz mono chunks, echo removed when asked.
struct MicPipe { out: SpscProducer<MicChunk>, chunk: MicChunk, fill: usize, aec: Option<MicAec>, down: Decimator, resample: Linear, up_prev: f32 }

impl MicPipe {
    fn emit(&mut self, y: f32) {
        if self.fill == 0 { self.chunk.t_us = now_us(); }
        self.chunk.samples[self.fill] = y;
        self.fill += 1;
        if self.fill == MIC_CHUNK {
            // A full ring (the UI stalled for over a second) loses this chunk, not the capture.
            let _ = self.out.push(self.chunk);
            self.fill = 0;
        }
    }

    fn push(&mut self, rate: f64, buf: &AudioBuffer) {
        let channels = buf.channel_count().max(1);
        let rate = rate.max(1000.0);
        for i in 0..buf.frame_count() {
            let x = (0..buf.channel_count()).map(|c| buf.channel(c)[i]).sum::<f32>() / channels as f32;
            if self.aec.is_none() {
                if (rate - MIC_RATE as f64).abs() < 1.0 {
                    self.emit(x);
                } else {
                    let mut resample = std::mem::take(&mut self.resample);
                    resample.push(rate / MIC_RATE as f64, x, |y| self.emit(y));
                    self.resample = resample;
                }
                continue;
            }
            let mut down = std::mem::take(&mut self.down);
            down.push(AEC_SAMPLE_RATE as f64 / rate, x, |y| self.near_sample(y));
            self.down = down;
        }
    }

    /// One 16 kHz capture sample: a full block runs the canceller and comes out at 48 kHz.
    fn near_sample(&mut self, y: f32) {
        let Some(aec) = self.aec.as_mut() else { return };
        aec.near[aec.near_fill] = y;
        aec.near_fill += 1;
        if aec.near_fill < AEC_BLOCK { return; }
        aec.near_fill = 0;
        aec.feed_render();
        aec.processor.process_capture(&mut aec.near);
        let block = aec.near;
        for s in block {
            let prev = self.up_prev;
            for k in 1..=3 { self.emit(prev + (s - prev) * k as f32 / 3.0); }
            self.up_prev = s;
        }
    }
}

/// The browser's [`MediaDeviceHost`]: one per profile, shared by every tab.
pub struct BrowserMediaDeviceHost {
    perms: Arc<MediaPermStore>,
    devices: Mutex<Devices>,
    ops: Mutex<Receiver<CxMediaOp>>,
    camera: Arc<CameraHub>,
    mic: Arc<MicHub>,
    mixer: Option<Arc<BrowserAudioMixer>>,
    render_ring: Arc<RenderRefRing>,
    cx_state: Mutex<CxState>,
}

impl BrowserMediaDeviceHost {
    pub fn new(perms: Arc<MediaPermStore>, mixer: Option<Arc<BrowserAudioMixer>>, wake: Arc<dyn Fn() + Send + Sync>) -> Arc<Self> {
        let (tx, rx) = channel();
        let signals = Arc::new(Signals { ops: tx, wake });
        let camera = Arc::new(CameraHub {
            users: AtomicU32::new(0), seq: AtomicU64::new(0), latest: Mutex::new(None),
            want: Mutex::new(VideoCaptureParams::default()), settings: Mutex::new((1280, 720, 30)),
            pool: FramePool::new(), signals: signals.clone(),
        });
        let mic = Arc::new(MicHub {
            users: AtomicU32::new(0), want: Mutex::new(AudioCaptureParams::default()),
            reader: Mutex::new(MicReader::default()), aec: AtomicBool::new(false), signals,
        });
        Arc::new(Self {
            perms, devices: Mutex::default(), ops: Mutex::new(rx), camera, mic, mixer,
            render_ring: RenderRefRing::new(), cx_state: Mutex::default(),
        })
    }

    /// The ops queued since the last call (the UI thread's work list).
    pub fn take_ops(&self) -> Vec<CxMediaOp> { lock(&self.ops).try_iter().collect() }

    /// The OS camera list arrived; whether it differs from the last one (pages hear `devicechange`).
    pub fn on_video_inputs(&self, ev: &VideoInputsEvent) -> bool {
        let mut d = lock(&self.devices);
        let key = |v: &[VideoInputDesc]| v.iter().map(|x| (x.input_id, x.name.clone())).collect::<Vec<_>>();
        let changed = d.video_listed && key(&d.video) != key(&ev.descs);
        (d.video, d.video_listed) = (ev.descs.clone(), true);
        changed
    }

    /// The OS audio devices arrived; whether they differ from the last ones. A loopback device
    /// (what the machine plays) is never a microphone to a page.
    pub fn on_audio_devices(&self, ev: &AudioDevicesEvent) -> bool {
        let audio: Vec<AudioDeviceDesc> = ev.descs.iter().filter(|d| d.device_type != AudioDeviceType::Loopback).cloned().collect();
        let key = |v: &[AudioDeviceDesc]| v.iter().map(|x| (x.device_id, x.device_type, x.name.clone())).collect::<Vec<_>>();
        let mut d = lock(&self.devices);
        let changed = !d.audio.is_empty() && key(&d.audio) != key(&audio);
        d.audio = audio;
        changed
    }

    /// The OS answered a camera or microphone permission request.
    pub fn on_permission(&self, r: &PermissionResult) {
        let status = if r.status == PermissionStatus::Granted { OsPermission::Granted } else { OsPermission::Denied };
        let mut s = lock(&self.cx_state);
        match r.permission {
            Permission::Camera => s.camera_permission = status,
            Permission::AudioInput => s.mic_permission = status,
            _ => {}
        }
        if status == OsPermission::Denied {
            log!("browser: the system refused {:?} access; pages get nothing from it", r.permission);
        }
    }

    /// Opens and closes the OS devices to match their users. UI thread only.
    pub fn apply_pending_cx_ops(&self, cx: &mut Cx) {
        let _ = self.take_ops();
        let mut s = lock(&self.cx_state);
        self.sync_camera(cx, &mut s);
        self.sync_mic(cx, &mut s);
    }

    fn sync_camera(&self, cx: &mut Cx, s: &mut CxState) {
        let wanted = self.camera.users.load(Ordering::Acquire) > 0 && s.camera_permission != OsPermission::Denied;
        if !wanted {
            if s.camera.take().is_some() {
                cx.camera_frame_input(0, |_| {});
                cx.use_video_input(&[]);
                *lock(&self.camera.latest) = None;
                log!("browser: camera closed");
            }
            return;
        }
        if s.camera.is_some() { return; }
        match s.camera_permission {
            OsPermission::Unknown => {
                // The answer arrives as `Event::PermissionResult`; 0 means this app may not ask.
                let asked = cx.request_permission(Permission::Camera) != 0;
                s.camera_permission = if asked { OsPermission::Asked } else { OsPermission::Denied };
                return;
            }
            OsPermission::Asked | OsPermission::Denied => return,
            OsPermission::Granted => {}
        }
        let mut d = lock(&self.devices);
        if !d.video_listed {
            match cx.video_inputs() {
                Some(list) => (d.video, d.video_listed) = (list, true),
                None => return cx.use_video_input(&[]),
            }
        }
        let want = lock(&self.camera.want).clone();
        let Some((input, format)) = pick_camera(&d.video, &want) else {
            log!("browser: a page asked for the camera but none can be read");
            return;
        };
        *lock(&self.camera.settings) = (format.width as u32 & !1, format.height as u32 & !1, format.frame_rate.map_or(30, |r| r.round() as u32));
        let (hub, wake) = (self.camera.clone(), self.camera.signals.wake.clone());
        cx.camera_frame_input(0, move |frame: CameraFrameRef<'_>| if hub.publish(&frame) { wake() });
        cx.use_video_input(&[(input, format.format_id)]);
        s.camera = Some((input, format.format_id));
        log!("browser: camera open at {}x{}", format.width, format.height);
    }

    fn sync_mic(&self, cx: &mut Cx, s: &mut CxState) {
        let wanted = self.mic.users.load(Ordering::Acquire) > 0 && s.mic_permission != OsPermission::Denied;
        if !wanted {
            if s.mic.take().is_some() {
                cx.use_audio_inputs(&[]);
                cx.audio_input(0, |_, _| {});
                if let Some(mixer) = &self.mixer { mixer.set_aec_render_tap(None); }
                let mut r = lock(&self.mic.reader);
                (r.ring, r.base) = (None, r.end());
                r.recent.clear();
                drop(r);
                log!("browser: microphone closed");
            }
            return;
        }
        if s.mic.is_some() { return; }
        if s.mic_permission == OsPermission::Unknown {
            // Capture starts at once (as the platforms grant microphones); a refusal stops it.
            let asked = cx.request_permission(Permission::AudioInput) != 0;
            s.mic_permission = if asked { OsPermission::Asked } else { OsPermission::Denied };
        }
        if s.mic_permission == OsPermission::Denied { return; }
        let want = lock(&self.mic.want).clone();
        let Some(device) = pick_mic(&lock(&self.devices).audio, &want) else { return };
        let soft_aec = want.echo_cancellation && !OS_AEC && self.mixer.is_some();
        let (tx, rx) = spsc_ring(MIC_RING_CHUNKS);
        // Chunk numbers run on across restarts, so a waiting handle reads the new capture.
        lock(&self.mic.reader).ring = Some(rx);
        let aec = soft_aec.then(|| {
            self.render_ring.request_reset();
            MicAec {
                ring: self.render_ring.clone(), processor: Box::new(AecProcessor::new()), far: [0.0; AEC_BLOCK], far_fill: 0,
                near: [0.0; AEC_BLOCK], near_fill: 0, epoch: u64::MAX,
            }
        });
        if let (true, Some(mixer)) = (soft_aec, &self.mixer) {
            mixer.set_aec_render_tap(Some(Arc::new(AecTap { ring: self.render_ring.clone(), state: Mutex::default() })));
        }
        let mut pipe = MicPipe {
            out: tx, chunk: MicChunk { samples: [0.0; MIC_CHUNK], t_us: 0 }, fill: 0, aec,
            down: Decimator::default(), resample: Linear::default(), up_prev: 0.0,
        };
        // No wake per buffer: the page's session reads the microphone on its live-capture tick.
        cx.audio_input(0, move |info, buf| pipe.push(info.sample_rate, buf));
        cx.use_audio_inputs_with_options(&[device], AudioInputOptions { echo_cancellation: want.echo_cancellation && OS_AEC });
        self.mic.aec.store(want.echo_cancellation, Ordering::Release);
        s.mic = Some(device);
        log!("browser: microphone open (echo cancellation: {})", if !want.echo_cancellation { "off" } else if OS_AEC { "system" } else { "browser" });
    }
}

fn video_raw_id(id: VideoInputId) -> String { format!("video:{}", id.0 .0) }
fn audio_raw_id(id: AudioDeviceId) -> String { format!("audio:{}", id.0 .0) }

/// The camera named by `want` (else the first) in its readable format closest to the ideal size,
/// NV12 before I420 before YUY2 (MJPEG is never packed here).
fn pick_camera(descs: &[VideoInputDesc], want: &VideoCaptureParams) -> Option<(VideoInputId, VideoFormat)> {
    let desc = want.raw_device_id.as_ref()
        .and_then(|raw| descs.iter().find(|d| video_raw_id(d.input_id) == *raw))
        .or_else(|| descs.first())?;
    let fits = |f: &&VideoFormat| {
        let (w, h) = (f.width as u32, f.height as u32);
        w >= 2 && h >= 2 && want.min_width.is_none_or(|m| w >= m) && want.max_width.is_none_or(|m| w <= m)
            && want.min_height.is_none_or(|m| h >= m) && want.max_height.is_none_or(|m| h <= m)
    };
    let rank = |p: VideoPixelFormat| match p { VideoPixelFormat::NV12 => 0, VideoPixelFormat::YUV420 => 1, VideoPixelFormat::YUY2 => 2, _ => 9 };
    let format = desc.formats.iter().filter(|f| rank(f.pixel_format) < 9).filter(fits).min_by_key(|f| {
        let size = (f.width as i64 - want.ideal_width as i64).abs() + (f.height as i64 - want.ideal_height as i64).abs();
        let slow = f.frame_rate.is_some_and(|r| r + 0.5 < want.ideal_fps as f64);
        (slow, size, rank(f.pixel_format))
    })?;
    Some((desc.input_id, *format))
}

/// The microphone named by `want`, else the default input. Never a loopback (filtered on arrival).
fn pick_mic(descs: &[AudioDeviceDesc], want: &AudioCaptureParams) -> Option<AudioDeviceId> {
    let inputs = || descs.iter().filter(|d| d.device_type == AudioDeviceType::Input);
    want.raw_device_id.as_ref().and_then(|raw| inputs().find(|d| audio_raw_id(d.device_id) == *raw))
        .or_else(|| inputs().find(|d| d.is_default && !d.has_failed))
        .or_else(|| inputs().find(|d| !d.has_failed))
        .map(|d| d.device_id)
}

/// A remote WebRTC audio track, played through the browser's mixer.
struct RemoteVoice { voice: VoiceHandle, generation: u64, pts_ns: AtomicI64, gain: Mutex<(f32, bool)> }

impl LiveAudioOutputSink for RemoteVoice {
    fn push_pcm_48k_stereo(&self, interleaved: &[f32]) {
        let pts = self.pts_ns.fetch_add((interleaved.len() / 2) as i64 * 1_000_000_000 / MIC_RATE as i64, Ordering::AcqRel);
        // Audio past the voice's 680 ms ring is late already: it is dropped, the call goes on.
        self.voice.voice().push_interleaved_48k_stereo(self.generation, pts, interleaved);
    }
    fn set_volume(&self, gain: f32) {
        let mut g = lock(&self.gain);
        g.0 = gain;
        self.voice.voice().set_playback_state(true, g.0, g.1, 1.0);
    }
    fn set_muted(&self, muted: bool) {
        let mut g = lock(&self.gain);
        g.1 = muted;
        self.voice.voice().set_playback_state(true, g.0, g.1, 1.0);
    }
}

impl MediaDeviceHost for BrowserMediaDeviceHost {
    fn enumerate_raw_devices(&self) -> Vec<RawMediaDeviceInfo> {
        let d = lock(&self.devices);
        let mut out = Vec::new();
        for (i, v) in d.video.iter().enumerate() {
            let max = |key: fn(&VideoFormat) -> u32| v.formats.iter().map(key).max().unwrap_or(0);
            let capabilities = MediaDeviceCapabilities {
                max_width: max(|f| f.width as u32), max_height: max(|f| f.height as u32),
                max_fps: max(|f| f.frame_rate.map_or(0, |r| r.round() as u32)), ..MediaDeviceCapabilities::default()
            };
            let id = video_raw_id(v.input_id);
            out.push(RawMediaDeviceInfo { raw_group_id: id.clone(), raw_device_id: id, kind: MediaDeviceKind::VideoInput, label: v.name.clone(), is_default: i == 0, capabilities });
        }
        for a in &d.audio {
            let kind = match a.device_type {
                AudioDeviceType::Input => MediaDeviceKind::AudioInput,
                AudioDeviceType::Output => MediaDeviceKind::AudioOutput,
                AudioDeviceType::Loopback => continue,
            };
            let capabilities = MediaDeviceCapabilities {
                sample_rate: MIC_RATE, channel_count: a.channel_count.clamp(1, 2) as u8,
                echo_cancellation: kind == MediaDeviceKind::AudioInput, ..MediaDeviceCapabilities::default()
            };
            let id = audio_raw_id(a.device_id);
            out.push(RawMediaDeviceInfo { raw_group_id: id.clone(), raw_device_id: id, kind, label: a.name.clone(), is_default: a.is_default, capabilities });
        }
        out
    }

    fn cached_permission(&self, origin: &str, kind: MediaDeviceKind) -> Option<PermissionScope> { self.perms.get(origin, kind) }

    fn set_origin_permission(&self, origin: &str, kind: MediaDeviceKind, scope: PermissionScope) { self.perms.set(origin, kind, scope) }

    fn open_video_capture(&self, params: &VideoCaptureParams, _wake: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn VideoCaptureHandle>, String> {
        let hub = &self.camera;
        if hub.users.fetch_add(1, Ordering::AcqRel) == 0 {
            *lock(&hub.want) = params.clone();
            *lock(&hub.settings) = (params.ideal_width, params.ideal_height, params.ideal_fps);
            hub.signals.send(CxMediaOp::StartVideo);
        }
        Ok(Box::new(CameraHandle { hub: hub.clone(), seen: AtomicU64::new(hub.seq.load(Ordering::Acquire)), released: AtomicBool::new(false) }))
    }

    fn open_audio_capture(&self, params: &AudioCaptureParams, _wake: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn AudioCaptureHandle>, String> {
        let hub = &self.mic;
        if hub.users.fetch_add(1, Ordering::AcqRel) == 0 {
            *lock(&hub.want) = params.clone();
            hub.aec.store(params.echo_cancellation, Ordering::Release);
            hub.signals.send(CxMediaOp::StartAudio);
        }
        let next = lock(&hub.reader).end();
        Ok(Box::new(MicHandle { hub: hub.clone(), next: AtomicU64::new(next), released: AtomicBool::new(false) }))
    }

    fn open_audio_output(&self) -> Option<Box<dyn LiveAudioOutputSink>> {
        let voice = self.mixer.as_ref()?.allocate_voice()?;
        let generation = voice.voice().generation();
        voice.voice().set_playback_state(true, 1.0, false, 1.0);
        Some(Box::new(RemoteVoice { voice, generation, pts_ns: AtomicI64::new(0), gain: Mutex::new((1.0, false)) }))
    }

    /// The tab's own `MediaCaptureStateChanged` event drives the chrome; nothing to do here.
    fn on_capture_state_changed(&self, _state: ActiveCaptureState) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_widgets::makepad_live_id::LiveId;

    fn host() -> Arc<BrowserMediaDeviceHost> {
        BrowserMediaDeviceHost::new(Arc::new(MediaPermStore::load(None)), None, Arc::new(|| {}))
    }

    #[test]
    fn audio_device_filter_never_exposes_loopback() {
        let host = host();
        let desc = |n: u64, device_type, name: &str| AudioDeviceDesc {
            device_id: AudioDeviceId(LiveId(n)), device_type, is_default: true, has_failed: false, channel_count: 2, name: name.into(),
        };
        host.on_audio_devices(&AudioDevicesEvent { descs: vec![
            desc(1, AudioDeviceType::Input, "Mic"), desc(2, AudioDeviceType::Output, "Speakers"), desc(3, AudioDeviceType::Loopback, "System audio"),
        ]});
        let raw = host.enumerate_raw_devices();
        assert_eq!(raw.iter().map(|d| (d.kind, d.label.as_str())).collect::<Vec<_>>(),
            [(MediaDeviceKind::AudioInput, "Mic"), (MediaDeviceKind::AudioOutput, "Speakers")], "no loopback, ever");
        let want = AudioCaptureParams { raw_device_id: Some("audio:3".into()), ..AudioCaptureParams::default() };
        assert_eq!(pick_mic(&lock(&host.devices).audio, &want), Some(AudioDeviceId(LiveId(1))), "a loopback id falls back to the microphone");
    }

    #[test]
    fn capture_refcount_zero_emits_cx_stop_op() {
        let host = host();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let first = host.open_video_capture(&VideoCaptureParams::default(), wake.clone()).unwrap();
        let second = host.open_video_capture(&VideoCaptureParams::default(), wake.clone()).unwrap();
        assert_eq!(host.take_ops(), [CxMediaOp::StartVideo], "two users open the camera once");
        first.stop();
        drop(first);
        assert_eq!(host.take_ops(), [], "a stop and the drop that follows count once; one user is left");
        let worker = std::thread::spawn(move || drop(second));
        worker.join().unwrap();
        assert_eq!(host.take_ops(), [CxMediaOp::StopVideo], "the last user's drop, on any thread, closes the camera");

        let mic = host.open_audio_capture(&AudioCaptureParams::default(), wake.clone()).unwrap();
        assert_eq!((host.take_ops(), mic.actual_settings()), (vec![CxMediaOp::StartAudio], (48_000, 1, true)));
        drop(mic);
        assert_eq!(host.take_ops(), [CxMediaOp::StopAudio]);

        // The microphone pipe: 44.1 kHz stereo in, 48 kHz mono 20 ms chunks out, read by every handle.
        let (tx, rx) = spsc_ring(MIC_RING_CHUNKS);
        *lock(&host.mic.reader) = MicReader { ring: Some(rx), ..MicReader::default() };
        let mut pipe = MicPipe { out: tx, chunk: MicChunk { samples: [0.0; MIC_CHUNK], t_us: 0 }, fill: 0, aec: None, down: Decimator::default(), resample: Linear::default(), up_prev: 0.0 };
        let (a, b) = (host.open_audio_capture(&AudioCaptureParams::default(), wake.clone()).unwrap(), host.open_audio_capture(&AudioCaptureParams::default(), wake).unwrap());
        pipe.push(44_100.0, &AudioBuffer::from_data(vec![0.5; 2 * 2205], 2));
        let (mut got_a, mut got_b) = (Vec::new(), Vec::new());
        a.drain_chunks(&mut got_a);
        b.drain_chunks(&mut got_b);
        assert_eq!((got_a.len(), got_b.len()), (2, 2), "50 ms at 44.1 kHz makes two whole 20 ms chunks for each track");
        assert!(got_a[1].samples.len() == MIC_CHUNK && got_a[1].samples.iter().all(|s| (s - 0.5).abs() < 1e-5), "downmixed, resampled audio");
        a.drain_chunks(&mut got_a);
        assert_eq!(got_a.len(), 2, "a chunk is read once per track");
    }

    #[test]
    fn camera_frames_pack_to_pooled_nv12_and_pick_the_ideal_format() {
        let host = host();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let handle = host.open_video_capture(&VideoCaptureParams::default(), wake).unwrap();
        assert!(handle.poll_latest_frame().is_none(), "no frame before the camera delivers one");
        // A 4x2 YUY2 frame with a 2-byte row pad.
        let yuy2 = [10u8, 100, 20, 200, 30, 110, 40, 210, 0, 0, 50, 120, 60, 220, 70, 130, 80, 230, 0, 0];
        let mut frame = CameraFrameRef::empty();
        (frame.width, frame.height, frame.layout, frame.plane_count, frame.timestamp_ns) = (4, 2, CameraFrameLayout::YUY2, 1, 5_000);
        frame.planes[0] = makepad_widgets::makepad_platform::video::CameraFramePlaneRef { bytes: &yuy2, row_stride: 10, pixel_stride: 2 };
        assert!(host.camera.publish(&frame));
        let got = handle.poll_latest_frame().expect("the published frame");
        assert_eq!((got.surface.width, got.surface.height, got.timestamp_us), (4, 2, 5));
        match &got.surface.backing {
            makepad_web_renderer::wt::media::VideoFrameBacking::CpuBytes(bytes) => assert_eq!(&bytes[..8], &[10, 20, 30, 40, 50, 60, 70, 80], "luma packed tight"),
            _ => panic!("CPU NV12 expected"),
        }
        assert!(handle.poll_latest_frame().is_none(), "a frame is handed out once");
        drop(got);
        *lock(&host.camera.latest) = None;
        assert_eq!(host.camera.pool.spare_count(), 1, "the dropped frame's buffer returns to the pool");

        let fmt = |id: u64, width, height, pixel_format| VideoFormat { format_id: VideoFormatId(LiveId(id)), width, height, frame_rate: Some(30.0), pixel_format };
        let cams = [VideoInputDesc { input_id: VideoInputId(LiveId(7)), name: "Cam".into(), sensor_orientation: 0, formats: vec![
            fmt(1, 1920, 1080, VideoPixelFormat::NV12), fmt(2, 1280, 720, VideoPixelFormat::MJPEG),
            fmt(3, 1280, 720, VideoPixelFormat::YUY2), fmt(4, 1280, 720, VideoPixelFormat::NV12),
        ]}];
        let pick = pick_camera(&cams, &VideoCaptureParams::default()).unwrap();
        assert_eq!(pick.1.format_id, VideoFormatId(LiveId(4)), "the ideal size, NV12 first, never MJPEG");
        let narrow = VideoCaptureParams { max_width: Some(1000), ..VideoCaptureParams::default() };
        assert!(pick_camera(&cams, &narrow).is_none(), "constraints no format meets give no camera");
    }
}
