//! The desktop end of remote rendering: an app's XR server ([`XrServer`]), in the app's own
//! process. The app does nothing stream-specific: it renders its XR pass as on any headset
//! (`DrawPass::set_as_xr_pass`) and the server takes each frame from there (the Cx XR frame
//! sink, `makepad_draw::xr_sink`). The caption's XR control (`crate::panel`) installs it.
//!
//! A viewer pairs by PIN and proves its device key on each TLS connection. It sends its eye
//! size and refresh rate. The process gets a remote headset slot (an offscreen XR
//! display, `makepad_hal::xr_remote`) whose frames are the headset's poses. Each frame's colour
//! and depth are packed on the GPU into an encode surface ([`sink`]), the picture's eye columns
//! encoded at once on the GPU's encode engines ([`pipeline`], the tile fan-out and rate
//! controller of every Desk Link stream) and sent with the eyes of the pose it was drawn with
//! ([`session`]). One view at a time, many links.
//!
//! Pipelined and bounded: the app is asked for the next pose as soon as it built a frame and
//! there is room (a picture slot free, fewer than `in_flight` pictures built and not yet
//! decoded by the headset); while there is none it renders nothing more, woken when there is
//! again. A slow link or decoder makes the server render less, never queue more.
//!
//! A serial task on the app's pool saves pairings and starts or stops the listener. Each link has a TLS
//! thread. The active stream also has a picture thread and an encode thread per eye. The
//! app's UI thread packs its frames ([`sink`]) and reads the published device list.

mod debug;
pub mod external;
mod foveation;
mod links;
mod pipeline;
mod reframe;
mod session;
mod sink;
mod split;

pub use links::{XrDevice, XrDeviceKind, XrDeviceLink};
pub use pipeline::picture_size;
pub use sink::DrawXrBand;
pub(crate) use sink::script_mod;
use crate::settings_types::{HeadsetSettings, StreamAa, StreamView, STREAM_AA_MODES};

use makepad_desk_link::xr::WorldBrick;
use makepad_desk_link::xr_capture::{CaptureAsk, CaptureRecord};
use makepad_desk_link::xr_pair::{HostRef, ServerPairing};
use makepad_widgets::*;
use makepad_widgets::makepad_platform::makepad_network::tls;
use makepad_widgets::makepad_platform::pass_load::{PassClass, PassLoadSample};
use pipeline::{Layout, Live};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(super) fn uppercase_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

/// Linked devices probe about every five seconds. After three missed probes their whereabouts expire.
const WHEREABOUTS_TTL: Duration = Duration::from_secs(15);

pub type Log = Arc<dyn Fn(&str) + Send + Sync>;
/// The lowest eye render scale (percent of the encoded eye size): the floor of
/// [`XrServer::set_render_scale`] and of Auto's ladder.
pub(crate) const MIN_RENDER_SCALE_PCT: u32 = 70;
/// The headset's capture records (`XrServer::set_capture`) with the link's session id, on the
/// session's thread. They hold the wearer's camera pictures: the sink keeps them for its app.
pub type CaptureSink = Arc<dyn Fn(u64, CaptureRecord) + Send + Sync>;

/// What the headset's microphone says to the app that asked (`XrServer::set_mic`).
#[derive(Clone, Debug, PartialEq)]
pub enum MicEvent {
    /// The microphone's state (`desk_link::xr::mic_state`) with why, when it failed.
    State { state: u8, text: String },
    /// The next sound: mono 16 kHz samples.
    Pcm(Vec<i16>),
}

/// The headset's microphone events with the link's session id, on the link's thread.
pub type MicSink = Arc<dyn Fn(u64, MicEvent) + Send + Sync>;

/// The pictures are NV12 textures, one per tile, the pack rendering into their planes (the
/// encoder takes each as it lies): D3D11. Elsewhere one packed picture (BGRA8 texels holding
/// the NV12 bytes of its views side by side) the encoders read their tiles of.
pub(crate) fn nv12_planes() -> bool {
    cfg!(target_os = "windows")
}

/// How recent the headset's last pose is while its frames count as flowing (ns).
pub(crate) const FLOWING_NS: u64 = 250_000_000;

/// The display rates a headset may run at (Hz).
pub const REFRESH_RATES: [u32; 4] = [72, 80, 90, 120];

/// The server's numbers of its last stats window (5 s; medians per picture): for the panel and
/// the automatic stream settings. `window` counts the windows (0: none yet).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ServerStats {
    pub window: u64,
    pub fps: u32,
    /// The headset's poses that came, and the frames the app built for them (per s).
    pub poses_per_s: f64,
    pub built_per_s: f64,
    pub sent_mbps: f64,
    /// The rate controller's rate and the app's cap (Mbit/s).
    pub rate_mbps: f64,
    pub cap_mbps: f64,
    /// Pose to picture built, the GPU's part (render + pack), the encode (ms).
    pub render_ms: f64,
    /// Of the render: the pose waiting for the app to ask for it (it came while the app still
    /// built the frame before; ms).
    pub app_wait_ms: f64,
    pub gpu_ms: f64,
    pub encode_ms: f64,
    /// The encoded picture to written to the socket (ms).
    pub send_ms: f64,
    /// A tile's round trip to the headset (ms) and the idle link's.
    pub trip_ms: f64,
    pub trip_base_ms: f64,
    /// The app waited for the headset (too many pictures in flight), per second.
    pub waited_per_s: f64,
    /// Pictures a frame or more later than the median, per second: on the host (its pose's
    /// arrival to written to the socket) and on the link (its round trip over the idle link's).
    pub host_late_per_s: f64,
    pub link_late_per_s: f64,
}

/// The app's load while a headset streams, per second over the last few seconds: the GPU time
/// of its passes by what they draw for (the headset's eyes, the desktop's windows, passes under
/// no window such as the stream's picture pack), its draws' CPU time, and its UI thread's whole
/// time outside the idle wait with the frame builds and submits in it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HostLoad {
    pub eyes_gpu_ms_s: f64,
    pub desktop_gpu_ms_s: f64,
    pub other_gpu_ms_s: f64,
    pub draw_ms_s: f64,
    pub busy_ms_s: f64,
    pub build_ms_s: f64,
    pub submit_ms_s: f64,
    /// The backend reported the passes' GPU times (some backends report none).
    pub timed: bool,
}

/// Seconds of host load kept.
pub(crate) const HOST_LOAD_SECONDS: usize = 5;

impl HostLoad {
    fn of<'a>(samples: impl Iterator<Item = &'a PassLoadSample>) -> Option<HostLoad> {
        let (mut secs, mut gpu, mut draw, mut timed, mut passes) = (0.0, [0.0f64; 3], 0.0, 0u32, 0u32);
        let (mut busy, mut build, mut submit) = (0.0, 0.0, 0.0);
        for s in samples {
            secs += s.secs;
            for i in 0..3 {
                gpu[i] += s.gpu_ms[i];
            }
            draw += s.draw_ms;
            busy += s.busy_ms;
            build += s.build_ms;
            submit += s.submit_ms;
            passes += s.passes.iter().sum::<u32>();
            timed += s.passes.iter().sum::<u32>().saturating_sub(s.untimed);
        }
        (secs > 0.0).then(|| HostLoad {
            eyes_gpu_ms_s: gpu[PassClass::Eyes as usize] / secs,
            desktop_gpu_ms_s: gpu[PassClass::Desktop as usize] / secs,
            other_gpu_ms_s: gpu[PassClass::Offscreen as usize] / secs,
            draw_ms_s: draw / secs,
            busy_ms_s: busy / secs,
            build_ms_s: build / secs,
            submit_ms_s: submit / secs,
            timed: passes > 0 && timed * 2 >= passes,
        })
    }
}

/// The headset linked now.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveHeadset {
    pub instance: u64,
    pub name: String,
    pub session: u64,
}

/// What the server's threads and the app's side share (one per server; was the process's
/// statics).
pub(crate) struct ServerShared {
    pub(crate) log: Log,
    /// The session the app's pictures go to.
    pub(crate) live: Mutex<Option<Live>>,
    /// The app uses the headset's room field (`Cx::xr_set_room_field`): the headset is told,
    /// and integrates and sends its field only then.
    pub(crate) room_field_wanted: AtomicBool,
    /// The user's power switches: the stream runs (pictures and sound to the headset), the room
    /// scan is allowed (the headset scans only when this and the app's want are both on); the
    /// left menu button's press turns the stream on and off and its hold is the app's (the app
    /// may take the button over).
    pub(crate) streaming: AtomicBool,
    pub(crate) room_scan: AtomicBool,
    pub(crate) menu_toggles: AtomicBool,
    pub(crate) menu: Mutex<pipeline::MenuPress>,
    /// The headset shows the room through the picture (mixed reality) or not (VR): the app's
    /// ask (`Cx::xr_set_see_through`) under the user's view.
    pub(crate) see_through: AtomicBool,
    pub(crate) app_see_through: AtomicBool,
    pub(crate) view: AtomicU8,
    /// How many times the stream was turned on or off (the panel follows it).
    pub(crate) streaming_changes: AtomicU32,
    /// When the headset's last pose came (`makepad_hal::clock_ns`; 0: none): the desktop is held
    /// for the headset only while its frames flow (`frames_flowing`).
    pub(crate) pose_ns: AtomicU64,
    pub(crate) external: AtomicBool,
    pub(crate) tracking: Mutex<Option<Arc<external::TrackingSnapshot>>>,
    /// The display rate asked of a streaming headset (Hz; 0: its own), the stream's bitrate
    /// (kbit/s, all tiles: the rate controller never goes above it).
    pub(crate) refresh_hz: AtomicU32,
    pub(crate) bitrate_kbps: AtomicU32,
    /// The stream's AA (an index into `STREAM_AA_MODES`) and the eye render scale (percent).
    pub(crate) aa: AtomicU8,
    pub(crate) render_scale_pct: AtomicU32,
    /// The desktop's mirror repaints from the headset's frames.
    pub(crate) mirror: AtomicBool,
    /// The app's desktop is held for a live interaction (including the release hold).
    pub(crate) interaction: AtomicBool,
    /// The headset's per-second reports (`XrClientMsg::Report`), the last minute, oldest first.
    pub(crate) reports: Mutex<VecDeque<Vec<f32>>>,
    pub(crate) headset_settings: Mutex<HeadsetSettings>,
    /// The app's controller buzzes (`Cx::xr_haptic`) for a headset that plays them, oldest
    /// first; the session sends them down the link.
    pub(crate) haptics: Mutex<Vec<makepad_widgets::makepad_platform::event::xr::XrHapticPulse>>,
    /// The linked headset plays haptics (`codecs::HAPTICS` in its hello).
    pub(crate) haptics_ok: AtomicBool,
    split: split::XrSplitHost,
    /// The app's ask of the headset's cameras with the session it is for (None: off), whether
    /// the linked headset captures (`codecs::CAPTURE` in its hello), and where its records go.
    pub(crate) capture_ask: Mutex<Option<(u64, CaptureAsk)>>,
    pub(crate) capture_ok: AtomicBool,
    pub(crate) capture_sink: Mutex<Option<CaptureSink>>,
    /// The app's ask of the headset's microphone: the link's session id and whether it still asks
    /// (false: asked to stop, and the link's last sound and its off are still taken). Whether the
    /// linked headset has one (`codecs::MIC` in its hello), and where its sound goes.
    pub(crate) mic_ask: Mutex<Option<(u64, bool)>>,
    pub(crate) mic_ok: AtomicBool,
    pub(crate) mic_sink: Mutex<Option<MicSink>>,
    /// Where the app's content lies (`XrServer::set_content_bounds`), and the linked handheld
    /// takes a narrowed view (`codecs::REFRAME`, not turned off by `MAKEPAD_XR_REFRAME=0`):
    /// each pose's view is narrowed to the content (`reframe`).
    pub(crate) content: Mutex<Option<Arc<[[[f32; 3]; 2]]>>>,
    /// The app has a ground plate of its own to leave out (`XrServer::set_ground_offered`), and
    /// the user's switch for it (off: the real table or floor is the ground).
    pub(crate) ground_offered: AtomicBool,
    pub(crate) ground: AtomicBool,
    pub(crate) reframe_ok: AtomicBool,
    pub(crate) reframe: Mutex<reframe::Reframe>,
    /// The diagnostics' switch for it (`XrServer::set_reframe`; `MAKEPAD_XR_REFRAME=0`: off).
    pub(crate) reframe_on: AtomicBool,
    links: Arc<Mutex<links::Links>>,
    whereabouts: Arc<Mutex<HashMap<[u8; 65], (HostRef, Instant)>>>,
    test_run: String,
    selection_generation: AtomicU64,
    pub(crate) live_headset: Mutex<Option<LiveHeadset>>,
    pub(crate) server_line: Mutex<String>,
    pub(crate) server_stats: Mutex<ServerStats>,
    /// The app's load while a headset streams, a sample a second, the last few
    /// (`Cx::take_pass_load`, taken by the frame sink).
    pub(crate) host_load: Mutex<VecDeque<PassLoadSample>>,
    pub(crate) app_line: Mutex<String>,
    /// The sink's signal: raised for the app's side when it has news the app may poll for (the
    /// stream switched, a session began or ended, the poses stopped, a pose for an external
    /// renderer), and for the sink's hook alone when there is room again (a picture encoded or
    /// let go, the headset decoded one).
    pub(crate) wake: Mutex<Option<SignalToUI>>,
}

impl ServerShared {
    pub(crate) fn new(log: Log) -> ServerShared {
        ServerShared {
            log,
            live: Mutex::new(None),
            room_field_wanted: AtomicBool::new(false),
            streaming: AtomicBool::new(true),
            room_scan: AtomicBool::new(true),
            menu_toggles: AtomicBool::new(true),
            menu: Mutex::new(pipeline::MenuPress::default()),
            see_through: AtomicBool::new(true),
            app_see_through: AtomicBool::new(true),
            view: AtomicU8::new(0),
            streaming_changes: AtomicU32::new(0),
            pose_ns: AtomicU64::new(0),
            external: AtomicBool::new(false),
            tracking: Mutex::new(None),
            refresh_hz: AtomicU32::new(0),
            bitrate_kbps: AtomicU32::new(80_000),
            aa: AtomicU8::new(3),
            render_scale_pct: AtomicU32::new(100),
            mirror: AtomicBool::new(true),
            interaction: AtomicBool::new(false),
            reports: Mutex::new(VecDeque::new()),
            headset_settings: Mutex::new(HeadsetSettings::DEFAULT),
            haptics: Mutex::new(Vec::new()),
            haptics_ok: AtomicBool::new(false),
            split: split::XrSplitHost::default(),
            capture_ask: Mutex::new(None),
            capture_ok: AtomicBool::new(false),
            capture_sink: Mutex::new(None),
            mic_ask: Mutex::new(None),
            mic_ok: AtomicBool::new(false),
            mic_sink: Mutex::new(None),
            content: Mutex::new(None),
            ground_offered: AtomicBool::new(false),
            ground: AtomicBool::new(false),
            reframe_ok: AtomicBool::new(false),
            reframe: Mutex::default(),
            reframe_on: AtomicBool::new(!std::env::var("MAKEPAD_XR_REFRAME").is_ok_and(|v| v == "0")),
            links: Arc::default(),
            whereabouts: Arc::default(),
            test_run: std::env::var("MAKEPAD_TEST_RUN").map(|value| {
                let label = value.trim();
                label[..label.floor_char_boundary(48)].to_owned()
            }).unwrap_or_default(),
            selection_generation: AtomicU64::new(0),
            live_headset: Mutex::new(None),
            server_line: Mutex::new(String::new()),
            server_stats: Mutex::new(ServerStats::default()),
            host_load: Mutex::new(VecDeque::new()),
            app_line: Mutex::new(String::new()),
            wake: Mutex::new(None),
        }
    }

    /// Where a picture rendered with `drawn` (its first eye's fov) lies in the device's own
    /// view, for the desktop's mirror: a reframed handheld's picture is a part of it. None: all
    /// of it.
    pub(crate) fn mirror_part(&self, drawn: Option<[f32; 4]>) -> Option<[f32; 4]> {
        let drawn = drawn?;
        if !self.reframe_ok.load(Ordering::Acquire) {
            return None;
        }
        let (full, _) = self.reframe.lock().unwrap().last?;
        (full != drawn).then(|| reframe::TanRect::of_fov(drawn).uv_in(&reframe::TanRect::of_fov(full)))
    }

    /// News the app's side may poll for: an `Event::Signal`, which the sink hears first.
    pub(crate) fn wake(&self) {
        if let Some(s) = self.wake.lock().unwrap().as_ref() {
            s.set();
        }
    }

    /// Room again for the sink, a few times each frame: its signal hook runs on the next beat,
    /// and no widget hears an `Event::Signal`.
    pub(crate) fn wake_sink(&self) {
        if let Some(s) = self.wake.lock().unwrap().as_ref() {
            s.set_for_hooks();
        }
    }

    /// The app's ask of the cameras of the link of `session` (another link's: none).
    pub(crate) fn capture_ask_for(&self, session: u64) -> Option<CaptureAsk> {
        self.capture_ask.lock().unwrap().filter(|(s, _)| *s == session).map(|(_, a)| a)
    }

    /// A capture record from the link of `session`: to the sink while the app asks that link,
    /// else dropped (a record the app did not ask for, or one still on its way after the off).
    pub(crate) fn capture_record(&self, session: u64, record: CaptureRecord) {
        if self.capture_ask_for(session).is_none() {
            return;
        }
        let sink = self.capture_sink.lock().unwrap().clone();
        if let Some(sink) = sink {
            sink(session, record);
        }
    }

    /// Whether the app asks the microphone of the link of `session` now.
    pub(crate) fn mic_asked(&self, session: u64) -> bool {
        matches!(*self.mic_ask.lock().unwrap(), Some((s, true)) if s == session)
    }

    /// The microphone's word from the link of `session`: to the sink while the app asks that link
    /// or has just asked it to stop (its last sound and its off are still on their way), else
    /// dropped. The off ends the stop.
    pub(crate) fn mic_event(&self, session: u64, event: MicEvent) {
        {
            let mut ask = self.mic_ask.lock().unwrap();
            match *ask {
                Some((s, _)) if s == session => {
                    if matches!(event, MicEvent::State { state: makepad_desk_link::xr::mic_state::OFF, .. }) && !matches!(*ask, Some((_, true))) {
                        *ask = None;
                    }
                }
                _ => return,
            }
        }
        let sink = self.mic_sink.lock().unwrap().clone();
        if let Some(sink) = sink {
            sink(session, event);
        }
    }

    /// The link of `session` ended: an app that was asking its microphone is told it is gone.
    pub(crate) fn mic_link_ended(&self, session: u64) {
        let was = {
            let mut ask = self.mic_ask.lock().unwrap();
            match *ask {
                Some((s, _)) if s == session => ask.take().is_some(),
                _ => false,
            }
        };
        if was {
            let sink = self.mic_sink.lock().unwrap().clone();
            if let Some(sink) = sink {
                sink(session, MicEvent::State { state: makepad_desk_link::xr::mic_state::FAILED, text: "the headset's link ended".into() });
            }
        }
    }

    /// The headset's tracking space was set up again (a session began, its wearer recentered):
    /// the app's XR window learns it ahead of the poses in it (`XrState::space`), so what it
    /// placed in front of the head can be placed again.
    pub(crate) fn new_space(&self, why: &str) {
        (self.log)(&format!("xr host: a new tracking space: {why}"));
        makepad_widgets::makepad_platform::makepad_hal::xr_remote::hal_xr_remote_space_reset();
    }

    pub(crate) fn set_streaming(&self, on: bool) {
        if self.streaming.swap(on, Ordering::AcqRel) != on {
            self.streaming_changes.fetch_add(1, Ordering::AcqRel);
            makepad_desk_link::xr_audio::set_streaming(on);
            self.wake();
        }
    }

    /// A headset is linked, the stream runs and its poses come (the last one within
    /// `FLOWING_NS`): only then are the desktop windows held for it. A linked headset that sends
    /// none (asleep, taken off, not visible) never holds the desktop.
    pub(crate) fn frames_flowing(&self) -> bool {
        let at = self.pose_ns.load(Ordering::Acquire);
        at != 0 && self.streaming() && self.session_eye().is_some() && makepad_widgets::makepad_platform::makepad_hal::clock_ns().saturating_sub(at) < FLOWING_NS
    }

    pub(crate) fn streaming(&self) -> bool {
        self.streaming.load(Ordering::Acquire)
    }

    pub(crate) fn push_report(&self, values: Vec<f32>) {
        let mut r = self.reports.lock().unwrap();
        r.push_back(values);
        while r.len() > 60 {
            r.pop_front();
        }
    }

    pub(crate) fn apply_view(&self) {
        let see = match self.view.load(Ordering::Acquire) {
            1 => true,
            2 => false,
            _ => self.app_see_through.load(Ordering::Acquire),
        };
        self.see_through.store(see, Ordering::Release);
    }

    /// The tiles (eye columns encoded apart) of the session now (0: none streams).
    pub(crate) fn session_tiles(&self) -> u32 {
        self.live.lock().unwrap().as_ref().map_or(0, |l| l.layout.tiles)
    }

    pub(crate) fn session_eye(&self) -> Option<[u32; 2]> {
        self.live.lock().unwrap().as_ref().map(|l| l.layout.eye)
    }

    /// The session's foveation and its eye columns' encoded size.
    pub(crate) fn session_fovea(&self) -> Option<(makepad_desk_link::xr::Fovea, [u32; 2])> {
        self.live.lock().unwrap().as_ref().map(|l| (l.layout.fovea, l.layout.encoded))
    }

    /// The pack takes the layout and its session generation together, once per frame.
    pub(crate) fn session_layout(&self) -> Option<(u64, Layout)> {
        self.live.lock().unwrap().as_ref().map(|l| (l.generation, l.layout))
    }

    /// Whether the app may build the next frame: a headset streams, fewer than its limit of
    /// pictures are in flight to it, and no picture already waits for an encoder (the next pose
    /// is taken when its picture can be encoded soon: a pose never ages in a queue).
    pub(crate) fn room(&self) -> bool {
        let live = self.live.lock().unwrap();
        let Some(l) = live.as_ref() else { return false };
        if l.flow.in_flight(l.layout.tiles) >= l.limit {
            l.flow.held.fetch_add(1, Ordering::AcqRel);
            return false;
        }
        l.flow.backlog(l.layout.tiles) < 2
    }

    /// Queue a picture only for the session that packed it. Dropping it frees its slot.
    pub(crate) fn submit(&self, picture: pipeline::Picture) -> bool {
        let mut live = self.live.lock().unwrap();
        let Some(l) = live.as_mut() else { return false };
        l.flow.built_total.fetch_add(1, Ordering::AcqRel);
        l.flow.built.fetch_add(1, Ordering::AcqRel);
        if picture.generation != l.generation {
            l.flow.lost_picture(l.layout.tiles);
            let log = !std::mem::replace(&mut l.stale_logged, true);
            drop(live);
            if log {
                (self.log)("xr host: a picture packed for the last session dropped");
            }
            return false;
        }
        match l.tx.try_send(picture) {
            Ok(()) => true,
            Err(_) => {
                // the picture thread is behind (cannot be with the app's slots): out of flight
                l.flow.lost_picture(l.layout.tiles);
                false
            }
        }
    }

    /// A pose came for the app's next frame (the stats' poses per second).
    pub(crate) fn note_pose(&self) {
        if let Some(l) = self.live.lock().unwrap().as_ref() {
            l.flow.poses.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// The app found no free slot for a frame it built (counted on the stats line).
    pub(crate) fn note_skipped(&self) {
        if let Some(l) = self.live.lock().unwrap().as_ref() {
            l.flow.skipped.fetch_add(1, Ordering::AcqRel);
        }
    }
}

/// The app's XR server (see the module): a handle (clones share it). One per process, kept in
/// the Cx ([`XrServer::get`]).
#[derive(Clone)]
pub struct XrServer {
    pub(crate) shared: Arc<ServerShared>,
    host: Arc<session::Host>,
}

/// The process's server in the Cx.
#[derive(Default)]
struct XrServerSlot {
    server: Option<XrServer>,
    tried: bool,
}

/// The listener this launch starts with, when one is given: `MAKEPAD_XR_STREAM=off|on` (also
/// `0|1`) or `--xr-stream=off|on`. On listens from the start; off keeps it off for this launch
/// with the kept device switches untouched (a switch changed or a PIN typed in the panel listens
/// again).
pub fn launch_enabled() -> Option<bool> {
    let parse = |v: &str| match v.trim().to_ascii_lowercase().as_str() {
        "off" | "0" | "false" | "no" => Some(false),
        "on" | "1" | "true" | "yes" => Some(true),
        _ => None,
    };
    std::env::args().find_map(|a| a.strip_prefix("--xr-stream=").and_then(parse)).or_else(|| std::env::var("MAKEPAD_XR_STREAM").ok().as_deref().and_then(parse))
}

impl XrServer {
    /// Installs this process's XR server for the app `app` (once: later calls return the same
    /// server; None where none can run: the web, or the LAN not allowed for this instance).
    /// A selected viewer, a pending PIN or an explicit opt-in starts the LAN listener.
    /// Viewers find its port with the pairing probe. The app keeps its pairings and its
    /// selected viewer in `xr-pairing` in its data folder.
    pub fn install(cx: &mut Cx, app: &str) -> Option<XrServer> {
        if cx.global::<XrServerSlot>().tried {
            return XrServer::get(cx);
        }
        cx.global::<XrServerSlot>().tried = true;
        if cfg!(target_arch = "wasm32") {
            return None;
        }
        let log: Log = Arc::new(|line: &str| log!("{line}"));
        if !makepad_widgets::makepad_platform::makepad_network::lan::allowed() {
            log("xr host: local network off for this instance (MAKEPAD_LAN=1 allows it)");
            return None;
        }
        let shared = Arc::new(ServerShared::new(log.clone()));
        let signal = SignalToUI::new();
        *shared.wake.lock().unwrap() = Some(signal.clone());
        // the headset's room field, mirrored into this process's field store: the app's physics
        // (its hit-surface queries) collides with the real room
        let mirror: Mutex<Option<makepad_widgets::makepad_platform::xr_tsdf::BrickMirror>> = Mutex::new(None);
        let world: session::WorldSink = Arc::new(move |voxel_size, chunk_edge, bricks: Vec<WorldBrick>| {
            use makepad_widgets::makepad_platform::xr_tsdf::{Brick, BrickGrid, BrickMirror, ChunkKey};
            let bricks: Vec<Brick> = bricks.into_iter().map(|b| Brick { key: ChunkKey { x: b.key[0], y: b.key[1], z: b.key[2] }, version: b.version, payload: Arc::new(b.payload) }).collect();
            let mut mirror = mirror.lock().unwrap_or_else(|e| e.into_inner());
            mirror.get_or_insert_with(BrickMirror::default).apply(&makepad_widgets::makepad_platform::xr_tsdf::xr_tsdf_store(), BrickGrid { voxel_size, chunk_edge }, &bricks);
        });
        let pairing = makepad_widgets::makepad_platform::home::app_data_dir(app).map(|d| d.join("xr-pairing"));
        let host = match session::Host::new(&shared, &cx.task_pool(), app, pairing, world) {
            Ok(h) => h,
            Err(e) => {
                log(&e);
                return None;
            }
        };
        let server = XrServer { shared, host };
        server.host.change(match launch_enabled() {
            Some(on) => session::Change::Launch(on),
            None => session::Change::Listen,
        });
        // the app's XR pass frames from now on, and its sound
        let pack = sink::XrPack::new(cx, server.clone(), signal);
        makepad_widgets::makepad_draw::xr_sink::set_xr_frame_sink(cx, Box::new(pack));
        sink::tap_audio_output();
        let slot = cx.global::<XrServerSlot>();
        slot.server = Some(server.clone());
        Some(server)
    }

    /// The process's server, once installed.
    pub fn get(cx: &mut Cx) -> Option<XrServer> {
        cx.global::<XrServerSlot>().server.clone()
    }

    /// Report held grabs, slider drags or navigation each XR frame. The desktop resumes
    /// once, 0.25 s after release. Bind the desktop area and service events through
    /// [`crate::XrDesktopFreeze`]; eye passes and the mirror's clock remain live.
    pub fn set_interaction(&self, cx: &mut Cx, active: bool) {
        crate::XrDesktopFreeze::set_interaction(cx, active);
    }

    pub fn interaction_active(&self) -> bool {
        self.shared.interaction.load(Ordering::Acquire)
    }

    /// Forces the listener on and restores the viewer selected before the last off.
    /// Switching off remembers that viewer, stops listening and ends the links.
    pub fn set_enabled(&self, on: bool) {
        if on {
            self.shared.set_streaming(true);
        }
        self.host.change(session::Change::Enabled(on));
    }

    pub fn enabled(&self) -> bool {
        self.host.listening()
    }

    /// The port headsets link to while on (None: off, or not bound yet).
    pub fn port(&self) -> Option<u16> {
        self.host.port()
    }

    /// The pause (the headset's left menu button, the panel's resume): paused, the headset
    /// stays linked but the app draws no XR frames for it, nothing is encoded or sent (sound
    /// neither), and the headset stops all of its stream work (it shows the room). On again: a
    /// key picture first. The real off is [`Self::set_enabled`].
    pub fn set_streaming(&self, on: bool) {
        self.shared.set_streaming(on);
    }

    /// A headset is linked and its frames flow (its poses come): the desktop's heavy views pause
    /// for it. A linked headset that sends none (taken off, asleep) is idle.
    pub fn frames_flowing(&self) -> bool {
        self.shared.frames_flowing()
    }

    /// Not paused (see [`Self::set_streaming`]); true while switched off too.
    pub fn streaming(&self) -> bool {
        self.shared.streaming()
    }

    /// Counts every change of [`Self::streaming`] (the headset's menu button's too).
    pub fn streaming_changes(&self) -> u32 {
        self.shared.streaming_changes.load(Ordering::Acquire)
    }

    /// Whether the left controller's menu button is the stream's (default on): a short press
    /// turns the stream on and off, a hold reaches the app as `XrController::HOLD_MENU`. Off:
    /// the app gets the button.
    pub fn set_menu_toggles_streaming(&self, on: bool) {
        self.shared.menu_toggles.store(on, Ordering::Release);
    }

    /// The room scan allowed (the user's switch; the headset scans while the app wants the room
    /// field and this is on).
    pub fn set_room_scan(&self, on: bool) {
        self.shared.room_scan.store(on, Ordering::Release);
    }

    /// Where the app's content lies: boxes (min, max corners) in the XR frame's space (the
    /// space of `XrState`'s poses); what it draws lies in them and the rest of its view is
    /// transparent. A handheld that can show a narrowed view (`codecs::REFRAME`) then gets each
    /// pose's view narrowed to the content, so the content takes the whole picture. None (the
    /// default): the full view. Cheap to call every frame (the boxes are swapped, read per pose
    /// on the link's thread).
    pub fn set_content_bounds(&self, boxes: Option<Vec<[[f32; 3]; 2]>>) {
        *self.shared.content.lock().unwrap() = boxes.map(Arc::from);
    }

    /// A handheld's view narrowed to the app's content ([`Self::set_content_bounds`]): on by
    /// default (`MAKEPAD_XR_REFRAME=0`: off), a switch in the panel's diagnostics to compare.
    pub fn set_reframe(&self, on: bool) {
        self.shared.reframe_on.store(on, Ordering::Release);
    }

    pub fn reframe(&self) -> bool {
        self.shared.reframe_on.load(Ordering::Acquire)
    }

    /// The app draws a ground plate of its own for the device (a floor, a bed) it can leave
    /// out: the stream panel offers the user's "Ground plate" switch ([`Self::show_ground`]).
    pub fn set_ground_offered(&self, on: bool) {
        self.shared.ground_offered.store(on, Ordering::Release);
    }

    pub fn ground_offered(&self) -> bool {
        self.shared.ground_offered.load(Ordering::Acquire)
    }

    /// The user's "Ground plate" switch (`XrStreamSettings::ground`): the app draws its own
    /// ground plate for the device. Off (the default) the real table or floor is the ground.
    pub fn show_ground(&self) -> bool {
        self.shared.ground.load(Ordering::Acquire)
    }

    pub fn set_show_ground(&self, on: bool) {
        self.shared.ground.store(on, Ordering::Release);
    }

    /// Ask the headset of the link `session` ([`LiveHeadset::session`]) to capture its cameras,
    /// or stop (None). Only that link captures: another (the headset linking again, another
    /// headset) captures nothing until the app asks for its own session. Its records go to the
    /// sink ([`XrServer::set_capture_sink`]); records of a link not asked are dropped.
    pub fn set_capture(&self, ask: Option<(u64, CaptureAsk)>) {
        *self.shared.capture_ask.lock().unwrap() = ask;
    }

    /// Where the capture records go (None: dropped as they arrive).
    pub fn set_capture_sink(&self, sink: Option<CaptureSink>) {
        *self.shared.capture_sink.lock().unwrap() = sink;
    }

    /// Ask the headset of the link `session` ([`LiveHeadset::session`]) for its microphone, or
    /// stop (false). Only that link is asked. Its sound and states go to the sink
    /// ([`XrServer::set_mic_sink`]), also the last of them after the stop, up to the headset's
    /// off; a link that ends meanwhile says so there.
    pub fn set_mic(&self, session: u64, on: bool) {
        let mut ask = self.shared.mic_ask.lock().unwrap();
        *ask = match (on, *ask) {
            (true, _) => Some((session, true)),
            (false, Some((s, _))) if s == session => Some((s, false)),
            (false, other) => other,
        };
    }

    /// Where the microphone's sound and states go (None: dropped as they arrive).
    pub fn set_mic_sink(&self, sink: Option<MicSink>) {
        *self.shared.mic_sink.lock().unwrap() = sink;
    }

    /// The linked headset has a microphone to give (None linked: false).
    pub fn mic_available(&self) -> bool {
        self.shared.mic_ok.load(Ordering::Acquire)
    }

    /// The linked headset can capture its cameras (None linked: false).
    pub fn capture_available(&self) -> bool {
        self.shared.capture_ok.load(Ordering::Acquire)
    }

    /// The display rate a streaming headset runs at (Hz, one of [`REFRESH_RATES`]; 0: its
    /// own): a change re-links it at that rate (a second without pictures).
    pub fn set_refresh_hz(&self, hz: u32) {
        self.shared.refresh_hz.store(hz, Ordering::Release);
    }

    /// The stream's bitrate (kbit/s, all tiles): applied at once to a running stream; the rate
    /// controller goes below it when the link queues and back up to it.
    pub fn set_bitrate_kbps(&self, kbps: u32) {
        self.shared.bitrate_kbps.store(kbps.max(pipeline::MIN_KBPS), Ordering::Release);
    }

    /// The stream's anti-aliasing (live: the next frame renders with it).
    pub fn set_aa(&self, mode: StreamAa) {
        let i = STREAM_AA_MODES.iter().position(|m| *m == mode).unwrap_or(3);
        self.shared.aa.store(i as u8, Ordering::Release);
    }

    pub fn aa(&self) -> StreamAa {
        STREAM_AA_MODES[(self.shared.aa.load(Ordering::Acquire) as usize).min(STREAM_AA_MODES.len() - 1)]
    }

    /// The eye render scale (percent of the encoded eye size per axis, [`MIN_RENDER_SCALE_PCT`]
    /// ..100; live from the next frame): below 100 the eyes render smaller and the pack scales
    /// them up into the same encoded size, so the headset's picture keeps its size and nothing
    /// re-links. Under the AA's supersampling.
    pub fn set_render_scale(&self, pct: u32) {
        self.shared.render_scale_pct.store(pct.clamp(MIN_RENDER_SCALE_PCT, 100), Ordering::Release);
    }

    pub fn render_scale(&self) -> u32 {
        self.shared.render_scale_pct.load(Ordering::Acquire)
    }

    /// The user's view (mixed reality, VR, or as the app asks).
    pub fn set_view(&self, view: StreamView) {
        self.shared.view.store(match view { StreamView::App => 0, StreamView::Mixed => 1, StreamView::Vr => 2 }, Ordering::Release);
        self.shared.apply_view();
    }

    /// The desktop's mirror of the headset's view repaints from its frames (a few a second),
    /// else only with the desktop's own UI changes.
    pub fn set_mirror(&self, on: bool) {
        self.shared.mirror.store(on, Ordering::Release);
    }

    /// The desktop's mirror switch (`set_mirror`).
    pub fn mirror(&self) -> bool {
        self.shared.mirror.load(Ordering::Acquire)
    }

    /// The headset's settings (a streaming headset is told at once).
    pub fn set_headset_settings(&self, settings: HeadsetSettings) {
        *self.shared.headset_settings.lock().unwrap() = settings;
    }

    pub fn headset_settings(&self) -> HeadsetSettings {
        *self.shared.headset_settings.lock().unwrap()
    }

    /// A line of the app's own numbers in the stream's stats (the panel), under the stream's
    /// (empty: none). Kept until replaced.
    pub fn set_app_line(&self, line: &str) {
        let mut app = self.shared.app_line.lock().unwrap();
        if *app != line {
            app.clear();
            app.push_str(line);
        }
    }

    pub fn app_line(&self) -> String {
        self.shared.app_line.lock().unwrap().clone()
    }

    /// The eye size (pixels) of the headset now streaming. None while none streams.
    pub fn session_eye(&self) -> Option<[u32; 2]> {
        self.shared.session_eye()
    }

    /// The headset linked now.
    pub fn live_headset(&self) -> Option<LiveHeadset> {
        self.shared.live_headset.lock().unwrap().clone()
    }

    /// The server's instance ID, pending PIN and remembered viewers.
    pub fn pairing(&self) -> Option<ServerPairing> {
        Some(self.host.pairing.lock().unwrap().clone())
    }

    /// Every remembered viewer in pairing order, with its switch and current link.
    pub fn devices(&self) -> Vec<XrDevice> {
        let rows = self.shared.links.lock().unwrap().devices.clone();
        rows.iter().map(|(point, device)| {
            let mut device = device.clone();
            if device.link == XrDeviceLink::Offline {
                let whereabouts = self.shared.whereabouts.lock().unwrap();
                if let Some((r, _)) = whereabouts.get(point).filter(|(_, seen)| seen.elapsed() < WHEREABOUTS_TTL) {
                    let test = if r.test.is_empty() { "" } else { " (test run)" };
                    device.elsewhere = Some(format!("with {} on {}{test}", r.app, r.machine));
                }
            }
            device
        }).collect()
    }

    /// Selects this viewer, or clears its switch if it is selected.
    pub fn set_device_on(&self, point_hex: &str, on: bool) {
        if let Some(point) = tls::from_hex(point_hex) {
            self.host.change(session::Change::Device(point, on));
        }
    }

    /// The remembered viewers, each with its display name and public point in hex.
    pub fn viewers(&self) -> Vec<(String, String)> {
        self.devices().into_iter().map(|d| (d.name, d.point_hex)).collect()
    }

    pub fn forget_viewer(&self, point_hex: &str) {
        if let Some(point) = tls::from_hex(point_hex) {
            self.host.change(session::Change::Forget(point));
        }
    }

    /// Once the typed PIN is complete, the server can pair the viewer showing it.
    pub fn set_pin(&self, pin: &str) {
        self.host.change(session::Change::Pin(pin.to_owned()));
    }

    /// The server's numbers of its last stats window, one line.
    pub fn server_line(&self) -> String {
        self.shared.server_line.lock().unwrap().clone()
    }

    pub fn stats(&self) -> ServerStats {
        *self.shared.server_stats.lock().unwrap()
    }

    /// The app's load over the last few seconds of streaming (None: not measured yet).
    pub fn host_load(&self) -> Option<HostLoad> {
        HostLoad::of(self.shared.host_load.lock().unwrap().iter())
    }

    /// The headset's last minute of per-second reports (`makepad_desk_link::xr::report` names
    /// the values), oldest first.
    pub fn headset_reports(&self) -> Vec<Vec<f32>> {
        self.shared.reports.lock().unwrap().iter().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_link_without_a_session_id_fails() {
        // the random source failing fails the link (never session 0 for every link)
        let failed = session::session_id(|_| Err(std::io::Error::other("no entropy")));
        assert!(failed.unwrap_err().contains("no entropy"));
        let drawn = session::session_id(|b| {
            b.copy_from_slice(&7u64.to_le_bytes());
            Ok(())
        });
        assert_eq!(drawn, Ok(7));
    }

    #[test]
    fn mic_goes_only_to_the_asked_link_until_its_off() {
        use makepad_desk_link::xr::mic_state;
        let shared = ServerShared::new(Arc::new(|_: &str| {}));
        let got = Arc::new(Mutex::new(Vec::new()));
        let sink_got = got.clone();
        *shared.mic_sink.lock().unwrap() = Some(Arc::new(move |session: u64, e: MicEvent| sink_got.lock().unwrap().push((session, e))));
        let pcm = || MicEvent::Pcm(vec![1, 2]);
        let off = || MicEvent::State { state: mic_state::OFF, text: String::new() };
        // nothing asked: dropped
        shared.mic_event(7, pcm());
        // asked for link 7: its sound goes, another link's does not
        *shared.mic_ask.lock().unwrap() = Some((7, true));
        assert!(shared.mic_asked(7) && !shared.mic_asked(8));
        shared.mic_event(7, pcm());
        shared.mic_event(8, pcm());
        // asked to stop: the last sound and the off still go, then the gate is shut
        *shared.mic_ask.lock().unwrap() = Some((7, false));
        assert!(!shared.mic_asked(7));
        shared.mic_event(7, pcm());
        shared.mic_event(7, off());
        shared.mic_event(7, pcm());
        assert_eq!(*got.lock().unwrap(), vec![(7, pcm()), (7, pcm()), (7, off())]);
        // a link that ends while asked says so, once
        *shared.mic_ask.lock().unwrap() = Some((9, true));
        shared.mic_link_ended(9);
        shared.mic_link_ended(9);
        let got = got.lock().unwrap();
        assert_eq!(got.len(), 4);
        assert!(matches!(&got[3], (9, MicEvent::State { state: mic_state::FAILED, .. })));
    }

    #[test]
    fn capture_goes_only_to_the_asked_link() {
        let shared = ServerShared::new(Arc::new(|_: &str| {}));
        let got = Arc::new(Mutex::new(Vec::new()));
        let sink_got = got.clone();
        *shared.capture_sink.lock().unwrap() = Some(Arc::new(move |session: u64, _: CaptureRecord| sink_got.lock().unwrap().push(session)));
        let status = || CaptureRecord::Status { state: 2, text: String::new() };
        let ask = CaptureAsk { step_deg: 5.0, step_m: 0.02, preview_hz: 0 };
        // nothing asked: records are dropped
        shared.capture_record(7, status());
        // asked for link 7: its records go, another link's are dropped, and it is asked nothing
        *shared.capture_ask.lock().unwrap() = Some((7, ask));
        assert_eq!((shared.capture_ask_for(7), shared.capture_ask_for(8)), (Some(ask), None));
        shared.capture_record(7, status());
        shared.capture_record(8, status());
        // off: what is still on its way is dropped
        *shared.capture_ask.lock().unwrap() = None;
        shared.capture_record(7, status());
        assert_eq!(*got.lock().unwrap(), vec![7]);
    }
}
