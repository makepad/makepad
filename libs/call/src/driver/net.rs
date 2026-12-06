//! The network worker: the call's mesh, every participant's link, the voice ring from the input
//! callback, encoded video from the encoder, and whole frames to the decoder.

use super::bridge::VoiceBridge;
use super::decode::Decoders;
use super::encode::Encoded;
use super::share_audio::{rung_wire_bps, ShareSound, StreamPacket, GROUP_SLOTS, RUNGS};
use super::sound::{Pending, SoundJob, SoundWorker, VoiceDecodeCounts, VoiceDest, SOUND_PENDING_MAX, VOICE_PENDING_MAX};
use super::voice::{AudioLevels, MixControl, PeerTap, PeerTranscriptTap, SourceLevel, VoiceFrames, VoiceMarks};
use super::{CallConfig, CallEvent, GuestMediaMode, NetCommand, PeerId, PeerStats, Received, Shared, UiMsg};
use super::{EncodedSource, VideoCaps, View};
use crate::guard::{estimate_for, share_frame_bits, video_ask, VOICE_BPS};
use crate::mesh::{MediaState, Mesh};
use crate::session::{sender_tag, Event, Peer, ReceiveOutcome};
use crate::wire::{share_sound_flags, stream, voice_flags, Header, Voice};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The longest the worker sleeps: voice frames and encoded video wait at most this for it.
const MAX_WAIT_US: u64 = 2_000;
const STATS_US: u64 = 250_000;
const SOUND_PROBE_WAIT_US: u64 = 1_000_000;
const SOUND_PROBE_WAIT_MAX_US: u64 = 16_000_000;
const SOUND_RESUME_HOLD_US: u64 = 5_000_000;
const SOUND_CLEAR_QUEUE_US: u64 = 10_000;
/// How often the link streams' caps follow the media rate (each walks the last second's sends).
const CAP_US: u64 = 50_000;
/// Media from someone not joined yet is kept this long and opened when they join: their first
/// pictures race the answer that makes us join them (a datagram is quicker than the link's
/// stream). Past it, nothing is lost for good: the receiver asks for a key frame, a round trip
/// late.
const EARLY_US: u64 = 1_000_000;
const MAX_EARLY_DATAGRAMS: usize = 256;
/// The least the link stream keeps while media flows, so its messages (the call's own signalling
/// among them) never stall.
const STREAM_FLOOR_BPS: u64 = 64_000;

/// The estimate this link is asked to reach: every stream it carries, fully fed.
fn link_wanted(camera_demand: u64, share_wanted: Option<u64>, sound_wanted: u64) -> u64 {
    let Some(share) = share_wanted else { return estimate_for(camera_demand) };
    // The share already reserves voice. Only add the camera and its ten percent headroom.
    let camera = camera_demand.saturating_add(camera_demand.div_ceil(9));
    share.saturating_add(sound_wanted).saturating_add(camera)
}

struct ReceivedAudio {
    dest: Arc<VoiceDest>,
    pending: Pending,
    jobs: Sender<SoundJob>,
    level: Arc<SourceLevel>,
}

impl ReceivedAudio {
    fn stop_bridging(&mut self) {
        if self.dest.bridge_ring.get().is_none() { return }
        // Jobs already queued finish against the old destination. The speaker keeps the same
        // ring and decoder history, while future packets no longer feed the bridge.
        let next = Arc::new(self.dest.unbridged());
        let old = std::mem::replace(&mut self.dest, next.clone());
        let _ = self.jobs.send(SoundJob::MoveVoice(old, next));
    }
}

#[derive(Default)]
struct VoiceCounts {
    decoded: Arc<VoiceDecodeCounts>,
    frames: u64,
    voiced: u64,
    bytes: u64,
    dropped: u64,
}

impl Drop for ReceivedAudio {
    fn drop(&mut self) {
        let _ = self.jobs.send(SoundJob::ForgetVoice(self.dest.clone()));
    }
}

/// With a sender: switch this voice's tap on and hand a fresh reader over (allocating the tap
/// once). Without: switch it off. A reader the receiver no longer takes switches itself off.
fn offer_transcript_tap(taps: &Option<Sender<(PeerId, PeerTranscriptTap)>>, id: PeerId, dest: &VoiceDest) {
    match taps {
        Some(tx) => {
            let tap = dest.tap.get_or_init(|| Arc::new(PeerTap::new()));
            let _ = tx.send((id, PeerTranscriptTap::open(tap)));
        }
        None => if let Some(tap) = dest.tap.get() { tap.switch_off(); },
    }
}

struct SendAudio {
    rebase: bool,
    next_loss_at: u64,
    frames: VoiceFrames,
    seq_base: u32,
    last_sent: Option<u64>,
}

pub(super) struct SoundFeed {
    pub rx: Receiver<StreamPacket>,
    pub mask: Arc<AtomicU8>,
    pub loss: Arc<AtomicU8>,
}

struct SoundSend {
    feed: SoundFeed,
    dropped: u64,
    newest: VecDeque<StreamPacket>,
    seq_offset: Option<u32>,
    next_loss_at: u64,
}

impl SoundSend {
    fn collect(&mut self, next_seq: &mut Option<u32>) {
        while let Ok(mut packet) = self.feed.rx.try_recv() {
            if packet.payloads.iter().all(Vec::is_empty) { continue; }
            // A fresh encoder can start at zero. Keep one wire sequence across sources so
            // in-flight frames from a previous attachment lie behind the new ring's reader.
            let offset = *self.seq_offset.get_or_insert_with(|| next_seq.map_or(0, |next| next.wrapping_sub(packet.seq)));
            packet.seq = packet.seq.wrapping_add(offset);
            *next_seq = Some(packet.seq.wrapping_add(GROUP_SLOTS));
            if self.newest.len() == 3 {
                let stale = self.newest.pop_front().unwrap();
                self.newest.front_mut().unwrap().restart |= stale.restart;
                self.dropped += 1;
            }
            self.newest.push_back(packet);
        }
    }
}

#[derive(Default)]
struct Subscription {
    panel: View,
    announced: View,
    due: u64,
}

impl Subscription {
    fn set(&mut self, now: u64, view: View) {
        if self.panel == view { return; }
        // Call::watch_share queues openings and closings synchronously on the reliable link.
        if !self.panel.open() || !view.open() { self.announced = view; }
        self.panel = view;
        let grows = u64::from(view.width) * u64::from(view.height) > u64::from(self.announced.width) * u64::from(self.announced.height)
            || view.fps > self.announced.fps;
        self.due = now + if !view.open() { 0 } else if grows { 300_000 } else { 1_000_000 };
    }

    fn changed(&mut self, now: u64) -> Option<View> {
        if self.panel == self.announced || now < self.due { return None; }
        self.announced = self.panel;
        Some(self.panel)
    }
}

// One fps is the floor, even when a single picture takes longer than a second to send.
const SHARE_UP_STEPS: [u32; 5] = [30, 15, 10, 5, 2];
const SHARE_UP_WAIT_US: u64 = crate::rate::DELIVERY_WINDOW_US;

// The camera ladder's UP_WAIT_US: a climb held this long restores the initial wait.
const SOUND_CLIMB_HELD_US: u64 = 10_000_000;
// The camera ladder's MAX_UP_WAIT_US: repeated short-lived climbs can delay the next by up to a minute.
const SOUND_UP_WAIT_MAX_US: u64 = 60_000_000;

// The plan proposes a twelfth for sound and one second to drain queued picture bits.
// Main will settle both from the shaped-link runs.
const SOUND_SHARE: u64 = 12;
const KEY_WINDOW_US: u64 = 1_000_000;

/// A term that changes while the rung stays is logged at most this often, so a share whose need
/// sits at the crossing does not write a line for every group.
const SOUND_TERM_LINE_US: u64 = 1_000_000;

/// Whether the rung line is written: the first choice and every rung change at once, a changed
/// term once `SOUND_TERM_LINE_US` has passed since the last line.
fn sound_line_due(last: Option<(&'static str, u64)>, rung_changed: bool, term: &'static str, now: u64) -> bool {
    match last {
        None => true,
        Some((last, at)) => rung_changed || (last != term && now >= at.saturating_add(SOUND_TERM_LINE_US)),
    }
}

fn sound_target(available: u64, wanted_bps: u64, queued_bits: u64, opening: bool) -> (u64, &'static str) {
    let floor = rung_wire_bps(0);
    if opening { return (floor, "floor"); }
    let queue_bps = u128::from(queued_bits) * 1_000_000 / u128::from(KEY_WINDOW_US);
    let need = wanted_bps.saturating_add(u64::try_from(queue_bps).unwrap_or(u64::MAX));
    let spare = available.saturating_sub(need);
    let share = available / SOUND_SHARE;
    let target = spare.max(share).max(floor);
    let term = if target == floor { "floor" } else if target == share { "S/12" } else { "S − need" };
    (target, term)
}

#[derive(Clone, Copy)]
struct SoundRung {
    index: usize,
    up_since: Option<u64>,
    up_wait_us: u64,
    climbed_at: Option<u64>,
}

impl Default for SoundRung {
    fn default() -> Self {
        Self { index: 0, up_since: None, up_wait_us: SHARE_UP_WAIT_US, climbed_at: None }
    }
}

fn step_rung(mut rung: SoundRung, target: u64, now: u64) -> SoundRung {
    if rung.climbed_at.is_some_and(|at| now.saturating_sub(at) >= SOUND_CLIMB_HELD_US) {
        rung.up_wait_us = SHARE_UP_WAIT_US;
        rung.climbed_at = None;
    }
    if rung_wire_bps(rung.index) > target {
        if rung.climbed_at.take().is_some() {
            rung.up_wait_us = (2 * rung.up_wait_us).min(SOUND_UP_WAIT_MAX_US);
        }
        rung.index = (1..rung.index).rfind(|&r| rung_wire_bps(r) <= target).unwrap_or(0);
        rung.up_since = None;
        return rung;
    }
    let fits_up = |r| r < RUNGS && rung_wire_bps(r) * 10 <= target.saturating_mul(9);
    if !fits_up(rung.index + 1) {
        rung.up_since = None;
    } else if now.saturating_sub(*rung.up_since.get_or_insert(now)) >= rung.up_wait_us {
        rung.index += 1;
        rung.climbed_at = Some(now);
        rung.up_since = fits_up(rung.index + 1).then_some(now);
    }
    rung
}

fn sound_payload(payloads: &[Vec<u8>; RUNGS], rung: usize) -> &[u8] {
    payloads[..=rung].iter().rev().chain(&payloads[rung + 1..])
        .find(|p| !p.is_empty()).expect("collect kept a group with sound")
}

fn expected_loss(watchers: impl IntoIterator<Item = (bool, f64)>) -> u8 {
    let worst = watchers.into_iter().filter(|(takes_sound, _)| *takes_sound)
        .map(|(_, loss)| loss).fold(0.0, f64::max);
    (100.0 * worst).round().min(20.0) as u8
}

const COST_RISE: f64 = 0.5;
const COST_FALL_HALF_LIFE_US: f64 = 500_000.0;
const MIN_FRAME_BITS: u64 = 1_000;

/// Average encoded P-frame bits. Keys drain through the pacer and do not set the capture rate.
#[derive(Default)]
struct FrameCost {
    p_bits: Option<f64>,
    at_us: u64,
}

impl FrameCost {
    fn observe(&mut self, now: u64, bits: u64, key: bool) {
        if key { return; }
        let bits = bits as f64;
        let p = self.p_bits.get_or_insert(bits);
        if bits > *p {
            *p += (bits - *p) * COST_RISE;
        } else if bits < *p {
            let elapsed = now.saturating_sub(self.at_us) as f64;
            *p += (bits - *p) * (1.0 - (-elapsed / COST_FALL_HALF_LIFE_US).exp2());
        }
        self.at_us = now;
    }

    fn bits(&self) -> Option<u64> { self.p_bits.map(|bits| (bits.ceil() as u64).max(MIN_FRAME_BITS)) }

    fn reset(&mut self) { *self = Self::default(); }
}

struct Share {
    source: Box<dyn EncodedSource>,
    popped: u64,
    delivered: u64,
    slow: Option<(PeerId, u64)>,
    logged_slow: Option<PeerId>,
    cost: FrameCost,
    caps: VideoCaps,
    want: View,
    // Earliest time each higher step may be requested while it continues to fit.
    up_at: [Option<u64>; SHARE_UP_STEPS.len()],
    kbps: u32,
    wanted_bps: u64,
    keys: crate::video::KeyGate,
    // A key has been requested from the source and no packet has popped since.
    key_asked: bool,
}

impl Share {
    fn new(caps: VideoCaps, mut source: Box<dyn EncodedSource>, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        source.set_wake(wake);
        source.want(0, 0, 0);
        Self {
            source, popped: 0, delivered: 0, slow: None, logged_slow: None,
            cost: FrameCost::default(), caps, want: View::default(), up_at: [None; SHARE_UP_STEPS.len()],
            kbps: 0, wanted_bps: 0, keys: Default::default(), key_asked: false,
        }
    }

    fn report_delivered(&mut self, queued: usize) {
        // Each watcher's queued originals are a suffix of the pictures popped from this source.
        let delivered = self.popped.saturating_sub(queued as u64);
        if delivered > self.delivered {
            self.delivered = delivered;
            self.source.delivered(delivered);
        }
    }

    fn log_slow_watcher(&mut self, now: u64, slowest: Option<(PeerId, u64)>, next_slowest: Option<u64>) {
        let Some(((peer, rate), next)) = slowest.zip(next_slowest).filter(|((_, rate), next)| rate.saturating_mul(2) < *next) else {
            self.slow = None;
            return;
        };
        match self.slow {
            Some((id, since)) if id == peer => {
                if self.logged_slow != Some(peer) && now.saturating_sub(since) >= crate::rate::DELIVERY_WINDOW_US {
                    let (a, b) = (rate as f64 / 1_000_000.0, next as f64 / 1_000_000.0);
                    eprintln!("share: watcher {peer} holds the pace at {a:.2} Mbit/s; the next slowest has {b:.2} Mbit/s");
                    self.logged_slow = Some(peer);
                }
            }
            _ => self.slow = Some((peer, now)),
        }
    }

    fn frame_bits(&self, panel: View) -> u64 {
        self.cost.bits().filter(|_| panel.width == self.want.width && panel.height == self.want.height)
            .unwrap_or_else(|| share_frame_bits(panel.width, panel.height))
    }

    fn frame_rate(&mut self, now: u64, max_fps: u64) -> u32 {
        for (step, up_at) in SHARE_UP_STEPS.into_iter().zip(&mut self.up_at) {
            if u64::from(step) > max_fps {
                *up_at = None;
            } else if !self.want.open() || step <= self.want.fps || now >= *up_at.get_or_insert_with(|| now.saturating_add(SHARE_UP_WAIT_US)) {
                return step;
            }
        }
        1
    }

    fn plan(&mut self, now: u64, mut want: View, prior_bits: u64, rate: u64, key: bool) -> bool {
        let resized = self.want.width != want.width || self.want.height != want.height;
        if resized {
            self.cost.reset();
            self.up_at.fill(None);
        }
        if want.open() {
            if resized || !self.want.open() { self.keys.request(); }
            let frame_bits = self.cost.bits().unwrap_or(prior_bits);
            let ask = video_ask(rate);
            let ask_kbps = (ask / 1_000).clamp(1, u64::from(u32::MAX));
            self.wanted_bps = estimate_for(frame_bits.saturating_mul(u64::from(want.fps)));
            if !self.source.paced_by_delivery() {
                // The encoder takes whole kbit/s. Only count bits available to both it and the link.
                let budget = ask.min(ask_kbps * 1_000);
                want.fps = self.frame_rate(now, (budget / frame_bits).min(u64::from(want.fps)));
            }
            if self.want.open() && want.fps != self.want.fps {
                eprintln!("share fps {} -> {} at {:.1} Mbit/s", self.want.fps, want.fps, rate as f64 / 1_000_000.0);
            }
            // A slow link lowers the frame rate, never the picture: every frame keeps a full frame's
            // bits, the one-fps floor included, and the pacer takes as long as the link needs.
            let kbps = ask_kbps.max((frame_bits * u64::from(want.fps)).div_ceil(1_000)).min(u64::from(u32::MAX)) as u32;
            // Publish the initial bitrate before demand can wake the source's encoder.
            if self.kbps != kbps { self.source.set_kbps(kbps); self.kbps = kbps; }
        }
        if self.want != want {
            self.source.want(want.width, want.height, want.fps);
            self.want = want;
        }
        if !want.open() { self.kbps = 0; self.wanted_bps = 0; return false; }
        if key { self.keys.request(); }
        if !self.key_asked && self.keys.take_after(now, crate::session::SHARE_RETRY_US) {
            self.source.key_now();
            self.key_asked = true;
        }
        true
    }

    fn admit(&mut self, now: u64) -> Option<super::codec::Packet> {
        let packet = self.source.pop()?;
        self.popped += 1;
        self.key_asked = false;
        if !packet.key && self.cost.p_bits.is_none() {
            // Replacing the pixel prior with evidence is immediate, even on a brand-new clock.
            self.up_at.fill(Some(now));
        }
        self.cost.observe(now, packet.data.len() as u64 * 8, packet.key);
        if packet.key {
            self.keys.made_key(now);
            self.keys.withdraw();
        }
        Some(packet)
    }

    fn next(&mut self, now: u64, want: View, prior_bits: u64, rate: u64, key: bool, ready: bool) -> Option<super::codec::Packet> {
        // While every viewer is backed up, the source can supersede unencoded pictures.
        // One slow link must not stall the other viewers.
        if !self.plan(now, want, prior_bits, rate, key) || !ready { return None; }
        self.admit(now)
    }
}

impl Drop for Share {
    fn drop(&mut self) { self.source.want(0, 0, 0); }
}

struct NetPeer {
    id: PeerId,
    media_mode: Option<GuestMediaMode>,
    sharing: bool,
    tag: u16,
    voice: bool,
    view: View,
    // Count at the start of this viewing interval. The pacer counts a key at its last fragment.
    keys_at_open: u64,
    sound: bool,
    sound_rung: SoundRung,
    sound_pinned: bool,
    /// The term the last rung line named, and when it was written.
    sound_term: Option<(&'static str, u64)>,
    sound_restart: bool,
    sound_sent_at: Option<u64>,
    sound_suspended: bool,
    sound_probe_at: u64,
    sound_probe_wait_us: u64,
    sound_probe: Option<u64>,
    sound_resumed_at: Option<u64>,
    sound_dropped: u64,
    listening: Option<u64>,
    listen: Option<Arc<ShareSound>>,
    legacy_sound_logged: bool,
    sound_pending: Pending,
    watch: Subscription,
    out: super::LinkOut,
    /// What the link had no room for yet, in order, with the time each was queued. Never dropped.
    /// It can't quietly build latency: its oldest age counts as pacer delay, so the guard skips
    /// pictures while it lasts, and the session stamped each datagram before it, so the wait
    /// shows as path delay and the rate backs off.
    backlog: VecDeque<(u64, Vec<u8>)>,
    full: u64,
    gone: bool,
    cap: Option<Arc<AtomicU64>>,
    audio: Option<ReceivedAudio>,
    voice_counts: VoiceCounts,
    marks: Arc<VoiceMarks>,
    levels: Arc<AudioLevels>,
    heard: bool,
    /// The longest any datagram had waited in the backlog since the last stats.
    backlog_peak_us: u64,
}

impl NetPeer {
    fn wants_sound(&self) -> bool { self.sound && self.view.open() && !self.gone }

    fn end_sound_probe(&mut self, peer: &mut Peer) {
        if self.sound_probe.take().is_some() { peer.end_sound_probe(); }
    }

    fn set_sound_rung(&mut self, peer: &Peer, now: u64, estimate: u64, mic: u64, wanted: u64) {
        let available = estimate.saturating_sub(mic);
        let queued = peer.share_queued_bits();
        let opening = peer.stats.share_keys_sent == self.keys_at_open;
        let (target, term) = sound_target(available, wanted, queued, opening);
        let old = self.sound_rung.index;
        if !self.sound_pinned { self.sound_rung = step_rung(self.sound_rung, target, now); }
        let new = self.sound_rung.index;
        if sound_line_due(self.sound_term, old != new, term, now) {
            let pin = if self.sound_pinned { " pinned" } else { "" };
            eprintln!("share sound to {}: rung {old} -> {new}{pin}, target {target} bit/s, estimate {estimate} bit/s, S {available} bit/s, term {term}, wanted {wanted} bit/s, queued {queued} bits", self.id);
            self.sound_term = Some((term, now));
        }
    }

    fn reset_sound_rung(&mut self, up_wait_us: u64) {
        if !self.sound_pinned { self.sound_rung = SoundRung { up_wait_us, ..SoundRung::default() }; }
        self.sound_term = None;
    }

    fn reset_sound(&mut self, peer: &mut Peer) {
        self.reset_sound_rung(SHARE_UP_WAIT_US);
        self.sound_restart = true;
        self.sound_suspended = false;
        self.sound_probe_at = 0;
        self.sound_probe_wait_us = SOUND_PROBE_WAIT_US;
        self.end_sound_probe(peer);
        self.sound_resumed_at = None;
    }

    fn sound_wanted(&self, source_attached: bool) -> u64 {
        if self.sound && source_attached { rung_wire_bps(RUNGS - 1) } else { 0 }
    }

    fn sound_flowing(&self, now: u64) -> u64 {
        if self.sound_sent_at.is_some_and(|at| now.saturating_sub(at) < 1_000_000) { rung_wire_bps(self.sound_rung.index) } else { 0 }
    }
}

#[derive(Default)]
struct NetState {
    relay_packets: Vec<Vec<u8>>,
    events: Vec<(PeerId, Event)>,
    out: Vec<(PeerId, Vec<u8>)>,
    payload: Vec<u8>,
    last_stats: u64,
    last_cap: u64,
}

pub(super) struct Net {
    shared: Arc<Shared>,
    inlet: Arc<Mutex<Receiver<Received>>>,
    commands: Receiver<NetCommand>,
    video: Receiver<Encoded>,
    decoders: Decoders,
    audio: Option<SendAudio>,
    next_audio_seq: u32,
    voice_bridge: VoiceBridge,
    share_relays: BTreeMap<PeerId, Vec<(PeerId, bool)>>,
    spawn: super::Spawn,
    mix: Option<MixControl>,
    share: Option<Share>,
    share_sound: Option<SoundSend>,
    share_sound_rung: Option<usize>,
    next_sound_seq: Option<u32>,
    sound_worker: SoundWorker,
    /// Where each remote voice's transcript tap goes while remote transcription is on.
    transcript_taps: Option<Sender<(PeerId, PeerTranscriptTap)>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    ui: Sender<UiMsg>,
    signal: Arc<dyn Fn() + Send + Sync>,
    call_id: [u8; 16],
    mesh: Mesh<PeerId>,
    peers: Vec<NetPeer>,
    scratch_events: Vec<Event>,
    /// Non-audio media no joined peer could open, in arrival order, with the arrival time.
    early: VecDeque<(u64, u64, u16, Vec<u8>)>,
    /// Unclaimed early media evicted by age or queue length.
    strays: u64,
}

impl Net {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        config: &CallConfig,
        shared: Arc<Shared>,
        inlet: Arc<Mutex<Receiver<Received>>>,
        commands: Receiver<NetCommand>,
        video: Receiver<Encoded>,
        decoders: Decoders,
        sound_worker: SoundWorker,
        doorbell: SyncSender<Received>,
        ui: Sender<UiMsg>,
        signal: Arc<dyn Fn() + Send + Sync>,
    ) -> Net {
        Net {
            shared,
            inlet,
            commands,
            video,
            decoders,
            audio: None,
            next_audio_seq: 0,
            voice_bridge: Default::default(),
            share_relays: BTreeMap::new(),
            spawn: config.spawn.clone(),
            mix: None,
            share: None,
            share_sound: None,
            share_sound_rung: config.share_sound_rung.map(|rung| rung.min(RUNGS - 1)),
            next_sound_seq: None,
            sound_worker,
            transcript_taps: None,
            wake: Arc::new(move || super::ring(&doorbell)),
            ui,
            signal,
            call_id: config.call_id,
            mesh: Mesh::new(&config.call_id, &config.my_pub),
            peers: Vec::new(),
            scratch_events: Vec::with_capacity(1),
            early: VecDeque::new(),
            strays: 0,
        }
    }

    fn tell(&self, event: CallEvent) {
        let _ = self.ui.send(UiMsg::Event(event));
        (self.signal)();
    }

    fn try_peer(&mut self, now: u64, read_us: u64, id: PeerId, datagram: &[u8], events: &mut Vec<(PeerId, Event)>) -> ReceiveOutcome {
        self.scratch_events.clear();
        let outcome = self.mesh.try_receive(now, read_us, &id, datagram, &mut self.scratch_events);
        if outcome == ReceiveOutcome::Opened {
            events.extend(self.scratch_events.drain(..).map(|event| (id, event)));
        }
        outcome
    }

    fn receive(&mut self, now: u64, read_us: u64, datagram: &[u8], events: &mut Vec<(PeerId, Event)>) {
        // An empty datagram is a doorbell: something else is waiting for this worker.
        let Some((header, _)) = Header::parse(datagram) else { return };
        // Only authentication (including an authenticated replay) identifies the sender.
        let mut first_bad_tag = None;
        let mut first_refused = None;
        for i in 0..self.peers.len() {
            if self.peers[i].tag != header.src { continue; }
            let id = self.peers[i].id;
            match self.try_peer(now, read_us, id, datagram, events) {
                ReceiveOutcome::Opened | ReceiveOutcome::Replayed => return,
                ReceiveOutcome::BadTag => { first_bad_tag.get_or_insert(id); }
                ReceiveOutcome::Refused => { first_refused.get_or_insert(id); }
            }
        }
        // Voice that waited for a join would only play late; pictures wait for their key frame.
        if !stream::is_audio(header.stream) && header.stream != stream::SHARE_AUDIO {
            while self.early.len() >= MAX_EARLY_DATAGRAMS {
                self.early.pop_front();
                self.strays += 1;
            }
            self.early.push_back((now, read_us, header.src, datagram.to_vec()));
        } else if let Some(id) = first_bad_tag {
            self.mesh.note_bad_tag(&id);
        } else if let Some(id) = first_refused {
            self.mesh.note_refused(&id);
        }
    }

    /// Opens the early media of someone who just joined, at the times it arrived, so their first
    /// key frame and the path's delays are as if they had been joined all along.
    fn claim_early(&mut self, peer: PeerId, tag: u16, events: &mut Vec<(PeerId, Event)>) {
        if self.early.is_empty() { return; }
        let mut rest = std::mem::take(&mut self.early);
        rest.retain(|(at, read_us, src, d)| *src != tag || matches!(self.try_peer(*at, *read_us, peer, d, events),
            ReceiveOutcome::BadTag | ReceiveOutcome::Refused));
        self.early = rest;
    }

    fn expire_early(&mut self, now: u64) {
        while self.early.front().is_some_and(|(at, _, _, _)| now.saturating_sub(*at) > EARLY_US) {
            self.early.pop_front();
            self.strays += 1;
        }
    }

    fn command(&mut self, command: NetCommand, events: &mut Vec<(PeerId, Event)>) {
        match command {
            NetCommand::Join { join, shaped, call_id, voice, watching, media_mode, marks, levels } => {
                let rejoin = self.mesh.peer(&join.peer).and_then(|p| p.rate_seed());
                self.leave(join.peer, events);
                let cid = call_id.unwrap_or(self.call_id);
                let tag = sender_tag(&cid, &join.their_pub);
                let peer = self.mesh.join_with_call_id(join.peer, &cid, &join.their_pub, voice);
                if let Some(seed) = join.start.or(rejoin) {
                    peer.seed_rate(seed);
                    let source = if join.start.is_some() { "link" } else { "rejoin" };
                    eprintln!("call: {} starts at its measured {} bit/s ({source}, capacity {:?} bit/s)", join.peer, seed.bps, seed.capacity_bps);
                }
                peer.receive_share(watching);
                let installed = peer.install_send_secret(join.key_id, &join.send_secret).and_then(|()| peer.install_recv_secret(join.key_id, &join.recv_secret));
                if let Err(e) = installed {
                    self.tell(CallEvent::Problem { peer: Some(join.peer), what: format!("the call's keys for this person were refused ({e})") });
                }
                self.peers.push(NetPeer {
                    id: join.peer,
                    media_mode, sharing: watching,
                    view: View::default(), keys_at_open: 0,
                    sound: false, sound_rung: SoundRung { index: self.share_sound_rung.unwrap_or(0), ..SoundRung::default() },
                    sound_pinned: self.share_sound_rung.is_some(),
                    sound_term: None, sound_restart: true, sound_sent_at: None,
                    sound_suspended: false, sound_dropped: 0,
                    sound_probe_at: 0, sound_probe_wait_us: SOUND_PROBE_WAIT_US,
                    sound_probe: None, sound_resumed_at: None,
                    listening: None, listen: None, legacy_sound_logged: false, sound_pending: Pending::new(join.peer, "share sound", SOUND_PENDING_MAX),
                    watch: Subscription::default(),
                    tag,
                    voice,
                    out: match shaped { Some(tx) => super::LinkOut::Shaped(tx), None => super::LinkOut::Link(join.out) },
                    backlog: VecDeque::new(),
                    full: 0,
                    gone: false,
                    cap: join.stream_cap,
                    audio: None,
                    voice_counts: VoiceCounts::default(),
                    marks,
                    levels,
                    heard: false,
                    backlog_peak_us: 0,
                });
                self.update_mix();
                self.claim_early(join.peer, tag, events);
            }
            NetCommand::PeerVoice { peer, on } => {
                if let Some(p) = self.peers.iter_mut().find(|p| p.id == peer && p.voice != on) {
                    p.voice = on;
                    self.mesh.set_voice(&peer, on);
                    if !on {
                        self.voice_bridge.forget(peer);
                        p.audio = None;
                        p.backlog.retain(|(_, d)| Header::parse(d).is_none_or(|(h, _)| h.stream != stream::VOICE));
                        self.update_mix();
                    }
                }
            }
            NetCommand::PeerMediaMode { peer, mode } => {
                if let Some(p) = self.peers.iter_mut().find(|p| p.id == peer && p.media_mode != mode) {
                    p.media_mode = mode;
                    self.voice_bridge.forget(peer);
                    if mode == Some(GuestMediaMode::DirectMesh) {
                        if let Some(audio) = &mut p.audio { audio.stop_bridging(); }
                        // Already mixed packets can contain this peer as a source or a recipient.
                        for p in &mut self.peers {
                            p.backlog.retain(|(_, d)| Header::parse(d).is_none_or(|(h, _)| h.stream != stream::VOICE));
                        }
                    }
                }
            }
            NetCommand::ShareRelay { source, viewers } => self.set_share_relay(source, viewers),
            NetCommand::Rekey { peer, key_id, send, recv } => {
                if let Some(p) = self.mesh.peer(&peer) {
                    if let Err(e) = p.install_send_secret(key_id, &send).and_then(|()| p.install_recv_secret(key_id, &recv)) {
                        self.tell(CallEvent::Problem { peer: Some(peer), what: format!("the call's new keys for this person were refused ({e})") });
                    }
                }
            }
            NetCommand::Voice(mix) => {
                if let Some(old) = &mut self.mix { old.set(std::iter::empty()); }
                self.mix = mix;
                self.audio = None;
                if !self.bridged_voice_active() {
                    for p in &mut self.peers { p.audio = None; }
                }
                self.voice_bridge.reset_local();
                self.update_mix();
            }
            NetCommand::Share(source) => {
                drop(self.share.take());
                for p in &mut self.peers {
                    p.view = View::default();
                    let peer = self.mesh.peer(&p.id).unwrap();
                    p.keys_at_open = peer.stats.share_keys_sent;
                    p.reset_sound(peer);
                    peer.stop_share();
                    p.backlog.retain(|(_, d)| Header::parse(d).is_none_or(|(h, _)| h.stream != stream::SHARE));
                }
                self.share = source.map(|(caps, source)| Share::new(caps, source, self.wake.clone()));
            }
            NetCommand::ShareSound(source) => {
                self.share_sound = source.map(|feed| SoundSend {
                    feed, dropped: 0, newest: VecDeque::with_capacity(3), seq_offset: None, next_loss_at: 0,
                });
                for p in &mut self.peers { p.reset_sound(self.mesh.peer(&p.id).unwrap()); }
            }
            NetCommand::PeerSound(id, on) => {
                if let Some(p) = self.peers.iter_mut().find(|p| p.id == id && p.sound != on) {
                    p.sound = on;
                    p.reset_sound(self.mesh.peer(&p.id).unwrap());
                }
            }
            NetCommand::ListenShare(id, generation) => {
                if let Some(p) = self.peers.iter_mut().find(|p| p.id == id && p.listening != generation) {
                    p.listening = generation;
                    p.listen = None;
                    p.sound_pending = Pending::new(id, "share sound", SOUND_PENDING_MAX);
                    self.sync_peer_share_receive(id);
                }
            }
            NetCommand::BeginWatch(id) => {
                if let Some(p) = self.peers.iter_mut().find(|p| p.id == id) { p.sharing = true; }
                self.sync_peer_share_receive(id);
            }
            NetCommand::Watch(id, view) => {
                if let Some(p) = self.peers.iter_mut().find(|p| p.id == id) {
                    p.watch.set(self.shared.now_us(), view);
                    p.sharing = view.open();
                    self.sync_peer_share_receive(id);
                    if !view.open() { self.decoders.close(id, stream::SHARE); }
                }
            }
            NetCommand::PeerView(id, view) => {
                if let Some(p) = self.peers.iter_mut().find(|p| p.id == id) {
                    if !p.view.open() && view.open() {
                        p.keys_at_open = self.mesh.peer(&id).unwrap().stats.share_keys_sent;
                        if let Some(share) = &mut self.share {
                            // A new viewer has no reference picture, even if another just got a key.
                            share.keys = Default::default();
                            share.keys.request();
                        }
                    }
                    if !view.open() {
                        let peer = self.mesh.peer(&id).unwrap();
                        p.reset_sound(peer);
                        peer.stop_share();
                        p.backlog.retain(|(_, d)| Header::parse(d).is_none_or(|(h, _)| h.stream != stream::SHARE));
                    }
                    p.view = view;
                }
            }
            NetCommand::RemoteTranscriptTaps(taps) => {
                self.transcript_taps = taps;
                for p in &self.peers {
                    if let Some(audio) = &p.audio { offer_transcript_tap(&self.transcript_taps, p.id, &audio.dest); }
                }
            }
            NetCommand::VoiceSource(frames) => {
                self.audio = Some(SendAudio { frames, seq_base: self.next_audio_seq, rebase: false, last_sent: None, next_loss_at: 0 });
            }
            NetCommand::Leave(peer) => {
                self.leave(peer, events);
                self.update_mix();
            }
        }
    }

    /// Ends this peer's session. What that session queued in this wake goes with it.
    fn leave(&mut self, peer: PeerId, events: &mut Vec<(PeerId, Event)>) {
        events.retain(|(id, _)| *id != peer);
        self.voice_bridge.forget(peer);
        if self.share_relays.contains_key(&peer) { self.set_share_relay(peer, Vec::new()); }
        let mut changed = Vec::new();
        for (&source, viewers) in &mut self.share_relays {
            let before = viewers.len();
            viewers.retain(|&(id, _)| id != peer);
            if viewers.len() != before { changed.push(source); }
        }
        self.share_relays.retain(|_, viewers| !viewers.is_empty());
        for source in changed { self.sync_peer_share_receive(source); }
        self.mesh.leave(&peer);
        self.decoders.leave(peer);
        if let Some(i) = self.peers.iter().position(|p| p.id == peer) {
            let p = self.peers.remove(i);
            if let Some(cap) = p.cap {
                cap.store(0, Ordering::Relaxed);
            }
        }
    }

    fn sync_peer_share_receive(&mut self, id: PeerId) {
        let Some(p) = self.peers.iter().find(|p| p.id == id) else { return };
        let Some(peer) = self.mesh.peer(&id) else { return };
        let viewers = self.share_relays.get(&id);
        peer.receive_share(p.sharing || viewers.is_some_and(|v| !v.is_empty()));
        peer.receive_sound(p.listening.is_some() || viewers.is_some_and(|v| v.iter().any(|&(_, sound)| sound)));
    }

    fn set_share_relay(&mut self, source: PeerId, mut viewers: Vec<(PeerId, bool)>) {
        viewers.retain(|&(id, _)| id != source);
        for &(id, had_sound) in self.share_relays.get(&source).into_iter().flatten() {
            let wanted = viewers.iter().find(|&&(v, _)| v == id);
            if wanted.is_none() {
                if let Some(peer) = self.mesh.peer(&id) { peer.stop_share(); }
            }
            if wanted.is_none() || had_sound && wanted.is_some_and(|v| !v.1) {
                if let Some(p) = self.peers.iter_mut().find(|p| p.id == id) {
                    p.backlog.retain(|(_, d)| Header::parse(d).is_none_or(|(h, _)|
                        h.stream != stream::SHARE_AUDIO && (wanted.is_some() || h.stream != stream::SHARE)));
                }
            }
        }
        if viewers.is_empty() { self.share_relays.remove(&source); }
        else { self.share_relays.insert(source, viewers); }
        self.sync_peer_share_receive(source);
    }

    fn bridged_voice_active(&self) -> bool {
        let mut active = self.peers.iter().filter(|p| p.voice && !p.gone && p.media_mode != Some(GuestMediaMode::DirectMesh));
        active.clone().take(2).count() == 2 && active.any(|p| p.media_mode == Some(GuestMediaMode::HostBridged))
    }

    fn update_mix(&mut self) {
        let Some(mix) = &mut self.mix else { return };
        mix.set(self.peers.iter().filter_map(|p| p.audio.as_ref().map(|a| {
            (p.id, stream::VOICE, a.dest.ring.clone(), p.marks.clone(), a.level.clone())
        })));
    }

    fn flush_media(&mut self, now: u64, out: &mut Vec<(PeerId, Vec<u8>)>) {
        for (id, d) in out.drain(..) {
            if let Some(p) = self.peers.iter_mut().find(|p| p.id == id) {
                if !p.gone {
                    p.backlog.push_back((now, d));
                }
            }
        }
        for p in &mut self.peers {
            let tried_media = !p.backlog.is_empty();
            while let Some((at, d)) = p.backlog.pop_front() {
                match p.out.try_send(d) {
                    Ok(()) => {}
                    Err(TrySendError::Full(d)) => {
                        p.backlog.push_front((at, d));
                        p.full += 1;
                        break;
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        // The link is gone; the controller ends or resumes the call.
                        p.gone = true;
                        p.backlog.clear();
                    }
                }
            }
            if tried_media {
                // The flag records whether the link drained its backlog, even with no padding goal.
                self.mesh.peer(&p.id).unwrap().set_padding_blocked(!p.backlog.is_empty());
            }
        }
    }

    fn send_out(&mut self, now: u64, out: &mut Vec<(PeerId, Vec<u8>)>) {
        self.flush_media(now, out);
        for p in &mut self.peers {
            let peer = self.mesh.peer(&p.id).unwrap();
            if peer.wanted_bps() > 0 && p.backlog.is_empty() && !p.gone {
                peer.send_padding(now, |d| match p.out.try_send(d) {
                    Ok(()) => true,
                    Err(TrySendError::Full(_)) => false,
                    Err(TrySendError::Disconnected(_)) => { p.gone = true; false }
                });
            }
        }
    }

    fn send_sound(&mut self, now: u64, mic_active: bool, floor: u64, out: &mut Vec<(PeerId, Vec<u8>)>) {
        let Some(sound) = &mut self.share_sound else { return };
        sound.collect(&mut self.next_sound_seq);
        if !sound.newest.is_empty() {
            // Give queued media (including this step's mic) first use of the link.
            self.flush_media(now, out);
            let sound = self.share_sound.as_mut().unwrap();
            let wanted_bps = self.share.as_ref().map_or(0, |s| s.wanted_bps);
            for p in self.peers.iter_mut().filter(|p| p.wants_sound()) {
                let peer = self.mesh.peer(&p.id).unwrap();
                let mic = if mic_active && p.voice { VOICE_BPS } else { 0 };
                let need = mic + rung_wire_bps(0) + floor;
                let estimate = peer.estimate_bps();
                let last_cut = peer.last_cut_us();
                let was_probing = p.sound_probe.is_some();
                if let Some(start) = p.sound_probe {
                    // A failed probe can restore the same estimate and leave last_cut unchanged.
                    if peer.failed_sound_probe() == Some(start) || last_cut > Some(start) {
                        p.end_sound_probe(peer);
                    } else if estimate >= need {
                        p.end_sound_probe(peer);
                        eprintln!("share sound to {} probe held: {estimate} bit/s covers {need}", p.id);
                    }
                }

                let doubled = estimate.saturating_mul(2);
                let startup = peer.in_startup();
                if p.sound_suspended && estimate < need && !startup && now >= p.sound_probe_at
                    && peer.queue_delay_us() <= SOUND_CLEAR_QUEUE_US
                    && last_cut.is_none_or(|t| now.saturating_sub(t) >= crate::rate::DELIVERY_WINDOW_US)
                    && doubled >= need
                {
                    peer.start_sound_probe(now);
                    p.sound_probe = Some(now);
                }
                let budget = if startup || p.sound_probe.is_some() { doubled } else { estimate };
                if budget < need {
                    if !p.sound_suspended {
                        let recent_resume = p.sound_resumed_at.is_some_and(|t| now.saturating_sub(t) <= SOUND_RESUME_HOLD_US);
                        p.sound_probe_wait_us = if was_probing || recent_resume {
                            (2 * p.sound_probe_wait_us).min(SOUND_PROBE_WAIT_MAX_US)
                        } else { SOUND_PROBE_WAIT_US };
                        p.end_sound_probe(peer);
                        p.sound_probe_at = now.saturating_add(p.sound_probe_wait_us);
                        eprintln!("share sound to {} suspended: {estimate} bit/s is short of {need}; next probe in {} ms",
                            p.id, p.sound_probe_wait_us / 1_000);
                        p.sound_suspended = true;
                        p.sound_restart = true;
                        p.reset_sound_rung(p.sound_rung.up_wait_us);
                    }
                    continue;
                }
                if p.sound_suspended {
                    p.sound_resumed_at = Some(now);
                    if p.sound_probe.is_some() {
                        eprintln!("share sound to {} resumed: probing at twice {estimate} bit/s on a clear path", p.id);
                    } else {
                        // A resize in startup can admit sound on its doubled budget.
                        let covering = if estimate >= need { estimate } else { budget };
                        eprintln!("share sound to {} resumed: {covering} bit/s covers {need}", p.id);
                    }
                    p.sound_suspended = false;
                }
                p.set_sound_rung(peer, now, estimate, mic, wanted_bps);
                if !p.backlog.is_empty() {
                    p.sound_dropped += sound.newest.len() as u64;
                    p.sound_restart = true;
                    continue;
                }
                for packet in &sound.newest {
                    let flags = if packet.restart || p.sound_restart { share_sound_flags::RESTART } else { 0 };
                    let frame = Voice { flags, seq: packet.seq, capture_us: packet.capture_us,
                        payload: sound_payload(&packet.payloads, p.sound_rung.index) };
                    if let Ok(d) = peer.send_share_sound(now, &frame, p.sound_probe.is_some()) {
                        match p.out.try_send(d) {
                            Ok(()) => {
                                p.sound_restart = false;
                                p.sound_sent_at = Some(now);
                            }
                            Err(TrySendError::Full(_)) => {
                                p.sound_dropped += 1;
                                p.sound_restart = true;
                                p.full += 1;
                            }
                            Err(TrySendError::Disconnected(_)) => { p.gone = true; break; }
                        }
                    }
                }
            }
            sound.newest.clear();
        }
        // Suspended watchers keep the floor (or their pin) encoded for the next probe.
        let mask = self.peers.iter().filter(|p| p.wants_sound()).fold(0, |mask, p| mask | (1 << p.sound_rung.index));
        let sound = self.share_sound.as_mut().unwrap();
        sound.feed.mask.store(mask, Ordering::Relaxed);
        if now >= sound.next_loss_at {
            let watchers = self.peers.iter().map(|p| {
                let peer = self.mesh.peer(&p.id).unwrap();
                (p.wants_sound() && !p.sound_suspended, peer.random_loss())
            });
            let new = expected_loss(watchers);
            let old = sound.feed.loss.swap(new, Ordering::Relaxed);
            if old != new { eprintln!("share sound: expected loss {old}% -> {new}%"); }
            sound.next_loss_at = now.saturating_add(1_000_000);
        }
    }

    fn next_wake_us(&self) -> Option<u64> {
        self.mesh.peers().filter_map(|(_, p)| p.next_send_us()).chain(self.voice_bridge.next_tick_us).min()
    }

    fn step(
        &mut self,
        inlet: &Receiver<Received>,
        mut next: Option<Received>,
        state: &mut NetState,
    ) {
        // Commands first: a datagram already waiting from someone who just joined (or sealed
        // under a key just installed) then opens instead of being passed over.
        while let Ok(c) = self.commands.try_recv() {
            self.command(c, &mut state.events);
        }
        while let Ok((id, stream, data)) = self.decoders.returned_frames.try_recv() {
            if let Some(peer) = self.mesh.peer(&id) {
                peer.recycle_video(stream, data);
            }
        }
        while let Some(r) = next {
            let now = self.shared.now_us();
            let read_us = self.shared.read_us(&r, now);
            self.receive(now, read_us, &r.bytes, &mut state.events);
            next = inlet.try_recv().ok();
        }
        let now = self.shared.now_us();
        self.expire_early(now);
        let mut mix_changed = false;
        let bridging = self.bridged_voice_active();
        if bridging {
            if self.voice_bridge.next_tick_us.is_none() {
                self.voice_bridge.start(now);
                for p in self.peers.iter().filter(|p| p.voice && !p.gone && p.media_mode != Some(GuestMediaMode::DirectMesh)) {
                    if let Some(a) = &p.audio { a.dest.bridge_ring.get_or_init(Arc::default); }
                }
            }
        } else if self.voice_bridge.next_tick_us.is_some() {
            self.voice_bridge = VoiceBridge::default();
            if let Some(source) = &mut self.audio { source.rebase = true; }
            for p in &mut self.peers {
                if let Some(a) = &mut p.audio { a.stop_bridging(); }
            }
        }
        for (id, e) in state.events.drain(..) {
            let Some(p) = self.peers.iter_mut().find(|p| p.id == id) else { continue };
            if !std::mem::replace(&mut p.heard, true) {
                let _ = self.ui.send(UiMsg::Event(CallEvent::Live(id)));
                (self.signal)();
            }
            match e {
                Event::ShareSound { seq, flags, payload, capture_us } => {
                    if let Some(viewers) = self.share_relays.get(&id) {
                        let voice = Voice { seq, flags, capture_us, payload: &payload };
                        for &(viewer, sound) in viewers {
                            if !sound { continue; }
                            if let Some(peer) = self.mesh.peer(&viewer) {
                                if let Ok(d) = peer.send_share_sound(now, &voice, false) { state.out.push((viewer, d)); }
                            }
                        }
                    }
                    let Some(generation) = p.listening else { continue };
                    let first = p.listen.is_none();
                    let sound = p.listen.get_or_insert_with(Arc::default);
                    if sound.arrive(now, capture_us, &payload) {
                        let sent = p.sound_pending.send(&self.sound_worker.tx, |pending| SoundJob::Datagram {
                            pending, sound: sound.clone(), seq, restart: flags & share_sound_flags::RESTART != 0, payload,
                        });
                        if !sent { sound.dropped.fetch_add(1, Ordering::Relaxed); }
                    } else if payload.first() == Some(&1) && !p.legacy_sound_logged {
                        p.legacy_sound_logged = true;
                        eprintln!("share sound from {id}: this is an older Town's sound, which this Town no longer plays; update Town there to hear it");
                    }
                    if first {
                        let _ = self.ui.send(UiMsg::ShareSound(id, generation, sound.clone()));
                        (self.signal)();
                    }
                }
                Event::Voice { seq, flags, payload, .. } => {
                    let bridge_input = bridging && p.media_mode != Some(GuestMediaMode::DirectMesh);
                    if self.mix.is_none() && !bridge_input || !p.voice || p.gone { continue; }
                    let fresh = p.audio.is_none();
                    let audio = p.audio.get_or_insert_with(|| {
                        self.sound_worker.start(&self.spawn, &self.shared, &self.ui, &self.signal, self.wake.clone());
                        mix_changed = true;
                        ReceivedAudio {
                            dest: Arc::new(VoiceDest::new(Arc::default(), p.voice_counts.decoded.clone())),
                            pending: Pending::new(id, "voice", VOICE_PENDING_MAX),
                            jobs: self.sound_worker.tx.clone(),
                            level: p.levels.slot(stream::VOICE).unwrap().get_or_init(Arc::default).clone(),
                        }
                    });
                    if bridge_input { audio.dest.bridge_ring.get_or_init(Arc::default); }
                    // A voice heard for the first time while transcription is on gets its tap now.
                    if fresh && self.transcript_taps.is_some() { offer_transcript_tap(&self.transcript_taps, id, &audio.dest); }
                    p.voice_counts.frames += 1;
                    p.voice_counts.voiced += u64::from(flags & voice_flags::SILENT == 0);
                    p.voice_counts.bytes += (crate::wire::HEADER + crate::wire::TAG + crate::wire::VOICE_HEADER + payload.len()) as u64;
                    if !audio.pending.send(&audio.jobs, |pending| SoundJob::Voice {
                        pending, dest: audio.dest.clone(), seq, flags, payload,
                    }) { p.voice_counts.dropped += 1; }
                }
                Event::Video { stream: stream::SHARE, frame } => {
                    if let Some(viewers) = self.share_relays.get(&id) {
                        for &(viewer, _) in viewers {
                            if let Some(peer) = self.mesh.peer(&viewer) {
                                let packets = &mut state.relay_packets;
                                let _ = peer.send_video(now, stream::SHARE, &frame.data, frame.key, frame.capture_us, packets);
                                state.out.extend(packets.drain(..).map(|d| (viewer, d)));
                            }
                        }
                    }
                    if p.sharing { self.decoders.frame(id, stream::SHARE, frame); }
                    else if let Some(peer) = self.mesh.peer(&id) {
                        // Delivery completes this receive operation. There is no decoder
                        // whose progress could disarm the source's opening/recovery timer.
                        peer.decoded_share(now, u64::from(frame.frame) + 1, frame.frame, 0);
                        peer.recycle_video(stream::SHARE, frame.data);
                    }
                }
                Event::Video { stream, frame } => self.decoders.frame(id, stream, frame),
            }
        }
        if mix_changed && self.mix.is_some() {
            self.update_mix();
        }
        let mut mic_active = false;
        if let Some(source) = &mut self.audio {
            if now >= source.next_loss_at {
                let peers = self.peers.iter().map(|p| (p.voice && !p.gone, self.mesh.peer(&p.id).unwrap().random_loss()));
                source.frames.set_expected_loss(expected_loss(peers));
                source.next_loss_at = now.saturating_add(1_000_000);
            }
            while let Some(f) = source.frames.pop(&mut state.payload) {
                // A new microphone starts its framer at zero. The media session's stream
                // continues across attachments, including any holes the callback reported.
                if std::mem::take(&mut source.rebase) { source.seq_base = self.next_audio_seq.wrapping_sub(f.seq); }
                let seq = source.seq_base.wrapping_add(f.seq);
                let voice = Voice { flags: f.flags, seq, capture_us: f.capture_us, payload: &state.payload };
                if bridging {
                    self.voice_bridge.push(&voice);
                    continue;
                }
                self.next_audio_seq = seq.wrapping_add(1);
                let before = state.out.len();
                let _ = self.mesh.send_voice(now, stream::VOICE, &voice, f.flags & voice_flags::SILENT == 0, &mut state.out);
                if state.out.len() > before {
                    source.last_sent = Some(now);
                }
            }
            mic_active = source.last_sent.is_some_and(|at| now - at < 1_000_000);
        }
        if bridging {
            let peers = self.peers.iter().filter(|p| p.voice && !p.gone).map(|p| (p.id, p.media_mode,
                p.audio.as_ref().and_then(|a| a.dest.bridge_ring.get().map(Arc::as_ref))));
            self.voice_bridge.tick(now, &mut self.next_audio_seq, &mut self.mesh, peers, &mut state.out);
            mic_active = true;
        }
        for (&source, viewers) in &self.share_relays {
            let mut due = false;
            for &(id, _) in viewers {
                if let Some(peer) = self.mesh.peer(&id) { due |= peer.key_frame_due(stream::SHARE, now); }
            }
            if due {
                if let Some(peer) = self.mesh.peer(&source) { peer.request_key(stream::SHARE); }
            }
        }
        let mut panel = View::default();
        for p in &mut self.peers {
            if let Some(view) = p.watch.changed(now) {
                let _ = self.ui.send(UiMsg::View(p.id, view));
                (self.signal)();
            }
            if p.view.open() && !p.gone {
                panel.width = panel.width.max(p.view.width);
                panel.height = panel.height.max(p.view.height);
                panel.fps = panel.fps.max(p.view.fps);
            }
        }
        // Sound and video budget the same capture dimensions, including the tick of a resize.
        let panel = self.share.as_ref().map(|s| View {
            width: panel.width.min(s.caps.width), height: panel.height.min(s.caps.height), fps: panel.fps.min(s.caps.fps),
        }).unwrap_or_default();
        let floor = self.share.as_ref().filter(|_| panel.open()).map_or(0, |s| s.frame_bits(panel));
        self.send_sound(now, mic_active, floor, &mut state.out);
        let send_share = |net: &mut Self, packet: super::codec::Packet, out: &mut Vec<_>| {
            let mut packets = Vec::new();
            for p in net.peers.iter().filter(|p| p.view.open() && !p.gone) {
                let peer = net.mesh.peer(&p.id).unwrap();
                if let Err(e) = peer.send_video(now, stream::SHARE, &packet.data, packet.key,
                    packet.pts_100ns.max(0) as u64 / 10, &mut packets) {
                    net.tell(CallEvent::Problem { peer: Some(p.id), what: format!("sending shared picture: {e}") });
                }
                out.extend(packets.drain(..).map(|d| (p.id, d)));
            }
        };
        if let Some(share) = &mut self.share {
            let mut rate = u64::MAX;
            let mut slowest = None;
            let mut next_slowest = None;
            let mut key = false;
            let mut ready = false;
            for p in self.peers.iter().filter(|p| p.view.open() && !p.gone) {
                let peer = self.mesh.peer(&p.id).unwrap();
                let estimate = peer.estimate_bps();
                match slowest {
                    Some((_, lowest)) if lowest <= estimate => {
                        next_slowest = Some(next_slowest.unwrap_or(estimate).min(estimate));
                    }
                    _ => {
                        next_slowest = slowest.map(|(_, bps)| bps);
                        slowest = Some((p.id, estimate));
                    }
                }
                let video = estimate.saturating_sub(p.sound_flowing(now)).max(floor.min(estimate));
                rate = rate.min(video);
                ready |= p.backlog.is_empty() && !peer.share_queued();
                key |= peer.key_frame_due(stream::SHARE, now);
            }
            share.log_slow_watcher(now, slowest, next_slowest);
            if let Some(packet) = share.next(now, panel, floor, rate, key, ready) {
                send_share(self, packet, &mut state.out);
            }
        }
        while let Ok(v) = self.video.try_recv() {
            let _ = self.mesh.send_video(now, stream::CAMERA_HIGH, &v.au, v.key, v.capture_us, &mut state.out);
        }
        if self.mesh.key_frame_due(stream::CAMERA_HIGH, now) {
            self.shared.key_wanted.store(true, Ordering::Relaxed);
        }
        for p in self.peers.iter().filter(|p| p.watch.panel.open()) {
            let (decoded, frame, errors) = self.decoders.share_progress(p.id);
            self.mesh.peer(&p.id).unwrap().decoded_share(now, decoded, frame, errors);
        }
        let camera_demand = self.shared.camera_demand_bps.load(Ordering::Relaxed);
        let share_wanted = self.share.as_ref().map(|share| share.wanted_bps);
        for p in &self.peers {
            let camera = if camera_demand > 0 && self.mesh.media_state(&p.id) == Some(MediaState::Taking) { camera_demand } else { 0 };
            let peer = self.mesh.peer(&p.id).unwrap();
            let wanted = if p.gone { 0 } else {
                link_wanted(camera, share_wanted.filter(|_| p.view.open()), p.sound_wanted(self.share_sound.is_some()))
            };
            peer.set_wanted(wanted);
            for stream in [stream::CAMERA_LOW, stream::CAMERA_HIGH] {
                peer.decoder_awaits_key(stream, self.decoders.awaiting_key(p.id, stream));
            }
        }
        self.mesh.poll(now, &mut state.out);
        // A release can empty a watcher's pacer. Admit one more picture on this wake
        // under the capture controls already published for the step.
        if let Some(share) = self.share.as_mut().filter(|s| s.want.open()) {
            let ready = self.peers.iter().filter(|p| p.view.open() && !p.gone)
                .any(|p| p.backlog.is_empty() && !self.mesh.peer(&p.id).unwrap().share_queued());
            if ready {
                if let Some(packet) = share.admit(now) {
                    send_share(self, packet, &mut state.out);
                }
            }
        }
        self.send_out(now, &mut state.out);
        if let Some(share) = &mut self.share {
            let mut queued = 0;
            for p in self.peers.iter().filter(|p| p.view.open() && !p.gone) {
                if let Some(peer) = self.mesh.peer(&p.id) { queued = queued.max(peer.share_pictures_queued()); }
            }
            share.report_delivered(queued);
        }
        if let Some(mix) = &mut self.mix { mix.tick(); }
        if !self.peers.is_empty() {
            let (estimate, paced, level) = self.mesh.media(now);
            let mut backlog = 0;
            for p in &mut self.peers {
                let Some((at, _)) = p.backlog.front() else { continue };
                let age = now.saturating_sub(*at);
                p.backlog_peak_us = p.backlog_peak_us.max(age);
                if self.mesh.media_state(&p.id) == Some(MediaState::Taking) {
                    backlog = backlog.max(age);
                }
            }
            let delay = paced.max(backlog);
            self.shared.estimate_bps.store(estimate, Ordering::Relaxed);
            self.shared.pacer_delay_us.store(delay, Ordering::Relaxed);
            self.shared.loss_level_bits.store(level.unwrap_or(f64::NAN).to_bits(), Ordering::Relaxed);
        }
        let caps_due = now.saturating_sub(state.last_cap) >= CAP_US;
        if caps_due {
            state.last_cap = now;
        }
        for (id, peer) in self.mesh.peers().filter(|_| caps_due) {
            let Some(cap) = self.peers.iter().find(|p| p.id == *id).and_then(|p| p.cap.as_ref()) else { continue };
            let media_bps = peer.sent_since(now, 1_000_000).1 as u64 * 8;
            cap.store(peer.estimate_bps().saturating_sub(media_bps).max(STREAM_FLOOR_BPS), Ordering::Relaxed);
        }
        if now.saturating_sub(state.last_stats) >= STATS_US {
            state.last_stats = now;
            let peers = self
                .mesh
                .peers()
                .map(|(id, peer)| {
                    let p = self.peers.iter().find(|p| p.id == *id);
                    let (share_decoded, _, share_decode_errors) = self.decoders.share_progress(*id);
                    let sound = p.and_then(|p| p.listen.as_ref()).map(|s| s.counts()).unwrap_or_default();
                    let voice = p.map(|p| &p.voice_counts);
                    PeerStats {
                        voice_frames: voice.map_or(0, |a| a.frames),
                        voice_voiced: voice.map_or(0, |a| a.voiced),
                        voice_bytes: voice.map_or(0, |a| a.bytes),
                        voice_late: voice.map_or(0, |a| a.decoded.late.load(Ordering::Relaxed)),
                        voice_bad: voice.map_or(0, |a| a.decoded.bad.load(Ordering::Relaxed)),
                        voice_concealed: voice.map_or(0, |a| a.decoded.concealed.load(Ordering::Relaxed)),
                        voice_queue_dropped: voice.map_or(0, |a| a.dropped),

                        peer: *id,
                        rtt_us: peer.rtt_us(),
                        estimate_bps: peer.estimate_bps(),
                        #[cfg(test)]
                        in_startup: peer.in_startup(),
                        #[cfg(test)]
                        loss_events: peer.loss_events(),
                        wanted_bps: peer.wanted_bps(),
                        random_loss: peer.random_loss(),
                        session: peer.stats,
                        video: peer.video_stats().next().map(|(_, v)| v),
                        backlog: p.map_or(0, |p| p.backlog.len()),
                        backlog_us: p.map_or(0, |p| p.backlog_peak_us),
                        link_full: p.map_or(0, |p| p.full),
                        share_received: peer.video_stats().find(|(s, _)| *s == stream::SHARE).map(|(_, v)| v).unwrap_or_default(),
                        share_decoded, share_decode_errors,
                        paced_bytes: peer.paced_bytes(),
                        share_source_counts: self.share.as_ref().and_then(|s| s.source.frame_counts()),
                        share_sound_sent: peer.stats.share_sound_sent,
                        share_sound_dropped: self.sound_worker.dropped.load(Ordering::Relaxed) + self.share_sound.as_ref().map_or(0, |s| s.dropped) + p.map_or(0, |p| p.sound_dropped),
                        share_sound_suspended: p.is_some_and(|p| p.sound_suspended),
                        share_sound_received: sound.frames,
                        share_sound_bad: sound.bad,
                    }
                })
                .collect();
            for p in &mut self.peers {
                p.backlog_peak_us = 0;
            }
            let _ = self.ui.send(UiMsg::Stats { peers, voice_dropped: self.audio.iter().map(|s| s.frames.dropped()).sum(), strays: self.strays, share_kbps: self.share.as_ref().map(|s| s.kbps) });
            (self.signal)();
        }
    }

    pub(super) fn run(mut self) {
        // Only the network worker waits for the previous call to release this link.
        let inlet = self.inlet.clone();
        let inlet = inlet.lock().unwrap_or_else(|err| err.into_inner());
        let mut state = NetState::default();
        while !self.shared.stop.load(Ordering::Relaxed) {
            let wait_for_inlet = || {
                let now = self.shared.now_us();
                let next = self.next_wake_us();
                let wait = next.map_or(MAX_WAIT_US, |at| at.saturating_sub(now).clamp(100, MAX_WAIT_US));
                inlet.recv_timeout(Duration::from_micros(wait)).ok()
            };
            #[cfg(test)]
            let next = match super::test_clock::tick() {
                Some(true) => inlet.try_recv().ok(),
                Some(false) => break,
                None => wait_for_inlet(),
            };
            #[cfg(not(test))]
            let next = wait_for_inlet();
            self.step(&inlet, next, &mut state);
        }
        for p in &mut self.peers {
            if let Some(cap) = &p.cap {
                cap.store(0, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_links_goal_is_the_sum_of_what_it_carries() {
        let share = 900_000;
        let sound = rung_wire_bps(RUNGS - 1);
        assert_eq!(link_wanted(0, None, sound), 0, "an idle link has no goal");
        assert_eq!(link_wanted(40_000, None, sound), VOICE_BPS + 44_445, "camera reserves voice and headroom");
        assert_eq!(link_wanted(0, Some(share), sound), share + sound, "share keeps its sound budget");
        assert_eq!(link_wanted(40_000, Some(share), sound), share + sound + 44_445,
            "adding the camera rounds headroom up and reserves voice once");
    }

    #[test]
    fn the_opening_key_holds_the_floor_rung() {
        let (target, _) = sound_target(3_000_000, 0, 0, true);
        assert_eq!(target, 57_600, "the opening key reserves only the floor's wire rate");
        let rung = step_rung(SoundRung { index: 3, ..SoundRung::default() }, target, 0);
        assert_eq!(rung.index, 0);
        assert_eq!(step_rung(rung, target, 1_500_000).index, 0);
    }

    #[test]
    fn a_hungry_video_leaves_the_sound_its_twelfth() {
        let (target, _) = sound_target(1_000_000, 2_000_000, 0, false);
        assert_eq!(target, 83_333);
        let rung = step_rung(SoundRung::default(), target, 0);
        assert_eq!(step_rung(rung, target, 500_000).index, 1);
    }

    #[test]
    fn the_sound_takes_what_the_video_leaves() {
        let (target, _) = sound_target(3_000_000, 1_000_000, 0, false);
        assert_eq!(target, 2_000_000, "the unused wire budget has no upper clamp");
        let rung = step_rung(SoundRung { index: 2, ..SoundRung::default() }, target, 0);
        assert_eq!(step_rung(rung, target, 500_000).index, 3);
    }

    #[test]
    fn a_mid_share_key_costs_only_its_own_bits() {
        let (target, _) = sound_target(1_500_000, 800_000, 400_000, false);
        assert_eq!(target, 300_000, "400,000 bits left in a one-second window cost 400,000 bit/s");
        assert_eq!(step_rung(SoundRung { index: 3, ..SoundRung::default() }, target, 0).index, 3);
    }

    #[test]
    fn the_rung_falls_at_once_and_climbs_one_step_per_wait() {
        let top = SoundRung { index: 3, ..SoundRung::default() };
        assert_eq!(step_rung(top, 70_000, 0).index, 0, "rung 1 needs 73,600 on the wire");
        let low = step_rung(top, 75_000, 0);
        assert_eq!(low.index, 1, "one step drops as many rungs as necessary");
        let mut rung = step_rung(low, 200_000, 0);
        for (now, expected) in [(499_999, 1), (500_000, 2), (999_999, 2), (1_000_000, 3)] {
            rung = step_rung(rung, 200_000, now);
            assert_eq!(rung.index, expected, "rung at {now} µs");
        }
        let mut rung = step_rung(low, 200_000, 0);
        rung = step_rung(rung, 100_000, 499_999);
        assert_eq!(step_rung(rung, 100_000, 1_000_000).index, 1, "105,600 is above 90,000");
        rung = step_rung(rung, 200_000, 500_000);
        assert_eq!(rung.index, 1, "lost headroom cancels the first wait");
        assert_eq!(step_rung(rung, 200_000, 1_000_000).index, 2);
    }

    #[test]
    fn an_undone_climb_doubles_the_wait() {
        let mut rung = SoundRung::default();
        let mut climbs = Vec::new();
        for now in (0..=60_000_000).step_by(100_000) {
            let target = if now % 4_600_000 < 800_000 { 85_000 } else { 70_000 };
            let previous = rung.index;
            rung = step_rung(rung, target, now);
            if rung.index > previous { climbs.push(now); }
            if now == 800_000 {
                assert_eq!(rung.index, 0, "the first dip drops the rung immediately");
                assert_eq!(rung.up_wait_us, 1_000_000, "the next peak must last a full second");
            }
        }
        assert_eq!(climbs, [500_000], "only the first 800 ms peak should produce a climb");
    }

    #[test]
    fn a_climb_that_holds_restores_the_wait() {
        let mut rung = step_rung(SoundRung::default(), 85_000, 0);
        rung = step_rung(rung, 85_000, 500_000);
        rung = step_rung(rung, 70_000, 800_000);
        rung = step_rung(rung, 85_000, 1_000_000);
        rung = step_rung(rung, 85_000, 1_999_999);
        assert_eq!(rung.index, 0, "a fresh climb needs the doubled wait");
        rung = step_rung(rung, 85_000, 2_000_000);
        assert_eq!(rung.index, 1);
        rung = step_rung(rung, 85_000, 11_999_999);
        assert_eq!(rung.up_wait_us, 1_000_000, "the climb has not yet held for ten seconds");
        rung = step_rung(rung, 85_000, 12_000_000);
        assert_eq!(rung.up_wait_us, 500_000, "ten seconds on the rung restores the initial wait");
        rung = step_rung(rung, 200_000, 12_000_000);
        assert_eq!(step_rung(rung, 200_000, 12_500_000).index, 2);
    }

    #[test]
    fn the_top_rung_is_reachable_from_the_real_target() {
        let (target, _) = sound_target(3_000_000, 0, 0, false);
        let mut rung = SoundRung::default();
        for (now, expected) in [(0, 0), (500_000, 1), (1_000_000, 2), (1_500_000, 3)] {
            rung = step_rung(rung, target, now);
            assert_eq!(rung.index, expected, "rung at {now} µs with no video");
        }
    }

    #[test]
    fn a_watcher_between_rungs_gets_the_highest_encoded_below_its_own() {
        let payloads = [vec![], vec![1], vec![], vec![3]];
        assert_eq!(sound_payload(&payloads, 2), &[1], "prefer a lower encoded rung");
        assert_eq!(sound_payload(&payloads, 0), &[1], "use the lowest when none is below");
        assert_eq!(sound_payload(&payloads, 3), &[3], "an exact match comes first");
        let payloads = [vec![0], vec![1], vec![], vec![]];
        assert_eq!(sound_payload(&payloads, 3), &[1], "take the highest of the lower rungs");
    }

    #[test]
    fn expected_loss_follows_the_worst_listener() {
        assert_eq!(expected_loss([(true, 0.074), (true, 0.0), (false, 0.30)]), 7,
            "7.4% is the worst loss among the watchers taking sound");
        assert_eq!(expected_loss([(true, 0.076)]), 8, "round to the nearest whole percent");
        assert_eq!(expected_loss([(true, 0.0), (true, 0.30)]), 20, "cap the encoder's loss at 20%");
        assert_eq!(expected_loss([(false, 0.30)]), 0, "no listener is taking sound");
        assert_eq!(expected_loss([]), 0, "the last watcher has left");
    }

    #[test]
    fn a_share_frame_cost_rises_at_once_and_falls_slowly() {
        let mut cost = FrameCost::default();
        for tick in 0..10 { cost.observe(tick * 33_333, 4_000, false); }
        assert_eq!(cost.bits(), Some(4_000), "ten equal P-frames keep their measured cost");
        let burst_at = 333_333;
        cost.observe(burst_at, 200_000, false);
        let peak = cost.bits().unwrap();
        assert!(peak >= 102_000, "the first expensive P-frame must raise the cost immediately: {peak}");
        for tick in 1..=30 { cost.observe(burst_at + tick * 1_000_000 / 30, 4_000, false); }
        let settled = cost.bits().unwrap();
        assert!((24 * (peak - 4_000)..=26 * (peak - 4_000)).contains(&(100 * (settled - 4_000))),
            "two 500 ms half-lives must leave a quarter of the excess: {peak} to {settled}");
        cost.observe(burst_at + 1_100_000, 1_500_000, true);
        assert_eq!(cost.bits(), Some(settled), "keys must leave the P-frame cost alone");
        cost.reset();
        assert_eq!(cost.bits(), None, "a new size has no measured cost");
        cost.observe(0, 10, false);
        assert_eq!(cost.bits(), Some(MIN_FRAME_BITS), "tiny frames use the minimum scheduling cost");
    }

    /// A network worker and one simulated round trip per watcher, driven one step at a time.
    fn share_net(source: impl EncodedSource + 'static, watchers: &[(u8, u64)])
        -> (Net, Sender<NetCommand>, impl FnMut(&mut Net, u64) -> usize)
    {
        share_net_with_pin(source, watchers, None)
    }

    fn share_net_with_pin(source: impl EncodedSource + 'static, watchers: &[(u8, u64)], pin: Option<usize>)
        -> (Net, Sender<NetCommand>, impl FnMut(&mut Net, u64) -> usize)
    {
        use crate::driver::{codec::TestCodecs, test_clock, Inlet, Join, VoiceSource};
        use crate::session::Peer;
        use crate::sim::{Path, PathConfig};
        use std::sync::mpsc::{channel, sync_channel};

        let cfg = CallConfig {
            link_shape: None, share_sound_rung: pin,
            render_ref: crate::aec::RenderRefRing::new(),
            inlet: None, call_id: [7; 16], my_pub: vec![1; 65], video: None,
            voice: VoiceSource::Off, echo_cancel: Default::default(), codecs: Arc::new(TestCodecs),
            spawn: Arc::new(|name, _| panic!("unexpected worker {name}")),
            signal: Arc::new(|| {}), clock: std::time::Instant::now(),
        };
        let Inlet { tx, rx } = Inlet::new();
        let (commands, commands_rx) = channel();
        let (ui, _messages) = channel();
        let shared = Arc::new(Shared::new(cfg.clock, false));
        let decoders = Decoders::new(cfg.spawn.clone(), cfg.codecs.clone(), shared.clone(), ui.clone(), cfg.signal.clone());
        let net = Net::new(&cfg, shared, rx, commands_rx, channel().1, decoders, SoundWorker::channel(), tx.clone(), ui, cfg.signal.clone());
        let caps = VideoCaps { width: 1280, height: 720, fps: 30, content: crate::guard::Content::Share };
        commands.send(NetCommand::Share(Some((caps, Box::new(source))))).unwrap();
        let mut links = Vec::new();
        for &(id, rate_bps) in watchers {
            let (out, out_rx) = sync_channel(64);
            let join = Join { peer: id.into(), their_pub: vec![id; 65], key_id: 0, send_secret: [1; 32], recv_secret: [id; 32], out, stream_cap: None, start: None };
            let mut remote = Peer::new(&cfg.call_id, &join.their_pub, &cfg.my_pub);
            remote.install_send_secret(join.key_id, &join.recv_secret).unwrap();
            remote.install_recv_secret(join.key_id, &join.send_secret).unwrap();
            commands.send(NetCommand::Join { join, shaped: None, call_id: None, voice: true, watching: false, media_mode: None,
                marks: Arc::default(), levels: Arc::default() }).unwrap();
            commands.send(NetCommand::PeerView(id.into(), View { width: caps.width, height: caps.height, fps: caps.fps })).unwrap();
            let clean = PathConfig { latency_us: 3_000, ..Default::default() };
            links.push((remote, Path::new(PathConfig { rate_bps, ..clean }, 11), Path::new(clean, 23), out_rx));
        }
        let inlet = net.inlet.clone();
        let mut state = NetState::default();
        let (mut packets, mut events) = (Vec::new(), Vec::new());
        let address = std::net::SocketAddr::from(([192, 0, 2, 1], 47100));
        let step = move |net: &mut Net, now| {
            for (remote, ab, ba, _) in &mut links {
                ab.poll(now, &mut packets);
                for d in packets.drain(..) { remote.receive(now, &d, &mut events); }
                events.clear();
                remote.poll(now, &mut packets);
                for d in packets.drain(..) { ba.send(now, d); }
                ba.poll(now, &mut packets);
                for d in packets.drain(..) { tx.try_send(Received::now(address, d)).unwrap(); }
            }
            let inlet = inlet.lock().unwrap();
            test_clock::with_now(now, || net.step(&inlet, inlet.try_recv().ok(), &mut state));
            let mut pads = 0;
            for (_, ab, _, out_rx) in &mut links {
                for d in out_rx.try_iter() {
                    if d.len() == crate::wire::MAX_DATAGRAM && Header::parse(&d).is_some_and(|(h, _)| h.stream == stream::FEEDBACK) {
                        pads += 1;
                    }
                    ab.send(now, d);
                }
            }
            pads
        };
        (net, commands, step)
    }

    struct StillSource(Option<super::super::codec::Packet>);
    impl EncodedSource for StillSource {
        fn pop(&mut self) -> Option<super::super::codec::Packet> { self.0.take() }
        fn want(&mut self, _: u32, _: u32, _: u32) {}
        fn set_kbps(&mut self, _: u32) {}
        fn key_now(&mut self) {}
        fn set_wake(&mut self, _: Arc<dyn Fn() + Send + Sync>) {}
    }

    #[test]
    fn early_buffer_is_bounded() {
        let (mut net, _commands, _step) = share_net(StillSource(None), &[]);
        let mut packet = Vec::new();
        Header::begin(&mut packet, 0, &Header::aad(1, stream::CAMERA_LOW, 0, 0));
        packet.resize(crate::wire::HEADER + crate::wire::TAG, 0);
        let mut events = Vec::new();
        for at in 0..MAX_EARLY_DATAGRAMS as u64 + 2 {
            net.receive(at, at, &packet, &mut events);
        }
        assert_eq!(net.early.len(), MAX_EARLY_DATAGRAMS);
        assert_eq!(net.early.front().unwrap().0, 2);
        assert_eq!(net.strays, 2);
    }

    #[test]
    fn the_sound_target_names_its_winning_term() {
        assert_eq!(sound_target(1_000_000, 100_000, 200_000, false), (700_000, "S − need"));
        assert_eq!(sound_target(960_000, 1_000_000, 0, false), (80_000, "S/12"));
        assert_eq!(sound_target(300_000, 1_000_000, 0, false), (57_600, "floor"));
        assert_eq!(sound_target(3_000_000, 0, 0, true), (57_600, "floor"));
    }

    #[test]
    fn a_changed_term_is_logged_at_most_once_a_second() {
        assert!(sound_line_due(None, false, "floor", 0), "the first choice is logged");
        let last = Some(("S/12", 1_000));
        assert!(!sound_line_due(last, false, "S/12", 5_000_000), "an unchanged term and rung write nothing");
        assert!(!sound_line_due(last, false, "S − need", 1_000 + SOUND_TERM_LINE_US - 1), "a flapping term waits");
        assert!(sound_line_due(last, false, "S − need", 1_000 + SOUND_TERM_LINE_US), "a changed term is logged after the wait");
        assert!(sound_line_due(last, true, "S/12", 2_000), "a rung change is logged at once");
    }

    #[test]
    fn a_pinned_sound_rung_overrides_the_opening_floor_only_after_admission() {
        for (pin, rung) in [(2, 2), (usize::MAX, RUNGS - 1)] {
            let (mut net, commands, mut step) = share_net_with_pin(StillSource(None), &[(2, 0)], Some(pin));
            let (tx, rx) = std::sync::mpsc::channel();
            let mask = Arc::new(AtomicU8::new(0));
            commands.send(NetCommand::ShareSound(Some(SoundFeed { rx, mask: mask.clone(), loss: Arc::default() }))).unwrap();
            commands.send(NetCommand::PeerSound(2, true)).unwrap();
            step(&mut net, 0);
            assert_eq!(mask.load(Ordering::Relaxed), 1 << rung, "encode the pin from the first group");
            let group = |seq| tx.send(StreamPacket {
                seq, capture_us: 0, restart: false, payloads: std::array::from_fn(|r| vec![1; 10 + r]),
            }).unwrap();
            let mut out = Vec::new();
            group(0);
            net.send_sound(1, false, 2 * crate::session::START_BPS, &mut out);
            assert!(net.peers[0].sound_suspended, "even the doubled opening budget cannot admit sound");
            assert_eq!(net.mesh.peer(&2).unwrap().stats.share_sound_sent, 0);
            assert_eq!(net.peers[0].sound_flowing(1), 0);
            group(GROUP_SLOTS);
            net.send_sound(2, false, 0, &mut out);
            let stats = &net.mesh.peer(&2).unwrap().stats;
            assert_eq!(stats.share_keys_sent, 0, "the opening floor would still apply without the pin");
            assert_eq!(stats.share_sound_sent, 1, "the smaller picture floor admits sound");
            let overhead = crate::wire::HEADER + crate::wire::TAG + crate::wire::VOICE_HEADER;
            assert_eq!(stats.share_sound_bytes, (overhead + 10 + rung) as u64, "the sealed packet uses the pin");
            assert_eq!(net.peers[0].sound_flowing(2), rung_wire_bps(rung));
            assert_eq!(mask.load(Ordering::Relaxed), 1 << rung);
        }
    }

    #[test]
    fn unwatching_peer_clears_wanted_and_stops_padding() {
        use super::super::codec::Packet;

        let source = StillSource(Some(Packet { data: vec![1], key: true, pts_100ns: 0 }));
        let (mut net, commands, mut step) = share_net(source, &[(2, 0)]);
        let mut now = 0;
        loop {
            let pads = step(&mut net, now);
            let peer = net.mesh.peer(&2).unwrap();
            if pads > 0 && peer.wanted_bps() > 0 && peer.stats.padding_sent > 0 && net.next_wake_us().is_some() { break; }
            assert!(now < 2_000_000, "watching must arm padding and its wake within two seconds");
            now += 1_000;
        }
        commands.send(NetCommand::PeerView(2, View::default())).unwrap();
        now += 1_000;
        assert_eq!(step(&mut net, now), 0, "sent padding while closing the view");
        let before = net.mesh.peer(&2).unwrap().stats;
        for tick in 0..=2_000 {
            if tick > 0 {
                now += 1_000;
                assert_eq!(step(&mut net, now), 0, "padding on the wire at {now} µs");
            }
            let peer = net.mesh.peer(&2).unwrap();
            assert_eq!(peer.wanted_bps(), 0, "unwatched peer still wanted padding");
            assert_eq!(peer.stats.padding_sent, before.padding_sent, "padding count rose after unwatch");
            assert_eq!(peer.next_send_us(), None, "peer has a send deadline at {now} µs");
            assert_eq!(net.next_wake_us(), None, "net has a padding wake at {now} µs");
        }
        assert!(net.mesh.peer(&2).unwrap().stats.received > before.received, "feedback must continue after unwatch");
    }

    #[test]
    fn a_share_picture_is_delivered_when_every_watcher_has_sent_it() {
        use super::super::codec::Packet;
        use std::sync::mpsc::channel;

        struct Source {
            packets: Receiver<Packet>,
            popped: Arc<AtomicU64>,
            reports: Arc<Mutex<Vec<u64>>>,
        }
        impl EncodedSource for Source {
            fn pop(&mut self) -> Option<Packet> {
                let packet = self.packets.try_recv().ok()?;
                self.popped.fetch_add(1, Ordering::Relaxed);
                Some(packet)
            }
            fn delivered(&mut self, pictures: u64) {
                let mut reports = self.reports.lock().unwrap();
                assert!(pictures > reports.last().copied().unwrap_or(0), "each callback must advance delivery");
                assert!(pictures <= self.popped.load(Ordering::Relaxed), "reported a picture the source still holds");
                reports.push(pictures);
            }
            fn want(&mut self, _: u32, _: u32, _: u32) {}
            fn set_kbps(&mut self, _: u32) {}
            fn key_now(&mut self) {}
            fn set_wake(&mut self, _: Arc<dyn Fn() + Send + Sync>) {}
        }
        let (tx, packets) = channel();
        let popped = Arc::new(AtomicU64::new(0));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let source = Source { packets, popped: popped.clone(), reports: reports.clone() };
        let (mut net, commands, mut step) = share_net(source, &[(2, 3_000_000), (3, 300_000)]);
        let picture = |size, key| tx.send(Packet { data: vec![1; size], key, pts_100ns: 0 }).unwrap();
        picture(16_000, true);
        let mut now = 0;
        let mut slow_since = None;
        // Let the opening key drain and the two estimates diverge for a full logging window.
        loop {
            step(&mut net, now);
            let fast_rate = net.mesh.peer(&2).unwrap().estimate_bps();
            if fast_rate > 2 * net.mesh.peer(&3).unwrap().estimate_bps() {
                let since = *slow_since.get_or_insert(now);
                if now - since >= crate::rate::DELIVERY_WINDOW_US && reports.lock().unwrap().last() == Some(&1) { break; }
            } else {
                slow_since = None;
            }
            assert!(now < 2_000_000, "the opening key must drain and the two path estimates must diverge");
            now += 1_000;
        }
        picture(8_000, false);
        picture(32, false);
        loop {
            now += 1_000;
            step(&mut net, now);
            let fast = net.mesh.peer(&2).unwrap().stats.share_frames_sent;
            let slow = net.mesh.peer(&3).unwrap();
            let sent = slow.stats.share_frames_sent;
            assert_eq!(reports.lock().unwrap().last().copied().unwrap_or(0), fast.min(sent),
                "only pictures released by both pacers are delivered at {now} µs");
            if fast == 3 && sent == 1 {
                assert_eq!(slow.share_pictures_queued(), 2, "the thin watcher still holds pictures 2 and 3");
                break;
            }
            assert!(now < 3_000_000, "the clean watcher must overtake the thin watcher: sent {fast} and {sent}");
        }
        commands.send(NetCommand::PeerView(3, View::default())).unwrap();
        now += 1_000;
        step(&mut net, now);
        assert_eq!(&*reports.lock().unwrap(), &[1, 3], "closing the thin watcher releases both pending pictures");
        for number in 4..=6 {
            picture(32, false);
            now += 1_000;
            step(&mut net, now);
            assert_eq!(popped.load(Ordering::Relaxed), number, "the clean watcher is ready for picture {number}");
            now += 1_000;
            step(&mut net, now);
            assert_eq!(reports.lock().unwrap().last(), Some(&number), "picture {number} must be delivered within one step");
        }
    }

    #[test]
    fn share_keeps_panel_resolution_and_waits_only_for_fps_increases() {
        #[derive(Default)]
        struct Requests {
            wants: Vec<View>,
            kbps: Vec<u32>,
            keys: usize,
        }
        struct Source(Arc<Mutex<Requests>>, Receiver<super::super::codec::Packet>);
        impl EncodedSource for Source {
            fn want(&mut self, width: u32, height: u32, fps: u32) {
                self.0.lock().unwrap().wants.push(View { width, height, fps });
            }
            fn set_kbps(&mut self, kbps: u32) { self.0.lock().unwrap().kbps.push(kbps); }
            fn set_wake(&mut self, _: Arc<dyn Fn() + Send + Sync>) {}
            fn key_now(&mut self) { self.0.lock().unwrap().keys += 1; }
            fn pop(&mut self) -> Option<super::super::codec::Packet> { self.1.try_recv().ok() }
        }

        let requests = Arc::new(Mutex::new(Requests::default()));
        let key_count = || requests.lock().unwrap().keys;
        let caps = VideoCaps { width: 1920, height: 1080, fps: 60, content: crate::guard::Content::Share };
        use super::super::codec::Packet;
        let (tx, packets) = std::sync::mpsc::channel();
        let queue = |bytes, key, pts_100ns| tx.send(Packet { data: vec![0; bytes], key, pts_100ns }).unwrap();
        queue(50_000, true, 0);
        queue(8_750, false, 10);
        let mut share = Share::new(caps, Box::new(Source(requests.clone(), packets)), Arc::new(|| {}));
        let panel = View { width: 1280, height: 720, fps: 30 };
        let prior = share_frame_bits(panel.width, panel.height);
        assert_eq!(prior, 75_000, "a new 720p share starts with the top rung's saturation budget");
        for (now, rate, fps) in [
            (0, 100_000, 1),
            (1, 2_500_000, 1), // The key leaves the prior in force.
            (2, 2_500_000, 30), // The first measured P-frame fits 30 fps immediately.
            (3, 2_000_000, 15),
            (4, 1_200_000, 10),
            (5, 800_000, 5),
            (6, 400_000, 2),
            (7, 100_000, 1),
            // The dip still supports 2 fps but interrupts the wait for every higher step.
            (1_000_000, 20_000_000, 1),
            (1_200_000, 400_000, 1),
            (1_499_999, 20_000_000, 1),
            (1_500_000, 20_000_000, 2),
            (1_999_998, 20_000_000, 2),
            (1_999_999, 20_000_000, 30),
        ] {
            let frame_bits = if now <= 1 { prior } else { 70_000 };
            assert_eq!(share.frame_bits(panel), frame_bits, "sound and video must budget the same frame cost");
            share.next(now, panel, prior, rate, false, true);
            assert_eq!(share.wanted_bps, estimate_for(frame_bits * u64::from(panel.fps)),
                "a still source needs the panel rate even while the encoder runs at {fps} fps");
            if now == 0 { assert_eq!(key_count(), 1, "opening the panel requests exactly one key frame"); }
            let (want, kbps) = {
                let requests = requests.lock().unwrap();
                (*requests.wants.last().expect("the open panel must request capture"),
                    u64::from(*requests.kbps.last().expect("the open panel must set the encoder bitrate")))
            };
            assert_eq!((want.width, want.height), (panel.width, panel.height), "the share keeps the panel's resolution at {rate} bit/s");
            assert_eq!(want.fps, fps, "fps must drop immediately and rise after one delivery window at {now} µs, {rate} bit/s");
            let ask_kbps = (video_ask(rate) / 1_000).max(1);
            assert_eq!(kbps, ask_kbps.max((frame_bits * u64::from(fps)).div_ceil(1_000)),
                "the encoder gets the full video ask or a full frame's bits per frame, at {rate} bit/s");
            // At the lowest link rate, even one full picture costs more than the video ask.
            assert!(kbps * 1_000 / u64::from(fps) >= frame_bits, "the encoder must have {frame_bits} bits per frame at {fps} fps, {kbps} kbit/s");
        }
        let wants: Vec<_> = requests.lock().unwrap().wants.iter().map(|view| view.fps).collect();
        assert_eq!(wants, [0, 1, 30, 15, 10, 5, 2, 1, 2, 30], "the first P-frame and sustained recoveries raise capture fps");
        assert_eq!(key_count(), 1, "the entire fps walk requests no additional key frames");
        let resized = View { width: 640, height: 360, ..panel };
        let resized_prior = share_frame_bits(resized.width, resized.height);
        assert_eq!(share.frame_bits(resized), resized_prior, "sound must see the new size's prior on the resize tick");
        share.next(5_000_000, resized, resized_prior, 20_000_000, false, true);
        assert_eq!(share.wanted_bps, estimate_for(resized_prior * u64::from(resized.fps)), "resizing discards the old measurement");
        assert_eq!(key_count(), 2, "resizing the panel requests exactly one more key frame");
        share.next(5_000_001, View::default(), 0, 100_000, false, false);
        assert_eq!(share.wanted_bps, 0, "closing the last panel releases its wanted estimate");

        // On reopening, the first small P-frame replaces the pixel prior. The
        // second admission in this wake uses the plan made before either pop.
        queue(200, false, 20);
        queue(100, false, 30);
        let now = 5_000_002;
        let controls = || {
            let r = requests.lock().unwrap();
            (r.kbps.len(), r.wants.len())
        };
        let (kbps, wants) = controls();
        assert_eq!(share.next(now, panel, prior, 100_000, false, true).map(|p| p.pts_100ns),
            Some(20), "the first admission pops the first P-frame under the reopening plan");
        assert_eq!(share.admit(now).map(|p| p.pts_100ns), Some(30), "the second admission pops the next P-frame on the same wake");
        assert_eq!(controls(), (kbps + 1, wants + 1), "two admissions publish exactly one bitrate and one capture request in the step");
        assert_eq!(share.wanted_bps, estimate_for(prior * u64::from(panel.fps)), "watchers keep the rate planned before either pop");
    }

    #[test]
    fn a_delivery_paced_share_keeps_the_panel_fps_on_a_thin_estimate() {
        struct Source { paced: bool, fps: Arc<AtomicU64> }
        impl EncodedSource for Source {
            fn paced_by_delivery(&self) -> bool { self.paced }
            fn want(&mut self, _: u32, _: u32, fps: u32) { self.fps.store(fps.into(), Ordering::Relaxed); }
            fn set_kbps(&mut self, _: u32) {}
            fn set_wake(&mut self, _: Arc<dyn Fn() + Send + Sync>) {}
            fn key_now(&mut self) {}
            fn pop(&mut self) -> Option<super::super::codec::Packet> { None }
        }
        let panel = View { width: 1280, height: 720, fps: 30 };
        let caps = VideoCaps { width: panel.width, height: panel.height, fps: panel.fps, content: crate::guard::Content::Share };
        let prior = share_frame_bits(panel.width, panel.height);
        for paced in [false, true] {
            let fps = Arc::new(AtomicU64::new(0));
            let mut share = Share::new(caps, Box::new(Source { paced, fps: fps.clone() }), Arc::new(|| {}));
            for now in [0, SHARE_UP_WAIT_US, 2 * SHARE_UP_WAIT_US] {
                share.next(now, panel, prior, 100_000, false, true);
                assert_eq!(fps.load(Ordering::Relaxed), if paced { u64::from(panel.fps) } else { 1 },
                    "source capture ceiling on a thin estimate at {now} µs, delivery paced = {paced}");
            }
        }
    }

    #[test]
    fn a_share_coalesces_key_requests_until_the_encoder_answers() {
        use super::super::codec::Packet;

        struct Source {
            asks: Arc<AtomicU64>,
            packets: Receiver<Packet>,
        }
        impl EncodedSource for Source {
            fn want(&mut self, _: u32, _: u32, _: u32) {}
            fn set_kbps(&mut self, _: u32) {}
            fn set_wake(&mut self, _: Arc<dyn Fn() + Send + Sync>) {}
            fn key_now(&mut self) { self.asks.fetch_add(1, Ordering::Relaxed); }
            fn pop(&mut self) -> Option<Packet> { self.packets.try_recv().ok() }
        }

        let asks = Arc::new(AtomicU64::new(0));
        let (tx, packets) = std::sync::mpsc::channel();
        let source = Source { asks: asks.clone(), packets };
        let panel = View { width: 640, height: 360, fps: 30 };
        let caps = VideoCaps { width: panel.width, height: panel.height, fps: panel.fps, content: crate::guard::Content::Share };
        let mut share = Share::new(caps, Box::new(source), Arc::new(|| {}));
        let prior = share_frame_bits(panel.width, panel.height);
        let mut next = |now, key, ready| {
            let popped = share.next(now, panel, prior, 1_000_000, key, ready);
            (popped.map(|p| p.key), asks.load(Ordering::Relaxed))
        };
        let encoded = |key| tx.send(Packet { data: vec![1], key, pts_100ns: 0 }).unwrap();

        assert_eq!(next(0, false, true), (None, 1), "opening asks for a key before the encoder has output");
        encoded(true);
        assert_eq!(next(2_000, true, false), (None, 1), "the watcher's request must share the opening key");
        assert_eq!(next(4_000, false, true), (Some(true), 1), "the outstanding key answers both requests");
        encoded(false);
        assert_eq!(next(6_000, false, true), (Some(false), 1));
        let due = 4_000 + crate::session::SHARE_RETRY_US;
        assert_eq!(next(due, false, true), (None, 1), "the answered request must stay withdrawn after the retry interval");
        assert_eq!(next(due + 1, true, true), (None, 2), "a later request asks for another key");
        assert_eq!(next(due + 2, true, true), (None, 2), "an empty pop keeps the ask outstanding");
        encoded(false);
        assert_eq!(next(due + 3, false, true), (Some(false), 2));
        assert_eq!(next(due + 4, false, true), (None, 3), "a P-frame leaves the pending request to be tried again");
        encoded(false);
        assert_eq!(next(due + 5, false, true), (Some(false), 3));
        assert_eq!(next(due + 6, false, true), (None, 3), "no request remains after this P-frame");
        assert_eq!(next(due + 7, true, true), (None, 4), "a new request can retry the unhonoured ask");
    }

    #[test]
    fn a_watch_debounces_panel_resizes_and_closes_immediately() {
        let mut sub = Subscription::default();
        let large = View { width: 1280, height: 720, fps: 30 };
        let small = View { width: 640, height: 360, fps: 30 };
        sub.set(0, small);
        assert_eq!(sub.announced, small, "the initial VIEW is already queued by Watch");
        sub.set(100_000, large);
        sub.set(200_000, large);
        assert_eq!(sub.changed(399_999), None, "still resizing up");
        assert_eq!(sub.changed(400_000), Some(large), "stable larger panel is sent after 300 ms");
        sub.set(500_000, small);
        assert_eq!(sub.changed(1_499_999), None, "still resizing down");
        assert_eq!(sub.changed(1_500_000), Some(small), "stable smaller panel is sent after 1 s");
        sub.set(1_500_001, View::default());
        assert_eq!(sub.announced, View::default(), "closing was signalled immediately by Watch");
        assert_eq!(sub.changed(2_500_001), None, "unchanged panel must not resend a reliable VIEW");
    }
}
