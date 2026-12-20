#![forbid(unsafe_code)]

//! Each grant is for a single host-verified source generation. Replacing a
//! document or changing protection requires a new grant, never a reset.

use crate::audio_mixer::monotonic_now_ns;
use makepad_lock_free::{ring, Consumer, Producer, Slot};
use makepad_web_types::ai::{AudioTapChunk, AudioTapFormat, TapLeaseStamp, VideoTapPacket};
use makepad_web_types::media::VideoFrameSurface;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// Identity from the host's source registry, independent of the requested grant.
/// A source that becomes protected must be revoked before submitting new data.
#[derive(Clone, Debug)]
pub struct AiMediaSource {
    pub context_id: u64,
    pub tab_id: u64,
    pub frame_id: u64,
    pub origin: String,
    pub doc_incarnation: u64,
    pub source_gen: u64,
    pub protected_eme: bool,
    pub cors_tainted: bool,
    pub private_sign_in: bool,
}

impl AiMediaSource {
    pub fn permits(&self, stamp: &TapLeaseStamp) -> bool {
        !self.protected_eme && !self.cors_tainted && !self.private_sign_in
            && self.context_id == stamp.context_id && self.tab_id == stamp.tab_id
            && self.frame_id == stamp.frame_id && self.doc_incarnation == stamp.doc_incarnation
            && self.source_gen == stamp.source_gen && self.origin == stamp.origin
            && !self.origin.is_empty() && self.origin != "null"
    }
}

/// One-way cancellation prevents old data becoming visible after navigation
/// or a seek. The stamp keeps the host's deadline in its original clock domain.
pub struct AiTapGate {
    stamp: Arc<TapLeaseStamp>,
    revoked: AtomicBool,
    active_doc: AtomicU64,
    active_source: AtomicU64,
    deadline_ms: u64,
    video_bound: AtomicBool,
    mailbox: Slot<[Option<VideoFrameSurface>; 2]>,
    dropped_blocks: AtomicU64,
}

impl AiTapGate {
    /// For grants minted against the mixer's monotonic epoch.
    pub fn new(stamp: TapLeaseStamp) -> Arc<Self> {
        monotonic_now_ns();
        let deadline = stamp.grant_expiry_ms;
        Self::with_deadline(stamp, deadline)
    }

    /// The capability broker may have an independent monotonic epoch.
    /// Sample it once after the mixer clock so translation cannot extend a grant.
    pub fn from_broker(stamp: TapLeaseStamp, now_ms: impl FnOnce() -> u64) -> Arc<Self> {
        let local = monotonic_now_ns() / 1_000_000;
        let remaining = stamp.grant_expiry_ms.saturating_sub(now_ms());
        Self::with_deadline(stamp, local.saturating_add(remaining))
    }

    fn with_deadline(stamp: TapLeaseStamp, deadline_ms: u64) -> Arc<Self> {
        Arc::new(Self {
            deadline_ms,
            revoked: AtomicBool::new(false),
            active_doc: AtomicU64::new(stamp.doc_incarnation),
            active_source: AtomicU64::new(stamp.source_gen),
            stamp: Arc::new(stamp),
            video_bound: AtomicBool::new(false),
            mailbox: Slot::new(Some([None, None])),
            dropped_blocks: AtomicU64::new(0),
        })
    }

    pub fn stamp(&self) -> &TapLeaseStamp { &self.stamp }

    pub fn dropped_blocks(&self) -> u64 { self.dropped_blocks.load(Ordering::Relaxed) }

    pub fn set_active(&self, doc_incarnation: u64, source_gen: u64) {
        if doc_incarnation != self.stamp.doc_incarnation || source_gen != self.stamp.source_gen {
            self.revoke();
        }
        self.active_doc.store(doc_incarnation, Ordering::Release);
        self.active_source.store(source_gen, Ordering::Release);
    }

    /// The callback never drains the mailbox or drops any owning data.
    pub fn is_live_rt(&self) -> bool {
        !self.revoked.load(Ordering::Acquire)
            && self.active_doc.load(Ordering::Acquire) == self.stamp.doc_incarnation
            && self.active_source.load(Ordering::Acquire) == self.stamp.source_gen
            && monotonic_now_ns() / 1_000_000 < self.deadline_ms
    }

    pub fn is_live(&self) -> bool {
        if self.is_live_rt() { return true; }
        self.revoke();
        false
    }

    /// No waiting for a producer. A racing slot owner rechecks after it
    /// leaves, and drains on our behalf. Destructors run outside the slot.
    pub fn revoke(&self) {
        self.revoked.store(true, Ordering::SeqCst);
        self.clear_video();
    }

    fn clear_video(&self) {
        drop(self.mailbox.with(|slots| std::mem::take(slots)));
    }

    fn after_access(&self) -> bool {
        if self.revoked.load(Ordering::SeqCst) {
            self.clear_video();
            false
        } else {
            self.is_live()
        }
    }
}

pub struct AiVideoTapSink {
    gate: Arc<AiTapGate>,
    min_interval_ns: u64,
    last_pts: Option<i64>,
}

pub struct AiVideoTapReceiver {
    gate: Arc<AiTapGate>,
}

impl AiVideoTapSink {
    pub fn channel(gate: Arc<AiTapGate>, source: &AiMediaSource, min_interval_ns: u64)
        -> Option<(Self, AiVideoTapReceiver)>
    {
        if !source.permits(gate.stamp()) || !gate.is_live()
            || gate.video_bound.swap(true, Ordering::AcqRel)
        {
            return None;
        }
        let receiver = AiVideoTapReceiver { gate: gate.clone() };
        Some((Self { gate, min_interval_ns, last_pts: None }, receiver))
    }

    pub fn gate(&self) -> &Arc<AiTapGate> { &self.gate }

    /// Decoder thread. Each published surface retains the original backing
    /// and fence lease, never the bytes behind it.
    pub fn publish(&mut self, frame: &VideoFrameSurface, source: &AiMediaSource) -> bool {
        if !source.permits(self.gate.stamp()) {
            self.gate.revoke();
            return false;
        }
        if !self.gate.is_live()
            || self.last_pts.is_some_and(|pts| (frame.pts_ns.saturating_sub(pts).max(0) as u64) < self.min_interval_ns)
        {
            return false;
        }
        let old = self.gate.mailbox.with(|[first, second]| {
            if first.is_none() {
                *first = Some(frame.clone());
                None
            } else {
                let old = second.replace(frame.clone());
                old.map(|old| first.replace(old).expect("oldest frame"))
            }
        });
        if !self.gate.after_access() || old.is_none() { return false; }
        self.last_pts = Some(frame.pts_ns);
        true
    }
}

impl AiVideoTapReceiver {
    pub fn gate(&self) -> &Arc<AiTapGate> { &self.gate }

    pub fn try_recv(&mut self) -> Option<VideoTapPacket> {
        if !self.gate.is_live() { return None; }
        let next = self.gate.mailbox.with(|[first, second]| std::mem::replace(first, second.take()));
        if !self.gate.after_access() { return None; }
        Some(VideoTapPacket { frame: next??, stamp: self.gate.stamp().clone() })
    }
}

impl Drop for AiVideoTapReceiver {
    fn drop(&mut self) { self.gate.revoke(); }
}

/// No owning data crosses the realtime boundary. The receiver adds the
/// shared stamp on its own thread, including when a producer overruns.
#[derive(Clone, Copy)]
struct StereoBlock {
    samples: [f32; 512],
    pts_ns: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioSource {
    Voice(usize, u64),
    WebAudio(u64),
}

pub struct AiAudioTeeSink {
    pub(crate) source: AudioSource,
    gate: Arc<AiTapGate>,
    tx: Producer<StereoBlock>,
    block: Box<StereoBlock>,
    filled: usize,
    phase: u64,
}

pub struct AiAudioTapReceiver {
    gate: Arc<AiTapGate>,
    rx: Consumer<StereoBlock>,
}

impl AiAudioTeeSink {
    pub(crate) fn channel(gate: Arc<AiTapGate>, source: AudioSource) -> (Self, AiAudioTapReceiver) {
        let (tx, rx) = ring(64);
        let receiver = AiAudioTapReceiver { gate: gate.clone(), rx };
        let block = Box::new(StereoBlock { samples: [0.0; 512], pts_ns: 0 });
        (Self { source, gate, tx, block, filled: 0, phase: 0 }, receiver)
    }

    pub(crate) fn is_live(&self) -> bool { self.gate.is_live_rt() }

    pub(crate) fn push_stereo(&mut self, pts_ns: i64, left: f32, right: f32) {
        if self.gate.revoked.load(Ordering::Acquire) { return; }
        if self.filled == 0 {
            if !self.is_live() { return; }
            self.block.pts_ns = pts_ns;
        }
        self.block.samples[self.filled] = left;
        self.block.samples[self.filled + 1] = right;
        self.filled += 2;
        if self.filled == self.block.samples.len() {
            if self.is_live() && self.tx.push(*self.block).is_err() {
                self.gate.dropped_blocks.fetch_add(1, Ordering::Relaxed);
            }
            self.filled = 0;
        }
    }

    pub(crate) fn push_rendered(&mut self, rate: u32, start_ns: u64, l: &[f32], r: &[f32]) {
        let rate = u64::from(rate);
        if rate == 0 { return; }
        for (i, (&left, &right)) in l.iter().zip(r).enumerate() {
            self.phase += 48_000;
            while self.phase >= rate {
                self.phase -= rate;
                self.push_stereo(start_ns.saturating_add(i as u64 * 1_000_000_000 / rate) as i64, left, right);
            }
        }
    }
}

impl AiAudioTapReceiver {
    pub fn gate(&self) -> &Arc<AiTapGate> { &self.gate }

    /// Drain a snapshot at a time so an active producer cannot starve the worker.
    pub fn pending_blocks(&self) -> usize {
        if self.gate.is_live() { self.rx.len() } else { 0 }
    }

    pub fn try_recv(&mut self) -> Option<AudioTapChunk> {
        if !self.gate.is_live() {
            while self.rx.pop().is_some() {}
            return None;
        }
        let block = self.rx.pop()?;
        if !self.gate.is_live() { return None; }
        Some(AudioTapChunk {
            stamp: self.gate.stamp.clone(), pts_ns: block.pts_ns,
            format: AudioTapFormat::Stereo48Khz, samples: block.samples,
        })
    }
}

impl Drop for AiAudioTapReceiver {
    fn drop(&mut self) { self.gate.revoke(); }
}

pub type CaptionSubscriber = Arc<dyn Fn(AiAudioTapReceiver) + Send + Sync>;
