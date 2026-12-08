//! One worker owns the shared app's source and each incoming voice and share decoder.
use super::share_audio::{ShareSound, ShareSoundDecoder, ShareSoundSource, ShareStreamEncoder, StreamPacket};
use super::voice::{PeerTap, TapWrite, VoiceDecoder};
use super::{PeerId, Shared, Spawn, UiMsg};
use makepad_teamtalk::jitter::{JitterRing, RING};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};

/// A 32-slot ring holds 8 groups. At 64 waiting groups a single track is 2.56 s
/// behind playout. Keep at most 65 payloads (under 80 KB) per stalled share.
pub(super) const SOUND_PENDING_MAX: usize = 64;
/// At 20 ms per frame the voice ring has 640 ms of playable slots. The comparison
/// below admits the last slot when RING - 1 frames are already pending.
pub(super) const VOICE_PENDING_MAX: usize = RING - 1;
/// A Town source buffers up to one second (25 groups). Room for that burst lets
/// the network worker select the newest groups until it itself stalls for over a second.
pub(super) const SOUND_FEED_GROUPS: usize = 32;

pub(super) struct VoiceDest {
    pub ring: Arc<JitterRing>,
    /// The network mixer has its own single-consumer ring while guest bridging is active.
    pub bridge_ring: std::sync::OnceLock<Arc<JitterRing>>,
    pub counts: Arc<VoiceDecodeCounts>,
    /// This voice's 16 kHz transcript tap: unallocated until remote transcription first turns on.
    pub tap: std::sync::OnceLock<Arc<PeerTap>>,
}

impl VoiceDest {
    pub fn new(ring: Arc<JitterRing>, counts: Arc<VoiceDecodeCounts>) -> Self {
        Self { ring, bridge_ring: Default::default(), counts, tap: Default::default() }
    }

    /// The same speaker without the bridge: same ring, counts and transcript tap.
    pub fn unbridged(&self) -> Self {
        let next = Self::new(self.ring.clone(), self.counts.clone());
        if let Some(tap) = self.tap.get() { let _ = next.tap.set(tap.clone()); }
        next
    }
}

#[derive(Default)]
pub(super) struct VoiceDecodeCounts {
    pub late: AtomicU64,
    pub bad: AtomicU64,
    pub concealed: AtomicU64,
}

/// Net alone admits work. Each listening interval has its own pending count, including
/// jobs still in the worker when the stream is detached and another takes its place.
pub(super) struct Pending {
    count: Arc<AtomicUsize>,
    peer: PeerId,
    kind: &'static str,
    max: usize,
    streak: u64,
}

impl Pending {
    pub fn new(peer: PeerId, kind: &'static str, max: usize) -> Self {
        Self { count: Arc::default(), peer, kind, max, streak: 0 }
    }

    pub fn send(&mut self, tx: &Sender<SoundJob>, job: impl FnOnce(Arc<AtomicUsize>) -> SoundJob) -> bool {
        if self.count.load(Ordering::Relaxed) > self.max {
            if self.streak == 0 { eprintln!("{} from {}: sound worker queue full", self.kind, self.peer); }
            self.streak += 1;
            return false;
        }
        self.end_drops();
        self.count.fetch_add(1, Ordering::Relaxed);
        if tx.send(job(self.count.clone())).is_err() {
            self.count.fetch_sub(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    fn end_drops(&mut self) {
        if self.streak != 0 {
            eprintln!("{} from {}: dropped {} datagrams while the sound worker queue was full", self.kind, self.peer, self.streak);
            self.streak = 0;
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) { self.end_drops(); }
}

pub(super) enum SoundJob {
    Attach { input: Box<dyn ShareSoundSource>, tx: SyncSender<StreamPacket>, mask: Arc<AtomicU8>, loss: Arc<AtomicU8> },
    Detach,
    Pump,
    Datagram { pending: Arc<AtomicUsize>, sound: Arc<ShareSound>, seq: u32, restart: bool, payload: Vec<u8> },
    Voice { pending: Arc<AtomicUsize>, dest: Arc<VoiceDest>, seq: u32, flags: u8, payload: Vec<u8> },
    ForgetVoice(Arc<VoiceDest>),
    MoveVoice(Arc<VoiceDest>, Arc<VoiceDest>),
    Stop,
}

#[derive(Clone)]
pub(super) struct SoundWorker {
    pub tx: Sender<SoundJob>,
    jobs: Arc<Mutex<Option<Receiver<SoundJob>>>>,
    pub dropped: Arc<AtomicU64>,
}

impl SoundWorker {
    pub fn channel() -> Self {
        let (tx, rx) = channel();
        Self { tx, jobs: Arc::new(Mutex::new(Some(rx))), dropped: Arc::default() }
    }

    pub fn start(&self, spawn: &Spawn, shared: &Arc<Shared>, ui: &Sender<UiMsg>,
        signal: &Arc<dyn Fn() + Send + Sync>, wake: Arc<dyn Fn() + Send + Sync>) {
        let jobs = self.jobs.lock().unwrap().take();
        if let Some(rx) = jobs {
            let _ = ui.send(UiMsg::SoundStarted);
            let worker = self.clone();
            let taps = shared.clone();
            super::spawn_worker(spawn, "call sound", shared.clone(), ui.clone(), signal.clone(),
                move || worker.run(rx, || wake(), &taps));
        }
    }

    pub fn detach(&self) {
        if self.jobs.lock().unwrap().is_none() { let _ = self.tx.send(SoundJob::Detach); }
    }

    fn run(self, rx: Receiver<SoundJob>, wake_net: impl Fn(), shared: &Shared) {
        let mut source: Option<Encoding> = None;
        let mut decoders = HashMap::new();
        let mut voices = HashMap::new();
        let mut packets = VecDeque::new();
        loop {
            #[cfg(test)]
            let first = match super::test_clock::tick() {
                Some(true) => match rx.try_recv() { Ok(job) => Some(job), Err(_) => continue },
                Some(false) => break,
                None => rx.recv().ok(),
            };
            #[cfg(not(test))]
            let first = rx.recv().ok();
            for job in first.into_iter().chain(rx.try_iter()) {
                match job {
                    SoundJob::Attach { mut input, tx, mask, loss } => {
                        let jobs = self.tx.clone();
                        input.set_wake(Arc::new(move || { let _ = jobs.send(SoundJob::Pump); }));
                        source = Some(Encoding { input, tx, mask, loss, encoder: ShareStreamEncoder::new(), streak: 0 });
                    }
                    SoundJob::Detach => source = None,
                    SoundJob::Pump => {}
                    SoundJob::Datagram { pending, sound, seq, restart, payload } => {
                        let (_, decoder) = decoders.entry(Arc::as_ptr(&sound))
                            .or_insert_with(|| (sound.clone(), ShareSoundDecoder::new()));
                        decoder.receive(seq, restart, &payload, &sound);
                        pending.fetch_sub(1, Ordering::Relaxed);
                    }
                    SoundJob::Voice { pending, dest, seq, flags, payload } => {
                        let decoder = voices.entry(Arc::as_ptr(&dest)).or_insert_with(VoiceDecoder::default);
                        // The call-wide switch goes off on the UI thread before any per-peer switch.
                        let tap = dest.tap.get().filter(|tap| shared.remote_taps.load(Ordering::Acquire) && tap.is_on())
                            .map(|tap| TapWrite { tap, now_us: shared.now_us() });
                        let result = decoder.insert_with_tap(&dest.ring, dest.bridge_ring.get().map(Arc::as_ref), tap, seq, flags, &payload);
                        if result.bad { dest.counts.bad.fetch_add(1, Ordering::Relaxed); }
                        if result.late { dest.counts.late.fetch_add(1, Ordering::Relaxed); }
                        if result.concealed != 0 { dest.counts.concealed.fetch_add(result.concealed.into(), Ordering::Relaxed); }
                        pending.fetch_sub(1, Ordering::Relaxed);
                    }
                    SoundJob::ForgetVoice(dest) => {
                        voices.remove(&Arc::as_ptr(&dest));
                    }
                    SoundJob::MoveVoice(old, new) => {
                        if let Some(decoder) = voices.remove(&Arc::as_ptr(&old)) {
                            voices.insert(Arc::as_ptr(&new), decoder);
                        }
                    }
                    SoundJob::Stop => return,
                }
            }
            if let Some(source) = source.as_mut() {
                while let Some(record) = source.input.pop() {
                    source.encoder.push(record.rate, record.gen, record.t_ns, &record.pcm,
                        source.mask.load(Ordering::Relaxed), source.loss.load(Ordering::Relaxed), &mut packets);
                    for mut packet in packets.drain(..) {
                        packet.restart |= source.streak != 0;
                        match source.tx.try_send(packet) {
                            Ok(()) => {
                                source.end_drops();
                                wake_net();
                            }
                            Err(TrySendError::Full(_)) => {
                                if source.streak == 0 { eprintln!("share sound: network worker queue full"); }
                                source.streak += 1;
                                self.dropped.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(TrySendError::Disconnected(_)) => break,
                        }
                    }
                }
            }
            decoders.retain(|_, (sound, _)| Arc::strong_count(sound) > 1);
        }
    }
}

struct Encoding {
    input: Box<dyn ShareSoundSource>,
    tx: SyncSender<StreamPacket>,
    mask: Arc<AtomicU8>,
    loss: Arc<AtomicU8>,
    encoder: ShareStreamEncoder,
    streak: u64,
}

impl Encoding {
    fn end_drops(&mut self) {
        if self.streak != 0 {
            eprintln!("share sound: dropped {} groups while the network worker queue was full", self.streak);
            self.streak = 0;
        }
    }
}

impl Drop for Encoding {
    fn drop(&mut self) { self.end_drops(); }
}
