//! A running call: the workers behind the sans-IO core, and the handle the UI thread holds.
//!
//! Workers run through the caller's [`Spawn`]. The network worker starts a decode worker on each
//! participant's first frame. Town passes its thread spawner; tests and the probe pass [`std_spawn`]. Every
//! method of [`Call`] returns at once: the UI thread sends commands on channels and reads what the
//! workers published with `try_recv` and atomics. Voice runs in the app's audio callbacks through
//! [`voice::VoiceIn`] and [`voice::VoiceOut`], which never allocate or wait.
//!
//! Media leaves through each participant's link (`Join::out`) and arrives through one inlet
//! ([`Call::inlet`]) that every link feeds. A synthetic call opens no device: the codecs and
//! sources are the only ways to media, and this module calls no platform capture.

pub mod audio;
pub mod clip_audio;
pub mod codec;
pub mod cue;
mod decode;
mod encode;
mod handoff;
mod bridge;
mod net;
pub mod share_audio;
mod sound;
#[cfg(test)]
mod test_clock;
pub mod synth;
pub mod voice;

use codec::{Codecs, Picture};
use crate::aec::RenderRefRing;
pub use clip_audio::{clip_speaker, ClipFeed, ClipSpeaker, ClipTransport, Spare, CHUNKS, CHUNK_FRAMES};
pub use cue::{cue_speaker, CueNote, CuePatch, CueShot, CueSpeaker, CueTrigger, CueWave, CUES, CUE_NOTES, CUE_QUEUE, CUE_VOICES};
pub use crate::guard::{Content, VideoCaps};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use synth::Synth;
pub use share_audio::{ShareSoundSource, SoundRecord, ShareSound, ShareSoundCounts};
use sound::{SoundJob, SoundWorker};
use voice::{AudioLevels, VoiceMarks};
pub use voice::{PeerTranscriptTap, SourceLevel, TapFrame, TranscriptTap};
use crate::wire::stream;

/// The caller's name for a participant (Town: an index of the linked device).
pub type PeerId = u64;

/// How a web guest reaches the other participants in a call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GuestMediaMode {
    #[default]
    HostBridged,
    DirectMesh,
}

/// Starts one long-lived worker thread: a name and the loop it runs.
pub type Spawn = Arc<dyn Fn(&'static str, Box<dyn FnOnce() + Send>) + Send + Sync>;

/// [`Spawn`] on plain threads, for tests and the probe.
pub fn std_spawn() -> Spawn {
    Arc::new(|name, f| {
        std::thread::Builder::new().name(name.to_string()).spawn(f).expect("a call worker thread");
    })
}

/// [`std_spawn`] that also counts the workers that panicked, for tests: a panicked worker never
/// sends `WorkerDone`, so a wait with no deadline needs this to see it.
#[cfg(test)]
pub(crate) fn watched_spawn(panicked: Arc<AtomicUsize>) -> Spawn {
    let test = std::thread::current();
    Arc::new(move |name, f| {
        let panicked = panicked.clone();
        let test = test.clone();
        std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() {
                    panicked.fetch_add(1, Ordering::Relaxed);
                    test.unpark();
                }
            })
            .expect("a call worker thread");
    })
}

/// How many datagrams the inlet holds before a link drops and counts them.
pub const INLET: usize = 2048;
/// Camera frames waiting for the encoder: the newest matters, an older one is dropped.
const CAMERA_QUEUE: usize = 2;

/// One datagram as its link read it: the sender's address, the bytes, and when the reading
/// thread took it off its socket.
#[derive(Debug)]
pub struct Received {
    pub from: SocketAddr,
    pub bytes: Vec<u8>,
    pub read_at: Instant,
    /// A rig on the call's simulated clock hands datagrams over at simulated times.
    #[cfg(test)]
    simulated_us: Option<u64>,
}

impl Received {
    pub fn new(from: SocketAddr, bytes: Vec<u8>, read_at: Instant) -> Self {
        Self { from, bytes, read_at, #[cfg(test)] simulated_us: None }
    }

    /// Stamped now for the inlet doorbell and for rigs that stand in for the socket.
    pub fn now(from: SocketAddr, bytes: Vec<u8>) -> Self {
        Self::new(from, bytes, Instant::now())
    }

    #[cfg(test)]
    pub(crate) fn simulated(from: SocketAddr, bytes: Vec<u8>, at_us: u64) -> Self {
        Self { simulated_us: Some(at_us), ..Self::now(from, bytes) }
    }
}

/// The datagram inlet of a link. Successive calls can receive from the same link sender.
#[derive(Clone)]
pub struct Inlet {
    tx: SyncSender<Received>,
    rx: Arc<Mutex<Receiver<Received>>>,
}

impl Inlet {
    pub fn new() -> Self {
        let (tx, rx) = sync_channel(INLET);
        Self { tx, rx: Arc::new(Mutex::new(rx)) }
    }

    pub fn sender(&self) -> SyncSender<Received> {
        self.tx.clone()
    }
}

impl Default for Inlet {
    fn default() -> Self { Self::new() }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EchoCancelMode {
    #[default]
    Off,
    OsHardware,
    Software,
}

pub struct CallConfig {
    /// The link's existing inlet, or a fresh inlet for this call.
    pub inlet: Option<Inlet>,
    /// Simulate this one-way path on each joined link's outgoing datagrams.
    pub link_shape: Option<crate::sim::PathConfig>,
    /// Select this share sound rung for every admitted watcher.
    pub share_sound_rung: Option<usize>,
    pub call_id: [u8; 16],
    /// This device's key, as the link proved it.
    pub my_pub: Vec<u8>,
    /// The initial outgoing video source, if any. Voice and a share can join independently.
    pub video: Option<VideoConfig>,
    pub voice: VoiceSource,
    pub echo_cancel: EchoCancelMode,
    /// The installed output port's reference, used for software echo cancellation.
    pub render_ref: Arc<RenderRefRing>,
    pub codecs: Arc<dyn Codecs>,
    pub spawn: Spawn,
    /// Wakes the UI when there is something to poll (Town: its UI signal).
    pub signal: Arc<dyn Fn() + Send + Sync>,
    /// The media clock's zero: capture times are µs since it.
    pub clock: Instant,
}

pub struct VideoConfig {
    pub caps: VideoCaps,
    pub source: VideoSource,
}

/// A source of externally encoded H.264 access units. All methods run on the network worker
/// and return immediately; the source rings the supplied doorbell when a unit becomes ready.
pub trait EncodedSource: Send {
    fn pop(&mut self) -> Option<codec::Packet>;
    /// The source uses delivery reports to pace capture up to the panel's frame rate.
    fn paced_by_delivery(&self) -> bool { false }
    /// Cumulative popped pictures whose last original fragment has left every open
    /// watcher's pacer. Closing a watcher releases its queue. Only rises.
    fn delivered(&mut self, _pictures: u64) {}
    fn want(&mut self, w: u32, h: u32, fps: u32);
    fn set_kbps(&mut self, kbps: u32);
    fn key_now(&mut self);
    /// Cumulative capture and encoder output counts, when the source can report them.
    fn frame_counts(&self) -> Option<(u64, u64)> { None }
    fn set_wake(&mut self, wake: Arc<dyn Fn() + Send + Sync>);
}

pub enum VideoSource {
    /// The app's camera callback pushes frames through [`Call::video_in`].
    Feed,
    Synthetic(Synth),
    /// A held window, encoded by its owner on demand.
    Encoded(Box<dyn EncodedSource>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VoiceSource {
    /// No microphone or playback until voice joins the session.
    Off,
    /// The app's audio input callback pushes through [`Call::voice_in`].
    Feed,
    /// A tone in talk spurts, from a worker of its own.
    Synthetic { tone_hz: f32 },
}

/// A previous outgoing rate measurement and the path capacity known at that time, in bit/s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateSeed {
    pub bps: u64,
    pub capacity_bps: Option<u64>,
}

/// A participant joins the media: its link and its secrets (W2 exchanges them in the link's
/// encrypted stream).
pub struct Join {
    pub peer: PeerId,
    pub their_pub: Vec<u8>,
    pub key_id: u8,
    pub send_secret: [u8; 32],
    pub recv_secret: [u8; 32],
    /// This participant's link: datagrams for it. A full link keeps them for the next wake.
    pub out: SyncSender<Vec<u8>>,
    /// The link stream's rate cap, bit/s (0: none), set while media flows.
    pub stream_cap: Option<Arc<AtomicU64>>,
    /// The last measured outgoing rate on this link, in bits per second.
    pub start: Option<RateSeed>,
}

enum LinkOut {
    Link(SyncSender<Vec<u8>>),
    Shaped(Sender<(Instant, Vec<u8>)>),
}

impl LinkOut {
    fn try_send(&self, d: Vec<u8>) -> Result<(), std::sync::mpsc::TrySendError<Vec<u8>>> {
        match self {
            Self::Link(out) => out.try_send(d),
            Self::Shaped(inlet) => inlet.send((Instant::now(), d))
                .map_err(|e| std::sync::mpsc::TrySendError::Disconnected(e.0.1)),
        }
    }
}

/// The panel's maximum picture size and refresh; zero closes the subscription.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct View { pub width: u32, pub height: u32, pub fps: u32 }

impl View {
    fn open(self) -> bool { self.width != 0 && self.height != 0 && self.fps != 0 }
}

/// Latest decoded window from a watched participant, separate from their camera and audio.
pub struct SharePicture {
    view: View,
    pub picture: Option<Arc<Picture>>,
    pub capture_us: u64,
    /// When the decode worker published this picture, in the watcher's call clock.
    pub decoded_us: u64,
    pub fresh: bool,
    remote: Option<decode::RemotePictures>,
    returns: Vec<Arc<Picture>>,
}

impl Drop for SharePicture {
    fn drop(&mut self) {
        if let Some(remote) = &self.remote {
            if let Some(p) = self.picture.take() { remote.give_back(p, &mut self.returns); }
            remote.detach(&mut self.returns);
        }
    }
}

enum NetCommand {
    Join {
        join: Join, call_id: Option<[u8; 16]>, voice: bool, watching: bool,
        media_mode: Option<GuestMediaMode>,
        shaped: Option<Sender<(Instant, Vec<u8>)>>,
        marks: Arc<VoiceMarks>, levels: Arc<AudioLevels>,
    },
    PeerVoice { peer: PeerId, on: bool },
    PeerMediaMode { peer: PeerId, mode: Option<GuestMediaMode> },
    ShareRelay { source: PeerId, viewers: Vec<(PeerId, bool)> },
    VoiceSource(voice::VoiceFrames),
    /// Some: hand each remote voice's transcript tap to this sender, now and as voices arrive.
    /// None: switch every remote tap off.
    RemoteTranscriptTaps(Option<Sender<(PeerId, voice::PeerTranscriptTap)>>),
    Rekey { peer: PeerId, key_id: u8, send: [u8; 32], recv: [u8; 32] },
    Leave(PeerId),
    Voice(Option<voice::MixControl>),
    Share(Option<(VideoCaps, Box<dyn EncodedSource>)>),
    ShareSound(Option<net::SoundFeed>),
    PeerSound(PeerId, bool),
    ListenShare(PeerId, Option<u64>),
    BeginWatch(PeerId),
    Watch(PeerId, View),
    PeerView(PeerId, View),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileState {
    /// No media from this participant yet.
    Connecting,
    Live,
    /// Its path is struggling: loss or a low estimate.
    Weak,
}

pub struct Tile {
    /// None: this device.
    pub who: Option<PeerId>,
    pub picture: Option<Arc<Picture>>,
    /// The newest picture's capture time on its sender's clock, µs.
    pub capture_us: u64,
    /// `poll` replaced the picture: upload it.
    pub fresh: bool,
    pub talking: bool,
    pub level: f32,
    pub muted: bool,
    pub camera_off: bool,
    pub state: TileState,
    remote: Option<decode::RemotePictures>,
    returns: Vec<Arc<Picture>>,
    marks: Arc<VoiceMarks>,
    levels: Arc<AudioLevels>,
}

impl Tile {
    fn clear_remote_picture(&mut self) {
        if let (Some(remote), Some(picture)) = (&self.remote, self.picture.take()) {
            remote.give_back(picture, &mut self.returns);
        }
    }
}

impl Drop for Tile {
    fn drop(&mut self) {
        self.clear_remote_picture();
        if let Some(remote) = &self.remote {
            remote.detach(&mut self.returns);
        }
    }
}

/// Per participant, for a details view; never needed to use the call.
#[derive(Clone, Debug, Default)]
pub struct PeerStats {
    pub peer: PeerId,
    pub rtt_us: Option<u64>,
    pub estimate_bps: u64,
    #[cfg(test)]
    in_startup: bool,
    #[cfg(test)]
    loss_events: crate::rate::LossEvents,
    /// The padding goal this link probes toward (bit/s).
    pub wanted_bps: u64,
    /// The random-loss level the estimator learned.
    pub random_loss: f64,
    pub session: crate::session::PeerStats,
    pub video: Option<crate::video::ReceiverStats>,
    /// Datagrams waiting because the link's queue was full, and the longest any of them had
    /// waited since the last stats, in µs.
    pub backlog: usize,
    pub backlog_us: u64,
    pub link_full: u64,
    pub share_received: crate::video::ReceiverStats,
    pub share_decoded: u64,
    pub share_decode_errors: u64,
    pub paced_bytes: usize,
    pub share_source_counts: Option<(u64, u64)>,
    /// Opened microphone datagrams including silence, the voiced subset and their total sealed bytes.
    pub voice_frames: u64,
    pub voice_voiced: u64,
    pub voice_bytes: u64,
    pub voice_concealed: u64,
    pub voice_late: u64,
    pub voice_bad: u64,
    pub voice_queue_dropped: u64,
    pub share_sound_sent: u64,
    /// Groups dropped at the source hand-off, during collection, or on this viewer's full link.
    pub share_sound_dropped: u64,
    pub share_sound_suspended: bool,
    /// Accepted frames and malformed datagrams in the current listening interval.
    pub share_sound_received: u64,
    pub share_sound_bad: u64,
}

#[derive(Clone, Debug, Default)]
pub struct CallStats {
    pub peers: Vec<PeerStats>,
    pub rung: Option<crate::guard::Rung>,
    pub asked_kbps: u32,
    pub pictures_sent: u64,
    pub keys_sent: u64,
    pub encoder: String,
    pub decoder: String,
    /// The engine decoding the watched share: the last share decoder opened (empty before
    /// the share's first key, and where the platform names no engine).
    pub share_decoder: String,
    /// Present while offering a share. Size and cadence follow the panel; only bitrate adapts
    /// to the path in this version. Zero means there are no viewers.
    pub fixed_cell_share_kbps: Option<u32>,
    pub voice_dropped: u64,
    /// Non-audio media no joined peer could open, kept a second for a join that never came.
    pub strays: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallEvent {
    /// The first media from this participant.
    Live(PeerId),
    /// A person-facing reason something doesn't work, e.g. the encoder couldn't open.
    Problem { peer: Option<PeerId>, what: String },
    /// This participant's video stream came in a format this seat cannot decode (the share falls back).
    Undecodable { peer: PeerId, format: codec::StreamFormat },
    /// This seat decodes this participant's video more slowly than it arrives (the share steps down).
    DecodeBehind { peer: PeerId, format: codec::StreamFormat, decode_us: u64, interval_us: u64 },
    /// Every worker has exited.
    Stopped,
}

enum UiMsg {
    Picture { peer: Option<PeerId>, picture: Arc<Picture>, capture_us: u64 },
    Stats { peers: Vec<PeerStats>, voice_dropped: u64, strays: u64, share_kbps: Option<u32> },
    Encoder(String),
    /// A decoder opened for `stream`, by its engine name.
    Decoder { stream: u8, name: String },
    Event(CallEvent),
    DecoderStarted { peer: PeerId, stream: u8, pictures: decode::RemotePictures },
    ShareSound(PeerId, u64, Arc<ShareSound>),
    View(PeerId, View),
    SoundStarted,
    WorkerDone,
}

struct Shared {
    clock: Instant,
    stop: AtomicBool,
    workers: AtomicUsize,
    /// Published by the network worker for the encoder: the lowest estimate over the peers, the
    /// longest pacer delay, the highest video loss level (f64 bits, NaN while unknown), a key frame asked for.
    estimate_bps: AtomicU64,
    pacer_delay_us: AtomicU64,
    loss_level_bits: AtomicU64,
    key_wanted: AtomicBool,
    camera_on: AtomicBool,
    muted: Arc<AtomicBool>,
    soft_muted: Arc<AtomicBool>,
    /// The call-wide switch of remote transcript taps, set by the UI thread and read by the sound
    /// worker before each voice frame: off stops every tap at once, before net hears of it.
    remote_taps: AtomicBool,
    /// Published by the encoder for each link's padding goal. Zero while the camera is off.
    camera_demand_bps: AtomicU64,
    /// Published by the encoder for the stats: its rung (`usize::MAX`: none yet), ask and counts.
    rung: AtomicUsize,
    asked_kbps: AtomicU64,
    pictures_sent: AtomicU64,
    keys_sent: AtomicU64,
}

impl Shared {
    fn new(clock: Instant, camera_on: bool) -> Self {
        Self {
            clock,
            stop: AtomicBool::new(false),
            workers: AtomicUsize::new(0),
            estimate_bps: AtomicU64::new(crate::session::START_BPS),
            pacer_delay_us: AtomicU64::new(0),
            loss_level_bits: AtomicU64::new(f64::NAN.to_bits()),
            key_wanted: AtomicBool::new(true),
            camera_on: AtomicBool::new(camera_on),
            muted: Arc::new(AtomicBool::new(false)),
            soft_muted: Arc::default(),
            remote_taps: AtomicBool::new(false),
            camera_demand_bps: AtomicU64::new(0),
            rung: AtomicUsize::new(usize::MAX),
            asked_kbps: AtomicU64::new(0),
            pictures_sent: AtomicU64::new(0),
            keys_sent: AtomicU64::new(0),
        }
    }

    fn now_us(&self) -> u64 {
        elapsed_us(self.clock)
    }

    /// The read stamp on this call's clock, never after `now`.
    fn read_us(&self, r: &Received, now: u64) -> u64 {
        #[cfg(test)]
        if let Some(us) = r.simulated_us { return us.min(now); }
        #[cfg(test)]
        if test_clock::now().is_some() { return now; }
        (r.read_at.saturating_duration_since(self.clock).as_micros() as u64).min(now)
    }
}

fn elapsed_us(clock: Instant) -> u64 {
    #[cfg(test)]
    if let Some(now) = test_clock::now() { return now; }
    clock.elapsed().as_micros() as u64
}

/// An ordinary worker waits for its next capture. Tests can instead advance the whole call
/// to a specified media time and run just this worker's turn.
fn wait_for_tick(wait: impl FnOnce()) -> bool {
    #[cfg(test)]
    if let Some(running) = test_clock::tick() { return running; }
    wait();
    true
}

/// A doorbell for the network worker: an empty datagram in the inlet.
fn ring(inlet: &SyncSender<Received>) {
    let _ = inlet.try_send(Received::now(SocketAddr::from(([0, 0, 0, 0], 0)), Vec::new()));
}

/// The camera callback's end: NV12 frames of any size (the encoder scales to its rung).
#[derive(Clone)]
pub struct VideoIn {
    frames: SyncSender<CameraFrame>,
    spare: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    clock: Instant,
}

pub(crate) struct CameraFrame {
    width: u32,
    height: u32,
    nv12: Vec<u8>,
    capture_us: u64,
}

impl VideoIn {
    /// One camera picture, 4:2:0 with interleaved chroma (NV12). If the encoder is behind the
    /// frame is dropped: a newer one comes.
    pub fn push_nv12(&self, width: u32, height: u32, nv12: &[u8]) {
        let capture_us = self.clock.elapsed().as_micros() as u64;
        let mut buf = self.spare.try_lock().ok().and_then(|mut s| s.pop()).unwrap_or_default();
        buf.clear();
        buf.extend_from_slice(nv12);
        let _ = self.frames.try_send(CameraFrame { width, height, nv12: buf, capture_us });
    }
}

/// The UI thread's handle. Dropping it stops the call.
pub struct Call {
    link_shape: Option<crate::sim::PathConfig>,
    echo_cancel: EchoCancelMode,
    render_ref: Option<Arc<RenderRefRing>>,
    render_ref_overflows: u64,
    render_ref_overflow_logged_us: Option<u64>,
    shared: Arc<Shared>,
    inlet: SyncSender<Received>,
    commands: Sender<NetCommand>,
    ui: Receiver<UiMsg>,
    ui_tx: Sender<UiMsg>,
    spawn: Spawn,
    signal: Arc<dyn Fn() + Send + Sync>,
    voice_stop: Option<Arc<AtomicBool>>,
    sharing: bool,
    // A guest's first network tick must already use the configured routing policy.
    peer_media_modes: std::collections::BTreeMap<PeerId, GuestMediaMode>,
    // An announced window keeps its session even while its panel is closed.
    peer_shares: std::collections::BTreeSet<PeerId>,
    relay_viewers: std::collections::BTreeMap<PeerId, Vec<(PeerId, bool)>>,
    has_camera: bool,
    shares: std::collections::BTreeMap<PeerId, SharePicture>,
    views: std::collections::VecDeque<(PeerId, View)>,
    // The reliable VIEW may precede Join on a newly opened media session.
    peer_views: std::collections::BTreeMap<PeerId, View>,
    sound_worker: SoundWorker,
    sound_viewers: std::collections::BTreeSet<PeerId>,
    // A publication from before a quick off/on (or rejoin) belongs to the old listener.
    listen_generation: u64,
    listeners: std::collections::BTreeMap<PeerId, (u64, Option<Arc<ShareSound>>)>,
    recycle: Sender<Arc<Picture>>,
    // The camera's encode worker opens on first use: a voice call carries no camera cost.
    codecs: Arc<dyn Codecs>,
    encoded: Sender<encode::Encoded>,
    recycled: Option<Receiver<Arc<Picture>>>,
    voice_in: Option<voice::VoiceIn>,
    transcript_tap: Option<TranscriptTap>,
    voice_out: Option<voice::VoiceOut>,
    video_in: Option<VideoIn>,
    tiles: Vec<Tile>,
    stats: CallStats,
    spawned: usize,
    done: usize,
    stopped: bool,
}

impl Call {
    /// Starts this side of a call: its workers, and the synthetic sources it was given. It opens no
    /// device: a real camera and microphone feed it through [`Call::video_in`] and
    /// [`Call::voice_in`], which the app wires to its own capture.
    pub fn start(mut config: CallConfig) -> Call {
        let (camera, share) = match config.video.take() {
            Some(VideoConfig { caps, source: VideoSource::Encoded(source) }) => (None, Some((caps, source))),
            camera => (camera, None),
        };
        let shared = Arc::new(Shared::new(config.clock, false));
        let Inlet { tx: inlet, rx: inlet_rx } = config.inlet.take().unwrap_or_default();
        let (commands, commands_rx) = channel();
        let (ui_tx, ui) = channel();
        let (video_tx, video_rx) = channel();
        let (recycle, recycle_rx) = channel();
        let my_marks = Arc::new(VoiceMarks::default());
        let signal = config.signal.clone();
        let mut spawned = 0;

        let decoders = decode::Decoders::new(config.spawn.clone(), config.codecs.clone(), shared.clone(), ui_tx.clone(), signal.clone());
        let sound_worker = SoundWorker::channel();
        let net = net::Net::new(&config, shared.clone(), inlet_rx, commands_rx, video_rx, decoders, sound_worker.clone(), inlet.clone(), ui_tx.clone(), signal.clone());
        spawn_worker(&config.spawn, "call network", shared.clone(), ui_tx.clone(), signal.clone(), move || net.run());
        spawned += 1;

        let me = Tile {
            who: None,
            picture: None,
            capture_us: 0,
            fresh: false,
            talking: false,
            level: 0.0,
            muted: false,
            camera_off: true,
            state: TileState::Live,
            marks: my_marks,
            levels: Arc::default(),
            remote: None,
            returns: Vec::new(),
        };
        let mut call = Call {
            link_shape: config.link_shape,
            echo_cancel: config.echo_cancel,
            render_ref: (config.echo_cancel == EchoCancelMode::Software).then_some(config.render_ref),
            render_ref_overflows: 0,
            render_ref_overflow_logged_us: None,
            spawn: config.spawn, ui_tx, signal, voice_stop: None, sharing: false, peer_media_modes: Default::default(), peer_shares: Default::default(), relay_viewers: Default::default(), has_camera: false,
            shares: Default::default(), views: Default::default(), peer_views: Default::default(),
            sound_worker,
            sound_viewers: Default::default(), listen_generation: 0, listeners: Default::default(),
            shared,
            inlet,
            commands,
            ui,
            recycle,
            codecs: config.codecs,
            encoded: video_tx,
            recycled: Some(recycle_rx),
            voice_in: None,
            transcript_tap: None,
            voice_out: None,
            video_in: None,
            tiles: vec![me],
            stats: CallStats::default(),
            spawned,
            done: 0,
            stopped: false,
        };
        if let Some(video) = camera { call.enable_camera(video); }
        call.add_voice(config.voice);
        if let Some((caps, source)) = share { call.add_share(caps, source); }
        call
    }

    /// Turn this device's camera on in a running call. The first call opens the encode worker
    /// (and, for [`VideoSource::Feed`], [`Call::video_in`]); a voice call pays nothing for the
    /// camera before it. Later calls turn the same worker back on. Peers' camera pictures are
    /// decoded whether or not this device sends its own.
    pub fn enable_camera(&mut self, video: VideoConfig) {
        if self.stopped { return }
        if !self.has_camera {
            if matches!(video.source, VideoSource::Encoded(_)) {
                eprintln!("call: an encoded source is a share, not a camera; use add_share");
                return;
            }
            let Some(recycled) = self.recycled.take() else { return };
            let (camera_tx, camera_rx) = sync_channel(CAMERA_QUEUE);
            let spare = Arc::new(std::sync::Mutex::new(Vec::new()));
            if matches!(video.source, VideoSource::Feed) {
                self.video_in = Some(VideoIn { frames: camera_tx, spare: spare.clone(), clock: self.shared.clock });
            }
            let encode = encode::Encode::new(video, self.codecs.clone(), self.shared.clone(), camera_rx, spare,
                self.encoded.clone(), self.inlet.clone(), recycled, self.ui_tx.clone(), self.signal.clone());
            spawn_worker(&self.spawn, "call encode", self.shared.clone(), self.ui_tx.clone(), self.signal.clone(), move || encode.run());
            self.spawned += 1;
            self.has_camera = true;
        }
        self.set_camera(true);
    }

    /// Whether this device's camera is on (enabled and not turned off).
    pub fn camera_on(&self) -> bool { self.has_camera && !self.tiles[0].camera_off }

    /// Where every participant's link puts this call's datagrams (0xE2), with the sender's address.
    pub fn inlet(&self) -> SyncSender<Received> {
        self.inlet.clone()
    }

    /// The audio input callback's half, once (none for a synthetic voice).
    pub fn voice_in(&mut self) -> Option<voice::VoiceIn> {
        self.voice_in.take()
    }

    pub fn echo_cancel_mode(&self) -> EchoCancelMode { self.echo_cancel }

    /// Attach voice to the existing link, without changing its secrets, estimator or pacer.
    pub fn add_voice(&mut self, source: VoiceSource) {
        if self.stopped || self.voice_stop.is_some() || source == VoiceSource::Off { return; }
        let clock = self.shared.clock;
        let muted = self.shared.muted.clone();
        let marks = self.tiles[0].marks.clone();
        if let Some(ring) = &self.render_ref {
            ring.request_reset();
            ring.set_capture_muted(muted.load(Ordering::Relaxed));
            self.render_ref_overflows = ring.overflows();
            self.render_ref_overflow_logged_us = None;
        }
        let (input, mut frames) = voice::voice_in_gated(clock, muted, marks, self.render_ref.clone(), self.shared.soft_muted.clone());
        let (output, mix) = voice::voice_out();
        self.transcript_tap = frames.transcript_tap();
        self.voice_out = Some(output);
        self.send(NetCommand::Voice(Some(mix)));
        self.send(NetCommand::VoiceSource(frames));
        let stop = Arc::new(AtomicBool::new(false));
        self.voice_stop = Some(stop.clone());
        if let VoiceSource::Synthetic { tone_hz } = source {
            let mut input = input;
            let shared = self.shared.clone();
            spawn_worker(&self.spawn, "call synthetic voice", shared.clone(), self.ui_tx.clone(), self.signal.clone(), move || {
                let mut voice = synth::SynthVoice::new(tone_hz);
                let mut block = [0f32; synth::SYNTH_BLOCK];
                let start = Instant::now();
                for n in 0u32.. {
                    let wait = || {
                        if let Some(wait) = (start + std::time::Duration::from_millis(10) * n).checked_duration_since(Instant::now()) {
                            std::thread::sleep(wait);
                        }
                    };
                    if !wait_for_tick(wait) || shared.stop.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) { break; }
                    voice.next_block(&mut block);
                    input.push_mono(synth::SYNTH_RATE, &block);
                }
            });
            self.spawned += 1;
        } else { self.voice_in = Some(input); }
    }

    /// End microphone and playback while leaving a running share on its link.
    pub fn remove_voice(&mut self) {
        if let Some(stop) = self.voice_stop.take() {
            stop.store(true, Ordering::Relaxed);
            self.send(NetCommand::Voice(None));
            self.voice_in = None;
            self.voice_out = None;
            self.render_ref_overflows = 0;
            self.render_ref_overflow_logged_us = None;
            self.transcript_tap = None;
            self.stop_if_idle();
        }
    }

    fn stop_if_idle(&mut self) {
        if self.voice_stop.is_none() && !self.has_camera && !self.sharing && self.peer_shares.is_empty() && self.relay_viewers.is_empty() {
            self.stop();
        }
    }

    /// Offer a held window with no audience. Subscribe each viewer to this source explicitly.
    pub fn add_share(&mut self, caps: VideoCaps, source: Box<dyn EncodedSource>) {
        if !self.stopped {
            self.sharing = true;
            self.peer_views.clear();
            self.send(NetCommand::Share(Some((caps, source))));
        }
    }

    pub fn remove_share(&mut self) {
        if self.sharing {
            self.sharing = false;
            self.peer_views.clear();
            self.send(NetCommand::Share(None));
            self.stop_if_idle();
        }
    }

    /// Apply a remote share offer or its end from reliable signalling. A closed Watch panel
    /// can reopen while the offer lives. Ending the last medium stops the session.
    pub fn set_peer_sharing(&mut self, peer: PeerId, offered: bool) {
        if self.stopped { return; }
        if offered {
            self.peer_shares.insert(peer);
        } else if self.peer_shares.remove(&peer) {
            self.watch_share(peer, View::default());
            self.stop_if_idle();
        }
    }

    /// Request the first share key at Watch, even before layout measures the panel.
    pub fn begin_watch(&mut self, peer: PeerId) {
        if self.stopped || self.shares.contains_key(&peer) { return; }
        self.peer_shares.insert(peer);
        self.shares.insert(peer, SharePicture {
            view: View::default(), picture: None, capture_us: 0, decoded_us: 0, fresh: false, remote: None, returns: Vec::with_capacity(4),
        });
        self.send(NetCommand::BeginWatch(peer));
    }

    /// Set the local viewer's panel size. Closing immediately releases its pictures.
    pub fn watch_share(&mut self, peer: PeerId, view: View) {
        if self.stopped { return; }
        if view.open() {
            self.begin_watch(peer);
            let slot = self.shares.get_mut(&peer).unwrap();
            if slot.view == view { return; }
            // An opening is reliable signalling immediately. Only subsequent resizes debounce.
            if !slot.view.open() { self.views.push_back((peer, view)); }
            slot.view = view;
        } else {
            if self.shares.remove(&peer).is_none() { return; }
            // A final close must reach the reliable signalling owner even if it ends this session.
            self.views.push_back((peer, View::default()));
            self.send(NetCommand::Watch(peer, View::default()));
            return;
        }
        self.send(NetCommand::Watch(peer, view));
    }

    /// A debounced VIEW for the controller to send on the link's reliable signalling stream.
    pub fn take_view(&mut self) -> Option<(PeerId, View)> { self.views.pop_front() }

    /// Apply the other participant's VIEW received on that same reliable link.
    pub fn set_peer_view(&mut self, peer: PeerId, view: View) {
        if self.stopped { return; }
        if view.open() { self.peer_views.insert(peer, view); } else { self.peer_views.remove(&peer); }
        self.send(NetCommand::PeerView(peer, view));
    }

    pub fn share_picture(&self, peer: PeerId) -> Option<&SharePicture> { self.shares.get(&peer) }

    fn start_sound_worker(&mut self) {
        let inlet = self.inlet.clone();
        self.sound_worker.start(&self.spawn, &self.shared, &self.ui_tx, &self.signal, Arc::new(move || ring(&inlet)));
    }

    /// Attach the sharer's sound track for the viewers enabled with `set_peer_sound`.
    /// A new source replaces the previous one.
    pub fn add_share_sound(&mut self, source: Box<dyn ShareSoundSource>) {
        if self.stopped { return; }
        self.start_sound_worker();
        let (tx, rx) = sync_channel(sound::SOUND_FEED_GROUPS);
        let mask = Arc::default();
        let loss = Arc::default();
        self.send(NetCommand::ShareSound(Some(net::SoundFeed { rx, mask: Arc::clone(&mask), loss: Arc::clone(&loss) })));
        let _ = self.sound_worker.tx.send(SoundJob::Attach { input: source, tx, mask, loss });
    }

    pub fn remove_share_sound(&mut self) {
        if !self.stopped {
            self.sound_worker.detach();
            self.send(NetCommand::ShareSound(None));
        }
    }

    /// Sharer: whether this viewer hears the share's sound.
    pub fn set_peer_sound(&mut self, peer: PeerId, on: bool) {
        if self.stopped { return; }
        if on { self.sound_viewers.insert(peer); } else { self.sound_viewers.remove(&peer); }
        self.send(NetCommand::PeerSound(peer, on));
    }

    /// Watcher: take (or stop taking) this sharer's sound.
    pub fn listen_share(&mut self, peer: PeerId, on: bool) {
        if !on {
            self.listeners.remove(&peer);
            self.send(NetCommand::ListenShare(peer, None));
        } else if !self.stopped && !self.listeners.contains_key(&peer) {
            self.start_sound_worker();
            self.listen_generation = self.listen_generation.wrapping_add(1);
            self.listeners.insert(peer, (self.listen_generation, None));
            self.send(NetCommand::ListenShare(peer, Some(self.listen_generation)));
        }
    }

    /// Watcher: this sharer's ring once a sound datagram arrived while listening.
    pub fn share_sound(&self, peer: PeerId) -> Option<&Arc<ShareSound>> {
        self.listeners.get(&peer)?.1.as_ref()
    }

    /// Takes this call's microphone transcription tap, once, initially off.
    pub fn transcript_tap(&mut self) -> Option<TranscriptTap> {
        self.transcript_tap.take()
    }

    /// Enable or disable per-peer 16 kHz transcript taps for all current and future voice peers.
    /// On: every remote voice already heard, and each one heard later, arrives on the returned
    /// receiver with its tap switched on (a voice that reconnects arrives again with a new tap).
    /// Off: every remote tap stops at once and the receiver of the last `on` closes; returns None.
    /// A call that never turns this on allocates no tap and decimates nothing.
    pub fn set_remote_transcript_taps(&mut self, on: bool) -> Option<Receiver<(PeerId, PeerTranscriptTap)>> {
        let on = on && !self.stopped;
        self.shared.remote_taps.store(on, Ordering::Release);
        if !on {
            if !self.stopped { self.send(NetCommand::RemoteTranscriptTaps(None)); }
            return None;
        }
        let (tx, rx) = channel();
        self.send(NetCommand::RemoteTranscriptTaps(Some(tx)));
        Some(rx)
    }

    /// Playback gain and mute for a participant's stream, once its first frame arrived.
    pub fn source_level(&self, peer: PeerId, stream: u8) -> Option<Arc<SourceLevel>> {
        self.tiles.iter().find(|tile| tile.who == Some(peer))?.levels.slot(stream)?.get().cloned()
    }

    /// The audio output callback's half, once.
    pub fn voice_out(&mut self) -> Option<voice::VoiceOut> {
        self.voice_out.take()
    }

    /// The camera callback's end (only for `VideoSource::Feed`).
    pub fn video_in(&self) -> Option<VideoIn> {
        self.video_in.clone()
    }

    pub fn join(&mut self, join: Join) {
        self.join_link(join, None, true);
    }

    /// Joins a peer under its pairwise call id with microphone audio enabled in both directions
    /// when `voice` is true.
    pub fn join_peer(&mut self, join: Join, call_id: [u8; 16], voice: bool) {
        self.join_link(join, Some(call_id), voice);
    }

    /// Changes voice participation while the peer's other media keep flowing.
    pub fn set_peer_voice(&mut self, peer: PeerId, on: bool) {
        self.send(NetCommand::PeerVoice { peer, on });
    }

    /// Mark a peer whose only media path to the other participants is through this host.
    pub fn set_peer_bridged(&mut self, peer: PeerId, bridged: bool) {
        if self.stopped { return; }
        if bridged { self.set_peer_media_mode(peer, GuestMediaMode::HostBridged); }
        else if self.peer_media_modes.remove(&peer).is_some() { self.send(NetCommand::PeerMediaMode { peer, mode: None }); }
    }

    /// May be set before joining so admitting the peer and installing its mode are atomic on the network worker.
    pub fn set_peer_media_mode(&mut self, peer: PeerId, mode: GuestMediaMode) {
        if self.stopped || self.peer_media_modes.insert(peer, mode) == Some(mode) { return }
        if self.tiles.iter().any(|tile| tile.who == Some(peer)) {
            self.send(NetCommand::PeerMediaMode { peer, mode: Some(mode) });
        }
    }

    /// Forward a peer's encoded share to each viewer, including sound where requested.
    /// An empty list releases the relay.
    pub fn set_share_relay(&mut self, source: PeerId, mut viewers: Vec<(PeerId, bool)>) {
        if self.stopped { return; }
        viewers.retain(|&(viewer, _)| viewer != source);
        if viewers.is_empty() {
            if self.relay_viewers.remove(&source).is_none() { return; }
        } else {
            if self.relay_viewers.get(&source) == Some(&viewers) { return; }
            self.relay_viewers.insert(source, viewers.clone());
        }
        self.send(NetCommand::ShareRelay { source, viewers });
    }

    fn join_link(&mut self, join: Join, call_id: Option<[u8; 16]>, voice: bool) {
        if !self.tiles.iter().any(|t| t.who == Some(join.peer)) {
            let marks = Arc::new(VoiceMarks::default());
            self.tiles.push(Tile {
                who: Some(join.peer),
                picture: None,
                capture_us: 0,
                fresh: false,
                talking: false,
                level: 0.0,
                muted: false,
                camera_off: false,
                state: TileState::Connecting,
                marks,
                levels: Arc::default(),
                remote: None,
                returns: Vec::with_capacity(4),
            });
        }
        let id = join.peer;
        let shaped = self.link_shape.map(|config| {
            let (tx, rx) = channel();
            let clock = Instant::now();
            let out = join.out.clone();
            spawn_worker(&self.spawn, "call link shaper", self.shared.clone(), self.ui_tx.clone(), self.signal.clone(),
                move || crate::sim::shape_link(config, id, clock, rx, out));
            self.spawned += 1;
            tx
        });
        let tile = self.tiles.iter().find(|t| t.who == Some(id)).unwrap();
        self.send(NetCommand::Join {
            join, shaped, call_id, voice, watching: self.shares.contains_key(&id), media_mode: self.peer_media_modes.get(&id).copied(),
            marks: tile.marks.clone(), levels: tile.levels.clone(),
        });
        if let Some(&view) = self.peer_views.get(&id) { self.send(NetCommand::PeerView(id, view)); }
        if self.sound_viewers.contains(&id) { self.send(NetCommand::PeerSound(id, true)); }
        if self.listeners.remove(&id).is_some() { self.listen_share(id, true); }
        if let Some(slot) = self.shares.get(&id) {
            let view = slot.view;
            if view.open() { self.send(NetCommand::Watch(id, view)); }
        }
    }

    /// New secrets for a participant (a new epoch after its link came back).
    pub fn rekey(&mut self, peer: PeerId, key_id: u8, send: [u8; 32], recv: [u8; 32]) {
        self.send(NetCommand::Rekey { peer, key_id, send, recv });
    }

    pub fn leave(&mut self, peer: PeerId) {
        self.peer_media_modes.remove(&peer);
        let offered = self.peer_shares.remove(&peer);
        self.relay_viewers.remove(&peer);
        self.relay_viewers.retain(|_, viewers| {
            viewers.retain(|&(id, _)| id != peer);
            !viewers.is_empty()
        });
        self.shares.remove(&peer);
        self.views.retain(|(id, _)| *id != peer);
        self.peer_views.remove(&peer);
        self.sound_viewers.remove(&peer);
        self.listeners.remove(&peer);
        self.tiles.retain(|t| t.who != Some(peer));
        self.send(NetCommand::Leave(peer));
        if offered { self.stop_if_idle(); }
    }

    fn active_render_ref(&self) -> Option<&RenderRefRing> {
        if self.stopped || self.voice_stop.is_none() { return None }
        self.render_ref.as_deref()
    }

    /// Silent voice frames from now on (the framer keeps the stream's clock).
    pub fn set_muted(&mut self, muted: bool) {
        if let Some(ring) = self.active_render_ref() { ring.set_capture_muted(muted); }
        self.shared.muted.store(muted, Ordering::Release);
        self.tiles[0].muted = muted;
    }

    /// Meter the microphone locally and bypass transcription, encoding and transmission.
    pub fn set_soft_muted(&self, on: bool) {
        self.shared.soft_muted.store(on, Ordering::Release);
    }

    /// Duration of locally metered standby input. A stalled input does not advance this clock.
    pub fn standby_capture_us(&self) -> u64 { self.tiles[0].marks.standby_us.load(Ordering::Relaxed) }

    /// Request a fresh software echo path when a capture or playback device reopens or changes.
    pub fn reset_echo_cancel(&self) {
        if let Some(ring) = self.active_render_ref() { ring.request_reset(); }
    }

    /// Stops or restarts encoding; with it off no encoder stays open. Before
    /// [`Call::enable_camera`] there is no camera to turn on.
    pub fn set_camera(&mut self, on: bool) {
        let on = on && self.has_camera;
        self.shared.camera_on.store(on, Ordering::Relaxed);
        self.tiles[0].camera_off = !on;
        if !on {
            self.tiles[0].picture = None;
        }
    }

    /// A participant's marks, from the call's signalling.
    pub fn set_peer_marks(&mut self, peer: PeerId, muted: bool, camera_off: bool) {
        if let Some(t) = self.tiles.iter_mut().find(|t| t.who == Some(peer)) {
            t.muted = muted;
            t.camera_off = camera_off;
            if camera_off {
                t.clear_remote_picture();
            }
        }
    }

    fn send(&self, command: NetCommand) {
        let _ = self.commands.send(command);
        ring(&self.inlet);
    }

    /// What happened since the last poll; keeps the newest picture per tile. `try_recv` only.
    pub fn poll(&mut self) -> Vec<CallEvent> {
        if let Some(ring) = self.active_render_ref() {
            let n = ring.overflows();
            if n > self.render_ref_overflows {
                const OVERFLOW_LOG_INTERVAL_US: u64 = 5_000_000;
                let now_us = self.shared.now_us();
                if self.render_ref_overflow_logged_us.is_none_or(|last| now_us.saturating_sub(last) >= OVERFLOW_LOG_INTERVAL_US) {
                    eprintln!("call: echo reference overflowed on {} more render pushes ({n} total)", n - self.render_ref_overflows);
                    self.render_ref_overflows = n;
                    self.render_ref_overflow_logged_us = Some(now_us);
                }
            }
        }
        let mut events = Vec::new();
        for t in &mut self.tiles {
            t.fresh = false;
            if let Some(remote) = &t.remote {
                remote.retry(&mut t.returns);
            }
        }
        loop {
            match self.ui.try_recv() {
                Ok(UiMsg::Picture { peer, picture, capture_us }) => {
                    let Some(t) = self.tiles.iter_mut().find(|t| t.who == peer) else { continue };
                    if t.camera_off {
                        continue;
                    }
                    if t.state == TileState::Connecting {
                        t.state = TileState::Live;
                    }
                    if let Some(old) = t.picture.replace(picture) {
                        if peer.is_none() {
                            let _ = self.recycle.send(old);
                        }
                    }
                    t.capture_us = capture_us;
                    t.fresh = true;
                }
                Ok(UiMsg::Stats { peers, voice_dropped, strays, share_kbps }) => {
                    for p in &peers {
                        if let Some(t) = self.tiles.iter_mut().find(|t| t.who == Some(p.peer)) {
                            let live = p.session.received > 0;
                            let weak = p.video.is_some_and(|v| v.frames > 0) && p.estimate_bps < 120_000;
                            t.state = match (live, weak) {
                                (false, _) => TileState::Connecting,
                                (true, true) => TileState::Weak,
                                (true, false) => TileState::Live,
                            };
                        }
                    }
                    self.stats.peers = peers;
                    self.stats.voice_dropped = voice_dropped;
                    self.stats.strays = strays;
                    self.stats.fixed_cell_share_kbps = share_kbps;
                }
                Ok(UiMsg::Encoder(name)) => self.stats.encoder = name,
                Ok(UiMsg::Decoder { stream, name }) => {
                    if stream == crate::wire::stream::SHARE { self.stats.share_decoder.clone_from(&name); }
                    self.stats.decoder = name;
                }
                Ok(UiMsg::Event(e)) => {
                    if let CallEvent::Live(peer) = e {
                        if let Some(t) = self.tiles.iter_mut().find(|t| t.who == Some(peer)) {
                            t.state = TileState::Live;
                        }
                    }
                    events.push(e);
                }
                Ok(UiMsg::View(peer, view)) => {
                    if self.shares.get(&peer).is_some_and(|slot| slot.view == view) { self.views.push_back((peer, view)); }
                }
                Ok(UiMsg::ShareSound(peer, generation, sound)) => {
                    if let Some((current, slot)) = self.listeners.get_mut(&peer) {
                        if *current == generation { *slot = Some(sound); }
                    }
                }
                Ok(UiMsg::DecoderStarted { peer, stream: s, pictures }) => {
                    self.spawned += 1;
                    if s == stream::SHARE {
                        if let Some(tile) = self.shares.get_mut(&peer) {
                            if let Some(old) = tile.remote.replace(pictures) {
                                if let Some(pic) = tile.picture.take() { old.give_back(pic, &mut tile.returns); }
                                old.detach(&mut tile.returns);
                            }
                        }
                        continue;
                    }
                    if let Some(t) = self.tiles.iter_mut().find(|t| t.who == Some(peer)) {
                        if let Some(previous) = t.remote.replace(pictures) {
                            previous.detach(&mut t.returns);
                        }
                    }
                }
                Ok(UiMsg::SoundStarted) => self.spawned += 1,
                Ok(UiMsg::WorkerDone) => {
                    self.done += 1;
                    if self.done == self.spawned {
                        events.push(CallEvent::Stopped);
                    }
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        for t in &mut self.tiles {
            if let Some(remote) = &t.remote {
                if let Some((picture, capture_us, _)) = remote.take() {
                    if t.camera_off {
                        remote.give_back(picture, &mut t.returns);
                    } else {
                        if let Some(previous) = t.picture.replace(picture) {
                            remote.give_back(previous, &mut t.returns);
                        }
                        t.capture_us = capture_us;
                        t.fresh = true;
                        if t.state == TileState::Connecting {
                            t.state = TileState::Live;
                        }
                    }
                }
            }
            t.level = t.marks.level();
            t.talking = t.marks.talking() && !t.muted;
        }
        for tile in self.shares.values_mut() {
            tile.fresh = false;
            if let Some(remote) = &tile.remote {
                remote.retry(&mut tile.returns);
                if let Some((picture, capture_us, decoded_us)) = remote.take() {
                    if let Some(old) = tile.picture.replace(picture) { remote.give_back(old, &mut tile.returns); }
                    tile.capture_us = capture_us;
                    tile.decoded_us = decoded_us;
                    tile.fresh = true;
                }
            }
        }
        let rung = self.shared.rung.load(Ordering::Relaxed);
        self.stats.rung = crate::guard::LADDER.get(rung).copied();
        self.stats.asked_kbps = self.shared.asked_kbps.load(Ordering::Relaxed) as u32;
        self.stats.pictures_sent = self.shared.pictures_sent.load(Ordering::Relaxed);
        self.stats.keys_sent = self.shared.keys_sent.load(Ordering::Relaxed);
        events
    }

    /// One tile per participant, this device first.
    pub fn tiles(&self) -> &[Tile] {
        &self.tiles
    }

    pub fn stats(&self) -> &CallStats {
        &self.stats
    }

    /// Tells every worker to stop. They exit within one wake; nothing here waits for them.
    pub fn stop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            let _ = self.sound_worker.tx.send(SoundJob::Stop);
            self.shared.stop.store(true, Ordering::Relaxed);
            ring(&self.inlet);
        }
    }

    /// A stop was requested, by `stop` or by the last medium going. Nothing can be added any more.
    pub fn stopping(&self) -> bool { self.stopped }

    /// Every worker has exited (seen through `poll`).
    pub fn stopped(&self) -> bool {
        self.done == self.spawned
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.stop();
    }
}

fn spawn_worker(
    spawn: &Spawn,
    name: &'static str,
    shared: Arc<Shared>,
    ui: Sender<UiMsg>,
    signal: Arc<dyn Fn() + Send + Sync>,
    f: impl FnOnce() + Send + 'static,
) {
    shared.workers.fetch_add(1, Ordering::Relaxed);
    spawn(name, Box::new(move || {
        f();
        shared.workers.fetch_sub(1, Ordering::Relaxed);
        let _ = ui.send(UiMsg::WorkerDone);
        signal();
    }));
}

#[cfg(test)]
mod shaper_tests {
    use super::*;

    #[test]
    fn a_shaped_link_never_reports_full() {
        let (tx, rx) = channel();
        let link = LinkOut::Shaped(tx);
        let mut previous = Instant::now();
        for i in 0..10_000u32 {
            link.try_send(i.to_le_bytes().to_vec()).expect("the parked worker still accepts every send");
        }
        let sent_by = Instant::now();
        for i in 0..10_000u32 {
            let (stamp, d) = rx.try_recv().unwrap();
            assert!(previous <= stamp && stamp <= sent_by, "stamp belongs to the driver's send");
            assert_eq!(d, i.to_le_bytes(), "each datagram reaches the inlet in order");
            previous = stamp;
        }
        drop(rx);
        assert_eq!(link.try_send(vec![7]), Err(std::sync::mpsc::TrySendError::Disconnected(vec![7])));
    }
}

#[cfg(test)]
mod tests {
    use super::codec::{Decoder, Encoder, TestCodecs};
    use super::*;
    use crate::guard::Rung;
    use std::collections::VecDeque;
    use std::time::Duration;

    fn device(n: u8) -> Vec<u8> {
        let mut k = vec![4u8; 65];
        k[1] = n;
        k
    }

    /// One direction of an in-process link, with room for `slots` datagrams.
    fn link(to: SyncSender<Received>, slots: usize, packet_ms: u64) -> SyncSender<Vec<u8>> {
        let (tx, rx) = sync_channel::<Vec<u8>>(slots);
        forward_link(to, rx, packet_ms);
        tx
    }

    fn forward_link(to: SyncSender<Received>, rx: Receiver<Vec<u8>>, packet_ms: u64) {
        std::thread::spawn(move || {
            let from = SocketAddr::from(([192, 0, 2, 1], 47100));
            let mut next_packet = Instant::now();
            while let Ok(d) = rx.recv() {
                if to.send(Received::now(from, d)).is_err() {
                    return;
                }
                if packet_ms > 0 {
                    // Keep service earned during a late wake, so timer slop cannot accumulate
                    // and leave voice and feedback permanently ahead of video.
                    next_packet += Duration::from_millis(packet_ms);
                    if let Some(wait) = next_packet.checked_duration_since(Instant::now()) {
                        std::thread::sleep(wait);
                    }
                    continue;
                }
                while let Ok(d) = rx.try_recv() {
                    if to.send(Received::now(from, d)).is_err() {
                        return;
                    }
                }
            }
        });
    }

    /// Service a bounded, lossless link on the call's clock. Only the datagram being
    /// serialized has left its channel; a full channel exerts backpressure on the real driver.
    fn clocked_link(to: SyncSender<Received>, slots: usize, mut on_delivery: impl FnMut(&[u8]))
        -> (SyncSender<Vec<u8>>, impl FnMut(u64, u64)) {
        let (tx, rx) = sync_channel::<Vec<u8>>(slots);
        let from = SocketAddr::from(([192, 0, 2, 1], 47100));
        let mut in_flight: Option<(u64, Vec<u8>)> = None;
        (tx, move |now, bps| {
            let mut at = now;
            loop {
                if let Some((due, d)) = in_flight.take() {
                    if due > now { in_flight = Some((due, d)); break; }
                    on_delivery(&d);
                    to.try_send(Received::simulated(from, d, due)).expect("the receiving worker drains its inlet each tick");
                    at = due;
                }
                let Ok(d) = rx.try_recv() else { break };
                let transit = (d.len() as u64 * 8_000_000).checked_div(bps).unwrap_or(0);
                in_flight = Some((at + transit, d));
            }
        })
    }

    /// `panicked` counts the call's workers that panicked.
    fn config(n: u8, video: bool, tone_hz: f32, codecs: Arc<dyn Codecs>, panicked: &Arc<AtomicUsize>) -> CallConfig {
        CallConfig {
            inlet: None,
            link_shape: None, share_sound_rung: None,
            call_id: [7; 16],
            my_pub: device(n),
            video: video.then_some(VideoConfig {
                caps: VideoCaps { width: 320, height: 180, fps: 30, content: Content::Camera },
                source: VideoSource::Synthetic(Synth::Bands),
            }),
            voice: VoiceSource::Synthetic { tone_hz },
            echo_cancel: EchoCancelMode::Off,
            render_ref: RenderRefRing::new(),
            codecs,
            spawn: watched_spawn(panicked.clone()),
            signal: Arc::new(|| {}),
            clock: Instant::now(),
        }
    }

    /// Two joined calls and their worker panic counter. A slow forward link starts draining
    /// only after A has offered more datagrams than it can hold.
    fn pair(video: bool, codecs: Arc<dyn Codecs>, slots: usize, packet_ms: u64) -> (Call, Call, Arc<AtomicUsize>) {
        let panicked = Arc::new(AtomicUsize::new(0));
        let mut a = Call::start(config(1, video, 440.0, codecs.clone(), &panicked));
        let mut b = Call::start(config(2, video, 660.0, codecs, &panicked));
        let (a_to_b, parked) = if packet_ms == 0 {
            (link(b.inlet(), slots, 0), None)
        } else {
            let (tx, rx) = sync_channel(slots);
            (tx, Some(rx))
        };
        let b_to_a = link(a.inlet(), 256, 0);
        a.join(Join { peer: 2, their_pub: device(2), key_id: 0, send_secret: [1; 32], recv_secret: [2; 32], out: a_to_b, stream_cap: None, start: None });
        b.join(Join { peer: 1, their_pub: device(1), key_id: 0, send_secret: [2; 32], recv_secret: [1; 32], out: b_to_a, stream_cap: None, start: None });
        if let Some(rx) = parked {
            // Net tries the link before publishing the stamped count. With no reader yet,
            // the first datagram beyond its capacity must have gone into net's backlog.
            while !a.stats().peers.first().is_some_and(|p| p.session.sent > slots as u64) {
                a.poll();
                assert_eq!(panicked.load(Ordering::Relaxed), 0, "worker panicked before A filled the forward link");
                std::thread::sleep(Duration::from_millis(2));
            }
            forward_link(b.inlet(), rx, packet_ms);
        }
        (a, b, panicked)
    }

    /// Both devices are fed by the test. Wait for both joins before sending their first sample.
    fn audio_pair() -> (Call, Call, Arc<AtomicUsize>) {
        let panicked = Arc::new(AtomicUsize::new(0));
        let start = |id| {
            let mut cfg = config(id, false, 0.0, Arc::new(TestCodecs), &panicked);
            cfg.voice = VoiceSource::Feed;
            Call::start(cfg)
        };
        let (mut a, mut b) = (start(1), start(2));
        a.join(Join { peer: 2, their_pub: device(2), key_id: 0, send_secret: [1; 32], recv_secret: [2; 32], out: link(b.inlet(), 256, 0), stream_cap: None, start: None });
        b.join(Join { peer: 1, their_pub: device(1), key_id: 0, send_secret: [2; 32], recv_secret: [1; 32], out: link(a.inlet(), 256, 0), stream_cap: None, start: None });
        while a.stats().peers.is_empty() || b.stats().peers.is_empty() {
            a.poll();
            b.poll();
            assert_eq!(panicked.load(Ordering::Relaxed), 0, "worker panicked before the audio peers joined");
            std::thread::sleep(Duration::from_millis(2));
        }
        (a, b, panicked)
    }

    fn tone(samples: &mut [f32], phase: &mut f64, hz: f64, rate: f64) {
        for sample in samples {
            *sample = (0.3 * phase.sin()) as f32;
            *phase = (*phase + std::f64::consts::TAU * hz / rate) % std::f64::consts::TAU;
        }
    }

    /// Goertzel power at one frequency, normalized by the square of the sample count.
    fn tone_power(samples: &[f32], hz: f64, rate: f64) -> f64 {
        let c = 2.0 * (std::f64::consts::TAU * hz / rate).cos();
        let (mut a, mut b) = (0.0, 0.0);
        for &x in samples {
            (a, b) = (f64::from(x) + c * a - b, a);
        }
        (a * a + b * b - c * a * b) / (samples.len() as f64).powi(2)
    }

    #[test]
    fn call_muted_overflow_is_quiet_and_active_overflow_is_counted() {
        let panicked = Arc::new(AtomicUsize::new(0));
        let mut cfg = config(1, false, 0.0, Arc::new(TestCodecs), &panicked);
        cfg.voice = VoiceSource::Feed;
        cfg.echo_cancel = EchoCancelMode::Software;
        let (_, mut output, mut control) = audio::audio_ports();
        let ring = control.render_ref();
        cfg.render_ref = ring.clone();
        let test = std::thread::current();
        cfg.signal = Arc::new(move || test.unpark());
        let mut call = Call::start(cfg);
        assert_eq!(ring.reset_epoch(), 1, "a new software call resets the installed reference");
        let mut input = call.voice_in().unwrap();
        control.attach(None, call.voice_out().unwrap(), call.echo_cancel_mode());
        let mut render = |blocks| {
            for _ in 0..blocks {
                let mut block = [0.0; 480];
                output.fill_planar(48_000.0, block.len(), 1, &mut block);
                output.tap_reference_planar(48_000.0, block.len(), 1, &block);
            }
        };
        render(60);
        call.poll();
        assert!(ring.paused_overflows() > 0, "speaker-only startup must exercise ring overflow");
        assert_eq!((ring.overflows(), call.render_ref_overflows), (0, 0), "startup must stay quiet until capture opens");
        input.push_mono(48_000.0, &[0.0; 480]);
        call.set_muted(true);
        render(60);
        call.set_muted(false);
        render(10);
        call.poll();
        assert_eq!((ring.overflows(), call.render_ref_overflows), (0, 0), "closed-mic mute and reopen must stay quiet");

        input.push_mono(48_000.0, &[0.0; 480]);
        render(60);
        call.poll();
        let active = ring.overflows();
        assert!(active > 0, "a stall after capture resumes must count as active overflow");
        assert_eq!(call.render_ref_overflows, active, "poll must immediately log the first active overflow total");
        call.reset_echo_cancel();
        assert_eq!(ring.reset_epoch(), 2, "the call must forward the route reset after the startup reset");
        render(10);
        assert_eq!(ring.overflows(), active, "a route reopen must suppress further active overflows");
        call.stop();
        loop {
            call.poll();
            assert_eq!(panicked.load(Ordering::Relaxed), 0, "worker panicked during shutdown");
            if call.stopped() { break; }
            std::thread::park();
        }
    }

    fn clocked_call(id: u8, voice: VoiceSource) -> (Call, test_clock::Ticks, test_clock::SoundClock, Arc<AtomicUsize>) {
        let panics = Arc::new(AtomicUsize::new(0));
        let mut cfg = config(id, false, 0.0, Arc::new(TestCodecs), &panics);
        cfg.voice = voice;
        let (spawn, workers) = test_clock::spawn_on_ticks(cfg.spawn);
        cfg.spawn = spawn;
        let test = std::thread::current();
        cfg.signal = Arc::new(move || test.unpark());
        let call = Call::start(cfg);
        let (name, ticks) = workers.try_recv().expect("network worker registered before start returned");
        assert_eq!(name, "call network", "the network tick must settle all queued commands and datagrams");
        (call, ticks, test_clock::SoundClock::new(workers), panics)
    }

    fn stop_clocked_call(mut call: Call, ticks: impl Sized, panics: &AtomicUsize) {
        call.stop();
        drop(ticks);
        loop {
            call.poll();
            assert_eq!(panics.load(Ordering::Relaxed), 0, "a clocked call worker panicked");
            if call.stopped() { break; }
            std::thread::park();
        }
    }

    /// The other end of a link has only the keys and call id negotiated for that link.
    fn peer_link(id: u8, public: Vec<u8>, cid: &[u8; 16], key_id: u8) -> (Join, crate::session::Peer, Receiver<Vec<u8>>) {
        peer_link_to(1, id, public, cid, key_id)
    }

    fn peer_link_to(local: u8, id: u8, public: Vec<u8>, cid: &[u8; 16], key_id: u8) -> (Join, crate::session::Peer, Receiver<Vec<u8>>) {
        let (out, packets) = sync_channel(64);
        let mut remote = crate::session::Peer::new(cid, &public, &device(local));
        let join = Join { peer: id.into(), their_pub: public, key_id, send_secret: [id; 32],
            recv_secret: [id + 10; 32], out, stream_cap: None, start: None };
        remote.install_send_secret(key_id, &join.recv_secret).unwrap();
        remote.install_recv_secret(key_id, &join.send_secret).unwrap();
        (join, remote, packets)
    }

    fn deliver(call: &Call, packet: Vec<u8>) {
        call.inlet.try_send(Received::now(SocketAddr::from(([192, 0, 2, 1], 47100)), packet)).unwrap();
    }

    type SourceWake = Arc<std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>>>;

    struct PcmFeed {
        records: Receiver<SoundRecord>,
        wake: SourceWake,
    }

    impl ShareSoundSource for PcmFeed {
        fn pop(&mut self) -> Option<SoundRecord> { self.records.try_recv().ok() }
        fn set_wake(&mut self, wake: Arc<dyn Fn() + Send + Sync>) {
            assert!(self.wake.set(wake).is_ok(), "a source is attached once");
        }
    }

    struct PcmWriter {
        records: Sender<SoundRecord>,
        wake: SourceWake,
    }

    impl PcmWriter {
        fn send(&self, record: SoundRecord) {
            assert!(self.records.send(record).is_ok(), "the attached source accepts PCM");
            if let Some(wake) = self.wake.get() { wake(); }
        }
    }

    fn sound_feed(call: &mut Call) -> PcmWriter {
        let (tx, rx) = channel();
        let wake = SourceWake::default();
        call.add_share_sound(Box::new(PcmFeed { records: rx, wake: wake.clone() }));
        PcmWriter { records: tx, wake }
    }

    /// One 40 ms source record per group; a split record can follow a 20 ms mic tick.
    fn sound_tone(groups: usize) -> VecDeque<SoundRecord> {
        use share_audio::{PER_DATAGRAM, PACKET, RATE};
        let mut phase = 0.0;
        (0..groups).map(|i| {
            let mut mono = vec![0.0; PACKET * PER_DATAGRAM];
            tone(&mut mono, &mut phase, 660.0, f64::from(RATE));
            SoundRecord { rate: RATE, gen: 1, t_ns: i as u64 * 40_000_000,
                pcm: mono.iter().flat_map(|s| [(s * 32767.0) as i16; 2]).collect() }
        }).collect()
    }

    fn feed_pcm(feed: &PcmWriter, pcm: &[i16], now_us: u64) {
        feed.send(SoundRecord { rate: share_audio::RATE, gen: 1, t_ns: now_us * 1_000,
            pcm: pcm.to_vec() });
    }

    #[derive(Default)]
    struct Serializer {
        fifo: VecDeque<(u64, Vec<u8>)>,
        queue_limit_us: Option<u64>,
        stall: Option<(u64, u64)>,
        held: VecDeque<(u64, Received)>,
        drops: u64,
        burst_start_us: u64,
        burst_bytes: u64,
        burst_bps: Option<u64>,
    }

    impl Serializer {
        fn stalled(&self, at: u64) -> bool {
            self.stall.is_some_and(|(start, len)| (start..start + len).contains(&at))
        }

        fn send(&mut self, now: u64, bps: Option<u64>, d: Vec<u8>) {
            let start = self.fifo.back().map_or(now, |(due, _)| now.max(*due));
            if self.queue_limit_us.is_some_and(|limit| start - now > limit) {
                self.drops += 1;
                return;
            }
            if start == now || bps != self.burst_bps {
                self.burst_start_us = start;
                self.burst_bytes = 0;
                self.burst_bps = bps;
            }
            self.burst_bytes += d.len() as u64;
            // Round each departure to the clock's next microsecond. Adjacent packets
            // keep their fractional service time because the burst has one origin.
            let due = bps.map_or(start, |rate| self.burst_start_us + (self.burst_bytes * 8_000_000).div_ceil(rate));
            self.fifo.push_back((due, d));
        }

        fn deliver_until(&mut self, now: u64, call: &Call, ticks: &test_clock::Ticks, mut observe: impl FnMut(&[u8])) {
            while self.fifo.front().is_some_and(|(due, _)| *due <= now) {
                let (due, d) = self.fifo.pop_front().unwrap();
                observe(&d);
                let packet = Received::simulated(SocketAddr::from(([192, 0, 2, 1], 47100)), d, due);
                // Reads continue during the stall. On resumption the viewer drains
                // one datagram every 97 µs, in wire order, including any new arrivals.
                if let Some(&(last, _)) = self.held.back() {
                    self.held.push_back((due.max(last + 97), packet));
                    continue;
                }
                if let Some((start, len)) = self.stall.filter(|_| self.stalled(due)) {
                    self.held.push_back((start + len, packet));
                    continue;
                }
                call.inlet.try_send(packet).unwrap();
                // Departures between regular ticks need their own wake. The caller
                // already runs the receiver at `now`.
                if due < now && self.fifo.front().is_none_or(|(next, _)| *next != due) {
                    ticks.at_settling_share(due);
                }
            }
            while self.held.front().is_some_and(|(at, _)| *at <= now) {
                let (at, packet) = self.held.pop_front().unwrap();
                call.inlet.try_send(packet).unwrap();
                if at < now { ticks.at_settling_share(at); }
            }
        }
    }

    struct SoundViewer {
        call: Call,
        ticks: test_clock::Ticks,
        sound_clock: test_clock::SoundClock,
        panics: Arc<AtomicUsize>,
        down: Receiver<Vec<u8>>,
        link: Serializer,
        up: Receiver<Vec<u8>>,
    }

    fn assert_floor_sound_datagrams(stats: &PeerStats, why: &str) {
        let sent = stats.share_sound_sent;
        let wire_bytes = crate::wire::HEADER + crate::wire::TAG + crate::wire::VOICE_HEADER
            + 2 + share_audio::PER_DATAGRAM * (1 + 120);
        assert!(sent > 0, "{why}: expected at least one sound datagram");
        assert_eq!(stats.session.share_sound_bytes, sent * wire_bytes as u64,
            "{why}: each floor datagram carries two laced 120-byte CBR packets");
        assert!(stats.session.share_sound_bytes * 8 * 25 <= sent * share_audio::rung_wire_bps(0),
            "{why}: the floor wire budget covers 25 datagrams per second");
    }

    struct SoundCall {
        sender: Call,
        ticks: test_clock::Ticks,
        sound_clock: test_clock::SoundClock,
        panics: Arc<AtomicUsize>,
        viewers: Vec<SoundViewer>,
        bottleneck_bps: Option<u64>,
        now: u64,
    }

    impl SoundCall {
        fn new(n: u8, voice: VoiceSource) -> Self {
            Self::with_picture(n, voice, OnePicture::default())
        }

        fn with_picture(n: u8, voice: VoiceSource, source: OnePicture) -> Self {
            let view = View { width: 1280, height: 720, fps: 30 };
            Self::watching(n, voice, view, source)
        }

        fn unjoined(voice: VoiceSource) -> Self {
            let (sender, ticks, sound_clock, panics) = clocked_call(1, voice);
            Self { sender, ticks, sound_clock, panics, viewers: Vec::new(), bottleneck_bps: None, now: 0 }
        }

        fn watching(n: u8, voice: VoiceSource, view: View, source: impl EncodedSource + 'static) -> Self {
            let mut rig = Self::unjoined(voice);
            rig.sender.add_share(VideoCaps { width: 3840, height: 2160, fps: view.fps, content: Content::Share }, Box::new(source));
            for id in 2..2 + n { rig.add_viewer(id, [7; 16], voice, view); }
            rig
        }

        fn add_viewer(&mut self, id: u8, cid: [u8; 16], voice: VoiceSource, view: View) {
            let (mut call, ticks, sound_clock, panics) = clocked_call(id, voice);
            let (to_viewer, down) = sync_channel(64);
            let (to_sender, up) = sync_channel(64);
            let voice_on = voice != VoiceSource::Off;
            self.sender.join_peer(Join { peer: id.into(), their_pub: device(id), key_id: 0, send_secret: [id; 32],
                recv_secret: [id + 10; 32], out: to_viewer, stream_cap: None, start: None }, cid, voice_on);
            call.join_peer(Join { peer: 1, their_pub: device(1), key_id: 0, send_secret: [id + 10; 32],
                recv_secret: [id; 32], out: to_sender, stream_cap: None, start: None }, cid, voice_on);
            call.watch_share(1, view);
            self.sender.set_peer_view(id.into(), view);
            self.viewers.push(SoundViewer { call, ticks, sound_clock, panics, down, link: Serializer::default(), up });
        }

        fn step(&mut self) {
            self.step_by(20_000);
        }

        fn step_by(&mut self, elapsed: u64) {
            self.step_observing(elapsed, |_| {});
        }

        fn step_observing(&mut self, elapsed: u64, on_send: impl FnMut(&[u8])) {
            self.now += elapsed;
            self.step_sender(on_send);
            self.step_viewers(|_| {});
        }

        fn step_sender(&mut self, mut on_send: impl FnMut(&[u8])) {
            self.sound_clock.at(self.now);
            self.ticks.at(self.now);
            self.sender.poll();
            for v in &mut self.viewers {
                for d in v.down.try_iter() {
                    on_send(&d);
                    v.link.send(self.now, self.bottleneck_bps, d);
                }
            }
        }

        fn step_viewers(&mut self, mut on_arrival: impl FnMut(&[u8])) {
            for v in &mut self.viewers {
                v.link.deliver_until(self.now, &v.call, &v.ticks, &mut on_arrival);
                if v.link.stalled(self.now) { continue; }
                v.ticks.at_settling_share(self.now);
                v.sound_clock.at(self.now);
                v.call.poll();
                for d in v.up.try_iter() { deliver(&self.sender, d); }
            }
        }

        fn warm(&mut self) {
            while self.sender.stats().peers.is_empty() || self.sender.stats().peers.iter().any(|p| p.estimate_bps < 650_000) {
                assert!(self.now < 10_000_000, "each open panel must probe above the mic, sound and one-picture budget");
                self.step();
            }
        }

        fn stop(self) {
            drop(self.sound_clock);
            stop_clocked_call(self.sender, self.ticks, &self.panics);
            for v in self.viewers { drop(v.sound_clock); stop_clocked_call(v.call, v.ticks, &v.panics); }
        }
    }

    struct SizedFrames {
        p_bytes: usize,
        p_count: usize,
        // Rig time, demand, and number of P-frames already emitted at the change.
        wants: Vec<(u64, View, usize)>,
        rates: Vec<(u64, u32)>,
    }

    impl SizedFrames {
        fn assert_one_plan_per_step(&self, created_us: u64) {
            // Share::new closes the source before the step plans capture.
            assert_eq!(self.wants.first(), Some(&(created_us, View::default(), 0)),
                "the constructor must issue the initial closed capture request");
            let repeated_rate = self.rates.windows(2).find(|r| r[0].0 == r[1].0);
            let repeated_want = self.wants[1..].windows(2).find(|w| w[0].0 == w[1].0);
            assert!(repeated_rate.is_none() && repeated_want.is_none(),
                "the source must receive at most one bitrate and one capture request per step: rates {repeated_rate:?}, wants {repeated_want:?}");
        }
    }

    #[derive(Default)]
    struct SizedDelivery {
        popped: usize,
        reported: usize,
        window: Option<CreditWindow>,
    }

    // The window presents independently of the network worker. It holds the newest
    // presentation while out of credits and captures it when a credit arrives.
    #[derive(Default)]
    struct CreditWindow {
        offered: u64,
        held: Option<(u64, usize)>,
        sent: Vec<(u64, usize)>,
        delay_us: u64,
        reports: Vec<usize>,
        returns: VecDeque<(u64, usize)>,
        returned: usize,
    }

    impl CreditWindow {
        fn tick(&mut self, now: u64, offer: Option<usize>) {
            while self.returns.front().is_some_and(|&(due, _)| due <= now) {
                self.returned = self.returns.pop_front().unwrap().1;
            }
            if let Some(bytes) = offer {
                self.offered += 1;
                self.held = Some((now, bytes));
            }
            if self.sent.len() - self.returned < 2 {
                if let Some(picture) = self.held.take() { self.sent.push(picture); }
            }
        }
    }

    struct SizedSource {
        frames: Arc<Mutex<SizedFrames>>,
        encoder: Box<dyn Encoder>,
        key_bytes: usize,
        fps: u32,
        last_capture: Option<u64>,
        delivery: Option<Arc<Mutex<SizedDelivery>>>,
        // A 24-byte opening unit, then the full key after a simulated key-request round trip.
        opening_gap_us: Option<u64>,
    }

    impl SizedSource {
        fn new(key_bytes: usize, p_bytes: usize) -> Self {
            // Keep the test decoder's pixel buffer small. The access units on the wire
            // have the measured sizes and the capture demand uses the real panel dimensions.
            let rung = Rung { width: 8, height: 8, ..crate::guard::LADDER[0] };
            let frames = SizedFrames { p_bytes, p_count: 0, wants: Vec::new(), rates: Vec::new() };
            Self { frames: Arc::new(Mutex::new(frames)), encoder: TestCodecs.encoder(rung, 1).unwrap(),
                key_bytes, fps: 0, last_capture: None, delivery: None, opening_gap_us: None }
        }
    }

    impl EncodedSource for SizedSource {
        fn paced_by_delivery(&self) -> bool { self.delivery.is_some() }
        fn delivered(&mut self, pictures: u64) {
            if let Some(delivery) = &self.delivery {
                let mut d = delivery.lock().unwrap();
                let pictures = usize::try_from(pictures).unwrap();
                assert!((d.reported..=d.popped).contains(&pictures), "delivery credit must advance within the popped pictures");
                d.reported = pictures;
                if let Some(w) = &mut d.window {
                    w.reports.push(pictures);
                    w.returns.push_back((test_clock::now().unwrap() + w.delay_us, pictures));
                }
            }
        }
        fn want(&mut self, width: u32, height: u32, fps: u32) {
            self.fps = fps;
            let mut frames = self.frames.lock().unwrap();
            let count = frames.p_count;
            frames.wants.push((test_clock::now().unwrap_or(0), View { width, height, fps }, count));
        }
        fn set_kbps(&mut self, kbps: u32) {
            self.frames.lock().unwrap().rates.push((test_clock::now().unwrap(), kbps));
        }
        fn key_now(&mut self) {}
        fn set_wake(&mut self, _: Arc<dyn Fn() + Send + Sync>) {}
        fn pop(&mut self) -> Option<codec::Packet> {
            let mut delivery = self.delivery.as_ref().map(|d| d.lock().unwrap());
            let presented = match delivery.as_deref() {
                Some(d) if d.popped - d.reported >= 2 => return None,
                Some(SizedDelivery { window: Some(w), popped, .. }) => Some(*w.sent.get(*popped)?),
                _ => None,
            };
            let now = test_clock::now().unwrap();
            let period = 1_000_000u64.checked_div(u64::from(self.fps))?;
            let capture = match (presented, self.last_capture, self.opening_gap_us) {
                (Some((capture, _)), _, _) => capture,
                (_, Some(last), Some(gap)) => {
                    if now - last < gap { return None; }
                    self.encoder.request_key();
                    self.opening_gap_us = None;
                    now
                }
                (_, Some(last), None) if now - last < period => return None,
                (_, Some(last), None) => now - (now - last) % period,
                (_, None, _) => now,
            };
            self.last_capture = Some(capture);
            let mut packet = self.encoder.push(&[128; 96], (capture * 10) as i64).unwrap().remove(0);
            let bytes = if self.opening_gap_us.is_some() { 24 } else if packet.key { self.key_bytes } else {
                let mut frames = self.frames.lock().unwrap();
                frames.p_count += 1;
                frames.p_bytes
            };
            packet.data.resize(presented.map_or(bytes, |(_, bytes)| bytes), 0x5a);
            if let Some(d) = &mut delivery { d.popped += 1; }
            Some(packet)
        }
    }

    #[test]
    fn a_thin_link_stays_busy_under_delivery_credits() {
        use crate::wire::{share_datagram_bytes, Header, DATAGRAM_OVERHEAD};

        const RATE: u64 = 300_000;
        const SECOND: u64 = 1_000_000;
        const TICK_US: u64 = 2_000;
        struct Leg {
            fraction: f64,
            min: u64,
            mean: f64,
            max: u64,
            delay_cuts: u32,
            outstanding: usize,
            shown: u64,
            offered: u64,
        }
        let wall = Instant::now();
        let view = View { width: 1280, height: 720, fps: 30 };
        let credits = || Arc::new(Mutex::new(SizedDelivery {
            window: Some(CreditWindow { delay_us: 16_000, ..Default::default() }),
            ..Default::default()
        }));
        let delivery = credits();
        let mut source = SizedSource::new(4_000, 4_000);
        let moving_frames = source.frames.clone();
        source.delivery = Some(delivery.clone());
        let mut rig = SoundCall::watching(1, VoiceSource::Off, view, source);
        rig.bottleneck_bps = Some(RATE);
        rig.viewers[0].link.queue_limit_us = Some(crate::sim::PathConfig::default().queue_us);

        let mut arrived = std::collections::BTreeSet::new();
        let cuts = |p: &PeerStats| p.loss_events.tested_cuts + p.loss_events.untested_cuts;
        let mut run = |rig: &mut SoundCall, delivery: &Mutex<SizedDelivery>, leg: &str, wake: u64, bytes: Option<usize>| {
            let start = rig.now;
            let end = start + SECOND;
            let mut next_sender = start + wake;
            let mut next_viewer = start + 2_000;
            let fps = u64::from(view.fps);
            let mut offer = start * fps / SECOND + 1;
            let mut wakes = 0;
            let mut payload = 0;
            let (mut shown, mut outstanding, mut depth) = (0, 0, 0);
            let offered_before = delivery.lock().unwrap().window.as_ref().unwrap().offered;
            let (mut min, mut sum, mut max) = (u64::MAX, 0, 0);
            let before = rig.sender.stats().peers.first();
            let cuts_before = before.map_or(0, cuts);
            let sent_before = before.map_or(0, |p| p.session.share_frames_sent);
            loop {
                let next_offer = bytes.map_or(u64::MAX, |_| (offer * SECOND).div_ceil(fps));
                {
                    let mut d = delivery.lock().unwrap();
                    let w = d.window.as_mut().unwrap();
                    let next_return = w.returns.front().map_or(u64::MAX, |&(due, _)| due);
                    rig.now = end.min(next_sender).min(next_viewer).min(next_offer).min(next_return);
                    let present = rig.now == next_offer;
                    if present { offer += 1; }
                    w.tick(rig.now, bytes.filter(|_| present));
                    outstanding = outstanding.max(w.sent.len() - w.returned);
                }
                if rig.now == next_sender {
                    rig.step_sender(|_| {});
                    next_sender += wake;
                    wakes += 1;
                    let estimate = rig.sender.shared.estimate_bps.load(Ordering::Relaxed);
                    min = min.min(estimate);
                    sum += estimate;
                    max = max.max(estimate);
                }
                if rig.now == next_viewer {
                    rig.step_viewers(|d| {
                        let (h, _) = Header::parse(d).unwrap();
                        if h.stream == stream::SHARE && arrived.insert((h.key_id, h.seq)) {
                            payload += d.len() - DATAGRAM_OVERHEAD;
                        }
                    });
                    next_viewer += 2_000;
                    let picture = rig.viewers[0].call.share_picture(1).unwrap();
                    let d = delivery.lock().unwrap();
                    let w = d.window.as_ref().unwrap();
                    if picture.fresh {
                        shown += 1;
                        let index = w.sent.binary_search_by_key(&picture.capture_us, |&(at, _)| at)
                            .expect("a shown picture must carry a capture the credited window sent");
                        depth = depth.max(w.sent.len() - index - 1);
                    }
                    // No new offers during the switch. Wait for the last moving picture
                    // to reach the viewer independently of the sender's delivery report.
                    if bytes.is_none() && w.held.is_none() && d.popped == w.sent.len()
                        && w.sent.last().is_some_and(|&(at, _)| picture.capture_us == at) { break; }
                }
                if rig.now == end { break; }
            }
            let peer = &rig.sender.stats().peers[0];
            let delay_cuts = cuts(peer) - cuts_before;
            let mean = sum as f64 / wakes as f64;
            let fraction = bytes.map_or(0.0, |size| {
                // Path payload capacity accounts for every fragment header, including
                // the short final datagram of a picture, at the configured link rate.
                let fragments = size.div_ceil(share_datagram_bytes(RATE) - DATAGRAM_OVERHEAD);
                let wire = size + fragments * DATAGRAM_OVERHEAD;
                (payload * 8 * wire) as f64 / (RATE as f64 * size as f64)
            });
            let pictures = peer.session.share_frames_sent - sent_before;
            let offered = delivery.lock().unwrap().window.as_ref().unwrap().offered - offered_before;
            if bytes.is_some() {
                eprintln!("{leg}: payload {fraction:.3}, {:.2} sender wakes/picture ({wakes} wakes), estimate {min}/{mean:.0}/{max} bit/s, {delay_cuts} delay cuts, {shown}/{offered} shown/offered, peak outstanding {outstanding}, depth {depth}",
                    wakes as f64 / pictures as f64);
            }
            assert!(depth <= 4, "{leg}: a shown picture had {depth} newer captures sent ahead");
            Leg { fraction, min, mean, max, delay_cuts, outstanding, shown, offered }
        };

        // The two moving windows share one estimator and one continuous 30 Hz source.
        let busy = run(&mut rig, &delivery, "punctual", TICK_US, Some(4_000));
        let late = run(&mut rig, &delivery, "25 ms", 25_000, Some(4_000));
        run(&mut rig, &delivery, "drain", TICK_US, None);
        let (popped, reported, reports, drained) = {
            let d = delivery.lock().unwrap();
            let w = d.window.as_ref().unwrap();
            let last = rig.viewers[0].call.share_picture(1).unwrap().capture_us;
            (d.popped, d.reported, w.reports.clone(),
                w.held.is_none() && w.sent.len() == d.popped && w.sent.last().is_some_and(|&(at, _)| at == last))
        };
        moving_frames.lock().unwrap().assert_one_plan_per_step(TICK_US);
        // Start the still source on the drained link so its first P-frame fits one slice.
        let still_created_us = rig.now + TICK_US;
        let still_delivery = credits();
        let mut source = SizedSource::new(200, 200);
        let still_frames = source.frames.clone();
        source.delivery = Some(still_delivery.clone());
        rig.sender.add_share(VideoCaps { width: view.width, height: view.height, fps: view.fps, content: Content::Share }, Box::new(source));
        rig.sender.set_peer_view(2, view);
        let still = run(&mut rig, &still_delivery, "still", TICK_US, Some(200));
        still_frames.lock().unwrap().assert_one_plan_per_step(still_created_us);
        let elapsed = rig.now;
        rig.stop();
        eprintln!("thin share: {elapsed} virtual µs, {:?} real, drain {reported} reported / {popped} popped", wall.elapsed());
        assert!(busy.fraction >= 0.75, "punctual share used {:.3} of path payload capacity, below 0.75", busy.fraction);
        assert!(late.fraction >= 0.75, "25 ms sender wakes used {:.3} of path payload capacity, below 0.75", late.fraction);
        assert!(busy.mean <= RATE as f64 * 1.10, "punctual mean estimate {:.0} exceeds 110% of the link", busy.mean);
        assert!(late.min >= RATE * 8 / 10 && late.max <= RATE * 11 / 10,
            "25 ms estimates {}..{} left the 80% to 110% link band", late.min, late.max);
        assert_eq!(late.delay_cuts, 0, "the delay detector cut a clean link under 25 ms sender wakes");
        assert!(late.outstanding <= 2, "the late-wake source spent {} credits ahead of refills", late.outstanding);
        assert!(drained, "all moving pictures must reach the viewer before measuring stills");
        assert_eq!(reported, popped, "the drained pacer must report every popped picture");
        assert!(reports.iter().copied().eq(1..=popped), "each moving picture must be reported exactly once through the drain: {reports:?}");
        assert_eq!(still.offered, u64::from(view.fps), "the window must offer its full rate for one virtual second");
        assert!(still.shown * 5 >= still.offered * 4, "only {} stills shown of {} offered after the drain", still.shown, still.offered);
    }

    #[test]
    fn a_thin_link_ends_startup_near_its_rate() {
        use crate::wire::{voice_flags, Header, Voice};

        let view = View { width: 1280, height: 720, fps: 30 };
        let mut results = Vec::new();
        for (bps, bytes) in [(300_000u64, 4_000), (1_000_000, 12_000)] {
            // SoundCall runs the viewer. Keep the real sending session on the test thread
            // so its startup transition can be read immediately after each feedback datagram.
            let mut rig = SoundCall::unjoined(VoiceSource::Feed);
            let (join, mut sharer, feedback) = peer_link(2, device(2), &[7; 16], 0);
            rig.sender.join_peer(join, [7; 16], true);
            rig.sender.watch_share(2, view);
            let mut viewer_mic = rig.sender.voice_in().unwrap();
            let (mut mic, voice_frames) = voice::voice_in(Instant::now(), Arc::default(), Arc::default());
            let mut source = SizedSource::new(bytes, bytes);
            source.delivery = Some(Default::default());
            source.opening_gap_us = Some(40_000);
            source.want(view.width, view.height, view.fps);
            let mut link = Serializer { queue_limit_us: Some(crate::sim::PathConfig::default().queue_us), ..Default::default() };
            let mut packets = Vec::new();
            let mut events = Vec::new();
            let mut payload = Vec::new();
            let mut block = [0.0; synth::SYNTH_BLOCK];
            let mut talk = synth::SynthVoice::new(440.0);
            let (mut received_voice, mut received_share) = (false, false);
            let wanted = crate::guard::estimate_for(bytes as u64 * 8 * u64::from(view.fps));
            sharer.set_wanted(wanted);
            assert!(sharer.in_startup() && source.paced_by_delivery());
            let mut ended = None;
            'startup: for now in (0..=5_000_000).step_by(2_000) {
                link.deliver_until(now, &rig.sender, &rig.ticks, |d| {
                    let (header, _) = Header::parse(d).unwrap();
                    received_voice |= header.stream == stream::VOICE;
                    received_share |= header.stream == stream::SHARE;
                });
                if now % 10_000 == 0 {
                    talk.next_block(&mut block);
                    test_clock::with_now(now, || {
                        mic.push_mono(48_000.0, &block);
                        viewer_mic.push_mono(48_000.0, &block);
                    });
                }
                rig.step_by(now - rig.now);
                for d in feedback.try_iter() {
                    events.clear();
                    let before = sharer.loss_events();
                    sharer.receive(now, &d, &mut events);
                    if !sharer.in_startup() {
                        let after = sharer.loss_events();
                        let cause = if after.tested_cuts > before.tested_cuts { "delay cut" }
                            else if after.random > before.random || after.clean > before.clean { "loss verdict" }
                            else { "packet train" };
                        ended = Some((now, sharer.estimate_bps(), cause));
                        break 'startup;
                    }
                }
                while let Some(frame) = voice_frames.pop(&mut payload) {
                    let voice = Voice { flags: frame.flags, seq: frame.seq, capture_us: frame.capture_us, payload: &payload };
                    packets.push(sharer.send_voice(now, stream::VOICE, &voice, frame.flags & voice_flags::SILENT == 0).unwrap());
                }
                if let Some(picture) = test_clock::with_now(now, || source.pop()) {
                    sharer.send_video(now, stream::SHARE, &picture.data, picture.key, picture.pts_100ns as u64 / 10, &mut packets).unwrap();
                }
                sharer.poll(now, &mut packets);
                for d in packets.drain(..) { link.send(now, Some(bps), d); }
                sharer.send_padding(now, |d| { link.send(now, Some(bps), d); true });
                source.delivered(sharer.stats.share_frames_sent);
            }
            rig.stop();
            assert!(received_voice && received_share, "mic and share must reach the viewer before startup ends on {bps} bit/s");
            assert_eq!(link.drops, 0, "loss on the {bps} bit/s serializer");
            assert_eq!(sharer.loss_events().discarded_trains, 0, "discarded a train on the {bps} bit/s serializer");
            let (at, estimate, cause) = ended.expect("the first call must finish startup within five simulated seconds");
            results.push((bps, at, estimate, cause));
        }
        assert!(results.iter().all(|&(bps, _, estimate, _)| estimate >= bps * 4 / 5),
            "SSTART-UNDERSHOOT: expected at least 80% of each link at startup exit (link bit/s, time µs, estimate bit/s, cause): {results:?}");
    }

    #[test]
    fn a_receiver_stall_leaves_the_trains_measurement_at_the_link_rate() {
        let view = View { width: 1280, height: 720, fps: 30 };
        let mut results = Vec::new();
        for (case, offset) in [("inside", 1i64), ("before", -1_000)] {
            let mut rig = SoundCall::watching(1, VoiceSource::Off, view, SizedSource::new(4_000, 4_000));
            rig.bottleneck_bps = Some(300_000);
            let mut peak = 0;
            let (capacity, estimate) = loop {
                rig.step_by(2_000);
                let link = &mut rig.viewers[0].link;
                if link.stall.is_none() {
                    if let Some((due, _)) = link.fifo.iter().find(|(_, d)| crate::wire::Header::parse(d).unwrap().0.stream == stream::SHARE) {
                        let start = due.checked_add_signed(offset).unwrap();
                        assert!(start > rig.now, "arm the stall before the first train datagram arrives");
                        link.stall = Some((start, 77_500));
                    }
                }
                let estimate = rig.sender.shared.estimate_bps.load(Ordering::Relaxed);
                peak = peak.max(estimate);
                let capacity = rig.sender.stats().peers.first().and_then(|p| p.session.capacity_bps);
                if capacity.is_some() || rig.now >= 2_000_000 { break (capacity, estimate); }
            };
            assert!(rig.viewers[0].link.stall.is_some(), "the opening train must reach the serializer");
            rig.stop();
            eprintln!("receiver stall {case}: capacity {capacity:?}, estimate {estimate} bit/s, peak {peak} bit/s");
            results.push((case, capacity, estimate));
        }
        assert!(results.iter().all(|&(_, capacity, estimate)| capacity.is_some_and(|bps| (270_000..=330_000).contains(&bps))
            && (243_000..=297_000).contains(&estimate)), "receiver stall changed train measurement (case, capacity, estimate): {results:?}");
    }

    #[test]
    fn a_rejoin_keeps_the_links_measured_estimate() {
        let view = View { width: 320, height: 180, fps: 30 };
        let mut rig = SoundCall::watching(1, VoiceSource::Off, view, SizedSource::new(16_000, 393));
        rig.bottleneck_bps = Some(1_000_000);
        let measured = loop {
            rig.step_by(2_000);
            if let Some(p) = rig.sender.stats().peers.first().filter(|p| p.session.measured) {
                break p.estimate_bps;
            }
            assert!(rig.now < 2_000_000, "the first share must measure the link");
        };

        // Give both new sessions the same fragmented key and no return reports.
        // The sender publishes the first stats for both on this single tick.
        rig.sender.add_share(VideoCaps { width: view.width, height: view.height, fps: view.fps, content: Content::Share },
            Box::new(SizedSource::new(16_000, 393)));
        let receivers = [(2, None), (3, Some(700_000))].map(|(id, seed)| {
            let cid = [id; 16];
            let (mut join, _, packets) = peer_link(id, device(id), &cid, 0);
            join.start = seed.map(|bps| RateSeed { bps, capacity_bps: None });
            rig.sender.join_peer(join, cid, false);
            rig.sender.set_peer_view(id.into(), view);
            (id, packets)
        });
        rig.ticks.at(rig.now + 250_000);
        rig.sender.poll();
        let starts = receivers.map(|(id, packets)| {
            let p = rig.sender.stats().peers.iter().find(|p| p.peer == u64::from(id)).unwrap();
            let fragments = packets.try_iter().filter(|d| {
                crate::wire::Header::parse(d).unwrap().0.stream == crate::wire::stream::SHARE
            }).count();
            (p.estimate_bps, p.session.measured, p.in_startup, fragments)
        });
        rig.stop();
        eprintln!("previous estimate {measured} bit/s; starts (bit/s, measured, startup, first key fragments) {starts:?}");
        assert_eq!(starts, [(measured, true, false, 1), (700_000, true, false, 1)],
            "rejoin and explicit seed must both pace the key from the first fragment");
    }

    #[test]
    fn a_seeded_app_limited_share_stays_within_its_seeds_capacity() {
        let view = View { width: 320, height: 180, fps: 30 };
        let mut rig = SoundCall::watching(1, VoiceSource::Off, view, SizedSource::new(16_000, 1_300));
        rig.bottleneck_bps = Some(1_000_000);
        let capacity = loop {
            rig.step_by(2_000);
            if let Some(capacity) = rig.sender.stats().peers.first().and_then(|p| p.session.capacity_bps) {
                break capacity;
            }
            assert!(rig.now < 2_000_000, "the first share must measure the serializer's capacity");
        };
        let ceiling = capacity * 9 / 10;

        // Rejoin the same viewer under a new call id, without an explicit link seed.
        let old = rig.viewers.pop().unwrap();
        drop(old.sound_clock);
        stop_clocked_call(old.call, old.ticks, &old.panics);
        // Sound frees 414,400 - 137,600 bit/s at the top rung, or 1,153 whole bytes per picture at 30 fps.
        // (1,300 + 1,153) * 8 * 30 + 137,600 = 726,320 bit/s, below the seeded ceiling.
        let top_sound_bps = share_audio::rung_wire_bps(share_audio::RUNGS - 1);
        let extra_picture_bytes = ((414_400 - top_sound_bps) / (8 * u64::from(view.fps))) as usize;
        let source = SizedSource::new(16_000, 1_300 + extra_picture_bytes);
        let frames = source.frames.clone();
        rig.sender.add_share(VideoCaps { width: view.width, height: view.height, fps: view.fps, content: Content::Share }, Box::new(source));
        rig.add_viewer(2, [8; 16], VoiceSource::Off, view);
        rig.sender.set_peer_sound(2, true);
        rig.viewers[0].call.listen_share(1, true);
        let feed = sound_feed(&mut rig.sender);
        let record = sound_tone(1).pop_front().unwrap();
        let start = rig.now;
        let step = |rig: &mut SoundCall| {
            if (rig.now - start) % 40_000 == 0 {
                feed_pcm(&feed, &record.pcm, rig.now);
            }
            rig.step_by(2_000);
            rig.sender.shared.estimate_bps.load(Ordering::Relaxed)
        };
        let mut peak = 0;
        while rig.now - start < 5_000_000 {
            peak = peak.max(step(&mut rig));
        }
        let stats = &rig.sender.stats().peers[0];
        assert!(stats.wanted_bps <= stats.estimate_bps && stats.share_sound_sent > 0 && frames.lock().unwrap().p_count > 0,
            "small P frames and sound must leave the seeded share app-limited");

        // (2,400 + 1,153) * 8 * 30 + 137,600 = 990,320 bit/s, above the ceiling.
        frames.lock().unwrap().p_bytes = 2_400 + extra_picture_bytes;
        let raised = rig.now;
        let mut rise = None;
        while rig.now - raised < 2_000_000 {
            let estimate = step(&mut rig);
            if estimate > ceiling && rig.sender.stats().peers[0].wanted_bps > ceiling {
                rise = Some((rig.now - raised, estimate));
                break;
            }
        }
        rig.stop();
        eprintln!("measured capacity {capacity} bit/s, app-limited peak {peak} bit/s, raised demand crossed {ceiling} at {rise:?} (µs, bit/s)");
        assert!(peak <= ceiling, "five-second peak {peak} bit/s exceeds 90% of measured capacity {capacity} bit/s");
        assert!(rise.is_some(), "larger P frames must permit growth above {ceiling} bit/s within two seconds");
    }

    #[test]
    fn a_fresh_link_sends_the_key_at_the_links_pace() {
        use crate::wire::{stream, stream_flags, Header};
        const KEY_BYTES: usize = 157_000;
        let view = View { width: 2444, height: 1528, fps: 30 };
        let mut missed = Vec::new();
        for bps in [1_000_000u64, 1_500_000] {
            for sounding in [false, true] {
                let mut rig = SoundCall::watching(1, VoiceSource::Off, view, SizedSource::new(KEY_BYTES, 393));
                rig.bottleneck_bps = Some(bps);
                let sound = sounding.then(|| {
                    rig.sender.set_peer_sound(2, true);
                    rig.viewers[0].call.listen_share(1, true);
                    (sound_feed(&mut rig.sender), sound_tone(1).pop_front().unwrap())
                });
                let mut first_picture = None;
                let mut key_wire_bytes = 0u64;
                let mut key_complete = false;
                let mut sent_during_key = false;
                let mut opening_estimate = None;
                while rig.now < 6_000_000 {
                    if let Some((feed, template)) = &sound {
                        if rig.now % 40_000 == 0 {
                            feed_pcm(feed, &template.pcm, rig.now);
                        }
                    }
                    rig.step_observing(2_000, |d| {
                        if key_complete { return; }
                        let (h, _) = Header::parse(d).unwrap();
                        if h.stream == stream::SHARE {
                            if key_wire_bytes == 0 { assert_ne!(h.flags & stream_flags::KEY_START, 0); }
                            key_wire_bytes += d.len() as u64;
                            key_complete = h.flags & stream_flags::FRAME_END != 0;
                        }
                    });
                    if let Some(stats) = rig.sender.stats().peers.first().filter(|p| p.session.share_keys_sent == 0 && p.share_sound_sent > 0) {
                        assert_floor_sound_datagrams(stats, "the opening key is still in this watcher's pacer");
                        sent_during_key = true;
                        if stats.session.measured { opening_estimate.get_or_insert(stats.estimate_bps); }
                    }
                    if rig.viewers[0].call.share_picture(1).unwrap().fresh {
                        first_picture = Some(rig.now);
                        break;
                    }
                }
                let stats = &rig.sender.stats().peers[0];
                let rtt = stats.rtt_us.unwrap_or(crate::session::DEFAULT_RTT_US);
                assert_eq!(sent_during_key, sounding, "only a sounding watcher gets floor packets during the opening key");
                let sound_bps = if sounding { share_audio::rung_wire_bps(0) } else { 0 };
                let bound = (key_wire_bytes * 8_000_000 * 10).div_ceil(9 * (bps - sound_bps)) + rtt + 200_000;
                if bps == 1_000_000 && sounding {
                    let estimate = opening_estimate.expect("the train must measure the link during the opening key");
                    let picture_bps = estimate.checked_sub(sound_bps).filter(|&rate| rate > 0).expect("the estimate covers floor sound");
                    let key_bound = (key_wire_bytes * 8_000_000 * 11).div_ceil(10 * picture_bps) + rtt;
                    assert!(key_complete && first_picture.is_some_and(|at| at <= key_bound),
                        "the first picture at one megabit no longer waits for the sound: {first_picture:?} µs, bound {key_bound} µs at {estimate} bit/s");
                    eprintln!("S6 first picture {first_picture:?} µs, bound {key_bound} µs, opening estimate {estimate} bit/s, RTT {rtt} µs");
                }
                let heard = rig.viewers[0].call.share_sound(1).is_some_and(|s| s.counts().frames > 0);
                // Give both copies of the arrival report time to settle the tail of the key.
                for _ in 0..20 { rig.step(); }
                let lost = rig.sender.stats().peers[0].session.hops_lost;
                eprintln!("opening key {bps} bit/s, sound {sounding}, {key_wire_bytes} wire bytes, first picture {first_picture:?} µs, bound {bound} µs, lost {lost}");
                if !key_complete || first_picture.is_none_or(|at| at > bound) || lost != 0 || heard != sounding {
                    missed.push((bps, sounding, first_picture, bound, lost, heard));
                }
                rig.stop();
            }
        }
        assert!(missed.is_empty(), "opening key missed its wire-time bound, lost a hop or missed sound (bit/s, sound, first µs, bound µs, lost, heard): {missed:?}");
    }

    #[test]
    fn a_static_or_dragged_share_on_a_slow_link_climbs_past_2_fps_within_seconds() {
        const OPENING_TICK_US: u64 = 2_000;
        let view = View { width: 2444, height: 1528, fps: 30 };
        let mut missed = Vec::new();
        for (bps, p_bytes, sounding) in [
            (1_000_000, 393, false), (1_000_000, 393, true),
            (1_000_000, 674, false), (1_000_000, 674, true),
            (1_500_000, 393, true),
        ] {
            let source = SizedSource::new(157_000, p_bytes);
            let frames = source.frames.clone();
            let mut rig = SoundCall::watching(1, VoiceSource::Off, view, source);
            rig.bottleneck_bps = Some(bps);
            let sound = sounding.then(|| {
                rig.sender.set_peer_sound(2, true);
                rig.viewers[0].call.listen_share(1, true);
                (sound_feed(&mut rig.sender), sound_tone(1).pop_front().unwrap())
            });
            let mut first_picture = None;
            let mut estimate_at_picture = None;
            let mut shown = 0;
            loop {
                let deadline = first_picture.map_or(5_000_000, |at| at + 2_000_000);
                if rig.now >= deadline { break; }
                if let Some((feed, template)) = &sound {
                    if rig.now % 40_000 == 0 {
                        feed_pcm(feed, &template.pcm, rig.now);
                    }
                }
                // Service the fragmented opening key at the network worker's 2 ms cadence.
                // Whole P-frames and 40 ms sound groups need only a 10 ms tick afterwards.
                let tick = if first_picture.is_some() { 10_000 } else { OPENING_TICK_US };
                let elapsed = (tick - rig.now % tick).min(deadline - rig.now);
                rig.step_by(elapsed);
                if rig.viewers[0].call.share_picture(1).unwrap().fresh {
                    let first = *first_picture.get_or_insert(rig.now);
                    estimate_at_picture.get_or_insert_with(|| rig.sender.stats().peers[0].estimate_bps);
                    shown += u32::from(rig.now > first + 1_000_000);
                }
            }
            let heard = rig.viewers[0].call.share_sound(1).map_or(0, |s| s.counts().frames);
            let requests = frames.lock().unwrap();
            requests.assert_one_plan_per_step(OPENING_TICK_US);
            let fast = requests.wants.iter().find(|(_, view, _)| view.fps >= 15).map(|r| r.0);
            let fps = first_picture.and_then(|first| requests.wants.iter().rev()
                .find(|(at, _, _)| *at <= first + 1_000_000)).map_or(0, |r| r.1.fps);
            eprintln!("share {bps} bit/s, {p_bytes} B, sound {sounding}: first picture {first_picture:?} µs at {estimate_at_picture:?} bit/s, first ≥15 fps {fast:?} µs, asked at picture + 1 s {fps} fps, shown in following second {shown}, heard {heard}");
            if first_picture.is_none() || fps < 15 || shown < 10 || sounding != (heard > 0) {
                missed.push((bps, p_bytes, sounding, first_picture, fps, shown, heard));
            }
            drop(requests);
            rig.stop();
        }
        assert!(missed.is_empty(), "expected first picture by 5 s, ≥15 fps one second later and ≥10 decoded in the following second (bit/s, P bytes, sound, first µs, fps, shown, audio frames): {missed:?}");
    }

    #[test]
    fn a_burst_of_large_frames_steps_the_share_down_without_loss_spiralling() {
        const BPS: u64 = 1_500_000;
        const LARGE: usize = 60_000;
        // The pixel prior for this panel fits 30 fps, so the old ladder also enters the burst.
        let view = View { width: 640, height: 360, fps: 30 };
        let source = SizedSource::new(157_000, 393);
        let frames = source.frames.clone();
        let mut rig = SoundCall::watching(1, VoiceSource::Off, view, source);
        rig.bottleneck_bps = Some(BPS);
        while !rig.sender.stats().peers.first().is_some_and(|p| p.estimate_bps >= BPS / 2)
            || !frames.lock().unwrap().wants.last().is_some_and(|r| r.1.fps == 30)
            || frames.lock().unwrap().p_count < 2 {
            assert!(rig.now < 10_000_000, "the clean path must sustain 30 fps before the burst");
            rig.step_by(2_000);
        }
        let start = rig.now;
        let before = {
            let mut frames = frames.lock().unwrap();
            frames.p_bytes = LARGE;
            frames.p_count
        };
        let losses = |rig: &SoundCall| {
            let rx = rig.viewers[0].call.stats().peers[0].share_received;
            (rig.sender.stats().peers[0].session.hops_lost, rx.late, rx.skipped)
        };
        let initial = losses(&rig);
        let mut low = u64::MAX;
        let mut down = None;
        while rig.now - start < 2_000_000 {
            rig.step_by(2_000);
            let estimate = rig.sender.stats().peers[0].estimate_bps;
            low = low.min(estimate);
            let frames = frames.lock().unwrap();
            let (_, want, _) = *frames.wants.last().unwrap();
            if u64::from(want.fps) * LARGE as u64 * 8 <= crate::guard::video_ask(estimate.min(BPS)) {
                down.get_or_insert((frames.p_count - before, want.fps));
            }
        }
        let end = rig.now;
        let burst = losses(&rig);
        let burst_frames = {
            let mut frames = frames.lock().unwrap();
            frames.p_bytes = 393;
            frames.p_count - before
        };
        while rig.now - end < 2_000_000 { rig.step_by(2_000); }
        let recovered = frames.lock().unwrap().wants.iter()
            .find(|(at, v, _)| *at > end && v.fps >= 15).map(|r| r.0 - end);
        let final_losses = losses(&rig);
        let changes: Vec<_> = frames.lock().unwrap().wants.iter().filter(|r| r.0 > start)
            .map(|(at, view, _)| (at - start, view.fps)).collect();
        eprintln!("burst: {burst_frames} large P-frames, step down (P-frames, fps) {down:?}, minimum estimate {low}, (lost hops, late fragments, skipped frames) {initial:?} -> {burst:?} -> {final_losses:?}, recovery {recovered:?} µs, fps changes {changes:?}");
        rig.stop();
        assert!(down.is_some_and(|(n, _)| n <= 3), "60,000-byte P-frames must fit the budget within three frames: {down:?}");
        assert!(low >= BPS / 2, "burst drove the estimate down to {low} bit/s");
        assert_eq!(burst, initial, "the lossless bottleneck must carry the paced burst");
        assert_eq!(final_losses, burst, "late losses must stop growing after the burst");
        assert!(recovered.is_some(), "the share must regain 15 fps within two seconds of the burst");
    }

    #[test]
    fn share_sound_reaches_only_listening_viewers_and_needs_no_voice() {
        let mut rig = SoundCall::new(3, VoiceSource::Off);
        rig.warm();
        rig.sender.set_peer_view(4, View::default());
        rig.viewers[2].call.watch_share(1, View::default());
        for id in [2, 4] { rig.sender.set_peer_sound(id, true); }
        for i in [0, 2] { rig.viewers[i].call.listen_share(1, true); }
        let feed = sound_feed(&mut rig.sender);
        rig.step(); // Publish the active rung before the first PCM burst.
        let mut packets = sound_tone(7);
        for packet in packets.drain(..5) { feed.send(packet); }
        rig.step();
        let first = rig.viewers[0].call.share_sound(1).expect("a voice-off listener receives a ring").clone();
        assert_eq!(first.counts().frames, 12, "the newest three four-slot groups carry 120 ms of the queued burst");
        assert_eq!(first.counts().last_capture_us, 157_500, "group four starts at 160 ms less the 2.5 ms lookahead");
        rig.sender.set_peer_sound(2, false);
        rig.viewers[0].call.listen_share(1, false);
        assert!(rig.viewers[0].call.share_sound(1).is_none(), "turning sound off immediately releases the UI ring");
        feed.send(packets.pop_front().unwrap());
        rig.step();
        rig.sender.set_peer_sound(2, true);
        rig.viewers[0].call.listen_share(1, true);
        rig.step(); // Re-enable the rung before the first new record.
        feed.send(packets.pop_front().unwrap());
        rig.step();
        let second = rig.viewers[0].call.share_sound(1).expect("reopening publishes a fresh ring");
        assert!(!Arc::ptr_eq(&first, second), "a new listening interval owns its own ring");
        assert_eq!((second.counts().frames, second.counts().restarts), (4, 1), "the first four slots after re-enabling restart playout once");
        // Join a hand-sealed second sharer to the same watcher. Give it a valid
        // group first, so a malformed restart would visibly disturb its live ring.
        let viewer = &mut rig.viewers[0];
        let (join, mut peer, _feedback) = peer_link_to(2, 5, device(5), &[9; 16], 0);
        viewer.call.join_peer(join, [9; 16], false);
        viewer.call.listen_share(5, true);
        let record = sound_tone(1).pop_front().unwrap();
        let mut groups = VecDeque::new();
        share_audio::ShareStreamEncoder::new().push(record.rate, record.gen, record.t_ns, &record.pcm,
            1 << 1, 0, &mut groups);
        let payload = &groups[0].payloads[1];
        for (i, bytes) in [payload.as_slice(), &[1], &payload[..payload.len() - 1]].into_iter().enumerate() {
            let frame = crate::wire::Voice { flags: crate::wire::share_sound_flags::RESTART,
                seq: i as u32 * share_audio::GROUP_SLOTS, capture_us: 1_000 + i as u64, payload: bytes };
            deliver(&viewer.call, peer.send_share_sound(rig.now, &frame, false).unwrap());
            viewer.ticks.at(rig.now);
            viewer.call.poll();
            let sound = viewer.call.share_sound(5).unwrap().clone();
            assert_eq!(sound.counts().bad, i as u64, "each malformed arrival is refused by the network worker");
            viewer.sound_clock.at(rig.now);
            assert_eq!((sound.counts().frames, sound.counts().restarts, sound.counts().last_capture_us),
                (4, 1, 1_000), "the valid group alone changed the ring, restart count and capture clock");
        }
        for _ in 0..13 { rig.step(); }
        for (i, v) in rig.viewers.iter().enumerate().skip(1) {
            assert!(v.call.share_sound(1).is_none(), "viewer {i} needs both an open view and sound permission");
            let stats = rig.sender.stats().peers.iter().find(|p| p.peer == i as u64 + 2).unwrap();
            assert_eq!(stats.session.share_sound_sent, 0, "no sound was sealed for viewer {i}");
        }
        let stats = &rig.sender.stats().peers[0];
        assert_eq!(stats.share_sound_sent, 4, "three fresh groups plus one on reopening");
        assert_eq!(stats.share_sound_dropped, 2, "the two oldest queued packets are counted as stale");
        assert_floor_sound_datagrams(stats, "neither sound interval lasts the 500 ms for a rise");
        let received = rig.viewers[0].call.stats().peers.iter().find(|p| p.peer == 5).unwrap();
        assert_eq!((received.share_sound_received, received.share_sound_bad), (4, 2),
            "one clean four-slot group and two malformed datagrams");
        let video_kbps = |call: &Call, reserve| {
            let rate = call.stats().peers.iter().filter(|p| p.peer != 4)
                .map(|p| p.estimate_bps.saturating_sub(if p.peer == 2 { reserve } else { 0 })).min().unwrap();
            Some((crate::guard::video_ask(rate) / 1000) as u32)
        };
        assert_eq!(rig.sender.stats().fixed_cell_share_kbps, video_kbps(&rig.sender, share_audio::rung_wire_bps(0)),
            "only the sounding viewer reserves its wire rate before the minimum over open panels");
        rig.sender.remove_share_sound();
        for _ in 0..65 { rig.step(); }
        assert_eq!(rig.sender.stats().fixed_cell_share_kbps, video_kbps(&rig.sender, 0),
            "after one second without sound the full link estimate is available to video");
        rig.stop();
    }

    #[test]
    fn the_net_worker_never_encodes_or_decodes() {
        use crate::wire::{share_sound_flags::RESTART, Voice};
        use share_audio::GROUP_SLOTS;
        let mut rig = SoundCall::new(1, VoiceSource::Feed);
        rig.sender.set_peer_sound(2, true);
        rig.viewers[0].call.listen_share(1, true);
        let feed = sound_feed(&mut rig.sender);
        rig.step();
        let record = sound_tone(1).pop_front().unwrap();
        let burst = sound::SOUND_FEED_GROUPS + 2;
        for i in 0..burst { feed_pcm(&feed, &record.pcm, i as u64 * 40_000); }
        rig.ticks.at(rig.now);
        assert!(rig.viewers[0].down.try_iter().all(|d| crate::wire::Header::parse(&d).unwrap().0.stream != stream::SHARE_AUDIO),
            "a network tick alone cannot encode the pending PCM");
        rig.sound_clock.at(rig.now);
        assert_eq!(rig.sender.sound_worker.dropped.load(Ordering::Relaxed), 2,
            "32 groups fit the network hand-off and two overflow it");
        rig.step();
        let heard = rig.viewers[0].call.share_sound(1).unwrap().clone();
        assert_eq!(heard.counts().frames, 12, "the network sends its newest three four-slot groups");
        feed_pcm(&feed, &record.pcm, burst as u64 * 40_000);
        rig.step();
        assert_eq!((heard.counts().frames, heard.counts().restarts), (16, 2),
            "the first successful hand-off after a full queue resets the listener");
        for _ in 0..13 { rig.step(); }
        assert_eq!(rig.sender.stats().peers[0].share_sound_dropped, (burst - 3) as u64,
            "the published count includes both the two full hand-offs and the 29 stale groups");

        let viewer = &mut rig.viewers[0];
        let (join, mut remote, _feedback) = peer_link_to(2, 5, device(5), &[9; 16], 0);
        viewer.call.join_peer(join, [9; 16], false);
        viewer.call.listen_share(5, true);
        let mut groups = VecDeque::new();
        share_audio::ShareStreamEncoder::new().push(record.rate, record.gen, 0, &record.pcm, 1 << 1, 0, &mut groups);
        let payload = &groups[0].payloads[1];
        let mut send = |call: &Call, i: usize| {
            let seq = i as u32 * GROUP_SLOTS;
            // Independent eight-group segments fit a whole ring without a speaker.
            let frame = Voice { flags: if i % 8 == 0 { RESTART } else { 0 },
                capture_us: i as u64 * 40_000, seq, payload };
            deliver(call, remote.send_share_sound(rig.now, &frame, false).unwrap());
        };
        let mut mic = rig.sender.voice_in().unwrap();
        let mut speaker = viewer.call.voice_out().unwrap();
        let accepted = sound::SOUND_PENDING_MAX + 1;
        for i in 0..accepted + 2 {
            send(&viewer.call, i);
            viewer.ticks.at(rig.now);
        }
        viewer.call.poll();
        let sound = viewer.call.share_sound(5).unwrap().clone();
        assert_eq!((sound.counts().frames, sound.counts().dropped), (0, 2),
            "the network recorded two drops while the decoder was held");
        assert_eq!(sound.counts().last_capture_us, (accepted + 1) as u64 * 40_000,
            "even the last dropped group made an arrival observation");
        let total = sound::VOICE_PENDING_MAX + 3;
        let mut samples = [0.0; voice::VOICE_FRAME];
        tone(&mut samples, &mut 0.0, 500.0, 16_000.0);
        for _ in 0..total {
            mic.push_mono(16_000.0, &samples);
            rig.ticks.at(rig.now);
            for bytes in viewer.down.try_iter() { deliver(&viewer.call, bytes); }
            viewer.ticks.at(rig.now);
        }
        assert_eq!(speaker.received_seq(1, stream::VOICE), None, "network ticks alone never decode voice");
        viewer.sound_clock.at(rig.now);
        assert_eq!(speaker.received_seq(1, stream::VOICE), Some(sound::VOICE_PENDING_MAX as u32), "the full share queue leaves a whole ring of voice jobs");
        assert_eq!(sound.counts().frames, accepted as u64 * 4, "every admitted group decoded on release");
        send(&viewer.call, accepted + 2);
        viewer.ticks.at(rig.now);
        viewer.sound_clock.at(rig.now);
        let counts = sound.counts();
        assert_eq!((counts.frames, counts.concealed, counts.dropped, counts.bad),
            ((accepted + 1) as u64 * 4, 8, 2, 0), "only the two counted groups are missing after recovery");
        // Release the voice drop streak with a silent packet and publish the worker's counts.
        rig.sender.set_muted(true);
        mic.push_mono(16_000.0, &samples);
        rig.ticks.at(rig.now);
        for bytes in viewer.down.try_iter() { deliver(&viewer.call, bytes); }
        viewer.ticks.at(rig.now);
        viewer.sound_clock.at(rig.now);
        viewer.ticks.at(rig.now + 250_000);
        viewer.call.poll();
        let p = viewer.call.stats().peers.iter().find(|p| p.peer == 1).unwrap();
        assert_eq!((p.voice_frames, p.voice_voiced, p.voice_bytes),
            ((total + 1) as u64, total as u64, (total * 122 + 42) as u64));
        assert_eq!((p.voice_queue_dropped, p.voice_concealed, p.voice_bad, p.voice_late), (2, 2, 0, 0));
        rig.stop();
    }

    #[test]
    fn share_sound_never_enters_the_voice_mix() {
        use makepad_teamtalk::{jitter::Take, MAX_FRAME};
        let mut rig = SoundCall::new(1, VoiceSource::Feed);
        rig.warm();
        let mut mic = rig.sender.voice_in().unwrap();
        let mut speaker = rig.viewers[0].call.voice_out().unwrap();
        rig.sender.set_peer_sound(2, true);
        rig.viewers[0].call.listen_share(1, true);
        let feed = sound_feed(&mut rig.sender);
        let mut phase = 0.0;
        let mut mix = Vec::new();
        let mut share = Vec::new();
        rig.step();
        for (i, record) in sound_tone(8).into_iter().enumerate() {
            let seq = i as u32 * share_audio::GROUP_SLOTS;
            for (half, samples) in record.pcm.chunks_exact(2 * share_audio::PACKET).enumerate() {
                let mut block = [0.0; 960];
                tone(&mut block, &mut phase, 440.0, 48_000.0);
                mic.push_mono(48_000.0, &block);
                feed_pcm(&feed, samples, rig.now);
                rig.step();
                let mic_tick = i * 2 + half;
                if mic_tick >= 3 {
                    block.fill(0.0);
                    speaker.mix_into_mono(48_000.0, &mut block);
                    if mic_tick >= 5 { mix.extend_from_slice(&block); }
                }
            }
            let sound = rig.viewers[0].call.share_sound(1).expect("a separate share ring accompanies the voice");
            for n in seq..seq + share_audio::GROUP_SLOTS {
                let mut frame = [0.0; MAX_FRAME];
                assert_eq!(sound.ring.take(n, &mut frame), Take::Audio(MAX_FRAME), "all four stereo slots reach the share ring");
                share.extend(frame.iter().step_by(2).copied());
            }
            sound.ring.publish_read_seq(seq + share_audio::GROUP_SLOTS);
        }
        let mic_power = tone_power(&mix, 440.0, 48_000.0);
        assert!(mic_power > 0.01, "the 440 Hz microphone remains audible in VoiceOut: {mic_power}");
        assert!(tone_power(&mix, 660.0, 48_000.0) < mic_power * 0.001, "VoiceOut rejects the shared 660 Hz tone by at least 30 dB");
        assert!(tone_power(&share, 660.0, 48_000.0) > 0.01, "the shared 660 Hz tone is audible in its own stereo ring");
        rig.stop();
    }

    #[test]
    fn a_new_sound_source_restarts_every_listener_and_old_datagrams_are_not_mixed_in() {
        let mut rig = SoundCall::new(2, VoiceSource::Off);
        rig.warm();
        for (i, v) in rig.viewers.iter_mut().enumerate() {
            rig.sender.set_peer_sound(i as u64 + 2, true);
            v.call.listen_share(1, true);
        }
        let old = sound_feed(&mut rig.sender);
        rig.step();
        let mut packets = sound_tone(3);
        old.send(packets.pop_front().unwrap());
        rig.step();
        // Hold back a restart from the old source too: it must not reset either new ring.
        let mut late = packets.pop_front().unwrap();
        late.gen += 1;
        old.send(late);
        let mut next = packets.pop_front().unwrap();
        next.gen += 1;
        old.send(next);
        rig.now += 40_000;
        rig.sound_clock.at(rig.now);
        rig.ticks.at(rig.now);
        let held: Vec<Vec<_>> = rig.viewers.iter().map(|v| v.down.try_iter()
            .filter(|d| crate::wire::Header::parse(d).unwrap().0.stream == stream::SHARE_AUDIO).collect()).collect();
        let new = sound_feed(&mut rig.sender);
        rig.step(); // The replacement feed receives its own mask.
        let replacement = sound_tone(1).pop_front().unwrap();
        new.send(replacement);
        rig.step();
        for (v, delayed) in rig.viewers.iter_mut().zip(held) {
            let sound = v.call.share_sound(1).expect("both listeners receive the replacement");
            assert_eq!(sound.counts().restarts, 2, "each listener resets on source replacement");
            let first = sound.ring.synced_read_seq();
            assert_eq!(delayed.len(), 2, "the link held both old datagrams");
            for d in delayed { deliver(&v.call, d); }
            v.ticks.at(rig.now + 1);
            v.sound_clock.at(rig.now + 1);
            assert_eq!(sound.counts().restarts, 2, "a delayed old restart cannot rewind playout");
            assert_eq!(sound.ring.synced_read_seq(), first, "late datagrams preserve the new read position");
            assert_eq!(sound.ring.accepted.load(Ordering::Relaxed), 4, "only the four replacement slots occupy the ring");
            assert_eq!(sound.counts().late, 2, "both delayed groups count as late");
            assert_eq!(sound.counts().frames, 8, "two four-slot groups arrived; late frames never count as received audio");
        }
        rig.stop();
    }

    #[test]
    fn a_fresh_link_starts_the_sound_with_its_first_picture() {
        let rung = Rung { width: 8, height: 8, ..crate::guard::LADDER[0] };
        let picture = TestCodecs.encoder(rung, 1).unwrap().push(&[128; 96], 0).unwrap().remove(0);
        let source = OnePicture { packet: Some(picture), ..Default::default() };
        let rates = source.kbps.clone();
        let mut rig = SoundCall::with_picture(1, VoiceSource::Feed, source);
        rig.sender.set_peer_sound(2, true);
        rig.viewers[0].call.listen_share(1, true);
        let feed = sound_feed(&mut rig.sender);
        let record = sound_tone(1).pop_front().unwrap();
        let mut mic = rig.sender.voice_in().unwrap();
        let mut speaker = rig.viewers[0].call.voice_out().unwrap();
        let mut block = [0.0; 960];
        tone(&mut block, &mut 0.0, 440.0, 48_000.0);

        let mut first_picture = None;
        for step in 0.. {
            mic.push_mono(48_000.0, &block);
            feed_pcm(&feed, &record.pcm[..2 * share_audio::PACKET], rig.now);
            rig.step();
            let viewer = &rig.viewers[0].call;
            if viewer.share_picture(1).unwrap().picture.is_some() { first_picture.get_or_insert(step); }
            if let Some(stats) = rig.sender.stats().peers.first() {
                assert!(!stats.share_sound_suspended, "the fresh link must never report suspended share sound");
            }
            if first_picture.is_some_and(|first| step >= first + 5) {
                assert!(viewer.share_sound(1).is_some_and(|sound| sound.counts().frames > 0),
                    "the viewer must receive share sound within five steps of the first picture (picture at {first_picture:?}, step {step})");
                if !rig.sender.stats().peers.is_empty() {
                    assert_eq!(speaker.received_seq(1, stream::VOICE), Some(step), "the live mic must keep advancing alongside the share");
                    break;
                }
            }
            assert!(rig.now < 2_000_000, "the viewer must decode the fresh link's first share picture");
            // Let the share pacer use the gap between 20 ms microphone frames.
            rig.ticks.at(rig.now + 10_000);
        }
        let floor = crate::guard::share_frame_bits(1280, 720);
        let min_kbps = rates.lock().unwrap().iter().copied().min().expect("the share must set an encoder rate");
        assert!(u64::from(min_kbps) * 1_000 >= floor,
            "the encoder must keep one picture per second while startup sound flows, got {min_kbps} kbit/s for {floor} bits");
        rig.stop();
    }

    #[test]
    fn a_late_joiner_does_not_dip_the_others() {
        use crate::wire::{stream, Header};
        const ESTIMATE: u64 = 1_000_000;
        const KEY_BYTES: usize = 200_000;

        // A still share emits exactly one key in response to each view opening.
        struct Still { requested: bool }
        impl EncodedSource for Still {
            fn key_now(&mut self) { self.requested = true; }
            fn pop(&mut self) -> Option<codec::Packet> {
                std::mem::take(&mut self.requested).then(|| codec::Packet {
                    data: vec![0x5a; KEY_BYTES], key: true, pts_100ns: 0,
                })
            }
            fn want(&mut self, _: u32, _: u32, _: u32) {}
            fn set_kbps(&mut self, _: u32) {}
            fn set_wake(&mut self, _: Arc<dyn Fn() + Send + Sync>) {}
        }
        let view = View { width: 128, height: 96, fps: 30 };
        let mut rig = SoundCall::watching(0, VoiceSource::Off, view, Still { requested: false });
        let feed = sound_feed(&mut rig.sender);
        let tone = sound_tone(1).pop_front().unwrap();
        let tick = |rig: &mut SoundCall| {
            feed_pcm(&feed, &tone.pcm, rig.now);
            rig.step_by(40_000);
        };
        // Observe each sender link directly. With no return reports the two seeds stay fixed.
        let join = |rig: &mut SoundCall, id: u8| {
            let cid = [7; 16];
            let (mut join, _, packets) = peer_link(id, device(id), &cid, 0);
            join.start = Some(RateSeed { bps: ESTIMATE, capacity_bps: Some(ESTIMATE) });
            rig.sender.join_peer(join, cid, false);
            rig.sender.set_peer_view(id.into(), view);
            rig.sender.set_peer_sound(id.into(), true);
            packets
        };
        let observe = |packets: &Receiver<Vec<u8>>, key_bytes: &mut usize| {
            let mut sound = None;
            for d in packets.try_iter() {
                match Header::parse(&d).unwrap().0.stream {
                    stream::SHARE => *key_bytes += d.len(),
                    stream::SHARE_AUDIO => assert!(sound.replace(d.len()).is_none(), "only one group was fed on this tick"),
                    _ => {}
                }
            }
            sound
        };
        let first = join(&mut rig, 2);
        let mut full_key = 0;
        loop {
            tick(&mut rig);
            if observe(&first, &mut full_key) == Some(688) { break; } // Two 320-byte packets at rung 3.
            assert!(rig.now < 6_000_000, "the first watcher must finish its key and reach rung 3");
        }
        assert!(full_key > KEY_BYTES, "the complete key includes its fragment headers and tags");
        let late = join(&mut rig, 3);
        rig.ticks.at(rig.now); // Queue the shared key and publish the late watcher's mask bit before the next group.
        let wanted = crate::guard::estimate_for(crate::guard::share_frame_bits(view.width, view.height) * u64::from(view.fps));
        let (mut first_sent, mut late_sent) = (0, 0);
        for group in 1..=15 {
            tick(&mut rig);
            let first_sound = observe(&first, &mut first_sent);
            let late_sound = observe(&late, &mut late_sent);
            assert!(0 < first_sent && first_sent < full_key && 0 < late_sent && late_sent < full_key,
                "both pacers must be partway through the same key at group {group}: {first_sent}, {late_sent} of {full_key} wire bytes");
            // Even after this tick's releases, the remaining key bits in a one-second window
            // leave only the twelfth. 73,600 <= 83,333 < 105,600 selects rung 1 immediately.
            let remaining_bits = (full_key - first_sent) as u64 * 8;
            let target = ESTIMATE.saturating_sub(wanted + remaining_bits).max(ESTIMATE / 12);
            assert_eq!(target, 83_333, "the established watcher is mid-share at group {group}");
            if group > 1 { // The first group can predate the encoder's new mask.
                assert_eq!((first_sound, late_sound), (Some(366), Some(286)),
                    "the same group must carry rung 1 to the established watcher and rung 0 to the opening watcher at group {group}");
            }
        }
        eprintln!("late join: {full_key} wire bytes per key, {first_sent} and {late_sent} released at 600 ms, video wanted {wanted} bit/s");
        rig.stop();
    }

    #[test]
    fn a_slow_link_suspends_the_sound_and_keeps_the_mic() {
        let mut rig = SoundCall::new(1, VoiceSource::Feed);
        let view = View { width: 3840, height: 2160, fps: 30 };
        rig.sender.set_peer_view(2, view);
        rig.viewers[0].call.watch_share(1, view);
        rig.sender.set_peer_sound(2, true);
        rig.viewers[0].call.listen_share(1, true);
        let feed = sound_feed(&mut rig.sender);
        let record = sound_tone(1).pop_front().unwrap();
        let mut mic = rig.sender.voice_in().unwrap();
        let mut speaker = rig.viewers[0].call.voice_out().unwrap();
        let mut block = [0.0; 960];
        tone(&mut block, &mut 0.0, 440.0, 48_000.0);
        let mut step = |rig: &mut SoundCall| {
            mic.push_mono(48_000.0, &block);
            feed_pcm(&feed, &record.pcm[..2 * share_audio::PACKET], rig.now);
            rig.step();
        };
        for _ in 0..13 { step(&mut rig); }
        let stats = &rig.sender.stats().peers[0];
        let need = crate::guard::VOICE_BPS + share_audio::rung_wire_bps(0) + crate::guard::share_frame_bits(view.width, view.height);
        let budget = if stats.in_startup { 2 * stats.estimate_bps } else { stats.estimate_bps };
        assert!(budget < need && stats.share_sound_suspended,
            "suspension starts below the floor rung plus a picture: budget {budget} bit/s, need {need} bit/s including the microphone");
        eprintln!("S6 suspension budget {budget} bit/s, mic plus floor sound plus one picture {need} bit/s");
        assert!(stats.wanted_bps >= need, "suspended sound needs a padding goal of at least {need} bit/s, got {}", stats.wanted_bps);
        assert_eq!(stats.share_sound_sent, 0, "the constrained link seals no sound datagrams");
        assert_eq!(speaker.received_seq(1, stream::VOICE), Some(12), "microphone frames keep arriving during suspension");

        let small = View { width: 1280, height: 720, fps: 30 };
        rig.sender.set_peer_view(2, small);
        rig.viewers[0].call.watch_share(1, small);
        step(&mut rig);
        let sound = rig.viewers[0].call.share_sound(1).expect("the 720p floor must admit sound on the resize tick").clone();
        assert_eq!((sound.counts().frames, sound.counts().restarts), (4, 1), "the first admitted four-slot group starts playout with a restart");

        // Exercise the same cut with the smaller Opus wire rate: less capacity
        // than the flowing microphone and share sound together.
        rig.bottleneck_bps = Some((crate::guard::VOICE_BPS + share_audio::rung_wire_bps(0)) * 9 / 10);
        let constrained_at = rig.now;
        let first_mic = speaker.received_seq(1, stream::VOICE).unwrap();
        let mut latest_mic = first_mic;
        let mut last_mic_at = constrained_at;
        let mut trace = Vec::new();
        let mut next_sample = 250_000;
        loop {
            step(&mut rig);
            let elapsed = rig.now - constrained_at;
            let stats = &rig.sender.stats().peers[0];
            if elapsed >= next_sample {
                trace.push((elapsed / 1_000, stats.estimate_bps, stats.share_sound_suspended));
                next_sample += 250_000;
            }
            let seq = speaker.received_seq(1, stream::VOICE).unwrap();
            if seq > latest_mic { latest_mic = seq; last_mic_at = rig.now; }
            // The first published stats still describe the suspended 4K view.
            if stats.share_sound_sent > 0 && stats.share_sound_suspended { break; }
            assert!(elapsed < 5_000_000, "the bottleneck must suspend 720p sound within 5 s (ms, bit/s, suspended): {trace:?}");
        }
        assert!(latest_mic > first_mic && rig.now - last_mic_at < 1_000_000,
            "microphone sequences must advance in the last second of the bottleneck");
        assert_floor_sound_datagrams(&rig.sender.stats().peers[0], "this source has yet to send its first picture");

        rig.bottleneck_bps = None;
        let released_at = rig.now;
        let restarts = sound.counts().restarts;
        let mut recovery_steps = 0;
        while rig.sender.stats().peers[0].share_sound_suspended || sound.counts().restarts == restarts {
            assert!(rig.now < released_at + 30_000_000, "removing the bottleneck must resume sound with a restart");
            step(&mut rig);
            recovery_steps += 1;
        }
        assert_eq!(sound.counts().restarts, restarts + 1, "resuming after a tested cut must restart the listener exactly once");
        eprintln!("share sound recovered in {recovery_steps} steps after the bottleneck was removed");
        rig.stop();
    }

    #[test]
    fn suspended_share_sound_probes_back_after_a_cut() {
        let view = View { width: 128, height: 96, fps: 30 };
        let need = share_audio::rung_wire_bps(0) + crate::guard::share_frame_bits(view.width, view.height);
        let mut rig = SoundCall::watching(1, VoiceSource::Off, view, SizedSource::new(80, 80));
        rig.sender.set_peer_sound(2, true);
        rig.viewers[0].call.listen_share(1, true);
        let feed = sound_feed(&mut rig.sender);
        let record = sound_tone(1).pop_front().unwrap();
        let step = |rig: &mut SoundCall| {
            feed_pcm(&feed, &record.pcm[..2 * share_audio::PACKET], rig.now);
            rig.step();
        };
        while rig.sender.stats().peers.first().is_none_or(|p| p.share_sound_sent == 0) {
            assert!(rig.now < 1_000_000, "the watcher must start with sound");
            step(&mut rig);
        }
        assert_floor_sound_datagrams(&rig.sender.stats().peers[0], "the first stats interval is shorter than the 500 ms rise");
        let sound = rig.viewers[0].call.share_sound(1).unwrap().clone();
        assert_eq!(sound.counts().restarts, 1, "first sound must reach the watcher");

        rig.bottleneck_bps = Some(need * 77 / 100);
        let constrained = rig.now;
        while !rig.sender.stats().peers[0].share_sound_suspended {
            assert!(rig.now - constrained < 5_000_000, "the bottleneck must suspend sound");
            step(&mut rig);
        }
        let stats = &rig.sender.stats().peers[0];
        // Suspension while one doubling would cover the need proves startup has ended.
        assert!(stats.estimate_bps < need && 2 * stats.estimate_bps >= need,
            "suspension must be outside startup (estimate {}, need {need})", stats.estimate_bps);

        let recover = |rig: &mut SoundCall, limit: u64| {
            rig.bottleneck_bps = None;
            let released = rig.now;
            let restarts = sound.counts().restarts;
            let mut recovered = None;
            let mut trace = Vec::new();
            loop {
                let elapsed = rig.now - released;
                let stats = &rig.sender.stats().peers[0];
                if elapsed % 200_000 == 0 {
                    trace.push((elapsed / 1_000, stats.estimate_bps, stats.share_sound_suspended));
                }
                if !stats.share_sound_suspended && sound.counts().restarts == restarts + 1 {
                    recovered.get_or_insert(elapsed);
                }
                // Observe another sender stats interval after the watcher restarts.
                if elapsed >= limit || recovered.is_some_and(|at| elapsed - at >= 250_000) { break; }
                step(rig);
            }
            assert!(recovered.is_some() && !rig.sender.stats().peers[0].share_sound_suspended,
                "sound must recover within {} ms (ms, estimate, suspended): {trace:?}", limit / 1_000);
            assert_eq!(sound.counts().restarts, restarts + 1, "recovery must restart the watcher exactly once");
            recovered.unwrap() / 1_000
        };
        let first_ms = recover(&mut rig, 3_000_000);

        rig.bottleneck_bps = Some(need * 84 / 100);
        let constrained = rig.now;
        let mut restarts = sound.counts().restarts;
        let mut times_ms = Vec::new();
        while rig.now - constrained < 40_000_000 {
            step(&mut rig);
            let count = sound.counts().restarts;
            if count != restarts {
                assert_eq!(count, restarts + 1, "each restart must be observed");
                times_ms.push((rig.now - constrained) / 1_000);
                restarts = count;
            }
        }
        let gaps_ms: Vec<_> = times_ms.windows(2).map(|w| w[1] - w[0]).collect();
        assert!((3..=6).contains(&times_ms.len()), "the bottleneck must exercise back-off: {times_ms:?}");
        assert!(gaps_ms.iter().all(|&gap| gap >= 1_000), "probe gaps must be at least a second: {gaps_ms:?}");
        for pair in gaps_ms.windows(2) {
            assert!(pair[1] * 10 >= (2 * pair[0]).min(16_000) * 9,
                "probe gaps must double up to the ceiling: {gaps_ms:?}");
        }
        assert!(rig.sender.stats().peers[0].share_sound_suspended, "sound must still be suspended on the bottleneck");
        let final_ms = recover(&mut rig, 16_000_000 + 3_000_000);
        eprintln!("share sound recovery {first_ms} ms, bottleneck restarts {times_ms:?} ms, gaps {gaps_ms:?} ms, final recovery {final_ms} ms");
        rig.stop();
    }

    #[test]
    fn replacing_or_removing_share_clears_previous_audience_and_pending_peer_views() {
        use crate::session::{Event, ReceiveOutcome};

        #[derive(Default)]
        struct Demand { wants: Vec<View>, pops: usize }
        struct Source { demand: Arc<Mutex<Demand>>, picture: Option<Vec<u8>> }
        impl EncodedSource for Source {
            fn want(&mut self, width: u32, height: u32, fps: u32) {
                self.demand.lock().unwrap().wants.push(View { width, height, fps });
            }
            fn pop(&mut self) -> Option<codec::Packet> {
                self.demand.lock().unwrap().pops += 1;
                Some(codec::Packet { data: self.picture.take()?, key: true, pts_100ns: 0 })
            }
            fn set_kbps(&mut self, _: u32) {}
            fn key_now(&mut self) {}
            fn set_wake(&mut self, _: Arc<dyn Fn() + Send + Sync>) {}
        }

        let caps = VideoCaps { width: 16, height: 16, fps: 1, content: Content::Share };
        let view = View { width: caps.width, height: caps.height, fps: caps.fps };
        let attach = |a: &mut Call, picture: &[u8]| {
            let demand = Arc::new(Mutex::new(Demand::default()));
            a.add_share(caps, Box::new(Source { demand: demand.clone(), picture: Some(picture.to_vec()) }));
            demand
        };
        let join = |a: &mut Call, id| {
            let cid = [id; 16];
            let (link, remote, packets) = peer_link(id, device(id), &cid, 0);
            a.join_peer(link, cid, true);
            (remote, packets)
        };
        let check = |(remote, packets): &mut (crate::session::Peer, Receiver<Vec<u8>>), now, expected: Option<&[u8]>| {
            let mut pictures = Vec::new();
            for packet in packets.try_iter() {
                if crate::wire::Header::parse(&packet).unwrap().0.stream != stream::SHARE { continue; }
                assert!(expected.is_some(), "a peer outside the source audience received a share datagram at {now}");
                let mut events = Vec::new();
                assert_eq!(remote.try_receive(now, &packet, &mut events), ReceiveOutcome::Opened,
                    "the viewer must open the datagram with its pairwise key");
                for event in events {
                    if let Event::Video { stream: stream::SHARE, frame } = event { pictures.push(frame.data); }
                }
            }
            assert_eq!(pictures.iter().map(Vec::as_slice).collect::<Vec<_>>(), expected.into_iter().collect::<Vec<_>>(),
                "only the subscribed viewer receives the current source's picture at {now}");
        };

        let (mut a, ticks, sound_clock, panics) = clocked_call(1, VoiceSource::Feed);
        let mut b = join(&mut a, 2);
        let mut c = join(&mut a, 3);
        attach(&mut a, b"source-x");
        a.set_peer_view(2, view);
        a.set_peer_view(4, view);
        ticks.at(0);
        ticks.at(10_000);
        check(&mut b, 10_000, Some(b"source-x"));
        check(&mut c, 10_000, None);

        let y = attach(&mut a, b"source-y");
        let mut d = join(&mut a, 4);
        ticks.at(20_000);
        ticks.at(30_000);
        let parked = |demand: &Mutex<Demand>| {
            let demand = demand.lock().unwrap();
            assert_eq!(demand.pops, 0, "the replacement source stays unread until it has its own audience");
            assert_eq!(demand.wants, [View::default()], "only zero demand reaches an unopened source");
        };
        parked(&y);
        for peer in [&mut b, &mut c, &mut d] { check(peer, 30_000, None); }

        a.set_peer_view(3, view);
        ticks.at(40_000);
        ticks.at(50_000);
        check(&mut c, 50_000, Some(b"source-y"));
        for peer in [&mut b, &mut d] { check(peer, 50_000, None); }

        a.set_peer_view(5, view);
        a.remove_share();
        assert!(a.peer_views.is_empty(), "removal clears queued views before a late peer joins");
        ticks.at(60_000);
        let mut e = join(&mut a, 5);
        let z = attach(&mut a, b"source-z");
        ticks.at(70_000);
        ticks.at(80_000);
        parked(&z);
        for peer in [&mut b, &mut c, &mut d, &mut e] { check(peer, 80_000, None); }
        stop_clocked_call(a, (ticks, sound_clock), &panics);
    }

    #[derive(Default)]
    struct OnePicture {
        packet: Option<codec::Packet>,
        kbps: Arc<Mutex<Vec<u32>>>,
    }
    impl EncodedSource for OnePicture {
        fn pop(&mut self) -> Option<codec::Packet> { self.packet.take() }
        fn want(&mut self, _: u32, _: u32, _: u32) {}
        fn set_kbps(&mut self, kbps: u32) { self.kbps.lock().unwrap().push(kbps); }
        fn key_now(&mut self) {}
        fn set_wake(&mut self, _: Arc<dyn Fn() + Send + Sync>) {}
    }

    /// B and C keep speaking throughout. Only A knows which links have voice permission.
    fn exercise_voice_links(c_voice: &[bool], guest_mode: Option<GuestMediaMode>) {
        use crate::session::{Event, ReceiveOutcome};
        use crate::wire::Voice;

        let (mut a, ticks, mut sound_clock, panics) = clocked_call(1, VoiceSource::Feed);
        let mut mic = a.voice_in().unwrap();
        let mut speaker = a.voice_out().unwrap();
        let mut remotes = Vec::new();
        for (id, cid, hz, voice) in [(2, [1; 16], 500.0, true), (3, [2; 16], 1200.0, c_voice[0])] {
            let (join, remote, packets) = peer_link(id, device(id), &cid, 0);
            if let Some(mode) = guest_mode { a.set_peer_media_mode(join.peer, mode); }
            a.join_peer(join, cid, voice);
            // Both tones have a whole number of periods in this 20 ms frame.
            let mut samples = [0.0; voice::VOICE_FRAME];
            tone(&mut samples, &mut 0.0, hz, 16_000.0);
            remotes.push((remote, packets, samples, voice::VoiceEncoder::new(), Vec::new()));
        }
        let caps = VideoCaps { width: 16, height: 16, fps: 1, content: Content::Share };
        let picture = codec::Packet { data: b"shared picture".to_vec(), key: true, pts_100ns: 0 };
        a.add_share(caps, Box::new(OnePicture { packet: Some(picture), ..Default::default() }));
        a.set_peer_view(3, View { width: 16, height: 16, fps: 1 });
        let mut mic_frame = [0.0; 960];
        let mut down_decoders = [(); 2].map(|_| makepad_opus::Decoder::new(makepad_opus::Channels::Mono));
        tone(&mut mic_frame, &mut 0.0, 800.0, 48_000.0);
        for (phase, &enabled) in c_voice.iter().enumerate() {
            if phase > 0 { a.set_peer_voice(3, enabled); }
            let mut heard = [0; 2];
            let mut down_pcm = [Vec::new(), Vec::new()];
            let mut pictures = [0; 2];
            let mut mix = Vec::new();
            for frame in 0..12 {
                let seq = (phase * 12 + frame) as u32;
                let now = u64::from(seq) * 20_000;
                for (remote, _, samples, encoder, payload) in &mut remotes {
                    let flags = encoder.encode(samples, 0, payload);
                    let voice = Voice { seq, flags, capture_us: now, payload };
                    deliver(&a, remote.send_voice(now, stream::VOICE, &voice, true).unwrap());
                }
                mic.push_mono(48_000.0, &mic_frame);
                ticks.at(now);
                sound_clock.at(now);
                // The share pacer sends between consecutive microphone frames.
                ticks.at(now + 10_000);
                for (i, (remote, packets, ..)) in remotes.iter_mut().enumerate() {
                    for packet in packets.try_iter() {
                        let (header, _) = crate::wire::Header::parse(&packet).expect("a media datagram on the downlink");
                        if header.stream == stream::VOICE { heard[i] += 1; }
                        let mut events = Vec::new();
                        assert_eq!(remote.try_receive(now, &packet, &mut events), ReceiveOutcome::Opened,
                            "peer {} could not open its pairwise downlink at frame {seq}", i + 2);
                        for event in events {
                            match event {
                                Event::Voice { stream: stream::VOICE, payload, .. } => {
                                    assert!(!payload.is_empty(), "peer {} must receive A's microphone tone", i + 2);
                                    if guest_mode == Some(GuestMediaMode::DirectMesh) {
                                        let mut decoded = [0.; 960];
                                        assert_eq!(down_decoders[i].decode(&payload, &mut decoded), Ok(960));
                                        if frame >= 7 { down_pcm[i].extend_from_slice(&decoded); }
                                    }
                                }
                                Event::Video { stream: stream::SHARE, frame } => {
                                    assert_eq!(frame.data, b"shared picture", "the viewer must open the original share");
                                    pictures[i] += 1;
                                }
                                _ => panic!("unexpected stream on peer {}'s downlink", i + 2),
                            }
                        }
                    }
                }
                assert_eq!(speaker.received_seq(2, stream::VOICE), Some(seq), "B's voice must advance on every tick");
                assert_eq!(speaker.received_seq(3, stream::VOICE), enabled.then_some(seq),
                    "C's ring must follow its current voice permission at frame {seq}");
                if frame >= 3 {
                    let mut block = [0.0; 960];
                    speaker.mix_into_mono(48_000.0, &mut block);
                    if frame >= 7 { mix.extend_from_slice(&block); }
                }
            }
            a.poll();
            let tile = a.tiles().iter().find(|tile| tile.who == Some(3)).expect("C must stay joined across voice toggles");
            if enabled {
                assert!(tile.talking && tile.level > 0.0,
                    "C's tile must show talking while its voice is on, phase {phase} (talking {}, level {})", tile.talking, tile.level);
            } else {
                assert!(!tile.talking && tile.level == 0.0,
                    "C's tile must not show talking after its voice is turned off, phase {phase} (talking {}, level {})", tile.talking, tile.level);
            }
            assert_eq!(heard, [12, if enabled { 12 } else { 0 }], "wrong number of microphone packets in phase {phase}");
            assert_eq!(pictures, [0, usize::from(phase == 0)], "C must receive the offered picture even with voice disabled");
            if guest_mode == Some(GuestMediaMode::DirectMesh) {
                for pcm in &down_pcm {
                    let host = tone_power(pcm, 800., 48_000.);
                    assert!(host > 0.01, "the guest hears the host's microphone");
                    for hz in [500., 1200.] {
                        assert!(tone_power(pcm, hz, 48_000.) < host * 0.001, "guest tone {hz} on a host downlink");
                    }
                }
            }
            let b = tone_power(&mix, 500.0, 48_000.0);
            let c = tone_power(&mix, 1200.0, 48_000.0);
            assert!(b > 0.01, "B's tone must remain audible in phase {phase}, power {b}");
            if enabled {
                assert!(c > 0.01, "C's enabled tone must reach the mix in phase {phase}, power {c}");
            } else {
                assert!(c < b * 0.001, "C's disabled tone reached the mix in phase {phase}, powers {b}, {c}");
            }
        }
        stop_clocked_call(a, (ticks, sound_clock), &panics);
    }

    #[test]
    fn per_peer_call_id_mixes_two_peers_with_distinct_keys() {
        exercise_voice_links(&[true], None);
    }

    #[test]
    fn voice_bridge_direct_mesh_does_not_funnel_guest_a_to_guest_b() {
        exercise_voice_links(&[true], Some(GuestMediaMode::DirectMesh));
    }

    mod bridge {
        use super::*;
        use crate::{session::Event, wire::{stream, Voice}};

        #[test]
        fn voice_bridge_one_to_one_skips_transcoding() {
            let (mut call, ticks, sound, panics) = clocked_call(1, VoiceSource::Feed);
            let (join, mut remote, down) = peer_link(2, device(2), &[7; 16], 0);
            call.join(join);
            call.set_peer_bridged(2, true);
            let mut mic = call.voice_in().unwrap();
            let (mut reference, reference_frames) = voice::voice_in(Instant::now(), Arc::default(), Arc::default());
            let mut pcm = [0.; 320];
            tone(&mut pcm, &mut 0., 500., 16_000.);
            let mut heard = 0;
            for frame in 1..=4 {
                let at = frame * 20_000;
                mic.push_mono(16_000., &pcm);
                reference.push_mono(16_000., &pcm);
                ticks.at(at);
                let mut events = Vec::new();
                for d in down.try_iter() { remote.receive(at, &d, &mut events); }
                for e in events {
                    if let Event::Voice { seq, flags, payload, .. } = e {
                        let mut expected = Vec::new();
                        let f = reference_frames.pop(&mut expected).unwrap();
                        assert_eq!((seq, flags, payload), (f.seq, f.flags, expected), "unchanged microphone packet");
                        heard += 1;
                    }
                }
            }
            assert_eq!(heard, 4);
            ticks.at(200_000);
            assert!(down.try_iter().all(|d| crate::wire::Header::parse(&d).unwrap().0.stream != stream::VOICE),
                "one-to-one has no bridge cadence");
            stop_clocked_call(call, (ticks, sound), &panics);
        }

        #[test]
        fn share_relay_forwards_exact_annex_b_bytes_and_pli_without_local_watch() {
            let (mut call, ticks, sound, panics) = clocked_call(1, VoiceSource::Off);
            let (a, mut source, upstream) = peer_link(2, device(2), &[5; 16], 0);
            let (b, mut viewer, downstream) = peer_link(3, device(3), &[6; 16], 0);
            call.join_peer(a, [5; 16], false);
            call.join_peer(b, [6; 16], false);
            viewer.receive_sound(true);
            call.set_share_relay(2, vec![(3, true)]);
            ticks.at(1_000);
            let mut events = Vec::new();
            for d in upstream.try_iter() { source.receive(1_000, &d, &mut events); }
            let initial = source.stats.share_requests_received;
            let mut packets = Vec::new();
            viewer.request_key(stream::SHARE);
            viewer.poll(2_000, &mut packets);
            for d in packets.drain(..) { deliver(&call, d); }
            ticks.at(2_000);
            for d in upstream.try_iter() { source.receive(2_000, &d, &mut events); }
            assert_eq!(source.stats.share_requests_received, initial + 1, "viewer PLI reached source before the opening retry");
            let au = [0,0,0,1,0x67,0x64,0,0x1f,0,0,1,0x68,0x80,0,0,0,1,0x65,0x88];
            source.send_video(3_000, stream::SHARE, &au, true, 123, &mut packets).unwrap();
            source.poll(4_000, &mut packets);
            let mut group = Vec::new();
            share_audio::write_payload(&[&[0xf8, 0xff, 0xfe][..]; 2], &mut group);
            packets.push(source.send_share_sound(3_000, &Voice { seq: 17, flags: 1, capture_us: 456, payload: &group }, false).unwrap());
            for d in packets { deliver(&call, d); }
            ticks.at(5_000);
            ticks.at(15_000);
            for d in downstream.try_iter() { viewer.receive(15_000, &d, &mut events); }
            assert!(events.iter().any(|e| matches!(e, Event::Video { stream: stream::SHARE, frame } if frame.key && frame.capture_us == 123 && frame.data == au)));
            assert!(events.iter().any(|e| matches!(e, Event::ShareSound { seq: 17, flags: 1, capture_us: 456, payload } if *payload == group)));
            call.poll();
            assert_eq!(call.spawned, 1, "only the network worker is running on the relay");
            stop_clocked_call(call, (ticks, sound), &panics);
        }
    }

    #[test]
    fn share_only_peer_receives_no_voice_and_cannot_inject_voice() {
        exercise_voice_links(&[false, true, false], None);
    }

    #[test]
    fn a_replaced_session_hands_nothing_to_its_replacement() {
        let rung = Rung { width: 8, height: 8, ..crate::guard::LADDER[0] };
        let au = TestCodecs.encoder(rung, 1).unwrap().push(&[128; 96], 0).unwrap().remove(0).data;
        let key = |call: &Call, peer: &mut crate::session::Peer, at| {
            let mut packets = Vec::new();
            peer.send_video(at, stream::CAMERA_HIGH, &au, true, at, &mut packets).unwrap();
            assert_eq!(packets.len(), 1, "the camera key fits one datagram");
            deliver(call, packets.pop().unwrap());
        };
        let mut stale = Vec::new();
        let mut recovered = Vec::new();
        for explicit_leave in [false, true] {
            let (mut call, ticks, _, panics) = clocked_call(1, VoiceSource::Off);
            let (first, mut old, _first_out) = peer_link(2, device(2), &[5; 16], 0);
            let (second, mut replacement, _second_out) = peer_link(2, device(2), &[6; 16], 1);
            key(&call, &mut old, 1_000);
            ticks.at(2_000);
            let workers = call.spawned;
            call.join_peer(first, [5; 16], false);
            if explicit_leave { call.leave(2); }
            call.join_peer(second, [6; 16], false);
            ticks.at(3_000);
            let live = |events: Vec<CallEvent>| events.iter().filter(|e| matches!(e, CallEvent::Live(2))).count();
            let old_live = live(call.poll());
            let tile = |call: &Call| call.tiles().iter().position(|t| t.who == Some(2)).unwrap();
            stale.push((call.spawned - workers, old_live, call.tiles()[tile(&call)].remote.is_some()));

            let before = call.spawned;
            key(&call, &mut replacement, 4_000);
            ticks.at(5_000);
            let new_live = live(call.poll());
            // Close the network side so its worker drains the FIFO. Keep the tile to observe its final picture.
            call.send(NetCommand::Leave(2));
            ticks.at(6_000);
            while call.done < call.spawned - workers {
                call.poll();
                assert_eq!(panics.load(Ordering::Relaxed), 0, "camera worker panicked");
                if call.done < call.spawned - workers { std::thread::park(); }
            }
            call.poll();
            let picture = &call.tiles()[tile(&call)];
            recovered.push((call.spawned - before, new_live, picture.picture.as_ref().map(|_| picture.capture_us)));
            stop_clocked_call(call, ticks, &panics);
        }
        assert_eq!(stale, [(0, 0, false); 2],
            "a dropped session's event reached its replacement (join/join, join/leave/join)");
        assert_eq!(recovered, [(1, 1, Some(4_000)); 2], "the replacement lost its own picture");
    }

    #[test]
    fn sender_tag_collision_routes_to_matching_peer_and_preserves_early_frames() {
        use crate::session::{sender_tag, Peer};
        use crate::wire::{voice_flags, Voice};

        let cid = [5; 16];
        let mut tags = std::collections::BTreeMap::new();
        let (pub_b, pub_c) = (0..=u32::from(u16::MAX) + 1).find_map(|counter| {
            let mut public = device(2);
            public[2..6].copy_from_slice(&counter.to_le_bytes());
            tags.insert(sender_tag(&cid, &public), public.clone()).map(|previous| (previous, public))
        }).expect("more public keys than 16-bit tags must produce a collision");

        let rung = Rung { width: 8, height: 8, ..crate::guard::LADDER[0] };
        let au = TestCodecs.encoder(rung, 1).unwrap().push(&[128; 96], 0).unwrap().remove(0).data;
        let share = |a: &Call, remote: &mut Peer, at| {
            let mut packets = Vec::new();
            remote.send_video(at, stream::SHARE, &au, true, at, &mut packets).unwrap();
            assert_eq!(packets.len(), 1, "each synthetic key frame must fit one datagram");
            deliver(a, packets.pop().unwrap());
        };
        let voice = |remote: &mut Peer, seq, at| {
            let frame = Voice { flags: voice_flags::SILENT, seq, capture_us: at, payload: &[] };
            remote.send_voice(at, stream::VOICE, &frame, false).unwrap()
        };

        for c_key_id in [0, 1] {
            let (mut a, ticks, mut sound_clock, panics) = clocked_call(1, VoiceSource::Feed);
            let mut speaker = a.voice_out().unwrap();
            let (join_b, mut b, _to_b) = peer_link(2, pub_b.clone(), &cid, 0);
            let (join_c, mut c, _to_c) = peer_link(3, pub_c.clone(), &cid, c_key_id);
            a.begin_watch(2);
            a.begin_watch(3);
            // Both first shares arrive before either join. B must leave C's sequence zero in early.
            share(&a, &mut b, 1_000);
            share(&a, &mut c, 2_000);
            ticks.at(10_000);
            a.join_peer(join_b, cid, true);
            ticks.at(20_000);

            // Both shares now have wire sequence one. C's second picture still precedes its join.
            share(&a, &mut b, 30_000);
            share(&a, &mut c, 31_000);
            let duplicate = voice(&mut b, 10, 32_000);
            deliver(&a, duplicate.clone());
            ticks.at(40_000);
            sound_clock.at(40_000);
            assert_eq!(speaker.received_seq(2, stream::VOICE), Some(10), "B's voice must open before C joins");
            a.join_peer(join_c, cid, true);
            ticks.at(50_000);

            // B has already opened both of the VOICE wire sequences that C is about to send.
            deliver(&a, voice(&mut b, 11, 60_000));
            deliver(&a, voice(&mut c, 20, 61_000));
            deliver(&a, voice(&mut c, 21, 62_000));
            deliver(&a, duplicate);
            // Advance past the early queue's lifetime so any unclaimed copy shows up in strays.
            ticks.at(1_250_000);
            sound_clock.at(1_250_000);
            for event in a.poll() {
                assert!(!matches!(event, CallEvent::Problem { .. }), "receiving the colliding peers reported {event:?}");
            }
            assert_eq!(speaker.received_seq(2, stream::VOICE), Some(11), "B's voice advanced on its own ring");
            assert_eq!(speaker.received_seq(3, stream::VOICE), Some(21), "C's voice advanced on its own ring");
            assert_eq!(a.stats().strays, 0, "all early shares must be claimed for C key id {c_key_id}");
            assert_eq!(a.stats().peers.len(), 2, "both colliding links must be reported");
            for p in &a.stats().peers {
                assert_eq!(p.share_received.frames, 2, "peer {} lost an early share for C key id {c_key_id}", p.peer);
                assert_eq!(p.session.received, 4, "peer {} must open two shares and two voice frames", p.peer);
                assert_eq!((p.session.bad_tag, p.session.refused), (0, 0), "trying peer {} must not charge another peer's packet", p.peer);
                assert_eq!(p.session.replayed, u64::from(p.peer == 2), "only B owns the replay, peer {}", p.peer);
            }
            let viewer = a.share_picture(3).expect("C's watch remains open");
            assert!(viewer.remote.is_some(), "claiming C's early frames must start its share decoder");
            while a.share_picture(3).unwrap().picture.is_none() {
                assert_eq!(panics.load(Ordering::Relaxed), 0, "C's decoder panicked before publishing an early picture");
                std::thread::park();
                for event in a.poll() {
                    assert!(!matches!(event, CallEvent::Problem { .. }), "decoding C's early shares reported {event:?}");
                }
            }
            assert!(matches!(a.share_picture(3).unwrap().capture_us, 2_000 | 31_000), "the displayed share must come from C's early frames");

            if c_key_id == 1 {
                // B lacks C's key id. Charge a damaged C packet to C and an unknown audio key once to B.
                let mut damaged = voice(&mut c, 22, 1_250_001);
                *damaged.last_mut().unwrap() ^= 1;
                deliver(&a, damaged);
                c.install_send_secret(2, &[42; 32]).unwrap();
                deliver(&a, voice(&mut c, 23, 1_250_002));
                ticks.at(1_500_000);
                a.poll();
                for p in &a.stats().peers {
                    assert_eq!(p.session.bad_tag, u64::from(p.peer == 3), "a matching key id takes precedence over a refusal");
                    assert_eq!(p.session.refused, u64::from(p.peer == 2), "an unknown audio key counts only on the first matching link");
                }
            }
            stop_clocked_call(a, (ticks, sound_clock), &panics);
        }
    }

    #[test]
    fn installed_audio_ports_follow_successive_calls() {
        let (mut mic, mut speaker, mut control) = audio::audio_ports();
        for (hz, other) in [(440.0, 1000.0), (1000.0, 440.0)] {
            let (mut a, mut b, panicked) = audio_pair();
            control.attach(a.voice_in(), a.voice_out().unwrap(), a.echo_cancel_mode());
            let mut b_in = b.voice_in().unwrap();
            let mut b_out = b.voice_out().unwrap();
            let mut phase = 0.0;
            let mut shown = Vec::new();
            for seq in 0..12 {
                let mut block = [0.0; 960];
                tone(&mut block, &mut phase, hz, 48_000.0);
                mic.push_mono(48_000.0, &block);
                b_in.push_mono(48_000.0, &block);
                while b_out.received_seq(1, stream::VOICE) != Some(seq) || speaker.received_seq(2, stream::VOICE) != Some(seq) {
                    assert_eq!(panicked.load(Ordering::Relaxed), 0, "worker panicked before frame {seq} of the {hz} Hz call");
                    std::thread::yield_now();
                }
                if seq >= 3 {
                    block.fill(1.0);
                    speaker.fill_planar(48_000.0, 960, 1, &mut block);
                    if seq >= 7 { shown.extend_from_slice(&block); }
                }
            }
            let heard = tone_power(&shown, hz, 48_000.0);
            let absent = tone_power(&shown, other, 48_000.0);
            assert!(heard > 0.01 && absent < heard / 1000.0, "attached call at {hz} Hz: power {heard}, other call at {other} Hz: {absent}");
            control.detach();
            let mut block = [1.0; 960];
            speaker.fill_interleaved(48_000.0, 1, &mut block);
            assert!(block.iter().all(|&x| x == 0.0), "detaching the {hz} Hz call must silence the entire speaker block");
            control.tick();
            eprintln!("installed ports: {hz} Hz power {heard:.7}, other tone {absent:.7}, detached output silent");
            stop_both(a, b, &panicked);
        }
    }

    #[test]
    fn switching_devices_preserves_voice_frames_and_the_remote_tone() {
        use makepad_teamtalk::jitter::Take;

        let (mut a, mut b, panicked) = audio_pair();
        let (mut mic, mut speaker, mut ports) = audio::audio_ports();
        ports.attach(a.voice_in(), a.voice_out().unwrap(), a.echo_cancel_mode());
        let mut b_in = b.voice_in().unwrap();
        let mut b_out = b.voice_out().unwrap();
        let (mut a_phase, mut b_phase) = (0.0, 0.0);
        // Prime A's jitter buffer. B keeps the same microphone throughout the switch.
        let mut prefill = [0.0; 3 * 960];
        tone(&mut prefill, &mut b_phase, 660.0, 48_000.0);
        b_in.push_mono(48_000.0, &prefill);

        let mut channels = [Vec::new(), Vec::new()];
        for block in 0..40 {
            let mut remote = [0.0; 480];
            tone(&mut remote, &mut b_phase, 660.0, 48_000.0);
            b_in.push_mono(48_000.0, &remote);
            let newest = 2 + (block + 1) / 2;
            while speaker.received_seq(2, stream::VOICE) != Some(newest) {
                assert_eq!(panicked.load(Ordering::Relaxed), 0, "worker panicked before B's voice frame {newest} reached A");
                std::thread::yield_now();
            }
            // Switch 190 ms in, halfway through a 20 ms microphone frame.
            if block < 19 {
                let mut stereo = [0.0; 960];
                tone(&mut stereo[..480], &mut a_phase, 440.0, 48_000.0);
                stereo.copy_within(..480, 480);
                mic.push_planar(48_000.0, 480, 2, &stereo);
                speaker.fill_planar(48_000.0, 480, 2, &mut stereo);
            } else {
                let mut mono = [0.0; 441];
                tone(&mut mono, &mut a_phase, 440.0, 44_100.0);
                mic.push_mono(44_100.0, &mono);
                let mut stereo = [0.0; 882];
                speaker.fill_interleaved(44_100.0, 2, &mut stereo);
                if block < 39 { // Exactly the first 200 ms of the new speaker.
                    for pair in stereo.chunks_exact(2) {
                        channels[0].push(pair[0]);
                        channels[1].push(pair[1]);
                    }
                }
            }
        }

        // An explicitly muted frame ends the measurement, even if the device switch lost a frame.
        a.set_muted(true);
        mic.push_mono(44_100.0, &[0.0; 882]);
        let mut pcm = [0.0; makepad_teamtalk::MAX_FRAME];
        let mut seq = 0;
        let mut missing = Vec::new();
        'marker: loop {
            if let Some(ring) = b_out.received_ring(1, stream::VOICE).filter(|r| r.is_synced()) {
                let newest = ring.newest_seq();
                while seq <= newest {
                    match ring.take(seq, &mut pcm) {
                        Take::Silence(_) => break 'marker,
                        Take::Missing if seq == newest => break, // The first slot can still be publishing.
                        Take::Missing => missing.push(seq),
                        Take::Audio(_) => {}
                    }
                    seq += 1;
                }
            }
            assert_eq!(panicked.load(Ordering::Relaxed), 0, "worker panicked before the microphone marker");
            std::thread::yield_now();
        }
        missing.extend(seq..20);
        let power = channels.map(|samples| tone_power(&samples, 660.0, 44_100.0));
        eprintln!("device switch at 190 ms: B received {}/20 frames (0..19), missing {missing:?}; A's first 200 ms at 44.1 kHz, 660 Hz power L/R {power:.7?}", 20 - missing.len());
        assert!(missing.len() <= 1, "B may miss at most one of A's twenty frames across the switch; missing {missing:?}");
        assert!(power.iter().all(|&p| p > 0.01), "both new speaker channels must play B's 660 Hz tone in their first 200 ms: {power:?}");
        stop_both(a, b, &panicked);
    }

    fn frame_of(t: &Tile) -> u64 {
        u64::from_be_bytes(t.picture.as_ref().unwrap().nv12[..8].try_into().unwrap())
    }

    /// Sleeps 10 ms, then polls both calls and plays b's voice into a block. Adds the frame number
    /// b showed of a, if a fresh one came, and b's block if it was loud. Returns the events of a,
    /// then of b.
    fn tick(a: &mut Call, b: &mut Call, out: &mut voice::VoiceOut, frames: &mut Vec<u64>, loud: &mut usize) -> [Vec<CallEvent>; 2] {
        std::thread::sleep(Duration::from_millis(10));
        let events = [a.poll(), b.poll()];
        if let Some(t) = b.tiles().iter().find(|t| t.who == Some(1) && t.fresh) {
            frames.push(frame_of(t));
        }
        let mut block = [0f32; 480];
        out.mix_into_mono(48_000.0, &mut block);
        *loud += usize::from((block.iter().map(|s| s * s).sum::<f32>() / 480.0).sqrt() > 0.1);
        events
    }

    /// Polls both calls for `limit`, or until `done`. Returns the frame numbers b showed of a,
    /// and b's loud blocks.
    fn run(a: &mut Call, b: &mut Call, out: &mut voice::VoiceOut, limit: Duration, done: impl Fn(usize, usize) -> bool) -> (Vec<u64>, usize) {
        let (mut frames, mut loud) = (Vec::new(), 0);
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline && !done(frames.len(), loud) {
            tick(a, b, out, &mut frames, &mut loud);
        }
        (frames, loud)
    }

    /// A `run_until` that has not reached `done` after this long has hung, not slowed.
    const RUN_UNTIL_HANG: Duration = Duration::from_secs(60);

    /// `run` with no deadline, for a property that holds however slow the box is: polls until
    /// `done`, and fails at once on a problem either call reports, or a worker of either call that
    /// exits or panics, since then `done` may never come. The one wall bound only reports a hang:
    /// after `RUN_UNTIL_HANG` it fails naming `what` it waited for, with both calls' stats at b's
    /// last picture of a and now, and when b's last loud block came, so the hang explains itself.
    fn run_until(what: &str, a: &mut Call, b: &mut Call, out: &mut voice::VoiceOut, panicked: &AtomicUsize, mut done: impl FnMut(&Call, &Call, usize, usize) -> bool) -> (Vec<u64>, usize) {
        let start = Instant::now();
        let (mut frames, mut loud) = (Vec::new(), 0);
        let mut last_picture = (Duration::ZERO, a.stats().clone(), b.stats().clone());
        let mut last_loud = Duration::ZERO;
        while !done(a, b, frames.len(), loud) {
            let before = (frames.len(), loud);
            for (who, events) in ["a", "b"].into_iter().zip(tick(a, b, out, &mut frames, &mut loud)) {
                for e in events {
                    assert!(!matches!(e, CallEvent::Problem { .. }), "{who} reported {e:?}, with {} of a's pictures shown at b", frames.len());
                }
            }
            assert!(a.done == 0 && b.done == 0, "no worker may exit before stop: {} of a's and {} of b's did", a.done, b.done);
            let panicked = panicked.load(Ordering::Relaxed);
            assert_eq!(panicked, 0, "{panicked} worker(s) panicked, with {} of a's pictures shown at b", frames.len());
            let elapsed = start.elapsed();
            if frames.len() != before.0 {
                last_picture = (elapsed, a.stats().clone(), b.stats().clone());
            }
            if loud != before.1 {
                last_loud = elapsed;
            }
            assert!(elapsed < RUN_UNTIL_HANG,
                "run_until hung waiting for {what} after {elapsed:?}: {} of a's pictures shown at b, the last at {:?} with a {:?} and b {:?}; \
                 {loud} loud blocks at b, the last at {last_loud:?}; now a {:?} and b {:?}",
                frames.len(), last_picture.0, last_picture.1, last_picture.2, a.stats(), b.stats());
        }
        (frames, loud)
    }

    /// Stops both calls and waits, with no deadline, until every worker of both has exited. A
    /// panicked worker never reports, so it fails at once instead.
    fn stop_both(mut a: Call, mut b: Call, panicked: &AtomicUsize) {
        a.stop();
        b.stop();
        while !(a.stopped() && b.stopped()) {
            std::thread::sleep(Duration::from_millis(10));
            a.poll();
            b.poll();
            let panicked = panicked.load(Ordering::Relaxed);
            assert_eq!(panicked, 0, "{panicked} worker(s) panicked; {} of {} and {} of {} exited", a.done, a.spawned, b.done, b.spawned);
        }
    }

    #[test]
    fn voice_and_a_held_share_can_join_and_leave_one_running_link_in_either_order() {
        #[derive(Default)]
        struct Activity {
            wants: Vec<View>,
            pops: usize,
            keys: usize,
            repaint: bool,
            wake: Option<Arc<dyn Fn() + Send + Sync>>,
        }
        struct Held {
            activity: Arc<Mutex<Activity>>,
            encoder: Box<dyn Encoder>,
            pixels: Vec<u8>,
            count: i64,
        }
        impl EncodedSource for Held {
            fn set_wake(&mut self, wake: Arc<dyn Fn() + Send + Sync>) { self.activity.lock().unwrap().wake = Some(wake); }
            fn want(&mut self, width: u32, height: u32, fps: u32) { self.activity.lock().unwrap().wants.push(View { width, height, fps }); }
            fn set_kbps(&mut self, kbps: u32) { self.encoder.set_kbps(kbps); }
            fn key_now(&mut self) {
                self.encoder.request_key();
                let mut state = self.activity.lock().unwrap();
                state.keys += 1;
                state.repaint = true;
            }
            fn pop(&mut self) -> Option<codec::Packet> {
                let mut state = self.activity.lock().unwrap();
                state.pops += 1;
                if !std::mem::take(&mut state.repaint) { return None; }
                drop(state);
                self.count += 1;
                self.encoder.push(&self.pixels, self.count * 10).unwrap().pop()
            }
        }

        for share_first in [true, false] {
            let panics = Arc::new(AtomicUsize::new(0));
            let activity = Arc::new(Mutex::new(Activity::default()));
            let rung = crate::guard::LADDER[3];
            let source = Held { activity: activity.clone(), encoder: TestCodecs.encoder(rung, 198).unwrap(),
                pixels: vec![128; (rung.width * rung.height * 3 / 2) as usize], count: 0 };
            let caps = VideoCaps { width: rung.width, height: rung.height, fps: rung.fps, content: Content::Share };
            let mut offer = Some(VideoConfig { caps, source: VideoSource::Encoded(Box::new(source)) });
            let mut cfg = config(1, false, 440., Arc::new(TestCodecs), &panics);
            let mut other = config(2, false, 660., Arc::new(TestCodecs), &panics);
            let waiter = std::thread::current();
            cfg.signal = Arc::new(move || waiter.unpark());
            other.signal = cfg.signal.clone();
            if share_first {
                cfg.video = offer.take();
                cfg.voice = VoiceSource::Off;
                other.voice = VoiceSource::Off;
            }
            let mut a = Call::start(cfg);
            let mut b = Call::start(other);
            let (ab, from_a) = sync_channel(256);
            let (ba, from_b) = sync_channel(256);
            let mut paths = [
                (crate::sim::Path::new(Default::default(), 1), from_a, b.inlet()),
                (crate::sim::Path::new(Default::default(), 2), from_b, a.inlet()),
            ];
            a.join(Join { peer: 2, their_pub: device(2), key_id: 0, send_secret: [1; 32], recv_secret: [2; 32], out: ab, stream_cap: None, start: None });
            b.join(Join { peer: 1, their_pub: device(1), key_id: 0, send_secret: [2; 32], recv_secret: [1; 32], out: ba, stream_cap: None, start: None });
            let mut packets = Vec::new();
            let mut sim_us = 0;
            let mut pump = |a: &mut Call, b: &mut Call| {
                // Signals report progress; the periodic wake also advances the simulated paths
                // and observes a panicked worker. No elapsed time decides a test outcome.
                std::thread::park_timeout(Duration::from_millis(5));
                sim_us += 5_000;
                for (path, from, to) in &mut paths {
                    for d in from.try_iter() { path.send(sim_us, d); }
                    path.poll(sim_us, &mut packets);
                    for d in packets.drain(..) {
                        if let Err(std::sync::mpsc::TrySendError::Full(_)) = to.try_send(Received::now(SocketAddr::from(([192, 0, 2, 1], 47100)), d)) {
                            panic!("the simulated link's inlet overflowed, share-first={share_first}");
                        }
                    }
                }
                for event in a.poll().into_iter().chain(b.poll()) {
                    if let CallEvent::Problem { what, .. } = event { panic!("share-first={share_first}: {what}"); }
                }
                if let Some((1, view)) = b.take_view() { a.set_peer_view(2, view); }
                assert_eq!(panics.load(Ordering::Relaxed), 0, "a worker panicked, share-first={share_first}");
            };
            if share_first {
                assert!(a.voice_in().is_none() && b.voice_out().is_none(), "a share-only link should open no audio");
            } else {
                while b.source_level(1, stream::VOICE).is_none() { pump(&mut a, &mut b); }
                let VideoConfig { caps, source: VideoSource::Encoded(source) } = offer.take().unwrap() else { unreachable!() };
                a.add_share(caps, source);
            }
            while a.stats.fixed_cell_share_kbps != Some(0) || a.stats.peers.is_empty() { pump(&mut a, &mut b); }
            let before = a.stats.peers[0].session.sent;
            {
                let state = activity.lock().unwrap();
                assert_eq!(state.wants, [View::default()], "the unopened share must ask its owner for zero pixels");
                assert_eq!(state.pops, 0, "an unwatched source must never be popped");
            }
            let panel = View { width: caps.width, height: caps.height, fps: caps.fps };
            b.begin_watch(1);
            b.watch_share(1, panel);
            assert_eq!(b.take_view(), Some((1, panel)), "the reliable opening must leave on this input, before another poll");
            a.set_peer_view(2, panel);
            while b.share_picture(1).unwrap().picture.is_none() { pump(&mut a, &mut b); }
            assert_eq!(activity.lock().unwrap().keys, 1, "a late viewer must request one key of the held window");
            assert!(b.tiles[1].picture.is_none(), "a share must have its own picture slot");
            if share_first {
                a.add_voice(VoiceSource::Synthetic { tone_hz: 440. });
                b.add_voice(VoiceSource::Feed);
                while b.source_level(1, stream::VOICE).is_none() { pump(&mut a, &mut b); }
                a.remove_share();
                b.set_peer_sharing(1, false);
                let mut speaker = b.voice_out().unwrap();
                let first = speaker.received_seq(1, stream::VOICE).unwrap_or(0);
                while a.stats.fixed_cell_share_kbps.is_some() || speaker.received_seq(1, stream::VOICE).is_none_or(|seq| seq <= first) {
                    pump(&mut a, &mut b);
                }
            } else {
                a.remove_voice();
                b.remove_voice();
                b.watch_share(1, View::default());
                while a.stats.fixed_cell_share_kbps != Some(0) { pump(&mut a, &mut b); }
                assert!(!b.stopped(), "closing the only panel must preserve the outstanding offer");
                b.watch_share(1, View { width: caps.width, height: caps.height, fps: caps.fps });
                while b.share_picture(1).unwrap().picture.is_none() { pump(&mut a, &mut b); }
                assert_eq!(activity.lock().unwrap().keys, 2, "reopening must deliver a fresh key of the held window");
            }
            while a.stats.peers[0].session.sent <= before { pump(&mut a, &mut b); }
            assert_eq!(a.stats.peers.len(), 1, "both media must keep the original link");
            if share_first {
                a.remove_voice();
                b.remove_voice();
            } else {
                a.remove_share();
                b.set_peer_sharing(1, false);
            }
            while !a.stopped() || !b.stopped() { pump(&mut a, &mut b); }
        }
    }

    /// Two calls over an in-process link with the test codec: pictures arrive in order and voice
    /// plays; with the camera off no more pictures come; stop ends every worker.
    #[test]
    fn two_calls_exchange_pictures_and_voice_then_stop() {
        let (mut a, mut b, panicked) = pair(true, Arc::new(TestCodecs), 256, 0);
        let mut out = b.voice_out().unwrap();
        let (frames, _) = run_until("twenty of a's pictures and ten loud blocks at b", &mut a, &mut b, &mut out, &panicked, |_, _, f, l| f >= 20 && l >= 10);
        assert!(frames.windows(2).all(|w| w[0] < w[1]), "a's pictures must arrive in order: {frames:?}");
        assert!(a.stats().pictures_sent >= 20 && a.stats().keys_sent >= 1, "a's stats count its pictures: {:?}", a.stats());
        assert_eq!(b.tiles()[1].state, TileState::Live, "a's tile at b is live");

        a.set_camera(false);
        run(&mut a, &mut b, &mut out, Duration::from_millis(300), |_, _| false);
        let (after, _) = run(&mut a, &mut b, &mut out, Duration::from_millis(400), |_, _| false);
        assert!(after.len() <= 1, "with a's camera off b should get no more pictures, got {after:?}");
        stop_both(a, b, &panicked);
    }

    #[test]
    fn successive_calls_share_the_link_inlets_and_reject_the_old_voice() {
        use crate::wire::{stream, Header};

        let panicked = Arc::new(AtomicUsize::new(0));
        let (left, right) = (Inlet::new(), Inlet::new());
        let start = |id, inlet: &Inlet| {
            let mut cfg = config(id, false, 440.0, Arc::new(TestCodecs), &panicked);
            cfg.inlet = Some(inlet.clone());
            Call::start(cfg)
        };
        let join = |id, key, other, out| Join {
            peer: id as u64, their_pub: device(id), key_id: 0, send_secret: [key; 32],
            recv_secret: [other; 32], out, stream_cap: None, start: None,
        };

        let (mut old_a, mut old_b) = (start(1, &left), start(2, &right));
        let (tx, rx) = sync_channel(256);
        old_a.join(join(2, 1, 2, tx));
        old_b.join(join(1, 2, 1, link(left.sender(), 256, 0)));
        let mut late = Vec::new();
        while late.len() < 3 {
            assert_eq!(panicked.load(Ordering::Relaxed), 0, "worker panicked while collecting the first call's voice");
            while let Ok(d) = rx.try_recv() {
                if Header::parse(&d).is_some_and(|(h, _)| h.stream == stream::VOICE) {
                    late.push(d);
                }
            }
            std::thread::yield_now();
        }
        old_a.stop();
        old_b.stop();
        // Keep the same call id and sender tag so only the new secrets distinguish the calls.
        let (mut a, mut b) = (start(1, &left), start(2, &right));
        b.join(join(1, 4, 3, link(left.sender(), 256, 0)));
        while b.stats().peers.is_empty() {
            b.poll();
            assert_eq!(panicked.load(Ordering::Relaxed), 0, "worker panicked before the second call joined");
            std::thread::sleep(Duration::from_millis(2));
        }
        let stale = late.len() as u64;
        for d in late {
            right.sender().send(Received::now(SocketAddr::from(([192, 0, 2, 1], 47100)), d)).unwrap();
        }
        a.join(join(2, 3, 4, link(right.sender(), 256, 0)));
        let mut out = b.voice_out().unwrap();
        let (_, loud) = run_until("ten loud blocks at b", &mut a, &mut b, &mut out, &panicked, |_, _, _, l| l >= 10);
        while b.stats().peers[0].session.received == 0 {
            b.poll();
            assert_eq!(panicked.load(Ordering::Relaxed), 0, "worker panicked before reporting the second call's voice");
            std::thread::sleep(Duration::from_millis(2));
        }
        let refused = b.stats().peers[0].session.bad_tag;
        assert_eq!(refused, stale, "all {stale} late voice packets must fail the new key before playout");
        eprintln!("shared inlet: {refused}/{stale} stale voice packets failed authentication, {loud} loud blocks from the new call");
        stop_both(a, b, &panicked);
        stop_both(old_a, old_b, &panicked);
    }

    fn clocked_camera(id: u8, hz: f32, panicked: &Arc<AtomicUsize>) -> (Call, test_clock::CallTicks) {
        let mut cfg = config(id, true, hz, Arc::new(TestCodecs), panicked);
        let run = cfg.spawn;
        let (clocked, clocks) = test_clock::spawn_on_ticks(run.clone());
        // Only camera, microphone and network time determine this link measurement.
        cfg.spawn = Arc::new(move |name, job| {
            if name == "call sound" { run(name, job); } else { clocked(name, job); }
        });
        let test = std::thread::current();
        cfg.signal = Arc::new(move || test.unpark());
        (Call::start(cfg), test_clock::CallTicks::registered(clocks))
    }

    #[test]
    fn a_camera_call_climbs_back_from_the_voice_reserve() {
        const LINK_BPS: u64 = 1_000_000;
        let bound = crate::guard::estimate_for(40_000);
        let runs = [true, false].map(|microphone| {
            let panics = Arc::new(AtomicUsize::new(0));
            let (mut a, a_clock) = clocked_camera(1, 440.0, &panics);
            if !microphone { a.remove_voice(); }
            let (mut b, b_clock, mut b_sound, b_panics) = clocked_call(2, VoiceSource::Feed);
            let mut voice_bytes = 0_u64;
            let (to_b, mut forward) = clocked_link(b.inlet(), 64, |d| {
                if crate::wire::Header::parse(d).is_some_and(|(h, _)| h.stream == stream::VOICE) {
                    voice_bytes += d.len() as u64;
                }
            });
            let (to_a, mut reverse) = clocked_link(a.inlet(), 64, |_| {});
            // Resume from a measured cut so startup growth and the initial train cannot lift the estimate.
            let cut = RateSeed { bps: crate::guard::VOICE_BPS + if microphone { 0 } else { 4_000 }, capacity_bps: None };
            // Allow the time it takes a 5% per-second climb to reach the target from this cut.
            let limit_us = (1_000_000.0 * (bound as f64 / cut.bps as f64).ln() / 1.05_f64.ln()) as u64;
            a.join(Join { peer: 2, their_pub: device(2), key_id: 0, send_secret: [1; 32],
                recv_secret: [2; 32], out: to_b, stream_cap: None, start: Some(cut) });
            b.join(Join { peer: 1, their_pub: device(1), key_id: 0, send_secret: [2; 32],
                recv_secret: [1; 32], out: to_a, stream_cap: None, start: None });
            a_clock.network.at(0);
            b_clock.at(0);
            assert_eq!(a.shared.estimate_bps.load(Ordering::Relaxed), cut.bps, "camera must see the cut before capture");

            let (mut at_bound, mut at_fifteen) = (None, None);
            let mut next_capture = 0;
            let mut pictures = 0;
            let mut received_bytes = 0;
            let mut trace = Vec::new();
            let mut elapsed = 0;
            for now in (0..=limit_us).step_by(2_000) {
                elapsed = now;
                if microphone && now % 10_000 == 0 { a_clock.voice.at(now); }
                if now >= next_capture {
                    a_clock.encode.at(next_capture);
                    next_capture += 33_333;
                }
                forward(now, LINK_BPS);
                reverse(now, LINK_BPS);
                a_clock.network.at(now);
                b_clock.at(now);
                if now % 20_000 == 0 { b_sound.at(now); }
                for event in a.poll().into_iter().chain(b.poll()) {
                    assert!(!matches!(event, CallEvent::Problem { .. }), "microphone={microphone}, {now} µs: {event:?}");
                }
                if b.tiles()[1].fresh {
                    pictures += 1;
                    if pictures == 15 { at_fifteen = Some(now); }
                }
                let estimate = a.shared.estimate_bps.load(Ordering::Relaxed);
                if estimate >= bound { at_bound.get_or_insert(now); }
                if now > 0 && now % 500_000 == 0 {
                    let received = b.stats().peers[0].session.received_bytes;
                    let padding = a.stats().peers[0].session.padding_sent;
                    trace.push((now / 1_000, estimate, (received - received_bytes) * 16, padding, pictures));
                    received_bytes = received;
                }
                if estimate >= bound && pictures >= 15 {
                    break;
                }
            }
            drop(forward);
            let voice_bps = voice_bytes * 8_000_000 / elapsed;
            let estimate = a.shared.estimate_bps.load(Ordering::Relaxed);
            let padding = a.stats().peers[0].session.padding_sent;
            eprintln!("camera recovery microphone={microphone}: {bound} bit/s at {at_bound:?} µs, limit {limit_us} µs, picture 15 at {at_fifteen:?} µs, final {estimate} bit/s, {pictures} pictures, {padding} padding datagrams, {voice_bytes} voice bytes over {elapsed} µs = {voice_bps} bit/s; (ms, estimate bit/s, received bit/s, padding datagrams, pictures) {trace:?}");
            stop_clocked_call(a, a_clock, &panics);
            stop_clocked_call(b, (b_clock, b_sound), &b_panics);
            (microphone, limit_us, pictures, estimate, padding, trace)
        });
        for (microphone, limit_us, pictures, estimate, padding, trace) in runs {
            assert!(pictures >= 15, "pictures keep flowing while the link climbs: microphone={microphone}, {pictures} in {limit_us} µs");
            let recovery = if microphone { "voice and camera recover with or without padding" } else { "the camera recovers by padding" };
            assert!(estimate >= bound, "{recovery}: wanted {bound} bit/s within {limit_us} µs, got {estimate}: {trace:?}");
            if !microphone {
                assert!(padding > 0, "the camera must send padding on its link to recover without a microphone");
            }
        }
    }

    /// After carrying over twice 150 kbit/s, the link slows to that rate. Its backlog makes
    /// the encoder back off, and the backlog drains without B skipping any of A's pictures.
    #[test]
    fn a_slowed_link_backs_the_encoder_off_and_its_backlog_drains() {
        const SLOW_BPS: u64 = 150_000;
        let panicked = Arc::new(AtomicUsize::new(0));
        let (mut a, a_clock) = clocked_camera(1, 440.0, &panicked);
        let (mut b, b_clock) = clocked_camera(2, 660.0, &panicked);
        let (a_to_b, mut forward) = clocked_link(b.inlet(), 8, |_| {});
        let (b_to_a, mut reverse) = clocked_link(a.inlet(), 256, |_| {});
        a.join(Join { peer: 2, their_pub: device(2), key_id: 0, send_secret: [1; 32], recv_secret: [2; 32], out: a_to_b, stream_cap: None, start: None });
        b.join(Join { peer: 1, their_pub: device(1), key_id: 0, send_secret: [2; 32], recv_secret: [1; 32], out: b_to_a, stream_cap: None, start: None });

        let mut next_capture = 0;
        let mut previous_bytes = 0;
        let mut fast_rates = Vec::new();
        let mut slowed = None;
        let mut peak = 0;
        let mut series = Vec::new();
        let mut drained = None;
        // Feed a finite 20 s recording. A missing transition fails with the reports even if
        // the host is suspended. Each worker completes its turn before media time advances.
        for now in (0..20_000_000).step_by(2_000) {
            if now % 10_000 == 0 {
                a_clock.voice.at(now);
                b_clock.voice.at(now);
            }
            if now >= next_capture {
                a_clock.encode.at(next_capture);
                b_clock.encode.at(next_capture);
                next_capture += 33_333;
            }
            forward(now, if slowed.is_some() { SLOW_BPS } else { 0 });
            reverse(now, 0);
            a_clock.network.at(now);
            b_clock.network.at(now);
            for call in [&mut a, &mut b] {
                for event in call.poll() {
                    assert!(!matches!(event, CallEvent::Problem { .. }), "worker reported {event:?} at {now} µs");
                }
                assert_eq!(call.done, 0, "a worker exited before stop at {now} µs");
            }
            if now == 0 || now % 250_000 != 0 { continue; }
            let peer = &a.stats().peers[0];
            if let Some((at, _, _)) = slowed {
                peak = peak.max(peer.backlog_us);
                series.push((peer.backlog_us / 1000, peer.backlog, a.stats().asked_kbps));
                if peak >= 50_000 && peer.backlog_us < 20_000 {
                    drained = Some((now - at) / 1000);
                    break;
                }
            } else if now % 1_000_000 == 0 {
                let stamped = (peer.session.sent_bytes - previous_bytes) * 8;
                previous_bytes = peer.session.sent_bytes;
                fast_rates.push(stamped);
                if stamped > 2 * SLOW_BPS {
                    assert!(b.stats().peers[0].video.is_some_and(|v| v.frames > 0), "pictures flow before the link slows");
                    // Let the asynchronous decoder present that first picture, independent of host load.
                    while b.tiles()[1].picture.is_none() {
                        assert_eq!(panicked.load(Ordering::Relaxed), 0, "decoder panicked before presenting the first picture");
                        std::thread::park();
                        b.poll();
                    }
                    slowed = Some((now, a.stats().asked_kbps, peer.link_full));
                }
            }
        }
        let (_, asked_fast, full_before) = slowed.unwrap_or_else(|| panic!("expected stamped rate above 300000 bit/s while pictures flow: {fast_rates:?}"));
        let peer = &a.stats().peers[0];
        let asked_slow = a.stats().asked_kbps;
        eprintln!("slowed link: stamped {fast_rates:?} bit/s, ask {asked_fast} -> {asked_slow} kbit/s, peak {peak} µs, drain {drained:?} ms; reports (longest wait ms, datagrams, asked kbit/s): {series:?}");
        assert!(peer.link_full > full_before, "the slowed link must fill: it was full {full_before} times before, {} after", peer.link_full);
        assert!(peak >= 50_000, "a link slowed to 150 kbit/s should build a backlog of 50 ms or more, the longest wait was {} ms", peak / 1000);
        assert!(drained.is_some() && peer.backlog_us < 20_000, "the backlog should drain under 20 ms once the encoder backs off: {series:?}");
        assert!(asked_slow < asked_fast, "the encoder should back off from {asked_fast} kbit/s, it asks {asked_slow}");
        let video = b.stats().peers[0].video.expect("B received A's pictures");
        assert_eq!(video.skipped, 0, "nothing was dropped, so b's receiver skips no picture of a's: {video:?}");

        a.stop();
        b.stop();
        drop((a_clock, b_clock));
        loop {
            a.poll();
            b.poll();
            assert_eq!(panicked.load(Ordering::Relaxed), 0, "worker panicked during shutdown");
            if a.stopped() && b.stopped() { break; }
            std::thread::park();
        }
    }

    /// Two calls joined in either order, the second 200 ms after the first, skip no picture of each
    /// other's from the first one and ask for no key frame: what came before its sender was joined
    /// waits for the join (it races the answer), and someone who joins gets a key frame first.
    #[test]
    fn a_call_joined_in_either_order_skips_no_picture_from_the_first() {
        for a_first in [true, false] {
            let order = if a_first { "a joined first" } else { "b joined first" };
            let panicked = Arc::new(AtomicUsize::new(0));
            let mut a = Call::start(config(1, true, 440.0, Arc::new(TestCodecs), &panicked));
            let mut b = Call::start(config(2, true, 660.0, Arc::new(TestCodecs), &panicked));
            let (a_to_b, b_to_a) = (link(b.inlet(), 256, 0), link(a.inlet(), 256, 0));
            let mut to_a = Some(Join { peer: 2, their_pub: device(2), key_id: 0, send_secret: [1; 32], recv_secret: [2; 32], out: a_to_b, stream_cap: None, start: None });
            let mut to_b = Some(Join { peer: 1, their_pub: device(1), key_id: 0, send_secret: [2; 32], recv_secret: [1; 32], out: b_to_a, stream_cap: None, start: None });
            let mut out = b.voice_out().unwrap();
            if a_first {
                a.join(to_a.take().unwrap());
            } else {
                b.join(to_b.take().unwrap());
            }
            run(&mut a, &mut b, &mut out, Duration::from_millis(200), |_, _| false);
            if let Some(join) = to_a.take() {
                a.join(join);
            }
            if let Some(join) = to_b.take() {
                b.join(join);
            }
            let got = |c: &Call| c.stats().peers.first().and_then(|p| p.video).unwrap_or_default();
            let mut shown_at_a = 0;
            let (shown_at_b, _) = run_until("ten pictures shown and received each way", &mut a, &mut b, &mut out, &panicked, |a, b, shown_at_b, _| {
                shown_at_a += usize::from(a.tiles().iter().any(|t| t.who == Some(2) && t.fresh));
                // Each fresh tile counts a decoded picture. The receiver reports carry the skip and key counters.
                shown_at_a >= 10 && shown_at_b >= 10 && got(a).frames >= 10 && got(b).frames >= 10
            });
            let (at_a, at_b) = (got(&a), got(&b));
            eprintln!("{order}: decoded pictures shown at A {shown_at_a}, at B {}; receiver frames A {}, B {}", shown_at_b.len(), at_a.frames, at_b.frames);
            assert!(at_a.frames >= 10 && at_b.frames >= 10, "{order}: both should receive at least ten whole pictures: a {at_a:?}, b {at_b:?}");
            assert_eq!((at_a.skipped, at_a.key_requests), (0, 0), "{order}: a skips none of b's pictures and asks for no key frame: {at_a:?}");
            assert_eq!((at_b.skipped, at_b.key_requests), (0, 0), "{order}: b skips none of a's pictures and asks for no key frame: {at_b:?}");
            assert_eq!((a.stats().strays, b.stats().strays), (0, 0), "{order}: every early datagram was claimed by the join");
            stop_both(a, b, &panicked);
        }
    }

    /// Remote transcription taps. Two voices decoded side by side reach their own taps as 20 ms
    /// frames of 320 samples at 16 kHz, each keeping its pitch and none of the other's. In a call,
    /// a voice heard while taps are on arrives with its tap; off stops every tap at once and closes
    /// the receiver, and on again hands the voice back with a fresh reader.
    #[test]
    fn call_remote_transcript_tap_decimates_48k_to_16k_and_stops_immediately() {
        use voice::{PeerTap, PeerTranscriptTap, TapWrite, VoiceDecoder, VoiceEncoder, VOICE_FRAME};
        let rate = 16_000.0;
        let pitches = [500.0, 1_500.0];
        let taps: Vec<_> = pitches.iter().map(|_| Arc::new(PeerTap::new())).collect();
        let readers: Vec<_> = taps.iter().map(PeerTranscriptTap::open).collect();
        let mut senders: Vec<_> = pitches.iter().map(|_| (VoiceEncoder::new(), VoiceDecoder::default(),
            makepad_teamtalk::jitter::JitterRing::new(), 0.0)).collect();
        let (mut pcm, mut payload) = ([0f32; VOICE_FRAME], Vec::new());
        let mut send = |frames: u32, first: u32, senders: &mut Vec<_>| {
            for seq in first..first + frames {
                for (i, (encoder, decoder, ring, phase)) in senders.iter_mut().enumerate() {
                    let (encoder, decoder, ring): (&mut VoiceEncoder, &mut VoiceDecoder, &makepad_teamtalk::jitter::JitterRing) = (encoder, decoder, ring);
                    tone(&mut pcm, phase, pitches[i], rate);
                    let flags = encoder.encode(&pcm, 0, &mut payload);
                    let tap: &PeerTap = &taps[i];
                    let write = tap.is_on().then_some(TapWrite { tap, now_us: u64::from(seq) * 20_000 });
                    decoder.insert_with_tap(ring, None, write, seq, flags, &payload);
                    ring.publish_read_seq(seq + 1);
                }
            }
        };
        send(25, 0, &mut senders);
        let mut samples = Vec::new();
        for (i, reader) in readers.iter().enumerate() {
            let mut heard = Vec::new();
            let mut frames = 0;
            while let Some(frame) = reader.pop(&mut samples) {
                assert!(!frame.silent && samples.len() == VOICE_FRAME, "voice {i}: every decoded 960-sample frame becomes 320 samples");
                assert_eq!(frame.talk_start, frames == 0, "voice {i}: only the first frame starts the talk");
                assert_eq!(frame.capture_us, frames * 20_000, "voice {i}: stamped when decoded");
                frames += 1;
                heard.extend_from_slice(&samples);
            }
            assert_eq!(frames, 25, "voice {i}: one tap frame per voice frame");
            let steady = &heard[4 * VOICE_FRAME..];
            let (own, other) = (tone_power(steady, pitches[i], rate), tone_power(steady, pitches[1 - i], rate));
            assert!(own > 0.005, "voice {i}: its {} Hz survives decimation at power {own}", pitches[i]);
            assert!(other * 1_000.0 < own, "voice {i}: no cross-bleed of {} Hz ({other} against {own})", pitches[1 - i]);
            assert_eq!(reader.dropped(), 0);
        }
        readers[0].set_on(false);
        send(5, 25, &mut senders);
        assert!(readers[0].pop(&mut samples).is_none(), "a tap switched off is written no more");
        assert_eq!(std::iter::from_fn(|| readers[1].pop(&mut samples)).count(), 5, "and the other voice's tap goes on");

        let (mut a, mut b, panicked) = pair(false, Arc::new(TestCodecs), 256, 0);
        let receiver = b.set_remote_transcript_taps(true).expect("switching on returns the taps' receiver");
        let mut out = b.voice_out().unwrap();
        let mut tap: Option<PeerTranscriptTap> = None;
        let mut heard = Vec::new();
        run_until("a second of a's voice in b's transcript tap", &mut a, &mut b, &mut out, &panicked, |_, _, _, _| {
            if let Ok((peer, t)) = receiver.try_recv() {
                assert!(peer == 1 && tap.is_none(), "a's voice arrives once, as peer 1");
                tap = Some(t);
            }
            while let Some(frame) = tap.as_ref().and_then(|t| t.pop(&mut samples)) {
                if !frame.silent { assert_eq!(samples.len(), VOICE_FRAME); heard.extend_from_slice(&samples); }
            }
            heard.len() >= 16_000
        });
        let tap = tap.unwrap();
        let (own, b_tone) = (tone_power(&heard, 440.0, rate), tone_power(&heard, 660.0, rate));
        assert!(own > 0.005 && b_tone * 100.0 < own, "b's tap of a holds a's 440 Hz ({own}), not b's own 660 Hz ({b_tone})");

        assert!(b.set_remote_transcript_taps(false).is_none(), "switching off returns no receiver");
        let straggler = std::iter::from_fn(|| tap.pop(&mut samples)).count();
        assert!(straggler <= 1, "off stops the taps at once: at most the frame being decoded lands ({straggler})");
        let (_, loud) = run(&mut a, &mut b, &mut out, Duration::from_millis(300), |_, _| false);
        assert!(loud > 0, "b still plays a's voice");
        assert!(tap.pop(&mut samples).is_none(), "no frame reaches the tap after off");
        assert!(receiver.try_recv().is_err() && matches!(receiver.try_recv(), Err(TryRecvError::Disconnected)), "off closes the receiver");

        drop(tap);
        let again = b.set_remote_transcript_taps(true).unwrap();
        let mut fresh = None;
        run_until("a's voice back in a fresh tap", &mut a, &mut b, &mut out, &panicked, |_, _, _, _| {
            if fresh.is_none() { fresh = again.try_recv().ok(); }
            fresh.as_ref().is_some_and(|(_, t): &(PeerId, PeerTranscriptTap)| t.pop(&mut samples).is_some())
        });
        assert_eq!(fresh.as_ref().unwrap().0, 1, "a voice already heard is handed over when taps turn on");
        drop(fresh);
        stop_both(a, b, &panicked);
    }

    struct Counting {
        encoders: AtomicUsize,
        decoders: AtomicUsize,
    }

    impl Codecs for Counting {
        fn encoder(&self, rung: Rung, kbps: u32) -> Result<Box<dyn Encoder>, String> {
            self.encoders.fetch_add(1, Ordering::Relaxed);
            TestCodecs.encoder(rung, kbps)
        }
        fn decoder(&self, key_au: &[u8], gpu: bool) -> Result<Box<dyn Decoder>, String> {
            self.decoders.fetch_add(1, Ordering::Relaxed);
            TestCodecs.decoder(key_au, gpu)
        }
    }

    /// A voice-only call opens no codec at all (and the driver has no other way to a device), yet
    /// its voice plays.
    #[test]
    fn a_voice_only_call_opens_no_codec() {
        let codecs = Arc::new(Counting { encoders: AtomicUsize::new(0), decoders: AtomicUsize::new(0) });
        let (mut a, mut b, panicked) = pair(false, codecs.clone(), 256, 0);
        let tap = a.transcript_tap().expect("the microphone has a tap");
        assert!(a.transcript_tap().is_none(), "only one reader may take the call's tap");
        tap.set_on(true);
        let mut out = b.voice_out().unwrap();
        let (frames, _) = run_until("ten loud blocks at b", &mut a, &mut b, &mut out, &panicked, |_, _, _, l| l >= 10);
        let mut samples = Vec::new();
        assert!(tap.pop(&mut samples).is_some(), "the synthetic microphone goes through the call's framer");
        assert!(frames.is_empty(), "a voice-only call shows no pictures");
        let (e, d) = (codecs.encoders.load(Ordering::Relaxed), codecs.decoders.load(Ordering::Relaxed));
        assert_eq!((e, d), (0, 0), "a voice-only call must open no encoder or decoder, opened {e} and {d}");
        stop_both(a, b, &panicked);
    }

    /// A voice call starts with no camera worker and no codec. Turning the camera on mid-call
    /// opens the encode worker once and b shows a's pictures in a's tile; off and on again
    /// reuses that worker, and before `enable_camera` turning the camera on does nothing.
    #[test]
    fn call_enables_camera_mid_voice_call_and_delivers_remote_tile() {
        let codecs = Arc::new(Counting { encoders: AtomicUsize::new(0), decoders: AtomicUsize::new(0) });
        let (mut a, mut b, panicked) = pair(false, codecs.clone(), 256, 0);
        let mut out = b.voice_out().unwrap();
        a.set_camera(true);
        assert!(!a.camera_on() && a.tiles()[0].camera_off, "set_camera alone cannot open a camera a voice call never enabled");
        let (frames, _) = run_until("ten loud blocks at b before the camera", &mut a, &mut b, &mut out, &panicked, |_, _, _, l| l >= 10);
        assert!(frames.is_empty(), "a voice call shows no pictures before the camera is on: {frames:?}");
        assert_eq!(codecs.encoders.load(Ordering::Relaxed), 0, "a voice call opens no encoder before the camera");

        let camera = || VideoConfig {
            caps: VideoCaps { width: 320, height: 180, fps: 30, content: Content::Camera },
            source: VideoSource::Synthetic(Synth::Bands),
        };
        let before = a.spawned;
        a.enable_camera(camera());
        assert_eq!(a.spawned, before + 1, "the camera adds exactly its encode worker");
        assert!(a.camera_on() && !a.tiles()[0].camera_off, "a's own tile shows its camera");
        let (frames, loud) = run_until("five of a's pictures at b after the camera came on", &mut a, &mut b, &mut out, &panicked,
            |_, _, f, l| f >= 5 && l >= 5);
        assert!(frames.windows(2).all(|w| w[0] < w[1]), "a's pictures arrive in order: {frames:?}");
        assert!(loud >= 5, "voice keeps playing while the camera runs");
        let tile = b.tiles().iter().find(|t| t.who == Some(1)).expect("a's tile at b");
        assert!(tile.picture.is_some() && tile.state == TileState::Live, "b shows a's camera in a's tile");
        assert!(codecs.decoders.load(Ordering::Relaxed) >= 1, "b decodes a's camera although b sends none");
        assert!(a.tiles()[0].picture.is_some(), "a sees its own camera in its self tile");

        a.set_camera(false);
        assert!(!a.camera_on() && a.tiles()[0].picture.is_none(), "turning the camera off clears the self tile");
        run(&mut a, &mut b, &mut out, Duration::from_millis(300), |_, _| false);
        let (after, _) = run(&mut a, &mut b, &mut out, Duration::from_millis(300), |_, _| false);
        assert!(after.len() <= 1, "with a's camera off b gets no more pictures, got {after:?}");
        let before = a.spawned;
        a.enable_camera(camera());
        assert_eq!(a.spawned, before, "turning the camera on again reuses the worker");
        run_until("a's pictures at b again", &mut a, &mut b, &mut out, &panicked, |_, _, f, _| f >= 2);
        stop_both(a, b, &panicked);
    }

    /// One slot cannot hold the three packets of the first key. After filling, the link serves
    /// about 77 packets/s: room for 50 voice and 20 feedback, below voice plus 30 fps video.
    #[test]
    fn a_full_link_delays_media_and_loses_none() {
        let (mut a, mut b, panicked) = pair(true, Arc::new(TestCodecs), 1, 13);
        let mut out = b.voice_out().unwrap();
        let (frames, _) = run_until("fifteen of a's pictures at b over the full link", &mut a, &mut b, &mut out, &panicked, |_, _, f, _| f >= 15);
        assert!(frames.windows(2).all(|w| w[0] < w[1]), "pictures arrive in order: {frames:?}");
        let full = a.stats().peers.first().map_or(0, |p| p.link_full);
        assert!(full > 0, "the slow link must have been full at least once, stats {:?}", a.stats().peers);
        let lost = a.stats().peers.first().map_or(0, |p| p.session.resent);
        eprintln!("full link: link_full={full}, pictures={}, resends={lost}", frames.len());
        assert_eq!(lost, 0, "nothing is lost on a full link, so nothing is resent");
        stop_both(a, b, &panicked);
    }
}
