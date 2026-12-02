//! Incoming video gets one long-lived decode worker per participant. Each opens its decoder
//! on a key frame and sends pictures to the UI, which keeps the newest per tile.

use super::codec::{Codecs, Decoder, Picture, StreamFormat};
use super::{spawn_worker, CallEvent, PeerId, Shared, Spawn, UiMsg};
use crate::video::Frame;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// One microsecond in 100 ns units: every frame index gets a distinct microsecond PTS so
/// microsecond-native decoders (Android MediaCodec / HalStreamDecoder) round-trip it losslessly.
const FRAME_PTS_UNIT_100NS: i64 = 10;
const LATE_PICTURE_POLL_MIN: Duration = Duration::from_millis(10);
const LATE_PICTURE_POLL_MAX: Duration = Duration::from_millis(100);

#[derive(Default)]
struct DecodePace {
    previous_capture_us: Option<u64>,
    interval_us: Option<f64>,
    decode_us: Option<f64>,
    work: Duration,
    consecutive: u32,
}

impl DecodePace {
    fn average(avg: &mut Option<f64>, sample: f64) -> f64 {
        let next = avg.map_or(sample, |old| old + (sample - old) / 8.0);
        *avg = Some(next);
        next
    }

    fn capture(&mut self, capture_us: u64) {
        if let Some(last) = self.previous_capture_us.replace(capture_us) {
            if capture_us > last {
                Self::average(&mut self.interval_us, (capture_us - last) as f64);
            } else {
                self.interval_us = None;
                self.consecutive = 0;
            }
        }
    }

    fn pictures(&mut self, count: usize) -> Option<(u64, u64)> {
        // A push may produce no picture, or a later push or poll may return several.
        let per_picture = std::mem::take(&mut self.work).as_secs_f64() * 1_000_000.0 / count as f64;
        for _ in 0..count {
            let decode_us = Self::average(&mut self.decode_us, per_picture);
            if let Some(interval) = self.interval_us.filter(|&us| decode_us > us) {
                self.consecutive += 1;
                if self.consecutive == 60 {
                    return Some((decode_us.round() as u64, interval.round() as u64));
                }
            } else {
                self.consecutive = 0;
            }
        }
        None
    }
}

#[derive(Default)]
struct PictureSlot {
    newest: Option<(Arc<Picture>, u64, u64)>,
    // A departing tile hands over its entire retry list if the return channel is still full.
    retired: Vec<Arc<Picture>>,
}

pub(super) struct RemotePictures {
    slot: Arc<Mutex<PictureSlot>>,
    returns: SyncSender<Arc<Picture>>,
}

impl RemotePictures {
    pub(super) fn take(&self) -> Option<(Arc<Picture>, u64, u64)> {
        self.slot.lock().unwrap().newest.take()
    }

    pub(super) fn give_back(&self, picture: Arc<Picture>, waiting: &mut Vec<Arc<Picture>>) {
        if let Err(TrySendError::Full(picture)) = self.returns.try_send(picture) {
            waiting.push(picture);
        }
        // On disconnect the decoder has exited.
    }

    pub(super) fn retry(&self, waiting: &mut Vec<Arc<Picture>>) {
        while let Some(picture) = waiting.pop() {
            if let Err(TrySendError::Full(picture)) = self.returns.try_send(picture) {
                waiting.push(picture);
                break;
            }
        }
    }

    pub(super) fn detach(&self, waiting: &mut Vec<Arc<Picture>>) {
        if !waiting.is_empty() {
            self.slot.lock().unwrap().retired = std::mem::take(waiting);
        }
    }
}

// A growing FIFO keeps every incoming frame and reuses its storage. The standard unbounded
// channel frees a block on the decode thread about every 31 frames. Only net and decode use this.
#[derive(Default)]
struct FrameQueue {
    decoded: AtomicU64,
    last_frame: AtomicU32,
    errors: AtomicU64,
    awaiting_key: AtomicBool,
    state: Mutex<FrameQueueState>,
    ready: Condvar,
    #[cfg(test)]
    parked: Condvar,
}

#[derive(Default)]
struct FrameQueueState {
    frames: VecDeque<Frame>,
    closed: bool,
    #[cfg(test)]
    last_wait: Option<(u64, Option<Duration>)>,
    #[cfg(test)]
    pending_at_wait: usize,
}

struct FrameSender(Arc<FrameQueue>);

impl FrameSender {
    fn send(&self, frame: Frame) {
        let mut state = self.0.state.lock().unwrap();
        #[cfg(test)]
        { state.last_wait = None; } // A parked observation must follow this send.
        state.frames.push_back(frame);
        drop(state);
        self.0.ready.notify_one();
    }

    #[cfg(test)]
    fn send_and_wait(&self, frame: Frame, settle_pictures: bool) -> usize {
        let mut state = self.0.state.lock().unwrap();
        state.last_wait = None;
        state.frames.push_back(frame);
        self.0.ready.notify_one();
        // Once the synchronous test decoder parks without a pending picture, it has
        // published this frame or reported its failure. The rig can poll at the same time.
        let state = self.0.parked.wait_while(state, |s| !s.closed && !matches!(s.last_wait, Some((_, wait)) if !settle_pictures || wait.is_none())).unwrap();
        assert!(!state.closed, "decoder exited before parking");
        state.pending_at_wait
    }
}

impl Drop for FrameSender {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().closed = true;
        self.0.ready.notify_one();
        #[cfg(test)]
        self.0.parked.notify_all();
    }
}

enum Receive {
    Frame(Frame),
    Timeout,
    Closed,
}

impl FrameQueue {
    fn receive_within(&self, stop: &AtomicBool, wait: Option<Duration>, #[cfg(test)] pending: usize) -> Receive {
        let mut state = self.state.lock().unwrap();
        let deadline = wait.map(|d| Instant::now() + d);
        loop {
            if stop.load(Ordering::Relaxed) { return Receive::Closed }
            if let Some(frame) = state.frames.pop_front() { return Receive::Frame(frame) }
            if state.closed { return Receive::Closed }
            #[cfg(test)]
            {
                state.pending_at_wait = pending;
                state.last_wait = Some((self.decoded.load(Ordering::Acquire), wait));
                self.parked.notify_all();
            }
            let mut step = Duration::from_millis(50);
            if let Some(at) = deadline {
                let left = at.saturating_duration_since(Instant::now());
                if left.is_zero() { return Receive::Timeout }
                step = step.min(left);
            }
            state = self.ready.wait_timeout(state, step).unwrap().0;
        }
    }
}

pub(super) struct Decoders {
    spawn: Spawn,
    worker: Decode,
    pub(super) returned_frames: Receiver<(PeerId, u8, Vec<u8>)>,
    // Camera and share have independent prediction chains and latest-picture slots.
    senders: BTreeMap<(PeerId, u8), FrameSender>,
}

impl Decoders {
    pub(super) fn new(
        spawn: Spawn,
        codecs: Arc<dyn Codecs>,
        shared: Arc<Shared>,
        ui: Sender<UiMsg>,
        signal: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        // Room for a burst of returns between network polls. A full channel only costs reuse.
        let (return_frames, returned_frames) = sync_channel(8);
        Self { spawn, worker: Decode { codecs, shared, ui, signal, return_frames }, returned_frames, senders: BTreeMap::new() }
    }

    pub(super) fn frame(&mut self, peer: PeerId, stream: u8, frame: Frame) {
        let sender = self.senders.entry((peer, stream)).or_insert_with(|| {
            let frames = Arc::new(FrameQueue::default());
            let sender = FrameSender(frames.clone());
            let worker = self.worker.clone();
            // Register before spawning, so WorkerDone can never get ahead of this message.
            let slot = Arc::new(Mutex::new(PictureSlot::default()));
            let (returns, returned) = sync_channel(4);
            let pictures = RemotePictures { slot: slot.clone(), returns };
            let _ = worker.ui.send(UiMsg::DecoderStarted { peer, stream, pictures });
            spawn_worker(&self.spawn, "call decode", worker.shared.clone(), worker.ui.clone(), worker.signal.clone(),
                move || worker.run(peer, stream, frames, slot, returned));
            sender
        });
        #[cfg(test)]
        if stream == crate::wire::stream::SHARE && super::test_clock::settle_share() {
            sender.send_and_wait(frame, true);
            return;
        }
        sender.send(frame);
    }

    pub(super) fn share_progress(&self, peer: PeerId) -> (u64, u32, u64) {
        self.senders.get(&(peer, crate::wire::stream::SHARE)).map_or((0, 0, 0), |s|
            (s.0.decoded.load(Ordering::Acquire), s.0.last_frame.load(Ordering::Relaxed), s.0.errors.load(Ordering::Relaxed)))
    }

    pub(super) fn awaiting_key(&self, peer: PeerId, stream: u8) -> bool {
        self.senders.get(&(peer, stream)).is_some_and(|sender| sender.0.awaiting_key.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    fn wait_for_parked(&self, peer: PeerId, stream: u8, decoded: u64) -> Option<Duration> {
        let queue = &self.senders.get(&(peer, stream)).expect("decode worker must exist").0;
        let state = queue.state.lock().unwrap();
        let state = queue.parked.wait_while(state, |s| {
            !s.closed && !matches!(s.last_wait, Some((d, _)) if d >= decoded)
        }).unwrap();
        let (seen, wait) = state.last_wait.expect("decode worker closed before parking");
        assert_eq!(seen, decoded, "decode worker parked at unexpected decoded count");
        wait
    }

    pub(super) fn close(&mut self, peer: PeerId, stream: u8) {
        self.senders.remove(&(peer, stream));
    }

    pub(super) fn leave(&mut self, peer: PeerId) {
        self.senders.retain(|&(id, _), _| id != peer);
    }
}

#[derive(Clone)]
struct Decode {
    codecs: Arc<dyn Codecs>,
    shared: Arc<Shared>,
    ui: Sender<UiMsg>,
    signal: Arc<dyn Fn() + Send + Sync>,
    return_frames: SyncSender<(PeerId, u8, Vec<u8>)>,
}

impl Decode {
    fn tell(&self, msg: UiMsg) {
        let _ = self.ui.send(msg);
        (self.signal)();
    }

    fn run(self, peer: PeerId, stream: u8, frames: Arc<FrameQueue>, slot: Arc<Mutex<PictureSlot>>, returned: Receiver<Arc<Picture>>) {
        // Wake a settling test tick on worker exit, including a decoder panic.
        #[cfg(test)]
        let _close_queue_on_exit = FrameSender(frames.clone());
        let mut decoder: Option<Box<dyn Decoder>> = None;
        // Live streams have no picture reordering (two timestamps in flight in the Linux H.264
        // round trip). Leave room for late pictures without retaining a silent stream's whole history.
        const CAPTURE_SLOTS: usize = 16;
        let mut pending = VecDeque::with_capacity(CAPTURE_SLOTS);
        let mut logged_overflow = false;
        let mut awaiting_key = false;
        let mut published_awaiting_key = false;
        let mut pictures = Vec::new();
        let mut spares = Vec::new();
        let mut had_return = false;
        let mut logged_allocation = false;
        let mut reported = false;
        let mut undecodable = HashSet::new();
        let mut reported_behind = HashSet::new();
        let mut pace = None;
        let mut retry_wait = LATE_PICTURE_POLL_MIN;
        let mut last_capture_us = 0;
        loop {
            // Publish the completed round before waiting again, including rounds that continued
            // early. A replacement key can itself restart: its transient clear must stay private.
            if stream != crate::wire::stream::SHARE && published_awaiting_key != awaiting_key {
                frames.awaiting_key.store(awaiting_key, Ordering::Relaxed);
                published_awaiting_key = awaiting_key;
            }
            let wait = (decoder.is_some() && !pending.is_empty()).then_some(retry_wait);
            let frame = match frames.receive_within(&self.shared.stop, wait, #[cfg(test)] pending.len()) {
                Receive::Closed => break,
                Receive::Frame(frame) => {
                    last_capture_us = frame.capture_us;
                    retry_wait = LATE_PICTURE_POLL_MIN;
                    Some(frame)
                }
                Receive::Timeout => None,
            };
            if awaiting_key && frame.as_ref().is_some_and(|f| !f.key) {
                if let Some(frame) = frame { let _ = self.return_frames.try_send((peer, stream, frame.data)); }
                continue;
            }
            if let Some(frame) = frame.as_ref().filter(|f| f.key) {
                awaiting_key = false;
                if decoder.as_mut().is_some_and(|d| !d.accepts(&frame.data)) {
                    // A new size or format needs a fresh decoder. Its predecessor's pending
                    // pictures can no longer arrive.
                    decoder = None;
                    pending.clear();
                }
                if decoder.is_none() {
                    match self.codecs.decoder(&frame.data, stream == crate::wire::stream::SHARE) {
                        Ok(mut d) => {
                            d.accepts(&frame.data);
                            let format = d.format();
                            pace = (stream == crate::wire::stream::SHARE && format != StreamFormat::H264
                                && !reported_behind.contains(&format)).then(DecodePace::default);
                            let _ = self.ui.send(UiMsg::Decoder { stream, name: d.name() });
                            decoder = Some(d);
                        }
                        Err(e) => {
                            frames.errors.fetch_add(1, Ordering::Relaxed);
                            if !std::mem::replace(&mut reported, true) {
                                let what = format!("this person's video couldn't be decoded: {e}");
                                self.tell(UiMsg::Event(CallEvent::Problem { peer: Some(peer), what }));
                            }
                            if let Some(format) = self.codecs.key_format(&frame.data) {
                                if undecodable.insert(format) {
                                    self.tell(UiMsg::Event(CallEvent::Undecodable { peer, format }));
                                }
                            }
                        }
                    }
                }
            }
            let Some(d) = &mut decoder else {
                if let Some(frame) = frame { let _ = self.return_frames.try_send((peer, stream, frame.data)); }
                continue;
            };
            while let Ok(mut picture) = returned.try_recv() {
                had_return = true;
                if Arc::get_mut(&mut picture).is_some() {
                    spares.push(picture);
                }
            }
            let allocated = d.allocated();
            let timed_out = frame.is_none();
            let input = frame.as_ref().map(|frame| {
                let pts = i64::from(frame.frame) * FRAME_PTS_UNIT_100NS;
                if pending.len() == CAPTURE_SLOTS {
                    pending.pop_front();
                    if !std::mem::replace(&mut logged_overflow, true) {
                        eprintln!("call decode: more than {CAPTURE_SLOTS} pictures outstanding for peer {peer}, stream {stream}; using the latest capture time for evicted timestamps");
                    }
                }
                pending.push_back((pts, frame.capture_us));
                if let Some(pace) = &mut pace { pace.capture(frame.capture_us); }
                (frame, pts)
            });
            let started = pace.as_ref().map(|_| Instant::now());
            let decoded = match input {
                Some((frame, pts)) => d.push_into(&frame.data, pts, &mut pictures),
                None => d.ready_into(&mut pictures),
            };
            let restarted = d.take_restart();
            if let (Some(started), Some(pace)) = (started, &mut pace) { pace.work += started.elapsed(); }
            if let Some(frame) = frame { let _ = self.return_frames.try_send((peer, stream, frame.data)); }
            if decoded.is_ok() || restarted {
                let count = pictures.len();
                let last_frame = pictures.last().map(|p| (p.pts_100ns.max(0) / FRAME_PTS_UNIT_100NS) as u32);
                for p in pictures.drain(..) {
                    while pending.front().is_some_and(|&(k, _)| k < p.pts_100ns) {
                        pending.pop_front();
                    }
                    let capture_us = if pending.front().is_some_and(|&(k, _)| k == p.pts_100ns) {
                        pending.pop_front().unwrap().1
                    } else {
                        last_capture_us
                    };
                    if had_return && !logged_allocation && (allocated != d.allocated() || spares.is_empty()) {
                        eprintln!("call decode: allocating picture storage for peer {peer} after recycling began");
                        logged_allocation = true;
                    }
                    let picture = if let Some(mut spare) = spares.pop() {
                        // Only unique Arcs enter this private pool.
                        let old = std::mem::replace(Arc::get_mut(&mut spare).unwrap(), p);
                        if !old.nv12.is_empty() { d.recycle(old.nv12); }
                        spare
                    } else {
                        Arc::new(p)
                    };
                    let previous = slot.lock().unwrap().newest.replace((picture, capture_us, self.shared.now_us()));
                    if let Some((picture, _, _)) = previous {
                        // The UI never took this picture, so its Arc is already unique.
                        had_return = true;
                        spares.push(picture);
                    }
                }
                if count != 0 {
                    retry_wait = LATE_PICTURE_POLL_MIN;
                    if stream == crate::wire::stream::SHARE {
                        frames.last_frame.store(last_frame.unwrap(), Ordering::Relaxed);
                        frames.decoded.fetch_add(count as u64, Ordering::Release);
                        if let Some((decode_us, interval_us)) = pace.as_mut().and_then(|p| p.pictures(count)) {
                            let format = d.format();
                            reported_behind.insert(format);
                            pace = None;
                            let _ = self.ui.send(UiMsg::Event(CallEvent::DecodeBehind { peer, format, decode_us, interval_us }));
                        }
                    }
                    (self.signal)();
                } else if timed_out {
                    retry_wait = (retry_wait * 2).min(LATE_PICTURE_POLL_MAX);
                }
            }
            if stream == crate::wire::stream::SHARE && (restarted || decoded.is_err()) {
                frames.errors.fetch_add(1, Ordering::Relaxed);
            }
            if let Err(e) = decoded {
                if stream == crate::wire::stream::SHARE && !restarted {
                    decoder = None;
                    pending.clear();
                }
                pictures.clear();
                if !std::mem::replace(&mut reported, true) {
                    self.tell(UiMsg::Event(CallEvent::Problem { peer: Some(peer), what: format!("a picture from this person couldn't be decoded: {e}") }));
                }
            }
            if restarted {
                pending.clear();
                awaiting_key = true;
            }
        }
    }
}

/// A delayed version of the existing test codec, also used by callers' share tests.
impl super::codec::TestCodecs {
    pub fn with_decode_delay(delay: Duration) -> impl Codecs {
        DelayedTestCodecs(delay)
    }
}

struct DelayedTestCodecs(Duration);
struct DelayedTestDecoder { inner: Box<dyn Decoder>, delay: Duration }

impl Codecs for DelayedTestCodecs {
    fn encoder(&self, rung: crate::guard::Rung, kbps: u32) -> Result<Box<dyn super::codec::Encoder>, String> {
        super::codec::TestCodecs.encoder(rung, kbps)
    }
    fn key_format(&self, key: &[u8]) -> Option<StreamFormat> { super::codec::TestCodecs.key_format(key) }
    fn decoder(&self, key: &[u8], gpu: bool) -> Result<Box<dyn Decoder>, String> {
        Ok(Box::new(DelayedTestDecoder { inner: super::codec::TestCodecs.decoder(key, gpu)?, delay: self.0 }))
    }
}

impl Decoder for DelayedTestDecoder {
    fn push_into(&mut self, au: &[u8], pts: i64, out: &mut Vec<Picture>) -> Result<(), String> {
        if !self.delay.is_zero() { std::thread::sleep(self.delay); }
        self.inner.push_into(au, pts, out)
    }
    fn ready_into(&mut self, out: &mut Vec<Picture>) -> Result<(), String> { self.inner.ready_into(out) }
    fn recycle(&mut self, nv12: Vec<u8>) { self.inner.recycle(nv12); }
    fn allocated(&self) -> u64 { self.inner.allocated() }
    fn name(&self) -> String { self.inner.name() }
    fn format(&self) -> StreamFormat { self.inner.format() }
    fn accepts(&mut self, key: &[u8]) -> bool { self.inner.accepts(key) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::codec::{Encoder, StreamFormat};
    use crate::driver::watched_spawn;
    use crate::guard::Rung;
    use crate::video::Frame;
    use crate::wire::stream;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::{channel, RecvTimeoutError};

    #[test]
    fn a_full_chroma_share_keeps_its_gpu_picture_and_a_camera_gets_nv12() {
        use crate::driver::codec::{test_encoder, TestCodecs};
        let rung = Rung { width: 4, height: 2, fps: 30, min_ask_bps: 0, full_bps: 1_000 };
        let key = test_encoder(rung, 1, StreamFormat::HEVC_FULL).push(&[128; 12], 0).unwrap().pop().unwrap();
        let (ui, messages) = channel();
        let mut decoders = Decoders::new(crate::driver::std_spawn(), Arc::new(TestCodecs),
            Arc::new(Shared::new(Instant::now(), false)), ui, Arc::new(|| {}));
        for stream in [stream::SHARE, stream::CAMERA_HIGH] {
            decoders.frame(1, stream, Frame { frame: 1, key: true, capture_us: 1, data: key.data.clone() });
        }
        drop(decoders);
        let mut seen = Vec::new();
        for message in messages {
            if let UiMsg::DecoderStarted { stream, pictures, .. } = message {
                seen.push((stream, pictures));
            }
        }
        assert_eq!(seen.len(), 2);
        for (stream, pictures) in seen {
            let (picture, _, _) = pictures.take().expect("each decoder publishes the key picture");
            if stream == stream::SHARE {
                assert!(picture.gpu.as_ref().is_some_and(|p| p.full_chroma), "share keeps both full-size planes");
                assert!(picture.nv12.is_empty(), "the GPU picture needs no NV12 copy");
            } else {
                assert!(picture.gpu.is_none(), "the camera requests a CPU picture");
                assert_eq!(picture.nv12.len(), 12, "the same key yields tight NV12 on the CPU");
            }
        }
    }

    #[test]
    fn a_decoder_slower_than_its_stream_reports_once() {
        use crate::driver::codec::{test_encoder, TestCodecs};
        let rung = Rung { width: 4, height: 2, fps: 30, min_ask_bps: 0, full_bps: 1_000 };
        for (format, delay_ms, expect_behind) in [
            (StreamFormat::HEVC, 2, true), (StreamFormat::H264, 2, false), (StreamFormat::HEVC, 0, false),
        ] {
            let (ui, messages) = channel();
            let codecs = TestCodecs::with_decode_delay(Duration::from_millis(delay_ms));
            let mut decoders = Decoders::new(crate::driver::std_spawn(), Arc::new(codecs),
                Arc::new(Shared::new(Instant::now(), false)), ui, Arc::new(|| {}));
            let mut encoder = test_encoder(rung, 1, format);
            for number in 1..=80 {
                let packet = encoder.push(&[128; 12], 0).unwrap().pop().unwrap();
                decoders.frame(1, stream::SHARE, Frame { frame: number, key: packet.key,
                    capture_us: u64::from(number) * 1_000, data: packet.data });
                if number == 59 {
                    decoders.wait_for_parked(1, stream::SHARE, 59);
                    assert!(!messages.try_iter().any(|msg| matches!(msg, UiMsg::Event(CallEvent::DecodeBehind { .. }))),
                        "fewer than 60 pictures cannot trigger a slowdown report");
                }
            }
            decoders.wait_for_parked(1, stream::SHARE, 80);
            drop(decoders);
            let mut reports = 0;
            for msg in messages {
                if let UiMsg::Event(CallEvent::DecodeBehind { peer, format: reported, decode_us, interval_us }) = msg {
                    eprintln!("DecodeBehind: {reported:?}, decode_us={decode_us}, interval_us={interval_us}");
                    assert_eq!((peer, reported), (1, format), "the report names the slow peer and decoder");
                    assert_eq!(interval_us, 1_000, "the reported interval follows capture timestamps");
                    assert!(decode_us >= 2_000, "the measured decode cost includes the slow push");
                    reports += 1;
                }
            }
            assert_eq!(reports, usize::from(expect_behind), "only sustained slow HEVC reports, once ({format:?}, {delay_ms} ms)");
        }
    }

    #[test]
    fn a_key_frame_of_another_format_opens_a_new_decoder() {
        use crate::driver::codec::{test_encoder, TestCodecs};

        struct H264Only;
        impl Codecs for H264Only {
            fn encoder(&self, rung: Rung, kbps: u32) -> Result<Box<dyn Encoder>, String> { TestCodecs.encoder(rung, kbps) }
            fn key_format(&self, au: &[u8]) -> Option<StreamFormat> { TestCodecs.key_format(au) }
            fn decoder(&self, key_au: &[u8], gpu: bool) -> Result<Box<dyn Decoder>, String> {
                let decoder = TestCodecs.decoder(key_au, gpu)?;
                if decoder.format().hevc { return Err("HEVC unavailable".into()) }
                Ok(decoder)
            }
        }

        let rung = Rung { width: 4, height: 2, fps: 30, min_ask_bps: 0, full_bps: 1_000 };
        for supports_hevc in [true, false] {
            let codecs: Arc<dyn Codecs> = if supports_hevc { Arc::new(TestCodecs) } else { Arc::new(H264Only) };
            let (ui, messages) = channel();
            let mut decoders = Decoders::new(crate::driver::std_spawn(), codecs, Arc::new(Shared::new(Instant::now(), false)),
                ui, Arc::new(|| {}));
            for (format, numbers) in [(StreamFormat::H264, 1..=2), (StreamFormat::HEVC, 3..=6)] {
                let mut encoder = test_encoder(rung, 1, format);
                for number in numbers {
                    if number == 5 { encoder.request_key(); }
                    let packet = encoder.push(&[128; 12], 0).unwrap().pop().unwrap();
                    decoders.frame(1, stream::SHARE, Frame { frame: number, key: packet.key, capture_us: u64::from(number), data: packet.data });
                }
            }
            // Closing the sender lets the worker drain its FIFO before the UI channel disconnects.
            drop(decoders);
            let mut names = Vec::new();
            let mut problems = 0;
            let mut refused = Vec::new();
            let mut slot = None;
            for msg in messages {
                match msg {
                    UiMsg::DecoderStarted { pictures, .. } => slot = Some(pictures),
                    UiMsg::Decoder { name, .. } => names.push(name),
                    UiMsg::Event(CallEvent::Problem { .. }) => problems += 1,
                    UiMsg::Event(CallEvent::Undecodable { peer, format }) => refused.push((peer, format)),
                    _ => {}
                }
            }
            let (_, capture_us, _) = slot.unwrap().take().expect("the share publishes a picture");
            if supports_hevc {
                assert_eq!(names, ["test codec H.264 · 4:2:0", "test codec H.265 · 4:2:0"], "only the change of format reopens the decoder");
                assert_eq!(capture_us, 6, "the last HEVC delta reaches the share tile");
                assert!(refused.is_empty() && problems == 0, "a supported switch reports no decode errors");
            } else {
                assert_eq!(capture_us, 2, "a refused format leaves the last H.264 picture on the tile");
                assert_eq!(refused, [(1, StreamFormat::HEVC)], "two refused keys report the peer and format once");
                assert_eq!(problems, 1, "decoder-open failures still report the person-facing problem once");
            }
        }
    }

    type Gate = Arc<(Mutex<bool>, Condvar)>;

    struct GatedCodecs(Mutex<Option<Gate>>);
    struct GatedDecoder {
        gate: Option<Gate>,
        inner: Box<dyn Decoder>,
    }

    impl Codecs for GatedCodecs {
        fn encoder(&self, _: Rung, _: u32) -> Result<Box<dyn Encoder>, String> {
            Err("decode-only test".into())
        }

        fn decoder(&self, key_au: &[u8], gpu: bool) -> Result<Box<dyn Decoder>, String> {
            Ok(Box::new(GatedDecoder {
                gate: self.0.lock().unwrap().take(),
                inner: crate::driver::codec::TestCodecs.decoder(key_au, gpu)?,
            }))
        }
    }

    impl Decoder for GatedDecoder {
        fn format(&self) -> StreamFormat { self.inner.format() }
        fn push_into(&mut self, au: &[u8], pts_100ns: i64, out: &mut Vec<Picture>) -> Result<(), String> {
            if let Some(gate) = self.gate.take() {
                let mut blocked = gate.0.lock().unwrap();
                *blocked = true;
                gate.1.notify_one();
                drop(gate.1.wait_while(blocked, |b| *b).unwrap());
            }
            self.inner.push_into(au, pts_100ns, out)
        }

        fn ready_into(&mut self, out: &mut Vec<Picture>) -> Result<(), String> { self.inner.ready_into(out) }
        fn recycle(&mut self, nv12: Vec<u8>) { self.inner.recycle(nv12); }
        fn allocated(&self) -> u64 { self.inner.allocated() }

        fn name(&self) -> String {
            "gated decoder".into()
        }
    }

    #[test]
    fn a_restarted_decoder_waits_for_a_key_and_bounds_capture_times() {
        use crate::driver::codec::TestCodecs;

        struct RestartCodecs { on: u32, pushed: Arc<Mutex<Vec<u32>>> }
        struct RestartDecoder { codecs: RestartCodecs, inner: Box<dyn Decoder>, restarted: bool }

        impl Codecs for RestartCodecs {
            fn encoder(&self, rung: Rung, kbps: u32) -> Result<Box<dyn Encoder>, String> { TestCodecs.encoder(rung, kbps) }
            fn decoder(&self, key: &[u8], gpu: bool) -> Result<Box<dyn Decoder>, String> {
                if key.is_empty() { return Err("decoder unavailable".into()); }
                Ok(Box::new(RestartDecoder {
                    codecs: RestartCodecs { on: self.on, pushed: self.pushed.clone() },
                    inner: TestCodecs.decoder(key, gpu)?, restarted: false,
                }))
            }
        }
        impl Decoder for RestartDecoder {
            fn push_into(&mut self, au: &[u8], pts: i64, out: &mut Vec<Picture>) -> Result<(), String> {
                let number = (pts / FRAME_PTS_UNIT_100NS) as u32;
                self.codecs.pushed.lock().unwrap().push(number);
                self.restarted = number == self.codecs.on;
                if self.restarted && number == 0 { return Err("old element refused the key".into()); }
                if self.restarted && number == 1 {
                    // The old element releases K0 as it refuses D1. D1 still has a pending timestamp.
                    self.inner.push_into(au, 0, out)?;
                } else if (4..=5).contains(&number) {
                    self.inner.push_into(au, pts, out)?;
                }
                Ok(())
            }
            fn take_restart(&mut self) -> bool { std::mem::take(&mut self.restarted) }
            fn recycle(&mut self, nv12: Vec<u8>) { self.inner.recycle(nv12); }
            fn allocated(&self) -> u64 { self.inner.allocated() }
            fn format(&self) -> StreamFormat { self.inner.format() }
            fn name(&self) -> String { self.inner.name() }
        }

        let rung = Rung { width: 4, height: 2, fps: 30, min_ask_bps: 0, full_bps: 1_000 };
        for stream in [stream::CAMERA_HIGH, stream::SHARE] {
            for restart_on in [1, 0] {
                let pushed = Arc::new(Mutex::new(Vec::new()));
                let codecs = RestartCodecs { on: restart_on, pushed: pushed.clone() };
                let (ui, msgs) = channel();
                let mut decoders = Decoders::new(crate::driver::std_spawn(), Arc::new(codecs),
                    Arc::new(Shared::new(Instant::now(), false)), ui, Arc::new(|| {}));
                let mut encoder = TestCodecs.encoder(rung, 1).unwrap();
                let mut frame = |n: u32| {
                    if n == 4 { encoder.request_key(); }
                    let packet = encoder.push(&[128; 12], 0).unwrap().pop().unwrap();
                    Frame { frame: n, key: packet.key, capture_us: 100 + u64::from(n), data: packet.data }
                };
                assert!(!decoders.awaiting_key(1, stream), "no worker has a key wish");
                decoders.frame(1, stream, frame(0));
                let UiMsg::DecoderStarted { pictures, .. } = msgs.recv().unwrap() else { panic!("missing tile") };
                let wait = decoders.wait_for_parked(1, stream, 0);
                assert_eq!(wait.is_none(), restart_on == 0, "a restart clears pending capture times");
                let camera = stream == stream::CAMERA_HIGH;
                assert_eq!(decoders.awaiting_key(1, stream), camera && restart_on == 0, "key wish after K0");
                let sender = &decoders.senders[&(1, stream)];
                for n in 1..=5 {
                    let pending = sender.send_and_wait(frame(n), false);
                    assert_eq!(decoders.awaiting_key(1, stream), camera && n < 4,
                        "frame {n}: the camera wish must survive deltas and be false after K4");
                    if n == restart_on { assert_eq!(pending, 0, "the refused unit's timestamp survived restart"); }
                    if n == 1 && restart_on == 1 || n >= 4 {
                        let (pic, capture, _) = pictures.take().expect("the next key did not bring the picture back");
                        let shown = if n == 1 { 0 } else { n };
                        assert_eq!((pic.pts_100ns, capture), (i64::from(shown) * FRAME_PTS_UNIT_100NS, 100 + u64::from(shown)),
                            "the picture and its capture time must reach the tile");
                    }
                }
                let expected = if restart_on == 0 { vec![0, 4, 5] } else { vec![0, 1, 4, 5] };
                assert_eq!(*pushed.lock().unwrap(), expected, "a delta reached a decoder with no reference picture");
                if stream == stream::SHARE {
                    assert_eq!(decoders.share_progress(1).2, 1, "a share restart must ask for a key exactly once");
                } else {
                    assert_eq!(sender.0.errors.load(Ordering::Relaxed), 0, "a camera restart changed the error count");
                }
                let peak = (6..70).map(|n| sender.send_and_wait(frame(n), false)).max().unwrap();
                assert_eq!(peak, 16, "unanswered pushes must keep only the last 16 capture times");
                if camera && restart_on == 1 {
                    decoders.frame(2, stream, Frame { frame: 0, key: true, capture_us: 0, data: Vec::new() });
                    decoders.wait_for_parked(2, stream, 0);
                    assert_eq!(decoders.senders[&(2, stream)].0.errors.load(Ordering::Relaxed), 1,
                        "the camera decoder creation failure is counted");
                    assert!(!decoders.awaiting_key(2, stream), "a camera creation failure raised a key wish");
                }
            }
        }
    }

    #[test]
    fn late_decoded_picture_reaches_the_tile_without_another_frame() {
        use crate::driver::codec::TestCodecs;
        #[derive(Default)]
        struct Delay { polls: usize, release: bool }
        struct DelayedCodecs(Arc<(Mutex<Delay>, Condvar)>);
        struct DelayedDecoder {
            delay: Arc<(Mutex<Delay>, Condvar)>,
            inner: Box<dyn Decoder>,
            staged: Vec<Picture>,
        }
        impl Codecs for DelayedCodecs {
            fn encoder(&self, rung: Rung, kbps: u32) -> Result<Box<dyn Encoder>, String> { TestCodecs.encoder(rung, kbps) }
            fn decoder(&self, key_au: &[u8], gpu: bool) -> Result<Box<dyn Decoder>, String> {
                Ok(Box::new(DelayedDecoder { delay: self.0.clone(), inner: TestCodecs.decoder(key_au, gpu)?, staged: Vec::new() }))
            }
        }
        impl Decoder for DelayedDecoder {
            fn format(&self) -> StreamFormat { self.inner.format() }
            fn push_into(&mut self, au: &[u8], pts: i64, _: &mut Vec<Picture>) -> Result<(), String> {
                self.inner.push_into(au, pts, &mut self.staged)
            }
            fn ready_into(&mut self, out: &mut Vec<Picture>) -> Result<(), String> {
                let mut state = self.delay.0.lock().unwrap();
                state.polls += 1;
                if state.release { out.append(&mut self.staged); }
                self.delay.1.notify_one();
                Ok(())
            }
            fn recycle(&mut self, nv12: Vec<u8>) { self.inner.recycle(nv12); }
            fn allocated(&self) -> u64 { self.inner.allocated() }
            fn name(&self) -> String { self.inner.name() }
        }

        let delay = Arc::new((Mutex::new(Delay::default()), Condvar::new()));
        let (ui, messages) = channel();
        let (signal, wake) = channel();
        let mut decoders = Decoders::new(crate::driver::std_spawn(), Arc::new(DelayedCodecs(delay.clone())),
            Arc::new(Shared::new(Instant::now(), false)), ui, Arc::new(move || { let _ = signal.send(()); }));
        let rung = Rung { width: 4, height: 2, fps: 30, min_ask_bps: 0, full_bps: 1_000 };
        let data = TestCodecs.encoder(rung, 1).unwrap().push(&[128; 12], 0).unwrap().pop().unwrap().data;
        decoders.frame(1, stream::SHARE, Frame { frame: 1, key: true, capture_us: 1, data });
        let UiMsg::DecoderStarted { peer: 1, stream: stream::SHARE, pictures } = messages.recv().unwrap()
            else { panic!("the share tile must register before decoding") };
        assert!(matches!(messages.recv().unwrap(), UiMsg::Decoder { .. }), "the key frame opens the decoder");
        let mut state = delay.1.wait_while(delay.0.lock().unwrap(), |s| s.polls == 0).unwrap();
        assert!(pictures.take().is_none(), "the delayed picture cannot appear before release");
        assert_eq!(decoders.share_progress(1), (0, 0, 0), "an empty poll does not count a frame");
        state.release = true;
        drop(state);
        wake.recv().expect("the late picture wakes the UI");
        let (pic, capture_us, _) = pictures.take().expect("one key frame reaches the tile without another push");
        assert_eq!((pic.width, pic.height, pic.pts_100ns, capture_us), (4, 2, 10, 1), "late delivery preserves size, timestamp and capture time");
        assert_eq!(decoders.share_progress(1), (1, 1, 0), "the share accounts for exactly one decoded frame");
        drop(decoders);
        assert!(matches!(messages.recv().unwrap(), UiMsg::WorkerDone), "dropping the queue ends the worker");
    }

    #[test]
    fn microsecond_rounded_decoder_drains_pending_and_reports_exact_frame_numbers() {
        use crate::driver::codec::TestCodecs;

        #[derive(Default)]
        struct Trace {
            pts_us: Vec<i64>,
            polls: usize,
            release_last: bool,
        }
        struct RoundingCodecs(Arc<Mutex<Trace>>);
        struct MicrosecondRoundingDecoder {
            trace: Arc<Mutex<Trace>>,
            inner: Box<dyn Decoder>,
            staged: Vec<Picture>,
        }
        impl Codecs for RoundingCodecs {
            fn encoder(&self, rung: Rung, kbps: u32) -> Result<Box<dyn Encoder>, String> { TestCodecs.encoder(rung, kbps) }
            fn decoder(&self, key_au: &[u8], gpu: bool) -> Result<Box<dyn Decoder>, String> {
                Ok(Box::new(MicrosecondRoundingDecoder { trace: self.0.clone(), inner: TestCodecs.decoder(key_au, gpu)?, staged: Vec::new() }))
            }
        }
        impl Decoder for MicrosecondRoundingDecoder {
            fn format(&self) -> StreamFormat { self.inner.format() }
            fn push_into(&mut self, au: &[u8], pts_100ns: i64, out: &mut Vec<Picture>) -> Result<(), String> {
                let pts_us = pts_100ns / 10;
                self.trace.lock().unwrap().pts_us.push(pts_us);
                // Emit the preceding picture so its capture time differs from the latest push.
                out.append(&mut self.staged);
                self.inner.push_into(au, pts_us * 10, &mut self.staged)
            }
            fn ready_into(&mut self, out: &mut Vec<Picture>) -> Result<(), String> {
                let mut trace = self.trace.lock().unwrap();
                trace.polls += 1;
                if trace.release_last { out.append(&mut self.staged); }
                Ok(())
            }
            fn recycle(&mut self, nv12: Vec<u8>) { self.inner.recycle(nv12); }
            fn allocated(&self) -> u64 { self.inner.allocated() }
            fn name(&self) -> String { self.inner.name() }
        }

        let trace = Arc::new(Mutex::new(Trace::default()));
        let (ui, messages) = channel();
        let (signal, wake) = channel();
        let mut decoders = Decoders::new(crate::driver::std_spawn(), Arc::new(RoundingCodecs(trace.clone())),
            Arc::new(Shared::new(Instant::now(), false)), ui, Arc::new(move || { let _ = signal.send(()); }));
        let rung = Rung { width: 4, height: 2, fps: 30, min_ask_bps: 0, full_bps: 1_000 };
        let mut encoder = TestCodecs.encoder(rung, 1).unwrap();
        let mut frame = |number: u32| {
            let packet = encoder.push(&[128; 12], 0).unwrap().pop().unwrap();
            Frame { frame: number, key: packet.key, capture_us: 100 + u64::from(number), data: packet.data }
        };
        decoders.frame(1, stream::SHARE, frame(1));
        let UiMsg::DecoderStarted { peer: 1, stream: stream::SHARE, pictures } = messages.recv().unwrap()
            else { panic!("the share tile must register before decoding") };
        assert!(matches!(messages.recv().unwrap(), UiMsg::Decoder { .. }), "the key frame opens the decoder");
        let check_picture = |decoders: &Decoders, number: u32| {
            wake.recv().expect("a decoded picture must wake the UI");
            let (pic, capture_us, _) = pictures.take().expect("the share tile must have a picture");
            assert_eq!((pic.pts_100ns, capture_us), (10 * i64::from(number), 100 + u64::from(number)),
                "frame {number} must retain its PTS and original capture time");
            assert_eq!(decoders.share_progress(1), (u64::from(number), number, 0), "share progress must report wire frame {number}");
        };
        for number in 2..=11 {
            decoders.frame(1, stream::SHARE, frame(number));
            check_picture(&decoders, number - 1);
        }
        trace.lock().unwrap().release_last = true;
        check_picture(&decoders, 11);
        let polls = {
            let trace = trace.lock().unwrap();
            assert_eq!(trace.pts_us, (1..=11).collect::<Vec<_>>(), "the decoder must see distinct microseconds for all eleven frames");
            trace.polls
        };
        assert_eq!(decoders.wait_for_parked(1, stream::SHARE, 11), None,
            "the worker must park without a poll deadline once pending is empty");
        assert_eq!(trace.lock().unwrap().polls, polls, "polling must stop once the final picture drains pending");
        drop(decoders);
        assert!(matches!(messages.recv().unwrap(), UiMsg::WorkerDone), "dropping the share must stop the worker");
    }

    #[test]
    fn each_peer_decodes_on_its_own_worker() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let codecs = Arc::new(GatedCodecs(Mutex::new(Some(gate.clone()))));
        let shared = Arc::new(Shared::new(Instant::now(), false));
        let (ui, messages) = channel();
        // Every wait below has no deadline, so a loaded box only makes it slower. Each fails at
        // once on what would keep it waiting forever: a reported problem or a panicked worker.
        let panicked = Arc::new(AtomicUsize::new(0));
        let mut decoders = Decoders::new(watched_spawn(panicked.clone()), codecs, shared.clone(), ui, Arc::new(|| {}));
        let rung = Rung { width: 4, height: 2, fps: 30, min_ask_bps: 0, full_bps: 1_000 };
        let mut encoder = crate::driver::codec::TestCodecs.encoder(rung, 1).unwrap();
        let au = encoder.push(&[128; 12], 0).unwrap().pop().unwrap().data;
        let frame = |n, key| Frame { frame: n, key, capture_us: u64::from(n), data: au.clone() };
        let alive = |waiting_for: &str| assert_eq!(panicked.load(Ordering::Relaxed), 0, "{waiting_for}: a decode worker panicked");
        let mut slots = BTreeMap::new();
        decoders.frame(1, stream::CAMERA_HIGH, frame(1, true));
        {
            // Registration and the decoder name precede push. No picture can be published yet.
            let mut blocked = gate.0.lock().unwrap();
            while !*blocked {
                blocked = gate.1.wait_timeout(blocked, Duration::from_millis(10)).unwrap().0;
                alive("waiting for peer 1 to block");
                match messages.try_recv() {
                    Ok(UiMsg::DecoderStarted { peer, pictures, .. }) => { slots.insert(peer, pictures); }
                    Ok(UiMsg::Decoder { name, .. }) if name == "gated decoder" => {}
                    Err(_) => {}
                    Ok(UiMsg::Event(CallEvent::Problem { what, .. })) => panic!("waiting for peer 1 to block: {what}"),
                    Ok(_) => panic!("waiting for peer 1 to block: an unexpected message"),
                }
            }
        }
        assert!(slots.values().all(|pictures| pictures.take().is_none()), "peer 1 must not publish a picture while blocked in push");
        let mut next = |waiting_for: &str| loop {
            for (&peer, pictures) in &slots {
                if let Some((_, capture_us, _)) = pictures.take() {
                    return Some((peer, capture_us));
                }
            }
            match messages.recv_timeout(Duration::from_millis(10)) {
                Ok(UiMsg::DecoderStarted { peer, pictures, .. }) => { slots.insert(peer, pictures); }
                Ok(UiMsg::WorkerDone) => return None,
                Ok(UiMsg::Event(CallEvent::Problem { what, .. })) => panic!("{waiting_for}: {what}"),
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => alive(waiting_for),
                Err(RecvTimeoutError::Disconnected) => panic!("{waiting_for}: every sender is gone"),
            }
        };

        decoders.frame(2, stream::CAMERA_LOW, frame(1, true));
        assert_eq!(next("waiting for peer 2"), Some((2, 1)), "peer 2 should show a picture while peer 1 is blocked");
        *gate.0.lock().unwrap() = false;
        gate.1.notify_one();
        assert_eq!(next("waiting for peer 1"), Some((1, 1)), "releasing peer 1 should deliver its picture");
        let routes: Vec<_> = decoders.returned_frames.try_iter().map(|(peer, stream, _)| (peer, stream)).collect();
        assert_eq!(routes, [(2, stream::CAMERA_LOW), (1, stream::CAMERA_HIGH)], "each buffer must go back to the peer and stream it came from");

        decoders.leave(1);
        assert_eq!(next("waiting for peer 1 to exit"), None, "leaving should end peer 1's worker");
        assert_eq!(shared.workers.load(Ordering::Relaxed), 1, "only peer 2's worker should remain");
        decoders.frame(2, stream::CAMERA_LOW, frame(2, false));
        assert_eq!(next("waiting for peer 2's delta"), Some((2, 2)), "peer 2 should keep its open decoder");
        decoders.frame(1, stream::CAMERA_HIGH, frame(2, false));
        decoders.frame(1, stream::CAMERA_HIGH, frame(3, true));
        assert_eq!(next("waiting for peer 1 to rejoin"), Some((1, 3)), "a rejoined peer should start decoding at its new key");
        drop(decoders);
        for _ in 0..2 {
            assert_eq!(next("waiting for decoder shutdown"), None, "dropping both senders should end both workers");
        }
    }
}
